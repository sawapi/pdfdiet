//! Reading a document from untrusted bytes, within bounds on the work it may
//! take. What is read, from broken documents too, is what lopdf's loader read
//! up to version 0.5.2, but for the differences each module lists.

#[cfg(test)]
pub(crate) mod before;
pub(crate) mod crypt;
pub(crate) mod objects;
pub(crate) mod parse;
mod rebuild;
pub(crate) mod xref;

use std::fmt;

use lopdf::{Dictionary, Document, EncryptionState, Object, Stream};

use parse::{Budget, Parser};

use crate::limits::{MAX_INFLATE, predictor_row};

/// Why a document cannot be read. Messages match those lopdf's loader gave.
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
    /// A stream could not be decoded.
    Lopdf(lopdf::Error),
    /// The document needs more work than one document may take.
    Budget(&'static str),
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
            LoadError::Lopdf(e) => e.fmt(f),
            LoadError::Budget(what) => write!(f, "too much work reading {what}"),
        }
    }
}

/// What reading a document of `size` bytes may take: a fixed allowance for
/// what small files can hold deflated, and as much again as the size can
/// honestly account for, so that no document is refused for being large.
///
/// - Values built, dictionary keys included. A value held costs up to ~380
///   bytes, and as much again while the output is written, so the allowance
///   is about 1.5 GB at most. Of 2,311 documents read, the most took 1.21M (a
///   generated test file); the most of those found in the wild took 184K.
/// - Bytes copied into strings, names and streams. Stream data is most of
///   it, so a document takes about its own size: the most was 40.8 MB.
/// - Bytes looked at, matching or not. A parse looks over a stream's data to
///   find its end, so this is about the document's size too: 41.0 MB.
fn allowance(size: usize) -> Budget {
    let size = size as u64;
    Budget {
        values: 3_000_000 + size / 4,
        bytes: (256 << 20) + 2 * size,
        scanned: (256 << 20) + 4 * size,
    }
}

/// The largest object number read. PDF readers need not take any above
/// 8,388,607, and writing takes time for every number up to the largest.
const MAX_NUMBER: u32 = 100_000_000;

/// Read a document from untrusted bytes.
///
/// An encrypted document that opens with the empty password is decrypted:
/// it has an `encryption_state` (which only says so, and holds nothing) and
/// no `/Encrypt`. One that does not open keeps its `/Encrypt`, and that
/// dictionary is the only object read, if it could be.
pub(crate) fn load(input: &[u8]) -> Result<Loaded, LoadError> {
    load_with(input, true)
}

/// [`load`], with or without repairs: to streams (see [`objects::read`]), and
/// to a document whose cross-reference sections cannot be read or lead to no
/// page (see [`rebuild`]). The tests compare documents read without to how
/// they were read before.
fn load_with(input: &[u8], repair: bool) -> Result<Loaded, LoadError> {
    let first = load_listed(input, repair);
    let failed = match &first {
        Ok(loaded) => !is_usable(&loaded.doc),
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
        doc.page_iter().next().is_some()
    }
}

/// Read a document by its cross-reference sections.
fn load_listed(input: &[u8], repair: bool) -> Result<Loaded, LoadError> {
    let buf = &input[xref::document_start(input)..];
    let allowed = allowance(input.len());
    let mut parser = Parser::new(buf, allowed);
    let sections = xref::read(input, &mut parser)?;
    if sections.xref.size - 1 > MAX_NUMBER {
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
    let doc = &mut loaded.doc;
    if !is_closed(doc)
        && !doc
            .catalog()
            .is_ok_and(|catalog| catalog.get(b"Pages").is_ok())
        && let Some(root) = rebuild::find_root(&doc.reference_table, &doc.objects)
    {
        doc.trailer.set("Root", root);
    }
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
    let mut encryption_state = None;
    // An entry that is null is as good as none.
    if let Ok(Object::Null) = sections.trailer.get(b"Encrypt") {
        sections.trailer.remove(b"Encrypt");
    }
    let read = if sections.trailer.get(b"Encrypt").is_ok() {
        let read =
            objects::read_encrypted(buf, &sections.xref, &sections.trailer, repair, &mut budget)?;
        if read.opened {
            encryption_state = Some(EncryptionState::default());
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
    doc.xref_start = sections.xref_start;
    doc.max_id = sections.xref.size - 1;
    doc.trailer = sections.trailer;
    doc.reference_table = sections.xref;
    doc.objects = read.objects;
    doc.encryption_state = encryption_state;
    Ok(Loaded {
        doc,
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
    /// Streams read up to their end though their `/Length` says otherwise.
    pub(crate) repaired: Vec<lopdf::ObjectId>,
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

/// Decode `stream` in place as lopdf's loader did, one filter
/// at a time with the same parameters for each, but charging every layer's
/// output to `room`, the bytes the document may still inflate. A PNG
/// predictor applies only after Flate or LZW, so only those layers have its
/// rows checked; a row is charged too, since it is set aside however little
/// data there is.
fn inflate(stream: &mut Stream, room: &mut usize, limits: Limits) -> Result<(), LoadError> {
    let filters: Option<Vec<Vec<u8>>> = stream
        .filters()
        .ok()
        .map(|f| f.iter().map(|n| n.to_vec()).collect());
    let over = |limit: usize| {
        if limit < MAX_INFLATE {
            LoadError::Budget(limits.bytes)
        } else {
            LoadError::Lopdf(lopdf::DecompressError::MemoryLimitExceeded { limit }.into())
        }
    };
    let mut data = std::mem::take(&mut stream.content);
    match filters {
        // A /Filter that is not a name or an array leaves the data as it is.
        None => {
            let limit = MAX_INFLATE.min(*room);
            if data.len() > limit {
                return Err(over(limit));
            }
        }
        // No filter at all decodes to nothing.
        Some(filters) if filters.is_empty() => data.clear(),
        Some(filters) => {
            // One stream for all layers: the parameters may be large, and are
            // copied once however many filters there are.
            let mut layer = Stream::new(Dictionary::new(), Vec::new());
            if let Ok(params @ Object::Dictionary(_)) = stream.dict.get(b"DecodeParms") {
                layer.dict.set("DecodeParms", params.clone());
            }
            let row = predictor_row(&layer.dict);
            for filter in filters {
                if matches!(&filter[..], b"FlateDecode" | b"LZWDecode") {
                    *room = row
                        .and_then(|row| room.checked_sub(row))
                        .ok_or(LoadError::Budget(limits.rows))?;
                }
                layer.dict.set("Filter", Object::Name(filter));
                layer.content = data;
                let limit = MAX_INFLATE.min(*room);
                data = match layer.decompressed_content_with_limit(limit) {
                    Ok(data) => data,
                    Err(lopdf::Error::Decompress(
                        lopdf::DecompressError::MemoryLimitExceeded { .. },
                    )) => {
                        return Err(over(limit));
                    }
                    Err(e) => return Err(LoadError::Lopdf(e)),
                };
                *room -= data.len().min(*room);
            }
        }
    }
    stream.dict.remove(b"DecodeParms");
    stream.dict.remove(b"Filter");
    stream.set_content(data);
    Ok(())
}
