//! The file header, `startxref`, and the cross-reference sections:
//! classic tables, cross-reference streams, the `/Prev` chain and a hybrid
//! file's `/XRefStm`.
//!
//! As in [`super::parse`], every rule matches how documents were read
//! before, quirks included: a table's entry count is ignored (entries are
//! read while they parse), and a stream's `/Length` that is a reference never
//! resolves here.
//!
//! What differs is that the `/XRefStm` of every section counts, ranking
//! below the table it belongs to and above older sections (only that of the
//! newest did, below the next older table, so that objects came out as they
//! were before an update), and that the work is bounded per document: rows of all
//! sections together, bytes inflated from cross-reference streams, and the
//! parse budget for trailers and stream dictionaries. And with
//! [`Parser::lenient`], an object that a section lists as deleted is not
//! looked for in older ones. Rows are read
//! straight from the data, so a wide `/W` allocates nothing.

use std::collections::HashSet;

use crate::model::{Dictionary, Object, Stream, Xref, XrefEntry};

use super::parse::{ParseError, Parser, is_whitespace};
use super::rebuild::{blanks, has_header, header_at};
use super::{Limits, LoadError, inflate};

/// Rows of every cross-reference section of one document, read or skipped.
pub(crate) const MAX_ROWS: u64 = 4 << 20;
/// Bytes inflated from every cross-reference stream of one document.
pub(crate) const MAX_STREAM_BYTES: usize = 256 << 20;

/// What the cross-reference sections say about a document.
#[derive(Debug)]
#[cfg_attr(not(test), allow(dead_code))]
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
pub(crate) struct Spend {
    rows: u64,
    inflated: usize,
}

impl Spend {
    pub(crate) fn new() -> Self {
        Spend {
            rows: MAX_ROWS,
            inflated: MAX_STREAM_BYTES,
        }
    }

    pub(crate) fn row(&mut self) -> Result<(), LoadError> {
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
    let (version, binary_mark) = head(buf)?;
    let xref_start = xref_start(buf, parser.lenient)?;
    if xref_start > buf.len() {
        return Err(LoadError::Start);
    }
    let mut spend = Spend::new();

    let (mut xref, mut trailer) = section(buf, xref_start, parser, &mut spend)?;
    let mut streams = HashSet::new();
    let mut prev = hybrid(
        buf,
        &mut xref,
        &mut trailer,
        &mut streams,
        parser,
        &mut spend,
    )?;
    let mut seen = HashSet::new();
    while let Some(offset) = prev {
        if !seen.insert(offset) {
            break;
        }
        if offset < 0 || offset as usize > buf.len() {
            return Err(LoadError::PrevStart);
        }
        let (mut older, mut older_trailer) = section(buf, offset as usize, parser, &mut spend)?;
        prev = hybrid(
            buf,
            &mut older,
            &mut older_trailer,
            &mut streams,
            parser,
            &mut spend,
        )?;
        xref.merge(older);
    }

    if xref.max_id() == u32::MAX {
        return Err(LoadError::Xref);
    }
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

/// Add to `xref` what the `/XRefStm` of the section just read lists: objects
/// that are hidden from readers that do not know object streams. Takes that
/// and `/Prev` out of its `trailer`, and gives the latter. One of `streams`
/// was read before: it has nothing to add, and could be named by any number
/// of sections.
fn hybrid(
    buf: &[u8],
    xref: &mut Xref,
    trailer: &mut Dictionary,
    streams: &mut HashSet<i64>,
    parser: &mut Parser,
    spend: &mut Spend,
) -> Result<Option<i64>, LoadError> {
    let prev = trailer.remove(b"Prev");
    let prev = prev.and_then(|prev| prev.as_i64().ok());
    let offset = match trailer.remove(b"XRefStm") {
        None | Some(Object::Null) => return Ok(prev),
        // Not a number, which leads nowhere either.
        Some(offset) => offset.as_i64().unwrap_or(-1),
    };
    if !streams.insert(offset) {
        return Ok(prev);
    }
    let listed = if offset < 0 || offset as usize > buf.len() {
        Err(LoadError::StreamStart)
    } else {
        section(buf, offset as usize, parser, spend)
    };
    // Without it, members of object streams that no section lists are still
    // read, but not if the document is encrypted; and older sections may
    // list older copies of them.
    let is_encrypted = !matches!(trailer.get(b"Encrypt"), Err(_) | Ok(Object::Null));
    let is_needed = prev.is_some() || is_encrypted;
    match listed {
        Ok((listed, _)) => xref.merge_hidden(listed),
        Err(error) if is_needed || matches!(error, LoadError::Budget(_)) => return Err(error),
        Err(_) => {}
    }
    Ok(prev)
}

/// The version in the header, and the comment after its line when all its
/// bytes are high.
pub(crate) fn head(buf: &[u8]) -> Result<(String, Option<Vec<u8>>), LoadError> {
    let version = header(buf).ok_or(LoadError::Header)?;
    let binary_mark = buf
        .iter()
        .position(|&c| c == b'\n')
        .and_then(|newline| comment_line(&buf[newline + 1..]))
        .filter(|mark| mark.iter().all(|&c| c >= 128));
    Ok((version, binary_mark))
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
/// last `%%EOF` of the last 512 bytes, or when `lenient` the last in the file if
/// what comes after it [`is_text`].
///
/// When `lenient`, there may be any [`spaces`] before and after the offset. And
/// one that comes after that `%%EOF` counts instead: the end
/// of the file is gone, and what ends in `%%EOF` is only an older revision. If
/// there is just something else of an update there, no offset is right.
fn xref_start(buf: &[u8], lenient: bool) -> Result<usize, LoadError> {
    let far = |lenient: bool| {
        let eof = lenient.then(|| last(buf, b"%%EOF", 0)).flatten();
        eof.filter(|&eof| is_text(&buf[eof + 5..]))
    };
    let eof = last(buf, b"%%EOF", buf.len() - buf.len().min(512))
        .or_else(|| far(lenient))
        .filter(|&eof| eof > 25)
        .ok_or(LoadError::Start)?;
    if lenient {
        let after = eof + 5;
        if let Some(at) = last(buf, b"startxref", after) {
            let (value, p) = offset_at(buf, at + 9, true).ok_or(LoadError::Start)?;
            let rest = buf[p..].trim_ascii();
            return match b"%%EOF".starts_with(rest) {
                true => Ok(value),
                false => Err(LoadError::Start),
            };
        }
        if goes_on(buf, after) {
            return Err(LoadError::Start);
        }
        let at = last(&buf[..eof], b"startxref", eof - eof.min(512)).ok_or(LoadError::Start)?;
        let (value, p) = offset_at(buf, at + 9, true).ok_or(LoadError::Start)?;
        return match spaces(buf, p) == eof {
            true => Ok(value),
            false => Err(LoadError::Start),
        };
    }
    let at = last(&buf[..eof], b"startxref", eof - 25).ok_or(LoadError::Start)?;
    let (value, mut p) = offset_at(buf, at + 9, false).ok_or(LoadError::Start)?;
    while buf.get(p) == Some(&b' ') {
        p += 1;
    }
    p = eol(buf, p).ok_or(LoadError::Start)?;
    if !buf[p..].starts_with(b"%%EOF") {
        return Err(LoadError::Start);
    }
    Ok(value)
}

/// Whether `tail` is only text, such as the web page that a server sent along
/// with a document, and has none of the words that an update would leave. Bytes
/// of 255 are what erased memory has.
fn is_text(tail: &[u8]) -> bool {
    let has = |word: &[u8]| tail.windows(word.len()).any(|w| w == word);
    let is_trailer = |at: usize| tail[blanks(tail, at + 7)..].starts_with(b"<<");
    // Of a cross-reference table: `0000000009 00000 n`.
    let is_row = |w: &[u8]| {
        let is_number = |part: &[u8]| part.iter().all(u8::is_ascii_digit);
        matches!(w[17], b'n' | b'f')
            && w[10] == b' '
            && w[16] == b' '
            && is_number(&w[..10])
            && is_number(&w[11..16])
    };
    let mut words = tail.windows(7).enumerate();
    tail.iter()
        .all(|c| !matches!(c, ..b' ' | 127 | 255) || matches!(c, b'\t' | b'\n' | b'\r' | 12))
        && !has(b"%PDF-")
        && !has(b"startxref")
        && !has(b"endobj")
        && !has(b"endstream")
        && !words.any(|(at, w)| w == b"trailer" && is_trailer(at))
        && !tail.windows(18).any(is_row)
        && !has_header(tail)
}

/// Whether a document goes on at `p`, after an `%%EOF`: with an update, or
/// with the end of a stream that has a whole document in it. Other text may
/// follow a document, even one that talks about objects and streams.
fn goes_on(buf: &[u8], mut p: usize) -> bool {
    loop {
        p = blanks(buf, p);
        let rest = &buf[p..];
        // Another document is no update.
        if !rest.starts_with(b"%") || rest.starts_with(b"%PDF-") {
            return header_at(buf, p).is_some()
                || rest.starts_with(b"xref")
                || rest.starts_with(b"endstream");
        }
        let line = rest.iter().take_while(|c| !matches!(c, b'\r' | b'\n'));
        p += line.count();
    }
}

/// Whitespace but zeros, which may stand where something was lost.
fn is_space(c: u8) -> bool {
    c != 0 && is_whitespace(c)
}

/// Where the spaces at `p` end.
fn spaces(buf: &[u8], p: usize) -> usize {
    p + buf[p..].iter().take_while(|&&c| is_space(c)).count()
}

/// The number on the line after the one `p` is on, or when `lenient` after any
/// whitespace, and where it ends.
fn offset_at(buf: &[u8], mut p: usize, lenient: bool) -> Option<(usize, usize)> {
    if lenient {
        p = Some(spaces(buf, p)).filter(|&after| after > p)?;
    } else {
        if buf.get(p) == Some(&b' ') {
            p += 1;
        }
        p = eol(buf, p)?;
        while buf.get(p) == Some(&b' ') {
            p += 1;
        }
    }
    let signed = p + usize::from(matches!(buf.get(p), Some(b'+' | b'-')));
    let digits = buf[signed..].iter().take_while(|c| c.is_ascii_digit());
    let end = signed + digits.count();
    if end == signed {
        return None;
    }
    let value: i64 = std::str::from_utf8(&buf[p..end]).ok()?.parse().ok()?;
    // A negative value wraps past the end and is refused there.
    Some((value as usize, end))
}

/// The section at `offset`: a table and its trailer, or else a
/// cross-reference stream. Some offsets lead to the end of the line before it.
fn section(
    buf: &[u8],
    mut offset: usize,
    parser: &mut Parser,
    spend: &mut Spend,
) -> Result<(Xref, Dictionary), LoadError> {
    if parser.lenient {
        // Not more, as any number of sections may lead to the same place.
        let near = &buf[offset..buf.len().min(offset + 4)];
        offset += near.iter().take_while(|&&c| is_space(c)).count();
    }
    if let Some(table) = table(buf, offset, parser, spend)? {
        let (xref, trailer) = table;
        return Ok((xref, trailer));
    }
    let object = match parser.indirect_object(offset, None, &mut |_, _| None) {
        Ok((_, object)) => object,
        Err(ParseError::Budget) => return Err(LoadError::Budget("cross-reference objects")),
        Err(_) => return Err(LoadError::Trailer),
    };
    match object {
        Object::Stream(stream) => xref_stream(stream, parser.lenient, spend),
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
    let mut xref = Xref::default();
    let mut sections = 0;
    while let Some((first, entries)) = subsection_head(buf, p) {
        p = entries;
        sections += 1;
        let mut index = 0usize;
        while let Some((entry, end)) = table_entry(buf, p) {
            spend.row()?;
            let number = first.wrapping_add(index) as u32;
            match entry {
                Row::Used(offset, generation) => {
                    xref.insert(number, XrefEntry::Normal { offset, generation });
                }
                // The first row of a table is object 0, though some count from
                // 1.
                Row::Free(65535) if sections == 1 && index == 0 => {}
                Row::Free(_) if parser.lenient => {
                    xref.freed.insert(number);
                }
                Row::Free(_) | Row::Neither => {}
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
    let trailer = match parser.dictionary_at(p + 7) {
        Ok((trailer, _)) => trailer,
        Err(ParseError::Budget) => return Err(LoadError::Budget("cross-reference objects")),
        Err(_) => return Ok(None),
    };
    if trailer.get(b"Size").and_then(Object::as_i64).is_err() {
        return Err(LoadError::Trailer);
    }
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

enum Row {
    /// An offset and a generation.
    Used(u32, u16),
    /// The generation that the number may be used with next.
    Free(u32),
    /// A generation that does not fit.
    Neither,
}

/// `offset generation n|f` and its two-byte end, and where it ends.
fn table_entry(buf: &[u8], p: usize) -> Option<(Row, usize)> {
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
    let entry = match u16::try_from(generation) {
        _ if !in_use => Row::Free(generation),
        Ok(generation) => Row::Used(offset, generation),
        Err(_) => Row::Neither,
    };
    Some((entry, p + 4))
}

/// The rows of a cross-reference stream, those of deleted objects only
/// `with_freed`, and its dictionary as a trailer.
pub(crate) fn xref_stream(
    mut stream: Stream,
    with_freed: bool,
    spend: &mut Spend,
) -> Result<(Xref, Dictionary), LoadError> {
    if stream.dict.has(b"Filter") {
        inflate(
            &mut stream,
            with_freed,
            &mut spend.inflated,
            Limits {
                bytes: "cross-reference stream bytes",
                rows: "cross-reference predictor rows",
            },
        )?;
    }
    let mut dict = stream.dict;
    let data = stream.content;
    let size = dict
        .get(b"Size")
        .and_then(Object::as_i64)
        .map_err(|_| LoadError::Xref)?;
    let mut xref = Xref::default();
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
                    if with_freed {
                        xref.freed.insert(id);
                    }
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

/// The first number and the count of each range of objects that a
/// cross-reference stream lists.
pub(crate) fn ranges(dict: &Dictionary) -> Option<Vec<(i64, i64)>> {
    let size = dict.get(b"Size").and_then(Object::as_i64).ok()?;
    let index = dict.get(b"Index").and_then(integers);
    let index = index.unwrap_or_else(|_| vec![0, size]);
    let pairs = index.as_chunks::<2>().0.iter();
    Some(pairs.map(|&[first, count]| (first, count)).collect())
}

fn integers(array: &Object) -> crate::model::Result<Vec<i64>> {
    array.as_array()?.iter().map(Object::as_i64).collect()
}

#[cfg(test)]
mod tests;
