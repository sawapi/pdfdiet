//! The file header, `startxref`, and the cross-reference sections:
//! classic tables, cross-reference streams, the `/Prev` chain and a hybrid
//! file's `/XRefStm`.
//!
//! As in [`super::parse`], every rule matches how documents were read
//! before, quirks included: a table's entry count is ignored (entries are
//! read while they parse), only the newest trailer's `/XRefStm` is read and
//! only when it has a `/Prev`, ranking below that older table, and a
//! stream's `/Length` that is a reference never resolves here.
//!
//! What differs is that the work is bounded per document: rows of all
//! sections together, bytes inflated from cross-reference streams, and the
//! parse budget for trailers and stream dictionaries. Rows are read
//! straight from the data, so a wide `/W` allocates nothing.

use std::collections::HashSet;

use lopdf::xref::{Xref, XrefEntry, XrefType};
use lopdf::{Dictionary, Object};

use super::LoadError;
use super::parse::{ParseError, Parser};
use crate::limits::{MAX_INFLATE, predictor_rows_bounded};

/// Rows of every cross-reference section of one document, read or skipped.
pub(crate) const MAX_ROWS: u64 = 4 << 20;
/// Bytes inflated from every cross-reference stream of one document.
pub(crate) const MAX_STREAM_BYTES: usize = 256 << 20;

/// What the cross-reference sections say about a document.
#[derive(Debug)]
pub(crate) struct Sections {
    /// Where the document starts in the input: at its `%PDF-`, or at 0 when
    /// there is none. Every offset counts from here.
    pub(crate) start: usize,
    pub(crate) version: String,
    /// The comment after the header line, when all its bytes are high.
    pub(crate) binary_mark: Option<Vec<u8>>,
    pub(crate) xref_start: usize,
    pub(crate) trailer: Dictionary,
    pub(crate) xref: Xref,
    /// Rows read and bytes inflated, of [`MAX_ROWS`] and [`MAX_STREAM_BYTES`].
    pub(crate) spent: (u64, usize),
}

/// The work the sections of one document may still do.
struct Spend {
    rows: u64,
    inflated: usize,
}

impl Spend {
    fn row(&mut self) -> Result<(), LoadError> {
        self.rows = self
            .rows
            .checked_sub(1)
            .ok_or(LoadError::Budget("cross-reference rows"))?;
        Ok(())
    }
}

/// Read the header and every cross-reference section of `input`. `parser`
/// must read `&input[start..]`, where `start` is [`document_start`].
pub(crate) fn read(input: &[u8], parser: &mut Parser) -> Result<Sections, LoadError> {
    let start = document_start(input);
    let buf = &input[start..];
    let version = header(buf).ok_or(LoadError::Header)?;
    let binary_mark = buf
        .iter()
        .position(|&c| c == b'\n')
        .and_then(|newline| comment_line(&buf[newline + 1..]))
        .filter(|mark| mark.iter().all(|&c| c >= 128));
    let xref_start = xref_start(buf)?;
    if xref_start > buf.len() {
        return Err(LoadError::Start);
    }
    let mut spend = Spend {
        rows: MAX_ROWS,
        inflated: MAX_STREAM_BYTES,
    };

    let (mut xref, mut trailer) = section(buf, xref_start, parser, &mut spend)?;
    let mut seen = HashSet::new();
    let mut prev = trailer.remove(b"Prev");
    while let Some(offset) = prev.and_then(|offset| offset.as_i64().ok()) {
        if !seen.insert(offset) {
            break;
        }
        if offset < 0 || offset as usize > buf.len() {
            return Err(LoadError::PrevStart);
        }
        let (older, older_trailer) = section(buf, offset as usize, parser, &mut spend)?;
        xref.merge(older);
        // Taken from the newest trailer, so read on the first pass only.
        if let Some(offset) = trailer
            .remove(b"XRefStm")
            .and_then(|offset| offset.as_i64().ok())
        {
            if offset < 0 || offset as usize > buf.len() {
                return Err(LoadError::StreamStart);
            }
            let (stream, _) = section(buf, offset as usize, parser, &mut spend)?;
            xref.merge(stream);
        }
        prev = older_trailer.get(b"Prev").cloned().ok();
    }

    let entries = xref.max_id().checked_add(1).ok_or(LoadError::Xref)?;
    xref.size = entries;
    Ok(Sections {
        start,
        version,
        binary_mark,
        xref_start,
        trailer,
        xref,
        spent: (MAX_ROWS - spend.rows, MAX_STREAM_BYTES - spend.inflated),
    })
}

/// Where the document starts: its first `%PDF-`, else 0.
pub(crate) fn document_start(input: &[u8]) -> usize {
    input.windows(5).position(|w| w == b"%PDF-").unwrap_or(0)
}

fn eol(buf: &[u8], p: usize) -> Option<usize> {
    match buf.get(p..)? {
        [b'\r', b'\n', ..] => Some(p + 2),
        [b'\n' | b'\r', ..] => Some(p + 1),
        _ => None,
    }
}

/// The version in `%PDF-1.7`; anything else on the line is skipped, but
/// the line must end.
fn header(buf: &[u8]) -> Option<String> {
    let rest = buf.strip_prefix(b"%PDF-")?;
    let digits = rest
        .iter()
        .take_while(|&&c| c.is_ascii_digit() || c == b'.')
        .count();
    let line = rest
        .iter()
        .take_while(|&&c| c != b'\r' && c != b'\n')
        .count();
    eol(rest, line)?;
    Some(String::from_utf8_lossy(&rest[..digits]).into_owned())
}

/// The text of a `%` comment that starts `buf` and whose line ends.
fn comment_line(buf: &[u8]) -> Option<Vec<u8>> {
    let rest = buf.strip_prefix(b"%")?;
    let line = rest
        .iter()
        .take_while(|&&c| c != b'\r' && c != b'\n')
        .count();
    eol(rest, line)?;
    Some(rest[..line].to_vec())
}

/// The last `pattern` that starts at or after `from`.
fn last(buf: &[u8], pattern: &[u8], from: usize) -> Option<usize> {
    let pos = buf
        .get(from..)?
        .windows(pattern.len())
        .rposition(|w| w == pattern)?;
    Some(from + pos)
}

/// The offset after `startxref`, which must sit within 25 bytes before the
/// last `%%EOF` of the last 512 bytes.
fn xref_start(buf: &[u8]) -> Result<usize, LoadError> {
    let eof = last(buf, b"%%EOF", buf.len() - buf.len().min(512))
        .filter(|&eof| eof > 25)
        .ok_or(LoadError::Start)?;
    let at = last(&buf[..eof], b"startxref", eof - 25).ok_or(LoadError::Start)?;
    let mut p = at + 9;
    if buf.get(p) == Some(&b' ') {
        p += 1;
    }
    p = eol(buf, p).ok_or(LoadError::Start)?;
    while buf.get(p) == Some(&b' ') {
        p += 1;
    }
    let signed = p + usize::from(matches!(buf.get(p), Some(b'+' | b'-')));
    let end = signed
        + buf[signed..]
            .iter()
            .take_while(|c| c.is_ascii_digit())
            .count();
    if end == signed {
        return Err(LoadError::Start);
    }
    let value: i64 = std::str::from_utf8(&buf[p..end])
        .ok()
        .and_then(|s| s.parse().ok())
        .ok_or(LoadError::Start)?;
    p = end;
    while buf.get(p) == Some(&b' ') {
        p += 1;
    }
    p = eol(buf, p).ok_or(LoadError::Start)?;
    if !buf[p..].starts_with(b"%%EOF") {
        return Err(LoadError::Start);
    }
    // A negative value wraps past the end and is refused there.
    Ok(value as usize)
}

/// The section at `offset`: a table and its trailer, or else a
/// cross-reference stream.
fn section(
    buf: &[u8],
    offset: usize,
    parser: &mut Parser,
    spend: &mut Spend,
) -> Result<(Xref, Dictionary), LoadError> {
    if let Some(table) = table(buf, offset, parser, spend)? {
        let (xref, trailer) = table;
        return Ok((xref, trailer));
    }
    let object = match parser.indirect_object(offset, None, &mut |_| None) {
        Ok((_, object)) => object,
        Err(ParseError::Budget) => return Err(LoadError::Budget("cross-reference objects")),
        Err(_) => return Err(LoadError::Trailer),
    };
    match object {
        Object::Stream(stream) => xref_stream(stream, spend),
        _ => Err(LoadError::Xref),
    }
}

fn unsigned<T: std::str::FromStr>(buf: &[u8], p: usize) -> Option<(T, usize)> {
    let end = p + buf
        .get(p..)?
        .iter()
        .take_while(|c| c.is_ascii_digit())
        .count();
    if end == p {
        return None;
    }
    Some((std::str::from_utf8(&buf[p..end]).ok()?.parse().ok()?, end))
}

/// A classic table and its trailer at `offset`, or `None` when there is
/// none there, for the caller to try a stream.
fn table(
    buf: &[u8],
    offset: usize,
    parser: &mut Parser,
    spend: &mut Spend,
) -> Result<Option<(Xref, Dictionary)>, LoadError> {
    if !buf[offset..].starts_with(b"xref") {
        return Ok(None);
    }
    let mut p = offset + 4;
    if buf.get(p) == Some(&b' ') {
        p += 1;
    }
    let Some(mut p) = eol(buf, p) else {
        return Ok(None);
    };
    let mut xref = Xref::new(0, XrefType::CrossReferenceTable);
    let mut sections = 0;
    while let Some((first, entries)) = subsection_head(buf, p) {
        p = entries;
        sections += 1;
        let mut index = 0usize;
        while let Some((entry, end)) = table_entry(buf, p) {
            spend.row()?;
            if let Some((offset, generation)) = entry {
                xref.insert(
                    first.wrapping_add(index) as u32,
                    XrefEntry::Normal { offset, generation },
                );
            }
            index += 1;
            p = end;
        }
    }
    if sections == 0 {
        return Ok(None);
    }
    let p = parser.skip_space(p);
    if !buf[p..].starts_with(b"trailer") {
        return Ok(None);
    }
    let trailer = match parser.dictionary_at(parser.skip_space(p + 7)) {
        Ok((trailer, _)) => trailer,
        Err(ParseError::Budget) => return Err(LoadError::Budget("cross-reference objects")),
        Err(_) => return Ok(None),
    };
    let size = trailer
        .get(b"Size")
        .and_then(Object::as_i64)
        .map_err(|_| LoadError::Trailer)?;
    xref.size = size as u32;
    Ok(Some((xref, trailer)))
}

/// `first count` and an end of line, and where the entries start. The
/// count is not used.
fn subsection_head(buf: &[u8], p: usize) -> Option<(usize, usize)> {
    let (first, p) = unsigned::<usize>(buf, p)?;
    if buf.get(p) != Some(&b' ') {
        return None;
    }
    let (_count, mut p) = unsigned::<u32>(buf, p + 1)?;
    if buf.get(p) == Some(&b' ') {
        p += 1;
    }
    Some((first, eol(buf, p)?))
}

/// `offset generation n|f` and its two-byte end, and where it ends. The
/// entry is `None` when free or when the generation does not fit.
fn table_entry(buf: &[u8], p: usize) -> Option<(Option<(u32, u16)>, usize)> {
    let (offset, p) = unsigned::<u32>(buf, p)?;
    if buf.get(p) != Some(&b' ') {
        return None;
    }
    let (generation, p) = unsigned::<u32>(buf, p + 1)?;
    if buf.get(p) != Some(&b' ') {
        return None;
    }
    let in_use = match buf.get(p + 1)? {
        b'n' => true,
        b'f' => false,
        _ => return None,
    };
    if !matches!(buf.get(p + 2..p + 4)?, b" \r" | b" \n" | b"\r\n") {
        return None;
    }
    let entry = in_use
        .then(|| u16::try_from(generation).ok().map(|g| (offset, g)))
        .flatten();
    Some((entry, p + 4))
}

/// The rows of a cross-reference stream, and its dictionary as a trailer.
fn xref_stream(
    mut stream: lopdf::Stream,
    spend: &mut Spend,
) -> Result<(Xref, Dictionary), LoadError> {
    if stream.is_compressed() {
        inflate(&mut stream, spend)?;
    }
    let mut dict = stream.dict;
    let data = stream.content;
    let size = dict
        .get(b"Size")
        .and_then(Object::as_i64)
        .map_err(|_| LoadError::Xref)?;
    let mut xref = Xref::new(size as u32, XrefType::CrossReferenceStream);
    let index = dict
        .get(b"Index")
        .and_then(integers)
        .unwrap_or_else(|_| vec![0, size]);
    let widths = dict
        .get(b"W")
        .and_then(integers)
        .map_err(|_| LoadError::Xref)?;
    if widths.len() < 3 || widths[..3].iter().any(|w| w.is_negative()) {
        return Err(LoadError::Xref);
    }
    // Truncates on 32-bit targets, as the reading it replaces did.
    let widths = [widths[0] as usize, widths[1] as usize, widths[2] as usize];
    let mut at = 0usize;
    let mut field = |width: usize| -> Result<u32, LoadError> {
        let end = at
            .checked_add(width)
            .filter(|&end| end <= data.len())
            .ok_or(LoadError::Truncated)?;
        // Big-endian; wider fields keep their low 32 bits.
        let value = data[at..end]
            .iter()
            .fold(0u32, |v, &b| (v << 8).wrapping_add(u32::from(b)));
        at = end;
        Ok(value)
    };
    for &[first, count] in index.as_chunks::<2>().0 {
        for j in 0..count {
            spend.row()?;
            let kind = if widths[0] != 0 { field(widths[0])? } else { 1 };
            let id = first.wrapping_add(j) as u32;
            match kind {
                0 => {
                    field(widths[1])?;
                    field(widths[2])?;
                }
                1 => {
                    let offset = field(widths[1])?;
                    let generation = if widths[2] != 0 { field(widths[2])? } else { 0 } as u16;
                    xref.insert(id, XrefEntry::Normal { offset, generation });
                }
                2 => {
                    let container = field(widths[1])?;
                    let index = field(widths[2])? as u16;
                    xref.insert(id, XrefEntry::Compressed { container, index });
                }
                _ => {}
            }
        }
    }
    dict.remove(b"Length");
    dict.remove(b"W");
    dict.remove(b"Index");
    Ok((xref, dict))
}

/// Decode `stream` in place as the loader being replaced did, one filter
/// at a time with the same parameters for each, but charging every layer's
/// output to the document. A PNG predictor applies only after Flate or LZW,
/// so only those layers have its rows checked.
fn inflate(stream: &mut lopdf::Stream, spend: &mut Spend) -> Result<(), LoadError> {
    let params = stream
        .dict
        .get(b"DecodeParms")
        .and_then(Object::as_dict)
        .ok()
        .cloned();
    let filters: Option<Vec<Vec<u8>>> = stream
        .filters()
        .ok()
        .map(|f| f.iter().map(|n| n.to_vec()).collect());
    let over = |limit: usize| {
        if limit < MAX_INFLATE {
            LoadError::Budget("cross-reference stream bytes")
        } else {
            LoadError::Lopdf(lopdf::DecompressError::MemoryLimitExceeded { limit }.into())
        }
    };
    let mut data = std::mem::take(&mut stream.content);
    match filters {
        // A /Filter that is not a name or an array leaves the data as it is.
        None => {
            let limit = MAX_INFLATE.min(spend.inflated);
            if data.len() > limit {
                return Err(over(limit));
            }
        }
        Some(filters) => {
            for filter in filters {
                if matches!(&filter[..], b"FlateDecode" | b"LZWDecode")
                    && let Some(params) = &params
                {
                    let mut dict = Dictionary::new();
                    dict.set("DecodeParms", params.clone());
                    if !predictor_rows_bounded(&dict) {
                        return Err(LoadError::Budget("cross-reference predictor rows"));
                    }
                }
                let mut dict = Dictionary::new();
                dict.set("Filter", Object::Name(filter));
                if let Some(params) = &params {
                    dict.set("DecodeParms", params.clone());
                }
                let layer = lopdf::Stream::new(dict, data);
                let limit = MAX_INFLATE.min(spend.inflated);
                data = match layer.decompressed_content_with_limit(limit) {
                    Ok(data) => data,
                    Err(lopdf::Error::Decompress(
                        lopdf::DecompressError::MemoryLimitExceeded { .. },
                    )) => {
                        return Err(over(limit));
                    }
                    Err(e) => return Err(LoadError::Lopdf(e)),
                };
                spend.inflated -= data.len().min(spend.inflated);
            }
        }
    }
    stream.dict.remove(b"DecodeParms");
    stream.dict.remove(b"Filter");
    stream.set_content(data);
    Ok(())
}

fn integers(array: &Object) -> lopdf::Result<Vec<i64>> {
    array.as_array()?.iter().map(Object::as_i64).collect()
}

#[cfg(test)]
mod tests;
