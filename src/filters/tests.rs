use super::*;
use crate::model::tests::reworded;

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
            let theirs = lopdf::Stream::from(&stream).decompressed_content().unwrap();
            let wrong = kinds.contains(&3) && columns > 1;
            assert_eq!(theirs != rows.concat(), wrong, "{kinds:?}");
        }
    }
}

#[test]
fn everything_else_is_decoded_as_before() {
    let as_before = |stream: &Stream, limit| {
        let ours = decode(stream, limit).map_err(|e| e.to_string());
        let theirs = lopdf::Stream::from(stream).decompressed_content_with_limit(limit);
        assert_eq!(ours, theirs.map_err(reworded));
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
                Object::Array(vec!["FlateDecode".into(), "DCTDecode".into()]),
                "DCTDecode".into(),
                "ASCII85Decode".into(),
            ] {
                stream.dict.set("Filter", filter);
                let _ = as_before(&stream, 1000);
            }
            stream.dict.remove(b"Filter");
            let _ = as_before(&stream, 1000);
        }
    }
}

/// LZW as the PDF specification describes it, a clear code first.
fn lzw(data: &[u8], early: usize) -> Vec<u8> {
    lzw_with(data, early, true)
}

/// The same, but if not `clears`, a full table stays in use to the end.
fn lzw_with(data: &[u8], early: usize, clears: bool) -> Vec<u8> {
    use std::collections::HashMap;
    let start =
        || -> HashMap<Vec<u8>, usize> { (0..=255u8).map(|b| (vec![b], b.into())).collect() };
    let mut bits: Vec<bool> = Vec::new();
    let mut put = |code: usize, width: usize| {
        bits.extend((0..width).rev().map(|bit| code >> bit & 1 == 1));
    };
    let (mut table, mut next, mut width) = (start(), 258, 9);
    let mut run: Vec<u8> = Vec::new();
    put(256, 9);
    for &byte in data {
        let mut longer = run.clone();
        longer.push(byte);
        if table.contains_key(&longer) {
            run = longer;
            continue;
        }
        put(table[&run], width);
        if next < 4096 {
            table.insert(longer, next);
            next += 1;
        }
        if next + early > 1 << width && width < 12 {
            width += 1;
        }
        if clears && next == 4095 {
            put(256, width);
            (table, next, width) = (start(), 258, 9);
        }
        run = vec![byte];
    }
    if !run.is_empty() {
        put(table[&run], width);
        next += 1;
        if next + early > 1 << width && width < 12 {
            width += 1;
        }
    }
    put(257, width);
    bits.chunks(8)
        .map(|byte| (0..8).fold(0, |all, i| all << 1 | u8::from(byte.get(i) == Some(&true))))
        .collect()
}

fn to_ascii85(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for group in data.chunks(4) {
        let mut bytes = [0; 4];
        bytes[..group.len()].copy_from_slice(group);
        let value = u32::from_be_bytes(bytes);
        if value == 0 && group.len() == 4 {
            out.push(b'z');
            continue;
        }
        let digits = [4, 3, 2, 1, 0].map(|power| (value / 85u32.pow(power) % 85) as u8 + b'!');
        out.extend(&digits[..group.len() + 1]);
    }
    out.extend(b"~>");
    out
}

/// Data of many lengths: noise, runs, and something between.
fn samples() -> Vec<Vec<u8>> {
    let mut seed = 5;
    let mut samples = Vec::new();
    for len in [0, 1, 2, 3, 4, 5, 9, 100, 255, 256, 700, 5000, 40_000] {
        samples.push((0..len).map(|_| noise(&mut seed)).collect());
        samples.push(vec![0; len]);
        samples.push(vec![255; len]);
        samples.push((0..len).map(|_| noise(&mut seed) % 3).collect());
        samples.push((0..len).map(|i| (i / 7 % 40) as u8).collect());
    }
    samples
}

fn filtered(filter: &str, content: Vec<u8>) -> Stream {
    let mut stream = Stream::new(Dictionary::new(), content);
    stream.dict.set("Filter", filter);
    stream
}

#[test]
fn data_made_as_the_specification_says_is_decoded() {
    // Its own example of LZW.
    let example = [45, 45, 45, 45, 45, 65, 45, 45, 45, 66];
    let coded = [0x80, 0x0b, 0x60, 0x50, 0x22, 0x0c, 0x0c, 0x85, 0x01];
    assert_eq!(lzw(&example, 1), coded);
    assert_eq!(unlzw(&coded, true, 100), example);
    assert_eq!(ascii85(b"9jqo^BlbD-~>", 100).unwrap(), b"Man is d");

    for data in samples() {
        let len = data.len();
        let mut stream = filtered("LZWDecode", lzw(&data, 1));
        assert_eq!(decode(&stream, len).unwrap(), data);
        assert!(len == 0 || decode(&stream, len - 1).is_err());
        let mut params = Dictionary::new();
        params.set("EarlyChange", 0);
        stream.dict.set("DecodeParms", params);
        stream.content = lzw(&data, 0);
        assert_eq!(decode(&stream, len).unwrap(), data);

        let stream = filtered("ASCII85Decode", to_ascii85(&data));
        assert_eq!(decode(&stream, len).unwrap(), data);
        assert!(len == 0 || decode(&stream, len - 1).is_err());

        for level in [0, 1, 6, 9] {
            let zlib = compress_to_vec_zlib(&data, level);
            assert_eq!(
                decode(&filtered("FlateDecode", zlib.clone()), len).unwrap(),
                data
            );
            assert!(len == 0 || decode(&filtered("FlateDecode", zlib.clone()), len - 1).is_err());
            // A checksum that is wrong or missing, and no header.
            let bare = &zlib[2..zlib.len() - 4];
            for (head, tail) in [
                (&zlib[..2], &[1, 2, 3, 4][..]),
                (&zlib[..2], &[]),
                (&[0; 2], &[]),
            ] {
                let content = [head, bare, tail].concat();
                assert_eq!(
                    decode(&filtered("FlateDecode", content), len).unwrap(),
                    data
                );
            }
        }

        let mut both = filtered("", to_ascii85(&lzw(&data, 1)));
        both.dict
            .set("Filter", vec!["ASCII85Decode".into(), "LZWDecode".into()]);
        assert_eq!(decode(&both, usize::MAX).unwrap(), data);
    }
}

#[test]
fn damaged_data_is_decoded_as_before() {
    let mut seed = 11;
    let (mut same, mut more) = (0, 0);
    let samples: Vec<_> = samples()
        .into_iter()
        .filter(|data| data.len() < 6000)
        .collect();
    for round in 0..60 {
        for data in &samples {
            let early = i64::from(round % 2);
            for filter in ["FlateDecode", "LZWDecode", "ASCII85Decode"] {
                let mut content = match filter {
                    "FlateDecode" => compress_to_vec_zlib(data, round as u8 % 10),
                    "LZWDecode" => lzw(data, early as usize),
                    _ => to_ascii85(data),
                };
                match round % 5 {
                    0 => content.truncate(noise(&mut seed) as usize * content.len() / 256),
                    1 => content.iter_mut().for_each(|byte| *byte = noise(&mut seed)),
                    // As text, so that ASCII85 has some groups.
                    2 => content
                        .iter_mut()
                        .for_each(|byte| *byte = b' ' + noise(&mut seed) % 91),
                    _ => {
                        for _ in 0..round % 4 {
                            let at =
                                usize::from(noise(&mut seed)) << 8 | usize::from(noise(&mut seed));
                            let at = at % content.len();
                            content[at] ^= 1 << (noise(&mut seed) % 8);
                        }
                    }
                }
                let mut stream = filtered(filter, content);
                let mut params = Dictionary::new();
                params.set("EarlyChange", early);
                stream.dict.set("DecodeParms", params);
                let limit = if round % 7 == 0 {
                    data.len() / 2
                } else {
                    1 << 20
                };
                let ours = decode(&stream, limit).map_err(|e| e.to_string());
                // The library adds without a look at overflow.
                if ours.as_ref().is_err_and(|e| e.contains("overflow")) {
                    continue;
                }
                let theirs = lopdf::Stream::from(&stream).decompressed_content_with_limit(limit);
                let theirs = theirs.map_err(reworded);
                if ours == theirs {
                    same += 1;
                    continue;
                }
                // The library drops some of what comes before the damage. In
                // Flate it also goes on where data refers to what is before
                // its beginning, as if that were zeros.
                more += 1;
                let Ok(theirs) = theirs else {
                    assert!(filter == "FlateDecode" && ours.is_ok());
                    continue;
                };
                let ours = ours.unwrap_or_default();
                let goes_on = filter == "FlateDecode" && theirs.starts_with(&ours);
                assert!(ours.starts_with(&theirs) || goes_on, "{filter} {round}");
            }
        }
    }
    assert!(same > 5000 && more > 50, "{same} {more}");
}

#[test]
fn digits_beyond_four_bytes_are_an_error() {
    assert_eq!(ascii85(b"s8W-!~>", 9).unwrap(), [255; 4]);
    for over in ["s8W-\"~>", "s8W.!~>", "t!!!!~>", "uuuuu~>", "uu~>"] {
        assert!(ascii85(over.as_bytes(), 9).is_err(), "{over}");
    }
}

#[test]
fn streams_are_compressed_as_before() {
    for data in samples() {
        let mut ours = Stream::new(Dictionary::new(), data.clone());
        let mut theirs = lopdf::Stream::from(&ours);
        compress(&mut ours);
        theirs.compress().unwrap();
        let theirs = Stream::from(theirs);
        assert_eq!((&ours.dict, &ours.content), (&theirs.dict, &theirs.content));
        assert_eq!(decode(&ours, data.len()).unwrap(), data);
        let mut kept = filtered("DCTDecode", data.clone());
        compress(&mut kept);
        assert_eq!(kept.content, data);
    }
}

#[test]
fn a_full_lzw_table_stays_in_use() {
    let mut seed = 3;
    let data: Vec<u8> = (0..60_000).map(|_| noise(&mut seed) % 5).collect();
    for early in [0, 1] {
        let coded = lzw_with(&data, early, false);
        assert_eq!(unlzw(&coded, early == 1, data.len()), data, "{early}");
    }
}

#[test]
fn content_without_known_filters_stays() {
    let mut stream = Stream::new(Dictionary::new(), vec![7; 20]);
    // None, and one that is not made of names.
    for _ in 0..2 {
        assert_eq!(decode(&stream, 20).unwrap(), [7; 20]);
        assert!(decode(&stream, 19).is_err());
        let mixed = vec!["FlateDecode".into(), 1.into()];
        stream.dict.set("Filter", Object::Array(mixed));
    }
}

#[test]
fn only_streams_that_allow_it_are_compressed_at_the_end() {
    let mut doc = crate::model::Document::with_version("1.5");
    let mut stream = Stream::new(Dictionary::new(), vec![b' '; 5000]);
    let free = doc.add_object(stream.clone());
    stream.allows_compression = false;
    let kept = doc.add_object(stream);
    crate::compress_streams(&mut doc);
    let filtered = |id| {
        doc.get_object(id)
            .unwrap()
            .as_stream()
            .unwrap()
            .dict
            .has(b"Filter")
    };
    assert!(filtered(free) && !filtered(kept));
}
