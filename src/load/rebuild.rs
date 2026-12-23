//! Finding the objects of a document whose cross-reference sections cannot
//! be read, or do not lead to a page, by looking through the whole file.
//!
//! Objects are taken in the order they are written, and nothing inside one
//! (the data of a stream above all) is taken for another. Of several copies
//! of an object the last counts, as an update is appended to the file; an
//! object in an object stream counts as written where that stream is.

use std::collections::{BTreeMap, HashMap, HashSet};

use lopdf::xref::{Xref, XrefEntry, XrefType};
use lopdf::{Dictionary, Document, Object, ObjectId};

use super::crypt::Decryptor;
use super::parse::{Budget, ParseError, Parser};
use super::xref::MAX_ROWS;
use super::{LoadError, MAX_NUMBER, objects};

const TOO_MUCH: LoadError = LoadError::Budget("a document without its cross-reference table");

/// Something that may start at an offset.
#[derive(Clone, Copy)]
enum Mark {
    /// `N G obj`; and where it ends.
    Object(usize),
    /// `trailer`.
    Trailer,
}

/// Entries for the objects found in `buf`, and a trailer. The trailer has no
/// `/Root` if none was found that leads to an object; see [`find_root`].
pub(crate) fn rebuild(buf: &[u8], budget: &mut Budget) -> Result<(Xref, Dictionary), LoadError> {
    let mut found = scan(buf, budget)?;
    let mut trailer = Dictionary::new();
    // The last trailer that says so tells how the document is encrypted. All
    // should; without any that is of use, the dictionary itself does.
    let encrypted = |trailer: &&Dictionary| {
        trailer
            .get(b"Encrypt")
            .is_ok_and(|encrypt| !matches!(encrypt, Object::Null))
    };
    if let Some(from) = found.trailers.iter().rev().find(encrypted) {
        for key in [&b"Encrypt"[..], b"ID"] {
            if let Ok(value) = from.get(key) {
                trailer.set(key, value.clone());
            }
        }
    } else if let Some(id) = found.encrypt
        && !found.trailers.iter().any(|trailer| trailer.has(b"Root"))
    {
        trailer.set("Encrypt", id);
        if let Some(ids) = found.trailers.iter().rev().find_map(|t| t.get(b"ID").ok()) {
            trailer.set("ID", ids.clone());
        }
    }
    let decryptor = match trailer.get(b"Encrypt").and_then(Object::as_reference) {
        Ok(id) => decryptor(buf, &found.xref, id, &trailer, budget)?,
        Err(_) => None,
    };

    if found.object_streams && (decryptor.is_some() || !trailer.has(b"Encrypt")) {
        add_members(buf, &mut found, decryptor.as_ref(), budget)?;
    }
    let leads_somewhere = |trailer: &&Dictionary| {
        trailer
            .get(b"Root")
            .and_then(Object::as_reference)
            .is_ok_and(|(number, _)| found.xref.get(number).is_some())
    };
    if let Some(newest) = found.trailers.iter().rev().find(leads_somewhere) {
        let mut newest = newest.clone();
        for (key, value) in trailer.iter() {
            newest.set(key.clone(), value.clone());
        }
        trailer = newest;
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

/// The last catalog written, for a trailer that does not lead to one.
pub(crate) fn find_root(xref: &Xref, objects: &BTreeMap<ObjectId, Object>) -> Option<ObjectId> {
    objects
        .iter()
        .filter(|(_, object)| {
            object
                .as_dict()
                .is_ok_and(|dict| dict.has_type(b"Catalog") && dict.has(b"Pages"))
        })
        .map(|(&id, _)| id)
        .max_by_key(|&(number, _)| written_at(xref, number))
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
    /// The last dictionary that looks like an encryption dictionary.
    encrypt: Option<ObjectId>,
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
        .filter_map(|&(at, mark)| match mark {
            Mark::Object(_) => header_at(buf, at).map(|id| (id, at)),
            Mark::Trailer => None,
        })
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
        encrypt: None,
    };
    let mut parser = Parser::new(buf, *budget);
    parser.repair = true;
    let mut done = 0;
    for (at, mark) in marks {
        if at < done {
            continue;
        }
        let after = match mark {
            Mark::Object(after) => after,
            Mark::Trailer => {
                match parser.dictionary_at(parser.skip_space(at + 7)) {
                    Ok((trailer, end)) => {
                        if trailer.has(b"Root") {
                            found.object_streams = trailer.has(b"Prev") || trailer.has(b"XRefStm");
                        }
                        found.trailers.push(trailer);
                        done = end;
                    }
                    Err(ParseError::Budget) => return Err(TOO_MUCH),
                    Err(_) => {}
                }
                continue;
            }
        };
        let (id, object) = match parser.indirect_object(at, None, &mut length) {
            Ok(object) => object,
            Err(ParseError::Budget) => return Err(TOO_MUCH),
            Err(_) => {
                done = after;
                continue;
            }
        };
        done = parser.end;
        if let Object::Stream(stream) = &object
            && let Some(start) = stream.start_position
        {
            (done, _) = parser.stream_end(start, None).map_err(|_| TOO_MUCH)?;
        }
        let Ok(offset) = u32::try_from(at) else {
            break;
        };
        let (number, generation) = id;
        if number == 0 || number > MAX_NUMBER {
            continue;
        }
        if parser.cut.get() {
            // The file ends in it. An older copy would not do.
            found.xref.entries.remove(&number);
            continue;
        }
        found
            .xref
            .insert(number, XrefEntry::Normal { offset, generation });
        match object {
            Object::Stream(stream) if stream.dict.has_type(b"ObjStm") => {
                found.containers.push(number);
            }
            Object::Stream(stream) if stream.dict.has_type(b"XRef") => {
                found.object_streams = true;
                found.trailers.push(stream.dict);
            }
            Object::Dictionary(dict)
                if dict.has(b"O")
                    && dict.has(b"U")
                    && matches!(dict.get(b"Filter"), Ok(Object::Name(name)) if name == b"Standard") =>
            {
                found.encrypt = Some(id);
            }
            _ => {}
        }
    }
    *budget = parser.budget();
    if out_of_budget {
        return Err(TOO_MUCH);
    }
    Ok(found)
}

/// Everything in `buf` that looks like the start of an object or a trailer.
fn marks(buf: &[u8]) -> Result<Vec<(usize, Mark)>, LoadError> {
    let mut marks = Vec::new();
    for (at, &c) in buf.iter().enumerate() {
        let mark = match c {
            b'o' if buf[at..].starts_with(b"obj") => match header_before(buf, at) {
                Some(start) => (start, Mark::Object(at + 3)),
                None => continue,
            },
            b't' if buf[at..].starts_with(b"trailer") => (at, Mark::Trailer),
            _ => continue,
        };
        if marks.len() as u64 >= MAX_ROWS {
            return Err(TOO_MUCH);
        }
        marks.push(mark);
    }
    Ok(marks)
}

/// Where the `N G` before the `obj` at `at` starts.
fn header_before(buf: &[u8], at: usize) -> Option<usize> {
    let back = |mut p: usize, of: fn(&u8) -> bool| {
        let from = p;
        while p > 0 && of(&buf[p - 1]) {
            p -= 1;
        }
        (p < from).then_some(p)
    };
    let p = back(at, u8::is_ascii_whitespace).unwrap_or(at);
    let p = back(p, u8::is_ascii_digit)?;
    let p = back(p, u8::is_ascii_whitespace)?;
    back(p, u8::is_ascii_digit)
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
    // A later object may have taken the number of an object stream, and one
    // written twice is listed twice.
    let mut containers = std::mem::take(&mut found.containers);
    containers.sort_by_key(|&number| written_at(&found.xref, number));
    containers.dedup();
    let numbers = objects::member_numbers(buf, &found.xref, &containers, decryptor, budget)?;
    let own: HashSet<u32> = containers.iter().copied().collect();
    let mut rows = 0;
    for (&container, numbers) in containers.iter().zip(&numbers) {
        let at = written_at(&found.xref, container);
        for (index, &number) in numbers.iter().enumerate() {
            rows += 1;
            if rows > MAX_ROWS {
                return Err(TOO_MUCH);
            }
            if number == 0
                || number > MAX_NUMBER
                || own.contains(&number)
                || written_at(&found.xref, number) > at
            {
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
