use super::*;
use crate::model::{Document, XrefEntry};

const PLENTY: Budget = Budget {
    values: u64::MAX,
    bytes: u64::MAX,
    scanned: u64::MAX,
};

/// A document whose object 1 is `body`, and where that object starts.
fn document(body: &[u8]) -> (Vec<u8>, usize) {
    let mut pdf = b"%PDF-1.7\n".to_vec();
    let offset = pdf.len();
    pdf.extend_from_slice(b"1 0 obj\n");
    pdf.extend_from_slice(body);
    pdf.extend_from_slice(b"\nendobj\n");
    let xref = pdf.len();
    pdf.extend_from_slice(
        format!(
            "xref\n0 2\n0000000000 65535 f \n{offset:010} 00000 n \ntrailer\n<< /Size 2 >>\nstartxref\n{xref}\n%%EOF\n"
        )
        .as_bytes(),
    );
    (pdf, offset)
}

/// Object 1 as the loader replaced reads it.
fn theirs(pdf: &[u8]) -> Option<Object> {
    let object = lopdf::Document::load_mem(pdf).ok()?.objects.remove(&(1, 0));
    object.map(Object::from)
}

/// Object 1 as this parser reads it. No other object exists, so a
/// `/Length` that is a reference never resolves to an integer.
fn ours(pdf: &[u8], offset: usize) -> Option<Object> {
    let mut parser = Parser::new(pdf, PLENTY);
    parser
        .indirect_object(offset, Some((1, 0)), &mut |_, _| None)
        .ok()
        .map(|(_, object)| crate::model::tests::rounded(object))
}

#[track_caller]
fn same(body: &[u8]) {
    let (pdf, offset) = document(body);
    assert_eq!(
        ours(&pdf, offset),
        theirs(&pdf),
        "body {:?}",
        String::from_utf8_lossy(body)
    );
}

#[test]
fn values_read_as_before() {
    for body in [
        &b"null"[..],
        b"nullx",
        b"true",
        b"false",
        b"fals",
        b"12",
        b"+12",
        b"-0",
        b"99999999999999999999",
        b"-9223372036854775808",
        b"1.5",
        b"1.",
        b".5",
        b"-.5",
        b"+.5",
        b".",
        b"-",
        b"1.2.3",
        b"1e5",
        b"3.4028236e38",
        b"100000000000000000000000000000000000000000.0",
        b"1 0 R",
        b"1 0R",
        b"1 %c\n0 %d\rR",
        b"4294967296 0 R",
        b"1 65536 R",
        b"1 -0 R",
        b"/Name",
        b"/",
        b"/A#41B",
        b"/A#4",
        b"/A#g1",
        b"/A\x80\xff",
        b"/A{",
        b"(text)",
        b"()",
        b"(a(b)c)",
        b"(a(b)",
        b"(\\n\\r\\t\\b\\f\\(\\)\\\\\\q)",
        b"(\\0\\12\\123\\1234\\777\\8)",
        b"(a\\\r\nb\\\nc\\\rd)",
        b"(a\r\nb\rc\nd)",
        b"(a\\",
        b"<>",
        b"<41 4 2>",
        b"<414>",
        b"< 4\x001\x0C >",
        b"<4g>",
        b"<41",
        b"[]",
        b"[ ]",
        b"[1 2 3]",
        b"[1/A(b)<41>[]<<>>]",
        b"[1 0 R 2]",
        b"[1 0 2]",
        b"[%c\n1]",
        b"[%c]",
        b"[1",
        b"<<>>",
        b"<< /A 1 /B [2] /C << /D (e) >> >>",
        b"<< /A 1 /A 2 /B 3 /A 4 >>",
        b"<</A/B>>",
        b"<< /A >>",
        b"<< 1 2 >>",
        b"<< /A 1",
        b"<< /#20 1 >>",
        b"%c\nnull",
        b"%c",
        b"{",
    ] {
        same(body);
    }
}

#[test]
fn streams_read_as_before() {
    for body in [
        &b"<< /Length 3 >> stream\nabc\nendstream"[..],
        b"<< /Length 3 >> stream\r\nabc\r\nendstream",
        b"<< /Length 3 >> stream\rabc\rendstream",
        b"<< /Length 3 >>stream  \t\nabcendstream",
        b"<< /Length 0 >> stream\n\nendstream",
        b"<< /Length 2 >> stream\nabc\nendstream",
        b"<< /Length 4 >> stream\nabc\nendstream",
        b"<< /Length 99999 >> stream\nabc\nendstream",
        b"<< /Length -1 >> stream\nabc\nendstream",
        b"<< /Length 2 0 R >> stream\nabc\nendstream",
        b"<< /Length 1 0 R >> stream\nabc\nendstream",
        b"<< /Length 3.0 >> stream\nabc\nendstream",
        b"<< >> stream\nabc\nendstream",
        b"<< /Length 3 >> stream abc\nendstream",
        b"<< /Length 3 >> %c\nstream\nabc\nendstream",
        b"<< /Length 3 >> streamer\nabc\nendstream",
        b"<< /Length [ >> stream\nabc\nendstream",
    ] {
        same(body);
    }
}

#[test]
fn nesting_limits_match() {
    // The loader replaced needs more than a test thread's stack for
    // this in a debug build.
    std::thread::Builder::new()
        .stack_size(64 << 20)
        .spawn(nesting_limits_match_inner)
        .unwrap()
        .join()
        .unwrap();
}

fn nesting_limits_match_inner() {
    for depth in [98, 99, 100, 101] {
        let arrays = [b"[".repeat(depth), b"]".repeat(depth)].concat();
        same(&arrays);
        let filled = [b"[".repeat(depth), b"1".to_vec(), b"]".repeat(depth)].concat();
        same(&filled);
        let dicts = [b"<< /A ".repeat(depth), b"1".to_vec(), b" >>".repeat(depth)].concat();
        same(&dicts);
        let empty = [
            b"<< /A ".repeat(depth - 1),
            b"<<>>".to_vec(),
            b" >>".repeat(depth - 1),
        ]
        .concat();
        same(&empty);
        let mixed = [
            b"[<< /A ".repeat(depth / 2),
            b"[]".to_vec(),
            b">>]".repeat(depth / 2),
        ]
        .concat();
        same(&mixed);
        let parens = [b"(".repeat(depth + 1), b")".repeat(depth + 1)].concat();
        same(&parens);
        let stream = [
            b"<< /Length 1 /A ".to_vec(),
            b"[".repeat(depth),
            b"]".repeat(depth),
            b" >> stream\nx\nendstream".to_vec(),
        ]
        .concat();
        same(&stream);
    }
}

const FRAGMENTS: &[&[u8]] = &[
    b"1",
    b"0",
    b"2",
    b"7",
    b"-",
    b"+",
    b".",
    b".5",
    b"4.",
    b"99999999999999999999",
    b"4294967296",
    b"65536",
    b" ",
    b" ",
    b" ",
    b"\n",
    b"\r",
    b"\r\n",
    b"\t",
    b"\0",
    b"\x0C",
    b"%c\n",
    b"%x",
    b"/",
    b"/A",
    b"/Bc",
    b"#",
    b"#4",
    b"#41",
    b"#g1",
    b"(",
    b")",
    b"\\",
    b"\\n",
    b"\\0",
    b"\\12",
    b"\\777",
    b"\\\r\n",
    b"<",
    b">",
    b"<<",
    b">>",
    b"<4",
    b"1>",
    b"[",
    b"]",
    b"{",
    b"}",
    b"null",
    b"true",
    b"false",
    b"nul",
    b"R",
    b" 0 R",
    b"obj",
    b"endobj",
    b"stream\n",
    b"stream\r\n",
    b"stream",
    b"endstream",
    b"/Length",
    b"/Length 3",
    b"/Length -1",
    b"/Length 2 0 R",
    b"/Length 0",
    b"\x80",
    b"\xff",
    b"e",
    b"f",
    b"x",
];

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
}

const SEPARATORS: &[&[u8]] = &[
    b"", b" ", b" ", b"\n", b"\r\n", b"\r", b"\t", b"\0", b"\x0C", b"%c\n", b"%c\r",
];

impl Rng {
    fn pick<'a>(&mut self, from: &[&'a [u8]]) -> &'a [u8] {
        from[self.below(from.len())]
    }

    /// Syntax that is mostly well formed, nested up to `depth`.
    fn object(&mut self, depth: usize, out: &mut Vec<u8>) {
        let kind = if depth == 0 {
            1 + self.below(3)
        } else {
            self.below(12)
        };
        match kind {
            0 => out.extend_from_slice(self.pick(FRAGMENTS)),
            1 => out.extend_from_slice(self.pick(&[
                b"0", b"1", b"+2", b"-.5", b"3.", b"/N", b"(s)", b"<>", b"[]", b"<<>>",
            ])),
            2 => out.extend_from_slice(self.pick(&[
                b"12",
                b"-3",
                b"4.5",
                b".5",
                b"6 0 R",
                b"7 0R",
                b"8 %c\n0 R",
                b"null",
                b"true",
            ])),
            3 => out.extend_from_slice(self.pick(&[
                b"/Name",
                b"/A#42",
                b"(str)",
                b"(a(b)c\\))",
                b"<0A1b>",
                b"<a>",
                b"()",
            ])),
            4..=7 => {
                out.push(b'[');
                for _ in 0..self.below(5) {
                    out.extend_from_slice(self.pick(SEPARATORS));
                    self.object(depth - 1, out);
                }
                out.extend_from_slice(self.pick(SEPARATORS));
                out.push(b']');
            }
            _ => {
                out.extend_from_slice(b"<<");
                for _ in 0..self.below(5) {
                    out.extend_from_slice(self.pick(SEPARATORS));
                    out.extend_from_slice(
                        self.pick(&[b"/A", b"/B", b"/Length", b"/Type", b"/", b"/A#20"]),
                    );
                    out.extend_from_slice(self.pick(SEPARATORS));
                    self.object(depth - 1, out);
                }
                out.extend_from_slice(self.pick(SEPARATORS));
                out.extend_from_slice(b">>");
            }
        }
    }

    /// An object, perhaps a stream, with a few bytes broken.
    fn body(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        if self.below(3) == 0 {
            let data = self.pick(&[b"", b"abc", b"endstream", b"\nxy\r"]);
            let length = match self.below(5) {
                0 => format!("{}", data.len()),
                1 => format!("{}", data.len() + 1),
                2 => format!("{}", data.len().saturating_sub(1)),
                3 => "2 0 R".to_string(),
                _ => "-1".to_string(),
            };
            out.extend_from_slice(format!("<< /Length {length}").as_bytes());
            out.extend_from_slice(self.pick(SEPARATORS));
            self.object(2, &mut out);
            out.extend_from_slice(b" >>");
            out.extend_from_slice(self.pick(&[
                b"stream\n",
                b" stream\r\n",
                b"stream \r",
                b"stream",
                b"%c\nstream\n",
            ]));
            out.extend_from_slice(data);
            out.extend_from_slice(self.pick(&[
                b"endstream",
                b"\nendstream",
                b"\r\nendstream",
                b" endstream",
                b"",
            ]));
        } else {
            out.push(b'[');
            self.object(4, &mut out);
            out.push(b']');
        }
        for _ in 0..self.below(4).saturating_sub(2) {
            if out.is_empty() {
                break;
            }
            let at = self.below(out.len() + 1);
            match self.below(3) {
                0 => {
                    let piece = self.pick(FRAGMENTS).to_vec();
                    out.splice(at..at, piece);
                }
                1 if at < out.len() => {
                    out.remove(at);
                }
                _ => out.truncate(at),
            }
        }
        out
    }
}

/// Random syntax, mostly well formed, read both ways.
#[test]
fn random_syntax_reads_as_before() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut differ = Vec::new();
    let mut read = 0;
    for _ in 0..30_000 {
        let body = rng.body();
        let (pdf, offset) = document(&body);
        let theirs = theirs(&pdf);
        read += usize::from(matches!(
            theirs,
            Some(Object::Array(_) | Object::Dictionary(_) | Object::Stream(_))
        ));
        if ours(&pdf, offset) != theirs {
            differ.push(String::from_utf8_lossy(&body).into_owned());
        }
    }
    assert!(
        differ.is_empty(),
        "{} differ, first {:?}",
        differ.len(),
        &differ[..differ.len().min(5)]
    );
    // Most bodies must parse as containers, or the comparison says little.
    assert!(read > 10_000, "only {read} containers");
}

/// Members of an object stream, read both ways.
#[test]
fn object_stream_members_read_as_before() {
    let mut rng = Rng(0x2545_F491_4F6C_DD1D);
    let mut differ = Vec::new();
    let nested = [b"[".repeat(99), b"]".repeat(99)].concat();
    let too_deep = [b"[".repeat(100), b"]".repeat(100)].concat();
    let mut members: Vec<Vec<u8>> = vec![nested, too_deep, b"\0null".to_vec(), b"\x0C1".to_vec()];
    for _ in 0..5_000 {
        let mut member = Vec::new();
        rng.object(4, &mut member);
        members.push(member);
    }
    for member in members {
        let content = [b"3 0 ".to_vec(), member.clone()].concat();
        let body = [
            format!(
                "<< /Type /ObjStm /N 1 /First 4 /Length {} >> stream\n",
                content.len()
            )
            .into_bytes(),
            content.clone(),
            b"\nendstream".to_vec(),
        ]
        .concat();
        let (pdf, _) = document(&body);
        let theirs = lopdf::Document::load_mem(&pdf)
            .ok()
            .and_then(|mut doc| doc.objects.remove(&(3, 0)))
            .map(Object::from);
        let mut start = 4;
        while content.get(start).is_some_and(u8::is_ascii_whitespace) {
            start += 1;
        }
        let ours = (start < content.len())
            .then(|| Parser::new(&content, PLENTY).member(start).ok())
            .flatten()
            .map(crate::model::tests::rounded);
        if ours != theirs {
            differ.push(String::from_utf8_lossy(&member).into_owned());
        }
    }
    assert!(
        differ.is_empty(),
        "{} differ, first {:?}",
        differ.len(),
        &differ[..differ.len().min(5)]
    );
}

#[test]
fn an_object_with_another_number_is_refused() {
    let (pdf, offset) = document(b"null");
    let mut parser = Parser::new(&pdf, PLENTY);
    assert_eq!(
        parser.indirect_object(offset, Some((2, 0)), &mut |_, _| None),
        Err(ParseError::IdMismatch)
    );
}

#[test]
fn a_referenced_length_is_asked_for() {
    let (pdf, offset) = document(b"<< /Length 5 0 R >> stream\nabc\nendstream");
    let mut asked = Vec::new();
    let mut parser = Parser::new(&pdf, PLENTY);
    let (_, object) = parser
        .indirect_object(offset, None, &mut |id, _| {
            asked.push(id);
            Some(3)
        })
        .unwrap();
    assert_eq!(asked, [(5, 0)]);
    let Object::Stream(stream) = object else {
        panic!("not a stream")
    };
    assert_eq!(stream.content, b"abc");
    assert_eq!(stream.dict.get(b"Length").unwrap(), &Object::Integer(3));
}

#[test]
fn a_stream_without_a_length_keeps_where_its_data_starts() {
    let (pdf, offset) = document(b"<< >> stream\nabc\nendstream");
    let mut parser = Parser::new(&pdf, PLENTY);
    let (_, object) = parser
        .indirect_object(offset, None, &mut |_, _| None)
        .unwrap();
    let Object::Stream(stream) = object else {
        panic!("not a stream")
    };
    let start = stream.start_position.unwrap();
    assert_eq!(&pdf[start..start + 3], b"abc");
}

#[test]
fn values_spend_the_budget() {
    let (pdf, offset) = document(b"[1 2 [3] << /A 4 >>]");
    // Seven values, the array itself among them, and one key.
    let exact = Budget {
        values: 8,
        bytes: 1,
        scanned: u64::MAX,
    };
    let mut parser = Parser::new(&pdf, exact);
    assert!(
        parser
            .indirect_object(offset, None, &mut |_, _| None)
            .is_ok()
    );
    assert_eq!(parser.budget().values, 0);
    assert_eq!(parser.budget().bytes, 0);

    let short = Budget {
        values: 7,
        bytes: 1,
        scanned: u64::MAX,
    };
    let mut parser = Parser::new(&pdf, short);
    assert_eq!(
        parser.indirect_object(offset, None, &mut |_, _| None),
        Err(ParseError::Budget)
    );
}

#[test]
fn copied_bytes_spend_the_budget() {
    let (pdf, offset) = document(b"<< /Length 3 >> stream\nabc\nendstream");
    // "Length" and the three bytes of data.
    let exact = Budget {
        values: 3,
        bytes: 9,
        scanned: u64::MAX,
    };
    let mut parser = Parser::new(&pdf, exact);
    assert!(
        parser
            .indirect_object(offset, None, &mut |_, _| None)
            .is_ok()
    );

    let short = Budget {
        values: 3,
        bytes: 8,
        scanned: u64::MAX,
    };
    let mut parser = Parser::new(&pdf, short);
    assert_eq!(
        parser.indirect_object(offset, None, &mut |_, _| None),
        Err(ParseError::Budget)
    );
}

/// Every object of the PDFs listed in `PDFDIET_PDF_LIST`, read both ways:
/// `cargo test --release -- --ignored objects_of_real_documents`.
#[test]
#[ignore]
fn objects_of_real_documents_read_as_before() {
    let list = std::env::var("PDFDIET_PDF_LIST").expect("PDFDIET_PDF_LIST names a file of paths");
    let (mut documents, mut objects, mut members, mut unread) = (0, 0, 0, 0);
    let mut differ = Vec::new();
    for path in std::fs::read_to_string(list).unwrap().lines() {
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        let Ok(doc) = lopdf::Document::load_mem(&bytes) else {
            continue;
        };
        let doc = Document::from(doc);
        if doc.trailer.get(b"Encrypt").is_ok() {
            continue;
        }
        documents += 1;
        let buf = &bytes[bytes.windows(5).position(|w| w == b"%PDF-").unwrap_or(0)..];
        let length = |id| doc.get_object(id).ok()?.as_i64().ok();
        for (number, entry) in &doc.reference_table.entries {
            let XrefEntry::Normal { offset, generation } = *entry else {
                continue;
            };
            let mut parser = Parser::new(buf, PLENTY);
            let Ok((id, mut object)) =
                parser.indirect_object(offset as usize, None, &mut |id, _| length(id))
            else {
                unread += 1;
                // Then the loader replaced could not read it either.
                if doc.objects.contains_key(&(*number, generation)) {
                    differ.push(format!("{path} {number} unread"));
                }
                continue;
            };
            if let Object::Stream(stream) = &mut object {
                if stream.dict.has_type(b"ObjStm") {
                    members += object_stream_members(&doc, id, stream, path, &mut differ);
                    continue;
                }
                if let (true, Some(start)) = (stream.content.is_empty(), stream.start_position)
                    && let Some(n) = stream
                        .dict
                        .get(b"Length")
                        .ok()
                        .and_then(|v| crate::resolve(&doc, v).ok())
                    && let Ok(n) = n.as_i64()
                    && let Some(data) = usize::try_from(n)
                        .ok()
                        .and_then(|n| buf.get(start..start + n))
                {
                    stream.set_content(data.to_vec());
                }
            }
            objects += 1;
            if doc.objects.get(&id) != Some(&object) {
                differ.push(format!("{path} {id:?}"));
            }
        }
    }
    eprintln!("{documents} documents, {objects} objects, {members} members, {unread} not read");
    assert!(
        differ.is_empty(),
        "{} differ, first {:?}",
        differ.len(),
        &differ[..differ.len().min(10)]
    );
}

fn object_stream_members(
    doc: &Document,
    container: ObjectId,
    stream: &Stream,
    path: &str,
    differ: &mut Vec<String>,
) -> usize {
    let Ok(content) = crate::filters::decode(stream, crate::MAX_INFLATE) else {
        return 0;
    };
    let content = &content;
    let Some(first) = stream.dict.get(b"First").ok().and_then(|v| v.as_i64().ok()) else {
        return 0;
    };
    let Some(index) = content.get(..first as usize) else {
        return 0;
    };
    let Ok(index) = std::str::from_utf8(index) else {
        return 0;
    };
    let numbers: Vec<Option<u32>> = index.split_whitespace().map(|n| n.parse().ok()).collect();
    let mut compared = 0;
    for &[number, offset] in numbers.as_chunks::<2>().0 {
        let (Some(number), Some(offset)) = (number, offset) else {
            continue;
        };
        let ours_in_xref = matches!(
            doc.reference_table.get(number),
            Some(XrefEntry::Compressed { container: c, .. }) if *c == container.0
        );
        if !ours_in_xref {
            continue;
        }
        let mut start = first as usize + offset as usize;
        while content.get(start).is_some_and(u8::is_ascii_whitespace) {
            start += 1;
        }
        if start >= content.len() {
            continue;
        }
        let ours = Parser::new(content, PLENTY).member(start).ok();
        compared += 1;
        if ours.as_ref() != doc.objects.get(&(number, 0)) {
            differ.push(format!("{path} member {number} of {container:?}"));
        }
    }
    compared
}

/// One of a million small arrays and dictionaries should not have room for
/// more in it.
#[test]
fn containers_take_no_more_room_than_they_need() {
    let mut parser = Parser::new(b"<< /A [1] /B << /C 2 >> >>", PLENTY);
    let (dict, _) = parser.dictionary_at(0).unwrap();
    assert_eq!(dict.capacity(), 2);
    let Ok(Object::Array(items)) = dict.get(b"A") else {
        panic!("{dict:?}");
    };
    assert_eq!(items.capacity(), 1);
    let inner = dict.get(b"B").and_then(Object::as_dict).unwrap();
    assert_eq!(inner.capacity(), 1);
}
