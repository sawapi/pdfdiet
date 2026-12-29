//! Writing a document: objects that are no streams packed into object
//! streams, and a cross-reference stream (PDF 1.5). On dictionary-heavy
//! documents the plain-text structure can be nearly half the file.
//!
//! Objects are written as they were up to version 0.6.0. There is more of
//! them in each object stream now, and the cross-reference stream, which
//! was not compressed, is.
//!
//! The time it takes does not grow with the square of the parentheses in a
//! string, nor with a document's catalogs times its objects, nor with its
//! largest object number.

use std::collections::BTreeMap;
use std::io::Write;

use crate::model::{Dictionary, Document, Object, ObjectId, Stream, StringFormat};
use miniz_oxide::deflate::compress_to_vec_zlib;

/// Objects in one object stream. A reader has to inflate all of them for one,
/// and their index fits a byte.
const PACKED: usize = 256;

/// The best zlib level, and the one for more than `LARGE` bytes, where the
/// best can take four times as long.
const LEVEL: u8 = 9;
const LEVEL_LARGE: u8 = 6;
const LARGE: usize = 1 << 20;

/// The filter type of a PNG row that holds the differences to the row above.
const PNG_UP: u8 = 2;

/// The output does not fit the four bytes an offset is written in.
#[derive(Debug, PartialEq)]
pub(crate) struct TooLarge;

/// A row of the cross-reference stream: the kind, and two fields that
/// depend on it.
type Row = (u8, u32, u16);

/// The bytes of `doc`. Existing object streams are left out: the loader has
/// taken the objects out of them.
pub(crate) fn write(doc: &Document) -> Result<Vec<u8>, TooLarge> {
    let mut out = Vec::new();
    let mut rows = BTreeMap::new();
    // What is written here needs 1.5.
    let version = match doc.version.as_str() {
        older if older < "1.5" => "1.5",
        version => version,
    };
    put(&mut out, format_args!("%PDF-{version}\n%"));
    out.extend_from_slice(&doc.binary_mark);
    out.push(b'\n');

    let encryption = match doc.trailer.get(b"Encrypt") {
        Ok(Object::Reference(id)) => Some(*id),
        _ => None,
    };
    let is_linearized = doc
        .objects
        .values()
        .any(|object| matches!(object, Object::Dictionary(dict) if dict.has(b"Linearized")));
    let mut packed = Vec::new();
    for (&id, object) in &doc.objects {
        let stays_out = match object {
            Object::Stream(stream) if stream.dict.has_type(b"ObjStm") => continue,
            // The specification does not want a mere reference in there.
            Object::Stream(_) | Object::Reference(_) => true,
            Object::Dictionary(dict) => {
                dict.has_type(b"XRef")
                    || dict.has_type(b"ObjStm")
                    || (is_linearized && dict.has_type(b"Catalog"))
            }
            _ => false,
        };
        if stays_out || id.1 != 0 || encryption == Some(id) {
            write_indirect(&mut out, id, object, &mut rows)?;
        } else {
            packed.push((id.0, object));
        }
    }

    let mut free = free_numbers(doc);
    for objects in packed.chunks(PACKED) {
        let own = free.next().ok_or(TooLarge)?;
        // A row from above for the same number and another generation gives
        // way.
        for (index, (number, _)) in objects.iter().enumerate() {
            rows.insert(*number, (2, own, index as u16));
        }
        let stream = Object::Stream(object_stream(objects));
        write_indirect(&mut out, (own, 0), &stream, &mut rows)?;
    }

    let own = free.next().ok_or(TooLarge)?;
    let start = out.len();
    rows.insert(own, (1, offset(start)?, 0));
    let stream = Object::Stream(xref_stream(doc.trailer.clone(), &rows));
    write_indirect(&mut out, (own, 0), &stream, &mut rows)?;
    put(&mut out, format_args!("\nstartxref\n{start}\n%%EOF"));
    Ok(out)
}

/// `at` as an offset in the cross-reference stream.
fn offset(at: usize) -> Result<u32, TooLarge> {
    u32::try_from(at).map_err(|_| TooLarge)
}

pub(crate) fn deflate(data: &[u8]) -> Vec<u8> {
    let level = if data.len() > LARGE {
        LEVEL_LARGE
    } else {
        LEVEL
    };
    compress_to_vec_zlib(data, level)
}

/// The lowest numbers that `doc` neither has an object for nor refers to: a
/// reference that leads nowhere must not lead to an object of ours. Readers
/// do not take numbers over some millions, so these are not counted on from
/// the largest.
fn free_numbers(doc: &Document) -> impl Iterator<Item = u32> {
    fn visit(object: &Object, taken: &mut Vec<u32>) {
        match object {
            Object::Reference((number, _)) => taken.push(*number),
            Object::Array(items) => items.iter().for_each(|item| visit(item, taken)),
            Object::Dictionary(dict) => dict.iter().for_each(|(_, value)| visit(value, taken)),
            Object::Stream(stream) => stream
                .dict
                .iter()
                .for_each(|(_, value)| visit(value, taken)),
            _ => {}
        }
    }
    let mut taken: Vec<u32> = doc.objects.keys().map(|id| id.0).collect();
    doc.trailer
        .iter()
        .for_each(|(_, value)| visit(value, &mut taken));
    doc.objects
        .values()
        .for_each(|object| visit(object, &mut taken));
    taken.sort_unstable();
    let mut taken = taken.into_iter().peekable();
    (1..=u32::MAX).filter(move |number| {
        while taken.next_if(|t| t < number).is_some() {}
        taken.next_if_eq(number).is_none()
    })
}

/// The object stream that holds `objects`, by number.
fn object_stream(objects: &[(u32, &Object)]) -> Stream {
    let mut content = Vec::new();
    let mut data = Vec::new();
    for (number, object) in objects {
        put(&mut content, format_args!("{number} {} ", data.len()));
        write_object(&mut data, object);
        data.push(b' ');
    }
    let first = content.len();
    content.append(&mut data);
    let mut dict = Dictionary::new();
    dict.set("Type", "ObjStm");
    dict.set("N", objects.len() as i64);
    dict.set("First", first as i64);
    let mut stream = Stream::new(dict, deflate(&content));
    stream.dict.set("Filter", "FlateDecode");
    stream
}

/// The cross-reference stream with these `rows`, its own included. Its
/// dictionary is the `trailer` too.
fn xref_stream(mut trailer: Dictionary, rows: &BTreeMap<u32, Row>) -> Stream {
    // Bytes for the second and the third field. Every row has a third, though
    // it could be left out if all are zero: readers may not expect that.
    let fields = rows.range(1..).map(|(_, row)| row);
    let (second, third) = fields.fold((0, 0), |(a, b), row| (a.max(row.1), b.max(row.2)));
    let second = (4 - second.leading_zeros() as usize / 8).max(1);
    let third = if third > 0xff { 2 } else { 1 };
    let width = 1 + second + third;

    let mut content = Vec::with_capacity(rows.len() * width);
    // Pairs of the first number of a run and how many it has.
    let mut index: Vec<(u32, i64)> = Vec::new();
    // Number 0 is never in use.
    for (&number, &(kind, field, last_field)) in rows.range(1..) {
        match index.last_mut() {
            Some((first, count)) if i64::from(*first) + *count == i64::from(number) => *count += 1,
            _ => index.push((number, 1)),
        }
        content.push(kind);
        content.extend_from_slice(&field.to_be_bytes()[4 - second..]);
        content.extend_from_slice(&last_field.to_be_bytes()[2 - third..]);
    }
    trailer.set("Type", "XRef");
    let last = rows.last_key_value().map_or(0, |(number, _)| *number);
    trailer.set("Size", i64::from(last) + 1);
    trailer.set(
        "W",
        vec![1.into(), (second as i64).into(), (third as i64).into()],
    );
    let index = index
        .into_iter()
        .flat_map(|(first, count)| [i64::from(first).into(), count.into()]);
    trailer.set("Index", index.collect::<Vec<Object>>());
    // Of the stream the trailer was read from. Some viewers read the short
    // keys too, and before the others.
    for key in [&b"Filter"[..], b"F", b"DecodeParms", b"DP"] {
        trailer.remove(key);
    }

    // Rows that differ little from the one before compress far better as
    // the differences.
    let mut differences = Vec::with_capacity(content.len() + rows.len());
    let mut before = &vec![0; width][..];
    for row in content.chunks_exact(width) {
        differences.push(PNG_UP);
        differences.extend(row.iter().zip(before).map(|(a, b)| a.wrapping_sub(*b)));
        before = row;
    }
    let deflated = deflate(&differences);
    drop(differences);

    // What a few rows save is less than the entries take. The dictionary can
    // be large, so there is one only.
    let mut stream = Stream::new(trailer, content);
    let plain_size = size(&stream);
    let mut parms = Dictionary::new();
    parms.set("Predictor", 12);
    parms.set("Columns", width as i64);
    stream.dict.set("Filter", "FlateDecode");
    stream.dict.set("DecodeParms", parms);
    let content = std::mem::take(&mut stream.content);
    stream.set_content(deflated);
    if size(&stream) >= plain_size {
        stream.dict.remove(b"DecodeParms");
        stream.dict.remove(b"Filter");
        stream.set_content(content);
    }
    stream
}

/// The bytes `stream` takes, but for what is the same for all.
fn size(stream: &Stream) -> usize {
    let mut dict = Vec::new();
    write_dictionary(&mut dict, &stream.dict);
    dict.len() + stream.content.len()
}

fn put(out: &mut Vec<u8>, text: std::fmt::Arguments) {
    out.write_fmt(text).expect("memory takes any write");
}

/// Write an object with its number, and note where it is.
fn write_indirect(
    out: &mut Vec<u8>,
    (number, generation): ObjectId,
    object: &Object,
    rows: &mut BTreeMap<u32, Row>,
) -> Result<(), TooLarge> {
    rows.insert(number, (1, offset(out.len())?, generation));
    put(out, format_args!("{number} {generation} obj\n"));
    if needs_space_before(object) {
        out.push(b' ');
    }
    write_object(out, object);
    if needs_space_before(object) || matches!(object, Object::Name(_) | Object::Stream(_)) {
        out.push(b' ');
    }
    out.extend_from_slice(b"\nendobj\n");
    Ok(())
}

/// Whether `object` would run into a name or number before it.
fn needs_space_before(object: &Object) -> bool {
    matches!(
        object,
        Object::Null
            | Object::Boolean(_)
            | Object::Integer(_)
            | Object::Real(_)
            | Object::Reference(_)
    )
}

/// Write a real with few digits if that is close enough: many programs write
/// 0.10000000149011612 for 0.1. Coordinates of maps need the others.
fn write_real(out: &mut Vec<u8>, value: f64) {
    // One too large was read as infinite.
    let value = value.clamp(f32::MIN.into(), f32::MAX.into());
    let start = out.len();
    put(out, format_args!("{}", value as f32));
    let short = std::str::from_utf8(&out[start..]).ok();
    let short = short.and_then(|text| text.parse::<f64>().ok());
    if short.is_none_or(|short| (short - value).abs() > 1e-8) {
        out.truncate(start);
        // Ten decimals are enough. A large number has hardly more.
        let value = match value.abs() < 1e5 {
            true => (value * 1e10).round() / 1e10,
            false => value,
        };
        put(out, format_args!("{value}"));
    }
}

fn write_object(out: &mut Vec<u8>, object: &Object) {
    match object {
        Object::Null => out.extend_from_slice(b"null"),
        Object::Boolean(value) => put(out, format_args!("{value}")),
        Object::Integer(value) => put(out, format_args!("{value}")),
        Object::Real(value) => write_real(out, *value),
        Object::Name(name) => write_name(out, name),
        Object::String(text, StringFormat::Literal) => write_literal(out, text),
        Object::String(text, StringFormat::Hexadecimal) => {
            out.push(b'<');
            for byte in text {
                put(out, format_args!("{byte:02X}"));
            }
            out.push(b'>');
        }
        Object::Array(items) => {
            out.push(b'[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 && needs_space_before(item) {
                    out.push(b' ');
                }
                write_object(out, item);
            }
            out.push(b']');
        }
        Object::Dictionary(dict) => write_dictionary(out, dict),
        Object::Stream(stream) => {
            write_dictionary(out, &stream.dict);
            out.extend_from_slice(b"stream\n");
            out.extend_from_slice(&stream.content);
            out.extend_from_slice(b"\nendstream");
        }
        Object::Reference((number, generation)) => {
            put(out, format_args!("{number} {generation} R"));
        }
    }
}

fn write_dictionary(out: &mut Vec<u8>, dict: &Dictionary) {
    out.extend_from_slice(b"<<");
    for (key, value) in dict.iter() {
        write_name(out, key);
        if needs_space_before(value) {
            out.push(b' ');
        }
        write_object(out, value);
    }
    out.extend_from_slice(b">>");
}

fn write_name(out: &mut Vec<u8>, name: &[u8]) {
    out.push(b'/');
    for &byte in name {
        if byte.is_ascii_graphic() && !b"()<>[]{}/%#".contains(&byte) {
            out.push(byte);
        } else {
            put(out, format_args!("#{byte:02X}"));
        }
    }
}

/// Write a string in parentheses. Those in it need a backslash only if they
/// have no partner. So does a carriage return: a bare one reads as a line
/// feed.
fn write_literal(out: &mut Vec<u8>, text: &[u8]) {
    let mut open = Vec::new();
    let mut escaped = Vec::new();
    for (at, byte) in text.iter().enumerate() {
        match byte {
            b'(' => open.push(at),
            b')' if open.pop().is_some() => {}
            b')' | b'\\' | b'\r' => escaped.push(at),
            _ => {}
        }
    }
    escaped.append(&mut open);
    escaped.sort_unstable();
    out.push(b'(');
    let mut done = 0;
    for at in escaped {
        out.extend_from_slice(&text[done..at]);
        out.push(b'\\');
        out.push(if text[at] == b'\r' { b'r' } else { text[at] });
        done = at + 1;
    }
    out.extend_from_slice(&text[done..]);
    out.push(b')');
}

#[cfg(test)]
mod tests;
