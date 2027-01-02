use super::*;
use crate::model::dictionary;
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
        if !ours.as_ref().is_err_and(|e| e.contains("no digit")) {
            assert_eq!(ours, theirs.map_err(reworded));
        }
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
        for predictor in [1, 10, 15] {
            let mut stream = stream(data.clone(), 10, 1, 8, predictor);
            for limit in [10, 87, 88, 1000] {
                let _ = as_before(&stream, limit);
            }
            // Parameters that are none of a list do not count for one.
            stream.dict.remove(b"DecodeParms");
            for filter in [
                Object::Null,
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
                // It also ends ASCII85 data at what does not belong there.
                let is_new = |e: &String| e.contains("overflow") || e.contains("no digit");
                if ours.as_ref().is_err_and(is_new) {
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
    for none in [Object::Null, Object::Array(vec![])] {
        assert_eq!(decode(&stream, 20).unwrap(), [7; 20]);
        assert!(decode(&stream, 19).is_err());
        stream.dict.set("Filter", none);
    }
    assert_eq!(decode(&stream, 20).unwrap(), [7; 20]);
    // Data that is not known how to read is not taken for what it stands for.
    let mixed = Object::Array(vec!["FlateDecode".into(), 1.into()]);
    for unknown in [mixed, 1.into(), "Crypt".into(), Object::Reference((9, 0))] {
        stream.dict.set("Filter", unknown);
        assert!(matches!(decode(&stream, 20), Err(Error::Unknown)));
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

/// `rows` with every sample as the difference to that of the pixel before.
fn differences(rows: &[Vec<u32>], colors: usize, bits: usize) -> Vec<u8> {
    let mut out = Vec::new();
    for row in rows {
        let mut line = vec![0u8; (row.len() * bits).div_ceil(8)];
        for (i, sample) in row.iter().enumerate() {
            let left = i.checked_sub(colors).map_or(0, |left| row[left]);
            let difference = sample.wrapping_sub(left);
            for bit in 0..bits {
                let is_set = difference >> (bits - 1 - bit) & 1;
                let at = i * bits + bit;
                line[at / 8] |= (is_set as u8) << (7 - at % 8);
            }
        }
        out.extend(line);
    }
    out
}

#[test]
fn differences_between_pixels_are_undone() {
    let mut seed = 5;
    for (columns, colors, bits) in [
        (9, 1, 8),
        (5, 3, 8),
        (5, 3, 16),
        (3, 1, 16),
        (13, 1, 1),
        (7, 3, 1),
        (5, 3, 2),
        (7, 1, 4),
        (3, 4, 4),
    ] {
        let mut sample = || {
            let wide = u32::from(noise(&mut seed)) << 8 | u32::from(noise(&mut seed));
            wide >> (16 - bits)
        };
        let rows: Vec<Vec<u32>> = (0..12)
            .map(|_| (0..columns * colors).map(|_| sample()).collect())
            .collect();
        // What it is without the predictor, packed the same way.
        let plain = differences(&rows, usize::MAX, bits);
        let data = differences(&rows, colors, bits);
        assert_ne!(data, plain);
        let stream = stream(data, columns as i64, colors as i64, bits as i64, 2);
        assert_eq!(decode(&stream, 1 << 20).unwrap(), plain, "{colors} {bits}");
    }
}

#[test]
fn png_rows_of_small_samples_are_whole_bytes() {
    // 10 samples of 1 bit are 2 bytes, 3 of 4 bits too.
    for (columns, colors, bits, pixel) in [(10, 1, 1, 1), (3, 1, 4, 1), (1, 3, 4, 2), (3, 2, 2, 1)]
    {
        let rows: Vec<Vec<u8>> = (0..20).map(|i| vec![i, 200 - i * 3]).collect();
        // Pixels of 12 bits are two bytes apart, as macOS and pdf.js have it.
        let data = encoded(&rows, pixel, &[4, 3, 2, 1, 0]);
        let stream = stream(data, columns, colors, bits, 12);
        assert_eq!(decode(&stream, 1 << 20).unwrap(), rows.concat());
    }
    // None but these.
    assert!(decode(&stream(vec![0; 9], 1, 1, 3, 12), 99).is_err());
    assert!(decode(&stream(vec![0; 9], 1, 1, 8, 5), 99).is_err());
}

fn params(predictor: i64, columns: i64) -> Object {
    let mut params = Dictionary::new();
    params.set("Predictor", predictor);
    params.set("Columns", columns);
    params.into()
}

#[test]
fn parameters_belong_to_the_filter_in_their_place() {
    let rows = [vec![1, 2, 3], vec![4, 5, 6]];
    let coded = compress_to_vec_zlib(&encoded(&rows, 1, &[2]), 6);
    let list = |items: &[&Object]| Object::Array(items.iter().map(|&o| o.clone()).collect());
    let flate = || Object::from("FlateDecode");
    let read = |content: &[u8], filter: Object, params: Object| {
        let mut stream = Stream::new(Dictionary::new(), content.to_vec());
        stream.dict.set("Filter", filter);
        stream.dict.set("DecodeParms", params);
        decode(&stream, 1 << 10).ok()
    };
    let good = Some(rows.concat());
    let one = params(12, 3);
    assert_eq!(read(&coded, flate(), one.clone()), good);
    assert_eq!(read(&coded, list(&[&flate()]), list(&[&one])), good);
    let text = to_ascii85(&coded);
    let two = list(&[&Object::from("ASCII85Decode"), &flate()]);
    let second = list(&[&Object::Null, &one]);
    assert_eq!(read(&text, two.clone(), second), good);
    // Those of the first are not for the second.
    let plain = to_ascii85(&compress_to_vec_zlib(b"text", 6));
    let first = list(&[&one]);
    assert_eq!(read(&plain, two.clone(), first).unwrap(), b"text");
    // Viewers pass over these, but they may be meant.
    assert_eq!(read(&coded, list(&[&flate()]), one.clone()), None);
    assert_eq!(read(&coded, flate(), list(&[&one])), None);
    assert_eq!(read(&text, two.clone(), one), None);
    let mut late = Dictionary::new();
    late.set("EarlyChange", 0);
    assert_eq!(
        read(&coded, flate(), Object::Array(vec![late.into()])),
        None
    );
    // Unless they change nothing.
    assert!(read(&coded, list(&[&flate()]), params(1, 3)).is_some());
    assert!(read(&coded, flate(), list(&[&params(1, 3)])).is_some());
    assert!(read(&text, two, params(1, 9)).is_some());
}

#[test]
fn ascii85_data_with_anything_else_in_it_is_an_error() {
    let good = to_ascii85(b"some text");
    assert_eq!(ascii85(&good, 99).unwrap(), b"some text");
    for junk in [0, b'v', b'{', 0x80] {
        let mut bad = good.clone();
        bad.insert(3, junk);
        assert!(ascii85(&bad, 99).is_err(), "{junk}");
    }
}

#[test]
fn filters_are_written_the_usual_way() {
    let mut doc = Document::with_version("1.7");
    let name = doc.add_object(Object::from("FlateDecode"));
    let twelve = doc.add_object(Object::Integer(12));
    let globals = doc.add_object(Object::Stream(Stream::new(Dictionary::new(), vec![1])));
    let entries = |entries: &[(&str, Object)]| {
        let mut dict = Dictionary::new();
        entries
            .iter()
            .for_each(|(key, value)| dict.set(*key, value.clone()));
        dict
    };
    let indirect = Object::from(entries(&[
        ("Predictor", Object::Reference(twelve)),
        ("Columns", Object::Real(7.0)),
    ]));
    let direct = params(12, 7);
    let indirect_id = doc.add_object(indirect.clone());
    let list = |items: &[&Object]| Object::Array(items.iter().map(|&o| o.clone()).collect());
    let flate = || Object::from("FlateDecode");
    let reference = Object::Reference;
    let jbig2 = Object::from(entries(&[("JBIG2Globals", reference(globals))]));
    let nothing = reference((99, 0));
    // /Filter and /DecodeParms before and after, null for none.
    let null = || Object::Null;
    let cases = [
        (flate(), null(), flate(), null()),
        (reference(name), null(), flate(), null()),
        (
            list(&[&reference(name)]),
            list(&[&reference(indirect_id)]),
            list(&[&flate()]),
            list(&[&direct]),
        ),
        (flate(), indirect, flate(), direct.clone()),
        (flate(), reference(indirect_id), flate(), direct.clone()),
        ("Fl".into(), null(), flate(), null()),
        (
            list(&[&Object::from("A85"), &Object::from("LZW")]),
            null(),
            list(&[&Object::from("ASCII85Decode"), &Object::from("LZWDecode")]),
            null(),
        ),
        // No filter has no parameters.
        (null(), direct.clone(), null(), null()),
        (Object::Array(vec![]), direct.clone(), null(), null()),
        (nothing.clone(), direct.clone(), null(), null()),
        (flate(), list(&[&null(), &null()]), flate(), null()),
        (flate(), nothing, flate(), null()),
        // What must stay a reference does.
        (
            "JBIG2Decode".into(),
            jbig2.clone(),
            "JBIG2Decode".into(),
            jbig2,
        ),
        // No filter at all, and too many.
        (1.into(), null(), 1.into(), null()),
        (
            Object::Array(vec!["Fl".into(); 65]),
            null(),
            Object::Array(vec!["Fl".into(); 65]),
            null(),
        ),
    ];
    let ids: Vec<_> = cases
        .iter()
        .map(|(filter, params, ..)| {
            let dict = entries(&[("Filter", filter.clone()), ("DecodeParms", params.clone())]);
            doc.add_object(Object::Stream(Stream::new(dict, vec![0])))
        })
        .collect();
    let short = entries(&[("Filter", flate()), ("DP", direct.clone())]);
    let short = doc.add_object(Object::Stream(Stream::new(short, vec![0])));
    let both = entries(&[
        ("Filter", flate()),
        ("DecodeParms", direct.clone()),
        ("DP", direct.clone()),
    ]);
    let both = doc.add_object(Object::Stream(Stream::new(both, vec![0])));
    // One with more than such an entry has.
    let odd = Object::from(entries(&[("Predictor", Object::Array(vec![]))]));
    let odd_id = doc.add_object(odd);
    let dict = entries(&[("Filter", flate()), ("DecodeParms", reference(odd_id))]);
    let odd = doc.add_object(Object::Stream(Stream::new(dict, vec![0])));
    normalize(&mut doc);
    let read = |id| {
        let dict = &doc.get_object(id).unwrap().as_stream().unwrap().dict;
        assert!(!dict.has(b"DP"));
        [&b"Filter"[..], b"DecodeParms"].map(|key| dict.get(key).cloned().unwrap_or(Object::Null))
    };
    for (id, (filter, params, new_filter, new_params)) in ids.into_iter().zip(cases) {
        assert_eq!(read(id), [new_filter, new_params], "{filter:?} {params:?}");
    }
    assert_eq!(read(short), [flate(), direct.clone()]);
    assert_eq!(read(both), [flate(), direct]);
    assert_eq!(read(odd), [flate(), reference(odd_id)]);
}

#[test]
fn only_so_many_entries_are_written_out() {
    let mut doc = Document::with_version("1.7");
    let params = doc.add_object(params(12, 7));
    let list = doc.add_object(Object::Array(vec![Object::Reference(params); 64]));
    let mut dict = Dictionary::new();
    dict.set("Filter", "FlateDecode");
    dict.set("DecodeParms", Object::Reference(list));
    let count = MAX_ALL_ENTRIES / (1 + 64 * 3) + 9;
    for _ in 0..count {
        doc.add_object(Object::Stream(Stream::new(dict.clone(), vec![0])));
    }
    normalize(&mut doc);
    let streams = doc.objects.values().filter_map(|o| o.as_stream().ok());
    let left = streams.filter(|s| matches!(s.dict.get(b"DecodeParms"), Ok(Object::Reference(_))));
    assert_eq!(left.count(), 9);
}

#[test]
fn every_filter_is_charged_for_what_it_gives() {
    let inner = compress_to_vec_zlib(&[0; 50_000], 6);
    let mut stream = Stream::new(Dictionary::new(), compress_to_vec_zlib(&inner, 6));
    let twice = vec!["FlateDecode".into(), "FlateDecode".into()];
    stream.dict.set("Filter", Object::Array(twice));
    let used = |stream: &Stream, limit| {
        let mut room = 1 << 20;
        let _ = decode_charged(stream, limit, &mut room);
        (1 << 20) - room
    };
    assert_eq!(used(&stream, 1 << 20), 50_000 + inner.len());
    // One that fails is not free, and none gives more than there is room for.
    assert_eq!(used(&stream, 1000), 1000 + inner.len());
    let mut room = 1000;
    assert!(decode_charged(&stream, 1 << 20, &mut room).is_err());
    assert_eq!(room, 0);
    let plain = Stream::new(Dictionary::new(), vec![0; 300]);
    assert_eq!(used(&plain, 1 << 20), 300);
}

#[test]
fn parameters_do_not_count_for_a_filter_that_is_added() {
    let mut params = Dictionary::new();
    params.set("Predictor", 15i64);
    params.set("X", Object::Array(vec![1i64.into()]));
    for key in ["DecodeParms", "DP"] {
        for filter in [None, Some(Object::Null), Some(Object::Array(Vec::new()))] {
            let mut dict = Dictionary::new();
            dict.set(key, Object::Dictionary(params.clone()));
            if let Some(filter) = filter {
                dict.set("Filter", filter);
            }
            let mut doc = Document::with_version("1.5");
            let id = doc.add_object(Stream::new(dict, vec![b' '; 1000]));
            normalize(&mut doc);
            let stream = doc.get_object(id).unwrap().as_stream().unwrap();
            assert!(!stream.dict.has(b"Filter") && !has_params(&stream.dict));
        }
        // Not normalized.
        let mut dict = Dictionary::new();
        dict.set(key, Object::Dictionary(params.clone()));
        let mut stream = Stream::new(dict, vec![b' '; 1000]);
        compress(&mut stream);
        assert!(!stream.dict.has(b"Filter"));
        assert_eq!(stream.content.len(), 1000);
    }
}

#[test]
fn samples_decode_as_other_data() {
    let samples: Vec<u8> = (0..60_000u32).map(|i| (i / 7) as u8).collect();
    let mut stream = Stream::new(Dictionary::new(), samples.clone());
    compress(&mut stream);
    assert!(stream.dict.has(b"Filter"));
    // As long as said, shorter, longer, and cut off.
    let mut cut = stream.clone();
    cut.content.truncate(stream.content.len() / 2);
    for stream in [&stream, &cut] {
        for len in [60_000, 60_100, 59_999, 100, 1 << 30] {
            let (a, b) = (decode_samples(stream, len), decode(stream, len));
            assert!(a.ok() == b.ok(), "{len}");
        }
    }
    assert!(decode_samples(&stream, 60_000).ok() == Some(samples));
    // With a predictor.
    let params = dictionary! { "Predictor" => 15, "Columns" => 99 };
    stream.dict.set("DecodeParms", params);
    let (a, b) = (decode_samples(&stream, 60_000), decode(&stream, 60_000));
    assert!(a.ok() == b.ok());
}

#[test]
fn the_written_length_is_that_of_the_compressed_stream() {
    let noise = |i: u32| (i.wrapping_mul(0x9E37_79B1) >> 24) as u8;
    for levels in [1, 3, 200, 255] {
        for len in [0, 1, 30, 5000, 200_000] {
            let data = (0..len).map(|i| noise(i) % levels).collect();
            let plain = Stream::new(Dictionary::new(), data);
            let mut written = plain.clone();
            compress(&mut written);
            let (before, after) = (plain.content.len(), written.content.len());
            for limit in [after, after + 1, before, usize::MAX] {
                let expected = if before <= limit { before } else { after };
                assert_eq!(
                    written_len(&plain, limit),
                    expected,
                    "{levels} {len} {limit}"
                );
            }
            if after > 0 {
                assert_eq!(written_len(&plain, after - 1), before);
            }
            assert_eq!(written_len(&written, 0), after);
        }
    }
}
