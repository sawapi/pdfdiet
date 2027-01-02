//! JPEG paths: CMYK re-encoding, lossless optimization, metadata stripping,
//! and the encoder settings for re-encoded images.

use crate::model::{Dictionary, Document, Object, ObjectId, Stream};
use crate::pixels::Pixels;

use crate::decode::{
    MAX_PIXELS, decode_is_default, decode_parms_understood, expand_indices, indexed_palette,
    inflate_dct_wrapper, is_cmyk_colorspace, jpeg_limits, jpeg_plausible, matte_bound,
};
use crate::images::{ImageInfo, target_size};
use crate::limits::{MAX_INFLATE, MAX_PASS_BYTES};
use crate::recompress::{Hidden, Staged, bleed, fill_hidden};
use crate::{CompressOptions, dict_int, resolve};

/// Is this JPEG progressive (SOF2)? `None` for malformed or exotic
/// (hierarchical/lossless/arithmetic/12-bit) files, which we then refuse to
/// touch.
fn jpeg_is_progressive(data: &[u8]) -> Option<bool> {
    smallpeg::jpeg_info(data).ok().map(|i| i.progressive)
}

enum CmykSource {
    /// A DCT stream (possibly unwrapped from Flate).
    Jpeg(Vec<u8>),
    /// Uncompressed 8-bit CMYK samples.
    Raw(Vec<u8>),
}

pub(crate) enum CmykOutcome {
    Recompressed {
        to: usize,
        resized: Option<(u32, u32)>,
        flate: bool,
    },
    /// Re-encoding did not beat the stored bytes; nothing was changed.
    Larger { to: usize, from: usize },
    /// Not a CMYK JPEG this path can handle; nothing was changed.
    NotApplicable,
}

/// The Adobe transform to write for re-encoded CMYK. A source that already
/// carries an Adobe APP14 marker is written as YCCK (transform 2) even when
/// it stored plain CMYK (transform 0): the decoder undoes the transform, so
/// the CMYK samples it hands the reader are the same, the marker's presence
/// (which is what reader inversion conventions key on) does not change, and
/// decorrelating C/M/Y makes the stream much smaller. A source without
/// APP14 stays without it.
fn ycck_if_adobe(adobe: Option<smallpeg::AdobeTransform>) -> Option<smallpeg::AdobeTransform> {
    adobe.map(|_| smallpeg::AdobeTransform::Ycck)
}

/// Recompress a CMYK JPEG without ever converting it to RGB.
///
/// The four channels are taken exactly as stored (YCCK un-transformed, no
/// inversion applied), resampled per channel, and re-encoded with the same
/// Adobe APP14 presence as the original. Whether a given file's values are
/// inverted is a convention this code never interprets: standalone
/// image-editor CMYK JPEGs usually store inverted values, PDF-producing
/// tools plain ones, and readers differ in what they assume. Keeping the stored values
/// and the marker as they were makes the output read exactly like the input
/// under any of those conventions; resampling is linear, so it does not
/// care which one applies.
///
/// Raw (Flate or unfiltered) CMYK samples are encoded as stored, with an
/// Adobe YCCK marker.
///
/// Anything that would change how the samples are interpreted at the PDF
/// level (a /Decode array, /DecodeParms, a color-key mask) is left alone.
pub(crate) fn recompress_cmyk_jpeg(
    doc: &Document,
    staged: &mut Staged,
    info: &ImageInfo,
    opts: &CompressOptions,
) -> CmykOutcome {
    let filters: Vec<&str> = info.filters.iter().map(|s| s.as_str()).collect();
    let data = {
        let Ok(Object::Stream(stream)) = doc.get_object(info.id) else {
            return CmykOutcome::NotApplicable;
        };
        let dict = &stream.dict;
        let indexed = match indexed_palette(doc, dict) {
            Ok(Some((4, palette, base))) => Some((palette, base)),
            Ok(None) => None,
            _ => return CmykOutcome::NotApplicable,
        };
        let bpc = dict_int(dict, b"BitsPerComponent");
        if !(is_cmyk_colorspace(doc, dict) || indexed.is_some())
            || !decode_is_default(doc, dict)
            || !decode_parms_understood(doc, dict)
            || matches!(dict.get(b"ImageMask"), Ok(Object::Boolean(true)))
            || matches!(
                dict.get(b"Mask").and_then(|o| resolve(doc, o)),
                Ok(Object::Array(_))
            )
            || !(bpc == Some(8) || (indexed.is_some() && matches!(bpc, Some(1 | 2 | 4))))
            || matte_bound(doc, dict)
        {
            return CmykOutcome::NotApplicable;
        }
        // The same pixel bound as every other image path, before anything
        // is inflated, expanded or decoded.
        let (w, h) = (info.width, info.height);
        if w <= 0 || h <= 0 || w > 65_535 || h > 65_535 || (w * h) as u64 > MAX_PIXELS {
            return CmykOutcome::NotApplicable;
        }
        let (w, h) = (w as usize, h as usize);
        if let Some((palette, base)) = indexed {
            let expected = (w * bpc.unwrap_or(8) as usize).div_ceil(8) * h;
            let samples = match filters.as_slice() {
                [] | ["FlateDecode"] => match crate::filters::decode_samples(stream, expected) {
                    Ok(d) => d,
                    Err(_) => return CmykOutcome::NotApplicable,
                },
                _ => return CmykOutcome::NotApplicable,
            };
            let (w, h) = (info.width as u32, info.height as u32);
            match expand_indices(&samples, w, h, bpc.unwrap_or(0), 4, &palette) {
                Ok(raw) => (CmykSource::Raw(raw), Some(base)),
                Err(_) => return CmykOutcome::NotApplicable,
            }
        } else {
            (
                match filters.as_slice() {
                    ["DCTDecode"] => CmykSource::Jpeg(stream.content.clone()),
                    ["FlateDecode", "DCTDecode"] => match inflate_dct_wrapper(stream) {
                        Some(d) => CmykSource::Jpeg(d),
                        None => return CmykOutcome::NotApplicable,
                    },
                    [] | ["FlateDecode"] => {
                        match crate::filters::decode_samples(stream, w * h * 4) {
                            Ok(d) => CmykSource::Raw(d),
                            Err(_) => return CmykOutcome::NotApplicable,
                        }
                    }
                    _ => return CmykOutcome::NotApplicable,
                },
                None,
            )
        }
    };
    let (data, indexed_base) = data;
    let src = match data {
        CmykSource::Jpeg(jpeg)
            if !jpeg_plausible(&jpeg, Some((info.width as u32, info.height as u32)))
                || !colors_are_sure(&jpeg) =>
        {
            return CmykOutcome::NotApplicable;
        }
        CmykSource::Jpeg(mut jpeg) => {
            drop_repeated_height(&mut jpeg);
            match smallpeg::decode_cmyk_with(&jpeg, &jpeg_limits()) {
                Ok(img) => img,
                Err(_) => return CmykOutcome::NotApplicable,
            }
        }
        CmykSource::Raw(samples) => {
            // Exact length only, as for RGB: anything else means we
            // misunderstand the sample layout.
            if samples.len() as i64 != info.width * info.height * 4 {
                return CmykOutcome::NotApplicable;
            }
            // Inside a PDF, DCT CMYK samples mean what they store (any
            // inversion is the job of /Decode), so the samples go in as they
            // are, NOT inverted the way standalone image-editor JPEGs are. The
            // Adobe YCCK marker matches what PDF-producing tools carry
            // (checked on a real government PDF, which renders
            // correctly) and lets the encoder decorrelate C/M/Y.
            smallpeg::CmykImage {
                width: info.width as u32,
                height: info.height as u32,
                pixels: samples,
                adobe: Some(smallpeg::AdobeTransform::Ycck),
            }
        }
    };
    // The JPEG header must agree with the PDF dictionary; a mismatch means
    // we misunderstand the stream, so leave it alone.
    if src.width as i64 != info.width || src.height as i64 != info.height {
        return CmykOutcome::NotApplicable;
    }
    if !info.reads_mask {
        return CmykOutcome::NotApplicable;
    }
    let (w, h) = target_size(info, opts);
    if w > u16::MAX as u32 || h > u16::MAX as u32 {
        return CmykOutcome::NotApplicable;
    }
    let resized = (w, h) != (src.width, src.height);
    let mut src = src;
    let hidden = fill_hidden(doc, info.id, (info.width, info.height), |hidden| {
        let (w, h) = (src.width as usize, src.height as usize);
        bleed(&mut src.pixels, w, h, 4, hidden);
    });
    if hidden == Hidden::Unknown {
        return CmykOutcome::NotApplicable;
    }
    let pixels = if resized {
        smallpeg::resize_cmyk(&src.pixels, src.width, src.height, w, h)
    } else {
        src.pixels
    };
    // The Photo tables, as for gray and RGB (see encode_jpeg).
    let mut jpeg = smallpeg::Encoder::new(opts.jpeg_quality)
        .progressive(false)
        .quant_preset(smallpeg::QuantPreset::Photo)
        .encode_cmyk(&pixels, w, h, ycck_if_adobe(src.adobe));
    if !huffman_symbols_baseline(&jpeg) {
        return CmykOutcome::NotApplicable;
    }
    let mut filter: Option<&[u8]> = Some(b"DCTDecode");
    // Palette images are mostly flat-color art: once resampled, lossless
    // Flate can beat JPEG, and then it wins (as for gray/RGB palettes).
    if indexed_base.is_some() && resized {
        let mut flate = Stream::new(Dictionary::new(), pixels);
        crate::filters::compress(&mut flate);
        if flate.content.len() < jpeg.len() {
            filter = flate
                .dict
                .get(b"Filter")
                .is_ok()
                .then_some(b"FlateDecode".as_slice());
            jpeg = flate.content;
        }
    }
    let Ok(Object::Stream(stream)) = doc.get_object(info.id) else {
        return CmykOutcome::NotApplicable;
    };
    let (to, from) = (jpeg.len(), crate::filters::written_len(stream, jpeg.len()));
    if to >= from {
        return CmykOutcome::Larger { to, from };
    }
    let Some(stream) = staged.stream(doc, info.id) else {
        return CmykOutcome::NotApplicable;
    };
    // ColorSpace (ICC profile included) stays: the samples are still CMYK.
    // An expanded palette takes its base color space instead.
    let dict = &mut stream.dict;
    if let Some(base) = indexed_base {
        dict.set("ColorSpace", base);
    }
    dict.set("Width", w as i64);
    dict.set("Height", h as i64);
    dict.set("BitsPerComponent", 8i64);
    match filter {
        Some(f) => dict.set("Filter", Object::Name(f.to_vec())),
        None => {
            dict.remove(b"Filter");
        }
    }
    // Only no-op values can be present here; they would no longer apply.
    dict.remove(b"Decode");
    dict.remove(b"DecodeParms");
    dict.set("Length", jpeg.len() as i64);
    let to = jpeg.len();
    stream.set_content(jpeg);
    stream.allows_compression = false;
    CmykOutcome::Recompressed {
        to,
        resized: resized.then_some((w, h)),
        flate: filter != Some(b"DCTDecode".as_slice()),
    }
}

/// Remove a DNL marker, which gives the height of the image after its data,
/// from the end of a JPEG whose header gives the same height. The decoder
/// refuses files with that marker; viewers skip it.
pub(crate) fn drop_repeated_height(jpeg: &mut Vec<u8>) {
    let Some((data, &[0xFF, 0xDC, 0, 4, high, low, 0xFF, 0xD9])) = jpeg.split_last_chunk() else {
        return;
    };
    let data = data.len();
    let height = u32::from(u16::from_be_bytes([high, low]));
    if smallpeg::jpeg_info(jpeg).is_ok_and(|info| info.height == height) {
        jpeg.truncate(data);
        jpeg.extend([0xFF, 0xD9]);
    }
}

/// Try smallpeg's lossless entropy re-optimization on a DCT-encoded image
/// stream. The quantized coefficients are byte-for-byte preserved, so pixels
/// and every PDF-level property (ColorSpace, Decode, SMask) stay valid.
/// Enforces the baseline-only policy for PDF embedding: a progressive result
/// is only accepted when the input was already progressive.
pub(crate) fn try_lossless_jpeg_optimize(
    doc: &Document,
    staged: &mut Staged,
    info: &ImageInfo,
) -> Option<(usize, usize)> {
    let filters: Vec<&str> = info.filters.iter().map(|s| s.as_str()).collect();
    let (mut data, stored_len, unwrapped_flate) = {
        let Ok(Object::Stream(stream)) = doc.get_object(info.id) else {
            return None;
        };
        match filters.as_slice() {
            ["DCTDecode"] => {
                // DecodeParms (/ColorTransform) pins down color
                // interpretation relative to the stream's markers, which the
                // optimizer rewrites; skip.
                if crate::filters::has_params(&stream.dict) {
                    return None;
                }
                (stream.content.clone(), stream.content.len(), false)
            }
            ["FlateDecode", "DCTDecode"] => {
                // A DecodeParms array here could carry DCT parameters
                // (/ColorTransform) whose position we'd disturb; skip.
                if crate::filters::has_params(&stream.dict) {
                    return None;
                }
                (inflate_dct_wrapper(stream)?, stream.content.len(), true)
            }
            _ => return None,
        }
    };
    // The optimizer decodes every coefficient, allocating from the frame
    // header: the same plausibility gate as decoding.
    if !jpeg_plausible(&data, None) {
        return None;
    }
    // The optimizer leaves out stray bytes, and viewers may then find segments
    // that they did not before.
    header_segments(&data)?;
    if !scans_are_in_order(&data) {
        return None;
    }
    let was_progressive = jpeg_is_progressive(&data)?;
    drop_repeated_height(&mut data);
    let optimized = smallpeg::optimize_jpeg_baseline_with(&data, &jpeg_limits()).ok()?;
    if !huffman_symbols_baseline(&optimized) {
        return None;
    }
    if jpeg_is_progressive(&optimized)? && !was_progressive {
        return None;
    }
    if optimized.len() >= stored_len {
        return None;
    }
    let stream = staged.stream(doc, info.id)?;
    if unwrapped_flate {
        stream
            .dict
            .set("Filter", Object::Name(b"DCTDecode".to_vec()));
    }
    stream.dict.set("Length", optimized.len() as i64);
    let new_len = optimized.len();
    stream.set_content(optimized);
    stream.allows_compression = false;
    Some((stored_len, new_len))
}

/// What [`strip_jpeg_metadata`] did.
#[derive(Default)]
pub(crate) struct Stripped {
    /// Images that lost metadata.
    pub images: usize,
    /// Stored bytes saved. Below zero if a JPEG took less room compressed
    /// together with its metadata.
    pub saved: i64,
    /// JPEGs that may still have some.
    pub unsure: usize,
}

/// Remove metadata segments from every stream that is a JPEG (DCTDecode,
/// possibly inside other filters), losslessly.
///
/// Viewers do not agree on which parameters belong to which filter: some take
/// a /ColorTransform from a dictionary but not from an array. So where there
/// are any, the filters and parameters stay exactly as they are written, and
/// JPEGs for which that cannot be are left alone.
///
/// Images written into the content of a page are not looked at.
pub(crate) fn strip_jpeg_metadata(doc: &mut Document) -> Stripped {
    let mut stripped = Stripped::default();
    // Streams of a few bytes may each hold many megabytes.
    let mut room = MAX_PASS_BYTES;
    let ids: Vec<ObjectId> = doc.objects.keys().copied().collect();
    for id in ids {
        let Some(Object::Stream(stream)) = doc.objects.get(&id) else {
            continue;
        };
        // An attached file is as it is.
        if matches!(stream.dict.get(b"Type"), Ok(Object::Name(name)) if name == b"EmbeddedFile") {
            continue;
        }
        let Some(layers) = jpeg_layers(doc, &stream.dict) else {
            continue;
        };
        let Some(clean) = clean_jpeg(stream, layers, &mut room) else {
            stripped.unsure += 1;
            continue;
        };
        let Some((content, filter)) = clean else {
            continue;
        };
        if let Some(Object::Stream(stream)) = doc.objects.get_mut(&id) {
            stripped.images += 1;
            stripped.saved += stream.content.len() as i64 - content.len() as i64;
            if let Some(filter) = filter {
                stream.dict.set("Filter", filter);
            }
            stream.dict.set("Length", content.len() as i64);
            stream.set_content(content);
            stream.allows_compression = false;
        }
    }
    stripped
}

/// How a JPEG is kept in a stream.
#[derive(Clone, Copy, PartialEq)]
enum Layers {
    /// As it is.
    Bare,
    /// Inside FlateDecode.
    Flate,
    /// In some other way.
    Other,
}

/// How a JPEG is kept in the stream of `dict`, None if there is none.
fn jpeg_layers(doc: &Document, dict: &Dictionary) -> Option<Layers> {
    #[derive(PartialEq)]
    enum Kind {
        Dct,
        Flate,
        Other,
    }
    let kind = |object: &Object| match resolve(doc, object) {
        Ok(Object::Name(name)) => Some(match crate::filters::full_name(name) {
            b"DCTDecode" => Kind::Dct,
            b"FlateDecode" => Kind::Flate,
            _ => Kind::Other,
        }),
        Ok(Object::Null) | Err(_) => None,
        Ok(_) => Some(Kind::Other),
    };
    let kinds: Vec<Kind> = match resolve(doc, dict.get(b"Filter").ok()?) {
        // Many streams may refer to the same ones: not worth looking through.
        Ok(Object::Array(names)) if names.len() > MAX_FILTERS => return Some(Layers::Other),
        Ok(Object::Array(names)) => names.iter().filter_map(kind).collect(),
        Ok(one) => kind(one).into_iter().collect(),
        Err(_) => return None,
    };
    match kinds.as_slice() {
        [Kind::Dct] => Some(Layers::Bare),
        [Kind::Flate, Kind::Dct] => Some(Layers::Flate),
        kinds => kinds.contains(&Kind::Dct).then_some(Layers::Other),
    }
}

/// Most filters of a stream that are looked through for a JPEG.
const MAX_FILTERS: usize = 64;

/// The new content of a stream, and its /Filter if that is another.
type Changed = (Vec<u8>, Option<Object>);

/// The stream without the metadata of the JPEG in it, `Some(None)` if that has
/// none. None if the JPEG cannot be read or not be written back. That includes
/// one without the marker at its end: what comes after the image cannot be
/// told from it, and some viewers draw it only if there is such a marker
/// somewhere, which may be in the metadata.
fn clean_jpeg(stream: &Stream, layers: Layers, room: &mut usize) -> Option<Option<Changed>> {
    let has_params = crate::filters::has_params(&stream.dict);
    let unwrapped;
    let jpeg = if layers == Layers::Bare {
        &stream.content
    } else {
        unwrapped = unwrap_jpeg(stream, room)?;
        &unwrapped
    };
    header_segments(jpeg)?;
    let clean = smallpeg::strip_metadata(jpeg).ok()?;
    if clean == *jpeg {
        return Some(None);
    }
    // Some viewers go by whether there is such a segment at all, whatever is
    // in it, if there are parameters.
    let loses_app14 = has_params && has_app14(jpeg) && !has_app14(&clean);
    if loses_app14 || !is_same_picture(jpeg, &clean) {
        return None;
    }
    Some(Some(match layers {
        Layers::Bare => (clean, None),
        Layers::Flate if is_plain_flate(&stream.dict) => (flate(&clean), None),
        Layers::Other if !has_params => {
            let filter = Object::Array(vec!["FlateDecode".into(), "DCTDecode".into()]);
            (flate(&clean), Some(filter))
        }
        _ => return None,
    }))
}

/// Compressed at a level that is not slow for any data. JPEGs hardly get
/// smaller at a better one.
fn flate(data: &[u8]) -> Vec<u8> {
    miniz_oxide::deflate::compress_to_vec_zlib(data, 6)
}

/// Whether both JPEGs can be read in full and have the same samples. What
/// looks like metadata in a damaged one may be a part of the image.
fn is_same_picture(before: &[u8], after: &[u8]) -> bool {
    if !jpeg_plausible(after, None) {
        return false;
    }
    let picture = |jpeg: &[u8]| {
        if let Ok(image) = smallpeg::decode_jpeg_with(jpeg, &jpeg_limits()) {
            return Some((image.width, image.height, image.pixels));
        }
        let image = smallpeg::decode_cmyk_with(jpeg, &jpeg_limits()).ok()?;
        Some((image.width, image.height, image.pixels))
    };
    picture(before).is_some_and(|before| picture(after) == Some(before))
}

fn has_app14(jpeg: &[u8]) -> bool {
    header_segments(jpeg).is_none_or(|segments| segments.iter().any(|&(marker, _)| marker == 0xEE))
}

/// The JPEG in a stream whose last filter is DCTDecode, with the filters
/// around it undone.
fn unwrap_jpeg(stream: &Stream, room: &mut usize) -> Option<Vec<u8>> {
    // Not read by anything here if still there.
    if stream.dict.has(b"DP") {
        return None;
    }
    let names = crate::filters::names(&stream.dict).ok()?;
    // If another is the last, DCTDecode is one of these, and refused there.
    let (_, around) = names.split_last()?;
    let params = crate::filters::params(&stream.dict, names.len()).ok()?;
    let params = params[..around.len()].iter().map(|params| match params {
        Some(params) => Object::Dictionary((*params).clone()),
        None => Object::Null,
    });
    let around = around.iter().map(|name| Object::Name(name.to_vec()));
    let mut dict = Dictionary::new();
    dict.set("Filter", Object::Array(around.collect()));
    dict.set("DecodeParms", Object::Array(params.collect()));
    let stream = Stream::new(dict, stream.content.clone());
    // A JPEG hardly gets smaller, unless it is blank.
    let limit = (stream.content.len().saturating_mul(64) + (1 << 20)).min(MAX_INFLATE);
    crate::filters::decode_charged(&stream, limit, room).ok()
}

/// Whether the first of the filters has no predictor.
fn is_plain_flate(dict: &Dictionary) -> bool {
    let params = crate::filters::params(dict, 2);
    params.is_ok_and(
        |params| match params[0].map(|params| params.get(b"Predictor")) {
            None | Some(Err(_)) => true,
            Some(Ok(predictor)) => matches!(predictor, Object::Integer(1)),
        },
    )
}

/// How much chroma information an RGB image really carries.
pub(crate) enum ChromaClass {
    /// Visually grayscale — encode as a single luma channel.
    Gray,
    /// Smooth chroma (photographs) — 4:2:0 subsampling is invisible.
    SmoothColor,
    /// Sharp chroma edges (stamps, colored line art) — subsampling bleeds.
    SharpColor,
}

pub(crate) fn classify_chroma(rgb: &Pixels) -> ChromaClass {
    let (w, h) = (rgb.width, rgb.height);
    let total = (w as u64) * (h as u64);
    let mut colored = 0u64;
    let mut edge_acc = 0u64;
    let mut edge_n = 0u64;
    for y in 0..h {
        let mut prev: Option<(i32, i32)> = None;
        for x in 0..w {
            let p = rgb.rgb(x, y);
            let (r, g, b) = (p[0] as i32, p[1] as i32, p[2] as i32);
            let spread = r.max(g).max(b) - r.min(g).min(b);
            if spread > 12 {
                colored += 1;
            }
            let (cb, cr) = (b - g, r - g);
            if let Some((pcb, pcr)) = prev {
                edge_acc += ((cb - pcb).unsigned_abs() + (cr - pcr).unsigned_abs()) as u64;
                edge_n += 1;
            }
            prev = Some((cb, cr));
        }
    }
    // Calibrated on scan (0.00% / 0.00), smooth photo (0.63), sharp graphics (5.50).
    if colored * 2000 < total {
        match color_seen(rgb) {
            Seen::Nothing => ChromaClass::Gray,
            Seen::Tint => ChromaClass::SmoothColor,
            Seen::Mark => ChromaClass::SharpColor,
        }
    } else if edge_acc as f64 / edge_n.max(1) as f64 > 2.0 {
        ChromaClass::SharpColor
    } else {
        ChromaClass::SmoothColor
    }
}

/// The color in an image with almost no colored pixels.
enum Seen {
    Nothing,
    /// All or a part of it has a tint, such as yellowed paper or a pale box.
    Tint,
    /// Something small is colored: a seal on a contract, a line in red ink.
    Mark,
}

/// Look for color in averages. The noise of a scan or a JPEG goes in all
/// directions and disappears in them, a mark or a tint does not. In gray
/// images the average of a block is off by 6 at most, in one with a thin line
/// of a pen or a seal by 60 and more.
fn color_seen(rgb: &Pixels) -> Seen {
    const SIDE: u32 = 8;
    // Blocks in each direction that are looked at together for a tint: few, as
    // the rows of a table may be striped.
    const TILE: usize = 2;
    const MARK: f64 = 12.0;
    // The eye tells smaller differences apart on a large area.
    const TINT: f64 = 8.0;
    let spread = |red: i64, blue: i64, count: i64| {
        // Against green.
        (red.max(blue).max(0) - red.min(blue).min(0)) as f64 / count as f64
    };
    let (w, h) = (rgb.width, rgb.height);
    // Red, blue and pixels of each tile in a row of tiles.
    let mut tiles = vec![(0i64, 0i64, 0i64); w.div_ceil(SIDE).div_ceil(TILE as u32) as usize];
    let mut tint = false;
    for (row, top) in (0..h).step_by(SIDE as usize).enumerate() {
        if row % TILE == 0 {
            tiles.fill((0, 0, 0));
        }
        for (column, left) in (0..w).step_by(SIDE as usize).enumerate() {
            // The last ones overlap others, so that none is small.
            let (x, y) = (
                left.min(w.saturating_sub(SIDE)),
                top.min(h.saturating_sub(SIDE)),
            );
            let (mut block_red, mut block_blue, mut count) = (0i64, 0i64, 0i64);
            for y in y..(y + SIDE).min(h) {
                for x in x..(x + SIDE).min(w) {
                    let [r, g, b] = rgb.rgb(x, y).map(i64::from);
                    block_red += r - g;
                    block_blue += b - g;
                    count += 1;
                }
            }
            if spread(block_red, block_blue, count) > MARK {
                return Seen::Mark;
            }
            let tile = &mut tiles[column / TILE];
            tile.0 += block_red;
            tile.1 += block_blue;
            tile.2 += count;
        }
        if row % TILE == TILE - 1 || top + SIDE >= h {
            tint |= tiles
                .iter()
                .any(|&(r, b, count)| spread(r, b, count) > TINT);
        }
    }
    if tint { Seen::Tint } else { Seen::Nothing }
}

/// Encode as JPEG with smallpeg. Pinned to baseline output (progressive
/// JPEG inside PDF has known viewer/printer compatibility concerns) and the
/// Photo tables: with smallpeg 0.21, images taken from real documents came out
/// about 9% smaller than with Annex-K at equal SSIMULACRA2 or butteraugli
/// scores, at qualities 50, 65 and 80 alike.
/// Smooth color images get 4:2:0 chroma subsampling (like every camera);
/// images with sharp chroma edges keep full chroma resolution.
pub(crate) fn encode_jpeg(img: &Pixels, quality: u8, sharp_chroma: bool) -> Option<Vec<u8>> {
    if img.width > u16::MAX as u32 || img.height > u16::MAX as u32 {
        return None;
    }
    let enc = smallpeg::Encoder::new(quality)
        .progressive(false)
        .quant_preset(smallpeg::QuantPreset::Photo);
    let jpeg = if img.is_gray() {
        enc.encode_gray(&img.samples, img.width, img.height)
    } else {
        let sampling = if sharp_chroma {
            smallpeg::Sampling::S444
        } else {
            smallpeg::Sampling::S420
        };
        enc.sampling(sampling)
            .encode_rgb(&img.samples, img.width, img.height)
    };
    huffman_symbols_baseline(&jpeg).then_some(jpeg)
}

/// Whether viewers agree on what the components of a JPEG with three or four
/// are: YCbCr, or red, green and blue; YCCK, or CMYK. The usual hints are an
/// Adobe segment, a JFIF segment and components named R, G and B. Where these
/// contradict each other or are cut off, or only the names say RGB, some go by
/// one and some by another. With four components, some take any transform but 0
/// for YCCK and some only the one that is defined, 2. Some also go by an Adobe
/// segment after the first scan.
pub(crate) fn colors_are_sure(jpeg: &[u8]) -> bool {
    let (mut has_jfif, mut is_named_rgb, mut has_four) = (false, false, false);
    let mut transforms = Vec::new();
    let Some(segments) = header_segments(jpeg) else {
        return false;
    };
    if !scans_are_in_order(jpeg) {
        return false;
    }
    for (marker, segment) in segments {
        match marker {
            0xE0 => has_jfif |= segment.starts_with(b"JFIF\0"),
            0xEE if segment.starts_with(b"Adobe") => transforms.push(segment.get(11)),
            0xC0..=0xC2 => {
                let names = segment.get(6..).unwrap_or_default().chunks(3);
                has_four = names.len() == 4;
                is_named_rgb = names.map(|component| component[0]).eq(*b"RGB");
            }
            _ => {}
        }
    }
    // In the image data itself, 0xFF is never followed by 0xEE.
    let is_adobe = |w: &[u8]| w.starts_with(&[0xFF, 0xEE]) && w.ends_with(b"Adobe");
    if jpeg.windows(9).filter(|w| is_adobe(w)).count() > transforms.len() {
        return false;
    }
    transforms.dedup();
    match transforms[..] {
        [] => !is_named_rgb,
        [Some(&transform)] if has_four => matches!(transform, 0 | 2),
        [Some(0)] => is_named_rgb && !has_jfif,
        [Some(_)] => true,
        _ => false,
    }
}

/// Remove the /DecodeParms of JPEGs that say nothing, or what every viewer takes
/// for granted: that three components are YCbCr, or that four are YCCK where the
/// JPEG says so itself. Some programs also write there how the JPEG was made. To
/// be called after [`crate::filters::normalize`].
pub(crate) fn drop_idle_params(doc: &mut Document) {
    for object in doc.objects.values_mut() {
        if let Object::Stream(stream) = object
            && has_idle_params(stream)
        {
            stream.dict.remove(b"DecodeParms");
        }
    }
}

fn has_idle_params(stream: &Stream) -> bool {
    let dict = &stream.dict;
    let all = |key: &[u8]| match dict.get(key) {
        Ok(Object::Array(all)) => &all[..],
        Ok(object) => std::slice::from_ref(object),
        Err(_) => &[],
    };
    let (filters, params) = (all(b"Filter"), all(b"DecodeParms"));
    let [before @ .., Object::Dictionary(params)] = params else {
        return false;
    };
    // All but the first are for filters that write JPEGs.
    let is_idle = |(key, value): (&Vec<u8>, &Object)| match &key[..] {
        b"ColorTransform" => matches!(value, Object::Integer(1)),
        b"Blend" | b"Colors" | b"Columns" | b"HSamples" | b"QFactor" | b"Quality" | b"Rows"
        | b"VSamples" => true,
        _ => false,
    };
    // Once these are gone, others in the short form would count.
    !dict.has(b"DP")
        && matches!(dict.get(b"Subtype"), Ok(Object::Name(name)) if name == b"Image")
        && matches!(filters.last(), Some(Object::Name(name)) if name == b"DCTDecode")
        && filters.len() == before.len() + 1
        && before.iter().all(|params| matches!(params, Object::Null))
        && params.iter().all(is_idle)
        && (!params.has(b"ColorTransform")
            || filters.len() == 1 && is_surely_transformed(&stream.content))
}

/// Whether the components of a JPEG are YCbCr for all viewers, or YCCK if there
/// are four.
fn is_surely_transformed(jpeg: &[u8]) -> bool {
    let has = |wanted: &dyn Fn(u8, &[u8]) -> bool| {
        let segments = header_segments(jpeg).unwrap_or_default();
        segments.iter().any(|&(marker, data)| wanted(marker, data))
    };
    let says = |transform: u8| {
        has(&|marker, data| {
            marker == 0xEE && data.starts_with(b"Adobe") && data.get(11) == Some(&transform)
        })
    };
    // As long as it has to be, or looking through the names would take long.
    let has_components = |count: u8| {
        has(&|marker, data| {
            matches!(marker, 0xC0..=0xC2)
                && data.len() == 6 + 3 * usize::from(count)
                && data[5] == count
        })
    };
    (has_components(3) && !says(0) || has_components(4) && says(2)) && colors_are_sure(jpeg)
}

/// The markers before the image data with what is in their segments. None if
/// one is cut off or shorter than its length, or if there is anything between
/// them: some viewers look for the next marker then, and some do not.
fn header_segments(jpeg: &[u8]) -> Option<Vec<(u8, &[u8])>> {
    split_header(jpeg).map(|(segments, _)| segments)
}

/// Whether each scan has its components in the order of the frame, as the
/// standard demands. Where one has not, some viewers go by the names and some
/// by the places, and writing the scan anew in order changes what the latter
/// show.
fn scans_are_in_order(jpeg: &[u8]) -> bool {
    let Some((segments, scans)) = split_header(jpeg) else {
        return false;
    };
    let frame = segments.iter().find(|(m, _)| matches!(m, 0xC0..=0xC2));
    let names = frame.and_then(|(_, frame)| frame.get(6..));
    let names: Vec<u8> = names.unwrap_or_default().chunks(3).map(|c| c[0]).collect();
    // In the image data itself, 0xFF is never followed by 0xDA.
    let starts = scans.windows(2).enumerate();
    let mut starts = starts.filter(|(_, w)| *w == [0xFF, 0xDA]);
    starts.all(|(at, _)| {
        let count = scans.get(at + 4).copied().unwrap_or(0);
        let parts = scans[at..].get(5..5 + 2 * usize::from(count));
        let places = parts.unwrap_or_default().chunks(2);
        places
            .map(|part| names.iter().position(|&name| name == part[0]))
            .is_sorted()
    })
}

/// The markers before the image data, and the rest from the first scan on.
#[allow(clippy::type_complexity)]
fn split_header(jpeg: &[u8]) -> Option<(Vec<(u8, &[u8])>, &[u8])> {
    let mut segments = Vec::new();
    let mut rest = jpeg.get(2..).unwrap_or_default();
    while let [0xFF, marker, after @ ..] = rest {
        match marker {
            // A byte to fill up.
            0xFF => {
                rest = &rest[1..];
                continue;
            }
            // Without a length.
            0x01 | 0xD0..=0xD7 => {
                rest = after;
                continue;
            }
            0xDA => return Some((segments, rest)),
            0x00 => return None,
            _ => {}
        }
        let len = after
            .first_chunk()
            .map_or(0, |&len| u16::from_be_bytes(len));
        segments.push((*marker, after.get(2..len.into())?));
        rest = &after[len.into()..];
    }
    None
}

/// Do the JPEG's Huffman tables stay within what baseline decoders accept?
/// DC symbols are magnitude categories 0..=11; AC symbols are run/size bytes
/// with size 1..=10, plus EOB (0x00) and ZRL (0xF0). A table that declares
/// anything else means the scan codes a value baseline cannot carry, and
/// strict decoders (including at least one OS-level image stack) then drop
/// the whole image.
/// An encoder output that fails this is discarded, never embedded.
fn huffman_symbols_baseline(jpeg: &[u8]) -> bool {
    if jpeg.len() < 4 || jpeg[0] != 0xFF || jpeg[1] != 0xD8 {
        return false;
    }
    let mut i = 2;
    while i + 4 <= jpeg.len() {
        if jpeg[i] != 0xFF {
            return false;
        }
        let marker = jpeg[i + 1];
        let len = u16::from_be_bytes([jpeg[i + 2], jpeg[i + 3]]) as usize;
        if len < 2 || i + 2 + len > jpeg.len() {
            return false;
        }
        if marker == 0xDA {
            return true;
        }
        if marker == 0xC4 {
            let mut t = &jpeg[i + 4..i + 2 + len];
            while !t.is_empty() {
                if t.len() < 17 {
                    return false;
                }
                let ac = t[0] >> 4 == 1;
                let n: usize = t[1..17].iter().map(|&c| c as usize).sum();
                let Some(symbols) = t.get(17..17 + n) else {
                    return false;
                };
                let ok = symbols.iter().all(|&s| {
                    if ac {
                        matches!(s, 0x00 | 0xF0) || (1..=10).contains(&(s & 0x0F))
                    } else {
                        s <= 11
                    }
                });
                if !ok {
                    return false;
                }
                t = &t[17 + n..];
            }
        }
        i += 2 + len;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::decode::tests::doc_with_image;
    use crate::model::dictionary;

    fn from_fn(w: u32, h: u32, mut pixel: impl FnMut(u32, u32) -> [u8; 3]) -> Pixels {
        let all = (0..h).flat_map(|y| (0..w).map(move |x| (x, y)));
        let samples = all.flat_map(|(x, y)| pixel(x, y)).collect();
        Pixels::new(w, h, 3, samples).unwrap()
    }

    /// A JPEG up to its first scan, with these segments and component names.
    fn header(segments: &[(u8, &[u8])], names: &[u8]) -> Vec<u8> {
        let mut frame = vec![8, 0, 8, 0, 8, names.len() as u8];
        frame.extend(names.iter().flat_map(|&name| [name, 0x11, 0]));
        let mut jpeg = vec![0xFF, 0xD8];
        for (marker, data) in segments.iter().copied().chain([(0xC0, &frame[..])]) {
            jpeg.extend([0xFF, marker]);
            jpeg.extend((data.len() as u16 + 2).to_be_bytes());
            jpeg.extend(data);
        }
        jpeg.extend([0xFF, 0xDA]);
        jpeg
    }

    #[test]
    fn colors_are_sure_where_all_hints_agree() {
        let jfif = (0xE0, &b"JFIF\0\x01\x02\0\0\x01\0\x01\0\0"[..]);
        let adobe = |transform: u8| [&b"Adobe\0\x64\0\0\0\0"[..], &[transform]].concat();
        let (rgb, ycc) = (adobe(0), adobe(1));
        let (rgb, ycc) = ((0xEE, &rgb[..]), (0xEE, &ycc[..]));
        let sure = |segments: &[_], names| colors_are_sure(&header(segments, names));
        for (segments, by_number, by_name) in [
            (&[][..], true, false),
            (&[jfif], true, false),
            (&[ycc], true, true),
            (&[jfif, ycc], true, true),
            (&[rgb], false, true),
            (&[jfif, rgb], false, false),
            (&[rgb, jfif], false, false),
        ] {
            assert_eq!(sure(segments, b"\x01\x02\x03"), by_number, "{segments:?}");
            assert_eq!(sure(segments, b"RGB"), by_name, "{segments:?}");
        }
        // Four components, where only 0 and 2 are defined.
        let [k, x, ycck] = [0, 1, 2].map(adobe);
        let [k, x, ycck] = [&k, &x, &ycck].map(|data| (0xEE, &data[..]));
        let cut = (0xEE, &ycck.1[..11]);
        for (segments, three, four) in [
            (&[][..], true, true),
            (&[jfif], true, true),
            (&[k], false, true),
            (&[jfif, k], false, true),
            (&[ycck], true, true),
            (&[ycck, ycck], true, true),
            (&[x], true, false),
            (&[cut], false, false),
            (&[ycck, cut], false, false),
            (&[k, cut], false, false),
            (&[k, ycck], false, false),
            (&[ycck, k], false, false),
        ] {
            assert_eq!(sure(segments, &[1, 2, 3]), three, "{segments:?}");
            assert_eq!(sure(segments, &[1, 2, 3, 4]), four, "{segments:?}");
        }
        // Bytes to fill up, and a marker without a length, change nothing.
        let mut filled = header(&[rgb], b"RGB");
        filled.splice(2..2, [0xFF, 0x01, 0xFF, 0xFF]);
        assert!(colors_are_sure(&filled));
        // Bytes that do not belong there, which may hide a segment.
        // The last one looks like a segment with the next one in it.
        for stray in [&b"stray"[..], &[0xFF, 0x00], &[0xFF, 0x00, 0, 18]] {
            let mut jpeg = header(&[ycc], &[1, 2, 3]);
            assert!(colors_are_sure(&jpeg));
            jpeg.splice(2..2, stray.iter().copied());
            assert!(header_segments(&jpeg).is_none(), "{stray:?}");
            assert!(!colors_are_sure(&jpeg), "{stray:?}");
        }
        // An Adobe segment after the first scan.
        let mut late = header(&[], &[1, 2, 3]);
        late.extend([0, 2, 0x12, 0x34]);
        assert!(colors_are_sure(&late));
        late.extend([&[0xFF, 0xEE, 0, 14], rgb.1].concat());
        assert!(!colors_are_sure(&late));
        // A segment that is longer than the file, or shorter than its length.
        assert!(!colors_are_sure(&header(&[ycc], b"RGB")[..8]));
        assert!(!colors_are_sure(&[0xFF, 0xD8, 0xFF, 0xEE, 0, 1, 0, 0]));
        colors_are_sure(&[]);
    }

    #[test]
    fn parameters_that_say_nothing_new_go() {
        let adobe = |transform: u8| [&b"Adobe\0\x64\0\0\0\0"[..], &[transform]].concat();
        let (rgb, ycc) = (adobe(0), adobe(1));
        let (rgb, ycc) = ((0xEE, &rgb[..]), (0xEE, &ycc[..]));
        let [plain, tagged] = [&[][..], &[ycc]].map(|s| header(s, &[1, 2, 3]));
        let transform = |value: i64| dictionary! { "ColorTransform" => value };
        let goes = |filter: Object, params: Object, jpeg: &[u8]| {
            let set = |dict: &mut Dictionary| {
                dict.set("Filter", filter);
                dict.set("DecodeParms", params);
            };
            let (mut doc, id) = doc_with_image(set, jpeg);
            crate::filters::normalize(&mut doc);
            drop_idle_params(&mut doc);
            !doc.get_object(id)
                .unwrap()
                .as_stream()
                .unwrap()
                .dict
                .has(b"DecodeParms")
        };
        let dct = || Object::from("DCTDecode");
        let written = dictionary! {
            "Blend" => 1, "ColorTransform" => 1, "Colors" => 3, "Columns" => 42,
            "HSamples" => vec![2.into(), 1.into(), 1.into(), 2.into()],
            "QFactor" => 1, "Rows" => 42,
        };
        for jpeg in [&plain, &tagged] {
            assert!(goes(dct(), transform(1).into(), jpeg));
            assert!(goes(dct(), written.clone().into(), jpeg));
            let one = Object::Array(vec![transform(1).into()]);
            assert!(goes(vec![dct()].into(), one, jpeg));
            // They say something, or may do so.
            assert!(!goes(dct(), transform(0).into(), jpeg));
            assert!(!goes(dct(), transform(2).into(), jpeg));
            let other = dictionary! { "ColorTransform" => 1, "Predictor" => 12 };
            assert!(!goes(dct(), other.into(), jpeg));
            let two = vec!["FlateDecode".into(), dct()];
            assert!(!goes(two.into(), transform(1).into(), jpeg));
        }
        // How good the JPEG is to be, whatever it is in and has in it.
        let quality = || dictionary! { "Quality" => 65 };
        let flate_dct = || Object::from(vec!["FlateDecode".into(), dct()]);
        let list = |all: &[Object]| Object::from(all.to_vec());
        let null = Object::Null;
        assert!(goes(dct(), quality().into(), b"?"));
        assert!(goes(
            flate_dct(),
            list(&[null.clone(), quality().into()]),
            b"?"
        ));
        for (filter, params) in [
            (flate_dct(), list(&[quality().into(), null.clone()])),
            (flate_dct(), list(&[transform(1).into(), quality().into()])),
            (flate_dct(), list(&[null.clone(), transform(1).into()])),
            (flate_dct(), list(&[quality().into()])),
            ("FlateDecode".into(), quality().into()),
            ("JPXDecode".into(), quality().into()),
            (dct(), list(&[null, quality().into()])),
        ] {
            assert!(
                !goes(filter.clone(), params.clone(), &plain),
                "{filter:?} {params:?}"
            );
        }
        // With four components it depends on the JPEG, and a 1 there is not
        // what all viewers take for YCCK.
        let adobe = [0u8, 1, 2].map(adobe);
        for (segments, expected) in [
            (&[][..], false),
            (&[(0xEE, &adobe[0][..])], false),
            (&[(0xEE, &adobe[1][..])], false),
            (&[(0xEE, &adobe[2][..])], true),
            (&[(0xEE, &adobe[2][..]), (0xEE, &adobe[0][..])], false),
        ] {
            let jpeg = header(segments, &[1, 2, 3, 4]);
            assert_eq!(goes(dct(), transform(1).into(), &jpeg), expected);
            assert!(!goes(dct(), transform(0).into(), &jpeg));
        }
        // Others that would count then.
        let set = |dict: &mut Dictionary| {
            dict.set("Filter", dct());
            dict.set("DecodeParms", written.clone());
            dict.set("DP", transform(0));
        };
        let (mut doc, id) = doc_with_image(set, &plain);
        crate::filters::normalize(&mut doc);
        drop_idle_params(&mut doc);
        let dict = &doc.get_object(id).unwrap().as_stream().unwrap().dict;
        assert!(dict.has(b"DecodeParms") || !dict.has(b"DP"));
        // A frame that is longer than it says.
        let mut long = header(&[], &[1, 2, 3, 4]);
        let count = long.windows(2).position(|w| w == [0xFF, 0xC0]).unwrap() + 9;
        assert_eq!(long[count], 4);
        long[count] = 3;
        assert!(!goes(dct(), transform(1).into(), &long));
        // They contradict the JPEG, or it is not clear what it has.
        for jpeg in [
            header(&[rgb], b"RGB"),
            header(&[], b"RGB"),
            header(&[], &[1]),
            header(&[], &[1, 2, 3, 4]),
            header(&[ycc], &[1, 2, 3])[..20].to_vec(),
            Vec::new(),
        ] {
            assert!(!goes(dct(), transform(1).into(), &jpeg), "{jpeg:?}");
        }
    }

    #[test]
    fn cmyk_that_viewers_read_differently_is_left_alone() {
        let px: Vec<u8> = (0..64 * 64 * 4).map(|i| (i * 7 % 251) as u8).collect();
        let ycck = Some(smallpeg::AdobeTransform::Ycck);
        let mut jpeg = smallpeg::Encoder::new(100).encode_cmyk(&px, 64, 64, ycck);
        let transform = jpeg.windows(5).position(|w| w == b"Adobe").unwrap() + 11;
        assert_eq!(jpeg[transform], 2);
        for (value, is_recompressed) in [(2, true), (1, false)] {
            jpeg[transform] = value;
            let set = |dict: &mut Dictionary| {
                dict.set("Width", 64i64);
                dict.set("Height", 64i64);
                dict.set("ColorSpace", name("DeviceCMYK"));
                dict.set("Filter", name("DCTDecode"));
            };
            let (doc, _) = doc_with_image(set, &jpeg);
            let info = crate::collect_images(&doc).remove(0);
            let (mut staged, options) = (Staged::default(), CompressOptions::default());
            let outcome = recompress_cmyk_jpeg(&doc, &mut staged, &info, &options);
            let recompressed = matches!(outcome, CmykOutcome::Recompressed { .. });
            assert_eq!(recompressed, is_recompressed, "{value}");
        }
    }

    #[test]
    fn small_marks_and_tints_are_color() {
        // A scan: paper with noise of all colors, and lines of black text.
        let page =
            |w: u32, h: u32, paper: [i32; 3], grain: i32, mark: &dyn Fn(u32, u32) -> bool| {
                let mut state = 1u32;
                let mut noise = || {
                    state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                    (state >> 16) as i32 % (2 * grain + 1) - grain
                };
                let image = from_fn(w, h, |x, y| {
                    let base = if mark(x, y) {
                        [200, 40, 40]
                    } else if y % 20 < 8 && x % 6 < 3 {
                        [30; 3]
                    } else {
                        paper
                    };
                    base.map(|value| (value + noise()).clamp(0, 255) as u8)
                });
                match classify_chroma(&image) {
                    ChromaClass::Gray => "gray",
                    ChromaClass::SmoothColor => "smooth",
                    ChromaClass::SharpColor => "sharp",
                }
            };
        let nothing = |_, _| false;
        let paper = [244; 3];
        assert_eq!(page(1003, 805, paper, 4, &nothing), "gray");
        assert_eq!(page(3, 2, paper, 4, &nothing), "gray");
        // A ring, two pixels wide, and a short line in the last pixels.
        let ring = |x: u32, y: u32| {
            let from = f64::from(x).hypot(f64::from(y) - 400.0);
            (24.0..26.0).contains(&from)
        };
        assert_eq!(page(1003, 805, paper, 4, &ring), "sharp");
        let line = |x: u32, y: u32| x > 995 && y == 804;
        assert_eq!(page(1003, 805, paper, 4, &line), "sharp");
        // Next to nothing at the edges, where only one line is left for a block.
        for (w, h) in [(1001, 8), (8, 1001)] {
            let image = from_fn(w, h, |x, y| {
                [if x.max(y) == 1000 { 214 } else { 200 }, 200, 200]
            });
            assert!(matches!(color_seen(&image), Seen::Nothing));
        }
        // Paper that is not white, by much and by next to nothing.
        assert_eq!(page(1003, 805, [251, 246, 240], 0, &nothing), "smooth");
        assert_eq!(page(1003, 805, [246, 244, 241], 1, &nothing), "gray");
    }

    #[test]
    fn a_pale_box_on_white_paper_is_color() {
        // The box takes up a tenth of the page, which has lines of text.
        let kind = |color: [u8; 3]| {
            let image = from_fn(803, 1001, |x, y| match (x, y) {
                _ if y % 40 < 20 && x % 15 < 3 => [30; 3],
                (200..600, 300..500) => color,
                _ => [255; 3],
            });
            classify_chroma(&image)
        };
        for color in [
            [244, 255, 244],
            [255, 251, 245],
            [255, 245, 245],
            [243, 249, 255],
        ] {
            assert!(matches!(kind(color), ChromaClass::SmoothColor), "{color:?}");
        }
        // Every other row of a table, and one of its lines marked.
        for rows in [2, 10] {
            let image = from_fn(803, 1001, |_, y| match y / 32 % rows {
                1 => [243, 255, 243],
                _ => [255; 3],
            });
            let kind = classify_chroma(&image);
            assert!(matches!(kind, ChromaClass::SmoothColor), "{rows}");
        }
        for color in [[244; 3], [255, 252, 250]] {
            assert!(matches!(kind(color), ChromaClass::Gray), "{color:?}");
        }
    }

    #[test]
    fn non_baseline_huffman_symbols_are_rejected() {
        // A sharp black/white pattern at quality 100 (quant value 1).
        let px: Vec<u8> = (0..64 * 64)
            .map(|i| if (i / 4 + i / 256) % 2 == 0 { 0 } else { 255 })
            .collect();
        let raw = smallpeg::Encoder::new(80)
            .progressive(false)
            .quant_preset(smallpeg::QuantPreset::AnnexK)
            .encode_gray(&px, 64, 64);
        assert!(huffman_symbols_baseline(&raw));
        // Hand-made DHT with AC symbol 0x0B (size 11): refused.
        let mut bad = vec![0xFF, 0xD8, 0xFF, 0xC4, 0x00, 0x14, 0x10];
        bad.extend([1u8].iter().chain([0u8; 15].iter()));
        bad.push(0x0B);
        bad.extend([0xFF, 0xDA, 0x00, 0x02]);
        assert!(!huffman_symbols_baseline(&bad));
        bad[23] = 0x0A;
        assert!(huffman_symbols_baseline(&bad));
    }

    /// macOS shows some RGB files in other colors if the components are
    /// numbered 1, 2, 3 instead of 0, 1, 2.
    #[test]
    fn optimizing_keeps_the_component_ids() {
        for ids in [[0, 1, 2], *b"RGB"] {
            optimizing_keeps(ids);
        }
    }

    fn optimizing_keeps(new_ids: [u8; 3]) {
        let px: Vec<u8> = (0..32 * 32 * 3).map(|i| (i * 7 % 251) as u8).collect();
        let mut jpeg = smallpeg::Encoder::new(80)
            .progressive(false)
            .encode_rgb(&px, 32, 32);
        let find = |jpeg: &[u8], marker| jpeg.windows(2).position(|w| w == [0xFF, marker]);
        let ids = |jpeg: &[u8]| {
            let frame = find(jpeg, 0xC0).unwrap() + 10;
            let scan = find(jpeg, 0xDA).unwrap() + 5;
            [0, 1, 2].map(|i| (jpeg[frame + i * 3], jpeg[scan + i * 2]))
        };
        assert_eq!(ids(&jpeg), [(1, 1), (2, 2), (3, 3)]);
        let (frame, scan) = (find(&jpeg, 0xC0).unwrap(), find(&jpeg, 0xDA).unwrap());
        for (i, id) in new_ids.into_iter().enumerate() {
            jpeg[frame + 10 + i * 3] = id;
            jpeg[scan + 5 + i * 2] = id;
        }
        // The Huffman tables twice, so that there is something to save.
        let tables = find(&jpeg, 0xC4).unwrap();
        let len = usize::from(u16::from_be_bytes([jpeg[tables + 2], jpeg[tables + 3]]));
        let again = jpeg[tables..tables + 2 + len].to_vec();
        jpeg.splice(tables..tables, again);

        let (mut doc, id) = doc_with_image(|d| d.set("Filter", "DCTDecode"), &jpeg);
        let info = crate::collect_images(&doc).remove(0);
        let mut staged = Staged::default();
        assert!(try_lossless_jpeg_optimize(&doc, &mut staged, &info).is_some());
        staged.apply(&mut doc);
        let after = &doc.get_object(id).unwrap().as_stream().unwrap().content;
        assert!(after.len() < jpeg.len());
        assert_eq!(ids(after), new_ids.map(|id| (id, id)));
        assert!(is_same_picture(&jpeg, after));

        // Some viewers go by the order in the scan, not by the names.
        let mut swapped = jpeg.clone();
        let scan = find(&swapped, 0xDA).unwrap() + 5;
        swapped.swap(scan, scan + 2);
        swapped.swap(scan + 1, scan + 3);
        let (doc, _) = doc_with_image(|d| d.set("Filter", "DCTDecode"), &swapped);
        assert!(try_lossless_jpeg_optimize(&doc, &mut Staged::default(), &info).is_none());
        assert!(!scans_are_in_order(&swapped) && !colors_are_sure(&swapped));
        assert!(scans_are_in_order(&jpeg));

        // Without the stray bytes, viewers might find other segments.
        jpeg.splice(2..2, *b"\xFF\0\0\x04");
        let (doc, _) = doc_with_image(|d| d.set("Filter", "DCTDecode"), &jpeg);
        assert!(try_lossless_jpeg_optimize(&doc, &mut Staged::default(), &info).is_none());
    }

    #[test]
    fn jpeg_metadata_is_stripped_losslessly_and_only_on_request() {
        let px: Vec<u8> = (0..32 * 32 * 3).map(|i| (i * 7 % 251) as u8).collect();
        let clean = smallpeg::Encoder::new(80).encode_rgb(&px, 32, 32);
        // An EXIF segment carrying a GPS-looking payload and a blank
        // thumbnail-sized tail (so the Flate-wrapped copy really deflates).
        let mut payload = b"Exif\0\0MM\0*GPS 35.6812N 139.7671E".to_vec();
        payload.resize(4000, 0);
        let mut tagged = clean[..2].to_vec();
        tagged.extend([0xFF, 0xE1]);
        tagged.extend(((payload.len() + 2) as u16).to_be_bytes());
        tagged.extend(&payload);
        tagged.extend(&clean[2..]);
        let (mut doc, plain) = doc_with_image(|d| d.set("Filter", "DCTDecode"), &tagged);
        let mut wd = doc
            .get_object(plain)
            .unwrap()
            .as_stream()
            .unwrap()
            .dict
            .clone();
        wd.remove(b"Filter");
        let mut ws = Stream::new(wd.clone(), tagged.clone());
        crate::filters::compress(&mut ws);
        assert!(ws.content.len() < tagged.len(), "deflated");
        ws.dict.set(
            "Filter",
            Object::Array(vec!["FlateDecode".into(), "DCTDecode".into()]),
        );
        let wrapped = doc.add_object(ws);
        let untouched = doc.add_object(Stream::new(
            {
                let mut d = wd.clone();
                d.set("Filter", "DCTDecode");
                d
            },
            clean.clone(),
        ));

        let inflate_unless_bare = |s: &Stream| match s.dict.get(b"Filter").unwrap() {
            Object::Name(_) => s.content.clone(),
            _ => inflate_dct_wrapper(s).unwrap(),
        };
        let stripped = strip_jpeg_metadata(&mut doc);
        assert_eq!((stripped.images, stripped.unsure), (2, 0));
        assert!(stripped.saved > 0);
        let get = |id| doc.get_object(id).unwrap().as_stream().unwrap().clone();
        for id in [plain, wrapped] {
            let s = get(id);
            let jpeg = inflate_unless_bare(&s);
            assert!(!jpeg.windows(4).any(|w| w == b"Exif"), "EXIF gone");
            let a = smallpeg::decode_jpeg(&jpeg).unwrap();
            let b = smallpeg::decode_jpeg(&tagged).unwrap();
            assert_eq!(a.pixels, b.pixels, "pixels unchanged");
        }
        assert_eq!(get(untouched).content, clean, "no metadata: left as is");
    }

    /// A JPEG and the same with a segment of metadata.
    fn with_and_without_metadata(side: u32, noisy: bool) -> (Vec<u8>, Vec<u8>) {
        let sample = |i: u32| if noisy { (i * 7 % 251) as u8 } else { 200 };
        let px: Vec<u8> = (0..side * side * 3).map(sample).collect();
        let clean = smallpeg::Encoder::new(80).encode_rgb(&px, side, side);
        let exif = b"Exif\0\0MM\0*GPS 35.6812N 139.7671E";
        let segment = [&[0xFF, 0xE1, 0, exif.len() as u8 + 2], &exif[..]].concat();
        let tagged = [&clean[..2], &segment, &clean[2..]].concat();
        (tagged, clean)
    }

    fn name(name: &str) -> Object {
        Object::Name(name.as_bytes().to_vec())
    }

    fn list(items: &[Object]) -> Object {
        Object::Array(items.to_vec())
    }

    fn one(key: &str, value: Object) -> Object {
        let mut dict = Dictionary::new();
        dict.set(key, value);
        Object::Dictionary(dict)
    }

    /// (images, unsure) and the stream after stripping.
    fn strip(entries: &[(&str, Object)], content: &[u8]) -> ([usize; 2], Stream) {
        let set = |dict: &mut Dictionary| {
            for (key, value) in entries {
                dict.set(*key, value.clone());
            }
        };
        let (mut doc, id) = doc_with_image(set, content);
        let done = strip_jpeg_metadata(&mut doc);
        let stream = doc.get_object(id).unwrap().as_stream().unwrap().clone();
        let saved = content.len() as i64 - stream.content.len() as i64;
        assert_eq!(done.saved, saved);
        assert_eq!(
            stream.dict.get(b"Length").and_then(Object::as_i64).ok(),
            Some(stream.content.len() as i64)
        );
        ([done.images, done.unsure], stream)
    }

    #[test]
    fn metadata_goes_and_parameters_stay_as_they_are() {
        let (tagged, clean) = with_and_without_metadata(32, true);
        let dct = || name("DCTDecode");
        let both = || list(&[name("FlateDecode"), dct()]);
        let transform = || one("ColorTransform", 0i64.into());
        let nested = || one("X", list(&[1i64.into()]));
        // Viewers read these differently, so they are not to change.
        for (filter, params) in [
            (dct(), transform()),
            (list(&[dct()]), list(&[transform()])),
            (list(&[dct()]), transform()),
            (name("DCT"), nested()),
            (list(&[dct(), Object::Null]), Object::Null),
            (both(), list(&[Object::Null, transform()])),
            (both(), transform()),
            (both(), list(&[one("Predictor", 1i64.into()), Object::Null])),
        ] {
            let is_wrapped = filter == both();
            let content = if is_wrapped {
                flate(&tagged)
            } else {
                tagged.clone()
            };
            let entries = [("Filter", filter), ("DecodeParms", params)];
            let (done, stream) = strip(&entries, &content);
            assert_eq!(done, [1, 0], "{entries:?}");
            for (key, value) in &entries {
                assert_eq!(stream.dict.get(key.as_bytes()).ok(), Some(value));
            }
            let jpeg = if is_wrapped {
                miniz_oxide::inflate::decompress_to_vec_zlib(&stream.content).unwrap()
            } else {
                stream.content
            };
            assert_eq!(jpeg, clean, "{entries:?}");
        }
    }

    #[test]
    fn metadata_goes_from_jpegs_inside_filters() {
        let dct = || name("DCTDecode");
        let flate_dct = || list(&[name("FlateDecode"), dct()]);
        let twice = || list(&[name("FlateDecode"), name("FlateDecode"), dct()]);
        let (noisy, clean_noisy) = with_and_without_metadata(32, true);
        let (flat, clean_flat) = with_and_without_metadata(512, false);
        for (filter, content, clean) in [
            (flate_dct(), flate(&flat), &clean_flat),
            (twice(), flate(&flate(&flat)), &clean_flat),
            (flate_dct(), flate(&noisy), &clean_noisy),
            (twice(), flate(&flate(&noisy)), &clean_noisy),
        ] {
            let (done, stream) = strip(&[("Filter", filter)], &content);
            assert_eq!(done, [1, 0]);
            assert!(!stream.dict.has(b"DecodeParms"));
            assert_eq!(stream.dict.get(b"Filter").unwrap(), &flate_dct());
            let jpeg = miniz_oxide::inflate::decompress_to_vec_zlib(&stream.content);
            assert_eq!(&jpeg.unwrap(), clean);
        }
    }

    #[test]
    fn the_picture_stays_when_metadata_goes() {
        let dct = || name("DCTDecode");
        let (tagged, clean) = with_and_without_metadata(64, true);
        let scan = clean.windows(2).position(|w| w == [0xFF, 0xDA]).unwrap() + 14;
        let put = |at: usize, what: &[u8]| [&clean[..at], what, &clean[at..]].concat();
        // Damage that looks like an end, or like a segment, in the image data.
        for damaged in [
            put(scan + 200, &[0xFF, 0xD9]),
            put(scan + 200, &[0xFF, 0xE1, 0, 40]),
            put(2, &[0xFF, 0xD9]),
        ] {
            let (done, stream) = strip(&[("Filter", dct())], &damaged);
            assert_eq!((done, stream.content), ([0, 1], damaged));
        }
        // Four components.
        let cmyk: Vec<u8> = (0..32 * 32 * 4).map(|i| (i * 7 % 251) as u8).collect();
        let cmyk = smallpeg::Encoder::new(80).encode_cmyk(&cmyk, 32, 32, None);
        let with_note = [&cmyk[..2], b"\xFF\xFE\0\x06note", &cmyk[2..]].concat();
        let (done, stream) = strip(&[("Filter", dct())], &with_note);
        assert_eq!((done, stream.content), ([1, 0], cmyk));
        // Stray bytes, which may hide a segment from some viewers.
        let stray = [&tagged[..2], b"\xFF\0\0\x04", &tagged[2..]].concat();
        assert_eq!(strip(&[("Filter", dct())], &stray).0, [0, 1]);
        // Any APP14 segment counts for some viewers if there are parameters.
        let app14 = put(2, b"\xFF\xEE\0\x06note");
        let params = ("DecodeParms", one("ColorTransform", 0i64.into()));
        let with_params = [("Filter", dct()), params];
        assert_eq!(strip(&with_params, &app14).0, [0, 1]);
        assert_eq!(strip(&with_params, &tagged).0, [1, 0]);
        assert_eq!(strip(&[("Filter", dct())], &app14).0, [1, 0]);
        // Attached files stay, and long lists of filters are not looked at.
        let attached = [("Filter", dct()), ("Type", name("EmbeddedFile"))];
        assert_eq!(strip(&attached, &tagged).0, [0, 0]);
        let long = list(&vec![name("A"); MAX_FILTERS + 1]);
        assert_eq!(strip(&[("Filter", long)], &tagged).0, [0, 1]);
    }

    #[test]
    fn jpegs_that_may_keep_metadata_are_told() {
        let (tagged, clean) = with_and_without_metadata(32, true);
        let dct = || name("DCTDecode");
        let flate_name = || name("FlateDecode");
        let both = || list(&[flate_name(), dct()]);
        let transform = || one("ColorTransform", 0i64.into());
        let nulls = |last| list(&[Object::Null, Object::Null, last]);
        let wrapped = flate(&tagged);
        // Left alone.
        for (entries, content) in [
            (vec![("Filter", dct())], &tagged[..60]),
            (vec![("Filter", list(&[name("Unknown"), dct()]))], &tagged),
            (vec![("Filter", list(&[dct(), name("Crypt")]))], &tagged),
            (vec![("Filter", both()), ("DP", transform())], &wrapped),
            (
                vec![
                    ("Filter", list(&[flate_name(), flate_name(), dct()])),
                    ("DecodeParms", nulls(transform())),
                ],
                &flate(&wrapped),
            ),
        ] {
            let (done, stream) = strip(&entries, content);
            assert_eq!(done, [0, 1], "{entries:?}");
            assert_eq!(stream.content, content);
        }
        // Damaged so that it seems to end before the image.
        let ends = [&clean[..2], &[0xFF, 0xD9], &clean[2..]].concat();
        let (done, stream) = strip(&[("Filter", dct())], &ends);
        assert_eq!((done, stream.content), ([0, 1], ends));
        // Without the marker at the end.
        let cut = |jpeg: &[u8]| jpeg[..jpeg.len() - 2].to_vec();
        let (done, stream) = strip(&[("Filter", dct())], &cut(&tagged));
        assert_eq!((done, stream.content), ([0, 1], cut(&tagged)));
        let (done, _) = strip(&[("Filter", dct())], &cut(&clean));
        assert_eq!(done, [0, 1]);
        // A predictor that would not fit new content.
        let predicted: Vec<u8> = [&[0], &tagged[..]].concat();
        let params = one("Predictor", 12i64.into());
        let Object::Dictionary(mut params) = params else {
            unreachable!()
        };
        params.set("Columns", tagged.len() as i64);
        let params = list(&[Object::Dictionary(params), Object::Null]);
        let entries = [("Filter", both()), ("DecodeParms", params)];
        assert_eq!(strip(&entries, &flate(&predicted)).0, [0, 1]);
    }

    #[test]
    fn little_data_does_not_take_long_to_look_through() {
        // One that holds much more than a JPEG could.
        let twice = || list(&[name("FlateDecode"), name("FlateDecode"), name("DCTDecode")]);
        let (mut jpeg, _) = with_and_without_metadata(32, true);
        jpeg.resize(20 << 20, 0);
        let bomb = flate(&flate(&jpeg));
        assert_eq!(strip(&[("Filter", twice())], &bomb).0, [0, 1]);
        // Each of these holds 60 MB, most of it after the image.
        let mut state = 1u32;
        let noise = std::iter::repeat_with(|| {
            state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (state >> 16) as u8
        });
        jpeg.extend(noise.take(1 << 20));
        jpeg.resize(60 << 20, 0);
        let bomb = flate(&jpeg);
        let once = [name("FlateDecode"), name("DCTDecode")];
        let mut doc = Document::with_version("1.5");
        for _ in 0..30 {
            let mut dict = Dictionary::new();
            dict.set("Filter", list(&once));
            doc.add_object(Stream::new(dict, bomb.clone()));
        }
        let stripped = strip_jpeg_metadata(&mut doc);
        let read = MAX_PASS_BYTES / (60 << 20);
        assert!((1..=read).contains(&stripped.images));
        assert_eq!(stripped.images + stripped.unsure, 30);
    }
}
