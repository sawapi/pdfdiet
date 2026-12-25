use super::*;
use lopdf::content::Content;

/// The operations as text: operands, then the operator.
fn read(data: &[u8]) -> Option<String> {
    let mut lines = Vec::new();
    scan(data, |operator, _, operands| {
        lines.push(format!("{operands:?} {operator}"))
    })?;
    Some(lines.join("\n"))
}

fn operators(data: &[u8]) -> Option<Vec<&'static str>> {
    Some(parse(data)?.iter().map(|op| op.operator).collect())
}

fn noise(seed: &mut u32) -> usize {
    *seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
    (*seed >> 16) as usize
}

#[test]
fn operators_are_in_order() {
    assert!(OPERATORS.is_sorted_by(|a, b| a.0.as_bytes() < b.0.as_bytes()));
}

#[test]
fn well_formed_content_reads_as_before() {
    let operands = [
        "0",
        "-12",
        "+7",
        "3.25",
        "-.5",
        "10.",
        "/F1",
        "/A#20b",
        "/",
        "(a(b)\\)\\101\\n)",
        "()",
        "<48 6>",
        "<>",
        "[1 (a) -2.5 <41>]",
        "[]",
        "<</K [1 2]/L /M>>",
        "true",
        "false",
        "null",
    ];
    // Without those with a digit, which were not read as operators.
    let plain: Vec<_> = OPERATORS
        .iter()
        .filter(|(name, _)| !matches!(*name, "d0" | "d1" | "BI" | "ID" | "EI"))
        .collect();
    let mut seed = 9;
    for _ in 0..3000 {
        let mut data = String::new();
        for _ in 0..noise(&mut seed) % 12 {
            let (operator, count) = plain[noise(&mut seed) % plain.len()];
            for _ in 0..count.unwrap_or(noise(&mut seed) % 7) {
                data += operands[noise(&mut seed) % operands.len()];
                data += [" ", "\n", "\r\n", "\t "][noise(&mut seed) % 4];
            }
            data += operator;
            data += [" ", "\n", "\r", "\n%\n", "\n% a (comment\r\n"][noise(&mut seed) % 5];
        }
        let theirs = Content::decode_strict(data.as_bytes()).unwrap().operations;
        let one = |op: lopdf::content::Operation| {
            let operands: Vec<Object> = op.operands.into_iter().map(Object::from).collect();
            format!("{operands:?} {}", op.operator)
        };
        let theirs = theirs.into_iter().map(one).collect::<Vec<_>>().join("\n");
        assert_eq!(read(data.as_bytes()), Some(theirs), "{data}");
    }
}

#[test]
fn what_the_specification_allows_is_read() {
    for (data, expected) in [
        ("", vec![]),
        ("% nothing", vec![]),
        ("q\0Q\x0cq", vec!["q", "Q", "q"]),
        ("1 0 0 % a comment\n1 0 0 cm", vec!["cm"]),
        ("750 0 0 0 750 750 d1 q Q", vec!["d1", "q", "Q"]),
        ("750 0 d0", vec!["d0"]),
        ("/F1 12 Tf(a)Tj[(b)]TJ/X Do", vec!["Tf", "Tj", "TJ", "Do"]),
        (
            "(a)' 1 2(b)\" T* W* f* b* B*",
            vec!["'", "\"", "T*", "W*", "f*", "b*", "B*"],
        ),
        ("BX 1 foo 2 bar EX q", vec!["BX", "EX", "q"]),
        ("BX BX EX foo EX q", vec!["BX", "BX", "EX", "EX", "q"]),
    ] {
        assert_eq!(operators(data.as_bytes()), Some(expected), "{data}");
    }
}

#[test]
fn what_readers_take_differently_is_refused() {
    for data in [
        "foo",
        "qq",
        "Qq",
        "ETBT",
        "BX EX foo",
        "BX EX EX foo",
        "q1",
        "0cm",
        "1.2.3 w",
        "--5 w",
        "1-2 w",
        "1e5 w",
        "- w",
        ". w",
        "+-1 w",
        "99999999999999999999 w",
        "truex",
        "true1 w",
        "nullQ",
        // The operands of what the walkers look at.
        "1 0 0 1 0 cm",
        "9 1 0 0 1 0 0 cm",
        "/A /B Do",
        "Do",
        "/F Tf",
        "9 /F 1 Tf",
        "(a) (b) Tj",
        "(a) \"",
        "(a) (b) '",
        "[] [] TJ",
        "gs",
        "/A /B gs",
        // Something is missing.
        "(a",
        "(a Tj",
        "[1 2 w",
        "<</A 1 w",
        "<4x> Tj",
        ") Tj",
        "] w",
        "> w",
        "{ }",
        "/A#zz gs",
        "[ (a) foo (b) ] TJ",
        "EI",
        "ID",
    ] {
        assert!(parse(data.as_bytes()).is_none(), "{data}");
        assert!(parse(format!("q {data} Q").as_bytes()).is_none(), "{data}");
    }
}

#[test]
fn only_operands_that_matter_are_kept() {
    let data = b"/F 9 Tf 1 0 0 1 0 0 cm 1 2 3 /P scn 1 2 SCN 1 2 m [(a)] TJ /A <<>> BDC";
    let kept: Vec<_> = parse(data)
        .unwrap()
        .iter()
        .map(|op| op.operands.len())
        .collect();
    assert_eq!(kept, [2, 6, 1, 1, 0, 1, 0]);
    let operations = parse(b"1 /P scn /Q /P SCN").unwrap();
    assert!(
        operations
            .iter()
            .all(|op| op.operands == [Object::Name(b"P".to_vec())])
    );
    let many = |n| parse(format!("{}w", "/a ".repeat(n)).as_bytes());
    assert!(many(MAX_OPERANDS).is_some() && many(MAX_OPERANDS + 1).is_none());
}

#[test]
fn operands_at_the_end_are_refused() {
    assert!(parse(b"q 1 0 0").is_none());
    assert!(parse(b"q Q /F1 % Tf").is_none());
}

#[test]
fn a_reference_is_two_numbers_and_an_operator() {
    // `R` is no operator, `RG` is one.
    assert!(parse(b"1 0 R").is_none());
    assert_eq!(read(b"1 0 0 RG").as_deref(), Some("[1, 0, 0] RG"));
    assert_eq!(read(b"/G 0 RG").as_deref(), Some("[/G, 0] RG"));
}

#[test]
fn inline_images_end_where_their_data_does() {
    let good: &[&[u8]] = &[
        // The length is known: EI may be anything before.
        b"/W 8 /H 1 /BPC 8 /CS /G ID a EI q Q EI",
        b"/W 8 /H 1 /BPC 8 /CS /G ID a EI q QEI",
        b"/W 8 /H 1 /BPC 8 /CS /G ID         EI",
        b"/W 8 /H 1 /BPC 8 /CS /G ID\r\na EI q Q\nEI",
        b"/Width 8 /Height 1 /BitsPerComponent 8 /ColorSpace /DeviceGray ID a EI q Q EI",
        b"/W 9 /H 4 /IM true ID a EI q Q EI",
        b"/W 9 /H 4 /BPC 1 /CS /G /F null ID a EI q Q EI",
        b"/W 3 /H 1 /BPC 6 /CS /RGB /F [] ID 1 EI 77 EI",
        b"/W 2 /H 1 /BPC 8 /CS /CMYK ID a EI q Q EI",
        b"/W 8 /H 1 /BPC 8 /CS [/I /RGB 1 <000000ffffff>] ID a EI q Q EI",
        // Or its mark.
        b"/W 8 /H 1 /BPC 8 /CS /G /F /A85 ID ab EI cd~>EI",
        b"/W 8 /H 1 /BPC 8 /CS /G /F [/ASCII85Decode /Fl] ID ab EI cd~> EI",
        b"/W 8 /H 1 /BPC 8 /CS /G /F /AHx ID 00 11>\nEI",
        // Or it is looked for.
        b"/W 8 /H 1 /BPC 8 /CS /Any /F /Fl ID abc\x80EI\x01EIx EI",
        // Right after the data, if text follows and no more data.
        b"/W 8 /H 1 /BPC 8 /CS /Any /F /Fl ID abcEI",
        b"/W 8 /H 1 /BPC 8 /CS /Any /F /Fl ID abEI \x9c\x00cEI",
        b"/F /DCT /W 8 /H 1 ID \xff\xd8)))\nEI",
        b"/F [/Fl] /DP [<</K -1>>] ID  EI",
    ];
    for image in good {
        for after in [
            &b""[..],
            b" ",
            b"\n1 0 0 1 0 0 cm",
            b"/X Do",
            b" (\xff\x00) Tj",
        ] {
            let data = [&b"q BI "[..], image, after].concat();
            let mut expected = vec!["q", "BI"];
            match after {
                b"/X Do" => expected.push("Do"),
                b" (\xff\x00) Tj" => expected.push("Tj"),
                b"" | b" " => {}
                _ => expected.push("cm"),
            }
            let shown = String::from_utf8_lossy(&data).into_owned();
            assert_eq!(operators(&data), Some(expected), "{shown}");
        }
    }
    let bad: &[&[u8]] = &[
        // Data longer or shorter than its size.
        b"/W 10 /H 1 /BPC 8 /CS /G ID a EI q Q EI",
        b"/W 2 /H 1 /BPC 8 /CS /G ID a EI q Q EI",
        // The size cannot be told.
        b"/W 1 /H 1 /BPC 8 ID x EI",
        b"/W 1 /H 1 /CS /G ID x EI",
        b"/W 1 /H 1 /BPC 8 /CS /CS0 ID x EI",
        b"/W -1 /H 1 /BPC 8 /CS /G ID x EI",
        b"/W 9223372036854775807 /H 9223372036854775807 /BPC 8 /CS /RGB ID x EI",
        b"/W 9223372036854775807 /H 1 /BPC 8 /CS /G ID x EI",
        b"/W 1 /H 1 /BPC 8 /CS /G /F 3 ID x EI",
        // An end that is not the last.
        b"/W 1 /H 1 /BPC 8 /CS /G /F /Fl ID ab EI 1 0 0 1 0 0 cm EI",
        // None.
        b"/W 1 /H 1 /BPC 8 /CS /G /F /Fl ID abcEI\xff",
        b"/W 1 /H 1 /BPC 8 /CS /G /F /A85 ID abc EI",
        b"/W 1 /H 1 /BPC 8 /CS /G ID",
        b"/W 1 /H 1 /BPC 8 /CS /G IDx EI",
        b"/W 1 /H 1 /BPC 8 /CS /G",
        b"/W 1 /H ID x EI",
    ];
    for image in bad {
        let data = [&b"q BI "[..], image, b" Q"].concat();
        assert!(parse(&data).is_none(), "{}", String::from_utf8_lossy(&data));
    }
}
