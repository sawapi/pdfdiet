//! Resampling and re-encoding images: premultiplied soft-mask pairs,
//! two-color and bilevel images, lossless candidates, and filling pixels
//! hidden under a soft mask.

use std::collections::{HashMap, HashSet};

use crate::model::{Dictionary, Document, Object, ObjectId, Stream, StringFormat};
use crate::pixels::Pixels;

use crate::ccitt;
use crate::decode::{colorspace_components, decode_samples, indexed_palette};
use crate::filters::{NAME, written_len};
use crate::images::{ImageInfo, target_size};
use crate::jpeg::{ChromaClass, classify_chroma, encode_jpeg};
use crate::limits::MAX_INFLATE;
use crate::parallel::Reads;
use crate::{CompressOptions, CompressStats, dict_int, filter_names, resolve};

/// Downsample and recompress premultiplied-alpha (/Matte) pairs as pairs.
///
/// matte_bound explains the constraint: the parent keeps the mask's exact
/// dimensions and its own color components. Both halves are therefore
/// resampled to the same size (taken from the parent's measured DPI) with
/// the same filter, and the parent is never turned into gray. Resampling is
/// linear and premultiplied samples are linear in alpha (c' = m + a(c - m)),
/// so the resampled pair is premultiplied consistently.
///
/// A pair is only taken when nothing else can disturb it: the mask belongs
/// to this one parent, both decode as 8-bit gray/RGB samples of equal size,
/// and /Matte has one number per parent component. When resampled, both
/// halves are rewritten and the pair as a whole must shrink; otherwise each
/// half is replaced only when it shrinks on its own. Returns what happened
/// to each half it decided on, so the main loop neither touches nor
/// re-reports them; images of pairs it could not take fall through to the
/// main loop unchanged (and are refused there by decode_image).
pub(crate) fn recompress_matte_pairs(
    doc: &mut Document,
    images: &[ImageInfo],
    lookups: &HashSet<ObjectId>,
    opts: &CompressOptions,
    stats: &mut CompressStats,
) -> HashMap<ObjectId, MatteHalf> {
    // How many images point at each soft mask: a shared mask cannot change
    // size without breaking its other parents.
    let mut mask_refs: HashMap<ObjectId, usize> = HashMap::new();
    for obj in doc.objects.values() {
        if let Object::Stream(s) = obj
            && let Ok(Object::Reference(sid)) = s.dict.get(b"SMask")
        {
            *mask_refs.entry(*sid).or_default() += 1;
        }
    }
    // Whether an image is a pair's parent depends only on keys no pair
    // rewrites (/Matte, /SMask, /Mask) and on mask_refs, so it is decided
    // up front. Pairs run on several threads, in batches that give the
    // same result as one after another (see parallel::batches): a pair
    // writes its two halves and may read anything they refer to.
    let pair_mask: Vec<Option<ObjectId>> = images
        .iter()
        .map(|info| matte_pair_mask(doc, info.id, &mask_refs))
        // A mask that is also a lookup table must keep its bytes.
        .map(|mask| mask.filter(|m| !lookups.contains(m)))
        .collect();
    let units: Vec<usize> = (0..images.len())
        .filter(|&i| pair_mask[i].is_some())
        .collect();
    let limit = crate::parallel::REACH_LIMIT;
    let batches = crate::parallel::batches(
        &units,
        |i| {
            let mask = pair_mask[i].expect("a pair");
            match (
                crate::parallel::reachable(doc, images[i].id, limit),
                crate::parallel::reachable(doc, mask, limit),
            ) {
                (Reads::Objects(mut a), Reads::Objects(b)) => {
                    a.extend(b);
                    Reads::Objects(a)
                }
                _ => Reads::Everything,
            }
        },
        |i| vec![images[i].id, pair_mask[i].expect("a pair")],
    );
    let mut done = HashMap::new();
    for batch in batches {
        let snapshot: &Document = doc;
        let outcomes = crate::parallel::map_bounded(
            &batch,
            |i| crate::work_pixels(snapshot, &images[i]),
            |i| matte_pair(snapshot, &images[i], opts, &mask_refs),
        );
        for outcome in outcomes {
            outcome.staged.apply(doc);
            stats.log.extend(outcome.log);
            stats.stream_bytes_saved += outcome.saved;
            stats.images_recompressed += outcome.recompressed;
            done.extend(outcome.done);
        }
    }
    done
}

/// What recompress_matte_pairs did with one parent image and its mask.
#[derive(Default)]
struct PairOutcome {
    log: Vec<String>,
    saved: i64,
    recompressed: usize,
    done: Vec<(ObjectId, MatteHalf)>,
    staged: Staged,
}

/// One /Matte pair, if `info` is the parent of one; reads the document only.
fn matte_pair(
    doc: &Document,
    info: &ImageInfo,
    opts: &CompressOptions,
    mask_refs: &HashMap<ObjectId, usize>,
) -> PairOutcome {
    let mut out = PairOutcome::default();
    let Some(mask_id) = matte_pair_mask(doc, info.id, mask_refs) else {
        return out;
    };
    let (Ok(Object::Stream(parent_stream)), Ok(Object::Stream(mask_stream))) =
        (doc.get_object(info.id), doc.get_object(mask_id))
    else {
        return out;
    };
    let (Ok(parent), Ok(mask)) = (decode_samples(doc, info.id), decode_samples(doc, mask_id))
    else {
        return out;
    };
    if !mask.is_gray()
        || matte_len(doc, mask_id) != Some(parent.channels)
        || (parent.width, parent.height) != (mask.width, mask.height)
        || parent.width as i64 != info.width
        || parent.height as i64 != info.height
    {
        return out;
    }
    let (w, h) = target_size(info, opts);
    let resized = (w, h) != (parent.width, parent.height);
    let (parent, mask) = if resized {
        (resize_image(&parent, w, h), resize_image(&mask, w, h))
    } else {
        (parent, mask)
    };
    let sharp = !parent.is_gray() && matches!(classify_chroma(&parent), ChromaClass::SharpColor);
    let (Some(new_parent), Some(new_mask)) = (
        smallest_encoding(&parent, opts.jpeg_quality, sharp),
        smallest_encoding(&mask, opts.jpeg_quality, false),
    ) else {
        return out;
    };
    // What each half has to beat. (Of a resized pair, the halves together.)
    let size =
        |stream, samples: &[u8], (data, filter): &(Vec<u8>, Option<&[u8]>)| match is_written_form(
            stream, samples, *filter,
        ) {
            true => stream.content.len(),
            false => written_len(stream, data.len()),
        };
    let (parent_len, mask_len) = match resized {
        true => {
            let after = new_parent.0.len() + new_mask.0.len();
            (
                written_len(parent_stream, after),
                written_len(mask_stream, after),
            )
        }
        false => (
            size(parent_stream, &parent.samples, &new_parent),
            size(mask_stream, &mask.samples, &new_mask),
        ),
    };
    let halves = [
        (info.id, parent_stream, parent_len, new_parent),
        (mask_id, mask_stream, mask_len, new_mask),
    ];
    let keep: Vec<bool> = if resized {
        let after = halves[0].3.0.len() + halves[1].3.0.len();
        let before = parent_len + mask_len;
        if after >= before {
            out.log.push(format!(
                "keep obj {} {} and its /Matte mask {} {}: downsampled pair {} >= original {}",
                info.id.0, info.id.1, mask_id.0, mask_id.1, after, before
            ));
            out.done.push((info.id, MatteHalf::Kept));
            out.done.push((mask_id, MatteHalf::Kept));
            return out;
        }
        vec![true, true]
    } else {
        halves
            .iter()
            .map(|(_, _, from, (data, _))| data.len() < *from)
            .collect()
    };
    for ((id, stream, from, (data, filter)), write) in halves.into_iter().zip(keep) {
        if !write {
            out.log.push(format!(
                "keep obj {} {}: /Matte pair half, re-encode {} >= original {}",
                id.0,
                id.1,
                data.len(),
                from
            ));
            out.done.push((id, MatteHalf::Kept));
            continue;
        }
        let from = stream.content.len();
        let Some(stream) = out.staged.stream(doc, id) else {
            continue;
        };
        // ColorSpace stays (components are unchanged), and so do /Matte
        // and /SMask: the pair still refers to each other the same way.
        let dict = &mut stream.dict;
        dict.remove(b"DecodeParms");
        dict.remove(b"Decode");
        dict.set("Width", w as i64);
        dict.set("Height", h as i64);
        dict.set("BitsPerComponent", 8i64);
        match filter {
            Some(f) => dict.set("Filter", Object::Name(f.to_vec())),
            None => {
                dict.remove(b"Filter");
            }
        }
        dict.set("Length", data.len() as i64);
        let to = data.len();
        stream.set_content(data);
        stream.allows_compression = false;
        out.log.push(format!(
            "obj {} {}: {} -> {} bytes{} [matte pair{}]",
            id.0,
            id.1,
            from,
            to,
            if resized {
                format!(" (downsampled to {w}x{h})")
            } else {
                String::new()
            },
            if filter == Some(b"FlateDecode".as_slice()) {
                ", flate"
            } else {
                ""
            }
        ));
        out.saved += from as i64 - to as i64;
        out.recompressed += 1;
        out.done.push((id, MatteHalf::Written));
    }
    out
}

/// Stream replacements computed against an unchanged document and written
/// back afterwards, so that images can be processed on several threads.
#[derive(Default)]
pub(crate) struct Staged(Vec<(ObjectId, Stream)>);

impl Staged {
    /// A copy of stream `id` to modify in place of the original.
    pub(crate) fn stream(&mut self, doc: &Document, id: ObjectId) -> Option<&mut Stream> {
        let Some(Object::Stream(s)) = doc.objects.get(&id) else {
            return None;
        };
        self.0.push((id, s.clone()));
        self.0.last_mut().map(|(_, s)| s)
    }

    /// Write the replacements into the document.
    pub(crate) fn apply(self, doc: &mut Document) {
        for (id, s) in self.0 {
            doc.objects.insert(id, Object::Stream(s));
        }
    }
}

/// What recompress_matte_pairs did with one half of a pair.
pub(crate) enum MatteHalf {
    /// Resampled and/or re-encoded.
    Written,
    /// Considered and deliberately left as it is (re-encoding did not win).
    Kept,
}

/// The soft mask of `parent` if the two form a /Matte pair that
/// recompress_matte_pairs may resample: the mask carries /Matte, is used by
/// this parent alone, and neither side has further masking of its own.
fn matte_pair_mask(
    doc: &Document,
    parent: ObjectId,
    mask_refs: &HashMap<ObjectId, usize>,
) -> Option<ObjectId> {
    let Ok(Object::Stream(p)) = doc.get_object(parent) else {
        return None;
    };
    if p.dict.get(b"Matte").is_ok() {
        return None;
    }
    let Ok(Object::Reference(mask_id)) = p.dict.get(b"SMask") else {
        return None;
    };
    let Ok(Object::Stream(m)) = doc.get_object(*mask_id) else {
        return None;
    };
    let ok = m.dict.get(b"Matte").is_ok()
        && mask_refs.get(mask_id) == Some(&1)
        && m.dict.get(b"SMask").is_err()
        && m.dict.get(b"Mask").is_err();
    ok.then_some(*mask_id)
}

/// Number of entries in a mask's /Matte array, if every one is a number.
fn matte_len(doc: &Document, mask: ObjectId) -> Option<u8> {
    let Ok(Object::Stream(m)) = doc.get_object(mask) else {
        return None;
    };
    let Ok(Object::Array(a)) = m.dict.get(b"Matte").and_then(|o| resolve(doc, o)) else {
        return None;
    };
    a.iter()
        .all(|o| matches!(o, Object::Integer(_) | Object::Real(_)))
        .then(|| u8::try_from(a.len()).ok())
        .flatten()
}

/// The smaller of a JPEG and a lossless encoding (Flate, or unfiltered if
/// that does not help) of 8-bit samples, with the /Filter it needs.
pub(crate) fn smallest_encoding(
    img: &Pixels,
    quality: u8,
    sharp_chroma: bool,
) -> Option<(Vec<u8>, Option<&'static [u8]>)> {
    let lossless = flate_or_raw(img.samples.clone());
    match encode_jpeg(img, quality, sharp_chroma) {
        Some(jpeg) if jpeg.len() < lossless.0.len() => Some((jpeg, Some(b"DCTDecode"))),
        _ => Some(lossless),
    }
}

/// Lanczos3 downsampling via smallpeg's zero-dependency resampler (kept in
/// the same crate family as the encoder).
pub(crate) fn resize_image(img: &Pixels, new_w: u32, new_h: u32) -> Pixels {
    let resize = match img.is_gray() {
        true => smallpeg::resize_gray,
        false => smallpeg::resize_rgb,
    };
    let samples = resize(&img.samples, img.width, img.height, new_w, new_h);
    Pixels::new(new_w, new_h, img.channels, samples).unwrap_or_else(|| img.clone())
}

pub(crate) enum TwoColor {
    Recompressed {
        to: usize,
    },
    /// Two colors, but the lossless encoding did not beat the stored bytes;
    /// left exactly as it is (lossy recompression would only blur it). Both
    /// sizes include what the dictionary has for the encoding.
    Larger {
        to: usize,
        from: usize,
    },
    MoreColors,
}

/// Whether the pixels have at most two colors.
pub(crate) fn has_two_colors(img: &Pixels) -> bool {
    let mut pixels = img.samples.chunks_exact(img.channels.into());
    let Some(first) = pixels.next() else {
        return true;
    };
    let second = pixels.find(|p| *p != first);
    second.is_none_or(|second| pixels.all(|p| p == first || p == second))
}

/// Re-encode an image whose decoded pixels take at most two colors
/// losslessly, at its own resolution, with Flate; nothing is resampled or
/// JPEG-encoded, so a QR code or binarized line art keeps every edge.
///
/// Gray images whose samples are only 0 and 255 keep their samples as they
/// are (they may be soft masks, which must stay DeviceGray). Any other pair
/// becomes one 8-bit index per pixel under [/Indexed base 1 <palette>], the
/// palette holding both colors exactly in the image's own color space (the
/// Indexed base when it already was a palette image); a soft mask never
/// gets a palette.
///
/// Samples stay 8-bit on purpose. Packing to 1 bit (and CCITT G4) would be
/// smaller still, but some viewers render 1-bit images through a different,
/// smoothing path: a 1-bit QR code drawn small came out visibly softer than
/// the 8-bit original, and failed to decode at one zoom level where the
/// original did. Flate on runs of identical bytes is small anyway.
pub(crate) fn recompress_two_color(
    doc: &Document,
    staged: &mut Staged,
    info: &ImageInfo,
    img: &Pixels,
    is_soft_mask: bool,
) -> TwoColor {
    let (raw, c) = (&img.samples, usize::from(img.channels));
    let mut colors: Vec<&[u8]> = Vec::with_capacity(2);
    for px in raw.chunks_exact(c) {
        if !colors.contains(&px) {
            if colors.len() == 2 {
                return TwoColor::MoreColors;
            }
            colors.push(px);
        }
    }
    let plain_gray = c == 1 && colors.iter().all(|p| p[0] == 0 || p[0] == 255);
    if is_soft_mask && !plain_gray {
        return TwoColor::MoreColors;
    }
    let Ok(Object::Stream(s)) = doc.get_object(info.id) else {
        return TwoColor::MoreColors;
    };
    let (base, had_palette) = {
        match indexed_palette(doc, &s.dict) {
            Ok(Some((comps, _, base))) if comps as usize == c => (base, true),
            Ok(None) if colorspace_components(doc, &s.dict) == Some(c as u8) => {
                match s.dict.get(b"ColorSpace") {
                    Ok(cs) => (cs.clone(), false),
                    Err(_) => return TwoColor::MoreColors,
                }
            }
            _ => return TwoColor::MoreColors,
        }
    };
    let (samples, colorspace) = if plain_gray {
        (raw.to_vec(), base)
    } else {
        let palette: Vec<u8> = (0..2)
            .flat_map(|i| colors[i.min(colors.len() - 1)].to_vec())
            .collect();
        let indices = raw
            .chunks_exact(c)
            .map(|px| u8::from(px != colors[0]))
            .collect();
        let cs = Object::Array(vec![
            Object::Name(b"Indexed".to_vec()),
            base,
            1.into(),
            Object::String(palette, StringFormat::Hexadecimal),
        ]);
        (indices, cs)
    };
    let (data, filter) = flate_or_raw(samples);
    // For an image of a few pixels, what the dictionary gets and loses counts:
    // a palette can take more than it saves.
    let palette = match plain_gray || had_palette {
        true => 0,
        false => "[/Indexed  1<>]".len() + 2 * 2 * c,
    };
    let to = data.len() + palette + if filter.is_some() { NAME } else { 0 };
    let from = match plain_gray && is_written_form(s, raw, filter) {
        true => s.content.len(),
        false => written_len(s, to),
    };
    let is_compressed = s.dict.has(b"Filter") || from < s.content.len();
    let from = from + if is_compressed { NAME } else { 0 };
    if to >= from {
        return TwoColor::Larger { to, from };
    }
    let Some(stream) = staged.stream(doc, info.id) else {
        return TwoColor::MoreColors;
    };
    let dict = &mut stream.dict;
    dict.set("Width", img.width as i64);
    dict.set("Height", img.height as i64);
    dict.set("ColorSpace", colorspace);
    dict.set("BitsPerComponent", 8i64);
    dict.remove(b"Decode");
    dict.remove(b"DecodeParms");
    match filter {
        Some(f) => dict.set("Filter", Object::Name(f.to_vec())),
        None => {
            dict.remove(b"Filter");
        }
    }
    dict.set("Length", data.len() as i64);
    let to = data.len();
    stream.set_content(data);
    stream.allows_compression = false;
    TwoColor::Recompressed { to }
}

/// Whether `samples`, compressed with `filter`, are what the file gets anyway
/// for a stream that has them without a filter. Then there is nothing to
/// compare, and using them saves compressing them again.
fn is_written_form(stream: &Stream, samples: &[u8], filter: Option<&[u8]>) -> bool {
    filter == Some(b"FlateDecode")
        && !stream.dict.has(b"Filter")
        && stream.content.starts_with(samples)
}

/// Flate-compress samples (or leave them unfiltered when Flate does not
/// help), with the /Filter they need.
fn flate_or_raw(samples: Vec<u8>) -> (Vec<u8>, Option<&'static [u8]>) {
    let mut flate = Stream::new(Dictionary::new(), samples);
    crate::filters::compress(&mut flate);
    let filter: Option<&'static [u8]> = flate.dict.get(b"Filter").is_ok().then_some(b"FlateDecode");
    (flate.content, filter)
}

/// What a mask hides of its image.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Hidden {
    /// All pixels are visible, or none is; or there is no mask.
    Nothing,
    /// Some pixels were hidden and have got other colors.
    Filled,
    /// The mask is of a kind that is not read.
    Unknown,
}

/// Replace the colors of an image's fully transparent pixels with those of
/// the nearest visible ones: `fill` is called with those pixels, if there
/// are some, and should pass them to [`bleed`]. `size` is the image's.
///
/// Those colors are invisible in the original, so this changes nothing a
/// reader shows. It matters once the image is resampled or JPEG-encoded, and
/// once its soft mask is: both blur across the mask edge, so hidden colors
/// (often black) would bleed into a visible halo, and a soft mask whose
/// zeros ring slightly above zero would reveal them outright (a dark frame
/// around a white QR-code card on a real leaflet). Filling them with the
/// neighboring visible colors makes any such leak invisible.
///
/// The mask is read as it is in the file, in any size: a pixel is hidden if
/// all of the mask that covers it is transparent. /Matte masks never get here (the pair
/// code keeps their samples consistent instead).
pub(crate) fn fill_hidden(
    doc: &Document,
    id: ObjectId,
    size: (i64, i64),
    fill: impl FnOnce(Vec<bool>),
) -> Hidden {
    let Ok(Object::Stream(s)) = doc.get_object(id) else {
        return Hidden::Unknown;
    };
    // A soft mask overrides the other kind. One that leads nowhere is none.
    let leads_to = |key: &[u8]| {
        let mask = s.dict.get(key).ok()?;
        matches!(resolve(doc, mask), Ok(Object::Stream(_))).then_some(mask)
    };
    let (mask, soft) = match (leads_to(b"SMask"), leads_to(b"Mask")) {
        (Some(soft), _) => (soft, true),
        (_, Some(stencil)) => (stencil, false),
        _ => return Hidden::Nothing,
    };
    // Viewers ignore one that is reached through a second reference.
    let is_direct = matches!(
        mask,
        Object::Reference(id) if matches!(doc.objects.get(id), Some(Object::Stream(_)))
    );
    let mask = is_direct.then(|| read_mask(doc, mask, soft)).flatten();
    let (Some((mw, mh, clear)), (w @ 1.., h @ 1..)) = (mask, size) else {
        return Hidden::Unknown;
    };
    if !clear.contains(&true) || !clear.contains(&false) {
        return Hidden::Nothing;
    }
    let (w, h) = (w as usize, h as usize);
    // What of `n` mask samples covers pixel `i` of `of`. Viewers smooth a mask
    // that is coarser than the image, so there its neighbors count, too.
    let cover = |i: usize, of: usize, n: usize| {
        let more = usize::from(n < of);
        let end = ((i + 1) * n).div_ceil(of) + more;
        (i * n / of).saturating_sub(more)..end.min(n)
    };
    // First the rows are put together, then the columns, so that no sample is
    // looked at once for every pixel it is near.
    let mut hidden: Vec<bool> = Vec::with_capacity(w * h);
    let mut last = 0..0;
    for y in 0..h {
        let rows = cover(y, h, mh);
        if rows == last {
            hidden.extend_from_within((y - 1) * w..);
            continue;
        }
        let mut line = clear[rows.start * mw..][..mw].to_vec();
        for r in rows.start + 1..rows.end {
            for (all, &c) in line.iter_mut().zip(&clear[r * mw..]) {
                *all &= c;
            }
        }
        hidden.extend((0..w).map(|x| line[cover(x, w, mw)].iter().all(|&c| c)));
        last = rows;
    }
    if !hidden.contains(&true) || !hidden.contains(&false) {
        return Hidden::Nothing;
    }
    fill(hidden);
    Hidden::Filled
}

/// The width and height of a mask, and which of its samples are fully
/// transparent.
fn read_mask(doc: &Document, mask: &Object, soft: bool) -> Option<(usize, usize, Vec<bool>)> {
    let Ok(Object::Stream(s)) = resolve(doc, mask) else {
        return None;
    };
    let dict = &s.dict;
    if soft
        && let Object::Reference(id) = mask
        && let Ok(mask) = decode_samples(doc, *id)
    {
        let (w, h) = (mask.width as usize, mask.height as usize);
        let clear = mask.samples.iter().map(|&s| s == 0).collect();
        return mask.is_gray().then_some((w, h, clear));
    }
    let bits = match soft {
        true if colorspace_components(doc, dict) == Some(1)
            && matches!(indexed_palette(doc, dict), Ok(None)) =>
        {
            dict_int(dict, b"BitsPerComponent")?
        }
        false if matches!(dict.get(b"ImageMask"), Ok(Object::Boolean(true))) => 1,
        _ => return None,
    };
    let inverted = match dict.get(b"Decode") {
        Err(_) => false,
        Ok(decode) => {
            let Ok(Object::Array(ends)) = resolve(doc, decode) else {
                return None;
            };
            let one = |o: &Object| match o {
                Object::Integer(i @ 0..=1) => Some(*i == 1),
                Object::Real(r) if *r == 0.0 || *r == 1.0 => Some(*r == 1.0),
                _ => None,
            };
            match ends.as_slice() {
                [a, b] if one(a)? != one(b)? => one(a)?,
                _ => return None,
            }
        }
    };
    let (w, h) = (dict_int(dict, b"Width")?, dict_int(dict, b"Height")?);
    if !(1..=65_535).contains(&w)
        || !(1..=65_535).contains(&h)
        || (w * h) as u64 > crate::decode::MAX_PIXELS
        || !matches!(bits, 1 | 2 | 4 | 8)
        || crate::filters::has_params(dict)
    {
        return None;
    }
    let len = (w * bits + 7) / 8 * h;
    let filters = filter_names(dict);
    let data = match filters.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        [] => s.content.clone(),
        ["FlateDecode"] => crate::filters::decode_samples(s, len as usize + h as usize).ok()?,
        _ => return None,
    };
    // A soft mask is transparent where it is 0, a stencil where it is 1.
    let clear_at = if soft == inverted { u8::MAX } else { 0 };
    let levels: Vec<u8> = (0..1u32 << bits)
        .map(|v| (v * 255 / ((1 << bits) - 1)) as u8)
        .collect();
    // Some files have a few bytes more.
    let data = data.get(..len as usize)?;
    let samples = crate::decode::expand_indices(data, w as u32, h as u32, bits, 1, &levels).ok()?;
    let clear = samples.iter().map(|&s| s == clear_at).collect();
    Some((w as usize, h as usize, clear))
}

/// Fill every `unknown` pixel, layer by layer outward from the known ones,
/// with the mean of its already-known 8-neighbors. Exact for pixels next to
/// the visible area, smooth further out; O(pixels).
pub(crate) fn bleed(pixels: &mut [u8], w: usize, h: usize, c: usize, mut unknown: Vec<bool>) {
    let neighbors = |i: usize| {
        let (x, y) = ((i % w) as isize, (i / w) as isize);
        (-1isize..=1)
            .flat_map(move |dy| (-1isize..=1).map(move |dx| (x + dx, y + dy)))
            .filter(move |&(nx, ny)| {
                (nx, ny) != (x, y) && nx >= 0 && ny >= 0 && nx < w as isize && ny < h as isize
            })
            .map(move |(nx, ny)| ny as usize * w + nx as usize)
    };
    let mut layer: Vec<usize> = (0..w * h)
        .filter(|&i| unknown[i] && neighbors(i).any(|n| !unknown[n]))
        .collect();
    let mut queued = vec![false; w * h];
    while !layer.is_empty() {
        let mut fills = Vec::with_capacity(layer.len());
        for &i in &layer {
            let mut sum = [0u32; 4];
            let mut n = 0;
            for j in neighbors(i).filter(|&j| !unknown[j]) {
                for k in 0..c {
                    sum[k] += pixels[j * c + k] as u32;
                }
                n += 1;
            }
            fills.push((i, sum, n));
        }
        for &(i, sum, n) in &fills {
            for k in 0..c {
                pixels[i * c + k] = ((sum[k] + n / 2) / n) as u8;
            }
            unknown[i] = false;
        }
        let mut next = Vec::new();
        for &(i, _, _) in &fills {
            for j in neighbors(i) {
                if unknown[j] && !queued[j] {
                    queued[j] = true;
                    next.push(j);
                }
            }
        }
        layer = next;
    }
}

pub(crate) enum BilevelOutcome {
    /// Replaced with a smaller CCITT G4 stream (new stream size).
    Recompressed { to: usize },
    /// G4 did not shrink it; the original stream is kept.
    Larger { from: usize },
    /// A variant this pass does not handle; left untouched.
    Unsupported,
}

/// Losslessly recompress a 1-bit grayscale image as CCITT Group 4.
///
/// G4 typically beats Flate several times over on scanned text, and because
/// the recompression is exactly reversible it needs no quality judgement —
/// only the size guard. Handled conservatively: plain (or Flate-compressed)
/// gray samples with no Decode array, no DecodeParms (a Flate Predictor
/// would change what the raw bytes mean), and not an ImageMask. The
/// ColorSpace is kept, and CCITTFaxDecode's default BlackIs1 = false matches
/// the 1-bit gray convention (sample 0 = black), so no Decode array is
/// needed on the result either.
pub(crate) fn recompress_bilevel(
    doc: &Document,
    staged: &mut Staged,
    info: &ImageInfo,
) -> BilevelOutcome {
    let Ok(Object::Stream(stream)) = doc.get_object(info.id) else {
        return BilevelOutcome::Unsupported;
    };
    let dict = &stream.dict;
    if matches!(dict.get(b"ImageMask"), Ok(Object::Boolean(true)))
        || dict.get(b"Decode").is_ok()
        || crate::filters::has_params(dict)
        || info.components != Some(1)
    {
        return BilevelOutcome::Unsupported;
    }
    // The same per-axis bound as every other image path. The changing
    // elements of one row cost a word per pixel, not a bit, so the packed
    // size below does not bound them on its own.
    if !(1..=65_535).contains(&info.width) || !(1..=65_535).contains(&info.height) {
        return BilevelOutcome::Unsupported;
    }
    let filters = filter_names(dict);
    // Inflate no further than the packed rows the image declares.
    let expected = (info.width.max(0) as usize)
        .div_ceil(8)
        .saturating_mul(info.height.max(0) as usize);
    if expected == 0 || expected > MAX_INFLATE {
        return BilevelOutcome::Unsupported;
    }
    let data = match filters
        .iter()
        .map(|s| s.as_str())
        .collect::<Vec<_>>()
        .as_slice()
    {
        [] => stream.content.clone(),
        ["FlateDecode"] => match crate::filters::decode_samples(stream, expected) {
            Ok(d) => d,
            Err(_) => return BilevelOutcome::Unsupported,
        },
        _ => return BilevelOutcome::Unsupported,
    };
    let (w, h) = (info.width as usize, info.height as usize);
    if w == 0 || h == 0 || data.len() < w.div_ceil(8) * h {
        return BilevelOutcome::Unsupported;
    }

    // Stop as soon as the encoding is no smaller than the original.
    let Some(g4) = ccitt::encode_g4_within(&data, w, h, info.stream_len) else {
        return BilevelOutcome::Larger {
            from: info.stream_len,
        };
    };
    let from = written_len(stream, g4.len());
    if g4.len() >= from {
        return BilevelOutcome::Larger { from };
    }

    let Some(stream) = staged.stream(doc, info.id) else {
        return BilevelOutcome::Unsupported;
    };
    let to = g4.len();
    let mut parms = Dictionary::new();
    parms.set("K", Object::Integer(-1));
    parms.set("Columns", w as i64);
    parms.set("Rows", h as i64);
    stream
        .dict
        .set("Filter", Object::Name(b"CCITTFaxDecode".to_vec()));
    stream.dict.set("DecodeParms", Object::Dictionary(parms));
    stream.dict.set("Length", to as i64);
    stream.set_content(g4);
    stream.allows_compression = false;
    BilevelOutcome::Recompressed { to }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bilevel_rejects_dimensions_beyond_the_axis_bound() {
        // Widths up to 2^31 pack into MAX_INFLATE, but the changing
        // elements of a row take a word per pixel: anything wider than the
        // 65535 every other image path allows is refused before inflating.
        let w = 70_000usize;
        let data = vec![0x55u8; w / 8];
        let (doc, id) = doc_with_image(
            |d| {
                d.set("Width", w as i64);
                d.set("Height", 1i64);
                d.set("BitsPerComponent", 1i64);
                d.set("ColorSpace", Object::Name(b"DeviceGray".to_vec()));
            },
            &data,
        );
        let info = ImageInfo {
            id,
            width: w as i64,
            height: 1,
            bpc: 1,
            color: "DeviceGray".into(),
            components: Some(1),
            filters: vec![],
            stream_len: data.len(),
            extent: None,
            reads_mask: true,
        };
        assert!(matches!(
            recompress_bilevel(&doc, &mut Staged::default(), &info),
            BilevelOutcome::Unsupported
        ));
    }

    #[test]
    fn g4_encoding_stops_at_the_limit() {
        // Alternating pixels: G4 is larger than the packed input.
        let noisy = vec![0x55u8; 64 * 64 / 8];
        let full = crate::ccitt::encode_g4(&noisy, 64, 64);
        assert!(full.len() > noisy.len());
        assert!(crate::ccitt::encode_g4_within(&noisy, 64, 64, noisy.len()).is_none());
        assert_eq!(
            crate::ccitt::encode_g4_within(&noisy, 64, 64, usize::MAX),
            Some(full)
        );
    }

    use crate::decode::tests::doc_with_image;
    use crate::decode::{decode_image, expand_indices};
    use crate::dict_int;
    use crate::drawn::Extent;

    /// Without some of it, zlib makes less of an image than anything else.
    fn noise(i: usize) -> usize {
        ((i as u32).wrapping_mul(0x9E37_79B1) >> 24) as usize
    }

    /// A 64x64 RGB parent (visually gray) whose soft mask has /Matte, drawn
    /// 0.1 inch wide (640 dpi), plus its ImageInfo.
    fn matte_pair_doc() -> (Document, ObjectId, ObjectId, ImageInfo) {
        let n = 64usize;
        let rgb: Vec<u8> = (0..n * n)
            .flat_map(|i| [((i * 7) % 256) as u8; 3])
            .collect();
        let (mut doc, id) = doc_with_image(
            |d| {
                d.set("Width", n as i64);
                d.set("Height", n as i64);
            },
            &rgb,
        );
        let mut mask = Dictionary::new();
        mask.set("Subtype", Object::Name(b"Image".to_vec()));
        mask.set("Width", n as i64);
        mask.set("Height", n as i64);
        mask.set("BitsPerComponent", 8i64);
        mask.set("ColorSpace", Object::Name(b"DeviceGray".to_vec()));
        mask.set("Matte", Object::Array(vec![0.into(), 0.into(), 0.into()]));
        let alpha: Vec<u8> = (0..n * n).map(|i| ((i % n) * 4) as u8).collect();
        let mask_id = doc.add_object(Stream::new(mask, alpha));
        if let Ok(Object::Stream(s)) = doc.get_object_mut(id) {
            s.dict.set("SMask", Object::Reference(mask_id));
        }
        let info = ImageInfo {
            id,
            width: n as i64,
            height: n as i64,
            bpc: 8,
            color: "DeviceRGB".into(),
            components: Some(3),
            filters: vec![],
            stream_len: rgb.len(),
            extent: Some(Extent {
                w_inch: 0.1,
                h_inch: 0.1,
            }),
            reads_mask: true,
        };
        (doc, id, mask_id, info)
    }

    fn empty_stats() -> CompressStats {
        CompressStats {
            images_total: 0,
            images_recompressed: 0,
            streams_deduped: 0,
            fonts_merged: 0,
            fonts_subset: 0,
            fonts_converted: 0,
            stream_bytes_saved: 0,
            log: Vec::new(),
        }
    }

    #[test]
    fn matte_pair_is_resampled_together_and_stays_rgb() {
        let (mut doc, id, mask_id, info) = matte_pair_doc();
        let mut stats = empty_stats();
        let done = recompress_matte_pairs(
            &mut doc,
            &[info],
            &HashSet::new(),
            &CompressOptions::default(),
            &mut stats,
        );
        assert!(matches!(done.get(&id), Some(MatteHalf::Written)));
        assert!(matches!(done.get(&mask_id), Some(MatteHalf::Written)));
        let dict = |o| match doc.get_object(o) {
            Ok(Object::Stream(s)) => s.dict.clone(),
            _ => panic!(),
        };
        let (p, m) = (dict(id), dict(mask_id));
        // 64 px over 0.1 inch is 640 dpi; 150 dpi gives 15 px, for both.
        for d in [&p, &m] {
            assert_eq!(dict_int(d, b"Width"), Some(15));
            assert_eq!(dict_int(d, b"Height"), Some(15));
        }
        // Visually gray, but never converted: /Matte has three entries.
        assert_eq!(
            p.get(b"ColorSpace").unwrap(),
            &Object::Name(b"DeviceRGB".to_vec())
        );
        assert!(m.get(b"Matte").is_ok());
        assert_eq!(p.get(b"SMask").unwrap(), &Object::Reference(mask_id));
        // The rewritten pair decodes at the new size.
        assert_eq!(decode_samples(&doc, id).unwrap().width, 15);
        assert_eq!(decode_samples(&doc, mask_id).unwrap().width, 15);
    }

    #[test]
    fn matte_pair_half_that_does_not_shrink_keeps_the_other() {
        // Drawn at its own size, so each half is replaced only if it shrinks:
        // the parent (which is compressed already) stays, the mask is still
        // re-encoded.
        let (mut doc, id, mask_id, mut info) = matte_pair_doc();
        info.extent = None;
        if let Ok(Object::Stream(s)) = doc.get_object_mut(id) {
            crate::filters::compress(s);
            assert!(s.dict.has(b"Filter"));
        }
        let alpha: Vec<u8> = (0..64 * 64)
            .map(|i| (i % 64 * 3 + noise(i) % 8) as u8)
            .collect();
        let mask_before = match doc.get_object_mut(mask_id) {
            Ok(Object::Stream(s)) => {
                s.set_content(alpha);
                written_len(s, s.content.len() - 1)
            }
            _ => panic!(),
        };
        let mut stats = empty_stats();
        let done = recompress_matte_pairs(
            &mut doc,
            &[info],
            &HashSet::new(),
            &CompressOptions::default(),
            &mut stats,
        );
        assert!(matches!(done.get(&id), Some(MatteHalf::Kept)));
        assert!(matches!(done.get(&mask_id), Some(MatteHalf::Written)));
        let Ok(Object::Stream(m)) = doc.get_object(mask_id) else {
            panic!()
        };
        assert!(m.content.len() < mask_before);
        assert_eq!(stats.images_recompressed, 1);
    }

    #[test]
    fn shared_matte_mask_is_left_alone() {
        let (mut doc, id, mask_id, info) = matte_pair_doc();
        let mut other = Dictionary::new();
        other.set("Subtype", Object::Name(b"Image".to_vec()));
        other.set("SMask", Object::Reference(mask_id));
        doc.add_object(Stream::new(other, vec![]));
        let mut stats = empty_stats();
        let done = recompress_matte_pairs(
            &mut doc,
            &[info],
            &HashSet::new(),
            &CompressOptions::default(),
            &mut stats,
        );
        assert!(done.is_empty());
        let Ok(Object::Stream(s)) = doc.get_object(id) else {
            panic!()
        };
        assert_eq!(dict_int(&s.dict, b"Width"), Some(64));
    }

    #[test]
    fn two_color_images_become_exact_one_bit_palettes() {
        // 64x64 pixels in red and white as raw RGB.
        let n = 64usize;
        let rgb: Vec<u8> = (0..n * n)
            .flat_map(|i| {
                if noise(i).is_multiple_of(2) {
                    [255, 0, 0]
                } else {
                    [255, 255, 255]
                }
            })
            .collect();
        let (mut doc, id) = doc_with_image(
            |d| {
                d.set("Width", n as i64);
                d.set("Height", n as i64);
            },
            &rgb,
        );
        let info = ImageInfo {
            id,
            width: n as i64,
            height: n as i64,
            bpc: 8,
            color: "DeviceRGB".into(),
            components: Some(3),
            filters: vec![],
            stream_len: rgb.len(),
            extent: None,
            reads_mask: true,
        };
        let img = decode_image(&doc, id).unwrap();
        let mut staged = Staged::default();
        assert!(matches!(
            recompress_two_color(&doc, &mut staged, &info, &img, false),
            TwoColor::Recompressed { .. }
        ));
        staged.apply(&mut doc);
        // Decoding the rewritten stream through its palette gives back
        // exactly the original pixels.
        let Ok(Object::Stream(s)) = doc.get_object(id) else {
            panic!()
        };
        assert_eq!(dict_int(&s.dict, b"BitsPerComponent"), Some(8));
        let (comps, palette, _) = indexed_palette(&doc, &s.dict).unwrap().unwrap();
        assert_eq!(
            (comps, palette.clone()),
            (3, vec![255, 0, 0, 255, 255, 255])
        );
        let indices = crate::filters::decode(s, usize::MAX).unwrap();
        let back = expand_indices(&indices, n as u32, n as u32, 8, 3, &palette).unwrap();
        assert_eq!(back, rgb);
        // A third color anywhere disqualifies.
        let mut three = rgb.clone();
        three[0] = 7;
        let (doc, id) = doc_with_image(
            |d| {
                d.set("Width", n as i64);
                d.set("Height", n as i64);
            },
            &three,
        );
        let img = decode_image(&doc, id).unwrap();
        assert!(matches!(
            recompress_two_color(
                &doc,
                &mut Staged::default(),
                &info_for(id, n, three.len()),
                &img,
                false
            ),
            TwoColor::MoreColors
        ));
    }

    #[test]
    fn a_palette_has_to_pay_for_itself() {
        // Two colors without an order, n x n pixels.
        let result = |n: usize| {
            let color = |i| [[10, 20, 30], [40, 50, 60]][noise(i) % 2];
            let samples: Vec<u8> = (0..n * n).flat_map(color).collect();
            let size = |d: &mut Dictionary| {
                d.set("Width", n as i64);
                d.set("Height", n as i64);
            };
            let (doc, id) = doc_with_image(size, &samples);
            let img = decode_image(&doc, id).unwrap();
            let info = info_for(id, n, samples.len());
            recompress_two_color(&doc, &mut Staged::default(), &info, &img, false)
        };
        // 4 indices for 12 samples, but a palette of 27 bytes.
        assert!(matches!(result(2), TwoColor::Larger { to: 31, from: 12 }));
        assert!(matches!(result(64), TwoColor::Recompressed { .. }));
    }

    fn info_for(id: ObjectId, n: usize, len: usize) -> ImageInfo {
        ImageInfo {
            id,
            width: n as i64,
            height: n as i64,
            bpc: 8,
            color: "DeviceRGB".into(),
            components: Some(3),
            filters: vec![],
            stream_len: len,
            extent: None,
            reads_mask: true,
        }
    }

    #[test]
    fn bleed_fills_hidden_pixels_from_visible_neighbors() {
        // 4x1 gray: visible 100, 200, then two hidden pixels holding black.
        let mut px = vec![100, 200, 0, 0];
        bleed(&mut px, 4, 1, 1, vec![false, false, true, true]);
        assert_eq!(px, vec![100, 200, 200, 200]);
        // Visible pixels never change; a hidden pixel between two visible
        // ones takes their mean.
        let mut px = vec![10, 0, 30];
        bleed(&mut px, 3, 1, 1, vec![false, true, false]);
        assert_eq!(px, vec![10, 20, 30]);
    }
}
