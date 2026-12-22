//! Reading a document from untrusted bytes, within bounds on the work it may
//! take. What is read, from broken documents too, is what lopdf's loader read
//! up to version 0.5.2, but for the differences each module lists.

#[cfg(test)]
pub(crate) mod before;
pub(crate) mod crypt;
pub(crate) mod objects;
pub(crate) mod parse;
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

/// Values one document's parses may build, dictionary keys included. A
/// value held costs up to ~380 bytes, so this is about 3 GB at most. Of
/// 2,328 documents read, the most took 1.21M (a generated test file); the
/// most of those found in the wild took 184K.
pub(crate) const MAX_VALUES: u64 = 8_000_000;
/// Bytes one document's parses may copy into strings, names and streams.
/// Stream data is most of it, so a document takes about its own size: the
/// most of 2,328 documents took 40.8 MB.
pub(crate) const MAX_BYTES: u64 = 1 << 30;
/// Bytes one document's parses may look at, matching or not. A parse looks
/// over a stream's data to find its end, so a document takes about its own
/// size here too (the most of 2,328 documents took 41.0 MB), and this
/// allows twice [`MAX_BYTES`].
pub(crate) const MAX_SCANNED: u64 = 2 << 30;

/// Read a document from untrusted bytes.
///
/// An encrypted document that opens with the empty password is decrypted:
/// it has an `encryption_state` (which only says so, and holds nothing) and
/// no `/Encrypt`. One that does not open keeps its `/Encrypt`, and that
/// dictionary is the only object read, if it could be.
pub(crate) fn load(input: &[u8]) -> Result<Document, LoadError> {
    load_spending(input).map(|(doc, _)| doc)
}

/// What reading one document took.
#[derive(Debug, Clone, Copy)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) struct Spent {
    /// Of [`MAX_VALUES`].
    pub(crate) values: u64,
    /// Of [`MAX_BYTES`].
    pub(crate) bytes: u64,
    /// Of [`MAX_SCANNED`].
    pub(crate) scanned: u64,
    /// Of [`objects::MAX_OBJSTM_BYTES`].
    pub(crate) objstm: usize,
}

/// [`load`], also saying what it took.
pub(crate) fn load_spending(input: &[u8]) -> Result<(Document, Spent), LoadError> {
    let buf = &input[xref::document_start(input)..];
    let mut parser = Parser::new(
        buf,
        Budget {
            values: MAX_VALUES,
            bytes: MAX_BYTES,
            scanned: MAX_SCANNED,
        },
    );
    let mut sections = xref::read(input, &mut parser)?;
    let mut budget = parser.budget();
    let mut encryption_state = None;
    let (objects, objstm) = if sections.trailer.get(b"Encrypt").is_ok() {
        let read = objects::read_encrypted(buf, &sections.xref, &sections.trailer, &mut budget)?;
        if read.opened {
            encryption_state = Some(EncryptionState::default());
            sections.trailer.remove(b"Encrypt");
        }
        (read.objects, read.objstm)
    } else {
        objects::read(buf, &sections.xref, &mut budget)?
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
    doc.objects = objects;
    doc.encryption_state = encryption_state;
    let spent = Spent {
        values: MAX_VALUES - budget.values,
        bytes: MAX_BYTES - budget.bytes,
        scanned: MAX_SCANNED - budget.scanned,
        objstm,
    };
    Ok((doc, spent))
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
