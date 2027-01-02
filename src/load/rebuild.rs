//! Finding the objects of a document whose cross-reference table is in the
//! wrong place or has wrong offsets, by reading the whole file from start to
//! end.
//!
//! What is found may be out of date or not the document's own without any
//! sign of it in the document. Such a file was refused before this existed,
//! and still is wherever there is doubt ([`DOUBT`]): it is better not read
//! than read as what it is not.
//!
//! So only a file that was written in one go is read, with nothing wrong but
//! where its table is and the offsets in it. A file that was updated holds
//! older copies of its objects, and damage can remove what tells that they
//! are old. Every byte outside of streams must make sense, streams must have
//! the length they say, and the table must list what is found.

use std::collections::{HashMap, HashSet};

use crate::model::{Dictionary, Document, Object, ObjectId, Stream, Xref, XrefEntry};

use super::crypt::Decryptor;
use super::parse::{Budget, ParseError, Parser, is_whitespace};
use super::xref::{self, MAX_ROWS, Spend};
use super::{LoadError, MAX_NUMBER, objects};

const TOO_MUCH: LoadError = LoadError::Budget("a document without its cross-reference table");
/// What was found may not be the document. The reason why its sections could
/// not be read is what gets reported.
const DOUBT: LoadError = LoadError::Xref;

/// What a cross-reference section says about an object.
#[derive(Clone, Copy, PartialEq)]
enum Claim {
    Free,
    /// It stands on its own.
    Own,
    /// It is in this object stream.
    In(u32),
}

/// What is found in a file.
struct Found {
    xref: Xref,
    /// Object streams.
    containers: Vec<u32>,
    /// Cross-reference streams, which need not list themselves.
    lists: Vec<u32>,
    /// The trailer, or the dictionary of the cross-reference stream, of each
    /// section.
    trailers: Vec<Dictionary>,
    /// What the sections say.
    claims: HashMap<u32, Claim>,
    /// Whether the first object says that the file is linearized, which has
    /// two sections: one for the first page, that leads to the other.
    linearized: bool,
    /// Whether anything but a trailer says that the document is encrypted.
    encrypted: bool,
}

/// Entries for the objects found in `buf`, and the trailer.
pub(crate) fn rebuild(buf: &[u8], budget: &mut Budget) -> Result<(Xref, Dictionary), LoadError> {
    let mut found = scan(buf, budget)?;
    let mut trailer = match &found.trailers[..] {
        [only] if !found.linearized && !only.has(b"Prev") => only,
        [first, second] if found.linearized && first.has(b"Prev") && !second.has(b"Prev") => {
            // The second need not say much.
            for key in [&b"Encrypt"[..], b"Root"] {
                let value = second.get(key).ok();
                if value.is_some() && value != first.get(key).ok() {
                    return Err(DOUBT);
                }
            }
            first
        }
        _ => return Err(DOUBT),
    }
    .clone();
    if !trailer.has(b"Root") || found.trailers.iter().any(|t| t.has(b"XRefStm")) {
        return Err(DOUBT);
    }
    let encrypt = trailer.get(b"Encrypt").ok();
    let encrypt = encrypt.filter(|encrypt| !matches!(encrypt, Object::Null));
    if encrypt.is_none() && found.encrypted {
        return Err(DOUBT);
    }
    let decryptor = match encrypt {
        Some(Object::Reference(id)) => decryptor(buf, &found.xref, *id, &trailer, budget)?,
        _ => None,
    };
    // The object streams of a document that stays closed cannot be read, and
    // neither can it be used.
    if decryptor.is_some() || encrypt.is_none() {
        add_members(buf, &mut found, decryptor.as_ref(), budget)?;
        found.compare()?;
    }
    for key in [
        &b"Prev"[..],
        b"Length",
        b"W",
        b"Index",
        b"Filter",
        b"DecodeParms",
    ] {
        trailer.remove(key);
    }
    Ok((found.xref, trailer))
}

/// Whether everything that was found could be read, and is all that the
/// document refers to.
pub(crate) fn is_whole(doc: &Document) -> bool {
    let is_there = |id: &ObjectId| doc.objects.contains_key(id);
    let numbers: HashSet<u32> = doc.objects.keys().map(|id| id.0).collect();
    let found = doc.reference_table.entries.keys();
    let unread = found.filter(|number| !numbers.contains(number)).count();
    // The encryption dictionary of a decrypted document is left out.
    unread == usize::from(doc.decrypted) && crate::reachable(doc).iter().all(is_there)
}

impl Found {
    fn insert(&mut self, number: u32, entry: XrefEntry) -> Result<(), LoadError> {
        if number == 0 || number > MAX_NUMBER || self.xref.get(number).is_some() {
            return Err(DOUBT);
        }
        self.xref.insert(number, entry);
        Ok(())
    }

    /// Take what a section says, and its trailer.
    fn section(&mut self, rows: Vec<(u32, Claim)>, trailer: Dictionary) {
        // The word before it may be damaged.
        self.encrypted |= trailer
            .iter()
            .any(|(key, value)| key != b"Encrypt" && value.as_dict().is_ok_and(tells_encryption));
        self.claims.extend(rows);
        self.trailers.push(trailer);
    }

    /// Compare what is found with what the sections say.
    fn compare(&self) -> Result<(), LoadError> {
        let found = self.xref.entries.iter().all(|(number, entry)| {
            match (entry, self.claims.get(number)) {
                (XrefEntry::Normal { .. }, Some(Claim::Own)) => true,
                (XrefEntry::Normal { .. }, _) => self.lists.contains(number),
                (XrefEntry::Compressed { container, .. }, claim) => {
                    claim == Some(&Claim::In(*container))
                }
            }
        });
        let listed = self
            .claims
            .iter()
            .all(|(number, claim)| *claim == Claim::Free || self.xref.get(*number).is_some());
        if found && listed { Ok(()) } else { Err(DOUBT) }
    }
}

/// Read the file from start to end, for the objects that stand on their own.
fn scan(buf: &[u8], budget: &mut Budget) -> Result<Found, LoadError> {
    budget.scanned = budget
        .scanned
        .checked_sub(buf.len() as u64)
        .ok_or(TOO_MUCH)?;
    // Going by what looks like a header: enough to look up lengths, which
    // must lead to `endstream`.
    let last = headers(buf)?;
    let mut lengths: HashMap<ObjectId, Option<i64>> = HashMap::new();
    let mut out_of_budget = false;
    let mut length = |id: ObjectId, budget: &mut Budget| {
        if let Some(&known) = lengths.get(&id) {
            return known;
        }
        let mut parser = Parser::new(buf, *budget);
        let found = parser.indirect_object(*last.get(&id)?, Some(id), &mut |_, _| None);
        *budget = parser.budget();
        out_of_budget |= matches!(found, Err(ParseError::Budget));
        let value = found.ok().and_then(|(_, object)| object.as_i64().ok());
        lengths.insert(id, value);
        value
    };

    let mut found = Found {
        xref: Xref::default(),
        containers: Vec::new(),
        lists: Vec::new(),
        trailers: Vec::new(),
        claims: HashMap::new(),
        linearized: false,
        encrypted: false,
    };
    let mut parser = Parser::new(buf, *budget);
    parser.repair = true;
    let mut spend = Spend::new();
    // Whether the last thing read is a section: `startxref` must follow one,
    // and the file must end after that.
    let mut after_section = false;
    let mut section = 0;
    let mut ended = false;
    let mut p = 0;
    loop {
        let start = blanks(buf, p);
        if has_gap(&buf[p..start]) {
            return Err(DOUBT);
        }
        p = start;
        let rest = &buf[p..];
        if rest.is_empty() {
            break;
        }
        if after_section {
            let end = rest
                .starts_with(b"startxref")
                .then(|| end(buf, p + 9, section));
            p = end.flatten().ok_or(DOUBT)?;
            (after_section, ended) = (false, true);
            continue;
        }
        if rest[0] == b'%' {
            let line = rest.iter().take_while(|c| !matches!(c, b'\r' | b'\n'));
            let line = &rest[..line.count()];
            // Another document, or what may have been something else.
            let hides = |word: &[u8]| line.windows(word.len()).any(|w| w == word);
            if p > 0 && (hides(b"%PDF-") || hides(b"%%EOF"))
                || hides(b"obj")
                || hides(b"trailer")
                || has_gap(line)
            {
                return Err(DOUBT);
            }
            p += line.len();
            continue;
        }
        ended = false;
        if rest.starts_with(b"xref") {
            let rows;
            (rows, p) = table(buf, p + 4, &mut spend)?.ok_or(DOUBT)?;
            let trailer = match parser.dictionary_at(p + 7) {
                Ok((trailer, end)) => {
                    p = end;
                    trailer
                }
                Err(ParseError::Budget) => return Err(TOO_MUCH),
                Err(_) => return Err(DOUBT),
            };
            if has_gap(&buf[start..p]) {
                return Err(DOUBT);
            }
            found.section(rows, trailer);
            (after_section, section) = (true, start);
            continue;
        }

        let ((number, generation), _) = header_at(buf, p).ok_or(DOUBT)?;
        let object = match parser.indirect_object(p, None, &mut length) {
            Ok((_, object)) => object,
            Err(ParseError::Budget) => return Err(TOO_MUCH),
            Err(_) => return Err(DOUBT),
        };
        p = parser.end;
        let mut data = 0;
        if let Object::Stream(stream) = &object {
            // The length is wrong or unknown.
            if parser.repaired || stream.start_position.is_some() {
                return Err(DOUBT);
            }
            data = stream.content.len();
        }
        // What comes before the data, that is, which ends the object but for
        // a line end and `endstream`.
        if has_gap(&buf[start..p - data]) {
            return Err(DOUBT);
        }
        for keyword in [&b"endstream"[..], b"endobj"] {
            let next = blanks(buf, p);
            if buf[next..].starts_with(keyword) {
                p = next + keyword.len();
            }
        }

        let first = found.xref.entries.is_empty();
        let offset = u32::try_from(start).map_err(|_| DOUBT)?;
        found.insert(number, XrefEntry::Normal { offset, generation })?;
        let dict = match &object {
            Object::Stream(stream) => &stream.dict,
            Object::Dictionary(dict) => dict,
            _ => continue,
        };
        found.linearized |= first && dict.has(b"Linearized");
        if dict.has_type(b"ObjStm") {
            found.containers.push(number);
        }
        if !dict.has_type(b"XRef") {
            found.encrypted |= dict.has(b"Encrypt") || tells_encryption(dict);
            continue;
        }
        let trailer = dict.clone();
        let Object::Stream(stream) = object else {
            return Err(DOUBT);
        };
        let rows = stream_rows(stream, &mut spend)?.ok_or(DOUBT)?;
        found.lists.push(number);
        found.section(rows, trailer);
        (after_section, section) = (true, start);
    }
    *budget = parser.budget();
    if out_of_budget {
        return Err(TOO_MUCH);
    }
    if ended { Ok(found) } else { Err(DOUBT) }
}

/// Where the `%%EOF` after `startxref` ends, whose number is at `p`. If that
/// leads past the section just read, which starts at `section`, something is
/// gone: maybe an update, with another section.
fn end(buf: &[u8], p: usize, section: usize) -> Option<usize> {
    let (offset, q) = number_at::<usize>(buf, blanks(buf, p))?;
    let end = blanks(buf, q) + 5;
    let sound = offset <= section && !has_gap(&buf[p..end.min(buf.len())]);
    (sound && buf[..end.min(buf.len())].ends_with(b"%%EOF")).then_some(end)
}

/// Whether part of `syntax` seems to have been zeroed. As it is whitespace
/// that would not be noticed.
fn has_gap(syntax: &[u8]) -> bool {
    syntax.windows(8).any(|w| w == [0; 8])
}

/// Where the whitespace at `p` ends.
pub(super) fn blanks(buf: &[u8], p: usize) -> usize {
    p + buf[p..].iter().take_while(|&&c| is_whitespace(c)).count()
}

/// Where the digits at `p` end.
fn digits(buf: &[u8], p: usize) -> usize {
    p + buf[p..].iter().take_while(|c| c.is_ascii_digit()).count()
}

/// The number at `p`, and where it ends.
fn number_at<T: std::str::FromStr>(buf: &[u8], p: usize) -> Option<(T, usize)> {
    let end = digits(buf, p);
    let number = std::str::from_utf8(&buf[p..end]).ok()?.parse().ok()?;
    Some((number, end))
}

/// The number and generation in the `N G obj` at `p`, and where it ends.
pub(super) fn header_at(buf: &[u8], p: usize) -> Option<(ObjectId, usize)> {
    let (number, end) = number_at(buf, p)?;
    let p = blanks(buf, end);
    let (generation, q) = number_at(buf, p)?;
    let q = blanks(buf, q);
    (p > end && buf[q..].starts_with(b"obj")).then_some(((number, generation), q + 3))
}

/// Where each object is written last, going by everything that looks like the
/// header of one.
fn headers(buf: &[u8]) -> Result<HashMap<ObjectId, usize>, LoadError> {
    let mut headers = HashMap::new();
    for (at, _) in buf.windows(3).enumerate().filter(|(_, w)| w == b"obj") {
        let Some(start) = header_before(buf, at) else {
            continue;
        };
        if let Some((id, _)) = header_at(buf, start) {
            if headers.len() as u64 >= MAX_ROWS {
                return Err(TOO_MUCH);
            }
            headers.insert(id, start);
        }
    }
    Ok(headers)
}

/// Whether there is the header of an object anywhere in `buf`.
pub(super) fn has_header(buf: &[u8]) -> bool {
    let mut words = buf.windows(3).enumerate();
    words.any(|(at, w)| w == b"obj" && header_before(buf, at).is_some())
}

/// Where the `N G` before `at` starts.
fn header_before(buf: &[u8], at: usize) -> Option<usize> {
    let back = |mut p: usize, of: fn(u8) -> bool| {
        while p > 0 && of(buf[p - 1]) {
            p -= 1;
        }
        p
    };
    let digit = |c: u8| c.is_ascii_digit();
    let end = back(at, is_whitespace);
    let generation = back(end, digit);
    let gap = back(generation, is_whitespace);
    let number = back(gap, digit);
    (generation < end && gap < generation && number < gap).then_some(number)
}

/// What the table after `xref` says, and where its trailer starts; none if it
/// is not as it must be. How lines end does not matter.
#[expect(clippy::type_complexity)]
fn table(
    buf: &[u8],
    start: usize,
    spend: &mut Spend,
) -> Result<Option<(Vec<(u32, Claim)>, usize)>, LoadError> {
    let mut rows = Vec::new();
    // The number of the next row, and how many are to come.
    let (mut next, mut left) = (0u32, 0u32);
    let mut p = blanks(buf, start);
    while !buf[p..].starts_with(b"trailer") {
        let numbers = number_at::<u32>(buf, p).and_then(|(first, end)| {
            let (second, end) = number_at::<u32>(buf, blanks(buf, end))?;
            Some((first, second, blanks(buf, end)))
        });
        let Some((first, second, end)) = numbers else {
            return Ok(None);
        };
        if left == 0 {
            (next, left) = (first, second);
            p = end;
            continue;
        }
        let claim = match buf.get(end) {
            // Nothing can be there. Some writers list what they left out so.
            Some(b'n') if first == 0 => Claim::Free,
            Some(b'n') => Claim::Own,
            Some(b'f') => Claim::Free,
            _ => return Ok(None),
        };
        spend.row()?;
        // Tables that count from 1 though they start with object 0 are common.
        if rows.is_empty() && next == 1 && claim == Claim::Free && second == 65535 {
            next = 0;
        }
        rows.push((next, claim));
        let Some(after) = next.checked_add(1) else {
            return Ok(None);
        };
        (next, left) = (after, left - 1);
        p = blanks(buf, end + 1);
    }
    Ok((left == 0).then_some((rows, p)))
}

/// What a cross-reference stream says, or none if it cannot be read.
fn stream_rows(stream: Stream, spend: &mut Spend) -> Result<Option<Vec<(u32, Claim)>>, LoadError> {
    let Some(ranges) = xref::ranges(&stream.dict) else {
        return Ok(None);
    };
    let entries = match xref::xref_stream(stream, false, spend) {
        Ok((entries, _)) => entries,
        Err(LoadError::Budget(_)) => return Err(TOO_MUCH),
        Err(_) => return Ok(None),
    };
    // As many as were read just now, so no more than allowed.
    let numbers = ranges
        .into_iter()
        .flat_map(|(first, count)| (0..count).map(move |i| first.wrapping_add(i) as u32));
    let claim = |number| match entries.get(number) {
        Some(XrefEntry::Normal { offset: 1.., .. }) => Claim::Own,
        Some(XrefEntry::Compressed { container, .. }) => Claim::In(*container),
        _ => Claim::Free,
    };
    Ok(Some(
        numbers.map(|number| (number, claim(number))).collect(),
    ))
}

/// Whether `dict` is an encryption dictionary, going by its keys.
fn tells_encryption(dict: &Dictionary) -> bool {
    dict.has(b"O") && dict.has(b"U")
        || dict.has(b"Filter") && (dict.has(b"Recipients") || dict.has(b"CF"))
}

/// What decrypts the document, if the empty password does.
fn decryptor(
    buf: &[u8],
    xref: &Xref,
    id: ObjectId,
    trailer: &Dictionary,
    budget: &mut Budget,
) -> Result<Option<Decryptor>, LoadError> {
    let Some(&XrefEntry::Normal { offset, .. }) = xref.get(id.0) else {
        return Ok(None);
    };
    let mut parser = Parser::new(buf, *budget);
    let encrypt = parser.indirect_object(offset as usize, Some(id), &mut |_, _| None);
    *budget = parser.budget();
    match encrypt {
        Ok((_, Object::Dictionary(encrypt))) => Decryptor::new(&encrypt, trailer),
        Err(ParseError::Budget) => Err(TOO_MUCH),
        _ => Ok(None),
    }
}

/// Add entries for the objects in object streams.
fn add_members(
    buf: &[u8],
    found: &mut Found,
    decryptor: Option<&Decryptor>,
    budget: &mut Budget,
) -> Result<(), LoadError> {
    let containers = std::mem::take(&mut found.containers);
    let numbers = objects::member_numbers(buf, &found.xref, &containers, decryptor, budget)?;
    let mut rows = 0;
    for (&container, numbers) in containers.iter().zip(numbers) {
        for (index, number) in numbers.ok_or(DOUBT)?.into_iter().enumerate() {
            rows += 1;
            if rows > MAX_ROWS {
                return Err(TOO_MUCH);
            }
            let index = u16::try_from(index).map_err(|_| DOUBT)?;
            found.insert(number, XrefEntry::Compressed { container, index })?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
