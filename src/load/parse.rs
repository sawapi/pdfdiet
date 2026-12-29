//! PDF object syntax.
//!
//! Every rule here matches, byte for byte, how documents were read before
//! this loader existed, including where that reading is lax: a keyword or
//! number needs no delimiter after it, a stream whose length does not
//! reach `endstream` is read as its dictionary alone, nesting deeper than
//! [`MAX_NESTING`] fails the whole object (an empty array at the limit
//! included, an empty dictionary not), and a string may nest [`MAX_BRACKET`]
//! parentheses. So output stays what it was. [`Parser::repair`] turns off
//! one of these rules: with it, a stream whose length is wrong ends where
//! [`Parser::stream_end`] finds its end, as PDF viewers read it. And
//! [`Parser::lenient`] reads what is not quite right in an object as viewers
//! do, instead of failing all of it.
//!
//! What differs is that a parse spends a [`Budget`]: every value, every
//! byte copied out of the input and every byte looked at is counted, and a
//! parse that would pass the limit stops with [`ParseError::Budget`].

use crate::model::{Dictionary, Object, ObjectId, Stream, StringFormat};

/// How deep arrays and dictionaries may nest in an object.
pub(crate) const MAX_NESTING: usize = 100;
/// How many blanks may lie between where a stream's `/Length` ends and its
/// `endstream` for the length to count. Data of nothing but blanks is longer.
const MAX_BLANKS: usize = 4;
/// How deep parentheses may nest in a literal string.
const MAX_BRACKET: usize = 100;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ParseError {
    /// The bytes are not an object.
    Syntax,
    /// The object carries another number than the one asked for.
    IdMismatch,
    /// The parse would pass the budget.
    Budget,
}

/// What a parse may spend; shared by every parse of one document.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Budget {
    /// Values left to build, dictionary keys included.
    pub(crate) values: u64,
    /// Bytes left to copy out of the input into strings, names and streams.
    pub(crate) bytes: u64,
    /// Bytes left to look at: each parse spends from where it starts to the
    /// furthest byte it looked at, whether it matches or not.
    pub(crate) scanned: u64,
}

/// Why a rule did not match. `Back` lets the caller try another rule;
/// the others end the parse.
enum Stop {
    Back,
    Fatal,
    Budget,
}

type Step<T> = Result<(T, usize), Stop>;

pub(crate) struct Parser<'a> {
    buf: &'a [u8],
    budget: Budget,
    /// The furthest byte looked at since the current parse started.
    reach: std::cell::Cell<usize>,
    /// Find the end of a stream whose `/Length` does not lead there.
    pub(crate) repair: bool,
    /// Read numbers, names and strings that are not well-formed as viewers do,
    /// what is no object in an array or a dictionary as null, and skip what
    /// stands where a key should.
    pub(crate) lenient: bool,
    /// Whether streams are encrypted with AES, in blocks of 16 bytes.
    pub(crate) blocks: bool,
    /// Whether the last object read is a stream that `repair` changed.
    pub(crate) repaired: bool,
    /// Where the last object read ends. One that is a stream whose length is
    /// not known ends where its data starts.
    pub(crate) end: usize,
}

pub(crate) fn is_whitespace(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | b'\r' | b'\0' | b'\x0C')
}

/// Whitespace other than NUL and form feed, which are likelier to be data.
fn is_blank(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | b'\r')
}

pub(crate) fn is_delimiter(c: u8) -> bool {
    b"()<>[]{}/%".contains(&c)
}

pub(crate) fn is_regular(c: u8) -> bool {
    !is_whitespace(c) && !is_delimiter(c)
}

fn hex_value(c: u8) -> Option<u8> {
    (c as char).to_digit(16).map(|d| d as u8)
}

/// The digits are ASCII, so this never fails; a failure would only make
/// the number not parse.
fn ascii(digits: &[u8]) -> &str {
    std::str::from_utf8(digits).unwrap_or("")
}

impl<'a> Parser<'a> {
    pub(crate) fn new(buf: &'a [u8], budget: Budget) -> Self {
        Parser {
            buf,
            budget,
            reach: std::cell::Cell::new(0),
            repair: false,
            lenient: false,
            blocks: false,
            repaired: false,
            end: 0,
        }
    }

    fn look(&self, p: usize) {
        if p > self.reach.get() {
            self.reach.set(p);
        }
    }

    /// Run a parse from `start`, charging what it looked at.
    fn scan<T>(
        &mut self,
        start: usize,
        parse: impl FnOnce(&mut Self) -> Result<T, ParseError>,
    ) -> Result<T, ParseError> {
        self.reach.set(start);
        let found = parse(self);
        let scanned = (self.reach.get() - start) as u64 + 1;
        match self.budget.scanned.checked_sub(scanned) {
            Some(left) => self.budget.scanned = left,
            None => {
                self.budget.scanned = 0;
                return Err(ParseError::Budget);
            }
        }
        found
    }

    /// What is left of the budget.
    pub(crate) fn budget(&self) -> Budget {
        self.budget
    }

    fn at(&self, p: usize) -> Option<u8> {
        self.look(p);
        self.buf.get(p).copied()
    }

    fn starts(&self, p: usize, tag: &[u8]) -> bool {
        self.look(p + tag.len());
        self.buf.get(p..).is_some_and(|rest| rest.starts_with(tag))
    }

    fn value(&mut self) -> Result<(), Stop> {
        match self.budget.values.checked_sub(1) {
            Some(left) => {
                self.budget.values = left;
                Ok(())
            }
            None => Err(Stop::Budget),
        }
    }

    fn copy(&mut self, bytes: &[u8]) -> Result<Vec<u8>, Stop> {
        match self.budget.bytes.checked_sub(bytes.len() as u64) {
            Some(left) => {
                self.budget.bytes = left;
                Ok(bytes.to_vec())
            }
            None => Err(Stop::Budget),
        }
    }

    fn spend(&mut self, bytes: usize) -> Result<(), Stop> {
        match self.budget.bytes.checked_sub(bytes as u64) {
            Some(left) => {
                self.budget.bytes = left;
                Ok(())
            }
            None => Err(Stop::Budget),
        }
    }

    /// An end of line: CR LF, LF or CR.
    fn eol(&self, p: usize) -> Option<usize> {
        if self.starts(p, b"\r\n") {
            Some(p + 2)
        } else if matches!(self.at(p), Some(b'\n' | b'\r')) {
            Some(p + 1)
        } else {
            None
        }
    }

    fn digits(&self, p: usize) -> usize {
        let run = self.buf.get(p..).unwrap_or_default();
        let end = p + run.iter().take_while(|c| c.is_ascii_digit()).count();
        self.look(end);
        end
    }

    /// Whitespace and comments. A comment counts only once its line ends.
    fn space(&self, mut p: usize) -> usize {
        loop {
            match self.at(p) {
                Some(c) if is_whitespace(c) => {
                    p += 1;
                    while self.at(p).is_some_and(is_whitespace) {
                        p += 1;
                    }
                }
                Some(b'%') => {
                    let line = &self.buf[p..];
                    let Some(end) = line.iter().position(|&c| c == b'\r' || c == b'\n') else {
                        self.look(self.buf.len());
                        return p;
                    };
                    self.look(p + end);
                    p = self.eol(p + end).unwrap_or(p + end);
                }
                _ => return p,
            }
        }
    }

    fn unsigned<T: std::str::FromStr>(&self, p: usize) -> Option<(T, usize)> {
        let end = self.digits(p);
        if end == p {
            return None;
        }
        Some((ascii(&self.buf[p..end]).parse().ok()?, end))
    }

    /// `N G` followed by whitespace or comments, as in a reference or an
    /// object header.
    fn object_id(&self, p: usize) -> Option<(ObjectId, usize)> {
        let (number, p) = self.unsigned::<u32>(p)?;
        let (generation, p) = self.unsigned::<u16>(self.space(p))?;
        Some(((number, generation), self.space(p)))
    }

    /// A reference, a real or an integer, tried in that order.
    fn number(&self, p: usize) -> Option<(Object, usize)> {
        if let Some((id, q)) = self.object_id(p)
            && self.at(q) == Some(b'R')
        {
            return Some((Object::Reference(id), q + 1));
        }
        if !self.lenient {
            return self.plain_number(p);
        }
        // Numbers too large for any object lead nowhere.
        let first = self.digits(p);
        let second = self.space(first);
        let end = self.digits(second);
        let after = self.space(end);
        if first > p && end > second && second > first && self.at(after) == Some(b'R') {
            return Some((Object::Null, after + 1));
        }
        self.loose_number(p)
    }

    /// A number as viewers read it: a second minus sign, and those between
    /// digits, do not count, there may be an exponent, and it ends where a
    /// second point or anything else comes.
    fn loose_number(&self, p: usize) -> Option<(Object, usize)> {
        let mut text = String::new();
        let mut q = p;
        match self.at(q) {
            Some(b'-') => {
                text.push('-');
                q += 1;
                q += usize::from(self.at(q) == Some(b'-'));
            }
            Some(b'+') => q += 1,
            _ => {}
        }
        let (mut digits, mut is_real) = (false, false);
        loop {
            match self.at(q) {
                Some(c @ b'0'..=b'9') => {
                    text.push(c.into());
                    digits = true;
                }
                Some(b'.') if !is_real => {
                    text.push('.');
                    is_real = true;
                }
                Some(b'-') if digits => {}
                Some(b'e' | b'E') if digits => {
                    let sign = usize::from(matches!(self.at(q + 1), Some(b'+' | b'-')));
                    let end = self.digits(q + 1 + sign);
                    if end > q + 1 + sign {
                        text.push_str(ascii(&self.buf[q..end]));
                        is_real = true;
                        q = end;
                    }
                    break;
                }
                _ => break,
            }
            q += 1;
        }
        if !digits {
            return None;
        }
        if !is_real && let Ok(integer) = text.parse() {
            return Some((Object::Integer(integer), q));
        }
        let real: f64 = text.parse().ok()?;
        Some((
            Object::Real(real.clamp(f32::MIN.into(), f32::MAX.into())),
            q,
        ))
    }

    /// A real or an integer.
    fn plain_number(&self, p: usize) -> Option<(Object, usize)> {
        let signed = p + usize::from(matches!(self.at(p), Some(b'+' | b'-')));
        let whole = self.digits(signed);
        let real_end = if whole > signed && self.at(whole) == Some(b'.') {
            Some(self.digits(whole + 1))
        } else if whole == signed && self.at(signed) == Some(b'.') {
            let fraction = self.digits(signed + 1);
            (fraction > signed + 1).then_some(fraction)
        } else {
            None
        };
        if let Some(end) = real_end
            && let Ok(real) = ascii(&self.buf[p..end]).parse::<f64>()
        {
            return Some((Object::Real(real), end));
        }
        if whole > signed
            && let Ok(integer) = ascii(&self.buf[p..whole]).parse::<i64>()
        {
            return Some((Object::Integer(integer), whole));
        }
        None
    }

    /// A name after its `/`; `#` must start a two-digit hex escape, or stands
    /// for itself if `lenient`.
    fn name(&mut self, p: usize) -> Step<Vec<u8>> {
        if self.at(p) != Some(b'/') {
            return Err(Stop::Back);
        }
        let mut name = Vec::new();
        let mut q = p + 1;
        loop {
            match self.at(q) {
                Some(b'#') => match (
                    self.at(q + 1).and_then(hex_value),
                    self.at(q + 2).and_then(hex_value),
                ) {
                    (Some(high), Some(low)) => {
                        name.push(high << 4 | low);
                        q += 3;
                    }
                    _ if self.lenient => {
                        name.push(b'#');
                        q += 1;
                    }
                    _ => break,
                },
                Some(c) if is_regular(c) => {
                    name.push(c);
                    q += 1;
                }
                _ => break,
            }
        }
        self.spend(name.len())?;
        Ok((name, q))
    }

    fn literal(&mut self, p: usize) -> Step<Vec<u8>> {
        if self.at(p) != Some(b'(') {
            return Err(Stop::Back);
        }
        let mut out = Vec::new();
        let most = if self.lenient {
            usize::MAX
        } else {
            MAX_BRACKET
        };
        let q = self.literal_inner(p + 1, most, &mut out);
        if self.at(q) != Some(b')') {
            return Err(Stop::Back);
        }
        self.spend(out.len())?;
        Ok((out, q + 1))
    }

    /// The inside of a literal string, up to the `)` that would close it:
    /// returns where it stopped, which need not be a `)`. At most `most`
    /// parentheses may be open inside it.
    fn literal_inner(&self, mut p: usize, most: usize, out: &mut Vec<u8>) -> usize {
        let mut open = 0;
        while let Some(c) = self.at(p) {
            match c {
                b'\\' => {
                    let Some(next) = self.at(p + 1) else { break };
                    if next.is_ascii_digit() && next < b'8' {
                        let mut end = p + 2;
                        while end < p + 4 && self.at(end).is_some_and(|c| (b'0'..b'8').contains(&c))
                        {
                            end += 1;
                        }
                        let code =
                            u16::from_str_radix(ascii(&self.buf[p + 1..end]), 8).unwrap_or(0);
                        out.push(code as u8);
                        p = end;
                    } else if let Some(end) = self.eol(p + 1) {
                        p = end;
                    } else {
                        out.push(match next {
                            b'n' => b'\n',
                            b'r' => b'\r',
                            b't' => b'\t',
                            b'b' => b'\x08',
                            b'f' => b'\x0C',
                            other => other,
                        });
                        p += 2;
                    }
                }
                b'\r' | b'\n' => {
                    let end = self.eol(p).unwrap_or(p + 1);
                    out.extend_from_slice(&self.buf[p..end]);
                    p = end;
                }
                b'(' => {
                    if open == most {
                        break;
                    }
                    open += 1;
                    out.push(b'(');
                    p += 1;
                }
                b')' if open > 0 => {
                    open -= 1;
                    out.push(b')');
                    p += 1;
                }
                b')' => break,
                _ => {
                    let run = self.buf[p..]
                        .iter()
                        .take_while(|&&c| !b"()\\\r\n".contains(&c))
                        .count();
                    self.look(p + run);
                    out.extend_from_slice(&self.buf[p..p + run]);
                    p += run;
                }
            }
        }
        p
    }

    fn hexadecimal(&mut self, p: usize) -> Step<Vec<u8>> {
        if self.at(p) != Some(b'<') {
            return Err(Stop::Back);
        }
        let mut out = Vec::new();
        let mut half = false;
        let mut q = p + 1;
        loop {
            let mut r = q;
            while self.at(r).is_some_and(is_whitespace) {
                r += 1;
            }
            let Some(digit) = self.at(r).and_then(hex_value) else {
                if self.lenient && self.at(r).is_some_and(is_regular) {
                    q = r + 1;
                    continue;
                }
                break;
            };
            if half {
                *out.last_mut().expect("a high nibble came first") |= digit;
            } else {
                out.push(digit << 4);
            }
            half = !half;
            q = r + 1;
        }
        while self.at(q).is_some_and(is_whitespace) {
            q += 1;
        }
        if self.at(q) != Some(b'>') {
            return Err(Stop::Back);
        }
        self.spend(out.len())?;
        Ok((out, q + 1))
    }

    /// An element of an array or a dictionary value: the limit is checked
    /// before anything is read, and whitespace after it is skipped.
    fn element(&mut self, p: usize, depth: usize) -> Step<Object> {
        if depth == 0 {
            return Err(Stop::Fatal);
        }
        let (object, q) = self.direct(p, depth - 1)?;
        Ok((object, self.space(q)))
    }

    fn array(&mut self, p: usize, depth: usize) -> Step<Vec<Object>> {
        if self.at(p) != Some(b'[') {
            return Err(Stop::Back);
        }
        let mut items = Vec::new();
        let mut q = self.space(p + 1);
        loop {
            match self.element(q, depth) {
                Ok((object, end)) => {
                    items.push(object);
                    q = end;
                }
                Err(Stop::Back) => {
                    let Some(end) = self.junk(q) else { break };
                    self.value()?;
                    items.push(Object::Null);
                    q = self.space(end);
                }
                Err(stop) => return Err(stop),
            }
        }
        if self.at(q) != Some(b']') {
            return Err(Stop::Back);
        }
        // There is room for four after the first: most of what a document full
        // of small arrays and dictionaries would take.
        items.shrink_to_fit();
        Ok((items, q + 1))
    }

    fn dictionary(&mut self, p: usize, depth: usize) -> Step<Dictionary> {
        if !self.starts(p, b"<<") {
            return Err(Stop::Back);
        }
        let mut dict = Dictionary::new();
        let mut q = self.space(p + 2);
        loop {
            let (key, after_key) = match self.name(q) {
                Ok(found) => found,
                Err(Stop::Back) if self.lenient && !self.starts(q, b">>") => {
                    q = match self.element(q, depth) {
                        Ok((_, end)) => end,
                        Err(Stop::Back) => match self.junk(q) {
                            Some(end) => self.space(end),
                            None => break,
                        },
                        Err(stop) => return Err(stop),
                    };
                    continue;
                }
                Err(Stop::Back) => break,
                Err(stop) => return Err(stop),
            };
            self.value()?;
            let after_key = self.space(after_key);
            match self.element(after_key, depth) {
                Ok((value, end)) => {
                    dict.set(key, value);
                    q = end;
                }
                Err(Stop::Back) => {
                    let Some(end) = self.junk(after_key) else {
                        break;
                    };
                    q = self.space(end);
                    dict.set(key, Object::Null);
                }
                Err(stop) => return Err(stop),
            }
        }
        if !self.starts(q, b">>") {
            return Err(Stop::Back);
        }
        dict.shrink_to_fit();
        Ok((dict, q + 2))
    }

    /// Where something ends that is at `p` and no object, if that may be
    /// passed over: not what tells that the object around it was cut off.
    fn junk(&self, p: usize) -> Option<usize> {
        if !self.lenient {
            return None;
        }
        match self.at(p) {
            Some(b'{' | b'}') => return Some(p + 1),
            // A number that viewers do not read either.
            Some(b'+' | b'-' | b'.') => return None,
            _ => {}
        }
        let word = self.buf.get(p..)?;
        let length = word.iter().take_while(|&&c| is_regular(c)).count();
        self.look(p + length);
        let word = &word[..length];
        let structure: [&[u8]; 6] = [
            b"endobj",
            b"endstream",
            b"stream",
            b"obj",
            b"xref",
            b"trailer",
        ];
        let is_junk = length > 0 && !structure.iter().any(|tag| word.starts_with(tag));
        is_junk.then_some(p + length)
    }

    /// An object without the whitespace after it; `depth` is how many more
    /// arrays or dictionaries may open inside it.
    fn direct(&mut self, p: usize, depth: usize) -> Step<Object> {
        let (object, end) = self.direct_inner(p, depth)?;
        self.value()?;
        Ok((object, end))
    }

    fn direct_inner(&mut self, p: usize, depth: usize) -> Step<Object> {
        if self.starts(p, b"null") {
            return Ok((Object::Null, p + 4));
        }
        if self.starts(p, b"true") {
            return Ok((Object::Boolean(true), p + 4));
        }
        if self.starts(p, b"false") {
            return Ok((Object::Boolean(false), p + 5));
        }
        match self.at(p) {
            Some(b'0'..=b'9' | b'+' | b'-' | b'.') => self.number(p).ok_or(Stop::Back),
            Some(b'/') => {
                let (name, end) = self.name(p)?;
                Ok((Object::Name(name), end))
            }
            Some(b'(') => {
                let (text, end) = self.literal(p)?;
                Ok((Object::String(text, StringFormat::Literal), end))
            }
            Some(b'<') => match self.hexadecimal(p) {
                Ok((bytes, end)) => Ok((Object::String(bytes, StringFormat::Hexadecimal), end)),
                Err(Stop::Back) => {
                    let (dict, end) = self.dictionary(p, depth)?;
                    Ok((Object::Dictionary(dict), end))
                }
                Err(stop) => Err(stop),
            },
            Some(b'[') => {
                let (items, end) = self.array(p, depth)?;
                Ok((Object::Array(items), end))
            }
            _ => Err(Stop::Back),
        }
    }

    /// A stream: its dictionary, `stream` and an end of line, then
    /// `/Length` bytes and `endstream`. When the length cannot be read the
    /// stream keeps only where its data starts, for the caller to fill.
    fn stream(
        &mut self,
        p: usize,
        length: &mut dyn FnMut(ObjectId, &mut Budget) -> Option<i64>,
    ) -> Step<Object> {
        let (dict, q) = self.dictionary(p, MAX_NESTING)?;
        let q = self.space(q);
        if !self.starts(q, b"stream") {
            return Err(Stop::Back);
        }
        let mut q = q + 6;
        while matches!(self.at(q), Some(b' ' | b'\t')) {
            q += 1;
        }
        // Without a line end viewers disagree on where the data starts. It is
        // not a dictionary, which is what `Back` leads to.
        let start = self.eol(q).ok_or(if self.lenient {
            Stop::Fatal
        } else {
            Stop::Back
        })?;
        let declared = match dict.get(b"Length") {
            Ok(Object::Reference(id)) => length(*id, &mut self.budget),
            Ok(Object::Integer(n)) => Some(*n),
            _ => None,
        };
        let Some(declared) = declared else {
            return Ok((Object::Stream(Stream::unread(dict, start)), start));
        };
        if self.repair {
            let (end, repaired) = self.find_end(start, Some(declared));
            self.repaired = repaired;
            let content = self.copy(&self.buf[start..end])?;
            return Ok((Object::Stream(Stream::new(dict, content)), end));
        }
        if declared < 0 {
            return Err(Stop::Fatal);
        }
        // Truncates on 32-bit targets, as the reading it replaces did.
        let end = start.checked_add(declared as usize).ok_or(Stop::Back)?;
        if end > self.buf.len() {
            return Err(Stop::Back);
        }
        let after = self.eol(end).unwrap_or(end);
        if !self.starts(after, b"endstream") {
            return Err(Stop::Back);
        }
        let content = self.copy(&self.buf[start..end])?;
        Ok((Object::Stream(Stream::new(dict, content)), after + 9))
    }

    /// Where the data starting at `start` ends, and whether that is not what
    /// its `declared` length says.
    ///
    /// The length counts if `endstream` follows, after a few blanks if any.
    /// Otherwise the data ends at [`Parser::end_keyword`]: where the length
    /// says if there are only a few blanks between, else less an end of
    /// line. That takes CR LF for one only if `stream` is followed by one
    /// too; the CR may be data.
    fn find_end(&self, start: usize, declared: Option<i64>) -> (usize, bool) {
        let declared = declared
            .and_then(|length| usize::try_from(length).ok())
            .and_then(|length| start.checked_add(length))
            .filter(|&end| end <= self.buf.len());
        // A few bytes, wherever they are: not worth charging all before them.
        if let Some(end) = declared {
            let rest = &self.buf[end..];
            let blanks = rest.iter().take(MAX_BLANKS).take_while(|&&c| is_blank(c));
            if rest[blanks.count()..].starts_with(b"endstream") {
                return (end, false);
            }
        }
        let found = self.end_keyword(start);
        if let Some(end) = declared
            && let Some(between) = self.buf.get(end..found)
            && between.len() <= MAX_BLANKS
            && between.iter().all(|&c| is_blank(c))
        {
            return (end, false);
        }
        let crlf = self.buf[..start].ends_with(b"\r\n");
        let data = &self.buf[start..found];
        let (usual, most) = match data {
            [.., b'\r', b'\n'] => (if crlf { 2 } else { 1 }, 2),
            [.., b'\r' | b'\n'] => (1, 1),
            _ => (0, 0),
        };
        let whole = |eol: &usize| (data.len() - eol).is_multiple_of(16);
        let eol = if self.blocks && !whole(&usual) {
            (0..=most).find(whole).unwrap_or(usual)
        } else {
            usual
        };
        (found - eol, true)
    }

    /// Where the keyword is that ends the data starting at `start`.
    ///
    /// Data may hold the same letters. So this is the first `endstream` that
    /// stands on a line of its own or that the end of the object follows; or
    /// the first `endobj` that the next object follows, if `endstream` was
    /// left out. Failing those it is the first of either, or the end of the
    /// file.
    fn end_keyword(&self, start: usize) -> usize {
        // What follows a keyword, a few bytes at most.
        let after = |p: usize| {
            let rest = self.buf.get(p..).unwrap_or_default();
            let rest = &rest[..rest.len().min(48)];
            let blanks = rest.iter().take_while(|&&c| is_whitespace(c)).count();
            (blanks, &rest[blanks..])
        };
        let object_ends = |(blanks, next): (usize, &[u8])| {
            let mut words = next.split(|&c| is_whitespace(c));
            let mut number = || {
                words
                    .next()
                    .is_some_and(|w| !w.is_empty() && w.iter().all(u8::is_ascii_digit))
            };
            next.is_empty()
                || blanks > 0
                    && (next.starts_with(b"xref")
                        || next.starts_with(b"trailer")
                        || next.starts_with(b"startxref")
                        || next.starts_with(b"%")
                        || number()
                            && number()
                            && words.next().is_some_and(|w| w.starts_with(b"obj")))
        };
        let rest = self.buf.get(start..).unwrap_or_default();
        let mut first = None;
        let mut p = 0;
        while let Some(at) = rest[p..].windows(3).position(|tag| tag == b"end") {
            let at = p + at;
            p = at + 3;
            let ends = if rest[at..].starts_with(b"endstream") {
                let own_line = at == 0 || matches!(rest[at - 1], b'\r' | b'\n');
                let follows = after(start + at + 9);
                let delimited = follows.0 > 0 || !follows.1.first().is_some_and(|&c| is_regular(c));
                own_line && delimited || follows.1.starts_with(b"endobj") || object_ends(follows)
            } else if rest[at..].starts_with(b"endobj") {
                object_ends(after(start + at + 6))
            } else {
                continue;
            };
            if ends {
                self.look(start + at);
                return start + at;
            }
            first.get_or_insert(start + at);
        }
        self.look(self.buf.len());
        first.unwrap_or(self.buf.len())
    }

    /// [`Parser::find_end`] for a stream whose length was not known when it
    /// was read.
    pub(crate) fn stream_end(
        &mut self,
        start: usize,
        declared: Option<i64>,
    ) -> Result<(usize, bool), ParseError> {
        self.scan(start, |parser| Ok(parser.find_end(start, declared)))
    }

    /// The object at `offset`: `N G obj`, then the object. `length` gives
    /// the value of a stream's `/Length` when it is a reference, spending from
    /// the budget it is handed.
    pub(crate) fn indirect_object(
        &mut self,
        offset: usize,
        expected: Option<ObjectId>,
        length: &mut dyn FnMut(ObjectId, &mut Budget) -> Option<i64>,
    ) -> Result<(ObjectId, Object), ParseError> {
        self.repaired = false;
        self.scan(offset, |parser| {
            parser.indirect_object_at(offset, expected, length)
        })
    }

    fn indirect_object_at(
        &mut self,
        offset: usize,
        expected: Option<ObjectId>,
        length: &mut dyn FnMut(ObjectId, &mut Budget) -> Option<i64>,
    ) -> Result<(ObjectId, Object), ParseError> {
        let (id, p) = self
            .object_id(self.space(offset))
            .ok_or(ParseError::Syntax)?;
        if !self.starts(p, b"obj") {
            return Err(ParseError::Syntax);
        }
        if expected.is_some_and(|expected| expected != id) {
            return Err(ParseError::IdMismatch);
        }
        let p = self.space(p + 3);
        if self.lenient && self.starts(p, b"endobj") {
            self.end = p;
            return Ok((id, Object::Null));
        }
        let parsed = match self.stream(p, length) {
            Err(Stop::Back) => self.direct(p, MAX_NESTING),
            stream => {
                if stream.is_ok() {
                    self.value().map_err(|_| ParseError::Budget)?;
                }
                stream
            }
        };
        match parsed {
            Ok((object, end)) => {
                self.end = end;
                Ok((id, object))
            }
            Err(Stop::Budget) => Err(ParseError::Budget),
            Err(_) => Err(ParseError::Syntax),
        }
    }

    /// The number and generation in the object header at `offset`, if there
    /// is one with nothing but ASCII whitespace (no comment, no NUL, unless
    /// `lenient`) before `obj`.
    pub(crate) fn header(&mut self, offset: usize) -> Result<Option<ObjectId>, ParseError> {
        self.scan(offset, |parser| {
            if parser.lenient {
                let header = parser.object_id(parser.space(offset));
                let header = header.filter(|&(_, p)| parser.starts(p, b"obj"));
                return Ok(header.map(|(id, _)| id));
            }
            let space = |mut p: usize| {
                while parser.at(p).is_some_and(|c| c.is_ascii_whitespace()) {
                    p += 1;
                }
                p
            };
            let Some((number, p)) = parser.unsigned(space(offset)) else {
                return Ok(None);
            };
            let Some((generation, p)) = parser.unsigned(space(p)) else {
                return Ok(None);
            };
            Ok(parser
                .starts(space(p), b"obj")
                .then_some((number, generation)))
        })
    }

    /// Where the whitespace and comments at `p` end.
    pub(crate) fn skip_space(&self, p: usize) -> usize {
        self.space(p)
    }

    /// A dictionary after any whitespace and comments at `p`, as a trailer is
    /// read, and where it ends.
    pub(crate) fn dictionary_at(&mut self, p: usize) -> Result<(Dictionary, usize), ParseError> {
        self.scan(p, |parser| {
            match parser.dictionary(parser.space(p), MAX_NESTING) {
                Ok(found) => Ok(found),
                Err(Stop::Budget) => Err(ParseError::Budget),
                Err(_) => Err(ParseError::Syntax),
            }
        })
    }

    /// The object at `p` in an object stream, after any ASCII whitespace
    /// (NUL is not), which may nest one level less than an indirect object.
    pub(crate) fn member(&mut self, p: usize) -> Result<Object, ParseError> {
        self.scan(p, |parser| {
            let mut p = p;
            while parser.at(p).is_some_and(|c| c.is_ascii_whitespace()) {
                p += 1;
            }
            parser.element_at(p)
        })
    }

    /// The operand at `p` in a content stream, and where it ends: an object
    /// but a reference, which only stands there as a number.
    pub(crate) fn operand(&mut self, p: usize) -> Option<(Object, usize)> {
        let found = match self.at(p) {
            Some(b'0'..=b'9' | b'+' | b'-' | b'.') => self.plain_number(p),
            _ => self.direct(p, MAX_NESTING).ok(),
        };
        found.filter(|(object, _)| !matches!(object, Object::Reference(_)))
    }

    fn element_at(&mut self, p: usize) -> Result<Object, ParseError> {
        if self.at(p).is_none() {
            return Err(ParseError::Syntax);
        }
        match self.element(p, MAX_NESTING) {
            Ok((object, _)) => Ok(object),
            Err(Stop::Budget) => Err(ParseError::Budget),
            Err(_) => Err(ParseError::Syntax),
        }
    }
}

#[cfg(test)]
mod tests;
