//! The filters of streams: Flate, LZW and ASCII85, undone with their
//! predictors, and Flate applied.
//!
//! Damaged data gives what could be decoded before the damage, as readers
//! show it; whoever needs all of it checks the length. Only output over the
//! limit, filters or parameters not known here, or data that breaks the rules
//! of a predictor or of ASCII85 is an error.

use std::fmt;

use crate::model::{Dictionary, Document, Object, Stream};
use crate::resolve;
use miniz_oxide::deflate::compress_to_vec_zlib;
use miniz_oxide::deflate::core::{
    CompressorOxide, TDEFLFlush, TDEFLStatus, compress as deflate,
    create_comp_flags_from_zip_params,
};
use miniz_oxide::inflate::TINFLStatus;
use miniz_oxide::inflate::core::{DecompressorOxide, decompress, inflate_flags};

/// Why a stream cannot be decoded.
#[derive(Debug)]
pub(crate) enum Error {
    /// A filter, or parameters, not known here.
    Unknown,
    TooLarge {
        limit: usize,
    },
    Ascii85(&'static str),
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
            Error::RowType(kind) => write!(f, "IO error: invalid PNG filter type ({kind})"),
            Error::ShortRow => f.write_str("IO error: failed to fill whole buffer"),
        }
    }
}

/// Most filters of one stream, and entries in their parameters, that
/// [`normalize`] writes out.
const MAX_ENTRIES: usize = 64;
/// Most of them in one document: many streams may refer to the same ones.
pub(crate) const MAX_ALL_ENTRIES: usize = 1 << 18;
/// Longest name that it writes out.
const MAX_NAME: usize = 127;

/// Write out the filters of every stream and their parameters the usual way,
/// for all that looks at them without the document: with references followed,
/// full names, and without what says nothing. Parameters of no filter go too:
/// they would count for one that is added.
pub(crate) fn normalize(doc: &mut Document) {
    let mut changes = Vec::new();
    let mut room = MAX_ALL_ENTRIES;
    for (&id, object) in &doc.objects {
        if let Object::Stream(stream) = object
            && let Some(change) = normalized(doc, &stream.dict, &mut room)
        {
            changes.push((id, change));
        }
    }
    for (id, (filter, params)) in changes {
        if let Some(Object::Stream(stream)) = doc.objects.get_mut(&id) {
            // Once the filter is gone, it would count again.
            stream.dict.remove(b"DP");
            for (key, value) in [("Filter", filter), ("DecodeParms", params)] {
                match value {
                    Some(value) => stream.dict.set(key, value),
                    None => drop(stream.dict.remove(key.as_bytes())),
                }
            }
        }
    }
}

/// The usual /Filter and /DecodeParms of `dict`, unless it has them or there
/// is no `room` for as many entries.
fn normalized(
    doc: &Document,
    dict: &Dictionary,
    room: &mut usize,
) -> Option<(Option<Object>, Option<Object>)> {
    let keys: [&[u8]; 3] = [b"Filter", b"DecodeParms", b"DP"];
    let [filter, params, short] = keys.map(|key| dict.get(key).ok());
    if params.is_none() && short.is_none() {
        match filter {
            None => return None,
            Some(Object::Name(name)) if full_name(name) == name => return None,
            _ => {}
        }
    }
    let value = |object: Option<&Object>| {
        // A reference to nothing is null.
        let object = resolve(doc, object?).ok()?;
        (!matches!(object, Object::Null)).then(|| object.clone())
    };
    // However many parameters there are, and whatever is in them.
    let has_none = match filter.map(|filter| resolve(doc, filter)) {
        None | Some(Err(_) | Ok(Object::Null)) => true,
        Some(Ok(Object::Array(names))) => names.is_empty(),
        Some(Ok(_)) => false,
    };
    if has_none {
        return Some((None, None));
    }
    let entries = [filter, params, short].map(|object| object.map_or(Some(0), |o| entries(doc, o)));
    let entries = entries.into_iter().sum::<Option<usize>>()?;
    *room = room.checked_sub(entries)?;
    let named = |object: Object| match object {
        Object::Name(name) => Object::Name(full_name(&name).to_vec()),
        other => other,
    };
    let new_filter = match value(filter) {
        Some(Object::Array(names)) if names.is_empty() => None,
        Some(Object::Array(names)) => {
            let names = names.iter().map(|name| value(Some(name)).map(named));
            Some(Object::Array(
                names.map(|name| name.unwrap_or(Object::Null)).collect(),
            ))
        }
        other => other.map(named),
    };
    let written_out = |object: Option<Object>| match object? {
        Object::Dictionary(mut params) => {
            for (_, entry) in params.iter_mut() {
                let simple = match resolve(doc, entry) {
                    Ok(Object::Real(real)) if real.fract() == 0.0 && real.abs() < 1e6 => {
                        Object::Integer(*real as i64)
                    }
                    Ok(
                        simple @ (Object::Integer(_)
                        | Object::Real(_)
                        | Object::Boolean(_)
                        | Object::Null),
                    ) => simple.clone(),
                    _ => continue,
                };
                *entry = simple;
            }
            (!params.is_empty()).then_some(Object::Dictionary(params))
        }
        other => Some(other),
    };
    let new_params = new_filter
        .as_ref()
        .and_then(|_| value(params).or_else(|| value(short)));
    let new_params = match new_params {
        Some(Object::Array(all)) => {
            let all = all.iter().map(|params| written_out(value(Some(params))));
            let all: Vec<_> = all.map(|params| params.unwrap_or(Object::Null)).collect();
            let says_nothing = all.iter().all(|params| matches!(params, Object::Null));
            (!says_nothing).then_some(Object::Array(all))
        }
        other => written_out(other),
    };
    let is_new = short.is_some() || new_filter.as_ref() != filter || new_params.as_ref() != params;
    is_new.then_some((new_filter, new_params))
}

/// How many entries there are to write out in the value of a /Filter or
/// /DecodeParms, None if that is not worth it: such have few and simple ones.
fn entries(doc: &Document, object: &Object) -> Option<usize> {
    let count = |object: &Object| resolve(doc, object).map_or(Some(1), simple_entries);
    match resolve(doc, object) {
        Ok(Object::Array(items)) if items.len() > MAX_ENTRIES => None,
        Ok(Object::Array(items)) => items.iter().map(count).sum(),
        _ => count(object),
    }
}

/// How many entries there are in a filter or the parameters of one, None if
/// they are not few and simple.
pub(crate) fn simple_entries(object: &Object) -> Option<usize> {
    let is_simple = |object: &Object| match object {
        Object::Name(name) => name.len() <= MAX_NAME,
        Object::String(..) | Object::Array(_) | Object::Dictionary(_) | Object::Stream(_) => false,
        _ => true,
    };
    match object {
        Object::Dictionary(dict) => {
            let is_plain = dict.len() <= MAX_ENTRIES
                && dict
                    .iter()
                    .all(|(key, o)| key.len() <= MAX_NAME && is_simple(o));
            is_plain.then_some(1 + dict.len())
        }
        other => is_simple(other).then_some(1),
    }
}

/// The name of a filter that may be written short, as in inline images.
pub(crate) fn full_name(name: &[u8]) -> &[u8] {
    match name {
        b"AHx" => b"ASCIIHexDecode",
        b"A85" => b"ASCII85Decode",
        b"LZW" => b"LZWDecode",
        b"Fl" => b"FlateDecode",
        b"RL" => b"RunLengthDecode",
        b"CCF" => b"CCITTFaxDecode",
        b"DCT" => b"DCTDecode",
        _ => name,
    }
}

/// Whether there are parameters, also if only [`normalize`] knows them and
/// has left them.
pub(crate) fn has_params(dict: &Dictionary) -> bool {
    dict.has(b"DecodeParms") || dict.has(b"DP")
}

/// The names in /Filter, none if it is missing.
pub(crate) fn names(dict: &Dictionary) -> Result<Vec<&[u8]>, Error> {
    fn name(object: &Object) -> Result<&[u8], Error> {
        object.as_name().map_err(|_| Error::Unknown)
    }
    match dict.get(b"Filter") {
        Err(_) | Ok(Object::Null) => Ok(Vec::new()),
        Ok(Object::Array(names)) => names.iter().map(name).collect(),
        Ok(one) => Ok(vec![name(one)?]),
    }
}

/// The content of `stream` with its filters undone, refusing more than
/// `limit` bytes from any of them.
pub(crate) fn decode(stream: &Stream, limit: usize) -> Result<Vec<u8>, Error> {
    decode_charged(stream, limit, &mut { usize::MAX })
}

/// [`decode`], taking what every filter gives from `room`, and no more than
/// that. One that fails has about as much work, so it is charged too.
pub(crate) fn decode_charged(
    stream: &Stream,
    limit: usize,
    room: &mut usize,
) -> Result<Vec<u8>, Error> {
    let filters = names(&stream.dict)?;
    let params = params(&stream.dict, filters.len())?;
    let mut data = None;
    for (filter, params) in filters.into_iter().zip(params) {
        let input = data.as_ref().unwrap_or(&stream.content);
        let limit = limit.min(*room);
        let done = undo(filter, params, input, limit);
        *room -= match &done {
            Ok(out) => out.len().min(limit),
            Err(Error::Unknown) => 0,
            Err(_) => input.len().saturating_mul(1032).min(limit),
        };
        data = Some(done?);
    }
    if let Some(data) = data {
        return Ok(data);
    }
    let len = stream.content.len();
    within(len, limit.min(*room))?;
    *room -= len;
    Ok(stream.content.clone())
}

/// The parameters of each of `count` filters. As viewers read them, an array
/// of filters has an array of parameters, and a single name has none. Others
/// do not count for them, but may be meant to: that is an error if they would
/// change anything.
pub(crate) fn params(dict: &Dictionary, count: usize) -> Result<Vec<Option<&Dictionary>>, Error> {
    fn one(params: &Object) -> Result<Option<&Dictionary>, Error> {
        match params {
            Object::Null => Ok(None),
            Object::Dictionary(params) => Ok(Some(params)),
            _ => Err(Error::Unknown),
        }
    }
    let says_nothing = |params: &Object| {
        let Some(params) = one(params)? else {
            return Ok(());
        };
        let is_plain = Predictor::new(params)?.is_none() && !is_late(params);
        is_plain.then_some(()).ok_or(Error::Unknown)
    };
    let none = || Ok(vec![None; count]);
    let Ok(params) = dict.get(b"DecodeParms") else {
        return none();
    };
    let is_list = matches!(dict.get(b"Filter"), Ok(Object::Array(_)));
    match params {
        Object::Array(all) if is_list => (0..count)
            .map(|i| all.get(i).map_or(Ok(None), one))
            .collect(),
        Object::Array(all) => {
            all.iter().try_for_each(says_nothing)?;
            none()
        }
        _ if count == 0 => none(),
        other if is_list => {
            says_nothing(other)?;
            none()
        }
        other => Ok(vec![one(other)?]),
    }
}

/// `data` with one filter undone.
pub(crate) fn undo(
    filter: &[u8],
    params: Option<&Dictionary>,
    data: &[u8],
    limit: usize,
) -> Result<Vec<u8>, Error> {
    let out = match full_name(filter) {
        b"FlateDecode" => inflate(data, limit, data.len().saturating_mul(2).max(512)),
        b"LZWDecode" => unlzw(data, !params.is_some_and(is_late), limit),
        b"ASCII85Decode" => {
            let out = ascii85(data, limit)?;
            within(out.len(), limit)?;
            return Ok(out);
        }
        _ => return Err(Error::Unknown),
    };
    predicted(out, params, limit)
}

/// `data`, which should not be more than `limit` bytes, with the predictor
/// that `params` name undone.
fn predicted(data: Vec<u8>, params: Option<&Dictionary>, limit: usize) -> Result<Vec<u8>, Error> {
    within(data.len(), limit)?;
    match params.map(Predictor::new).transpose()?.flatten() {
        Some(predictor) => predictor.undo(data),
        None => Ok(data),
    }
}

/// [`decode`] for an image that is `len` bytes long, without what comes before
/// the rows of a PNG predictor. The space for them is
/// taken at once: a buffer that grows leaves one of every size behind, and
/// macOS keeps gigabytes of those.
///
/// Data without a filter comes as it is, whatever its length, except that a
/// line end after the image is left out: some software counts the one before
/// `endstream` as data.
pub(crate) fn decode_samples(stream: &Stream, len: usize) -> Result<Vec<u8>, Error> {
    let filters = names(&stream.dict)?;
    let data = &stream.content;
    if filters.is_empty() {
        let image = match data.get(len..) {
            Some(b"\n" | b"\r\n") => &data[..len],
            _ => data,
        };
        return Ok(image.to_vec());
    }
    let params = params(&stream.dict, filters.len())?;
    let rows = match params.last().copied().flatten().map(Predictor::new) {
        Some(Ok(Some(predictor))) if predictor.png => len.div_ceil(predictor.row),
        _ => 0,
    };
    let len = len.saturating_add(rows);
    // No data gets longer than this.
    let is_possible = data.len().saturating_mul(1032) >= len;
    if !is_possible || filters.len() != 1 || full_name(filters[0]) != b"FlateDecode" {
        return decode(stream, len);
    }
    predicted(inflate(data, len, usize::MAX), params[0], len)
}

/// Whether the codes of LZW data get longer as late as they can.
fn is_late(params: &Dictionary) -> bool {
    matches!(params.get(b"EarlyChange"), Ok(Object::Integer(0)))
}

fn within(len: usize, limit: usize) -> Result<(), Error> {
    if len > limit {
        return Err(Error::TooLarge { limit });
    }
    Ok(())
}

/// What [`compress`] adds to a dictionary.
pub(crate) const NAME: usize = "/Filter/FlateDecode".len();

/// How long the content of a stream will be in the file: [`compress`] makes
/// that of one without a filter smaller. This looks only for a size of up to
/// `limit`, and stops there, as a large image can take many seconds. If there
/// is none, it gives the present length.
pub(crate) fn written_len(stream: &Stream, limit: usize) -> usize {
    let len = stream.content.len();
    if len <= limit || stream.dict.has(b"Filter") || has_params(&stream.dict) {
        return len;
    }
    match zlib_len(&stream.content, limit) {
        Some(zlib) if zlib + NAME < len => zlib,
        _ => len,
    }
}

/// The length of what [`compress`] makes of `data`, if it is at most `limit`.
fn zlib_len(mut data: &[u8], limit: usize) -> Option<usize> {
    let flags = create_comp_flags_from_zip_params(9, 1, 0);
    let mut compressor = CompressorOxide::new(flags);
    let mut out = vec![0; limit.min(1 << 16)];
    let mut len = 0;
    while len < limit {
        let room = out.len().min(limit - len);
        let (status, read, written) =
            deflate(&mut compressor, data, &mut out[..room], TDEFLFlush::Finish);
        data = &data[read..];
        len += written;
        match status {
            TDEFLStatus::Done => return Some(len),
            TDEFLStatus::Okay if read + written > 0 => {}
            _ => return None,
        }
    }
    None
}

/// Compress the content of a stream that has no filter, if it gets smaller
/// even with the filter's name.
pub(crate) fn compress(stream: &mut Stream) {
    // Parameters that are there already would count for the new filter.
    if stream.dict.has(b"Filter") || has_params(&stream.dict) {
        return;
    }
    let compressed = compress_to_vec_zlib(&stream.content, 9);
    if compressed.len() + NAME < stream.content.len() {
        stream.dict.set("Filter", "FlateDecode");
        stream.set_content(compressed);
    }
}

/// Inflate zlib data, up to one byte more than `limit`, into a buffer that has
/// `first` bytes and grows as needed. The checksum does not
/// count, and data without a proper header is taken for bare deflate data
/// after two bytes: encrypted files have such.
fn inflate(data: &[u8], limit: usize, first: usize) -> Vec<u8> {
    let header = inflate_flags::TINFL_FLAG_PARSE_ZLIB_HEADER;
    let (out, damaged) = inflate_as(data, header, limit, first);
    if damaged && out.is_empty() && data.len() > 2 {
        return inflate_as(&data[2..], 0, limit, first).0;
    }
    out
}

/// What `data` gives, and whether damage ended it. Data that is only cut off
/// is not damaged.
fn inflate_as(data: &[u8], format: u32, limit: usize, first: usize) -> (Vec<u8>, bool) {
    let flags = format
        | inflate_flags::TINFL_FLAG_HAS_MORE_INPUT
        | inflate_flags::TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF
        | inflate_flags::TINFL_FLAG_IGNORE_ADLER32;
    let most = limit.saturating_add(1);
    let mut out = vec![0; first.min(most)];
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
            b'~' => break,
            // Viewers make different things of what does not belong there.
            _ => return Err(broken("a character that is no digit")),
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

/// Bytes one row of a predictor may take while loading, where it is charged:
/// it is as long as the parameters say, however little data there is. Real rows are a few pixels
/// (cross-reference streams) up to a wide image's scanline.
const MAX_ROW: usize = 16 << 20;

/// The bytes in a row of a predictor, 0 without one; None if
/// they are more than [`MAX_ROW`].
pub(crate) fn predictor_row(params: Option<&Dictionary>) -> Option<usize> {
    match params.map(Predictor::new) {
        Some(Ok(Some(predictor))) => (predictor.row <= MAX_ROW).then_some(predictor.row),
        _ => Some(0),
    }
}

/// Whether `params` name a predictor that leaves rows of `row` bytes, as an image
/// with `colors` samples of `bits` has them. Those of PNG may divide the rows in
/// another way, and even be parts of them: that only tells which bytes the others
/// were predicted from.
pub(crate) fn predicts_rows(params: &Dictionary, row: usize, colors: usize, bits: usize) -> bool {
    // Of each row, which takes a byte each to say how it was predicted.
    const MAX_PARTS: usize = 8;
    // Viewers make different things of what cannot be.
    let is_odd = |key: &[u8]| matches!(params.get(key), Ok(Object::Integer(..1)));
    if is_odd(b"Colors") || is_odd(b"Columns") {
        return false;
    }
    match Predictor::new(params) {
        // Not all viewers know more colors.
        Ok(Some(predictor)) if predictor.png => {
            predictor.colors <= 4
                && row.is_multiple_of(predictor.row)
                && row / predictor.row <= MAX_PARTS
        }
        Ok(Some(predictor)) => {
            predictor.row == row
                && predictor.colors == colors
                && predictor.bits == bits
                && bits == 8
        }
        _ => false,
    }
}

/// How samples were predicted from those before them.
struct Predictor {
    /// As in PNG files: each row starts with a byte that says how the others
    /// were predicted. Else as in TIFF files: every sample is the difference
    /// to that of the pixel to its left.
    png: bool,
    colors: usize,
    /// Bits of a sample.
    bits: usize,
    /// Samples in a row.
    samples: usize,
    /// Bytes in a row, without the first of PNG.
    row: usize,
}

impl Predictor {
    fn new(params: &Dictionary) -> Result<Option<Self>, Error> {
        let get = |key: &[u8], default| match params.get(key) {
            Err(_) | Ok(Object::Null) => Ok(default),
            Ok(Object::Integer(number)) => Ok(*number),
            Ok(_) => Err(Error::Unknown),
        };
        let png = match get(b"Predictor", 1)? {
            1 => return Ok(None),
            2 => false,
            10..=15 => true,
            _ => return Err(Error::Unknown),
        };
        let colors = get(b"Colors", 1)?.max(1) as usize;
        let columns = get(b"Columns", 1)?.max(1) as usize;
        let bits = match get(b"BitsPerComponent", 8)? {
            bits @ (1 | 2 | 4 | 8 | 16) => bits as usize,
            _ => return Err(Error::Unknown),
        };
        let samples = colors.saturating_mul(columns);
        Ok(Some(Predictor {
            png,
            colors,
            bits,
            samples,
            row: samples.saturating_mul(bits).div_ceil(8),
        }))
    }

    fn undo(&self, data: Vec<u8>) -> Result<Vec<u8>, Error> {
        if self.png {
            self.undo_png(&data)
        } else {
            Ok(self.undo_tiff(data))
        }
    }

    fn undo_tiff(&self, mut data: Vec<u8>) -> Vec<u8> {
        let colors = self.colors;
        for row in data.chunks_mut(self.row) {
            match self.bits {
                8 => {
                    for i in colors..row.len() {
                        row[i] = row[i].wrapping_add(row[i - colors]);
                    }
                }
                16 => {
                    for i in (2 * colors..row.len().saturating_sub(1)).step_by(2) {
                        let left = i - 2 * colors;
                        let left = u16::from_be_bytes([row[left], row[left + 1]]);
                        let sample = u16::from_be_bytes([row[i], row[i + 1]]);
                        row[i..i + 2].copy_from_slice(&sample.wrapping_add(left).to_be_bytes());
                    }
                }
                bits => {
                    // Samples from the high bits of each byte down.
                    let place = |i: usize| (i * bits / 8, 8 - bits - i * bits % 8);
                    let most = (1u8 << bits) - 1;
                    for i in colors..self.samples.min(row.len() * 8 / bits) {
                        let ((from, down), (at, shift)) = (place(i - colors), place(i));
                        let left = row[from] >> down & most;
                        let sample = (row[at] >> shift).wrapping_add(left) & most;
                        row[at] = row[at] & !(most << shift) | sample << shift;
                    }
                }
            }
        }
        data
    }

    fn undo_png(&self, data: &[u8]) -> Result<Vec<u8>, Error> {
        // Bytes from a sample to the same one of the pixel to its left, or
        // to the byte before if there are several in one. Rounded up: three
        // samples of 4 bits are two bytes apart.
        let pixel = self.colors.saturating_mul(self.bits).div_ceil(8);
        let mut out: Vec<u8> = Vec::with_capacity(data.len());
        let mut first = Vec::new();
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
                None => {
                    // Not before it is known that there is such a row.
                    first.resize(self.row, 0);
                    &first[..]
                }
            };
            undo_row(kind, pixel, above, row);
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
