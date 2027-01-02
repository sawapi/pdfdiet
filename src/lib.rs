//! pdfdiet — squeeze PDFs by downsampling and recompressing embedded images,
//! and by optimizing fonts and structure losslessly.
//!
//! The core API is filesystem-agnostic (`&[u8]` in, `Vec<u8>` out):
//!
//! ```no_run
//! use pdfdiet::{compress_bytes, CompressOptions};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let input = std::fs::read("in.pdf")?;
//! let opts = CompressOptions::default().target_dpi(150.0).jpeg_quality(80);
//! let (output, stats) = compress_bytes(&input, &opts)?;
//! std::fs::write("out.pdf", output)?;
//! // what was changed, and what was left alone and why
//! for line in &stats.log {
//!     println!("{line}");
//! }
//! # Ok(())
//! # }
//! ```
//!
//! Documents that cannot be changed safely (encrypted, owner-password
//! protected or digitally signed) are refused with [`Error::Refused`]
//! unless [`CompressOptions`] explicitly allows it.
//!
//! The command-line tool is behind the default `cli` feature; library users
//! can depend on the crate with `default-features = false`.

// Style lints whose suggested rewrites would not make this code clearer:
// the font passes index parallel tables by glyph id, and a few internal
// helpers return tuples or take many plain parameters.
#![forbid(unsafe_code)]
#![allow(
    clippy::needless_range_loop,
    clippy::type_complexity,
    clippy::too_many_arguments
)]

use model::{Dictionary, Document, Object, ObjectId, Stream, XrefEntry};
use std::collections::HashMap;

mod ccitt;
mod cffsubrs;
mod cffsubset;
mod content;
mod decode;
mod dedup;
mod drawn;
mod filters;
#[cfg(test)]
mod fontfuzz;
mod fontmerge;
mod fontunion;
mod glyphnames;
mod images;
mod jpeg;
mod limits;
mod load;
mod model;
mod parallel;
mod pixels;
mod profile;
mod recompress;
mod subset;
mod type1;
mod write;

pub use images::ImageInfo;

use images::{collect_images, indexed_lookups};

use decode::{decode_image, indexed_palette};
use dedup::dedup_streams;
use fontmerge::merge_font_subsets;
use images::target_size;
use jpeg::{
    ChromaClass, CmykOutcome, classify_chroma, encode_jpeg, recompress_cmyk_jpeg,
    strip_jpeg_metadata, try_lossless_jpeg_optimize,
};
use recompress::{
    BilevelOutcome, Hidden, MatteHalf, Staged, TwoColor, fill_hidden, recompress_bilevel,
    recompress_matte_pairs, recompress_two_color, resize_image, smallest_encoding,
};

// Shared with the font modules, which reach them through the crate root.
pub(crate) use limits::{MAX_INFLATE, MAX_PASS_BYTES, Walk, inflate};

/// Settings for [`compress_bytes`]. Start from [`Default`] and change what
/// you need with the setters:
///
/// ```
/// let opts = pdfdiet::CompressOptions::default()
///     .target_dpi(200.0)
///     .subset_outlines(true);
/// assert_eq!((opts.target_dpi, opts.jpeg_quality), (200.0, 80));
/// ```
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct CompressOptions {
    /// Target effective DPI; images rendered above this are downsampled.
    /// Default 150.
    pub target_dpi: f64,
    /// JPEG quality for re-encoded images, 1-100. Default 80.
    pub jpeg_quality: u8,
    /// Process a document whose only protection is an owner password
    /// (permission restrictions such as no-print / no-copy). pdfdiet cannot
    /// re-encrypt, so its output would be an unprotected file — refused
    /// unless explicitly allowed here.
    pub strip_protection: bool,
    /// Process a digitally signed document. Any rewrite invalidates the
    /// signatures (their ByteRange covers the original bytes) — refused
    /// unless explicitly allowed here.
    pub break_signatures: bool,
    /// Also empty the outlines of embedded glyphs no text in the document
    /// shows (keeping glyph numbering): TrueType programs, and CID-keyed CFF
    /// programs of Identity-encoded Type0 fonts. Off by default: it turns an
    /// embedded font into a true subset, so text added later (by editing the
    /// file) can no longer use the glyphs dropped. Rendering of the document
    /// as it is does not change, and anything the usage walker cannot
    /// interpret disables it, as for all subsetting.
    pub subset_outlines: bool,
    /// Remove metadata from every embedded JPEG that remains in the output:
    /// EXIF (GPS position, camera, dates, thumbnails), XMP, IPTC, comments
    /// and data after the image (smallpeg::strip_metadata). Lossless: the
    /// pixels and the color information (JFIF, ICC, Adobe) are kept byte
    /// for byte. Off by default, as it discards information the author
    /// embedded; PDF viewers never show it.
    ///
    /// The log says so if there are JPEGs that may still have some because
    /// they are damaged, very large or stored in an unusual way. Not looked at are images
    /// written into the content of a page (inline images), attached files, and
    /// metadata that the document itself has about an image or as a whole.
    pub strip_jpeg_metadata: bool,
}

impl Default for CompressOptions {
    fn default() -> Self {
        Self {
            target_dpi: 150.0,
            jpeg_quality: 80,
            strip_protection: false,
            break_signatures: false,
            subset_outlines: false,
            strip_jpeg_metadata: false,
        }
    }
}

impl CompressOptions {
    /// Set [`target_dpi`](CompressOptions::target_dpi).
    pub fn target_dpi(mut self, dpi: f64) -> Self {
        self.target_dpi = dpi;
        self
    }

    /// Set [`jpeg_quality`](CompressOptions::jpeg_quality).
    pub fn jpeg_quality(mut self, quality: u8) -> Self {
        self.jpeg_quality = quality;
        self
    }

    /// Set [`strip_protection`](CompressOptions::strip_protection).
    pub fn strip_protection(mut self, on: bool) -> Self {
        self.strip_protection = on;
        self
    }

    /// Set [`break_signatures`](CompressOptions::break_signatures).
    pub fn break_signatures(mut self, on: bool) -> Self {
        self.break_signatures = on;
        self
    }

    /// Set [`subset_outlines`](CompressOptions::subset_outlines).
    pub fn subset_outlines(mut self, on: bool) -> Self {
        self.subset_outlines = on;
        self
    }

    /// Set [`strip_jpeg_metadata`](CompressOptions::strip_jpeg_metadata).
    pub fn strip_jpeg_metadata(mut self, on: bool) -> Self {
        self.strip_jpeg_metadata = on;
        self
    }
}

/// Why a document was refused rather than compressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Refusal {
    /// Password-protected: the contents could not be decrypted, so any
    /// output would be an unreadable stub.
    Encrypted,
    /// Protected by an owner password only; compressing would silently strip
    /// the permission restrictions (see `CompressOptions::strip_protection`).
    Protected,
    /// Digitally signed; compressing would invalidate the signatures (see
    /// `CompressOptions::break_signatures`).
    Signed,
    /// Parsing produced no usable pages.
    Empty,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Refusal::Encrypted => {
                "document is password-protected; decrypt it first (the contents cannot be read)"
            }
            Refusal::Protected => {
                "document is protected by an owner password; compressing would strip its \
                 permission restrictions"
            }
            Refusal::Signed => {
                "document is digitally signed; compressing would invalidate the signatures"
            }
            Refusal::Empty => "document has no readable pages",
        })
    }
}

impl std::error::Error for Refusal {}

// Refusal is non_exhaustive, so other crates match it with a wildcard and
// would not notice a new variant. This exhaustive match does: adding one
// fails to compile here until the reason strings in wasm/src/lib.rs and
// npm/src/core.mts (FailureReason) are updated too.
#[cfg(test)]
#[allow(dead_code)]
fn refusal_reasons_are_mapped(r: Refusal) -> &'static str {
    match r {
        Refusal::Encrypted => "encrypted",
        Refusal::Protected => "protected",
        Refusal::Signed => "signed",
        Refusal::Empty => "empty",
    }
}

/// Errors from [`compress_bytes`] and [`inspect_bytes`].
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// The input could not be read or written as a PDF.
    Pdf(PdfError),
    /// The document was readable but deliberately left alone.
    Refused(Refusal),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Pdf(e) => e.fmt(f),
            Error::Refused(r) => r.fmt(f),
        }
    }
}

impl std::error::Error for Error {}

/// A PDF that could not be parsed (or serialized). The message says what
/// went wrong; the details are not part of the API.
#[derive(Debug)]
pub struct PdfError(load::LoadError);

impl std::fmt::Display for PdfError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for PdfError {}

fn load_error(e: load::LoadError) -> Error {
    Error::Pdf(PdfError(e))
}

impl From<Refusal> for Error {
    fn from(r: Refusal) -> Self {
        Error::Refused(r)
    }
}

/// What [`compress_bytes`] did.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct CompressStats {
    /// Image XObjects in the document.
    pub images_total: usize,
    /// Images downsampled, re-encoded or losslessly re-optimized.
    pub images_recompressed: usize,
    /// Duplicate streams merged into one copy.
    pub streams_deduped: usize,
    /// Duplicate font subsets merged.
    pub fonts_merged: usize,
    /// Fonts whose unused tables or glyphs were dropped.
    pub fonts_subset: usize,
    /// Type 1 fonts converted to CFF.
    pub fonts_converted: usize,
    /// Bytes saved in stream data (before the final write's own savings).
    pub stream_bytes_saved: i64,
    /// What was changed, and what was left alone and why, one line each.
    pub log: Vec<String>,
}

/// Compress a PDF byte buffer and return the new PDF bytes.
pub fn compress_bytes(
    input: &[u8],
    opts: &CompressOptions,
) -> Result<(Vec<u8>, CompressStats), Error> {
    let load::Loaded {
        mut doc,
        lost,
        missing,
        repaired,
        rebuilt,
        ..
    } = load::load(input).map_err(load_error)?;
    // Before looking for lost objects: none of its objects were read.
    if load::is_closed(&doc) {
        return Err(Refusal::Encrypted.into());
    }
    check_object_streams(&doc, lost).map_err(load_error)?;
    if let Some(id) = missing {
        return Err(load_error(load::LoadError::Object(id)));
    }
    let mut repaired = repairs_to_log(&doc, &repaired);
    if rebuilt {
        let line = "rebuilt the cross-reference table: the one in the file is broken";
        repaired.insert(0, line.into());
    }
    let mut stats = compress_document(&mut doc, opts)?;
    stats.log.splice(0..0, repaired);
    let out = write::write(&doc).map_err(|write::TooLarge| load_error(load::LoadError::Output))?;
    Ok((out, stats))
}

/// Log lines for the streams `repaired` while loading, without those that
/// nothing uses.
fn repairs_to_log(doc: &Document, repaired: &[ObjectId]) -> Vec<String> {
    if repaired.is_empty() {
        return Vec::new();
    }
    let mut used = reachable(doc);
    // Nothing refers to an object stream, only to the objects in it.
    used.extend(
        doc.reference_table
            .entries
            .values()
            .filter_map(|entry| match entry {
                XrefEntry::Compressed { container, .. } => Some((*container, 0)),
                _ => None,
            }),
    );
    repaired
        .iter()
        .filter(|id| used.contains(id))
        .map(|(number, generation)| {
            format!(
                "repaired obj {number} {generation}: end of its stream found without its /Length"
            )
        })
        .collect()
}

/// List the images embedded in a PDF byte buffer.
pub fn inspect_bytes(input: &[u8]) -> Result<Vec<ImageInfo>, Error> {
    let mut doc = load::load(input).map_err(load_error)?.doc;
    if load::is_closed(&doc) {
        return Err(Refusal::Encrypted.into());
    }
    doc.inline_names();
    filters::normalize(&mut doc);
    Ok(collect_images(&doc))
}

/// Format inspect results as the same table string the CLI prints.
pub fn format_inspect_table(images: &[ImageInfo]) -> String {
    let mut out = format!(
        "{:>8}  {:>11}  {:>4}  {:<14}  {:<22}  {:>10}  {:>9}\n",
        "obj", "size(px)", "bpc", "colorspace", "filters", "bytes", "dpi"
    );
    for info in images {
        out.push_str(&format!(
            "{:>8}  {:>5}x{:<5}  {:>4}  {:<14}  {:<22}  {:>10}  {:>9}\n",
            format!("{} {}", info.id.0, info.id.1),
            info.width,
            info.height,
            info.bpc,
            info.color,
            info.filters.join("+"),
            info.stream_len,
            info.dpi_label(),
        ));
    }
    let total: usize = images.iter().map(|i| i.stream_len).sum();
    out.push_str(&format!(
        "\n{} images, {} bytes total in image streams",
        images.len(),
        total
    ));
    out
}

/// Recompress the images inside a document (in place).
pub(crate) fn compress_document(
    doc: &mut Document,
    opts: &CompressOptions,
) -> Result<CompressStats, Refusal> {
    check_document(doc, opts)?;
    doc.inline_names();
    filters::normalize(doc);
    jpeg::drop_idle_params(doc);
    let images = collect_images(doc);
    let mut stats = CompressStats {
        images_total: images.len(),
        images_recompressed: 0,
        streams_deduped: 0,
        fonts_merged: 0,
        fonts_subset: 0,
        fonts_converted: 0,
        stream_bytes_saved: 0,
        log: Vec::new(),
    };
    if doc.decrypted {
        stats
            .log
            .push("stripping owner-password protection (explicitly allowed)".into());
    }
    match pdfa_part(doc) {
        Some(1) => stats.log.push(
            "the document says that it conforms to PDF/A-1; the result does not, though it still says so"
                .into(),
        ),
        Some(part) => stats.log.push(format!(
            "the document says that it conforms to PDF/A-{part}; whether the result does is not checked"
        )),
        None => {}
    }
    if opts.break_signatures && document_is_signed(doc) {
        stats.log.push(
            "document is signed; the signatures will not survive (explicitly allowed)".into(),
        );
    }

    // An image that is also some /Indexed color space's lookup table holds
    // that color space's colors: recompressing it would change them.
    let lookups = indexed_lookups(doc);
    let images: Vec<ImageInfo> = images
        .into_iter()
        .filter(|info| {
            let keep = !lookups.contains(&info.id);
            if !keep {
                stats.log.push(format!(
                    "skip obj {} {}: also an Indexed lookup table",
                    info.id.0, info.id.1
                ));
            }
            keep
        })
        .collect();

    // Premultiplied-alpha pairs must be resampled together; see
    // recompress_matte_pairs. Whatever it handled is done.
    let matte_done = recompress_matte_pairs(doc, &images, &lookups, opts, &mut stats);
    // Images serving as some image's soft mask: these must stay DeviceGray.
    let soft_masks: std::collections::HashSet<ObjectId> = doc
        .objects
        .values()
        .filter_map(|o| match o {
            Object::Stream(s) => soft_mask_of(doc, &s.dict),
            _ => None,
        })
        .collect();

    let outcomes = process_images(doc, &images, opts, &matte_done, &soft_masks);
    for outcome in outcomes.into_iter().flatten() {
        stats.log.extend(outcome.log);
        stats.stream_bytes_saved += outcome.saved;
        stats.images_recompressed += outcome.recompressed;
    }

    let (fonts_merged, font_saved) = merge_font_subsets(doc, &mut stats.log);
    stats.fonts_merged = fonts_merged;
    stats.stream_bytes_saved += font_saved;

    // Layout tables PDF never consults go first, which also lets more
    // subsets agree table-for-table in the union pass below.
    let (stripped_fonts, strip_saved) = fontunion::strip_unused_font_tables(doc, &mut stats.log);
    let _ = stripped_fonts;
    stats.stream_bytes_saved += strip_saved;

    // Subsets that keep the original glyph numbering become one union
    // program per font (before truncation, which can then trim the union).
    // Neither this nor the next pass changes what text is shown in which font.
    let usage = subset::collect_font_usage(doc);
    let (unioned, union_saved) =
        fontunion::union_cid_truetype_subsets(doc, usage.as_ref(), &mut stats.log);
    stats.fonts_merged += unioned;
    stats.stream_bytes_saved += union_saved;

    let (fonts_subset, subset_saved) =
        subset::subset_truetype_fonts(doc, usage.as_ref(), &mut stats.log, opts.subset_outlines);
    stats.fonts_subset = fonts_subset;
    stats.stream_bytes_saved += subset_saved;
    if opts.subset_outlines {
        // CID-keyed CFF programs: the same, for Identity-encoded Type0 fonts.
        // (Their stored saving shows in the final file size: the programs
        // are compressed by the document-wide pass.)
        let (cff_subset, _) = cffsubset::subset_cff_cid_fonts(doc, &mut stats.log);
        stats.fonts_subset += cff_subset;
    }

    let (fonts_converted, cff_saved) = type1::convert_type1_fonts(doc, &mut stats.log);
    stats.fonts_converted = fonts_converted;
    stats.stream_bytes_saved += cff_saved;

    // Every CFF program: subroutines no charstring calls are emptied
    // (after outline subsetting and Type 1 conversion, which change what
    // is called and what is CFF).
    // (Like the CFF subsetting above, the saving shows in the final file
    // size: the programs are compressed by the document-wide pass.)
    cffsubrs::prune_cff_subrs(doc, &mut stats.log);

    merge_duplicates(doc, &mut stats);

    let stripped = strip_piece_info(doc);
    if stripped > 0 {
        stats.log.push(format!(
            "stripped {stripped} PieceInfo private-data entries"
        ));
    }
    let regen = strip_regenerable(doc);
    if regen > 0 {
        stats
            .log
            .push(format!("stripped {regen} thumbnail/alternate entries"));
    }

    // Drop objects orphaned by the merges above, then recompress streams.
    prune_unreachable(doc);
    if opts.strip_jpeg_metadata {
        let stripped = strip_jpeg_metadata(doc);
        if stripped.images > 0 {
            stats.log.push(format!(
                "stripped metadata from {} JPEG images ({} bytes)",
                stripped.images, stripped.saved
            ));
        }
        if stripped.unsure > 0 {
            stats.log.push(format!(
                "{} JPEG images may still have metadata: they are damaged, not finished, very large or stored in an unusual way",
                stripped.unsure
            ));
        }
        stats.stream_bytes_saved += stripped.saved;
        // Images may have differed in their metadata only.
        if stripped.images > 0 {
            merge_duplicates(doc, &mut stats);
            prune_unreachable(doc);
        }
    }
    compress_streams(doc);
    // Cross-reference streams require PDF 1.5.
    if doc.version.parse::<f32>().unwrap_or(1.5) < 1.5 {
        doc.version = "1.5".into();
    }
    Ok(stats)
}

/// The part of PDF/A that the metadata of `doc` says it conforms to.
/// (Part 1 allows neither object streams nor cross-reference streams, which
/// every result has.)
fn pdfa_part(doc: &Document) -> Option<u8> {
    const MAX_METADATA: usize = 4 << 20;
    const KEY: &[u8] = b"pdfaid:part";
    let metadata = doc.catalog().ok()?.get(b"Metadata").ok()?;
    let Object::Stream(metadata) = resolve(doc, metadata).ok()? else {
        return None;
    };
    let xmp = filters::decode(metadata, MAX_METADATA).ok()?;
    // Also in UTF-16, as far as this looks.
    let xmp: Vec<u8> = xmp.into_iter().filter(|&b| b != 0).collect();
    // An element or an attribute: `>1<`, `="1"`. A comment may name it, too.
    let value = |at: usize| {
        let rest = xmp[at + KEY.len()..].trim_ascii_start();
        let value = match rest.split_first()? {
            (b'>', rest) => rest,
            (b'=', rest) => rest.trim_ascii_start().get(1..)?,
            _ => return None,
        };
        let part = value.trim_ascii_start().first()?;
        part.is_ascii_digit().then(|| part - b'0')
    };
    let named = xmp.windows(KEY.len()).enumerate();
    named
        .filter(|(_, w)| *w == KEY)
        .find_map(|(at, _)| value(at))
}

/// Merge streams that are the same.
fn merge_duplicates(doc: &mut Document, stats: &mut CompressStats) {
    let (deduped, dedup_saved) = dedup_streams(doc);
    if deduped > 0 {
        stats.log.push(format!(
            "merged {deduped} duplicate streams ({dedup_saved} bytes)"
        ));
        stats.streams_deduped += deduped;
        stats.stream_bytes_saved += dedup_saved;
    }
}

/// Compress every stream that has no filter yet, if it may be.
fn compress_streams(doc: &mut Document) {
    for object in doc.objects.values_mut() {
        if let Object::Stream(stream) = object
            && stream.allows_compression
        {
            filters::compress(stream);
        }
    }
}

/// What processing one image produced: its log lines and savings, and the
/// stream it replaces (written back by the caller).
#[derive(Default)]
struct ImageOutcome {
    log: Vec<String>,
    saved: i64,
    recompressed: usize,
    staged: Staged,
    /// No color that its mask hides differs from the visible ones around it,
    /// so the mask may be blurred.
    nothing_hidden: bool,
}

/// What the images with a certain soft mask need of it.
struct MaskUse {
    /// See [`ImageOutcome::nothing_hidden`]; for all of them.
    may_blur: bool,
    /// Their largest width and height. Some viewers draw a mask that is
    /// smaller than its image without any smoothing.
    size: (u32, u32),
}

/// Recompress one image, reading the document only. `matte` says what
/// recompress_matte_pairs did with it, if it is half of a /Matte pair.
fn process_image(
    doc: &Document,
    info: &ImageInfo,
    opts: &CompressOptions,
    matte: Option<&MatteHalf>,
    mask_use: Option<&MaskUse>,
    defaults_are_plain: bool,
) -> ImageOutcome {
    let mut out = ImageOutcome::default();
    match matte {
        Some(MatteHalf::Written) => return out,
        Some(MatteHalf::Kept) => {
            // Pixels stay as they are; a DCT half can still be
            // entropy-optimized, which changes nothing the pair relies on.
            if let Some((from, to)) = try_lossless_jpeg_optimize(doc, &mut out.staged, info) {
                out.log.push(format!(
                    "obj {} {}: {} -> {} bytes [lossless entropy]",
                    info.id.0, info.id.1, from, to
                ));
                out.saved += from as i64 - to as i64;
                out.recompressed += 1;
            }
            return out;
        }
        None => {}
    }
    // Bilevel images take the lossless CCITT G4 path; the JPEG pipeline
    // below is 8-bit only and would be lossy on scanned text anyway.
    if info.bpc == 1 {
        match recompress_bilevel(doc, &mut out.staged, info) {
            BilevelOutcome::Recompressed { to } => {
                out.log.push(format!(
                    "obj {} {}: {} -> {} bytes [G4 lossless]",
                    info.id.0, info.id.1, info.stream_len, to
                ));
                out.saved += info.stream_len as i64 - to as i64;
                out.recompressed += 1;
            }
            BilevelOutcome::Larger { from } => {
                out.log.push(format!(
                    "keep obj {} {}: G4 >= original {}",
                    info.id.0, info.id.1, from
                ));
            }
            BilevelOutcome::Unsupported => {
                out.log.push(format!(
                    "skip obj {} {} ({}, {}): unsupported bilevel variant",
                    info.id.0,
                    info.id.1,
                    info.color,
                    info.filters.join("+")
                ));
            }
        }
        return out;
    }

    let decoded = match decode_image(doc, info.id) {
        Ok(img) => img,
        Err(reason) => {
            // CMYK JPEGs never go through RGB: their four stored channels
            // are resampled and re-encoded as they are (see
            // recompress_cmyk_jpeg).
            let mut cmyk_larger = None;
            match recompress_cmyk_jpeg(doc, &mut out.staged, info, opts) {
                CmykOutcome::Recompressed { to, resized, flate } => {
                    out.log.push(format!(
                        "obj {} {}: {} -> {} bytes{} [cmyk{}]",
                        info.id.0,
                        info.id.1,
                        info.stream_len,
                        to,
                        resized
                            .map(|(w, h)| format!(" (downsampled to {w}x{h})"))
                            .unwrap_or_default(),
                        if flate { ", flate" } else { "" }
                    ));
                    out.saved += info.stream_len as i64 - to as i64;
                    out.recompressed += 1;
                    out.nothing_hidden = true;
                    return out;
                }
                // Fall through to the lossless attempt below; if that
                // fails too, the image is reported as kept, not skipped.
                CmykOutcome::Larger { to, from } => cmyk_larger = Some((to, from)),
                CmykOutcome::NotApplicable => {}
            }
            // Even when the pixel pipeline can't handle this image (CMYK,
            // Decode arrays, ...), a DCT stream can still be
            // entropy-optimized losslessly: the coefficients are
            // untouched, so every PDF-level property stays valid.
            if let Some((from, to)) = try_lossless_jpeg_optimize(doc, &mut out.staged, info) {
                out.log.push(format!(
                    "obj {} {}: {} -> {} bytes [lossless entropy]",
                    info.id.0, info.id.1, from, to
                ));
                out.saved += from as i64 - to as i64;
                out.recompressed += 1;
            } else if let Some((to, from)) = cmyk_larger {
                out.log.push(format!(
                    "keep obj {} {}: cmyk re-encode {} >= original {}",
                    info.id.0, info.id.1, to, from
                ));
            } else {
                out.log.push(format!(
                    "skip obj {} {} ({}, {}): {reason}",
                    info.id.0,
                    info.id.1,
                    info.color,
                    info.filters.join("+")
                ));
            }
            return out;
        }
    };

    // Colors under fully transparent pixels are never shown, but
    // resampling and JPEG (of this image and of its mask) spread them
    // into the visible edge; replace them with nearby visible colors.
    let mut img = decoded;
    // (An image that is a mask itself is used without its own: nothing of it
    // is hidden then.)
    let has =
        |key: &[u8]| matches!(doc.get_object(info.id), Ok(Object::Stream(s)) if s.dict.has(key));
    let two_colors = recompress::has_two_colors(&img);
    let mut original = None;
    let hidden = match mask_use {
        Some(_) if has(b"SMask") || has(b"Mask") => Hidden::Unknown,
        Some(_) => Hidden::Nothing,
        None if !info.reads_mask => Hidden::Unknown,
        None => fill_hidden(doc, info.id, (info.width, info.height), |hidden| {
            original = two_colors.then(|| img.clone());
            recompress::bleed(
                &mut img.samples,
                info.width as usize,
                info.height as usize,
                img.channels.into(),
                hidden,
            );
        }),
    };
    out.nothing_hidden = hidden == Hidden::Nothing;
    let (mut new_w, mut new_h) = target_size(info, opts);

    // Images made of at most two colors (QR codes, binarized line art
    // stored as 8-bit) become palette images at full resolution: exact, and
    // nothing to blur. One whose shape is all in its soft mask (a signature,
    // a logo) has just one color, and is as exact in any size.
    let one_color = has(b"SMask") && hidden != Hidden::Unknown && {
        let c = usize::from(img.channels);
        img.samples.chunks_exact(c).all(|p| p == &img.samples[..c])
    };
    if one_color {
        let len = new_w as usize * new_h as usize * usize::from(img.channels);
        img.samples.truncate(len);
        (img.width, img.height) = (new_w, new_h);
        original = None;
    }
    let exact = original.as_ref().unwrap_or(&img);
    let is_filled = hidden == Hidden::Filled && original.is_none();
    match recompress_two_color(doc, &mut out.staged, info, exact, mask_use.is_some()) {
        TwoColor::Recompressed { to } => {
            out.nothing_hidden |= is_filled;
            out.log.push(format!(
                "obj {} {}: {} -> {} bytes [2-color, lossless]",
                info.id.0, info.id.1, info.stream_len, to
            ));
            out.saved += info.stream_len as i64 - to as i64;
            out.recompressed += 1;
            return out;
        }
        TwoColor::Larger { to, from } => {
            out.log.push(format!(
                "keep obj {} {}: 2-color lossless {} >= original {}",
                info.id.0, info.id.1, to, from
            ));
            return out;
        }
        TwoColor::MoreColors => {}
    }
    drop(original);
    let blur = match mask_use {
        Some(of) => {
            new_w = new_w.max(of.size.0).min(img.width);
            new_h = new_h.max(of.size.1).min(img.height);
            of.may_blur && hidden != Hidden::Unknown
        }
        None => hidden != Hidden::Unknown,
    };
    if !blur {
        let why = match mask_use {
            Some(_) => "would show hidden colors",
            None => "has a mask that is not read",
        };
        if let Some((from, to)) = try_lossless_jpeg_optimize(doc, &mut out.staged, info) {
            out.log.push(format!(
                "obj {} {}: {} -> {} bytes [lossless entropy; {why}]",
                info.id.0, info.id.1, from, to
            ));
            out.saved += from as i64 - to as i64;
            out.recompressed += 1;
        } else {
            out.log
                .push(format!("keep obj {} {}: {why}", info.id.0, info.id.1));
        }
        return out;
    }
    let bled = hidden == Hidden::Filled;
    let resized = new_w != info.width as u32 || new_h != info.height as u32;
    if resized {
        img = resize_image(&img, new_w, new_h);
    }

    // Decide how to treat color: RGB images that are visually grayscale
    // become single-channel; sharp chroma edges (stamps, colored line art)
    // disable chroma subsampling, which visibly bleeds there.
    let mut sharp_chroma = false;
    let mut mode = "";
    if !img.is_gray() {
        match classify_chroma(&img) {
            ChromaClass::Gray if !grays_are_plain(doc, info.id, defaults_are_plain) => {}
            ChromaClass::Gray => {
                img = img.to_gray();
                mode = " [gray]";
            }
            ChromaClass::SharpColor => {
                sharp_chroma = true;
                mode = " [4:4:4]";
            }
            ChromaClass::SmoothColor => {}
        }
    }

    let gray = img.is_gray();
    let decoded_components = img.channels;
    // If pixel components are preserved, the original ColorSpace (ICC included) can be kept.
    let keep_colorspace = info.components == Some(decoded_components);
    // An expanded Indexed image takes its palette's base color space
    // (ICC profile included), unless it was reduced to gray.
    let indexed_base = match doc.get_object(info.id) {
        Ok(Object::Stream(s)) => indexed_palette(doc, &s.dict).ok().flatten(),
        _ => None,
    };
    let is_indexed = indexed_base.is_some();
    if is_indexed && mode.is_empty() {
        mode = " [indexed]";
    }
    let mode = if bled {
        format!("{mode} [bled]")
    } else {
        mode.to_string()
    };
    let new_colorspace = match indexed_base {
        Some((c, _, base)) if c == decoded_components => Some(base),
        _ if keep_colorspace => None,
        _ => Some(Object::Name(if gray {
            b"DeviceGray".to_vec()
        } else {
            b"DeviceRGB".to_vec()
        })),
    };

    // Palette images are mostly flat-color art: once resampled, a
    // lossless Flate encoding of it can beat JPEG, and then it wins.
    let encoded = if is_indexed && resized {
        smallest_encoding(&img, opts.jpeg_quality, sharp_chroma)
    } else {
        encode_jpeg(&img, opts.jpeg_quality, sharp_chroma)
            .map(|j| (j, Some(b"DCTDecode".as_slice())))
    };
    let Some((jpeg, filter)) = encoded else {
        out.log.push(format!(
            "keep obj {} {}: jpeg encode failed or not baseline-conformant",
            info.id.0, info.id.1
        ));
        return out;
    };

    let from = match doc.get_object(info.id) {
        Ok(Object::Stream(stream)) => filters::written_len(stream, jpeg.len()),
        _ => return out,
    };
    if jpeg.len() >= from {
        // Recompressing lost; if the original is DCT, still try the
        // lossless entropy re-optimization before keeping it as-is.
        if let Some((from, to)) = try_lossless_jpeg_optimize(doc, &mut out.staged, info) {
            out.log.push(format!(
                "obj {} {}: {} -> {} bytes [lossless entropy]",
                info.id.0, info.id.1, from, to
            ));
            out.saved += from as i64 - to as i64;
            out.recompressed += 1;
        } else {
            out.log.push(format!(
                "keep obj {} {}: recompressed {} >= original {}",
                info.id.0,
                info.id.1,
                jpeg.len(),
                from
            ));
        }
        return out;
    }

    let Some(stream) = out.staged.stream(doc, info.id) else {
        return out;
    };
    let dict = &mut stream.dict;
    dict.set("Width", img.width as i64);
    dict.set("Height", img.height as i64);
    dict.set("BitsPerComponent", 8i64);
    if let Some(cs) = new_colorspace {
        dict.set("ColorSpace", cs);
    }
    match filter {
        Some(f) => dict.set("Filter", Object::Name(f.to_vec())),
        None => {
            dict.remove(b"Filter");
        }
    }
    out.nothing_hidden = true;
    dict.remove(b"DecodeParms");
    dict.remove(b"Decode");
    dict.set("Length", jpeg.len() as i64);
    stream.set_content(jpeg.clone());
    stream.allows_compression = false;

    out.log.push(format!(
        "obj {} {}: {} -> {} bytes{}{}{}",
        info.id.0,
        info.id.1,
        info.stream_len,
        jpeg.len(),
        if resized {
            format!(" (downsampled to {}x{})", img.width, img.height)
        } else {
            String::new()
        },
        mode,
        if filter == Some(b"FlateDecode".as_slice()) {
            " [flate]"
        } else {
            ""
        }
    ));
    out.saved += info.stream_len as i64 - jpeg.len() as i64;
    out.recompressed += 1;
    out
}

/// Whether the gray colors of an RGB image look the same in DeviceGray.
fn grays_are_plain(doc: &Document, id: ObjectId, defaults_are_plain: bool) -> bool {
    let Ok(Object::Stream(image)) = doc.get_object(id) else {
        return false;
    };
    let space = image.dict.get(b"ColorSpace");
    space.is_ok_and(|space| profile::is_plain(doc, space, defaults_are_plain))
}

/// Run process_image over every image not already written by the /Matte
/// pass, on several threads, with the same result as one image after
/// another in `images` order. An image can read other images (its soft
/// mask, to bleed colors under it; an /Indexed lookup table stored in an
/// image stream), so images run in batches: see parallel::batches. Soft masks
/// come last, as what may be done with them depends on what has become of
/// their images. Returns the outcomes in order.
fn process_images(
    doc: &mut Document,
    images: &[ImageInfo],
    opts: &CompressOptions,
    matte_done: &std::collections::HashMap<ObjectId, MatteHalf>,
    soft_masks: &std::collections::HashSet<ObjectId>,
) -> Vec<Option<ImageOutcome>> {
    let mut outcomes: Vec<Option<ImageOutcome>> = (0..images.len()).map(|_| None).collect();
    let (masks, units): (Vec<usize>, Vec<usize>) = (0..images.len())
        .filter(|&i| !matches!(matte_done.get(&images[i].id), Some(MatteHalf::Written)))
        .partition(|&i| soft_masks.contains(&images[i].id));
    let defaults_are_plain = profile::defaults_are_plain(doc);
    let mut uses = std::collections::HashMap::new();
    for units in [units, masks] {
        process_batches(
            doc,
            images,
            &units,
            opts,
            matte_done,
            &uses,
            defaults_are_plain,
            &mut outcomes,
        );
        if uses.is_empty() {
            uses = mask_uses(doc, images, &outcomes);
        }
    }
    outcomes
}

/// How each soft mask is used, once its images are done.
fn mask_uses(
    doc: &Document,
    images: &[ImageInfo],
    outcomes: &[Option<ImageOutcome>],
) -> std::collections::HashMap<ObjectId, MaskUse> {
    let free: std::collections::HashSet<ObjectId> = images
        .iter()
        .zip(outcomes)
        .filter(|(_, outcome)| outcome.as_ref().is_some_and(|o| o.nothing_hidden))
        .map(|(info, _)| info.id)
        .collect();
    let mut uses = std::collections::HashMap::new();
    for (id, object) in &doc.objects {
        let Object::Stream(s) = object else { continue };
        let Some(mask) = soft_mask_of(doc, &s.dict) else {
            continue;
        };
        let side = |key: &[u8]| {
            let side = dict_int(&s.dict, key).unwrap_or(0);
            u32::try_from(side).unwrap_or(u32::MAX)
        };
        let of = uses.entry(mask).or_insert(MaskUse {
            may_blur: true,
            size: (0, 0),
        });
        of.may_blur &= free.contains(id);
        of.size.0 = of.size.0.max(side(b"Width"));
        of.size.1 = of.size.1.max(side(b"Height"));
    }
    uses
}

/// The object that an image's /SMask refers to.
fn soft_mask_of(doc: &Document, image: &Dictionary) -> Option<ObjectId> {
    match image.get(b"SMask") {
        Ok(Object::Reference(id)) => doc.follow(*id).ok(),
        _ => None,
    }
}

/// Run process_image over `units` of the images: see process_images.
#[allow(clippy::too_many_arguments)]
fn process_batches(
    doc: &mut Document,
    images: &[ImageInfo],
    units: &[usize],
    opts: &CompressOptions,
    matte_done: &std::collections::HashMap<ObjectId, MatteHalf>,
    uses: &std::collections::HashMap<ObjectId, MaskUse>,
    defaults_are_plain: bool,
    outcomes: &mut [Option<ImageOutcome>],
) {
    let batches = parallel::batches(
        units,
        |i| parallel::reachable(doc, images[i].id, parallel::REACH_LIMIT),
        |i| vec![images[i].id],
    );
    for batch in batches {
        let snapshot: &Document = doc;
        let results = parallel::map_bounded(
            &batch,
            |i| work_pixels(snapshot, &images[i]),
            |i| {
                let info = &images[i];
                process_image(
                    snapshot,
                    info,
                    opts,
                    matte_done.get(&info.id),
                    uses.get(&info.id),
                    defaults_are_plain,
                )
            },
        );
        for (i, mut outcome) in batch.into_iter().zip(results) {
            std::mem::take(&mut outcome.staged).apply(doc);
            outcomes[i] = Some(outcome);
        }
    }
}

/// Roughly how many pixels processing the image may hold at once: its own
/// and its soft mask's (decoded to bleed colors under it, or as the other
/// half of a /Matte pair). See stream_pixels.
pub(crate) fn work_pixels(doc: &Document, info: &ImageInfo) -> u64 {
    let Some(Object::Stream(s)) = doc.objects.get(&info.id) else {
        return 1;
    };
    let mask = mask_pixels(doc, info.id).map_or(0, |(_, pixels)| pixels);
    stream_pixels(s).saturating_add(mask)
}

/// The mask of an image and its size, see stream_pixels.
pub(crate) fn mask_pixels(doc: &Document, image: ObjectId) -> Option<(ObjectId, u64)> {
    let Some(Object::Stream(s)) = doc.objects.get(&image) else {
        return None;
    };
    // Resolved the way bleeding and the /Matte pass resolve it, through
    // chains of references. A soft mask that leads nowhere is none.
    let leads_to = |key: &[u8]| {
        let mask = doc
            .follow(s.dict.get(key).ok()?.as_reference().ok()?)
            .ok()?;
        match doc.objects.get(&mask) {
            Some(Object::Stream(m)) => Some((mask, stream_pixels(m))),
            _ => None,
        }
    };
    leads_to(b"SMask").or_else(|| leads_to(b"Mask"))
}

/// An image stream's declared size, or a JPEG's own frame size when larger
/// (the lossless optimizer allocates from the frame header, which need not
/// match the dictionary). A JPEG inside another filter is not inspected
/// and counts as the most an image may have.
fn stream_pixels(s: &Stream) -> u64 {
    let side = |key: &[u8]| dict_int(&s.dict, key).unwrap_or(1).max(1) as u64;
    let declared = side(b"Width").saturating_mul(side(b"Height"));
    let filters = filter_names(&s.dict);
    if !filters.iter().any(|f| f == "DCTDecode") {
        return declared;
    }
    if filters.len() > 1 {
        return decode::MAX_PIXELS;
    }
    match smallpeg::jpeg_info(&s.content) {
        Ok(j) => declared.max(j.width as u64 * j.height as u64),
        Err(_) => declared,
    }
}

/// Refuse documents that compression would damage rather than shrink.
fn check_document(doc: &Document, opts: &CompressOptions) -> Result<(), Refusal> {
    // /Encrypt still present in the trailer means the loader could not
    // decrypt (a user password is required): the objects are unreadable
    // stubs, and writing them out would produce a broken file that opens.
    if load::is_closed(doc) {
        return Err(Refusal::Encrypted);
    }
    if !doc.has_page() {
        return Err(Refusal::Empty);
    }
    // The loader decrypted transparently (empty user password): the only
    // barrier was the owner password, i.e. permission restrictions, and our
    // output would carry none of them.
    if doc.decrypted && !opts.strip_protection {
        return Err(Refusal::Protected);
    }
    if !opts.break_signatures && document_is_signed(doc) {
        return Err(Refusal::Signed);
    }
    Ok(())
}

/// The loader drops what it cannot read of an object stream without an
/// error, but says in `lost` where that was. The output would then lose those
/// objects, and a signature stored there would go unnoticed, so such a
/// document is not processed.
fn check_object_streams(doc: &Document, lost_in: Option<u32>) -> Result<(), load::LoadError> {
    let mut lost = std::collections::BTreeMap::<u32, usize>::new();
    for (&id, entry) in &doc.reference_table.entries {
        if let XrefEntry::Compressed { container, .. } = *entry
            && !doc.objects.contains_key(&(id, 0))
        {
            *lost.entry(container).or_default() += 1;
        }
    }
    match lost.iter().next() {
        None => match lost_in {
            None => Ok(()),
            Some(container) => Err(load::LoadError::ObjectStream(format!(
                "object stream {container} could not be read in full"
            ))),
        },
        Some((container, count)) => Err(load::LoadError::ObjectStream(format!(
            "object stream {container} could not be read ({count} objects in it, {} in all, would be lost)",
            lost.values().sum::<usize>(),
        ))),
    }
}

/// Remove every object the trailer does not reach.
fn prune_unreachable(doc: &mut Document) {
    let reached = reachable(doc);
    doc.objects.retain(|id, _| reached.contains(id));
}

/// Every object the trailer reaches: references inside streams'
/// dictionaries count, inside their data do not.
pub(crate) fn reachable(doc: &Document) -> std::collections::HashSet<ObjectId> {
    type Reached = std::collections::HashSet<ObjectId>;
    fn visit(root: &Object, reached: &mut Reached, pending: &mut Vec<ObjectId>) {
        let mut stack = vec![root];
        while let Some(object) = stack.pop() {
            match object {
                Object::Array(items) => stack.extend(items.iter()),
                Object::Dictionary(dict) => stack.extend(dict.iter().map(|(_, v)| v)),
                Object::Stream(stream) => stack.extend(stream.dict.iter().map(|(_, v)| v)),
                Object::Reference(id) if reached.insert(*id) => pending.push(*id),
                _ => {}
            }
        }
    }
    let mut reached = Reached::new();
    let mut pending = Vec::new();
    for (_, value) in doc.trailer.iter() {
        visit(value, &mut reached, &mut pending);
    }
    while let Some(id) = pending.pop() {
        if let Some(object) = doc.objects.get(&id) {
            visit(object, &mut reached, &mut pending);
        }
    }
    reached
}

/// Whether an entry of `dict` is /Sig. One that is a reference to a reference,
/// which nobody writes, counts as such: following long chains for each of
/// millions of objects would take minutes.
fn is_sig(doc: &Document, dict: &Dictionary, key: &[u8]) -> bool {
    let value = match dict.get(key) {
        Ok(Object::Reference(id)) => doc.objects.get(id),
        value => value.ok(),
    };
    match value {
        Some(Object::Name(name)) => name == b"Sig",
        value => matches!(value, Some(Object::Reference(_))),
    }
}

/// Whether `dict` is a field for a signature, by its own type or by that of a
/// field above it. `known` has what was found for those above.
fn belongs_to_signature_field<'a>(
    doc: &'a Document,
    mut dict: &'a Dictionary,
    known: &mut HashMap<ObjectId, bool>,
) -> bool {
    let mut above = Vec::new();
    let belongs = loop {
        if dict.has(b"FT") {
            break is_sig(doc, dict, b"FT");
        }
        dict = match dict.get(b"Parent") {
            Ok(Object::Dictionary(parent)) => parent,
            Ok(Object::Reference(id)) => {
                if let Some(&belongs) = known.get(id) {
                    break belongs;
                }
                // In case they go round in a circle.
                known.insert(*id, true);
                above.push(*id);
                match doc.objects.get(id) {
                    Some(Object::Dictionary(parent)) => parent,
                    parent => break matches!(parent, Some(Object::Reference(_))),
                }
            }
            _ => break false,
        };
    };
    known.extend(above.into_iter().map(|id| (id, belongs)));
    belongs
}

/// Whether the document carries digital signatures (which any rewrite would
/// invalidate: their ByteRange refers to the original bytes). A field where
/// nobody has signed yet is none. /SigFlags alone does not tell: it says that
/// there are fields for signatures. If there are none, though, or the form
/// lacks a field, they may have been lost, and the document counts as signed.
fn document_is_signed(doc: &Document) -> bool {
    let catalog = doc.catalog();
    let in_catalog = |key: &[u8]| {
        let entry = catalog.as_ref().ok()?.get(key).ok()?;
        resolve_dict(doc, entry).ok()
    };
    // Usage-rights (UR3) and certification (DocMDP) signatures hang off the
    // catalog's /Perms, with no form field and possibly no /Type on the
    // signature dictionary.
    if in_catalog(b"Perms").is_some_and(|perms| !perms.is_empty()) {
        return true;
    }
    let mut known = HashMap::new();
    let mut is_signature = |dict: &Dictionary| {
        // To be safe, a signature that is missing in the file is one, too.
        let has_value = || {
            let value = match dict.get(b"V") {
                Ok(Object::Reference(id)) => doc.objects.get(id),
                Ok(value) => Some(value),
                Err(_) => return false,
            };
            !matches!(value, Some(Object::Null))
        };
        is_sig(doc, dict, b"Type")
            || (has_value() && belongs_to_signature_field(doc, dict, &mut known))
            // A signature dictionary's own keys, /Type being optional.
            || (dict.has(b"ByteRange") && dict.has(b"Contents"))
    };
    // A field may hold its signature, or the form its fields, without a
    // reference.
    let form = in_catalog(b"AcroForm");
    let has_form = form.is_some();
    let flags = form.and_then(|form| resolve(doc, form.get(b"SigFlags").ok()?).ok());
    let has_flags = flags.is_some_and(|flags| flags.as_i64().is_ok_and(|flags| flags != 0));
    let fields = form.and_then(|form| resolve(doc, form.get(b"Fields").ok()?).ok());
    let is_lost = |field: &Object| resolve_dict(doc, field).is_err();
    if let Some(Object::Array(fields)) = fields
        && has_flags
        && fields.iter().any(is_lost)
    {
        return true;
    }
    let mut has_field = false;
    let mut stack: Vec<&Object> = Vec::new();
    let has_signature = doc.objects.values().any(|object| {
        stack.push(object);
        while let Some(object) = stack.pop() {
            let dict = match object {
                Object::Dictionary(dict) => dict,
                Object::Stream(stream) => &stream.dict,
                Object::Array(items) if has_form => {
                    stack.extend(items);
                    continue;
                }
                _ => continue,
            };
            if is_signature(dict) {
                return true;
            }
            has_field |= is_sig(doc, dict, b"FT");
            if has_form {
                stack.extend(dict.iter().map(|(_, value)| value));
            }
        }
        false
    });
    has_signature || (has_flags && !has_field)
}

/// Remove what viewers make themselves or do not need: page thumbnails
/// (/Thumb), and other versions of an image (/Alternates) unless one is for
/// printing. Any other dictionary may use these keys for something else: they
/// may be the names of resources.
fn strip_regenerable(doc: &mut Document) -> usize {
    let mut stripped = 0;
    for id in doc.pages().ids {
        if let Some(Object::Dictionary(page)) = doc.objects.get_mut(&id) {
            stripped += usize::from(page.remove(b"Thumb").is_some());
        }
    }
    let is_for_printing = |version: &Object| match resolve_dict(doc, version) {
        Ok(version) => {
            let default = version.get(b"DefaultForPrinting");
            let default = default.and_then(|default| resolve(doc, default));
            matches!(default, Ok(Object::Boolean(true)))
        }
        Err(_) => false,
    };
    let has_spare = |object: &Object| match object {
        Object::Stream(image) if image.dict.has_subtype(b"Image") => {
            match image.dict.get(b"Alternates").and_then(|o| resolve(doc, o)) {
                Ok(Object::Array(all)) => !all.iter().any(is_for_printing),
                Ok(_) => true,
                Err(_) => false,
            }
        }
        _ => false,
    };
    let images = doc.objects.iter().filter(|(_, object)| has_spare(object));
    let images: Vec<ObjectId> = images.map(|(&id, _)| id).collect();
    for id in images {
        if let Some(Object::Stream(image)) = doc.objects.get_mut(&id) {
            stripped += usize::from(image.dict.remove(b"Alternates").is_some());
        }
    }
    stripped
}

/// Remove PieceInfo entries: application-private editing data (a drawing
/// application may embed the full editable source of a figure) that the spec
/// says readers must ignore. They belong to pages, forms, images and the
/// catalog; elsewhere it may be the name of a resource. The referenced payload
/// streams become orphans and are collected by the prune pass.
fn strip_piece_info(doc: &mut Document) -> usize {
    let mut holders = doc.pages().ids;
    if let Ok(Object::Reference(root)) = doc.trailer.get(b"Root") {
        holders.push(*root);
    }
    let is_drawn = |object: &Object| {
        matches!(object, Object::Stream(s)
            if s.dict.has_subtype(b"Form") || s.dict.has_subtype(b"Image"))
    };
    let drawn = doc.objects.iter().filter(|(_, object)| is_drawn(object));
    holders.extend(drawn.map(|(&id, _)| id));
    let mut stripped = 0;
    for id in holders {
        let dict = match doc.objects.get_mut(&id) {
            Some(Object::Dictionary(dict)) => dict,
            Some(Object::Stream(stream)) => &mut stream.dict,
            _ => continue,
        };
        stripped += usize::from(dict.remove(b"PieceInfo").is_some());
    }
    stripped
}

pub(crate) fn filter_names(dict: &Dictionary) -> Vec<String> {
    match dict.get(b"Filter") {
        Ok(Object::Name(n)) => vec![String::from_utf8_lossy(n).into_owned()],
        Ok(Object::Array(a)) => a
            .iter()
            .map(|o| match o {
                Object::Name(n) => String::from_utf8_lossy(n).into_owned(),
                _ => "?".into(),
            })
            .collect(),
        Err(_) | Ok(Object::Null) => vec![],
        // No name of a filter that anything is known about.
        Ok(_) => vec!["?".into()],
    }
}

pub(crate) fn dict_int(dict: &Dictionary, key: &[u8]) -> Option<i64> {
    match dict.get(key) {
        Ok(Object::Integer(i)) => Some(*i),
        _ => None,
    }
}

fn as_f64(obj: &Object) -> Option<f64> {
    match obj {
        Object::Integer(i) => Some(*i as f64),
        Object::Real(r) => Some(*r),
        _ => None,
    }
}

pub(crate) fn resolve<'a>(doc: &'a Document, obj: &'a Object) -> crate::model::Result<&'a Object> {
    match obj {
        Object::Reference(id) => doc.get_object(*id),
        other => Ok(other),
    }
}

pub(crate) fn resolve_dict<'a>(
    doc: &'a Document,
    obj: &'a Object,
) -> crate::model::Result<&'a Dictionary> {
    match resolve(doc, obj)? {
        Object::Dictionary(d) => Ok(d),
        Object::Stream(s) => Ok(&s.dict),
        _ => Err(model::Absent),
    }
}

#[cfg(test)]
mod signature_tests {
    use super::*;
    use crate::model::dictionary;

    fn doc_with_catalog(build: impl FnOnce(&mut Document, &mut Dictionary)) -> Document {
        let mut doc = Document::with_version("1.7");
        let mut catalog = Dictionary::new();
        catalog.set("Type", Object::Name(b"Catalog".to_vec()));
        build(&mut doc, &mut catalog);
        let id = doc.add_object(catalog);
        doc.trailer.set("Root", Object::Reference(id));
        doc
    }

    #[test]
    fn the_part_of_pdfa_is_read_from_the_metadata() {
        let part = |xmp: &str| {
            let doc = doc_with_catalog(|doc, catalog| {
                let mut stream = Stream::new(Dictionary::new(), xmp.repeat(3).into());
                filters::compress(&mut stream);
                assert!(stream.dict.has(b"Filter"));
                let id = doc.add_object(stream);
                catalog.set("Metadata", id);
            });
            pdfa_part(&doc)
        };
        let filler = "<x>some more text, some more text</x>";
        let of = |xmp: &str| part(&format!("{xmp}{filler}"));
        assert_eq!(of("<pdfaid:part>1</pdfaid:part>"), Some(1));
        assert_eq!(of("<rdf:Description pdfaid:part=\"2\" a=\"b\">"), Some(2));
        assert_eq!(of("<rdf:Description pdfaid:part = '3'>"), Some(3));
        assert_eq!(of("<pdfaid:part></pdfaid:part>"), None);
        assert_eq!(of("<!-- pdfaid:part --><pdfaid:part> 1"), Some(1));
        let wide: String = "<pdfaid:part>2".chars().flat_map(|c| ['\0', c]).collect();
        assert_eq!(of(&wide), Some(2));
        assert_eq!(of("<pdfaid:conformance>B</pdfaid:conformance>"), None);
        assert_eq!(pdfa_part(&doc_with_catalog(|_, _| {})), None);
    }

    #[test]
    fn usage_rights_without_a_field_or_type_count_as_signed() {
        // A UR3 signature: referenced from /Perms only, no /Type key.
        let doc = doc_with_catalog(|doc, catalog| {
            let mut sig = Dictionary::new();
            sig.set("Filter", Object::Name(b"Adobe.PPKLite".to_vec()));
            sig.set(
                "ByteRange",
                Object::Array(vec![0.into(), 10.into(), 20.into(), 10.into()]),
            );
            sig.set("Contents", Object::string_literal(vec![0u8; 8]));
            let sig = doc.add_object(sig);
            let mut perms = Dictionary::new();
            perms.set("UR3", Object::Reference(sig));
            catalog.set("Perms", perms);
        });
        assert!(document_is_signed(&doc));
    }

    #[test]
    fn only_fields_with_a_signature_count_as_signed() {
        // The field's /V, and whether the field stands in the form itself.
        let is_signed = |value: Option<fn(&mut Document) -> Object>, is_direct: bool| {
            let doc = doc_with_catalog(|doc, catalog| {
                let mut field = dictionary! { "FT" => "Sig" };
                if let Some(value) = value {
                    field.set("V", value(doc));
                }
                let field = match is_direct {
                    true => field.into(),
                    false => Object::Reference(doc.add_object(field)),
                };
                let form = dictionary! { "Fields" => vec![field], "SigFlags" => 3 };
                catalog.set("AcroForm", form);
            });
            document_is_signed(&doc)
        };
        for is_direct in [false, true] {
            assert!(!is_signed(None, is_direct));
            assert!(!is_signed(Some(|_| Object::Null), is_direct));
            assert!(!is_signed(
                Some(|doc| doc.add_object(Object::Null).into()),
                is_direct
            ));
            assert!(is_signed(Some(|_| Dictionary::new().into()), is_direct));
            assert!(is_signed(
                Some(|doc| doc.add_object(Dictionary::new()).into()),
                is_direct
            ));
            assert!(is_signed(Some(|_| (999, 0).into()), is_direct));
        }
        assert!(!document_is_signed(&doc_with_catalog(|_, _| {})));

        // There should be a field.
        let doc = doc_with_catalog(|doc, catalog| {
            let flags = doc.add_object(Object::Integer(3));
            catalog.set("AcroForm", dictionary! { "SigFlags" => flags });
        });
        assert!(document_is_signed(&doc));

        // One of the fields is missing in the file.
        let doc = doc_with_catalog(|doc, catalog| {
            let empty = doc.add_object(dictionary! { "FT" => "Sig" });
            let fields = vec![empty.into(), (999, 0).into()];
            let form = dictionary! { "Fields" => fields, "SigFlags" => 3 };
            catalog.set("AcroForm", form);
        });
        assert!(document_is_signed(&doc));

        // The type of the field is that of the one above it.
        let is_signed = |kind: &str, value: Object| {
            let doc = doc_with_catalog(|doc, catalog| {
                let field = doc.add_object(dictionary! { "FT" => kind });
                let kid = doc.add_object(dictionary! { "V" => value, "Parent" => field });
                if let Some(Object::Dictionary(field)) = doc.objects.get_mut(&field) {
                    field.set("Kids", vec![kid.into()]);
                }
                catalog.set("AcroForm", dictionary! { "Fields" => vec![field.into()] });
            });
            document_is_signed(&doc)
        };
        let signature = dictionary! {
            "ByteRange" => vec![0.into(), 10.into(), 20.into(), 10.into()],
            "Contents" => Object::string_literal(vec![0u8; 8]),
        };
        assert!(is_signed("Sig", signature.clone().into()));
        assert!(is_signed("Sig", (999, 0).into()));
        assert!(!is_signed("Sig", Object::Null));
        assert!(!is_signed("Tx", Object::string_literal("text")));
        assert!(is_signed("Tx", signature.into()));

        // Fields that are above each other end the search.
        let doc = doc_with_catalog(|doc, catalog| {
            let one = doc.add_object(dictionary! { "V" => 1 });
            let other = doc.add_object(dictionary! { "Parent" => one });
            if let Some(Object::Dictionary(one)) = doc.objects.get_mut(&one) {
                one.set("Parent", other);
            }
            catalog.set("AcroForm", dictionary! { "Fields" => vec![one.into()] });
        });
        assert!(document_is_signed(&doc));
    }
    #[test]
    fn unreadable_object_streams_are_refused() {
        let mut doc = doc_with_catalog(|_, _| {});
        assert!(check_object_streams(&doc, None).is_ok());
        // The xref says object 50 lives in object stream 40, but the loader
        // could not produce it.
        doc.reference_table.entries.insert(
            50,
            XrefEntry::Compressed {
                container: 40,
                index: 0,
            },
        );
        let err = check_object_streams(&doc, None).unwrap_err().to_string();
        assert!(err.contains("object stream 40"), "{err}");
        doc.reference_table.entries.clear();
        let err = check_object_streams(&doc, Some(7)).unwrap_err().to_string();
        assert!(err.contains("object stream 7"), "{err}");
    }

    #[test]
    fn a_corrupt_object_stream_fails_compression() {
        let mut doc = Document::with_version("1.7");
        let pages = doc.new_object_id();
        let page = doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages, "MediaBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
        });
        doc.objects.insert(
            pages,
            Object::Dictionary(dictionary! {
                "Type" => "Pages", "Kids" => vec![page.into()], "Count" => 1,
            }),
        );
        let catalog = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages });
        doc.trailer.set("Root", catalog);
        let mut bytes = write::write(&doc).unwrap();
        assert!(compress_bytes(&bytes, &CompressOptions::default()).is_ok());
        // Rename the object stream's /First key (same length, so the xref
        // offsets stay valid): the loader can no longer parse that stream.
        let at = bytes
            .windows(6)
            .position(|w| w == b"/First")
            .expect("an object stream");
        bytes[at..at + 6].copy_from_slice(b"/Fxrst");
        let err = compress_bytes(&bytes, &CompressOptions::default())
            .unwrap_err()
            .to_string();
        assert!(err.contains("could not be read"), "{err}");
    }

    #[test]
    fn an_image_used_as_another_images_palette_is_kept() {
        // Image 1 is also the /Indexed lookup table of image 2: its bytes
        // are image 2's colors, so it is left as it is (recompressing it
        // would repaint image 2), and image 2 reads it unchanged.
        let n = 64usize;
        let mut doc = Document::with_version("1.7");
        let rgb: Vec<u8> = (0..n * n * 3).map(|i| (i % 251) as u8).collect();
        let rgb_copy = rgb.clone();
        let a = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject", "Subtype" => "Image", "Width" => n as i64,
                "Height" => n as i64, "BitsPerComponent" => 8, "ColorSpace" => "DeviceRGB",
            },
            rgb,
        ));
        let indices: Vec<u8> = (0..n * n).map(|i| (i % 2) as u8).collect();
        let b = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject", "Subtype" => "Image", "Width" => n as i64,
                "Height" => n as i64, "BitsPerComponent" => 8,
                "ColorSpace" => vec!["Indexed".into(), "DeviceRGB".into(), 1.into(), a.into()],
            },
            indices,
        ));
        let content = doc.add_object(Stream::new(
            dictionary! {},
            b"q 64 0 0 64 0 0 cm /A Do Q q 64 0 0 64 0 0 cm /B Do Q".to_vec(),
        ));
        let pages = doc.new_object_id();
        let page = doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages, "Contents" => content,
            "MediaBox" => vec![0.into(), 0.into(), 64.into(), 64.into()],
            "Resources" => dictionary! { "XObject" => dictionary! { "A" => a, "B" => b } },
        });
        doc.objects.insert(
            pages,
            Object::Dictionary(dictionary! {
                "Type" => "Pages", "Kids" => vec![page.into()], "Count" => 1,
            }),
        );
        let catalog = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages });
        doc.trailer.set("Root", catalog);
        let bytes = write::write(&doc).unwrap();
        let (out, stats) = compress_bytes(&bytes, &CompressOptions::default()).unwrap();
        assert_eq!(
            stats.log[0], "skip obj 1 0: also an Indexed lookup table",
            "{:?}",
            stats.log
        );
        assert!(
            !stats.log.iter().any(|l| l.starts_with("obj 1 0")),
            "{:?}",
            stats.log
        );
        let out = load::load(&out).unwrap().doc;
        let table = out.get_object(a).unwrap().as_stream().unwrap();
        let table = filters::decode(table, usize::MAX).unwrap();
        assert_eq!(table, rgb_copy);
    }

    #[test]
    fn lookup_tables_are_found_through_references() {
        // A color space array kept as its own object, in a resource
        // dictionary, whose lookup is reached through a chain of references.
        let mut doc = Document::with_version("1.7");
        let table = doc.add_object(Stream::new(dictionary! {}, vec![0; 6]));
        let hop = doc.add_object(Object::Reference(table));
        let cs = doc.add_object(Object::Array(vec![
            "I".into(),
            "DeviceRGB".into(),
            1.into(),
            hop.into(),
        ]));
        doc.add_object(dictionary! { "ColorSpace" => dictionary! { "CS0" => cs } });
        assert_eq!(
            indexed_lookups(&doc),
            std::collections::HashSet::from([table])
        );
    }

    #[test]
    fn uncompressed_images_are_compared_as_they_are_written() {
        // Stripes in three grays: a JPEG of them is smaller than the samples,
        // but larger than what zlib makes of those.
        let samples: Vec<u8> = (0..64 * 64).map(|i| [0, 90, 255][i % 64 / 3 % 3]).collect();
        let (mut doc, id) = decode::tests::doc_with_image(
            |d| {
                d.set("Width", 64i64);
                d.set("Height", 64i64);
                d.set("ColorSpace", "DeviceGray");
            },
            &samples,
        );
        let image = doc.get_object(id).unwrap().as_stream().unwrap();
        let mut zlib = image.clone();
        filters::compress(&mut zlib);
        let pixels = decode::decode_image(&doc, id).unwrap();
        let jpeg = jpeg::encode_jpeg(&pixels, 75, false).unwrap();
        assert!(zlib.content.len() < jpeg.len() && jpeg.len() < samples.len());

        let images = collect_images(&doc);
        let out = process_image(
            &doc,
            &images[0],
            &CompressOptions::default(),
            None,
            None,
            true,
        );
        assert_eq!((out.recompressed, out.saved), (0, 0), "{:?}", out.log);
        compress_streams(&mut doc);
        let image = doc.get_object(id).unwrap().as_stream().unwrap();
        assert_eq!(image.content, zlib.content);
    }

    #[test]
    fn images_that_differ_in_metadata_only_are_merged() {
        // Too small and too good to be recompressed.
        let samples: Vec<u8> = (0..16 * 16 * 3).map(|i| (i * 7 % 251) as u8).collect();
        let jpeg = smallpeg::Encoder::new(30).encode_rgb(&samples, 16, 16);
        let mut doc = Document::with_version("1.7");
        let mut images = Vec::new();
        for note in [b"a", b"b"] {
            let segment = [&[0xFF, 0xFE, 0, 3], &note[..]].concat();
            let tagged = [&jpeg[..2], &segment, &jpeg[2..]].concat();
            let image = dictionary! {
                "Subtype" => "Image", "Width" => 16, "Height" => 16,
                "BitsPerComponent" => 8, "ColorSpace" => "DeviceRGB",
                "Filter" => "DCTDecode",
                "DecodeParms" => dictionary! { "ColorTransform" => 1 },
            };
            images.push(Object::from(doc.add_object(Stream::new(image, tagged))));
        }
        let page = doc.add_object(dictionary! { "Type" => "Page", "X" => images });
        let pages = dictionary! { "Type" => "Pages", "Kids" => vec![page.into()], "Count" => 1 };
        let pages = doc.add_object(pages);
        let root = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages });
        doc.trailer.set("Root", root);
        let options = CompressOptions::default().strip_jpeg_metadata(true);
        let stats = compress_document(&mut doc, &options).unwrap();
        assert_eq!(stats.streams_deduped, 1, "{:?}", stats.log);
        let streams = doc.objects.values().filter(|o| o.as_stream().is_ok());
        assert_eq!(streams.count(), 1);
    }

    #[test]
    fn gray_images_lose_their_colors_only_if_grays_look_the_same() {
        let samples: Vec<u8> = (0..64 * 64)
            .flat_map(|i| [(i % 64 * 3 + i / 64) as u8; 3])
            .collect();
        let after = |space: Object, defaults: &str| {
            let image = dictionary! {
                "Subtype" => "Image", "Width" => 64, "Height" => 64,
                "BitsPerComponent" => 8, "ColorSpace" => space,
            };
            let mut doc = Document::with_version("1.7");
            let id = doc.add_object(Stream::new(image, samples.clone()));
            doc.add_object(dictionary! { defaults => "DeviceGray" });
            let images = collect_images(&doc);
            let options = CompressOptions::default();
            process_images(
                &mut doc,
                &images,
                &options,
                &Default::default(),
                &Default::default(),
            );
            let Ok(Object::Stream(image)) = doc.get_object(id) else {
                unreachable!();
            };
            assert!(image.dict.has(b"Filter"));
            image.dict.get(b"ColorSpace").unwrap().clone()
        };
        let device = || Object::from("DeviceRGB");
        assert_eq!(after(device(), "Default"), "DeviceGray".into());
        assert_eq!(after(device(), "DefaultGray"), device());
        // A profile that is none.
        assert_eq!(after("CalRGB".into(), "Default"), "CalRGB".into());
    }

    #[test]
    fn parameters_of_no_filter_do_not_count_for_a_new_one() {
        let mut doc = Document::with_version("1.7");
        let content = b"0 0 m 9 9 l S\n".repeat(50);
        let params = dictionary! { "Predictor" => 12, "Columns" => 5 };
        let dict = dictionary! { "DecodeParms" => Object::from(params) };
        let contents = doc.add_object(Object::Stream(Stream::new(dict, content.clone())));
        let pages = doc.new_object_id();
        let page = dictionary! {
            "Type" => "Page",
            "Parent" => Object::Reference(pages),
            "Contents" => Object::Reference(contents),
        };
        let kids = vec![Object::Reference(doc.add_object(Object::from(page)))];
        let tree = dictionary! { "Type" => "Pages", "Kids" => kids, "Count" => 1 };
        doc.objects.insert(pages, tree.into());
        let catalog = dictionary! { "Type" => "Catalog", "Pages" => Object::Reference(pages) };
        let catalog = doc.add_object(Object::from(catalog));
        doc.trailer.set("Root", Object::Reference(catalog));
        compress_document(&mut doc, &CompressOptions::default()).unwrap();
        let stream = doc.objects[&contents].as_stream().unwrap();
        assert!(stream.dict.has(b"Filter") && !stream.dict.has(b"DecodeParms"));
        assert_eq!(filters::decode(stream, usize::MAX).unwrap(), content);
    }

    #[test]
    fn only_what_viewers_do_not_need_is_stripped() {
        let mut doc = Document::with_version("1.7");
        let stream = |subtype: &str, key: &str, value: Object| {
            let mut dict = dictionary! { "Subtype" => subtype };
            dict.set(key, value);
            Object::Stream(Stream::new(dict, Vec::new()))
        };
        let spare = doc.add_object(stream("Image", "Width", 1.into()));
        let version = |for_printing: bool| {
            let version = dictionary! {
                "Image" => Object::Reference(spare),
                "DefaultForPrinting" => Object::Boolean(for_printing),
            };
            Object::Array(vec![version.into()])
        };
        let image = doc.add_object(stream("Image", "Alternates", version(false)));
        let printed = doc.add_object(stream("Image", "Alternates", version(true)));
        let form = doc.add_object(stream("Form", "PieceInfo", 1.into()));
        // Resources with these names.
        let named = || {
            dictionary! {
                "Thumb" => Object::Reference(spare),
                "Alternates" => Object::Reference(spare),
                "PieceInfo" => Object::Reference(spare),
            }
        };
        let resources = doc.add_object(Object::from(named()));
        let pages = doc.new_object_id();
        let mut page = named();
        page.set("Type", "Page");
        page.set("Parent", Object::Reference(pages));
        let page = doc.add_object(Object::from(page));
        let kids = vec![Object::Reference(page)];
        let tree = dictionary! { "Type" => "Pages", "Kids" => kids, "Count" => 1 };
        doc.objects.insert(pages, tree.into());
        let mut catalog = named();
        catalog.set("Type", "Catalog");
        catalog.set("Pages", Object::Reference(pages));
        let catalog = doc.add_object(Object::from(catalog));
        doc.trailer.set("Root", Object::Reference(catalog));

        assert_eq!(strip_regenerable(&mut doc), 2);
        assert_eq!(strip_piece_info(&mut doc), 3);
        let has = |id: ObjectId, key: &[u8]| match &doc.objects[&id] {
            Object::Stream(stream) => stream.dict.has(key),
            other => other.as_dict().unwrap().has(key),
        };
        for key in [&b"Thumb"[..], b"Alternates", b"PieceInfo"] {
            assert!(has(resources, key));
        }
        assert!(!has(page, b"Thumb") && !has(page, b"PieceInfo") && !has(catalog, b"PieceInfo"));
        assert!(!has(image, b"Alternates") && has(printed, b"Alternates"));
        assert!(!has(form, b"PieceInfo"));
    }

    #[test]
    fn work_pixels_counts_the_soft_mask() {
        // A 1x1 image with a 10000x10000 soft mask weighs as much as the
        // mask, which bleeding or the /Matte pass decodes.
        let mut doc = Document::with_version("1.7");
        let mask = doc.add_object(Stream::new(
            dictionary! { "Subtype" => "Image", "Width" => 10_000, "Height" => 10_000 },
            vec![],
        ));
        let image = doc.add_object(Stream::new(
            dictionary! { "Subtype" => "Image", "Width" => 1, "Height" => 1, "SMask" => mask },
            vec![],
        ));
        let info = collect_images(&doc)
            .into_iter()
            .find(|i| i.id == image)
            .unwrap();
        assert_eq!(work_pixels(&doc, &info), 100_000_001);
        // Also when the mask is reached through another reference.
        let hop = doc.add_object(Object::Reference(mask));
        let Ok(Object::Stream(image)) = doc.get_object_mut(image) else {
            unreachable!();
        };
        image.dict.set("SMask", hop);
        assert_eq!(work_pixels(&doc, &info), 100_000_001);
    }

    /// Compresses a page with an image of `n` pixels a side, drawn at `n` dpi,
    /// and its mask. Gives the sizes and samples of both, and the log.
    fn compress_masked(
        n: i64,
        image: (&str, Vec<u8>),
        key: &str,
        mask: (Dictionary, Vec<u8>),
    ) -> ([(i64, i64, Vec<u8>); 2], Vec<String>) {
        let mut doc = Document::with_version("1.7");
        let (mut dict, samples) = mask;
        dict.set("Subtype", "Image");
        let mask = doc.add_object(Stream::new(dict, samples));
        let dict = dictionary! {
            "Subtype" => "Image", "Width" => n, "Height" => n, "BitsPerComponent" => 8,
            "ColorSpace" => image.0, key => mask,
        };
        let image = doc.add_object(Stream::new(dict, image.1));
        let draw = b"72 0 0 72 0 0 cm /I Do".to_vec();
        let content = doc.add_object(Stream::new(dictionary! {}, draw));
        let page = doc.add_object(dictionary! {
            "Type" => "Page", "Contents" => content,
            "MediaBox" => vec![0.into(), 0.into(), 72.into(), 72.into()],
            "Resources" => dictionary! { "XObject" => dictionary! { "I" => image } },
        });
        let pages = dictionary! { "Type" => "Pages", "Kids" => vec![page.into()], "Count" => 1 };
        let pages = doc.add_object(pages);
        let root = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages });
        doc.trailer.set("Root", root);
        let stats = compress_document(&mut doc, &CompressOptions::default()).unwrap();
        let read = |id| {
            let s = doc.get_object(id).unwrap().as_stream().unwrap();
            let side = |key| dict_int(&s.dict, key).unwrap();
            let samples = match decode::decode_samples(&doc, id) {
                Ok(image) => image.samples,
                Err(_) => match smallpeg::decode_cmyk_with(&s.content, &decode::jpeg_limits()) {
                    Ok(image) => image.pixels,
                    Err(_) => Vec::new(),
                },
            };
            (side(b"Width"), side(b"Height"), samples)
        };
        ([read(image), read(mask)], stats.log)
    }

    /// A disk with a soft edge, 300 dots a side; and which are not hidden.
    fn disk() -> (Vec<u8>, Vec<bool>) {
        let alpha: Vec<u8> = (0..300 * 300)
            .map(|i| {
                let (x, y) = ((i % 300) as f64 - 149.5, (i / 300) as f64 - 149.5);
                ((100.0 - x.hypot(y)).clamp(0.0, 1.0) * 255.0) as u8
            })
            .collect();
        let visible = alpha.iter().map(|&a| a > 0).collect();
        (alpha, visible)
    }

    fn gray_mask(n: i64) -> Dictionary {
        dictionary! {
            "Width" => n, "Height" => n, "BitsPerComponent" => 8, "ColorSpace" => "DeviceGray",
        }
    }

    #[test]
    fn a_soft_mask_does_not_become_smaller_than_its_image() {
        let (alpha, visible) = disk();
        let color = |of: fn(usize) -> [u8; 3]| -> Vec<u8> {
            let of = |(i, &v): (usize, &bool)| if v { of(i) } else { [0; 3] };
            visible.iter().enumerate().flat_map(of).collect()
        };
        let run = |samples| {
            let mask = (gray_mask(300), alpha.clone());
            compress_masked(300, ("DeviceRGB", samples), "SMask", mask)
        };
        // One color: any size will do, and nothing of the black is left.
        let ([image, mask], log) = run(color(|_| [255, 190, 30]));
        assert_eq!((image.0, mask.0), (150, 150), "{log:?}");
        assert!(image.2.chunks(3).all(|p| p == [255, 190, 30]));
        // Two colors, and black where it is hidden: more than two when that
        // is filled, but the image itself keeps its size.
        let two = |i: usize| match i / 8 % 2 {
            0 => [0; 3],
            _ => [255, 190, 30],
        };
        let samples = color(two);
        let ([image, mask], log) = run(samples.clone());
        assert_eq!((image.0, mask.0), (300, 300), "{log:?}");
        assert!(image.2 == samples && mask.2 == alpha, "{log:?}");
        // Many colors.
        let ([image, mask], log) = run(color(|i| [200, (i % 300 / 3) as u8, 30]));
        assert_eq!((image.0, mask.0), (150, 150), "{log:?}");
        assert!(image.2.chunks(3).all(|p| p[0] > 150), "{log:?}");
    }

    #[test]
    fn masks_of_all_kinds_hide_colors() {
        let (_, visible) = disk();
        let pack = |one: bool| -> Vec<u8> {
            let row = |row: &[bool]| -> Vec<u8> {
                let byte = |bits: &[bool]| {
                    let bit = |(i, &v): (usize, &bool)| u8::from(v == one) << (7 - i);
                    bits.iter().enumerate().map(bit).sum()
                };
                row.chunks(8).map(byte).collect()
            };
            visible.chunks(300).flat_map(row).collect()
        };
        let bits = |space: &str, value: Object| {
            dictionary! {
                "Width" => 300, "Height" => 300, "BitsPerComponent" => 1, space => value,
            }
        };
        let stencil = || bits("ImageMask", Object::Boolean(true));
        let soft = || bits("ColorSpace", "DeviceGray".into());
        let inverted = |mut dict: Dictionary| {
            dict.set("Decode", vec![1.into(), 0.into()]);
            dict
        };
        let light = |i: usize| (240 - i % 300 / 8) as u8;
        let samples: Vec<u8> = (0..300 * 300)
            .map(|i| if visible[i] { light(i) } else { 0 })
            .collect();
        for (key, dict, one_is_visible) in [
            ("Mask", stencil(), false),
            ("Mask", inverted(stencil()), true),
            ("SMask", soft(), true),
            ("SMask", inverted(soft()), false),
        ] {
            let mask = (dict, pack(one_is_visible));
            let ([image, _], log) =
                compress_masked(300, ("DeviceGray", samples.clone()), key, mask);
            assert_eq!(image.0, 150, "{key} {one_is_visible} {log:?}");
            let darkest = image.2.iter().min();
            assert!(darkest > Some(&180), "{key} {one_is_visible} {darkest:?}");
        }
        // CMYK: hidden black ink.
        let ink: Vec<u8> = (0..300 * 300)
            .flat_map(|i| match visible[i] {
                true => [(i % 300 / 8) as u8, 20, 20, 0],
                false => [0, 0, 0, 255],
            })
            .collect();
        let mask = (soft(), pack(true));
        let ([image, _], log) = compress_masked(300, ("DeviceCMYK", ink), "SMask", mask);
        assert_eq!(image.0, 150, "{log:?}");
        assert!(image.2.chunks(4).all(|p| p[3] < 40), "{log:?}");
        // One that is not read: the image stays as it is.
        let mut dict = soft();
        dict.set("Filter", "JBIG2Decode");
        let mask = (dict, vec![0; 9]);
        let ([image, _], log) =
            compress_masked(300, ("DeviceGray", samples.clone()), "SMask", mask);
        assert!(image.0 == 300 && image.2 == samples, "{log:?}");
        // One that is not there hides nothing.
        let mut doc = Document::with_version("1.7");
        let nowhere = doc.new_object_id();
        let dict = dictionary! { "SMask" => nowhere };
        let image = doc.add_object(Stream::new(dict, Vec::new()));
        let hidden = fill_hidden(&doc, image, (300, 300), |_| panic!());
        assert_eq!(hidden, Hidden::Nothing);
        // Then the other kind counts; but not through a second reference.
        let mut stencil_dict = stencil();
        stencil_dict.set("Subtype", "Image");
        let mask = doc.add_object(Stream::new(stencil_dict, pack(false)));
        let hop = doc.add_object(Object::Reference(mask));
        for (mask, expected) in [(mask, Hidden::Filled), (hop, Hidden::Unknown)] {
            let dict = dictionary! { "SMask" => nowhere, "Mask" => mask };
            let image = doc.add_object(Stream::new(dict, Vec::new()));
            let mut found = Vec::new();
            let hidden = fill_hidden(&doc, image, (300, 300), |hidden| found = hidden);
            assert_eq!(hidden, expected);
            if hidden == Hidden::Filled {
                assert!(
                    found
                        .iter()
                        .zip(&visible)
                        .all(|(hidden, visible)| hidden != visible)
                );
            }
        }
    }

    #[test]
    fn a_pixel_that_is_hidden_in_part_keeps_its_color() {
        // Red lines on blue, of which the finer mask shows a part only.
        let n = 100;
        let red = |y: usize| y % 10 == 5;
        // Noise, without which zlib makes less of the image than JPEG.
        let noise = |i: usize| ((i as u32).wrapping_mul(0x9E37_79B1) >> 16) as u8 % 7;
        let samples: Vec<u8> = (0..n * n)
            .flat_map(|i| match red(i / n) {
                true => [220 + noise(i), 20, 20],
                false => [20, 30, 200 + noise(i)],
            })
            .collect();
        let m = 4 * n;
        let alpha: Vec<u8> = (0..m * m)
            .map(|i| {
                if red(i / m / 4) && i / m % 4 == 2 {
                    255
                } else {
                    0
                }
            })
            .collect();
        let mask = (gray_mask(m as i64), alpha);
        let ([image, _], log) = compress_masked(n as i64, ("DeviceRGB", samples), "SMask", mask);
        assert!(log.iter().any(|l| l.contains("[bled]")), "{log:?}");
        assert!(
            image.2.chunks(3).all(|p| p[0] > 180 && p[2] < 80),
            "{log:?}"
        );
    }

    #[test]
    fn hidden_pixels_are_those_that_all_of_the_mask_hides() {
        let sizes = [1, 2, 3, 5, 7, 12];
        for (i, (w, h)) in sizes
            .iter()
            .flat_map(|&w| sizes.map(|h| (w, h)))
            .enumerate()
        {
            for (mw, mh) in sizes.iter().flat_map(|&w| sizes.map(|h| (w, h))) {
                let alpha: Vec<u8> = (0..mw * mh)
                    .map(|k| u8::from((k * 7 + i * 5 + k / 3) % 4 == 0))
                    .collect();
                let mut doc = Document::with_version("1.7");
                let mut dict = gray_mask(mw as i64);
                dict.set("Height", mh as i64);
                let mask = doc.add_object(Stream::new(dict, alpha.clone()));
                let image =
                    doc.add_object(Stream::new(dictionary! { "SMask" => mask }, Vec::new()));
                let near = |p: usize, of: usize, m: usize, n: usize| {
                    let far = if n < of { of } else { 0 };
                    m * of < (p + 1) * n + far && p * n < (m + 1) * of + far
                };
                let is_hidden = |x: usize, y: usize| {
                    (0..mw * mh).all(|k| {
                        let covers = near(x, w, k % mw, mw) && near(y, h, k / mw, mh);
                        !covers || alpha[k] == 0
                    })
                };
                let expected: Vec<bool> = (0..w * h).map(|p| is_hidden(p % w, p / w)).collect();
                let mut found = None;
                fill_hidden(&doc, image, (w as i64, h as i64), |hidden| {
                    found = Some(hidden)
                });
                let mixed = expected.contains(&true) && expected.contains(&false);
                assert_eq!(found, mixed.then_some(expected), "{w}x{h} {mw}x{mh}");
            }
        }
        // Each axis on its own: no more work than there are samples.
        let mut doc = Document::with_version("1.7");
        let mut dict = gray_mask(1);
        dict.set("Height", 65_535);
        let mut alpha = vec![0; 65_535];
        alpha[65_534] = 255;
        let mask = doc.add_object(Stream::new(dict, alpha));
        let image = doc.add_object(Stream::new(dictionary! { "SMask" => mask }, Vec::new()));
        for _ in 0..100 {
            let hidden = fill_hidden(&doc, image, (65_535, 1), |_| panic!());
            assert_eq!(hidden, Hidden::Nothing);
        }
    }
}
