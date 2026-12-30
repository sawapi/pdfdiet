//! Finding the images in a document.

use std::collections::HashSet;

use crate::model::{Document, Object, ObjectId};

use crate::decode::{colorspace_components, colorspace_name};
use crate::drawn::{self, Extent};
use crate::{CompressOptions, dict_int, filter_names};

/// An image in a document, as listed by [`inspect_bytes`](crate::inspect_bytes).
#[derive(Clone, Debug)]
pub struct ImageInfo {
    pub(crate) id: ObjectId,
    pub(crate) width: i64,
    pub(crate) height: i64,
    pub(crate) bpc: i64,
    pub(crate) color: String,
    pub(crate) components: Option<u8>,
    pub(crate) filters: Vec<String>,
    pub(crate) stream_len: usize,
    pub(crate) extent: Option<Extent>,
    /// False if its mask is not to be read, see [`limit_masks`].
    pub(crate) reads_mask: bool,
}

impl ImageInfo {
    /// PDF object number and generation.
    pub fn object_id(&self) -> (u32, u16) {
        self.id
    }

    /// Width in pixels as the image declares it; 0 if missing or invalid.
    pub fn width(&self) -> u32 {
        u32::try_from(self.width).unwrap_or(0)
    }

    /// Height in pixels as the image declares it; 0 if missing or invalid.
    pub fn height(&self) -> u32 {
        u32::try_from(self.height).unwrap_or(0)
    }

    /// Bits per color component; 0 if missing or invalid (as for JPX
    /// images, which leave it to the codestream).
    pub fn bits_per_component(&self) -> u8 {
        u8::try_from(self.bpc).unwrap_or(0)
    }

    /// The color space, e.g. `DeviceRGB`, `ICCBased(N=3)`, `Indexed`.
    pub fn color_space(&self) -> &str {
        &self.color
    }

    /// Color components per pixel, if known.
    pub fn components(&self) -> Option<u8> {
        self.components
    }

    /// Stream filters in order, e.g. `["DCTDecode"]`.
    pub fn filters(&self) -> &[String] {
        &self.filters
    }

    /// Encoded size of the image stream in bytes.
    pub fn stream_len(&self) -> usize {
        self.stream_len
    }

    /// Largest size the image is drawn at on any page, in inches (width,
    /// height). `None` if no page draws it, or if that is not known for sure:
    /// something else may draw it too, such as an annotation or a pattern, or
    /// a page that uses it or the page tree cannot be read. Compression does
    /// not make such an image smaller.
    pub fn drawn_size(&self) -> Option<(f64, f64)> {
        self.extent.map(|e| (e.w_inch, e.h_inch))
    }

    /// Effective resolution (horizontal, vertical) at that size; `None` if
    /// that is not known or vanishingly small, or the pixel size is missing or
    /// invalid.
    pub fn dpi(&self) -> Option<(f64, f64)> {
        if self.width() == 0 || self.height() == 0 {
            return None;
        }
        self.measured_dpi()
    }

    /// The resolution compression works from (and the CLI table shows),
    /// from the raw declared size.
    pub(crate) fn measured_dpi(&self) -> Option<(f64, f64)> {
        let e = self.extent?;
        if e.w_inch < 0.01 || e.h_inch < 0.01 {
            return None;
        }
        Some((self.width as f64 / e.w_inch, self.height as f64 / e.h_inch))
    }

    pub(crate) fn dpi_label(&self) -> String {
        match self.measured_dpi() {
            Some((x, y)) if (x - y).abs() < x * 0.05 => format!("{x:.0}"),
            Some((x, y)) => format!("{x:.0}/{y:.0}"),
            None => "?".into(),
        }
    }
}

/// Output size for an image: shrink only the axes whose measured DPI exceeds
/// the target (5% hysteresis).
pub(crate) fn target_size(info: &ImageInfo, opts: &CompressOptions) -> (u32, u32) {
    let (mut new_w, mut new_h) = (info.width as f64, info.height as f64);
    if let Some((dpi_x, dpi_y)) = info.measured_dpi() {
        if dpi_x > opts.target_dpi * 1.05 {
            new_w = info.width as f64 * opts.target_dpi / dpi_x;
        }
        if dpi_y > opts.target_dpi * 1.05 {
            new_h = info.height as f64 * opts.target_dpi / dpi_y;
        }
    }
    ((new_w.round() as u32).max(1), (new_h.round() as u32).max(1))
}

pub(crate) fn collect_images(doc: &Document) -> Vec<ImageInfo> {
    let extents = drawn::extents(doc);

    let mut images = Vec::new();
    for (&id, obj) in &doc.objects {
        let Object::Stream(stream) = obj else {
            continue;
        };
        let dict = &stream.dict;
        if !matches!(dict.get(b"Subtype"), Ok(Object::Name(n)) if n == b"Image") {
            continue;
        }
        images.push(ImageInfo {
            id,
            width: dict_int(dict, b"Width").unwrap_or(0),
            height: dict_int(dict, b"Height").unwrap_or(0),
            bpc: dict_int(dict, b"BitsPerComponent").unwrap_or(0),
            color: colorspace_name(doc, dict),
            components: colorspace_components(doc, dict),
            filters: filter_names(dict),
            stream_len: stream.content.len(),
            extent: extents.get(&id).copied(),
            reads_mask: true,
        });
    }
    limit_masks(doc, &mut images);
    images
}

/// Pixels of masks that may be read again for further images. Only what is
/// larger than the image counts, so real documents stay far below it.
const MAX_MASKS_AGAIN: u64 = 4_000_000_000;

/// Many small images may share a large mask, and it is read for each of them.
/// If that is too much, the images after that count as ones whose mask cannot
/// be read.
fn limit_masks(doc: &Document, images: &mut [ImageInfo]) {
    let mut seen = HashSet::new();
    let mut left = MAX_MASKS_AGAIN;
    for image in images {
        let Some((mask, pixels)) = crate::mask_pixels(doc, image.id) else {
            continue;
        };
        if seen.insert(mask) {
            continue;
        }
        let own = image.width().max(1) as u64 * image.height().max(1) as u64;
        match left.checked_sub(pixels.saturating_sub(own)) {
            Some(rest) => left = rest,
            None => image.reads_mask = false,
        }
    }
}

/// Streams serving as the lookup table of an /Indexed color space anywhere
/// in the document (an image's, a resource dictionary's, a shading's...).
/// Such a stream's decoded bytes are colors, not pixels: an image that is
/// also some color space's lookup table must keep them as they are.
pub(crate) fn indexed_lookups(doc: &Document) -> HashSet<ObjectId> {
    let mut out = HashSet::new();
    let mut stack: Vec<&Object> = doc.objects.values().collect();
    while let Some(o) = stack.pop() {
        match o {
            Object::Array(a) => {
                if a.len() == 4
                    && matches!(&a[0], Object::Name(n) if n == b"Indexed" || n == b"I")
                    && let Object::Reference(r) = &a[3]
                {
                    // Through chains of references, as readers resolve it.
                    let mut id = *r;
                    for _ in 0..32 {
                        match doc.objects.get(&id) {
                            Some(Object::Reference(next)) => id = *next,
                            _ => break,
                        }
                    }
                    out.insert(id);
                }
                stack.extend(a.iter());
            }
            Object::Dictionary(d) => stack.extend(d.iter().map(|(_, v)| v)),
            Object::Stream(s) => stack.extend(s.dict.iter().map(|(_, v)| v)),
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Stream, dictionary};

    #[test]
    fn a_large_mask_is_not_read_for_ever_more_images() {
        let mut doc = Document::with_version("1.7");
        let image = |doc: &mut Document, side: i64, mask: Option<ObjectId>| {
            let mut dict = dictionary! {
                "Subtype" => "Image", "Width" => side, "Height" => side
            };
            if let Some(mask) = mask {
                dict.set("SMask", mask);
            }
            doc.add_object(Stream::new(dict, Vec::new()))
        };
        // One that is used as it is if there is no soft mask counts, too.
        let nowhere = doc.new_object_id();
        let (large, small) = (image(&mut doc, 10_000, None), image(&mut doc, 100, None));
        for _ in 0..60 {
            image(&mut doc, 100, Some(large));
        }
        let stencil = image(&mut doc, 100, Some(nowhere));
        if let Some(Object::Stream(stream)) = doc.objects.get_mut(&stencil) {
            stream.dict.set("Mask", large);
        }
        assert_eq!(crate::mask_pixels(&doc, stencil).unwrap().0, large);
        // As large as the mask, or with a small one: these always count.
        let mut others = vec![image(&mut doc, 10_000, Some(large))];
        others.extend((0..60).map(|_| image(&mut doc, 100, Some(small))));
        let images = collect_images(&doc);
        let not_read: Vec<_> = images.iter().filter(|i| !i.reads_mask).collect();
        // The first is free, and 40 more.
        assert_eq!(not_read.len(), 61 - 41);
        assert!(not_read.iter().all(|i| !others.contains(&i.id)));
    }
}
