//! How documents were read up to version 0.5.2, for the tests to compare
//! with: lopdf's loader, with a filter that drops object streams it would
//! spend too much on (offsets that repeat or point inside an object, bodies
//! that do not lex cleanly, more than a budget of tokens and bytes). Not all
//! of it was bounded, so only small or trusted documents belong here.
//!
//! The budget is kept per thread: lopdf calls the filter on the loading
//! thread unless its `rayon` feature is on, and then a filter call on
//! another thread refuses the stream rather than go uncounted.

use std::cell::RefCell;
use std::collections::HashSet;

use lopdf::{Document, Object, ObjectId};

use crate::MAX_INFLATE;

/// Tokens (numbers, names, strings, brackets, plus one per object, which
/// lopdf keeps in several maps) all object streams of one document may
/// hold. lopdf's parse peaks at ~240 bytes per number or name and up to
/// ~380 per empty array, so about 1.1 GB at most. The most of 2,303 real
/// documents held 1.04M (2.1 MB).
pub(crate) const MAX_OBJSTM_TOKENS: usize = 3_000_000;
/// Bytes all object streams of one document may hold, stored plus inflated
/// (the inflated ones stay loaded). The most of 2,303 real documents held
/// 2.1 MB inflated.
pub(crate) const MAX_OBJSTM_BYTES: usize = 64 << 20;

/// lopdf's nesting limit for arrays, dictionaries and literal strings:
/// anything deeper fails to parse there, and is refused here.
const MAX_DEPTH: usize = 100;

#[derive(Default)]
struct Budget {
    /// Set while `load` runs on this thread.
    active: bool,
    tokens: usize,
    bytes: usize,
    refused: Option<String>,
    /// Top-level objects seen so far.
    seen: HashSet<ObjectId>,
    /// Object numbers the object stream admitted last lists: lopdf calls
    /// the filter on those right after admitting it.
    members: HashSet<u32>,
}

impl Budget {
    fn refuse(&mut self, why: String) {
        self.refused.get_or_insert(why);
    }
}

thread_local! {
    static BUDGET: RefCell<Budget> = RefCell::new(Budget::default());
}

/// Load a document from untrusted bytes. Also returns why an object stream
/// was dropped, if one was.
pub(crate) fn load(input: &[u8]) -> lopdf::Result<(Document, Option<String>)> {
    BUDGET.with(|b| {
        *b.borrow_mut() = Budget {
            active: true,
            ..Budget::default()
        }
    });
    let mut options = lopdf::LoadOptions::with_max_decompressed_size(MAX_INFLATE);
    options.filter = Some(filter);
    let doc = Document::load_mem_with_options(input, options);
    let refused = BUDGET.with(|b| {
        let mut b = b.borrow_mut();
        b.active = false;
        b.refused.take()
    });
    Ok((doc?, refused))
}

/// The load filter. lopdf calls it on every top-level object, ignoring what
/// it returns unless it is None (which drops the object), and on every
/// object parsed from an object stream, keeping what it returns. Those are
/// never streams, so streams return a placeholder and the rest a copy.
///
/// lopdf reads one top-level object per cross-reference entry and holds
/// every one it read until all are read, so entries that all lead to one
/// large object would hold as many copies of it. A repeated top-level
/// object is dropped: lopdf keeps one copy anyway. Real files repeat
/// objects harmlessly (an entry in use at offset 0, which lopdf reads as
/// the first object in the file); where copies differ, the first is kept
/// where lopdf kept the last.
fn filter(id: ObjectId, object: &mut Object) -> Option<(ObjectId, Object)> {
    let repeated = BUDGET.with(|b| {
        let mut b = b.borrow_mut();
        // Objects of the stream just admitted come first; anything else
        // ends them. Taking a top-level object for one of those only skips
        // its repeat check once.
        if id.1 == 0 && b.members.remove(&id.0) {
            return false;
        }
        b.members.clear();
        !b.seen.insert(id)
    });
    if repeated {
        return None;
    }
    let Object::Stream(stream) = object else {
        return Some((id, object.clone()));
    };
    if stream.dict.has_type(b"ObjStm") {
        match admit(stream) {
            Ok(members) => BUDGET.with(|b| b.borrow_mut().members = members),
            Err(why) => {
                BUDGET.with(|b| {
                    b.borrow_mut()
                        .refuse(format!("object stream {}: {why}", id.0))
                });
                return None;
            }
        }
    }
    Some((id, Object::Null))
}

/// Inflate an object stream in place (lopdf then parses it as it is) and
/// charge it to the document's budget, or say why it may not be parsed.
/// Returns the object numbers it lists.
fn admit(stream: &mut lopdf::Stream) -> Result<HashSet<u32>, String> {
    let stored = stream.content.len();
    let compressed = stream.dict.get(b"Filter").is_ok();
    let room = BUDGET.with(|b| {
        let mut b = b.borrow_mut();
        if !b.active {
            Err("loaded outside before::load's thread".to_string())
        } else if b.refused.is_some() {
            // The document is refused already: spend nothing more on it.
            Err("an earlier object stream was refused".to_string())
        } else {
            // The stored bytes count too, so that streams inflating to
            // nothing are not free.
            b.bytes += stored;
            MAX_OBJSTM_BYTES.checked_sub(b.bytes).ok_or_else(over_bytes)
        }
    })?;
    let dict = crate::model::Dictionary::from(stream.dict.clone());
    let params = dict.get(b"DecodeParms").and_then(|params| params.as_dict());
    if crate::filters::predictor_row(params.ok()).is_none() {
        return Err("PNG predictor rows too large".into());
    }
    // (Uncompressed, the stored bytes just charged are the content.)
    if compressed {
        match stream.decompress_with_limit(MAX_INFLATE.min(room)) {
            Ok(()) => {}
            Err(lopdf::Error::Decompress(lopdf::DecompressError::MemoryLimitExceeded {
                ..
            })) if room < MAX_INFLATE => return Err(over_bytes()),
            // lopdf's own inflation fails the same way and drops the
            // stream before parsing anything.
            Err(_) => return Ok(HashSet::new()),
        }
    }
    let Ok(first) = stream.dict.get(b"First").and_then(Object::as_i64) else {
        return Ok(HashSet::new()); // lopdf refuses it too
    };
    let Ok(first) = usize::try_from(first) else {
        return Ok(HashSet::new());
    };
    let (tokens, members) = check_body(&stream.content, first)?;
    BUDGET.with(|b| {
        let mut b = b.borrow_mut();
        b.tokens += tokens;
        if compressed {
            b.bytes += stream.content.len();
        }
        if b.tokens > MAX_OBJSTM_TOKENS {
            Err(format!(
                "object streams hold more than {MAX_OBJSTM_TOKENS} tokens"
            ))
        } else if b.bytes > MAX_OBJSTM_BYTES {
            Err(over_bytes())
        } else {
            Ok(members)
        }
    })
}

fn over_bytes() -> String {
    format!("object streams hold more than {MAX_OBJSTM_BYTES} bytes")
}

/// Check an inflated object-stream body whose objects start at `first`:
/// the offsets lopdf will parse from must be distinct starts of top-level
/// objects, and the body must lex cleanly. Returns its token count (plus
/// one per object, which lopdf keeps in several maps, and one per eight
/// index numbers, which lopdf collects) and the object numbers it lists.
pub(crate) fn check_body(content: &[u8], first: usize) -> Result<(usize, HashSet<u32>), String> {
    // The offsets lopdf parses from, found as it finds them.
    let Some(index) = content.get(..first) else {
        return Ok((0, HashSet::new())); // lopdf refuses it
    };
    let Ok(index) = std::str::from_utf8(index) else {
        return Ok((0, HashSet::new()));
    };
    let mut words = 0usize;
    let mut numbers = index.split_whitespace().map(|n| {
        words += 1;
        n.parse::<u32>().ok()
    });
    let mut offsets: Vec<usize> = Vec::new();
    let mut members = HashSet::new();
    while let (Some(id), Some(offset)) = (numbers.next(), numbers.next()) {
        if let (Some(id), Some(offset)) = (id, offset) {
            members.insert(id);
            // As lopdf computes it (wrapping only on 32-bit targets).
            let offset = first.wrapping_add(offset as usize);
            if offset < content.len() {
                offsets.push(offset);
            }
        }
    }
    drop(numbers);
    // Skip the whitespace lopdf skips, in offset order so each byte is
    // looked at once: an offset at or before the previous start (whitespace
    // in between) lands on the same object.
    offsets.sort_unstable();
    let mut starts: Vec<usize> = Vec::new();
    for offset in offsets {
        if let Some(&last) = starts.last()
            && offset <= last
        {
            return Err("several objects at one offset".into());
        }
        let mut start = offset;
        while start < content.len() && content[start].is_ascii_whitespace() {
            start += 1;
        }
        // Kept even at the end (where lopdf parses nothing), so that another
        // offset into the same trailing whitespace, which lopdf would scan
        // again, is refused too.
        starts.push(start);
    }
    starts.retain(|&s| s < content.len());
    let (tokens, top_level) = lex(&content[first..])?;
    let tokens = tokens + starts.len() + words / 8;
    // Every start must be the start of a top-level token.
    let mut tops = top_level.iter().map(|&p| p + first).peekable();
    for s in starts {
        while tops.next_if(|&t| t < s).is_some() {}
        if tops.peek() != Some(&s) {
            return Err("an object offset is not at the start of an object".into());
        }
    }
    Ok((tokens, members))
}

fn is_whitespace(c: u8) -> bool {
    b" \t\n\r\0\x0C".contains(&c)
}

fn is_delimiter(c: u8) -> bool {
    b"()<>[]{}/%".contains(&c)
}

/// Whether lopdf parses a run of regular characters as at most one object:
/// a keyword, or a number with an optional leading sign and at most one
/// decimal point.
fn single_object(run: &[u8]) -> bool {
    if matches!(run, b"true" | b"false" | b"null" | b"R") {
        return true;
    }
    let digits = run
        .strip_prefix(b"+")
        .or(run.strip_prefix(b"-"))
        .unwrap_or(run);
    digits.iter().all(|c| c.is_ascii_digit() || *c == b'.')
        && digits.iter().filter(|&&c| c == b'.').count() <= 1
}

/// Lex a body strictly: (tokens, offsets of the tokens at top level).
/// Anything lopdf would not parse as objects is refused, so that the
/// nesting seen here is the nesting lopdf sees.
fn lex(body: &[u8]) -> Result<(usize, Vec<usize>), String> {
    let malformed = |what: &str| Err(format!("malformed object stream ({what})"));
    let mut tokens = 0usize;
    let mut top_level = Vec::new();
    // Open arrays (true) and dictionaries (false).
    let mut open: Vec<bool> = Vec::new();
    let mut i = 0;
    while i < body.len() {
        let c = body[i];
        if is_whitespace(c) {
            i += 1;
            continue;
        }
        if c == b'%' {
            while i < body.len() && !b"\r\n".contains(&body[i]) {
                i += 1;
            }
            continue;
        }
        let start = i;
        match c {
            b'[' => {
                open.push(true);
                i += 1;
            }
            b']' => {
                if open.pop() != Some(true) {
                    return malformed("unbalanced ]");
                }
                i += 1;
            }
            b'<' if body.get(i + 1) == Some(&b'<') => {
                open.push(false);
                i += 2;
            }
            b'>' => {
                if body.get(i + 1) != Some(&b'>') || open.pop() != Some(false) {
                    return malformed("unbalanced >>");
                }
                i += 2;
            }
            b'<' => {
                i += 1;
                while i < body.len() && body[i] != b'>' {
                    if !(body[i].is_ascii_hexdigit() || is_whitespace(body[i])) {
                        return malformed("hex string");
                    }
                    i += 1;
                }
                if i == body.len() {
                    return malformed("unterminated hex string");
                }
                i += 1;
            }
            b'(' => {
                let mut depth = 0usize;
                loop {
                    let Some(&b) = body.get(i) else {
                        return malformed("unterminated string");
                    };
                    i += 1;
                    match b {
                        b'\\' => i += 1,
                        b'(' => {
                            depth += 1;
                            if depth > MAX_DEPTH {
                                return malformed("string nested too deeply");
                            }
                        }
                        b')' => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        _ => {}
                    }
                }
            }
            b'/' => {
                i += 1;
                while i < body.len() && !is_whitespace(body[i]) && !is_delimiter(body[i]) {
                    i += 1;
                }
            }
            b')' | b'{' | b'}' => return malformed("stray delimiter"),
            _ => {
                while i < body.len() && !is_whitespace(body[i]) && !is_delimiter(body[i]) {
                    i += 1;
                }
                // lopdf parses several objects from a run without
                // delimiters between them ("nullnull", ".1.1", "-1-1"),
                // two bytes or more each.
                if !single_object(&body[start..i]) {
                    tokens += (i - start) / 2;
                }
            }
        }
        if open.len() > MAX_DEPTH {
            return malformed("nested too deeply");
        }
        tokens += 1;
        // A token opening a container is at top level if nothing was open
        // before it; any other token if nothing is open around it.
        let opened = matches!(c, b'[') || (c == b'<' && body.get(start + 1) == Some(&b'<'));
        let closes = matches!(c, b']' | b'>');
        if !closes && open.len() == usize::from(opened) {
            top_level.push(start);
        }
    }
    if !open.is_empty() {
        return malformed("unclosed array or dictionary");
    }
    Ok((tokens, top_level))
}
