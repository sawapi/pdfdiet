//! Finding the objects of a document whose cross-reference sections cannot
//! be read, or do not lead to a page, by reading the whole file from start to
//! end.
//!
//! Of several copies of an object the last counts, as an update is appended
//! to the file; an object in an object stream counts as written where that
//! stream is.
//!
//! What is found may be out of date or not the document's own without any
//! sign of it in the document. Such a file was refused before this existed,
//! and still is wherever there is doubt ([`DOUBT`]): it is better not read
//! than read as what it is not. So nothing in the file may be left
//! unexplained, and what its cross-reference sections say must agree with
//! what is found. Only the offsets in them are not looked at.

use std::collections::{HashMap, HashSet};

use lopdf::xref::{Xref, XrefEntry, XrefType};
use lopdf::{Dictionary, Document, Object, ObjectId, Stream};

use super::crypt::Decryptor;
use super::parse::{Budget, ParseError, Parser, is_whitespace};
use super::xref::{self, MAX_ROWS, Spend};
use super::{LoadError, MAX_NUMBER, objects};

const TOO_MUCH: LoadError = LoadError::Budget("a document without its cross-reference table");
/// What was found may not be the document. The reason why its sections could
/// not be read is what gets reported.
const DOUBT: LoadError = LoadError::Xref;

/// Entries for the objects found in `buf`, and the trailer.
pub(crate) fn rebuild(buf: &[u8], budget: &mut Budget) -> Result<(Xref, Dictionary), LoadError> {
    let mut found = scan(buf, budget)?;
    let mut trailer = None;
    for (index, candidate) in found.trailers.iter().enumerate() {
        if candidate.has(b"Root") {
            trailer = Some(candidate);
        } else if !(found.linearized && index == 1) {
            // Only the second section of a linearized file may do without.
            return Err(DOUBT);
        }
    }
    let mut trailer = trailer.ok_or(DOUBT)?.clone();
    // All must agree on whether and how the document is encrypted.
    let how = |trailer: &Dictionary| {
        let encrypt = trailer.get(b"Encrypt").ok().cloned();
        encrypt.filter(|encrypt| !matches!(encrypt, Object::Null))
    };
    let first_id = |trailer: &Dictionary| {
        let id = trailer.get(b"ID").and_then(Object::as_array).ok()?;
        id.first().cloned()
    };
    let encrypted = how(&trailer);
    for other in &found.trailers {
        let (rooted, other_how) = (other.has(b"Root"), how(other));
        if (rooted || other_how.is_some()) && other_how != encrypted
            || rooted && encrypted.is_some() && first_id(other) != first_id(&trailer)
        {
            return Err(DOUBT);
        }
    }
    if encrypted.is_none() && found.encrypted {
        return Err(DOUBT);
    }

    let decryptor = match &encrypted {
        Some(Object::Reference(id)) => decryptor(buf, &found.xref, *id, &trailer, budget)?,
        _ => None,
    };
    // The object streams of a document that stays closed cannot be read, and
    // neither can it be used.
    if decryptor.is_some() || encrypted.is_none() {
        if found.object_streams {
            add_members(buf, &mut found, decryptor.as_ref(), budget)?;
        }
        found.compare()?;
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

/// What a cross-reference section says about an object.
#[derive(Clone, Copy)]
enum Claim {
    Free,
    /// It stands on its own.
    Own,
    /// It is in this object stream.
    In(u32),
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
    /// Whether the first object says that the file is linearized: that the
    /// first of its sections comes before what the second lists.
    linearized: bool,
    /// Whether anything but a trailer says that the document is encrypted.
    encrypted: bool,
    /// What the sections say, the last one that lists an object counting.
    claims: HashMap<u32, Claim>,
    /// Whether every section could be read.
    all_read: bool,
    /// Whether an object has several copies.
    copies: bool,
    /// The objects written after the first revision.
    later: Vec<u32>,
    /// Where the last revision starts.
    revision: usize,
}

impl Found {
    /// Take what a section says, or that it cannot be read, and its trailer.
    /// The objects that an update lists must be in it.
    fn section(
        &mut self,
        rows: Option<Vec<(u32, Claim)>>,
        trailer: Dictionary,
        classic: bool,
    ) -> Result<(), LoadError> {
        let hybrid = trailer.has(b"XRefStm");
        let updates = trailer.has(b"Prev") && self.revision > 0;
        if !(self.linearized && self.trailers.len() == 1) {
            self.object_streams = !classic || hybrid || trailer.has(b"Prev");
        }
        self.all_read &= rows.is_some();
        for (number, claim) in rows.unwrap_or_default() {
            match claim {
                // Hidden from readers that do not know object streams.
                Claim::Free if hybrid => continue,
                Claim::Own if updates => {
                    let at = written_at(&self.xref, number);
                    if at.is_some_and(|at| (at as usize) < self.revision) {
                        return Err(DOUBT);
                    }
                }
                _ => {}
            }
            self.claims.insert(number, claim);
        }
        self.trailers.push(trailer);
        Ok(())
    }

    /// Compare what was found with what the sections say.
    fn compare(&mut self) -> Result<(), LoadError> {
        // Without that nothing tells which copy counts.
        if !self.all_read && (self.copies || self.trailers.len() > 1) {
            return Err(DOUBT);
        }
        // Its number may be damaged, and the older copy of another object
        // pass for it.
        if self.all_read && self.later.iter().any(|n| !self.claims.contains_key(n)) {
            return Err(DOUBT);
        }
        for (&number, claim) in &self.claims {
            let agrees = match (self.xref.get(number), claim) {
                // It does not matter unless something refers to it.
                (None, _) => true,
                (Some(_), Claim::Free) => {
                    self.xref.entries.remove(&number);
                    true
                }
                (Some(XrefEntry::Normal { .. }), Claim::Own) => true,
                (Some(XrefEntry::Compressed { container, .. }), Claim::In(claimed)) => {
                    container == claimed
                }
                _ => false,
            };
            if !agrees {
                return Err(DOUBT);
            }
        }
        Ok(())
    }
}

/// Read the file from start to end, for the objects that stand on their own.
fn scan(buf: &[u8], budget: &mut Budget) -> Result<Found, LoadError> {
    budget.scanned = budget
        .scanned
        .checked_sub(buf.len() as u64)
        .ok_or(TOO_MUCH)?;
    let headers = headers(buf)?;
    // Where each number is written last, going by the headers alone: enough
    // to look up lengths, which count only if they lead to `endstream`.
    let last: HashMap<ObjectId, usize> = headers.iter().map(|&(at, id)| (id, at)).collect();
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
        linearized: false,
        encrypted: false,
        claims: HashMap::new(),
        all_read: true,
        copies: false,
        later: Vec::new(),
        revision: 0,
    };
    let mut parser = Parser::new(buf, *budget);
    parser.repair = true;
    let mut spend = Spend::new();
    // Whether objects follow the last section: a file, or an update, that was
    // not written to its end.
    let mut unfinished = false;
    let mut rows = None;
    let mut p = 0;
    loop {
        p = blanks(buf, p);
        let rest = &buf[p..];
        if rest.is_empty() {
            break;
        }
        if rest.starts_with(b"%%EOF") {
            p += 5;
        } else if rest[0] == b'%' {
            let line = rest.iter().take_while(|c| !matches!(c, b'\r' | b'\n'));
            let line = &rest[..line.count()];
            let hides = |word: &[u8]| line.windows(word.len()).any(|w| w == word);
            // Another document, or what may have been an object.
            if p > 0 && line.starts_with(b"%PDF-") || hides(b"obj") || hides(b"trailer") {
                return Err(DOUBT);
            }
            p += line.len();
        } else if rest.starts_with(b"xref") {
            (rows, p) = table(buf, p + 4, &mut spend)?;
            if !buf[p..].starts_with(b"trailer") {
                return Err(DOUBT);
            }
        } else if rest.starts_with(b"trailer") {
            let trailer = match parser.dictionary_at(p + 7) {
                Ok((trailer, end)) => {
                    p = end;
                    trailer
                }
                Err(ParseError::Budget) => return Err(TOO_MUCH),
                Err(_) => return Err(DOUBT),
            };
            found.section(rows.take(), trailer, true)?;
            unfinished = false;
        } else if rest.starts_with(b"startxref") {
            found.revision = p;
            p = digits(buf, blanks(buf, p + 9));
        } else {
            let ((number, generation), _) = header_at(buf, p).ok_or(DOUBT)?;
            let offset = u32::try_from(p).map_err(|_| DOUBT)?;
            if number == 0 || number > MAX_NUMBER {
                return Err(DOUBT);
            }
            // An older copy will not do for one that cannot be read.
            let object = match parser.indirect_object(p, None, &mut length) {
                Ok((_, object)) => object,
                Err(ParseError::Budget) => return Err(TOO_MUCH),
                Err(_) => return Err(DOUBT),
            };
            let mut end = parser.end;
            let mut data = None;
            if let Object::Stream(stream) = &object {
                let mut searched = parser.repaired;
                let mut start = end;
                if let Some(from) = stream.start_position {
                    (end, _) = parser.stream_end(from, None).map_err(|_| TOO_MUCH)?;
                    data = Some(&buf[from..end]);
                    (searched, start) = (true, from);
                } else if searched {
                    start = end - stream.content.len();
                }
                // The file ends in the stream; or its data seems to hold
                // objects, so that its end may be that of one of them.
                if parser.cut.get() || searched && holds_objects(&buf[start..end]) {
                    return Err(DOUBT);
                }
            }
            for keyword in [&b"endstream"[..], b"endobj"] {
                let next = blanks(buf, end);
                if buf[next..].starts_with(keyword) {
                    end = next + keyword.len();
                }
            }
            p = end;

            // One written twice in one go is not an update.
            if let Some(&XrefEntry::Normal { offset, .. }) = found.xref.get(number) {
                if offset as usize >= found.revision {
                    return Err(DOUBT);
                }
                found.copies = true;
            }
            let entry = XrefEntry::Normal { offset, generation };
            found.xref.insert(number, entry);
            unfinished = true;
            let lists = matches!(&object, Object::Stream(s) if s.dict.has_type(b"XRef"));
            if found.revision > 0 && !lists {
                found.later.push(number);
            }
            let dict = match &object {
                Object::Stream(stream) => &stream.dict,
                Object::Dictionary(dict) => dict,
                _ => continue,
            };
            if headers
                .first()
                .is_some_and(|&(at, _)| at == offset as usize)
            {
                found.linearized = dict.has(b"Linearized");
            }
            if dict.has_type(b"ObjStm") {
                found.containers.push(number);
            }
            if !lists {
                found.encrypted |= dict.has(b"Encrypt") || tells_encryption(dict);
                continue;
            }
            let trailer = dict.clone();
            let rows = match object {
                Object::Stream(mut stream) => {
                    if let Some(data) = data {
                        stream.set_content(data.to_vec());
                    }
                    stream_rows(stream, &mut spend)?
                }
                _ => None,
            };
            found.section(rows, trailer, false)?;
            unfinished = false;
        }
    }
    *budget = parser.budget();
    if out_of_budget {
        return Err(TOO_MUCH);
    }
    if unfinished {
        return Err(DOUBT);
    }
    Ok(found)
}

/// Where the whitespace at `p` ends.
fn blanks(buf: &[u8], p: usize) -> usize {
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
fn header_at(buf: &[u8], p: usize) -> Option<(ObjectId, usize)> {
    let (number, end) = number_at(buf, p)?;
    let p = blanks(buf, end);
    let (generation, q) = number_at(buf, p)?;
    let q = blanks(buf, q);
    (p > end && buf[q..].starts_with(b"obj")).then_some(((number, generation), q + 3))
}

/// Whether there is a trace of an object in `data`, even of a damaged one.
fn holds_objects(data: &[u8]) -> bool {
    data.windows(6).any(|w| w == b"stream" || w == b"endobj")
        || data
            .windows(4)
            .any(|w| is_whitespace(w[0]) && &w[1..] == b"obj")
}

/// Everything in `buf` that looks like the header of an object, wherever.
fn headers(buf: &[u8]) -> Result<Vec<(usize, ObjectId)>, LoadError> {
    let mut headers = Vec::new();
    for (at, _) in buf.windows(3).enumerate().filter(|(_, w)| w == b"obj") {
        let Some(start) = header_before(buf, at) else {
            continue;
        };
        if let Some((id, _)) = header_at(buf, start) {
            if headers.len() as u64 >= MAX_ROWS {
                return Err(TOO_MUCH);
            }
            headers.push((start, id));
        }
    }
    Ok(headers)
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

/// What the table after `xref` says, or none if it is not as it must be, and
/// where its trailer starts. How lines end does not matter.
#[expect(clippy::type_complexity)]
fn table(
    buf: &[u8],
    start: usize,
    spend: &mut Spend,
) -> Result<(Option<Vec<(u32, Claim)>>, usize), LoadError> {
    let mut rows = Vec::new();
    // The number of the next row, and how many are to come.
    let mut subsection = (0u32, 0u32);
    let mut p = blanks(buf, start);
    let mut readable = true;
    while !buf[p..].starts_with(b"trailer") {
        let numbers = number_at::<u32>(buf, p).and_then(|(first, end)| {
            let (second, end) = number_at::<u32>(buf, blanks(buf, end))?;
            Some((first, second, blanks(buf, end)))
        });
        let Some((first, second, end)) = numbers else {
            readable = false;
            break;
        };
        let claim = match buf.get(end) {
            Some(b'n') => Claim::Own,
            Some(b'f') => Claim::Free,
            _ if subsection.1 == 0 => {
                subsection = (first, second);
                p = end;
                continue;
            }
            _ => {
                readable = false;
                break;
            }
        };
        spend.row()?;
        // Tables that count from 1 though they start with object 0 are common.
        if rows.is_empty() && subsection.0 == 1 && matches!(claim, Claim::Free) && second == 65535 {
            subsection.0 = 0;
        }
        let (Some(next), Some(left)) = (subsection.0.checked_add(1), subsection.1.checked_sub(1))
        else {
            readable = false;
            break;
        };
        rows.push((subsection.0, claim));
        subsection = (next, left);
        p = blanks(buf, end + 1);
    }
    if readable && subsection.1 == 0 {
        return Ok((Some(rows), p));
    }
    // Nothing else may be in what is skipped.
    let skipped = buf[p..].windows(7).position(|w| w == b"trailer");
    let end = p + skipped.ok_or(DOUBT)?;
    if buf[p..end].windows(3).any(|w| w == b"obj") {
        return Err(DOUBT);
    }
    Ok((None, end))
}

/// What a cross-reference stream says, or none if it cannot be read.
fn stream_rows(stream: Stream, spend: &mut Spend) -> Result<Option<Vec<(u32, Claim)>>, LoadError> {
    let Some(ranges) = xref::ranges(&stream.dict) else {
        return Ok(None);
    };
    let entries = match xref::xref_stream(stream, spend) {
        Ok((entries, _)) => entries,
        Err(LoadError::Budget(_)) => return Err(TOO_MUCH),
        Err(_) => return Ok(None),
    };
    // As many as were read just now, so no more than allowed.
    let numbers = ranges
        .into_iter()
        .flat_map(|(first, count)| (0..count).map(move |i| first.wrapping_add(i) as u32));
    let claim = |number| match entries.get(number) {
        Some(XrefEntry::Normal { .. }) => Claim::Own,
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
            if number == 0 || number > MAX_NUMBER || own.contains(&number) {
                return Err(DOUBT);
            }
            let other = written_at(&found.xref, number);
            found.copies |= other.is_some();
            if other > at {
                continue;
            }
            let index = u16::try_from(index).map_err(|_| DOUBT)?;
            found
                .xref
                .insert(number, XrefEntry::Compressed { container, index });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
