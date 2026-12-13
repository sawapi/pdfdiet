//! Bounds on object-stream parsing while a document loads.
//!
//! lopdf inflates every object stream as it loads (bounded per stream by
//! `MAX_INFLATE`) and parses one object for every (id, offset) pair in its
//! index, before any of pdfdiet's own bounds apply. The parse takes far more
//! memory than the bytes (~135 bytes per array element), and nothing stops
//! many pairs from naming one offset: K ids aliasing an array of M numbers
//! keep K * M parsed objects (a 2.5 KB file reached 1.35 GB). An offset
//! inside another object multiplies the same way.
//!
//! So the load filter, which lopdf calls on an object stream before parsing
//! it, inflates the stream in place and lexes its body once. It drops the
//! stream unless every offset starts its own top-level object (so no two
//! parses overlap), the body lexes cleanly, and the tokens and bytes of all
//! object streams of the document stay within a budget. A dropped stream's
//! objects are missing, which `check_object_streams` reports.
//!
//! Not bounded here, since lopdf parses them without calling the filter:
//! object streams of encrypted documents, and the object stream lopdf reads
//! again (whole, every time) to resolve a stream's indirect /Length that
//! names an object inside it. Both need a loader of our own.
//!
//! The budget is kept per thread: lopdf calls the filter on the loading
//! thread unless its `rayon` feature is on, and then a filter call on
//! another thread refuses the stream rather than go uncounted.

use std::cell::RefCell;

use lopdf::{Document, Object, ObjectId};

use crate::MAX_INFLATE;

/// Tokens (numbers, names, strings, brackets, plus one per object, which
/// lopdf keeps in several maps) all object streams of one document may
/// hold. lopdf's parse peaks at ~240 bytes per number or name and up to
/// ~380 per empty array, so about 1.1 GB at most. The most of 2,303 real
/// documents held 1.04M (2.1 MB).
pub(crate) const MAX_OBJSTM_TOKENS: usize = 3_000_000;
/// Inflated bytes all object streams of one document may hold (they stay
/// loaded). The most of 2,303 real documents held 2.1 MB.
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

/// Tokens and bytes the object streams of the last document loaded on this
/// thread held.
#[cfg(test)]
fn last_totals() -> (usize, usize) {
    BUDGET.with(|b| (b.borrow().tokens, b.borrow().bytes))
}

/// The load filter. lopdf calls it on every top-level object, ignoring what
/// it returns unless it is None (which drops the object), and on every
/// object parsed from an object stream, keeping what it returns. Those are
/// never streams, so streams return a placeholder and the rest a copy.
fn filter(id: ObjectId, object: &mut Object) -> Option<(ObjectId, Object)> {
    let Object::Stream(stream) = object else {
        return Some((id, object.clone()));
    };
    if stream.dict.has_type(b"ObjStm")
        && let Err(why) = admit(stream)
    {
        BUDGET.with(|b| {
            b.borrow_mut()
                .refused
                .get_or_insert_with(|| format!("object stream {}: {why}", id.0));
        });
        return None;
    }
    Some((id, Object::Null))
}

/// Inflate an object stream in place (lopdf then parses it as it is) and
/// charge it to the document's budget, or say why it may not be parsed.
fn admit(stream: &mut lopdf::Stream) -> Result<(), String> {
    let room = BUDGET.with(|b| {
        let b = b.borrow();
        if !b.active {
            Err("loaded outside objstm::load's thread".to_string())
        } else if b.refused.is_some() {
            // The document is refused already: spend nothing more on it.
            Err("an earlier object stream was refused".to_string())
        } else {
            Ok(MAX_OBJSTM_BYTES - b.bytes)
        }
    })?;
    if !crate::limits::predictor_rows_bounded(&stream.dict) {
        return Err("PNG predictor rows too large".into());
    }
    if stream.dict.get(b"Filter").is_err() {
        if stream.content.len() > room {
            return Err(over_bytes());
        }
    } else {
        match stream.decompress_with_limit(MAX_INFLATE.min(room)) {
            Ok(()) => {}
            Err(lopdf::Error::Decompress(lopdf::DecompressError::MemoryLimitExceeded {
                ..
            })) if room < MAX_INFLATE => return Err(over_bytes()),
            // lopdf's own inflation fails the same way and drops the
            // stream before parsing anything.
            Err(_) => return Ok(()),
        }
    }
    let Ok(first) = stream.dict.get(b"First").and_then(Object::as_i64) else {
        return Ok(()); // lopdf refuses it too
    };
    let Ok(first) = usize::try_from(first) else {
        return Ok(());
    };
    let tokens = check_body(&stream.content, first)?;
    BUDGET.with(|b| {
        let mut b = b.borrow_mut();
        b.tokens += tokens;
        b.bytes += stream.content.len();
        if b.tokens > MAX_OBJSTM_TOKENS {
            Err(format!(
                "object streams hold more than {MAX_OBJSTM_TOKENS} tokens"
            ))
        } else if b.bytes > MAX_OBJSTM_BYTES {
            Err(over_bytes())
        } else {
            Ok(())
        }
    })
}

fn over_bytes() -> String {
    format!("object streams hold more than {MAX_OBJSTM_BYTES} bytes")
}

/// Check an inflated object-stream body whose objects start at `first`:
/// the offsets lopdf will parse from must be distinct starts of top-level
/// objects, and the body must lex cleanly. Returns its token count, plus one
/// per object (lopdf keeps each in several maps).
pub(crate) fn check_body(content: &[u8], first: usize) -> Result<usize, String> {
    // The offsets lopdf parses from, found as it finds them.
    let Some(index) = content.get(..first) else {
        return Ok(0); // lopdf refuses it
    };
    let Ok(index) = std::str::from_utf8(index) else {
        return Ok(0);
    };
    let numbers: Vec<Option<u32>> = index
        .split_whitespace()
        .map(|n| n.parse::<u32>().ok())
        .collect();
    let mut offsets: Vec<usize> = Vec::new();
    for &[id, offset] in numbers.as_chunks::<2>().0 {
        if let (Some(_), Some(offset)) = (id, offset) {
            // As lopdf computes it (wrapping only on 32-bit targets).
            offsets.push(first.wrapping_add(offset as usize));
        }
    }
    // Skip the whitespace lopdf skips, in offset order so each byte is
    // looked at once: an offset at or before the previous start (whitespace
    // in between) lands on the same object.
    offsets.sort_unstable();
    let mut starts: Vec<usize> = Vec::new();
    for offset in offsets {
        if offset >= content.len() {
            break;
        }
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
    let tokens = tokens + starts.len();
    // Every start must be the start of a top-level token.
    let mut tops = top_level.iter().map(|&p| p + first).peekable();
    for s in starts {
        while tops.next_if(|&t| t < s).is_some() {}
        if tops.peek() != Some(&s) {
            return Err("an object offset is not at the start of an object".into());
        }
    }
    Ok(tokens)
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

#[cfg(test)]
mod tests {
    use super::*;

    fn body(index: &str, objects: &str) -> (Vec<u8>, usize) {
        let index = format!("{index} ");
        ((index.clone() + objects).into_bytes(), index.len())
    }

    /// A body holding `objects`, one after another, numbered from 1.
    fn stream_of(objects: &[&str]) -> (Vec<u8>, usize) {
        let (mut index, mut at) = (Vec::new(), 0);
        for (i, o) in objects.iter().enumerate() {
            index.push(format!("{} {at}", i + 1));
            at += o.len() + 1;
        }
        body(&index.join(" "), &objects.join(" "))
    }

    #[test]
    fn ordinary_streams_pass() {
        // 12 tokens and 4 objects.
        let (b, f) = stream_of(&["<< /A [1 2] >>", "42", "(a (b) c)", "3 0 R"]);
        assert_eq!(check_body(&b, f), Ok(16));
        // Objects need not be in offset order, and whitespace may lead.
        let (b, f) = body("1 3 2 0", "[1]  /N");
        assert!(check_body(&b, f).is_ok());
    }

    /// Object-stream totals of real documents, to set the budget:
    /// `PDFDIET_PDF_LIST=list.txt cargo test --release objstm_totals -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn objstm_totals_of_real_documents() {
        let list = std::env::var("PDFDIET_PDF_LIST").expect("PDFDIET_PDF_LIST");
        let (mut loaded, mut refused) = (0, Vec::new());
        let mut worst: Vec<(usize, usize, String)> = Vec::new();
        for path in std::fs::read_to_string(list).unwrap().lines() {
            let Ok(bytes) = std::fs::read(path) else {
                continue;
            };
            let Ok((_, why)) = load(&bytes) else { continue };
            loaded += 1;
            if let Some(why) = why {
                refused.push(format!("{path}: {why}"));
            }
            let (tokens, bytes) = last_totals();
            worst.push((tokens, bytes, path.to_string()));
        }
        worst.sort_by_key(|w| std::cmp::Reverse(w.0));
        println!("loaded {loaded}, refused {}", refused.len());
        for r in &refused {
            println!("REFUSED {r}");
        }
        for (t, b, p) in worst.iter().take(5) {
            println!("tokens {t} bytes {b} {p}");
        }
        worst.sort_by_key(|w| std::cmp::Reverse(w.1));
        for (t, b, p) in worst.iter().take(3) {
            println!("bytes {b} tokens {t} {p}");
        }
    }

    /// A PDF whose cross-reference stream puts `k` objects in one object
    /// stream, all at the offset of an array of `m` numbers.
    fn aliasing_pdf(k: usize, m: usize) -> Vec<u8> {
        aliasing_pdf_listed(k, m, true)
    }

    /// `aliasing_pdf`, with the objects in the object stream listed in the
    /// cross-reference stream or not (lopdf loads them either way).
    fn aliasing_pdf_listed(k: usize, m: usize, listed: bool) -> Vec<u8> {
        let index: Vec<String> = (0..k).map(|i| format!("{} 0", 6 + i)).collect();
        let index = index.join(" ") + " ";
        let content = index.clone() + "[" + &"0 ".repeat(m) + "]";
        let mut pdf = b"%PDF-1.5\n".to_vec();
        let mut offsets = Vec::new();
        fn add(pdf: &mut Vec<u8>, offsets: &mut Vec<usize>, body: Vec<u8>) {
            offsets.push(pdf.len());
            pdf.extend(format!("{} 0 obj\n", offsets.len()).bytes());
            pdf.extend(body);
            pdf.extend(b"\nendobj\n");
        }
        add(
            &mut pdf,
            &mut offsets,
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        );
        add(
            &mut pdf,
            &mut offsets,
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        );
        add(
            &mut pdf,
            &mut offsets,
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 9 9] >>".to_vec(),
        );
        let objstm = format!(
            "<< /Type /ObjStm /N {k} /First {} /Length {} >>\nstream\n{content}\nendstream",
            index.len(),
            content.len()
        );
        add(&mut pdf, &mut offsets, objstm.into_bytes());
        // Entries: free 0, objects 1-5 in place, 6.. in object stream 4.
        let xref_at = pdf.len();
        let mut rows = vec![0u8, 0, 0, 0, 0, 0xff, 0xff];
        for &o in offsets.iter().chain([&xref_at]) {
            rows.push(1);
            rows.extend((o as u32).to_be_bytes());
            rows.extend([0, 0]);
        }
        for i in 0..if listed { k } else { 0 } {
            rows.extend([2, 0, 0, 0, 4]);
            rows.extend((i as u16).to_be_bytes());
        }
        let mut xref = format!(
            "<< /Type /XRef /Size {} /W [1 4 2] /Root 1 0 R /Length {} >>\nstream\n",
            if listed { 6 + k } else { 6 },
            rows.len()
        )
        .into_bytes();
        xref.extend(rows);
        xref.extend(b"\nendstream");
        add(&mut pdf, &mut offsets, xref);
        pdf.extend(format!("startxref\n{xref_at}\n%%EOF\n").bytes());
        pdf
    }

    #[test]
    fn a_document_aliasing_object_stream_offsets_is_refused() {
        let pdf = aliasing_pdf(1000, 10_000);
        let (doc, refused) = load(&pdf).expect("the rest of the document loads");
        assert!(doc.objects.len() < 10, "the object stream is not parsed");
        assert!(refused.unwrap().contains("several objects at one offset"));
        let err = crate::compress_bytes(&pdf, &crate::CompressOptions::default())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("object stream 4") && err.contains("one offset"),
            "{err}"
        );
        // Refused even when the cross-reference stream lists none of the
        // objects that would be lost.
        let unlisted = aliasing_pdf_listed(10, 10, false);
        let err = crate::compress_bytes(&unlisted, &crate::CompressOptions::default())
            .unwrap_err()
            .to_string();
        assert!(err.contains("one offset"), "{err}");
        // One object at that offset is an ordinary document.
        let (doc, refused) = load(&aliasing_pdf(1, 10)).unwrap();
        assert!(refused.is_none() && doc.objects.contains_key(&(6, 0)));
    }

    #[test]
    fn the_budget_spans_the_whole_document() {
        BUDGET.with(|b| {
            *b.borrow_mut() = Budget {
                active: true,
                ..Budget::default()
            }
        });
        let stream = |tokens: usize| {
            // The brackets, the numbers, and one for the object.
            let content = format!("1 0 [{}]", "0 ".repeat(tokens - 3));
            let mut dict = lopdf::Dictionary::new();
            dict.set("Type", Object::Name(b"ObjStm".to_vec()));
            dict.set("First", 4);
            lopdf::Stream::new(dict, content.into_bytes())
        };
        let half = MAX_OBJSTM_TOKENS / 2;
        assert!(admit(&mut stream(half)).is_ok());
        assert!(admit(&mut stream(half)).is_ok());
        assert!(admit(&mut stream(3)).is_err());
    }

    #[test]
    fn aliased_offsets_are_refused() {
        let (b, f) = body("1 0 2 0", "[0 0 0]");
        assert!(check_body(&b, f).is_err());
    }

    #[test]
    fn offsets_inside_an_object_are_refused() {
        // Nested arrays, one offset per level: each parse would hold the
        // rest of the array.
        let (b, f) = body("1 0 2 1 3 2", "[[[0 0 0]]]");
        assert!(check_body(&b, f).is_err());
        // An offset inside a string or a dictionary value.
        let (b, f) = body("1 0 2 1", "(xy)");
        assert!(check_body(&b, f).is_err());
        let (b, f) = body("1 0 2 6", "<< /A [1] >>");
        assert!(check_body(&b, f).is_err());
    }

    #[test]
    fn malformed_bodies_are_refused() {
        for objects in ["[1 2", "1 ]", "(abc", "<< /A 1", "<1G>", ") 1", "{1}"] {
            let (b, f) = body("1 0", objects);
            assert!(check_body(&b, f).is_err(), "{objects}");
        }
        let deep = "[".repeat(MAX_DEPTH + 1) + &"]".repeat(MAX_DEPTH + 1);
        let (b, f) = body("1 0", &deep);
        assert!(check_body(&b, f).is_err());
    }

    #[test]
    fn runs_without_delimiters_count_every_object_in_them() {
        let run = ".1".repeat(1000);
        let (b, f) = body("1 0", &format!("[{run}]"));
        assert!(check_body(&b, f).unwrap() >= 1000);
        // Ordinary numbers and keywords are one each.
        let (b, f) = stream_of(&["[-12.5 +3 .5 7. 1234567]", "null", "true", "9 0 R"]);
        assert_eq!(check_body(&b, f), Ok(12 + 4));
    }

    #[test]
    fn offsets_in_one_whitespace_run_are_found_in_linear_time() {
        // K offsets into one run of L spaces used to scan K * L bytes.
        let spaces = " ".repeat(1 << 20);
        let index: Vec<String> = (0..10_000).map(|i| format!("{i} {i}")).collect();
        let (b, f) = body(&index.join(" "), &format!("{spaces}1"));
        let t = std::time::Instant::now();
        assert!(check_body(&b, f).is_err());
        assert!(t.elapsed() < std::time::Duration::from_secs(1));
        // Offsets past the end are skipped, and so is one in trailing
        // whitespace (lopdf scans it once and parses nothing).
        let (b, f) = body("1 0 2 9 3 99 4 2", "1    ");
        assert_eq!(check_body(&b, f), Ok(1 + 1));
        // Several there would each scan it again.
        let (b, f) = body("1 0 2 2 3 3", "1    ");
        assert!(check_body(&b, f).is_err());
        let (b, f) = body("1 0 2 2 3 2", "1    ");
        assert!(check_body(&b, f).is_err());
    }

    #[test]
    fn a_refused_document_inflates_no_more_object_streams() {
        BUDGET.with(|b| {
            *b.borrow_mut() = Budget {
                active: true,
                refused: Some("earlier".into()),
                ..Budget::default()
            }
        });
        let mut dict = lopdf::Dictionary::new();
        dict.set("Type", Object::Name(b"ObjStm".to_vec()));
        dict.set("First", 4);
        let content = format!("1 0 [{}]", "0 ".repeat(1000));
        let mut s = lopdf::Stream::new(dict, content.into_bytes());
        s.compress().unwrap();
        assert!(s.dict.get(b"Filter").is_ok());
        let stored = s.content.clone();
        assert!(admit(&mut s).is_err());
        assert_eq!(s.content, stored, "not inflated");
        // Nor outside load.
        BUDGET.with(|b| *b.borrow_mut() = Budget::default());
        assert!(admit(&mut s).is_err());
    }

    #[test]
    fn strings_and_comments_hide_delimiters() {
        let (b, f) = body("1 0 2 20", "(a\\) ] [ <<) % ] >>\n[1]");
        assert_eq!(check_body(&b, f), Ok(4 + 2));
    }

    #[test]
    fn huge_predictor_rows_are_refused_before_inflating() {
        // lopdf would allocate two 400 MB rows from these parameters alone.
        let mut params = lopdf::Dictionary::new();
        params.set("Predictor", 12);
        params.set("Columns", 400_000_000);
        let mut dict = lopdf::Dictionary::new();
        dict.set("Type", Object::Name(b"ObjStm".to_vec()));
        dict.set("First", 4);
        dict.set("Filter", Object::Name(b"FlateDecode".to_vec()));
        dict.set("DecodeParms", Object::Dictionary(params));
        let mut s = lopdf::Stream::new(dict, vec![0x78, 0x9c, 0x03, 0x00, 0, 0, 0, 1]);
        BUDGET.with(|b| {
            *b.borrow_mut() = Budget {
                active: true,
                ..Budget::default()
            }
        });
        assert!(admit(&mut s).unwrap_err().contains("predictor"));
        assert!(crate::inflate(&s, MAX_INFLATE).is_err());
        // An ordinary cross-reference-stream predictor is fine.
        let mut params = lopdf::Dictionary::new();
        params.set("Predictor", 12);
        params.set("Columns", 5);
        s.dict.set("DecodeParms", Object::Dictionary(params));
        assert!(crate::limits::predictor_rows_bounded(&s.dict));
    }

    #[test]
    fn an_uncompressed_stream_over_the_byte_budget_is_not_lexed() {
        BUDGET.with(|b| {
            *b.borrow_mut() = Budget {
                active: true,
                bytes: MAX_OBJSTM_BYTES - 10,
                ..Budget::default()
            }
        });
        let mut dict = lopdf::Dictionary::new();
        dict.set("Type", Object::Name(b"ObjStm".to_vec()));
        dict.set("First", 4);
        let mut s = lopdf::Stream::new(dict, b"1 0 [0 0 0 0 0 0]".to_vec());
        assert_eq!(admit(&mut s), Err(over_bytes()));
    }
}
