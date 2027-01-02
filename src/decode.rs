//! Decoding image streams to pixels. Anything not understood exactly (filters,
//! decode arrays, color spaces, premultiplied masks) is refused, and the image
//! is then left alone.

use crate::model::{Dictionary, Document, Object, ObjectId, Stream};
use crate::pixels::Pixels;

use crate::limits::{MAX_INFLATE, inflate};
use crate::{dict_int, filter_names, resolve};

/// Is this image tied to a soft mask by premultiplied alpha (/Matte)?
///
/// A soft mask carrying /Matte declares that the parent image's colors were
/// premultiplied by it. The parent must then have exactly the mask's
/// dimensions, and /Matte one entry per parent color component, so
/// resampling either one, or turning an RGB parent into gray, makes the pair
/// invalid; some viewers drop such an image entirely (a QR code vanished from a
/// real government PDF this way). Both the parent (whose /SMask has /Matte)
/// and the mask itself (which has /Matte) are covered: the per-image
/// pipeline refuses both, and recompress_matte_pairs handles them as a pair.
pub(crate) fn matte_bound(doc: &Document, dict: &Dictionary) -> bool {
    if dict.get(b"Matte").is_ok() {
        return true;
    }
    matches!(
        dict.get(b"SMask").and_then(|o| resolve(doc, o)),
        Ok(Object::Stream(s)) if s.dict.get(b"Matte").is_ok()
    )
}

/// Is the image's color space four-component CMYK (DeviceCMYK, or an ICC
/// profile with N = 4)?
pub(crate) fn is_cmyk_colorspace(doc: &Document, dict: &Dictionary) -> bool {
    dict.get(b"ColorSpace")
        .is_ok_and(|cs| is_cmyk_object(doc, cs))
}

/// is_cmyk_colorspace for a color space object (name, array or reference).
fn is_cmyk_object(doc: &Document, cs: &Object) -> bool {
    match resolve(doc, cs) {
        Ok(Object::Name(n)) => n == b"DeviceCMYK",
        // [/DeviceCMYK]: a family with no parameters, written as an array.
        Ok(Object::Array(a)) if a.len() == 1 => is_cmyk_object(doc, &a[0]),
        Ok(Object::Array(a)) => {
            matches!(a.first(), Some(Object::Name(n)) if n == b"ICCBased")
                && matches!(
                    a.get(1).and_then(|o| resolve(doc, o).ok()),
                    Some(Object::Stream(s)) if dict_int(&s.dict, b"N") == Some(4)
                )
        }
        _ => false,
    }
}

/// The JPEG inside a /Filter [/FlateDecode /DCTDecode] stream: [`inflate`]
/// refuses a chain that ends in a filter it cannot decode, so only the
/// Flate layer is undone here (bounded by MAX_INFLATE). Streams with
/// DecodeParms are refused: their parameters' positions would have to be
/// matched to the layers.
pub(crate) fn inflate_dct_wrapper(stream: &Stream) -> Option<Vec<u8>> {
    if crate::filters::has_params(&stream.dict) {
        return None;
    }
    let mut dict = Dictionary::new();
    dict.set("Filter", Object::Name(b"FlateDecode".to_vec()));
    inflate(&Stream::new(dict, stream.content.clone()), MAX_INFLATE).ok()
}

/// Is a JPEG safe to hand to a decoder or optimizer? Its frame header must
/// declare exactly the PDF image's dimensions (when given), stay within
/// MAX_PIXELS, and not claim implausibly many pixels for its size: decoders
/// allocate from the header alone, so a few dozen bytes declaring a huge
/// frame would otherwise cost a gigabyte. Real JPEGs, even of blank pages,
/// stay well above one byte per thousand pixels.
pub(crate) fn jpeg_plausible(jpeg: &[u8], expected: Option<(u32, u32)>) -> bool {
    let Ok(info) = smallpeg::jpeg_info(jpeg) else {
        return false;
    };
    let (w, h) = (info.width, info.height);
    let pixels = w as u64 * h as u64;
    pixels <= MAX_PIXELS
        && expected.is_none_or(|e| e == (w, h))
        && (jpeg.len() as u64) * 1024 >= pixels
}

/// Most pixels any image may have before pdfdiet decodes it.
pub(crate) const MAX_PIXELS: u64 = 100_000_000;

/// The same bound handed to smallpeg, which enforces it again (and a scan
/// count bound) while parsing, should a file get past jpeg_plausible.
pub(crate) fn jpeg_limits() -> smallpeg::Limits {
    smallpeg::Limits::default().max_pixels(MAX_PIXELS)
}

/// Decode an image; `Err` carries the reason it was left alone.
pub(crate) fn decode_image(doc: &Document, id: ObjectId) -> Result<Pixels, &'static str> {
    // Premultiplied alpha (/Matte) ties the image's samples, component count
    // and dimensions to its soft mask's, so such images are only ever
    // processed as a pair (recompress_matte_pairs); see matte_bound.
    if let Ok(Object::Stream(stream)) = doc.get_object(id)
        && matte_bound(doc, &stream.dict)
    {
        return Err("premultiplied soft mask (/Matte) not resamplable as a pair");
    }
    decode_samples(doc, id)
}

/// decode_image without the /Matte refusal, for callers that keep a
/// premultiplied pair consistent themselves.
pub(crate) fn decode_samples(doc: &Document, id: ObjectId) -> Result<Pixels, &'static str> {
    let Ok(Object::Stream(stream)) = doc.get_object(id) else {
        return Err("not a stream");
    };
    let dict = &stream.dict;
    if matches!(dict.get(b"ImageMask"), Ok(Object::Boolean(true))) {
        return Err("stencil mask");
    }
    if !decode_is_default(doc, dict) {
        return Err("has a Decode array");
    }
    // DecodeParms change what the filtered bytes mean (a Flate Predictor
    // produces filtered rows, not pixels; /ColorTransform changes DCT color
    // interpretation). Treating such data as raw pixels silently corrupts.
    // Only parameters that provably change nothing are accepted.
    if !decode_parms_understood(doc, dict) {
        return Err("has DecodeParms (predictor / color transform)");
    }
    // A color-key /Mask array makes specific sample values transparent; the
    // lossy pipeline would shift values across the key range and break the
    // mask (a stencil /Mask *stream* is unaffected by recompressing the base).
    if matches!(
        dict.get(b"Mask").and_then(|o| resolve(doc, o)),
        Ok(Object::Array(_))
    ) {
        return Err("has a color-key mask");
    }
    // Resource cap: refuse to expand pathological dimensions (a kilobyte of
    // stream can declare a gigapixel image).
    let w = dict_int(dict, b"Width").ok_or("no width")? as u64;
    let h = dict_int(dict, b"Height").ok_or("no height")? as u64;
    if w == 0 || h == 0 || w > 65_535 || h > 65_535 || w * h > MAX_PIXELS {
        return Err("dimensions out of bounds");
    }
    let filters = filter_names(dict);
    let filters: Vec<&str> = filters.iter().map(|s| s.as_str()).collect();
    match filters.as_slice() {
        ["DCTDecode"] | ["FlateDecode", "DCTDecode"] => {
            // Only gray and RGB are re-encodable. A CMYK JPEG must never be
            // converted to RGB here: Adobe-style CMYK is stored inverted by
            // convention, which a generic decoder does not apply, so the
            // "conversion" silently turns white into black.
            let components = colorspace_components(doc, dict).ok_or("unsupported color space")?;
            let mut data = if filters.len() == 2 {
                inflate_dct_wrapper(stream).ok_or("undecodable or oversized Flate wrapper")?
            } else {
                stream.content.clone()
            };
            if !jpeg_plausible(&data, Some((w as u32, h as u32))) {
                return Err("JPEG header disagrees with the image or is implausible");
            }
            if components == 3 && !crate::jpeg::colors_are_sure(&data) {
                return Err("JPEG that viewers show in different colors");
            }
            // Some files lack only the marker at the end. If more is missing,
            // the decoder refuses them.
            if !data.ends_with(&[0xFF, 0xD9]) {
                data.extend([0xFF, 0xD9]);
            }
            crate::jpeg::drop_repeated_height(&mut data);
            let img = smallpeg::decode_jpeg_with(&data, &jpeg_limits())
                .map_err(|_| "damaged JPEG, or of a kind that is not read")?;
            // The JPEG's own component layout must agree with the PDF color
            // space; anything else would need a conversion we cannot do
            // faithfully.
            Pixels::new(img.width, img.height, img.channels, img.pixels)
                .filter(|img| img.channels == components)
                .ok_or("JPEG components do not match color space")
        }
        ["FlateDecode"] | [] if indexed_palette(doc, dict)?.is_some() => {
            let (components, palette, _) = indexed_palette(doc, dict)?.unwrap();
            if components == 4 {
                // Expanded as four channels by recompress_cmyk_jpeg instead.
                return Err("Indexed with a CMYK base");
            }
            let bpc = dict_int(dict, b"BitsPerComponent").ok_or("no BitsPerComponent")?;
            if !matches!(bpc, 1 | 2 | 4 | 8) {
                return Err("unsupported bit depth");
            }
            // Inflate no further than the index data the image needs.
            let expected = (w as usize * bpc as usize).div_ceil(8) * h as usize;
            let data = crate::filters::decode_samples(stream, expected)
                .map_err(|_| "undecodable or oversized Flate data")?;
            expand_indexed(&data, w as u32, h as u32, bpc, components, &palette)
        }
        ["FlateDecode"] | [] => {
            let bpc = dict_int(dict, b"BitsPerComponent").ok_or("no BitsPerComponent")?;
            if bpc != 8 {
                return Err("unsupported bit depth");
            }
            let (w, h) = (w as u32, h as u32);
            let components = colorspace_components(doc, dict).ok_or("unsupported color space")?;
            // Inflate no further than the sample data the image needs.
            let expected = w as usize * h as usize * components as usize;
            let data = crate::filters::decode_samples(stream, expected)
                .map_err(|_| "undecodable or oversized Flate data")?;
            // Exact length only: excess bytes mean we misunderstand the
            // sample layout, and truncated data would render garbage.
            if data.len() as u64 != w as u64 * h as u64 * components as u64 {
                return Err("sample data length mismatch");
            }
            Pixels::new(w, h, components, data).ok_or("unsupported component count")
        }
        _ => Err("unsupported filter chain"),
    }
}

/// An Indexed color space's base components, its palette (exactly
/// `(hival + 1) * components` bytes) and its base color space object as
/// written (so an ICC reference can be carried over). Ok(None) when the
/// image is not Indexed; Err when it is, but in a form we cannot expand
/// faithfully (a CMYK, Lab or nested base, or a short lookup table).
pub(crate) fn indexed_palette(
    doc: &Document,
    dict: &Dictionary,
) -> Result<Option<(u8, Vec<u8>, Object)>, &'static str> {
    let Ok(Object::Array(a)) = dict.get(b"ColorSpace").and_then(|o| resolve(doc, o)) else {
        return Ok(None);
    };
    if !matches!(a.first(), Some(Object::Name(n)) if n == b"Indexed") {
        return Ok(None);
    }
    let [_, base, hival, lookup] = a.as_slice() else {
        return Err("malformed Indexed color space");
    };
    let components = cs_object_components(doc, base)
        .or_else(|| is_cmyk_object(doc, base).then_some(4))
        .ok_or("Indexed base not gray, RGB or CMYK")?;
    let hival = match resolve(doc, hival) {
        Ok(Object::Integer(n)) if (0..=255).contains(n) => *n as usize,
        _ => return Err("malformed Indexed color space"),
    };
    let table = match resolve(doc, lookup) {
        Ok(Object::String(bytes, _)) => bytes.clone(),
        // At most 256 entries of 4 bytes are used; a longer table is legal,
        // but nothing past this bound is ever needed.
        Ok(Object::Stream(s)) => {
            inflate(s, 1 << 20).map_err(|_| "undecodable or oversized Indexed lookup table")?
        }
        _ => return Err("malformed Indexed color space"),
    };
    let need = (hival + 1) * components as usize;
    // A longer table is allowed (the excess is ignored); a shorter one leaves
    // colors undefined.
    if table.len() < need {
        return Err("Indexed lookup table too short");
    }
    Ok(Some((components, table[..need].to_vec(), base.clone())))
}

/// Expand packed palette indices into gray or RGB samples (see
/// expand_indices).
fn expand_indexed(
    data: &[u8],
    w: u32,
    h: u32,
    bpc: i64,
    components: u8,
    palette: &[u8],
) -> Result<Pixels, &'static str> {
    let out = expand_indices(data, w, h, bpc, components, palette)?;
    Pixels::new(w, h, components, out).ok_or("sample data length mismatch")
}

/// Expand packed palette indices (1, 2, 4 or 8 bits, rows padded to a byte)
/// into `components` samples per pixel. Out-of-range indices are clamped to
/// the last entry, as ISO 32000 specifies.
pub(crate) fn expand_indices(
    data: &[u8],
    w: u32,
    h: u32,
    bpc: i64,
    components: u8,
    palette: &[u8],
) -> Result<Vec<u8>, &'static str> {
    if !matches!(bpc, 1 | 2 | 4 | 8) {
        return Err("unsupported bit depth");
    }
    let bpc = bpc as usize;
    let row = (w as usize * bpc).div_ceil(8);
    // Exact length only, as for direct samples.
    if data.len() as u64 != row as u64 * h as u64 {
        return Err("sample data length mismatch");
    }
    let c = components as usize;
    let last = palette.len() / c - 1;
    let mask = (1u16 << bpc) as usize - 1;
    let mut out = Vec::with_capacity(w as usize * h as usize * c);
    for line in data.chunks_exact(row) {
        for x in 0..w as usize {
            let bit = x * bpc;
            let index = (line[bit / 8] as usize >> (8 - bpc - bit % 8)) & mask;
            let at = index.min(last) * c;
            out.extend_from_slice(&palette[at..at + c]);
        }
    }
    Ok(out)
}

/// Is /Decode absent, or exactly the default mapping (and so a no-op)?
/// The default is [0 1] per component, or [0 2^bpc-1] for Indexed.
pub(crate) fn decode_is_default(doc: &Document, dict: &Dictionary) -> bool {
    let Ok(obj) = dict.get(b"Decode") else {
        return true;
    };
    let Ok(Object::Array(a)) = resolve(doc, obj) else {
        return false;
    };
    let Some(values) = a
        .iter()
        .map(|o| match o {
            Object::Integer(i) => Some(*i as f64),
            Object::Real(r) => Some(*r),
            _ => None,
        })
        .collect::<Option<Vec<f64>>>()
    else {
        return false;
    };
    let expected = match indexed_palette(doc, dict) {
        Ok(Some(_)) => match dict_int(dict, b"BitsPerComponent") {
            Some(b @ 1..=8) => vec![0.0, ((1u32 << b) - 1) as f64],
            _ => return false,
        },
        Ok(None) => {
            let Some(cs) = dict.get(b"ColorSpace").ok() else {
                return false;
            };
            let Some(n) =
                cs_object_components(doc, cs).or_else(|| is_cmyk_object(doc, cs).then_some(4))
            else {
                return false;
            };
            [0.0, 1.0].repeat(n as usize)
        }
        Err(_) => return false,
    };
    values == expected
}

/// Are /DecodeParms absent, or fully accounted for by
/// `limits::inflate`? Accepted only on a Flate-only (or
/// unfiltered) stream:
///
/// - null, or dictionaries with no Predictor or Predictor 1: the other
///   Flate parameters (Colors, BitsPerComponent, Columns) only matter to a
///   predictor, so these change nothing;
/// - a predictor, which it undoes, if that leaves the image's rows, or with
///   PNG parts of them (see [`crate::filters::predicts_rows`]). Callers still
///   require the exact sample length.
///
/// DCT parameters (/ColorTransform) always count as not understood. Writers that replace
/// the samples must remove /DecodeParms.
pub(crate) fn decode_parms_understood(doc: &Document, dict: &Dictionary) -> bool {
    // Left there if it could not be made sense of.
    if dict.has(b"DP") {
        return false;
    }
    let Ok(obj) = dict.get(b"DecodeParms") else {
        return true;
    };
    if filter_names(dict).iter().any(|f| f != "FlateDecode") {
        return false;
    }
    let components = match indexed_palette(doc, dict) {
        Ok(Some(_)) => Some(1),
        Ok(None) => dict.get(b"ColorSpace").ok().and_then(|cs| {
            cs_object_components(doc, cs).or_else(|| is_cmyk_object(doc, cs).then_some(4))
        }),
        Err(_) => None,
    };
    let bits = dict_int(dict, b"BitsPerComponent").and_then(|bits| usize::try_from(bits).ok());
    let width = dict_int(dict, b"Width").and_then(|width| usize::try_from(width).ok());
    let fits = |params: &Dictionary| {
        let (Some(colors), Some(bits), Some(width)) = (components, bits, width) else {
            return false;
        };
        let colors = usize::from(colors);
        let row = width.saturating_mul(colors * bits.min(16)).div_ceil(8);
        crate::filters::predicts_rows(params, row, colors, bits)
    };
    let noop = |o: &Object| match resolve(doc, o) {
        Ok(Object::Null) => true,
        Ok(Object::Dictionary(d)) => match d.get(b"Predictor") {
            Err(_) => true,
            Ok(_) => match dict_int(d, b"Predictor") {
                Some(1) => true,
                _ => fits(d),
            },
        },
        _ => false,
    };
    match resolve(doc, obj) {
        Ok(Object::Array(a)) => a.iter().all(noop),
        Ok(_) => noop(obj),
        Err(_) => false,
    }
}

pub(crate) fn colorspace_components(doc: &Document, dict: &Dictionary) -> Option<u8> {
    cs_object_components(doc, dict.get(b"ColorSpace").ok()?)
}

/// Components of a gray or RGB color space object (name, ICCBased array, or
/// a reference to either); None for anything else.
fn cs_object_components(doc: &Document, cs: &Object) -> Option<u8> {
    let cs = resolve(doc, cs).ok()?;
    match cs {
        Object::Name(n) => match n.as_slice() {
            b"DeviceRGB" | b"CalRGB" => Some(3),
            b"DeviceGray" | b"CalGray" => Some(1),
            _ => None,
        },
        // [/DeviceRGB]: a family with no parameters, written as an array
        // (seen in real files; readers accept it).
        Object::Array(a) if a.len() == 1 && matches!(a[0], Object::Name(_)) => {
            cs_object_components(doc, &a[0])
        }
        Object::Array(a) => {
            if matches!(a.first(), Some(Object::Name(n)) if n == b"ICCBased")
                && let Some(Object::Reference(rid)) = a.get(1)
                && let Ok(Object::Stream(s)) = doc.get_object(*rid)
            {
                return dict_int(&s.dict, b"N").and_then(|n| match n {
                    3 => Some(3),
                    1 => Some(1),
                    _ => None,
                });
            }
            None
        }
        _ => None,
    }
}

pub(crate) fn colorspace_name(doc: &Document, dict: &Dictionary) -> String {
    match dict.get(b"ColorSpace").and_then(|o| resolve(doc, o)) {
        Ok(Object::Name(n)) => String::from_utf8_lossy(n).into_owned(),
        Ok(Object::Array(a)) => match a.first() {
            Some(Object::Name(n)) => {
                let base = String::from_utf8_lossy(n).into_owned();
                if n == b"ICCBased"
                    && let Some(Object::Reference(rid)) = a.get(1)
                    && let Ok(Object::Stream(s)) = doc.get_object(*rid)
                    && let Some(comps) = dict_int(&s.dict, b"N")
                {
                    return format!("{base}(N={comps})");
                }
                base
            }
            _ => "array".into(),
        },
        _ => "-".into(),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::model::StringFormat;
    use crate::model::dictionary;

    /// Build a one-image document in memory (no PDF parsing needed).
    pub(crate) fn doc_with_image(
        build: impl FnOnce(&mut Dictionary),
        data: &[u8],
    ) -> (Document, ObjectId) {
        let mut doc = Document::with_version("1.5");
        let mut dict = Dictionary::new();
        dict.set("Type", Object::Name(b"XObject".to_vec()));
        dict.set("Subtype", Object::Name(b"Image".to_vec()));
        dict.set("Width", 4i64);
        dict.set("Height", 4i64);
        dict.set("BitsPerComponent", 8i64);
        dict.set("ColorSpace", Object::Name(b"DeviceRGB".to_vec()));
        build(&mut dict);
        let id = doc.add_object(Stream::new(dict, data.to_vec()));
        (doc, id)
    }

    #[test]
    fn jpegs_are_read_in_full_or_not_at_all() {
        let (w, h) = (40u32, 24u32);
        let samples: Vec<u8> = (0..w * h)
            .flat_map(|i| [(i % w * 6) as u8, 90, 160])
            .collect();
        let encoder = || smallpeg::Encoder::new(90);
        let color = encoder().encode_rgb(&samples, w, h);
        let gray = encoder().encode_gray(&samples[..(w * h) as usize], w, h);
        let read = |jpeg: &[u8], space: &str| {
            let set = |dict: &mut Dictionary| {
                dict.set("Width", w as i64);
                dict.set("Height", h as i64);
                dict.set("BitsPerComponent", 8i64);
                dict.set("ColorSpace", Object::Name(space.as_bytes().to_vec()));
                dict.set("Filter", Object::Name(b"DCTDecode".to_vec()));
            };
            let (doc, id) = doc_with_image(set, jpeg);
            decode_image(&doc, id)
        };
        let image = read(&color, "DeviceRGB").unwrap();
        assert_eq!((image.width, image.height, image.channels), (w, h, 3));
        let near = |(a, b): (&u8, &u8)| a.abs_diff(*b) < 24;
        assert!(image.samples.iter().zip(&samples).all(near));
        assert_eq!(read(&gray, "DeviceGray").unwrap().channels, 1);
        // Without the marker at the end, and with something after it.
        let cut = &color[..color.len() - 2];
        assert_eq!(read(cut, "DeviceRGB").as_ref(), Ok(&image));
        let more = [&color[..], b"more"].concat();
        assert_eq!(read(&more, "DeviceRGB").as_ref(), Ok(&image));
        // With less of the image, or of another kind than the document says.
        assert!(read(&color[..color.len() / 2], "DeviceRGB").is_err());
        assert!(read(&color, "DeviceGray").is_err());
        assert!(read(&gray, "DeviceRGB").is_err());
    }

    #[test]
    fn decode_image_accepts_exact_rgb() {
        let (doc, id) = doc_with_image(|_| {}, &[0u8; 48]); // 4*4*3
        assert!(decode_image(&doc, id).is_ok());
    }

    #[test]
    fn decode_image_rejects_premultiplied_soft_mask() {
        const MATTE: &str = "premultiplied soft mask (/Matte) not resamplable as a pair";
        // Parent whose /SMask carries /Matte.
        let (mut doc, id) = doc_with_image(|_| {}, &[0u8; 48]);
        let mut mask = Dictionary::new();
        mask.set("Subtype", Object::Name(b"Image".to_vec()));
        mask.set("Matte", Object::Array(vec![0.into(), 0.into(), 0.into()]));
        let mask_id = doc.add_object(Stream::new(mask, vec![0u8; 16]));
        if let Ok(Object::Stream(s)) = doc.get_object_mut(id) {
            s.dict.set("SMask", Object::Reference(mask_id));
        }
        assert_eq!(decode_image(&doc, id), Err(MATTE));

        // The mask itself.
        let (doc, id) = doc_with_image(
            |d| {
                d.set("ColorSpace", Object::Name(b"DeviceGray".to_vec()));
                d.set("Matte", Object::Array(vec![0.into(), 0.into(), 0.into()]));
            },
            &[0u8; 16],
        );
        assert_eq!(decode_image(&doc, id), Err(MATTE));
    }

    #[test]
    fn decode_image_rejects_cmyk_jpeg() {
        // Rejected on the color space alone, before the JPEG is even parsed.
        let (doc, id) = doc_with_image(
            |d| {
                d.set("ColorSpace", Object::Name(b"DeviceCMYK".to_vec()));
                d.set("Filter", Object::Name(b"DCTDecode".to_vec()));
            },
            b"not a jpeg",
        );
        assert_eq!(decode_image(&doc, id), Err("unsupported color space"));
    }

    #[test]
    fn decode_image_rejects_decodeparms() {
        let (doc, id) = doc_with_image(
            |d| {
                let mut parms = Dictionary::new();
                parms.set("Predictor", 12i64);
                parms.set("Columns", 5i64);
                d.set("DecodeParms", Object::Dictionary(parms));
            },
            &[0u8; 48],
        );
        assert_eq!(
            decode_image(&doc, id),
            Err("has DecodeParms (predictor / color transform)")
        );
        // Those that were left in the short form.
        let short = |d: &mut Dictionary| d.set("DP", Object::Dictionary(Dictionary::new()));
        let (doc, id) = doc_with_image(short, &[0u8; 48]);
        assert!(decode_image(&doc, id).is_err());
        // Empty parameters, or Predictor 1, change nothing.
        for predictor in [None, Some(1i64)] {
            let (doc, id) = doc_with_image(
                |d| {
                    let mut parms = Dictionary::new();
                    if let Some(p) = predictor {
                        parms.set("Predictor", p);
                    }
                    d.set(
                        "DecodeParms",
                        Object::Array(vec![Object::Dictionary(parms)]),
                    );
                },
                &[0u8; 48],
            );
            assert!(decode_image(&doc, id).is_ok());
        }
    }

    #[test]
    fn predictors_are_undone_only_when_they_leave_the_rows_of_the_image() {
        // 16x4 RGB, PNG "Sub" filter (1) on every row: first pixel
        // (10, 20, 30), then +1 per channel per pixel. Then Flate.
        let (w, h) = (16usize, 4usize);
        let mut rows = Vec::new();
        for _ in 0..h {
            rows.push(1u8);
            rows.extend([10u8, 20, 30]);
            for _ in 1..w {
                rows.extend([1u8, 1, 1]);
            }
        }
        let mut enc = Stream::new(Dictionary::new(), rows);
        crate::filters::compress(&mut enc);
        assert!(
            enc.dict.get(b"Filter").is_ok(),
            "test data must actually be Flate"
        );
        let parms = |colors: i64, columns: i64| {
            let mut p = Dictionary::new();
            p.set("Predictor", 12i64);
            p.set("Colors", colors);
            p.set("Columns", columns);
            p.set("BitsPerComponent", 8i64);
            Object::Dictionary(p)
        };
        let make = |p: Object| {
            doc_with_image(
                |d| {
                    d.set("Width", w as i64);
                    d.set("Height", h as i64);
                    d.set("Filter", Object::Name(b"FlateDecode".to_vec()));
                    d.set("DecodeParms", p);
                },
                &enc.content,
            )
        };
        let (doc, id) = make(parms(3, w as i64));
        let img = decode_image(&doc, id).unwrap();
        assert_eq!(img.channels, 3);
        for x in 0..w as u32 {
            let i = x as u8;
            assert_eq!(img.rgb(x, 3), [10 + i, 20 + i, 30 + i]);
        }
        // The same rows, but each byte predicted from the one before it.
        let (doc, id) = make(parms(1, 3 * w as i64));
        let img = decode_image(&doc, id).unwrap();
        assert_eq!(img.rgb(0, 3), [10, 30, 60]);
        assert_eq!(img.rgb(2, 3), [64, 65, 66]);
        // Other rows, even of the same length altogether.
        for (colors, columns) in [(3, w - 1), (1, w - 1), (3, 2 * w), (6, w / 2), (48, 1)] {
            let (doc, id) = make(parms(colors, columns as i64));
            assert!(decode_image(&doc, id).is_err(), "{colors} {columns}");
        }
    }

    /// Some software halves the bits of a sample and doubles the columns.
    #[test]
    fn predictors_may_divide_rows_in_another_way() {
        // Two rows of two pixels. The bytes two before count, or the one above.
        let rows = [1, 9, 8, 1, 1, 1, 1, 2, 1, 1, 1, 1, 1, 1];
        let decoded = |colors: i64, columns: i64, bits: i64, predictor: i64, data: &[u8]| {
            let set = |d: &mut Dictionary| {
                d.set("Width", 2i64);
                d.set("Height", 2i64);
                d.set("Filter", "FlateDecode");
                let params = dictionary! {
                    "Predictor" => predictor, "Colors" => colors,
                    "Columns" => columns, "BitsPerComponent" => bits,
                };
                d.set("DecodeParms", params);
            };
            let data = miniz_oxide::deflate::compress_to_vec_zlib(data, 6);
            let (doc, id) = doc_with_image(set, &data);
            decode_image(&doc, id).map(|img| img.samples)
        };
        let expected = vec![9, 8, 10, 9, 11, 10, 10, 9, 11, 10, 12, 11];
        assert_eq!(decoded(3, 4, 4, 15, &rows), Ok(expected.clone()));
        assert_eq!(decoded(2, 3, 8, 15, &rows), Ok(expected));
        assert!(decoded(3, 3, 4, 15, &rows).is_err());
        // Each row in two parts, which are rows for the predictor.
        let halves = [1, 9, 8, 7, 1, 1, 1, 1, 2, 2, 2, 2, 1, 1, 1, 1];
        let expected = vec![9, 8, 16, 1, 1, 2, 3, 3, 4, 1, 1, 2];
        assert_eq!(decoded(3, 2, 4, 15, &halves), Ok(expected));
        // One too few or too many.
        assert!(decoded(3, 2, 4, 15, &halves[4..]).is_err());
        assert!(decoded(3, 2, 4, 15, &[&halves[..], &halves[..4]].concat()).is_err());
        for (colors, columns) in [(0, 6), (-1, 6), (1, 0), (1, -1)] {
            assert!(decoded(colors, columns, 8, 15, &[0; 24]).is_err());
        }
        // A row of six bytes may be in six parts, but not in more than eight.
        assert!(decoded(1, 1, 8, 15, &[0; 24]).is_ok());
        let image = dictionary! { "Predictor" => 15, "Colors" => 1, "Columns" => 1 };
        assert!(crate::filters::predicts_rows(&image, 8, 1, 8));
        assert!(!crate::filters::predicts_rows(&image, 9, 1, 8));
        // As in TIFF files.
        let rows = [9, 8, 7, 1, 1, 1, 5, 5, 5, 255, 0, 1];
        let expected = vec![9, 8, 7, 10, 9, 8, 5, 5, 5, 4, 5, 6];
        assert_eq!(decoded(3, 2, 8, 2, &rows), Ok(expected));
        for (colors, columns, bits) in [(3, 4, 4), (1, 6, 8), (2, 3, 8), (3, 1, 16)] {
            assert!(decoded(colors, columns, bits, 2, &rows).is_err());
        }
        assert!(decoded(3, 2, 8, 2, &rows[1..]).is_err());
        assert!(decoded(3, 2, 8, 3, &rows).is_err());
    }

    #[test]
    fn jpeg_headers_are_checked_before_any_decoder_allocates() {
        let jpeg = |w: u16, h: u16, pad: usize| {
            let mut sof = vec![8];
            sof.extend_from_slice(&h.to_be_bytes());
            sof.extend_from_slice(&w.to_be_bytes());
            sof.extend_from_slice(&[1, 1, 0x11, 0]);
            let mut j = vec![0xFF, 0xD8, 0xFF, 0xFE];
            j.extend_from_slice(&((pad + 2) as u16).to_be_bytes()); // COM padding
            j.extend(std::iter::repeat_n(0u8, pad));
            j.extend_from_slice(&[0xFF, 0xC0]);
            j.extend_from_slice(&((sof.len() + 2) as u16).to_be_bytes());
            j.extend_from_slice(&sof);
            j.extend_from_slice(&[0xFF, 0xD9]);
            j
        };
        let info = smallpeg::jpeg_info(&jpeg(300, 200, 0)).unwrap();
        assert_eq!((info.width, info.height, info.components), (300, 200, 1));
        // A header-only file declaring 11584x11584 (decoders would allocate
        // ~1 GiB from it): implausibly small for its pixel count.
        assert!(!jpeg_plausible(&jpeg(11584, 11584, 0), None));
        // Same header with a realistic amount of data: accepted.
        assert!(jpeg_plausible(&jpeg(1000, 1000, 2000), None));
        // Dimensions that disagree with the PDF image are refused.
        assert!(!jpeg_plausible(&jpeg(1000, 1000, 2000), Some((1000, 999))));
    }

    #[test]
    fn default_decode_is_accepted_and_others_refused() {
        let rgb = |decode: Vec<Object>| {
            doc_with_image(|d| d.set("Decode", Object::Array(decode)), &[0u8; 48])
        };
        let (doc, id) = rgb(vec![
            0.into(),
            1.into(),
            0.into(),
            1.into(),
            0.into(),
            1.into(),
        ]);
        assert!(decode_image(&doc, id).is_ok());
        let (doc, id) = rgb(vec![
            1.into(),
            0.into(),
            1.into(),
            0.into(),
            1.into(),
            0.into(),
        ]);
        assert_eq!(decode_image(&doc, id), Err("has a Decode array"));
    }

    #[test]
    fn one_element_colorspace_arrays_are_understood() {
        let (doc, id) = doc_with_image(
            |d| {
                d.set(
                    "ColorSpace",
                    Object::Array(vec![Object::Name(b"DeviceRGB".to_vec())]),
                )
            },
            &[0u8; 48],
        );
        assert!(decode_image(&doc, id).is_ok());
        let cmyk = Object::Array(vec![Object::Name(b"DeviceCMYK".to_vec())]);
        assert!(is_cmyk_object(&doc, &cmyk));
    }

    #[test]
    fn indexed_images_expand_through_their_palette() {
        // 4-bit indices 0..3 over a 4-entry RGB palette; index 9 clamps to 3.
        let palette = vec![0, 0, 0, 255, 0, 0, 0, 255, 0, 0, 0, 255];
        let cs = Object::Array(vec![
            Object::Name(b"Indexed".to_vec()),
            Object::Name(b"DeviceRGB".to_vec()),
            3.into(),
            Object::String(palette, StringFormat::Hexadecimal),
        ]);
        let (doc, id) = doc_with_image(
            |d| {
                d.set("ColorSpace", cs);
                d.set("BitsPerComponent", 4i64);
                d.set("Decode", Object::Array(vec![0.into(), 15.into()]));
            },
            // 4 px per row = 2 bytes per row, 4 rows.
            &[0x01, 0x23, 0x01, 0x23, 0x01, 0x23, 0x01, 0x29],
        );
        let img = decode_image(&doc, id).unwrap();
        assert_eq!(img.channels, 3);
        assert_eq!(img.rgb(0, 0), [0, 0, 0]);
        assert_eq!(img.rgb(1, 0), [255, 0, 0]);
        assert_eq!(img.rgb(3, 0), [0, 0, 255]);
        assert_eq!(img.rgb(3, 3), [0, 0, 255]);
        // A wrong length is refused, not guessed at.
        let (doc, id) = doc_with_image(
            |d| {
                d.set(
                    "ColorSpace",
                    Object::Array(vec![
                        Object::Name(b"Indexed".to_vec()),
                        Object::Name(b"DeviceRGB".to_vec()),
                        0.into(),
                        Object::String(vec![1, 2, 3], StringFormat::Literal),
                    ]),
                );
                d.set("BitsPerComponent", 8i64);
            },
            &[0u8; 15],
        );
        assert_eq!(decode_image(&doc, id), Err("sample data length mismatch"));
    }

    #[test]
    fn decode_image_rejects_color_key_mask() {
        let (doc, id) = doc_with_image(
            |d| {
                d.set(
                    "Mask",
                    Object::Array(vec![
                        0.into(),
                        10.into(),
                        0.into(),
                        10.into(),
                        0.into(),
                        10.into(),
                    ]),
                )
            },
            &[0u8; 48],
        );
        assert_eq!(decode_image(&doc, id), Err("has a color-key mask"));
    }

    #[test]
    fn decode_image_rejects_length_mismatch() {
        // 4x4x3 = 48 expected; give 47.
        let (doc, id) = doc_with_image(|_| {}, &[0u8; 47]);
        assert_eq!(decode_image(&doc, id), Err("sample data length mismatch"));
    }

    #[test]
    fn a_line_end_after_uncompressed_samples_is_left_out() {
        let samples: Vec<u8> = (0..48).collect();
        let decode = |extra: &[u8]| {
            let (doc, id) = doc_with_image(|_| {}, &[&samples[..], extra].concat());
            decode_image(&doc, id).map(|image| image.samples)
        };
        for extra in ["", "\n", "\r\n"] {
            assert_eq!(decode(extra.as_bytes()), Ok(samples.clone()));
        }
        for extra in ["\0", " ", "\n\n", "\n\r", "\r\n\n"] {
            let error = Err("sample data length mismatch");
            assert_eq!(decode(extra.as_bytes()), error, "{extra:?}");
        }
        // One that is part of the image stays.
        let samples = [b'\n'; 48];
        let (doc, id) = doc_with_image(|_| {}, &samples);
        assert_eq!(decode_image(&doc, id).unwrap().samples, samples);
    }

    #[test]
    fn a_jpeg_may_repeat_its_height_at_the_end() {
        let samples: Vec<u8> = (0..24 * 16 * 3).map(|i| (i * 7 % 251) as u8).collect();
        let jpeg = smallpeg::Encoder::new(90).encode_rgb(&samples, 24, 16);
        let decode = |height: u8| {
            let mut jpeg = jpeg.clone();
            let end = jpeg.len() - 2;
            jpeg.splice(end..end, [0xFF, 0xDC, 0, 4, 0, height]);
            let (doc, id) = doc_with_image(
                |d| {
                    d.set("Width", 24i64);
                    d.set("Height", 16i64);
                    d.set("Filter", Object::Name(b"DCTDecode".to_vec()));
                },
                &jpeg,
            );
            decode_image(&doc, id).map(|image| image.samples)
        };
        let plain = smallpeg::decode_jpeg(&jpeg).unwrap().pixels;
        assert_eq!(decode(16), Ok(plain));
        // Another height is not guessed at.
        let error = "damaged JPEG, or of a kind that is not read";
        assert_eq!(decode(15), Err(error));
        assert_eq!(decode(17), Err(error));
    }

    #[test]
    fn decode_image_rejects_giant_dimensions() {
        // 50000 x 50000 = 2.5 gigapixels, far over the 100 Mpixel cap.
        let (doc, id) = doc_with_image(
            |d| {
                d.set("Width", 50_000i64);
                d.set("Height", 50_000i64);
            },
            &[0u8; 48],
        );
        assert_eq!(decode_image(&doc, id), Err("dimensions out of bounds"));
    }
}
