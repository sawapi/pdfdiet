//! Finding the objects of a document whose cross-reference sections cannot
//! be read, or do not lead to a page, by looking through the whole file.
//!
//! Objects are taken in the order they are written, and nothing inside one
//! (the data of a stream above all) is taken for another. Of several copies
//! of an object the last counts, as an update is appended to the file; an
//! object in an object stream counts as written where that stream is.
//!
//! Without a table nothing says that an object is missing, or that the one
//! found is out of date. Such a document was refused before this existed, and
//! still is wherever there is doubt ([`DOUBT`]): it is better not read than
//! read as what it is not.

use std::collections::{HashMap, HashSet};

use lopdf::xref::{Xref, XrefEntry, XrefType};
use lopdf::{Dictionary, Document, Object, ObjectId};

use super::crypt::Decryptor;
use super::parse::{Budget, ParseError, Parser, is_regular, is_whitespace};
use super::xref::MAX_ROWS;
use super::{LoadError, MAX_NUMBER, objects};

const TOO_MUCH: LoadError = LoadError::Budget("a document without its cross-reference table");
/// What was found may not be the document. The reason why its sections could
/// not be read is what gets reported.
const DOUBT: LoadError = LoadError::Xref;

/// A keyword that matters unless it is inside an object or a comment.
#[derive(Clone, Copy)]
enum Mark {
    /// `N G obj`, and where it ends.
    Object(usize),
    /// `obj` without numbers before it.
    Stray,
    Trailer,
    Startxref,
    /// `/Encrypt`.
    Encrypt,
}

/// Entries for the objects found in `buf`, and the trailer.
pub(crate) fn rebuild(buf: &[u8], budget: &mut Budget) -> Result<(Xref, Dictionary), LoadError> {
    let mut found = scan(buf, budget)?;
    let mut roots = found.trailers.iter().rev().filter(|t| t.has(b"Root"));
    let mut trailer = roots.next().ok_or(DOUBT)?.clone();
    // All must agree on whether and how the document is encrypted.
    let how = |trailer: &Dictionary| {
        let first_id = |id: &Object| id.as_array().ok()?.first().cloned();
        let encrypt = trailer.get(b"Encrypt").ok().cloned();
        let encrypt = encrypt.filter(|encrypt| !matches!(encrypt, Object::Null))?;
        Some((encrypt, trailer.get(b"ID").ok().and_then(first_id)))
    };
    let encrypted = how(&trailer);
    if roots.any(|older| how(older) != encrypted) || encrypted.is_none() && found.encrypted {
        return Err(DOUBT);
    }

    if found.object_streams {
        let decryptor = match &encrypted {
            Some((Object::Reference(id), _)) => decryptor(buf, &found.xref, *id, &trailer, budget)?,
            _ => None,
        };
        // Those of a document that stays closed cannot be read.
        if decryptor.is_some() || encrypted.is_none() {
            add_members(buf, &mut found, decryptor.as_ref(), budget)?;
        }
    }
    for key in [
        &b"Prev"[..],
        b"XRefStm",
        b"Length",
        b"W",
        b"Index",
        b"Filter",
        b"DecodeParms",
    ] {
        trailer.remove(key);
    }
    found.xref.size = found.xref.max_id() + 1;
    Ok((found.xref, trailer))
}

/// Whether everything the document refers to is there. A file cut short
/// misses some, and compressing the rest would pass for the whole.
pub(crate) fn is_whole(doc: &Document) -> bool {
    crate::reachable(doc)
        .iter()
        .all(|id| doc.objects.contains_key(id))
}

/// Where an object, or the object stream it is in, is written.
fn written_at(xref: &Xref, number: u32) -> Option<u32> {
    match *xref.get(number)? {
        XrefEntry::Normal { offset, .. } => Some(offset),
        XrefEntry::Compressed { container, .. } => match *xref.get(container)? {
            XrefEntry::Normal { offset, .. } => Some(offset),
            _ => None,
        },
        _ => None,
    }
}

struct Found {
    xref: Xref,
    /// Object streams.
    containers: Vec<u32>,
    /// Whether those can be in use. Only a cross-reference stream lists what
    /// is in them: a document whose last trailer leads to none may still
    /// carry the object streams of the file it was made from.
    object_streams: bool,
    /// Trailers and the dictionaries of cross-reference streams.
    trailers: Vec<Dictionary>,
    /// Whether anything but a trailer says that the document is encrypted.
    encrypted: bool,
}

/// Find the objects that stand on their own.
fn scan(buf: &[u8], budget: &mut Budget) -> Result<Found, LoadError> {
    budget.scanned = budget
        .scanned
        .checked_sub(buf.len() as u64)
        .ok_or(TOO_MUCH)?;
    let marks = marks(buf)?;
    // Where each number is written last, going by the headers alone: enough
    // to look up lengths, which count only if they lead to `endstream`.
    let last: HashMap<ObjectId, usize> = marks
        .iter()
        .filter(|(_, mark)| matches!(mark, Mark::Object(_)))
        .filter_map(|&(at, _)| header_at(buf, at).map(|id| (id, at)))
        .collect();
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
        xref: Xref::new(0, XrefType::CrossReferenceTable),
        containers: Vec::new(),
        object_streams: true,
        trailers: Vec::new(),
        encrypted: false,
    };
    let mut parser = Parser::new(buf, *budget);
    parser.repair = true;
    let mut done = 0;
    let mut comments = Comments {
        buf,
        at: 0,
        inside: false,
    };
    // Where the last `startxref` is, which ends a revision, and whether an
    // object follows it.
    let mut revision = None;
    let mut unfinished = false;
    for (index, &(at, mark)) in marks.iter().enumerate() {
        if at < done || comments.hold(done, at) {
            continue;
        }
        let after = match mark {
            Mark::Object(after) => after,
            Mark::Stray => return Err(DOUBT),
            Mark::Trailer => {
                let (trailer, end) = match parser.dictionary_at(at + 7) {
                    Ok(found) => found,
                    Err(ParseError::Budget) => return Err(TOO_MUCH),
                    Err(_) => return Err(DOUBT),
                };
                if trailer.has(b"Root") {
                    found.object_streams = trailer.has(b"Prev") || trailer.has(b"XRefStm");
                }
                found.trailers.push(trailer);
                done = end;
                continue;
            }
            Mark::Startxref => {
                revision = Some(at);
                unfinished = false;
                continue;
            }
            Mark::Encrypt => {
                found.encrypted = true;
                continue;
            }
        };
        unfinished = true;
        let object = match parser.indirect_object(at, None, &mut length) {
            Ok((_, object)) => Some(object),
            Err(ParseError::Budget) => return Err(TOO_MUCH),
            Err(_) => None,
        };
        done = if object.is_some() { parser.end } else { after };
        if let Some(Object::Stream(stream)) = &object {
            let mut searched = parser.repaired;
            let mut start = done;
            if let Some(from) = stream.start_position {
                (done, _) = parser.stream_end(from, None).map_err(|_| TOO_MUCH)?;
                (searched, start) = (true, from);
            } else if searched {
                start = done - stream.content.len();
            }
            // The file ends in the stream; or its data seems to hold objects,
            // so that its end may be that of one of them.
            let holds_objects = || {
                marks[index + 1..]
                    .iter()
                    .take_while(|(at, _)| *at < done)
                    .any(|(at, mark)| *at >= start && matches!(mark, Mark::Object(_)))
            };
            if parser.cut.get() || searched && holds_objects() {
                return Err(DOUBT);
            }
        } else if object.is_some() && buf[parser.skip_blanks(done)..].starts_with(b"stream") {
            // Data that cannot be told from what follows.
            return Err(DOUBT);
        }
        let Some((number, generation)) = header_at(buf, at) else {
            return Err(DOUBT);
        };
        let offset = u32::try_from(at).map_err(|_| DOUBT)?;
        let dict = match &object {
            Some(Object::Stream(stream)) => Some(&stream.dict),
            Some(Object::Dictionary(dict)) => Some(dict),
            _ => None,
        };
        if let Some(dict) = dict {
            if dict.has_type(b"XRef") {
                found.object_streams = true;
                found.trailers.push(dict.clone());
            } else {
                found.encrypted |= dict.has(b"Encrypt") || tells_encryption(dict);
            }
            if dict.has_type(b"ObjStm") {
                found.object_streams = true;
                found.containers.push(number);
            }
        }
        if number == 0 || number > MAX_NUMBER {
            continue;
        }
        if object.is_some() {
            let entry = XrefEntry::Normal { offset, generation };
            found.xref.insert(number, entry);
        } else {
            // An older copy will not do for one that cannot be read.
            found.xref.entries.remove(&number);
        }
    }
    *budget = parser.budget();
    if out_of_budget {
        return Err(TOO_MUCH);
    }
    // An update that was not written to its end.
    if revision.is_some() && (unfinished || ends_in_header(buf)) {
        return Err(DOUBT);
    }
    Ok(found)
}

/// Whether `dict` is an encryption dictionary, going by its keys.
fn tells_encryption(dict: &Dictionary) -> bool {
    dict.has(b"Filter")
        && dict.has(b"V")
        && (dict.has(b"O") && dict.has(b"U") || dict.has(b"Recipients") || dict.has(b"CF"))
}

/// Follows which parts between objects are comments.
struct Comments<'a> {
    buf: &'a [u8],
    at: usize,
    inside: bool,
}

impl Comments<'_> {
    /// Whether a comment holds `at`. The last object ended at `done`.
    fn hold(&mut self, done: usize, at: usize) -> bool {
        if done > self.at {
            self.at = done;
            self.inside = false;
        }
        for &c in self.buf.get(self.at..at).unwrap_or_default() {
            match c {
                b'%' => self.inside = true,
                b'\r' | b'\n' => self.inside = false,
                _ => {}
            }
        }
        self.at = self.at.max(at);
        self.inside
    }
}

/// Everything in `buf` that may be one of the keywords.
fn marks(buf: &[u8]) -> Result<Vec<(usize, Mark)>, LoadError> {
    let mut marks = Vec::new();
    for (at, &c) in buf.iter().enumerate() {
        let rest = &buf[at..];
        let mark = match c {
            b'o' if rest.starts_with(b"obj") => match header_before(buf, at) {
                Some(start) => (start, Mark::Object(at + 3)),
                None if buf[..at].ends_with(b"end") => continue,
                None => (at, Mark::Stray),
            },
            b't' if rest.starts_with(b"trailer") => (at, Mark::Trailer),
            b's' if rest.starts_with(b"startxref") => (at, Mark::Startxref),
            b'/' if rest.starts_with(b"/Encrypt")
                && !rest.get(8).is_some_and(|&c| is_regular(c)) =>
            {
                (at, Mark::Encrypt)
            }
            _ => continue,
        };
        if marks.len() as u64 >= MAX_ROWS {
            return Err(TOO_MUCH);
        }
        marks.push(mark);
    }
    Ok(marks)
}

/// Where what `of` takes before `p` starts, if it takes anything.
fn back(buf: &[u8], mut p: usize, of: impl Fn(u8) -> bool) -> Option<usize> {
    let from = p;
    while p > 0 && of(buf[p - 1]) {
        p -= 1;
    }
    (p < from).then_some(p)
}

/// Where the `N G` before `at` starts.
fn header_before(buf: &[u8], at: usize) -> Option<usize> {
    let digit = |c: u8| c.is_ascii_digit();
    let p = back(buf, at, is_whitespace).unwrap_or(at);
    let p = back(buf, p, digit)?;
    let p = back(buf, p, is_whitespace)?;
    back(buf, p, digit)
}

/// Whether the file ends in what may be the start of an object header: a
/// line of its own with one or two numbers, and at most a part of `obj`.
/// `startxref` and its number are no such thing.
fn ends_in_header(buf: &[u8]) -> bool {
    let line = back(buf, buf.len(), |c| !matches!(c, b'\r' | b'\n')).unwrap_or(buf.len());
    let mut words = buf[line..]
        .split(|&c| is_whitespace(c))
        .filter(|word| !word.is_empty());
    let number = |word: &[u8]| word.iter().all(u8::is_ascii_digit);
    let Some(first) = words.next() else {
        return false;
    };
    let rest: Vec<&[u8]> = words.take(3).collect();
    let before = buf[..line].trim_ascii_end();
    number(first)
        && !before.ends_with(b"startxref")
        && match rest[..] {
            [] => true,
            [second] => number(second),
            [second, third] => number(second) && b"obj".starts_with(third),
            _ => false,
        }
}

/// The number and generation at `at`.
fn header_at(buf: &[u8], at: usize) -> Option<ObjectId> {
    let mut words = buf[at..]
        .split(|c| !c.is_ascii_digit())
        .filter(|word| !word.is_empty())
        .map(|word| std::str::from_utf8(word).ok());
    Some((words.next()??.parse().ok()?, words.next()??.parse().ok()?))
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
        Ok((_, Object::Dictionary(encrypt))) => {
            Decryptor::new(&encrypt, trailer).map_err(LoadError::Lopdf)
        }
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
    // One written twice is listed twice.
    let mut containers = std::mem::take(&mut found.containers);
    containers.sort_unstable();
    containers.dedup();
    let numbers = objects::member_numbers(buf, &found.xref, &containers, decryptor, budget)?;
    let own: HashSet<u32> = containers.iter().copied().collect();
    let mut rows = 0;
    for (&container, numbers) in containers.iter().zip(numbers) {
        let at = written_at(&found.xref, container);
        // What it holds may be newer than what was found.
        for (index, number) in numbers.ok_or(DOUBT)?.into_iter().enumerate() {
            rows += 1;
            if rows > MAX_ROWS {
                return Err(TOO_MUCH);
            }
            if own.contains(&number) {
                return Err(DOUBT);
            }
            if number == 0 || number > MAX_NUMBER || written_at(&found.xref, number) > at {
                continue;
            }
            let index = index as u16;
            found
                .xref
                .insert(number, XrefEntry::Compressed { container, index });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
