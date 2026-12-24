//! Undoing PNG predictors.
//!
//! lopdf undoes them too, but takes the Average filter for the left byte
//! plus half the one above, not half their sum: everything after such a row
//! comes out wrong. So it only decodes the filters here.

use std::io::{Error as IoError, ErrorKind};

use lopdf::{Dictionary, Object, Stream};

/// The content of `stream` with its filters undone, refusing more than
/// `limit` bytes from any of them. The caller has checked that the rows of a
/// predictor are not too large.
pub(crate) fn decode(stream: &Stream, limit: usize) -> lopdf::Result<Vec<u8>> {
    let png = stream.dict.get(b"DecodeParms").and_then(Object::as_dict);
    let png = png
        .ok()
        .and_then(|params| Some((params, Png::new(params)?)));
    let (Some((params, png)), Ok(filters)) = (png, stream.filters()) else {
        return stream.decompressed_content_with_limit(limit);
    };
    if filters.is_empty() {
        return stream.decompressed_content_with_limit(limit);
    }
    let mut params = params.clone();
    params.remove(b"Predictor");
    let mut layer = Stream::new(Dictionary::new(), stream.content.clone());
    layer.dict.set("DecodeParms", params);
    for filter in filters {
        layer.dict.set("Filter", Object::Name(filter.to_vec()));
        layer.content = layer.decompressed_content_with_limit(limit)?;
        // The same parameters count for every filter that takes any.
        if matches!(filter, b"FlateDecode" | b"LZWDecode") {
            layer.content = png.undo(&layer.content)?;
        }
    }
    Ok(layer.content)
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

    fn undo(&self, data: &[u8]) -> lopdf::Result<Vec<u8>> {
        let mut out: Vec<u8> = Vec::with_capacity(data.len());
        let first = vec![0; if data.is_empty() { 0 } else { self.row }];
        let mut rest = data;
        while let Some((&kind, after)) = rest.split_first() {
            if kind > 4 {
                let message = format!("invalid PNG filter type ({kind})");
                return Err(IoError::new(ErrorKind::InvalidData, message).into());
            }
            if after.len() < self.row {
                let message = "failed to fill whole buffer";
                return Err(IoError::new(ErrorKind::UnexpectedEof, message).into());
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
mod tests {
    use super::*;

    /// `rows` as a stream whose rows are predicted as `kinds` say in turn.
    fn encoded(rows: &[Vec<u8>], pixel: usize, kinds: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut above = vec![0; rows[0].len()];
        for (row, &kind) in rows.iter().zip(kinds.iter().cycle()) {
            out.push(kind);
            for i in 0..row.len() {
                let (a, b) = (row[i], above[i]);
                let (left, corner) = if i < pixel {
                    (0, 0)
                } else {
                    (row[i - pixel], above[i - pixel])
                };
                // As the PNG specification has it.
                let predicted = match kind {
                    0 => 0,
                    1 => left,
                    2 => b,
                    3 => ((u16::from(left) + u16::from(b)) / 2) as u8,
                    _ => {
                        let (l, u, c) = (i32::from(left), i32::from(b), i32::from(corner));
                        let p = l + u - c;
                        let (pl, pu, pc) = ((p - l).abs(), (p - u).abs(), (p - c).abs());
                        if pl <= pu && pl <= pc {
                            left
                        } else if pu <= pc {
                            b
                        } else {
                            corner
                        }
                    }
                };
                out.push(a.wrapping_sub(predicted));
            }
            above.clone_from(row);
        }
        out
    }

    fn noise(seed: &mut u32) -> u8 {
        *seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (*seed >> 24) as u8
    }

    fn stream(content: Vec<u8>, columns: i64, colors: i64, bits: i64, predictor: i64) -> Stream {
        let mut params = Dictionary::new();
        params.set("Predictor", predictor);
        params.set("Columns", columns);
        params.set("Colors", colors);
        params.set("BitsPerComponent", bits);
        let mut stream = Stream::new(Dictionary::new(), content);
        stream.content = miniz_oxide::deflate::compress_to_vec_zlib(&stream.content, 6);
        stream.dict.set("Filter", "FlateDecode");
        stream.dict.set("DecodeParms", params);
        stream
    }

    #[test]
    fn every_kind_of_row_is_undone() {
        let mut seed = 1;
        for (columns, colors, bits) in [(1, 1, 8), (7, 1, 8), (5, 3, 8), (4, 4, 8), (3, 3, 16)] {
            let pixel = colors * bits / 8;
            let rows: Vec<Vec<u8>> = (0..40)
                .map(|_| (0..columns * pixel).map(|_| noise(&mut seed)).collect())
                .collect();
            for kinds in [
                &[0][..],
                &[1],
                &[2],
                &[3],
                &[4],
                &[4, 3, 2, 1, 0],
                &[3, 4, 3, 1],
            ] {
                let data = encoded(&rows, pixel, kinds);
                let stream = stream(data, columns as i64, colors as i64, bits as i64, 15);
                assert_eq!(
                    decode(&stream, 1 << 20).unwrap(),
                    rows.concat(),
                    "{kinds:?}"
                );
                // The library gets all right but Average with a pixel to the left.
                let theirs = stream.decompressed_content().unwrap();
                let wrong = kinds.contains(&3) && columns > 1;
                assert_eq!(theirs != rows.concat(), wrong, "{kinds:?}");
            }
        }
    }

    #[test]
    fn everything_else_is_decoded_as_before() {
        let as_before = |stream: &Stream, limit| {
            let ours = decode(stream, limit).map_err(|e| e.to_string());
            let theirs = stream.decompressed_content_with_limit(limit);
            assert_eq!(ours, theirs.map_err(|e| e.to_string()));
            ours
        };
        let mut seed = 7;
        // No row of Average, one of no known kind, and one that is cut off.
        for (kinds, cut) in [
            ([0, 1, 2, 4], 0),
            ([2, 2, 5, 2], 0),
            ([2, 2, 2, 2], 1),
            ([1, 0, 1, 0], 11),
        ] {
            let data: Vec<u8> = (0..8 * 11)
                .map(|i| {
                    if i % 11 == 0 {
                        kinds[i / 11 % 4]
                    } else {
                        noise(&mut seed)
                    }
                })
                .collect();
            let data = data[..data.len() - cut].to_vec();
            for predictor in [1, 2, 9, 10, 15, 16] {
                let mut stream = stream(data.clone(), 10, 1, 1, predictor);
                for limit in [10, 87, 88, 1000] {
                    let _ = as_before(&stream, limit);
                }
                for filter in [
                    Object::Null,
                    Object::Array(vec![]),
                    Object::Array(vec!["FlateDecode".into(), "ASCII85Decode".into()]),
                    Object::Array(vec!["FlateDecode".into(), "FlateDecode".into()]),
                    Object::Array(vec!["FlateDecode".into(), "DCTDecode".into()]),
                    "DCTDecode".into(),
                    "ASCII85Decode".into(),
                    "LZWDecode".into(),
                ] {
                    stream.dict.set("Filter", filter);
                    let _ = as_before(&stream, 1000);
                }
                stream.dict.remove(b"Filter");
                let _ = as_before(&stream, 1000);
            }
        }
    }
}
