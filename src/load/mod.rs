//! Reading a document, in place of the loader it is replacing. Until that
//! switch, only the tests use it.
#![cfg_attr(not(test), allow(dead_code))]

pub(crate) mod parse;
pub(crate) mod xref;

use std::fmt;

/// Why a document cannot be read. Messages match those of the loader
/// being replaced, so errors read the same after the switch.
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
