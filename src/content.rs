//! Content streams: the operators of pages, forms and glyph procedures with
//! their operands.
//!
//! The walkers conclude from them how large images are drawn and which
//! glyphs are shown, so a stream is read to its last byte or not at all.
//! Whatever readers are known to take in different ways, such as `0cm`,
//! `1.2.3` or an operator nobody knows, counts as not readable: the walkers
//! leave the images and fonts alone then, and would not after a wrong reading.

use crate::model::Object;

use crate::load::parse::{Budget, Parser, is_delimiter, is_regular, is_whitespace};

pub(crate) struct Operation {
    pub(crate) operator: &'static str,
    /// All of them if [`OPERATORS`] says how many there are. Of the others
    /// only the last of `scn` and `SCN`, which may name a pattern.
    pub(crate) operands: Vec<Object>,
}

/// Every operator of PDF 2.0. How many operands it takes is only given, and
/// checked, for those the walkers look at.
const OPERATORS: [(&str, Option<usize>); 73] = [
    ("\"", Some(3)),
    ("'", Some(1)),
    ("B", None),
    ("B*", None),
    ("BDC", None),
    ("BI", None),
    ("BMC", None),
    ("BT", None),
    ("BX", None),
    ("CS", None),
    ("DP", None),
    ("Do", Some(1)),
    ("EI", None),
    ("EMC", None),
    ("ET", None),
    ("EX", None),
    ("F", None),
    ("G", None),
    ("ID", None),
    ("J", None),
    ("K", None),
    ("M", None),
    ("MP", None),
    ("Q", None),
    ("RG", None),
    ("S", None),
    ("SC", None),
    ("SCN", None),
    ("T*", None),
    ("TD", None),
    ("TJ", Some(1)),
    ("TL", None),
    ("Tc", None),
    ("Td", None),
    ("Tf", Some(2)),
    ("Tj", Some(1)),
    ("Tm", None),
    ("Tr", None),
    ("Ts", None),
    ("Tw", None),
    ("Tz", None),
    ("W", None),
    ("W*", None),
    ("b", None),
    ("b*", None),
    ("c", None),
    ("cm", Some(6)),
    ("cs", None),
    ("d", None),
    ("d0", None),
    ("d1", None),
    ("f", None),
    ("f*", None),
    ("g", None),
    ("gs", Some(1)),
    ("h", None),
    ("i", None),
    ("j", None),
    ("k", None),
    ("l", None),
    ("m", None),
    ("n", None),
    ("q", None),
    ("re", None),
    ("rg", None),
    ("ri", None),
    ("s", None),
    ("sc", None),
    ("scn", None),
    ("sh", None),
    ("v", None),
    ("w", None),
    ("y", None),
];

/// More operands than any operator takes.
const MAX_OPERANDS: usize = 1000;

/// The operations in `data`, None if any of it cannot be read. An inline
/// image is one `BI`.
pub(crate) fn parse(data: &[u8]) -> Option<Vec<Operation>> {
    let mut operations = Vec::new();
    scan(data, |operator, count, operands| {
        let skip = match operator {
            _ if count.is_some() => 0,
            "scn" | "SCN" => operands.len().saturating_sub(1),
            _ => operands.len(),
        };
        operations.push(Operation {
            operator,
            // In a new vector, as long as it needs to be.
            operands: operands.drain(skip..).collect(),
        });
    })?;
    Some(operations)
}

/// Call `found` with every operator, how many operands it takes if that is
/// given, and its operands. None if any of `data` cannot be read.
fn scan(
    data: &[u8],
    mut found: impl FnMut(&'static str, Option<usize>, &mut Vec<Object>),
) -> Option<()> {
    // The callers bound the work by what is in the data.
    let budget = Budget {
        values: u64::MAX,
        bytes: u64::MAX,
        scanned: u64::MAX,
    };
    let mut parser = Parser::new(data, budget);
    let mut operands = Vec::new();
    // How many BX are open: unknown operators are ignored between BX and EX.
    let mut lenient = 0usize;
    let mut p = 0;
    loop {
        p = parser.skip_space(p);
        let Some(&first) = data.get(p) else { break };
        if first == b'%' {
            // A comment that the end of the data ends.
            break;
        }
        let end = token_end(data, p);
        let token = &data[p..end];
        let keyword = matches!(token, b"null" | b"true" | b"false");
        let number = matches!(first, b'0'..=b'9' | b'+' | b'-' | b'.');
        if token.is_empty() || keyword || number {
            let (operand, after) = parser.operand(p)?;
            // A number may not be all of its token.
            if !token.is_empty() && after != end || operands.len() == MAX_OPERANDS {
                return None;
            }
            operands.push(operand);
            p = after;
            continue;
        }
        p = end;
        let known = OPERATORS.binary_search_by(|(name, _)| name.as_bytes().cmp(token));
        let Ok(known) = known else {
            if lenient == 0 {
                return None;
            }
            operands.clear();
            continue;
        };
        let (operator, count) = OPERATORS[known];
        if count.is_some_and(|count| count != operands.len()) {
            return None;
        }
        match operator {
            "BX" => lenient += 1,
            "EX" => lenient = lenient.saturating_sub(1),
            "BI" => p = inline_image(&mut parser, data, p)?,
            "ID" | "EI" => return None,
            _ => {}
        }
        found(operator, count, &mut operands);
        operands.clear();
    }
    // Operands without an operator do nothing, but something is missing.
    operands.is_empty().then_some(())
}

/// Where the regular characters at `p` end.
fn token_end(data: &[u8], p: usize) -> usize {
    p + data[p..].iter().take_while(|&&c| is_regular(c)).count()
}

/// Where an inline image ends whose dictionary starts at `p`.
fn inline_image(parser: &mut Parser, data: &[u8], p: usize) -> Option<usize> {
    let mut entries: Vec<(Vec<u8>, Object)> = Vec::new();
    let mut p = parser.skip_space(p);
    while data.get(p) == Some(&b'/') {
        let (key, after) = parser.operand(p)?;
        let (value, after) = parser.operand(parser.skip_space(after))?;
        let Object::Name(key) = key else { return None };
        entries.push((key, value));
        p = parser.skip_space(after);
    }
    if !data[p..].starts_with(b"ID") {
        return None;
    }
    // One whitespace character, which may be an end of line of two.
    let start = p + 2;
    if !is_whitespace(*data.get(start)?) {
        return None;
    }
    let start = start + 1 + usize::from(data[start..].starts_with(b"\r\n"));

    let get = |short: &[u8], long: &[u8]| {
        let mut found = entries
            .iter()
            .filter(|(key, _)| key == short || key == long);
        found.next().map(|(_, value)| value)
    };
    let filter = match get(b"F", b"Filter") {
        Some(Object::Array(filters)) => filters.first(),
        filter => filter,
    };
    match filter {
        // What is in the data is known only by its length.
        None | Some(Object::Null) => {
            let length = samples_length(get)?;
            let end = start.checked_add(length)?;
            end_of_image(data, end, true)
        }
        // These cannot have an EI before the mark that ends them.
        Some(Object::Name(name))
            if matches!(
                &name[..],
                b"A85" | b"ASCII85Decode" | b"AHx" | b"ASCIIHexDecode"
            ) =>
        {
            let ascii85 = name.starts_with(b"A8") || name.starts_with(b"ASCII8");
            let mark: &[u8] = if ascii85 { b"~>" } else { b">" };
            let found = data[start..].windows(mark.len()).position(|w| w == mark)?;
            end_of_image(data, start + found + mark.len(), true)
        }
        // An EI should come after whitespace. Readers also find it right after
        // the data, where it can be part of it: only if text follows.
        Some(Object::Name(_)) => (start..data.len()).find_map(|at| {
            let end = end_of_image(data, at, false)?;
            (is_whitespace(data[at - 1]) || is_text(&data[end..])).then_some(end)
        }),
        Some(_) => None,
    }
}

/// Where an `EI` ends that is at `p`, or after whitespace there if `skip`.
fn end_of_image(data: &[u8], p: usize, skip: bool) -> Option<usize> {
    let blank = data
        .get(p..)?
        .iter()
        .take_while(|&&c| skip && is_whitespace(c));
    let p = p + blank.count();
    let ends = data
        .get(p + 2)
        .is_none_or(|&c| is_whitespace(c) || is_delimiter(c));
    (data[p..].starts_with(b"EI") && ends).then_some(p + 2)
}

/// Whether `data` starts like operations and not like compressed data. A
/// string may have any bytes.
fn is_text(data: &[u8]) -> bool {
    let start = data.iter().take(10).take_while(|&&c| c != b'(');
    start
        .into_iter()
        .all(|&c| is_whitespace(c) || matches!(c, b' '..=b'~'))
}

/// The bytes that the samples of an inline image without a filter take. None
/// for a color space that the resources define.
fn samples_length<'a>(get: impl Fn(&[u8], &[u8]) -> Option<&'a Object>) -> Option<usize> {
    let size = |short: &[u8], long: &[u8]| usize::try_from(get(short, long)?.as_i64().ok()?).ok();
    let (width, height) = (size(b"W", b"Width")?, size(b"H", b"Height")?);
    let bits = if let Some(Object::Boolean(true)) = get(b"IM", b"ImageMask") {
        1
    } else {
        let colors = match get(b"CS", b"ColorSpace")? {
            Object::Name(name) => match &name[..] {
                b"G" | b"DeviceGray" => 1,
                b"RGB" | b"DeviceRGB" => 3,
                b"CMYK" | b"DeviceCMYK" => 4,
                _ => return None,
            },
            // [/Indexed base last table]
            Object::Array(space) => match space.first()? {
                Object::Name(name) if matches!(&name[..], b"I" | b"Indexed") => 1,
                _ => return None,
            },
            _ => return None,
        };
        size(b"BPC", b"BitsPerComponent")?.checked_mul(colors)?
    };
    width.checked_mul(bits)?.div_ceil(8).checked_mul(height)
}

#[cfg(test)]
mod tests;
