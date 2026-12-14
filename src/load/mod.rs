//! Reading a document, in place of the loader it is replacing. Until that
//! switch, only the tests use it.
#![cfg_attr(not(test), allow(dead_code))]

pub(crate) mod parse;
