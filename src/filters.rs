//! The filters of streams: Flate, LZW and ASCII85, undone with their
//! predictors, and Flate applied.
//!
//! Damaged data gives what could be decoded before the damage, as readers
//! show it; whoever needs all of it checks the length. Only output over the
//! limit, a filter not known here, or data that breaks the rules of a
//! predictor or of ASCII85 is an error.

use std::fmt;

use crate::model::{Dictionary, Object, Stream};
use miniz_oxide::deflate::compress_to_vec_zlib;
use miniz_oxide::inflate::TINFLStatus;
use miniz_oxide::inflate::core::{DecompressorOxide, decompress, inflate_flags};

/// Why a stream cannot be decoded.
#[derive(Debug)]
pub(crate) enum Error {
    /// A filter not known here.
    Unknown,
    TooLarge {
        limit: usize,
    },
    Ascii85(&'static str),
    /// The rows of a predictor are too long to look at.
    LongRows,
    /// A row predicted in no known way.
    RowType(u8),
    /// The data ends inside a row.
    ShortRow,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Unknown => f.write_str("couldn't decompress stream: unsupported filter"),
            Error::TooLarge { limit } => write!(
                f,
                "couldn't decompress stream decompressed output exceeded the {limit}-byte limit (possible decompression bomb)"
            ),
            Error::Ascii85(what) => {
                write!(
                    f,
                    "couldn't decompress stream decoding ASCII85 failed: {what}"
                )
            }
            Error::LongRows => f.write_str("couldn't decompress stream: predictor rows too large"),
            Error::RowType(kind) => write!(f, "IO error: invalid PNG filter type ({kind})"),
            Error::ShortRow => f.write_str("IO error: failed to fill whole buffer"),
        }
    }
}

/// The names in /Filter, None if it is missing or not made of names.
pub(crate) fn names(dict: &Dictionary) -> Option<Vec<&[u8]>> {
    match dict.get(b"Filter").ok()? {
        Object::Name(name) => Some(vec![name]),
        Object::Array(names) => names.iter().map(|name| name.as_name().ok()).collect(),
        _ => None,
    }
}

/// The content of `stream` with its filters undone, refusing more than
/// `limit` bytes from any of them; as it is if /Filter names none, and
/// nothing if that is an empty array. The caller has checked that the rows
/// of a predictor are not too large.
pub(crate) fn decode(stream: &Stream, limit: usize) -> Result<Vec<u8>, Error> {
    let Some(filters) = names(&stream.dict) else {
        within(stream.content.len(), limit)?;
        return Ok(stream.content.clone());
    };
    let params = params(&stream.dict);
    let mut data = None;
    for filter in filters {
        let input = data.as_ref().unwrap_or(&stream.content);
        data = Some(undo(filter, params, input, limit)?);
    }
    Ok(data.unwrap_or_default())
}

/// The parameters of every filter that takes any: a dictionary, but none of
/// an array with one for each.
pub(crate) fn params(dict: &Dictionary) -> Option<&Dictionary> {
    dict.get(b"DecodeParms").and_then(Object::as_dict).ok()
}

/// `data` with one filter undone.
pub(crate) fn undo(
    filter: &[u8],
    params: Option<&Dictionary>,
    data: &[u8],
    limit: usize,
) -> Result<Vec<u8>, Error> {
    let out = match filter {
        b"FlateDecode" => inflate(data, limit),
        b"LZWDecode" => {
            let early = params.and_then(|params| params.get(b"EarlyChange").ok()?.as_i64().ok());
            unlzw(data, early != Some(0), limit)
        }
        b"ASCII85Decode" => {
            let out = ascii85(data, limit)?;
            within(out.len(), limit)?;
            return Ok(out);
        }
        _ => return Err(Error::Unknown),
    };
    within(out.len(), limit)?;
    match params.and_then(Png::new) {
        Some(png) => png.undo(&out),
        None => Ok(out),
    }
}

fn within(len: usize, limit: usize) -> Result<(), Error> {
    if len > limit {
        return Err(Error::TooLarge { limit });
    }
    Ok(())
}

/// Compress the content of a stream that has no filter, if it gets smaller
/// even with the filter's name.
pub(crate) fn compress(stream: &mut Stream) {
    const NAME: usize = "/Filter/FlateDecode".len();
    if stream.dict.has(b"Filter") {
        return;
    }
    let compressed = compress_to_vec_zlib(&stream.content, 9);
    if compressed.len() + NAME < stream.content.len() {
        stream.dict.set("Filter", "FlateDecode");
        stream.set_content(compressed);
    }
}

/// Inflate zlib data, up to one byte more than `limit`. The checksum does not
/// count, and data without a proper header is taken for bare deflate data
/// after two bytes: encrypted files have such.
fn inflate(data: &[u8], limit: usize) -> Vec<u8> {
    let (out, damaged) = inflate_as(data, inflate_flags::TINFL_FLAG_PARSE_ZLIB_HEADER, limit);
    if damaged && out.is_empty() && data.len() > 2 {
        return inflate_as(&data[2..], 0, limit).0;
    }
    out
}

/// What `data` gives, and whether damage ended it. Data that is only cut off
/// is not damaged.
fn inflate_as(data: &[u8], format: u32, limit: usize) -> (Vec<u8>, bool) {
    let flags = format
        | inflate_flags::TINFL_FLAG_HAS_MORE_INPUT
        | inflate_flags::TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF
        | inflate_flags::TINFL_FLAG_IGNORE_ADLER32;
    let most = limit.saturating_add(1);
    let mut out = vec![0; data.len().saturating_mul(2).max(512).min(most)];
    let mut state = Box::new(DecompressorOxide::new());
    let (mut read, mut written) = (0, 0);
    loop {
        let (status, taken, given) =
            decompress(&mut state, &data[read..], &mut out, written, flags);
        read += taken;
        written += given;
        if status == TINFLStatus::HasMoreOutput && out.len() < most {
            let more = out.len().saturating_mul(2).min(most);
            out.resize(more, 0);
            continue;
        }
        out.truncate(written);
        // Failures are negative.
        return (out, (status as i8) < 0);
    }
}

/// Decode LZW data, up to one byte more than `limit`, until it ends or makes
/// no sense. Codes get longer one entry `early` unless /EarlyChange is 0.
fn unlzw(data: &[u8], early: bool, limit: usize) -> Vec<u8> {
    const CLEAR: usize = 256;
    const END: usize = 257;
    const FULL: usize = 1 << 12;
    // Every entry is a run already in the output: where it starts, and its
    // length. The two codes above have none.
    let mut table: Vec<(usize, usize)> = Vec::with_capacity(FULL);
    table.resize(END + 1, (0, 0));
    let mut out = Vec::new();
    // The run of the code before, unless that was a clear.
    let mut before: Option<(usize, usize)> = None;
    let mut width = 9;
    let (mut bits, mut held) = (0u32, 0);
    let mut data = data.iter();
    while out.len() <= limit {
        while held < width {
            let Some(&byte) = data.next() else {
                return out;
            };
            bits = bits << 8 | u32::from(byte);
            held += 8;
        }
        held -= width;
        let code = (bits >> held) as usize & ((1 << width) - 1);
        match code {
            CLEAR => {
                table.truncate(END + 1);
                before = None;
                width = 9;
                continue;
            }
            END => return out,
            _ => {}
        }
        // With this code it is known how the entry of the one before ends:
        // its run and the byte after it, which may be of this very entry.
        if let Some((start, len)) = before
            && table.len() < FULL
        {
            table.push((start, len + 1));
        }
        let start = out.len();
        if let Ok(byte) = u8::try_from(code) {
            out.push(byte);
        } else if let Some(&(from, len)) = table.get(code) {
            // Not more than the limit asks for.
            let len = len.min((limit - start).saturating_add(1));
            // One at a time: the run may reach into what it gives.
            for at in from..from + len {
                out.push(out[at]);
            }
        } else {
            return out;
        }
        before = Some((start, out.len() - start));
        // The entry that this code begins is added with the next one, but
        // the encoder has it already when it chooses the length of that one.
        if table.len() + usize::from(early) >= 1 << width && width < 12 {
            width += 1;
        }
    }
    out
}

/// Decode ASCII85 data. The limit is only looked at between groups.
fn ascii85(data: &[u8], limit: usize) -> Result<Vec<u8>, Error> {
    let broken = |what| Error::Ascii85(what);
    let add = |group: u32, digit: u8| {
        let group = group.checked_mul(85);
        group.and_then(|group| group.checked_add(digit.into()))
    };
    let mut out = Vec::new();
    let (mut group, mut digits) = (0u32, 0);
    for &byte in data {
        within(out.len(), limit)?;
        match byte {
            b'z' if digits > 0 => {
                return Err(broken(
                    "z character is not allowed in the middle of a group",
                ));
            }
            b'z' => out.extend([0; 4]),
            b'!'..=b'u' => {
                group = add(group, byte - b'!').ok_or(broken("multiplication overflow"))?;
                digits += 1;
                if digits == 5 {
                    out.extend(group.to_be_bytes());
                    (group, digits) = (0, 0);
                }
            }
            _ if byte.is_ascii_whitespace() => {}
            // The end is marked with `~>`.
            _ => break,
        }
    }
    if digits > 0 {
        for _ in digits..5 {
            group = add(group, 84).ok_or(broken("multiplication overflow"))?;
        }
        out.extend(&group.to_be_bytes()[..digits - 1]);
    }
    Ok(out)
}

/// A PNG predictor: each row starts with a byte that says how the others
/// were predicted.
struct Png {
    /// Bytes from a sample to the same one of the pixel to its left.
    pixel: usize,
    /// Bytes in a row, without the first.
    row: usize,
}

impl Png {
    fn new(params: &Dictionary) -> Option<Self> {
        let get = |key: &[u8], default| params.get(key).and_then(Object::as_i64).unwrap_or(default);
        if !(10..=15).contains(&get(b"Predictor", 1)) {
            return None;
        }
        let colors = get(b"Colors", 1).max(1) as usize;
        // Rows of smaller samples are read as if they had 8 bits.
        let bits = get(b"BitsPerComponent", 8).max(8) as usize;
        let pixel = colors.saturating_mul(bits) / 8;
        let columns = get(b"Columns", 1).max(1) as usize;
        Some(Png {
            pixel,
            row: pixel.saturating_mul(columns),
        })
    }

    fn undo(&self, data: &[u8]) -> Result<Vec<u8>, Error> {
        let mut out: Vec<u8> = Vec::with_capacity(data.len());
        let first = vec![0; if data.is_empty() { 0 } else { self.row }];
        let mut rest = data;
        while let Some((&kind, after)) = rest.split_first() {
            if kind > 4 {
                return Err(Error::RowType(kind));
            }
            if after.len() < self.row {
                return Err(Error::ShortRow);
            }
            let (row, after) = after.split_at(self.row);
            rest = after;
            let start = out.len();
            out.extend_from_slice(row);
            let (before, row) = out.split_at_mut(start);
            let above = match start.checked_sub(self.row) {
                Some(above) => &before[above..],
                None => &first[..],
            };
            undo_row(kind, self.pixel, above, row);
        }
        Ok(out)
    }
}

fn undo_row(kind: u8, pixel: usize, above: &[u8], row: &mut [u8]) {
    for i in 0..row.len() {
        let (left, corner) = match i.checked_sub(pixel) {
            Some(j) => (row[j], above[j]),
            None => (0, 0),
        };
        let predicted = match kind {
            1 => left,
            2 => above[i],
            3 => u8::midpoint(left, above[i]),
            4 => paeth(left, above[i], corner),
            _ => return,
        };
        row[i] = row[i].wrapping_add(predicted);
    }
}

/// Whichever of the three is nearest to `left + above - corner`, the first
/// if several are.
fn paeth(left: u8, above: u8, corner: u8) -> u8 {
    let guess = i16::from(left) + i16::from(above) - i16::from(corner);
    let distance = |value: u8| (guess - i16::from(value)).abs();
    let nearest = distance(left).min(distance(above)).min(distance(corner));
    if distance(left) == nearest {
        left
    } else if distance(above) == nearest {
        above
    } else {
        corner
    }
}

#[cfg(test)]
mod tests;
