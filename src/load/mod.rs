//! Reading a document from untrusted bytes, within bounds on the work it may
//! take. What is read, from broken documents too, is what the library used before read
//! up to version 0.5.2, but for the differences each module lists.

#[cfg(test)]
pub(crate) mod before;
pub(crate) mod crypt;
pub(crate) mod objects;
pub(crate) mod parse;
mod rebuild;
pub(crate) mod xref;

use std::fmt;

use crate::model::{Document, Object, ObjectId, Stream, XrefEntry};

use parse::{Budget, Parser};

use crate::filters;
use crate::filters::predictor_row;
use crate::limits::MAX_INFLATE;

/// Why a document cannot be read. Messages match those given before
/// this loader existed.
#[derive(Debug)]
pub(crate) enum LoadError {
    Header,
    Start,
    PrevStart,
    StreamStart,
    Trailer,
    Xref,
    /// Cross-reference stream data ended inside a row.
    Truncated,
    /// A cross-reference stream or an object stream could not be decoded.
    Filter(filters::Error),
    /// Objects of an object stream are lost.
    ObjectStream(String),
    /// An object that the document needs cannot be read.
    Object(ObjectId),
    /// Nothing in the cross-reference sections of an encrypted document leads
    /// anywhere.
    NoEntry,
    /// The encryption dictionary does not name its handler.
    NoHandler,
    /// It names another than the standard one.
    Handler,
    /// The file key opens the document, but the permissions stored with it are
    /// not those in the dictionary.
    Permissions,
    /// The document needs more work than one document may take.
    Budget(&'static str),
    /// The document was read, but the result is too large to write.
    Output,
}

impl fmt::Display for LoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LoadError::Header => f.write_str("couldn't parse input: invalid file header"),
            LoadError::Start => {
                f.write_str("failed parsing cross reference table: invalid start value")
            }
            LoadError::PrevStart => f.write_str(
                "failed parsing cross reference table: invalid start value in Prev field",
            ),
            LoadError::StreamStart => {
                f.write_str("failed parsing cross reference table: invalid start value of XRefStm")
            }
            LoadError::Trailer => f.write_str("couldn't parse input: invalid file trailer"),
            LoadError::Xref => f.write_str("couldn't parse input: invalid cross reference table"),
            LoadError::Truncated => f.write_str("IO error: failed to fill whole buffer"),
            LoadError::Filter(e) => e.fmt(f),
            LoadError::ObjectStream(what) => write!(f, "invalid object stream: {what}"),
            LoadError::Object((number, generation)) => write!(
                f,
                "object {number} {generation} could not be read and would be lost"
            ),
            LoadError::NoEntry => f.write_str("missing xref entry"),
            LoadError::NoHandler => f.write_str("missing required dictionary key \"Filter\""),
            LoadError::Handler => f.write_str("unsupported security handler"),
            LoadError::Permissions => {
                f.write_str("decryption error: the supplied password is incorrect")
            }
            LoadError::Budget(what) => write!(f, "too much work reading {what}"),
            LoadError::Output => f.write_str("the output would be larger than 4 GiB"),
        }
    }
}

/// What reading a document of `size` bytes may take: a fixed allowance for
/// what small files can hold deflated, and as much again as the size can
/// honestly account for, so that no document is refused for being large.
///
/// - Values built, dictionary keys included. A value held costs up to ~150
///   bytes, so the allowance is about 1 GB for a small file, before what
///   writing adds. Of 2,311 documents read, the most took 1.21M (a generated
///   test file); the most of those found in the wild took 184K. But a tagged
///   document with a table of 240 cells on each page takes 7,000 a page.
/// - Bytes copied into strings, names and streams. Stream data is most of
///   it, so a document takes about its own size: the most was 40.8 MB.
/// - Bytes looked at, matching or not. A parse looks over a stream's data to
///   find its end, so this is about the document's size too: 41.0 MB.
fn allowance(size: usize) -> Budget {
    let size = size as u64;
    Budget {
        values: 7_000_000 + size / 4,
        bytes: (256 << 20) + 2 * size,
        scanned: (256 << 20) + 4 * size,
    }
}

/// The largest object number read. PDF readers need not take any above
/// 8,388,607.
const MAX_NUMBER: u32 = 100_000_000;

/// Read a document from untrusted bytes.
///
/// An encrypted document that opens with the empty password is decrypted:
/// it is marked as `decrypted` and has no `/Encrypt`. One that does not open keeps its `/Encrypt`, and that
/// dictionary is the only object read, if it could be.
pub(crate) fn load(input: &[u8]) -> Result<Loaded, LoadError> {
    load_with(input, true)
}

/// [`load`], with or without repairs: to objects and streams (see
/// [`objects::read`] and [`Parser::lenient`]), to deleted objects, which came
/// back before if an older section lists them, and
/// to a document whose cross-reference sections cannot be read or lead to no
/// page or not to all objects (see [`rebuild`]). The tests compare documents read without to how
/// they were read before.
fn load_with(input: &[u8], repair: bool) -> Result<Loaded, LoadError> {
    let first = load_listed(input, repair);
    let failed = match &first {
        Ok(loaded) => !is_usable(&loaded.doc) || loaded.missing.is_some(),
        Err(LoadError::Header | LoadError::Budget(_)) => false,
        Err(_) => true,
    };
    if !repair || !failed {
        return first;
    }
    // Not both in memory at once.
    let first = first.map(drop);
    if let Ok(loaded) = load_rebuilt(input)
        && is_usable(&loaded.doc)
        && (is_closed(&loaded.doc) || rebuild::is_whole(&loaded.doc))
    {
        return Ok(loaded);
    }
    first.and_then(|()| load_listed(input, repair))
}

/// Whether anything can be done with `doc`: it has a page, or it needs a
/// password and says how.
fn is_usable(doc: &Document) -> bool {
    if is_closed(doc) {
        !doc.objects.is_empty()
    } else {
        doc.has_page()
    }
}

/// Read a document by its cross-reference sections.
fn load_listed(input: &[u8], repair: bool) -> Result<Loaded, LoadError> {
    let buf = &input[xref::document_start(input)..];
    let allowed = allowance(input.len());
    let mut parser = Parser::new(buf, allowed);
    parser.lenient = repair;
    let sections = xref::read(input, &mut parser)?;
    if sections.xref.max_id() > MAX_NUMBER {
        return Err(LoadError::Budget("object numbers"));
    }
    load_objects(buf, sections, repair, allowed, parser.budget())
}

/// Read a document by looking for its objects.
fn load_rebuilt(input: &[u8]) -> Result<Loaded, LoadError> {
    let start = xref::document_start(input);
    let buf = &input[start..];
    let (version, binary_mark) = xref::head(buf)?;
    let allowed = allowance(input.len());
    let mut budget = allowed;
    let (xref, trailer) = rebuild::rebuild(buf, &mut budget)?;
    let sections = xref::Sections {
        start,
        version,
        binary_mark,
        xref_start: 0,
        trailer,
        xref,
        spent: (0, 0),
    };
    let mut loaded = load_objects(buf, sections, true, allowed, budget)?;
    loaded.rebuilt = true;
    Ok(loaded)
}

/// Read the objects that `sections` list. `budget` is what is left of
/// `allowed`.
fn load_objects(
    buf: &[u8],
    mut sections: xref::Sections,
    repair: bool,
    allowed: Budget,
    mut budget: Budget,
) -> Result<Loaded, LoadError> {
    let mut decrypted = false;
    // An entry that is null is as good as none.
    if let Ok(Object::Null) = sections.trailer.get(b"Encrypt") {
        sections.trailer.remove(b"Encrypt");
    }
    let read = if sections.trailer.get(b"Encrypt").is_ok() {
        let read =
            objects::read_encrypted(buf, &sections.xref, &sections.trailer, repair, &mut budget)?;
        if read.opened {
            decrypted = true;
            sections.trailer.remove(b"Encrypt");
        }
        read
    } else {
        objects::read(buf, &sections.xref, repair, &mut budget)?
    };
    let mut doc = Document::new();
    doc.version = sections.version;
    if let Some(mark) = sections.binary_mark {
        doc.binary_mark = mark;
    }
    doc.trailer = sections.trailer;
    doc.reference_table = sections.xref;
    doc.objects = read.objects;
    doc.decrypted = decrypted;
    if repair {
        drop_old_generations(&mut doc);
        if doc.has_long_chain() {
            return Err(LoadError::Budget("references"));
        }
    }
    let missing = if repair { missing(&doc) } else { None };
    Ok(Loaded {
        doc,
        missing,
        lost: read.lost,
        repaired: read.repaired,
        rebuilt: false,
        spent: Spent {
            values: allowed.values - budget.values,
            bytes: allowed.bytes - budget.bytes,
            scanned: allowed.scanned - budget.scanned,
            objstm: read.objstm,
        },
    })
}

/// Leave out objects whose number is in use again, with another generation. A
/// reference to one of them is null.
fn drop_old_generations(doc: &mut Document) {
    let mut last = None;
    let numbers = doc.objects.keys().map(|id| id.0);
    let twice: Vec<u32> = numbers
        .filter(|&number| last.replace(number) == Some(number))
        .collect();
    for number in twice {
        let current = match doc.reference_table.get(number) {
            Some(XrefEntry::Normal { generation, .. }) => *generation,
            _ => 0,
        };
        if doc.objects.contains_key(&(number, current)) {
            let all = doc.objects.range((number, 0)..=(number, u16::MAX));
            let old: Vec<_> = all
                .map(|(&id, _)| id)
                .filter(|id| id.1 != current)
                .collect();
            old.iter().for_each(|id| drop(doc.objects.remove(id)));
        }
    }
}

/// The first object that `doc` refers to and lists, but that could not be
/// read. (Those in object streams are looked after elsewhere.)
fn missing(doc: &Document) -> Option<ObjectId> {
    if is_closed(doc) {
        return None;
    }
    let entries = doc.reference_table.entries.iter();
    let mut missing = entries
        .filter_map(|(&number, entry)| match *entry {
            // Nothing can be at 0. Some writers list what they left out so.
            XrefEntry::Normal {
                offset: 1..,
                generation,
            } => Some((number, generation)),
            _ => None,
        })
        .filter(|id| !doc.objects.contains_key(id))
        .peekable();
    missing.peek()?;
    let reached = crate::reachable(doc);
    missing.find(|id| reached.contains(id))
}

/// Whether `doc` is encrypted and was not decrypted. Its `/Encrypt` need not
/// lead to a dictionary.
pub(crate) fn is_closed(doc: &Document) -> bool {
    doc.trailer.get(b"Encrypt").is_ok()
}

/// A document read by [`load`].
#[derive(Debug)]
pub(crate) struct Loaded {
    pub(crate) doc: Document,
    /// An object stream not read in full, see [`objects::Read::lost`].
    pub(crate) lost: Option<u32>,
    /// An object that is needed and could not be read, see [`missing`].
    pub(crate) missing: Option<ObjectId>,
    /// Streams read up to their end though their `/Length` says otherwise.
    pub(crate) repaired: Vec<ObjectId>,
    /// Whether its objects were looked for, as nothing usable lists them.
    pub(crate) rebuilt: bool,
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) spent: Spent,
}

/// What reading one document took: values, bytes copied and bytes looked
/// at of its [`allowance`], and bytes of [`objects::MAX_OBJSTM_BYTES`].
#[derive(Debug, Clone, Copy)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) struct Spent {
    pub(crate) values: u64,
    pub(crate) bytes: u64,
    pub(crate) scanned: u64,
    pub(crate) objstm: usize,
}

/// What [`inflate`] names when a document runs out of room.
#[derive(Clone, Copy)]
pub(crate) struct Limits {
    pub(crate) bytes: &'static str,
    pub(crate) rows: &'static str,
}

/// Decode `stream` in place as the loader before did, one filter
/// at a time with the same parameters for each, but charging every layer's
/// output to `room`, the bytes the document may still inflate. A PNG
/// predictor applies only after Flate or LZW, so only those layers have its
/// rows checked; a row is charged too, since it is set aside however little
/// data there is.
///
/// With `lenient`, an empty list of filters leaves the data as it is, where it
/// gave nothing before, and every filter has its own parameters if there is a
/// list of them. Else, and if there is only one set, it counts for all.
fn inflate(
    stream: &mut Stream,
    lenient: bool,
    room: &mut usize,
    limits: Limits,
) -> Result<(), LoadError> {
    let filters = filters::names(&stream.dict);
    let over = |limit: usize| {
        if limit < MAX_INFLATE {
            LoadError::Budget(limits.bytes)
        } else {
            LoadError::Filter(filters::Error::TooLarge { limit })
        }
    };
    let mut data = std::mem::take(&mut stream.content);
    let is_list = matches!(stream.dict.get(b"Filter"), Ok(Object::Array(_)));
    match filters {
        // No filter at all decodes to nothing.
        Ok(filters) if filters.is_empty() && is_list && !lenient => data.clear(),
        Ok(filters) if !filters.is_empty() => {
            let params = stream.dict.get(b"DecodeParms").ok();
            for (i, filter) in filters.into_iter().enumerate() {
                let params = match params {
                    Some(Object::Dictionary(params)) => Some(params),
                    Some(Object::Array(all)) if lenient => {
                        all.get(i).and_then(|params| params.as_dict().ok())
                    }
                    _ => None,
                };
                if matches!(filter, b"FlateDecode" | b"LZWDecode") {
                    *room = predictor_row(params)
                        .and_then(|row| room.checked_sub(row))
                        .ok_or(LoadError::Budget(limits.rows))?;
                }
                let limit = MAX_INFLATE.min(*room);
                data = match filters::undo(filter, params, &data, limit) {
                    Ok(data) => data,
                    Err(filters::Error::TooLarge { .. }) => {
                        return Err(over(limit));
                    }
                    Err(e) => return Err(LoadError::Filter(e)),
                };
                *room -= data.len().min(*room);
            }
        }
        // A /Filter that is not a name or an array leaves the data as it is.
        _ => {
            let limit = MAX_INFLATE.min(*room);
            if data.len() > limit {
                return Err(over(limit));
            }
        }
    }
    stream.dict.remove(b"DecodeParms");
    stream.dict.remove(b"Filter");
    stream.set_content(data);
    Ok(())
}
