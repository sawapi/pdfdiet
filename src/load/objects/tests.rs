use std::collections::BTreeMap;

use crate::load::crypt::tests::Scheme;
use crate::load::{LoadError, Spent};
use crate::model::{Document, Object, XrefEntry};

/// The document in `pdf`, for tests that do not ask what it took.
pub(in crate::load) fn load(pdf: &[u8]) -> Result<Document, LoadError> {
    crate::load::load(pdf).map(|loaded| loaded.doc)
}

pub(in crate::load) fn load_spending(pdf: &[u8]) -> Result<(Document, Spent), LoadError> {
    crate::load::load(pdf).map(|loaded| (loaded.doc, loaded.spent))
}

/// Where our reading of `pdf` differs from the reading it replaces, if it
/// does. A document that reading refused is not compared.
pub(in crate::load) fn difference(pdf: &[u8]) -> Option<String> {
    let theirs = crate::load::before::load(pdf);
    if let Ok((_, Some(_))) = theirs {
        return None;
    }
    let ours = crate::load::load_with(pdf, false).map(|loaded| loaded.doc);
    match (ours, theirs) {
        (Ok(mut ours), Ok((doc, _))) => {
            let mut doc = Document::from(doc);
            for object in ours.objects.values_mut() {
                *object = crate::model::tests::rounded(object.clone());
            }
            // In an encrypted document this used to count from the object,
            // and strings in stream dictionaries were not decrypted.
            for objects in [&mut ours.objects, &mut doc.objects] {
                for object in objects.values_mut() {
                    if let Object::Stream(stream) = object
                        && doc.decrypted
                    {
                        stream.start_position = None;
                        if !stream.dict.has_type(b"XRef") {
                            stream.dict.iter_mut().for_each(|(_, v)| blank_strings(v));
                        }
                    }
                }
            }
            let checks = [
                ("version", ours.version == doc.version),
                ("binary mark", ours.binary_mark == doc.binary_mark),
                ("trailer", ours.trailer == doc.trailer),
                ("decrypted", ours.decrypted == doc.decrypted),
                (
                    "entries",
                    ours.reference_table.entries == doc.reference_table.entries,
                ),
                ("objects", ours.objects == doc.objects),
            ];
            let wrong: Vec<_> = checks.iter().filter(|c| !c.1).map(|c| c.0).collect();
            if wrong.is_empty() {
                return None;
            }
            let mut why = format!("{wrong:?}");
            if wrong.contains(&"objects") {
                let ids: std::collections::BTreeSet<_> =
                    ours.objects.keys().chain(doc.objects.keys()).collect();
                for id in ids {
                    let (a, b) = (ours.objects.get(id), doc.objects.get(id));
                    if a != b {
                        why += &format!("\n{id:?}: ours {a:?}\n  theirs {b:?}");
                    }
                }
            }
            Some(why)
        }
        (Err(ours), Err(theirs)) if ours.to_string() == crate::model::tests::reworded(&theirs) => {
            None
        }
        (ours, theirs) => Some(format!(
            "ours {:?}, theirs {:?}",
            ours.map(|d| d.objects.len()).map_err(|e| e.to_string()),
            theirs.map(|d| d.0.objects.len()).map_err(|e| e.to_string())
        )),
    }
}

fn blank_strings(object: &mut Object) {
    match object {
        Object::String(text, _) => text.clear(),
        Object::Array(items) => items.iter_mut().for_each(blank_strings),
        Object::Dictionary(dict) => dict.iter_mut().for_each(|(_, v)| blank_strings(v)),
        _ => {}
    }
}

#[track_caller]
fn same(pdf: &[u8]) {
    if let Some(why) = difference(pdf) {
        panic!("{why}\n{}", String::from_utf8_lossy(pdf));
    }
}

/// A document: objects in file order, then a cross-reference stream with
/// the entries given (or, by default, one at each object written).
#[derive(Default)]
pub(in crate::load) struct Pdf {
    pub(in crate::load) bytes: Vec<u8>,
    /// Number -> (type, field 2, field 3).
    pub(in crate::load) entries: BTreeMap<u32, (u8, u32, u16)>,
    /// More entries for the trailer.
    pub(in crate::load) trailer: String,
    /// What to encrypt the data of streams with.
    pub(in crate::load) scheme: Option<Scheme>,
}

impl Pdf {
    pub(in crate::load) fn new() -> Self {
        Pdf {
            bytes: b"%PDF-1.5\n".to_vec(),
            ..Pdf::default()
        }
    }

    /// Write `n 0 obj`, `body`, `endobj`, with an entry for it.
    pub(in crate::load) fn object(&mut self, n: u32, body: &[u8]) -> u32 {
        let at = self.bytes.len() as u32;
        self.bytes.extend(format!("{n} 0 obj\n").bytes());
        self.bytes.extend_from_slice(body);
        self.bytes.extend_from_slice(b"\nendobj\n");
        self.entries.insert(n, (1, at, 0));
        at
    }

    pub(in crate::load) fn stream(&mut self, n: u32, dict: &str, data: &[u8]) -> u32 {
        let mut body = format!("<< {dict} >>\nstream\n").into_bytes();
        match &self.scheme {
            Some(scheme) => body.extend(scheme.stream_data(n, data)),
            None => body.extend_from_slice(data),
        }
        body.extend_from_slice(b"\nendstream");
        self.object(n, &body)
    }

    /// An object stream `n` holding `members` (number, syntax), in order,
    /// stored as is or deflated.
    pub(in crate::load) fn object_stream(
        &mut self,
        n: u32,
        members: &[(u32, &str)],
        deflated: bool,
    ) -> u32 {
        let (index, data) = object_stream_data(members);
        let mut dict = format!("/Type /ObjStm /N {} /First {}", members.len(), index);
        let data = if deflated {
            dict += " /Filter /FlateDecode";
            stored_zlib(&data)
        } else {
            data
        };
        dict += &format!(" /Length {}", data.len());
        let at = self.stream(n, &dict, &data);
        for (i, (member, _)) in members.iter().enumerate() {
            self.entries.insert(*member, (2, n, i as u16));
        }
        at
    }

    /// Encrypt the data of streams from here on, with the encryption
    /// dictionary as object `n`.
    pub(in crate::load) fn encrypt(&mut self, n: u32, scheme: Scheme) {
        self.object(n, scheme.dictionary().as_bytes());
        self.trailer = format!("/Encrypt {n} 0 R /ID [<{ID}> <00>]", ID = Scheme::ID);
        self.scheme = Some(scheme);
    }

    pub(in crate::load) fn finish(mut self) -> Vec<u8> {
        let max = self.entries.keys().max().copied().unwrap_or(0);
        let n = max + 1;
        let at = self.bytes.len() as u32;
        self.entries.insert(n, (1, at, 0));
        let mut rows = Vec::new();
        for i in 0..=n {
            let (kind, a, b) = self.entries.get(&i).copied().unwrap_or((0, 0, 0xffff));
            rows.push(kind);
            rows.extend(a.to_be_bytes());
            rows.extend(b.to_be_bytes());
        }
        let dict = format!(
            "/Type /XRef /Size {} /W [1 4 2] /Length {} {}",
            n + 1,
            rows.len(),
            self.trailer
        );
        self.scheme = None;
        self.stream(n, &dict, &rows);
        self.bytes
            .extend(format!("startxref\n{at}\n%%EOF\n").bytes());
        self.bytes
    }
}

/// An object stream's data for `members`, and where its objects start.
fn object_stream_data(members: &[(u32, &str)]) -> (usize, Vec<u8>) {
    let mut index = String::new();
    let mut objects = String::new();
    for (n, syntax) in members {
        index += &format!("{n} {} ", objects.len());
        objects += syntax;
        objects += " ";
    }
    (index.len(), (index + &objects).into_bytes())
}

/// `data` as zlib with stored blocks only, which never fails to apply.
fn stored_zlib(data: &[u8]) -> Vec<u8> {
    let mut out = vec![0x78, 0x01];
    let blocks: Vec<&[u8]> = if data.is_empty() {
        vec![&[][..]]
    } else {
        data.chunks(65535).collect()
    };
    for (i, block) in blocks.iter().enumerate() {
        out.push(u8::from(i + 1 == blocks.len()));
        let len = block.len() as u16;
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(!len).to_le_bytes());
        out.extend_from_slice(block);
    }
    let (mut a, mut b) = (1u32, 0u32);
    for &byte in data {
        a = (a + u32::from(byte)) % 65521;
        b = (b + a) % 65521;
    }
    out.extend_from_slice(&(b << 16 | a).to_be_bytes());
    out
}

#[test]
fn objects_read_as_before() {
    let mut pdf = Pdf::new();
    pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R >>");
    pdf.object(2, b"[1 2 (three) /four]");
    pdf.stream(3, "/Length 5", b"hello");
    pdf.stream(4, "/Length 9", b"too short");
    pdf.object(5, b"not an object )");
    same(&pdf.finish());

    // Entries in any order, several at one offset, one inside another
    // object's data, past the end, and with another generation.
    let mut pdf = Pdf::new();
    let a = pdf.object(1, b"(one)");
    pdf.stream(2, "/Length 18", b"7 0 obj (inner) endobj");
    let b = pdf.object(3, b"(three)");
    pdf.entries.insert(4, (1, a, 0));
    pdf.entries.insert(5, (1, b, 3));
    pdf.entries.insert(6, (1, 1 << 30, 0));
    pdf.entries.insert(7, (1, pdf.entries[&2].1 + 33, 0));
    same(&pdf.finish());

    // Two copies of one object: the first read wins.
    let mut pdf = Pdf::new();
    pdf.object(1, b"(first)");
    let later = pdf.object(1, b"(second)");
    pdf.entries.insert(0, (1, later, 0));
    same(&pdf.finish());
}

#[test]
fn object_streams_read_as_before() {
    for deflated in [false, true] {
        let mut pdf = Pdf::new();
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R >>");
        pdf.object_stream(
            9,
            &[
                (2, "<< /Kids [] >>"),
                (3, "42"),
                (4, "[1 [2] (x)]"),
                (5, "null"),
            ],
            deflated,
        );
        same(&pdf.finish());
    }

    // A member placed in another stream, a member not placed at all, an
    // object read at an offset that a member would repeat, and a stream
    // listing one number twice.
    let mut pdf = Pdf::new();
    pdf.object(2, b"(at an offset)");
    pdf.object_stream(8, &[(2, "(old)"), (3, "(stale)"), (4, "(eight)")], false);
    pdf.object_stream(9, &[(3, "(nine)"), (5, "(a)"), (5, "(b)")], true);
    pdf.entries.remove(&4);
    pdf.entries.insert(2, (1, 9, 0));
    same(&pdf.finish());

    // Streams that cannot be read, or only in part.
    let cases: &[(&str, &[u8])] = &[
        ("/Type /ObjStm /N 1", b"1 0 (no first)"),
        ("/Type /ObjStm /First 4", b"1 0 (no count)"),
        ("/Type /ObjStm /N 1 /First -1", b"1 0 (negative)"),
        ("/Type /ObjStm /N 1 /First 99", b"1 0 (past the end)"),
        ("/Type /ObjStm /N 1 /First 4", b"1\xff0 (not text)"),
        (
            "/Type /ObjStm /N 1 /First 4 /Filter /FlateDecode",
            b"not zlib",
        ),
        (
            "/Type /ObjStm /N 3 /First 12",
            b"1 0 2 99 3 3   \n (spaces)",
        ),
        ("/Type /ObjStm /N 2 /First 8", b"1 0 x 2 (one) ) (bad)"),
        ("/Type /ObjStm /N 2 /First 8", b"1 0 2 2 [[[]]]"),
        ("/Type /ObjStm /N 0 /First 0", b""),
        (
            "/Type /ObjStm /N 1 /First 4 /DecodeParms << /Predictor 2 >>",
            b"1 0 7",
        ),
    ];
    for (dict, data) in cases {
        let mut pdf = Pdf::new();
        pdf.stream(9, &format!("{dict} /Length {}", data.len()), data);
        pdf.entries.insert(1, (2, 9, 0));
        same(&pdf.finish());
    }
}

#[test]
fn referenced_lengths_read_as_before() {
    // To an integer at an offset, to a member, to nothing, to itself, to
    // another generation, to a stream, and through a chain of references
    // that only the objects read late resolve.
    let lengths = [
        "5 0 R", "6 0 R", "99 0 R", "3 0 R", "5 1 R", "7 0 R", "8 0 R",
    ];
    for length in lengths {
        let mut pdf = Pdf::new();
        pdf.stream(3, &format!("/Length {length}"), b"hello");
        pdf.object(5, b"5");
        pdf.object_stream(9, &[(6, "5"), (8, "10 0 R"), (10, "5")], true);
        pdf.stream(7, "/Length 3", b"abc");
        same(&pdf.finish());
    }
    // A length read late through a member no entry places.
    let mut pdf = Pdf::new();
    pdf.stream(3, "/Length 6 0 R", b"hello");
    pdf.object_stream(9, &[(6, "5")], false);
    pdf.entries.remove(&6);
    same(&pdf.finish());
    // A length in an object stream whose own length is a reference.
    let mut pdf = Pdf::new();
    pdf.stream(3, "/Length 6 0 R", b"hello");
    let (first, data) = object_stream_data(&[(6, "5")]);
    pdf.object(4, format!("{}", data.len()).as_bytes());
    pdf.stream(
        9,
        &format!("/Type /ObjStm /N 1 /First {first} /Length 4 0 R"),
        &data,
    );
    pdf.entries.insert(6, (2, 9, 0));
    same(&pdf.finish());
}

#[test]
fn a_length_in_its_own_object_stream_does_not_recurse() {
    // The loader replaced recursed here until the stack ran out.
    let mut pdf = Pdf::new();
    let (first, data) = object_stream_data(&[(6, "40")]);
    pdf.stream(
        9,
        &format!("/Type /ObjStm /N 1 /First {first} /Length 6 0 R"),
        &data,
    );
    pdf.entries.insert(6, (2, 9, 0));
    // The end of its data is found without the length.
    let doc = load(&pdf.finish()).unwrap();
    assert_eq!(doc.objects[&(6, 0)].as_i64().unwrap(), 40);
    // Nor through a ring of object streams.
    let mut pdf = Pdf::new();
    for n in 1..=40u32 {
        let next = n % 40 + 1;
        let (first, data) = object_stream_data(&[(100 + n, "40")]);
        pdf.stream(
            n,
            &format!(
                "/Type /ObjStm /N 1 /First {first} /Length {} 0 R",
                100 + next
            ),
            &data,
        );
        pdf.entries.insert(100 + n, (2, n, 0));
    }
    assert!(load(&pdf.finish()).is_ok());
}

#[test]
fn a_length_is_resolved_once() {
    // Streams whose lengths all lead into one large object stream: it is
    // read once, not once a stream.
    let big = format!("[{}]", "0 ".repeat(10_000));
    let mut pdf = Pdf::new();
    pdf.object_stream(9, &[(6, "3"), (7, &big)], false);
    for n in 10..1010 {
        pdf.stream(n, "/Length 6 0 R", b"abc");
    }
    let pdf = pdf.finish();
    same(&pdf);
    let (_, spent) = load_spending(&pdf).unwrap();
    assert!(spent.values < 50_000, "{spent:?}");
}

#[test]
fn members_at_one_offset_spend_the_budget() {
    // Many numbers naming one large array, which the loader being
    // replaced parsed once a number (a 2.5 KB file reached 1.35 GB).
    let index: String = (1..=1000).map(|n| format!("{n} 0 ")).collect();
    let data = format!("{index}[{}]", "0 ".repeat(10_000));
    let mut pdf = Pdf::new();
    pdf.stream(
        9,
        &format!(
            "/Type /ObjStm /N 1000 /First {} /Length {}",
            index.len(),
            data.len()
        ),
        data.as_bytes(),
    );
    let err = load(&pdf.finish()).unwrap_err().to_string();
    assert_eq!(err, "too much work reading objects");
}

#[test]
fn object_stream_bytes_are_bounded_per_document() {
    // Streams inflating to nothing still spend what they store, and every
    // stream inflated counts.
    let empty = stored_zlib(b"");
    let mut padded = empty.clone();
    padded.resize(super::MAX_OBJSTM_BYTES / 4, b' ');
    let mut pdf = Pdf::new();
    for n in 1..=5 {
        pdf.stream(
            n,
            &format!(
                "/Type /ObjStm /N 0 /First 0 /Filter /FlateDecode /Length {}",
                padded.len()
            ),
            &padded,
        );
    }
    let err = load(&pdf.finish()).unwrap_err().to_string();
    assert!(err.contains("object stream bytes"), "{err}");

    let data = vec![b' '; 20 << 20];
    let mut pdf = Pdf::new();
    for n in 1..=4 {
        let deflated = stored_zlib(&data);
        pdf.stream(
            n,
            &format!(
                "/Type /ObjStm /N 0 /First 0 /Filter /FlateDecode /Length {}",
                deflated.len()
            ),
            &deflated,
        );
    }
    let err = load(&pdf.finish()).unwrap_err().to_string();
    assert!(err.contains("object stream bytes"), "{err}");
}

#[test]
fn a_long_chain_of_filters_is_cheap_or_refused() {
    let document = |filter: &str, params: &str, data: &[u8]| {
        let mut pdf = Pdf::new();
        let filters = filter.repeat(20_000);
        let length = data.len();
        let dict = format!(
            "/Type /ObjStm /N 0 /First 0 /Filter [{filters}] /DecodeParms << {params} >> /Length {length}"
        );
        pdf.stream(1, &dict, data);
        pdf.finish()
    };
    // Copying the parameters for every filter took 13 seconds.
    let large = format!("/P [{}]", "0 ".repeat(140_000));
    let start = std::time::Instant::now();
    load(&document("/ASCII85Decode", &large, b"~>")).unwrap();
    assert!(start.elapsed().as_secs() < 3, "{:?}", start.elapsed());
    // Every layer sets a predictor's row aside.
    let rows = "/Predictor 12 /Columns 16777216";
    let err = load(&document("/FlateDecode", rows, b"")).unwrap_err();
    assert_eq!(
        err.to_string(),
        "too much work reading object stream predictor rows"
    );
}

#[test]
fn the_copy_its_own_entry_leads_to_counts() {
    // An update replaced object 4, and the entry for object 0, wrongly in
    // use, leads to the first object in the file: the old one.
    let text = |doc: &Document, n| doc.objects[&(n, 0)].as_str().unwrap().to_vec();
    let mut pdf = Pdf::new();
    pdf.object(4, b"(old)");
    pdf.object(4, b"(new)");
    pdf.entries.insert(0, (1, 0, 0));
    assert_eq!(text(&load(&pdf.finish()).unwrap(), 4), b"new");
    // The same with the new one in an object stream.
    let mut pdf = Pdf::new();
    pdf.object(4, b"(old)");
    pdf.object_stream(9, &[(4, "(new)")], false);
    pdf.entries.insert(0, (1, 0, 0));
    assert_eq!(text(&load(&pdf.finish()).unwrap(), 4), b"new");
    // One that only another entry leads to is better than none.
    let mut pdf = Pdf::new();
    let at = pdf.object(4, b"(only)");
    pdf.entries.insert(4, (1, 1 << 30, 0));
    pdf.entries.insert(5, (1, at, 0));
    assert_eq!(text(&load(&pdf.finish()).unwrap(), 4), b"only");
}

#[test]
fn objects_lost_in_object_streams_are_reported() {
    let lost = |members: &[(u32, &str)], change: &dyn Fn(&mut Pdf)| {
        let mut pdf = Pdf::new();
        pdf.object(1, b"(old)");
        pdf.object_stream(9, members, false);
        change(&mut pdf);
        crate::load::load(&pdf.finish()).unwrap().lost
    };
    assert_eq!(lost(&[(2, "(two)"), (3, "3")], &|_| {}), None);
    // One that does not parse and that no entry lists.
    let unlisted = |pdf: &mut Pdf| {
        pdf.entries.remove(&3);
    };
    assert_eq!(lost(&[(2, "(two)"), (3, ")")], &unlisted), Some(9));
    // One that an old copy would stand in for.
    let masked = |pdf: &mut Pdf| {
        let old = pdf.bytes.windows(7).position(|w| w == b"1 0 obj").unwrap();
        pdf.entries.insert(5, (1, old as u32, 0));
    };
    assert_eq!(lost(&[(1, ")")], &masked), Some(9));
    // One that an update replaced, or that is no object at all.
    let updated = |pdf: &mut Pdf| {
        pdf.object(2, b"(new)");
    };
    assert_eq!(lost(&[(2, ")")], &updated), None);
    assert_eq!(lost(&[(2, "(two)"), (3, " ")], &unlisted), None);
}

#[test]
fn streams_with_a_wrong_length_are_read_to_their_end() {
    let read = |body: &[u8]| {
        let mut pdf = Pdf::new();
        pdf.object(3, body);
        pdf.object(4, b"(next)");
        pdf.object(5, b"6 0 R");
        pdf.object(6, b"3");
        let loaded = crate::load::load(&pdf.finish()).unwrap();
        assert_eq!(
            loaded.doc.objects[&(4, 0)].as_str().unwrap(),
            b"next".as_slice()
        );
        let stream = loaded.doc.objects[&(3, 0)].as_stream().unwrap();
        let length = stream.dict.get(b"Length").unwrap().as_i64().unwrap();
        assert_eq!(length as usize, stream.content.len());
        assert!(loaded.repaired.iter().all(|&id| id == (3, 0)));
        (stream.content.clone(), loaded.repaired.len())
    };
    // Right ones, with `endstream` where it should be, after more
    // whitespace, or left out; also through a reference to a reference.
    for body in [
        &b"<< /Length 3 >> stream\nabc\nendstream"[..],
        b"<< /Length 3 >> stream\nabcendstream",
        b"<< /Length 3 >> stream\nabc \r\n\nendstream",
        b"<< /Length 3 >> stream\nabc",
        b"<< /Length 6 0 R >> stream\nabc\nendstream",
        b"<< /Length 5 0 R >> stream\nabc\nendstream",
    ] {
        let expected = (b"abc".to_vec(), 0);
        assert_eq!(read(body), expected, "{}", String::from_utf8_lossy(body));
    }
    // Wrong, missing, of another type, or leading nowhere.
    for length in [
        "/Length 1",
        "/Length 2",
        "/Length 4",
        "/Length 5",
        "/Length 99999",
        "/Length -1",
        "/Length 9223372036854775807",
        "",
        "/Length /x",
        "/Length 3.0",
        "/Length 99 0 R",
        "/Length 3 0 R",
        "/Length 4 0 R",
    ] {
        for eol in ["\n", "\r\n", "\r", ""] {
            for end in ["endstream", ""] {
                let after = if eol == "\r\n" { eol } else { "\n" };
                let body = format!("<< {length} >> stream{after}abc{eol}{end}");
                if (length, eol, end) == ("/Length 4", "\n", "endstream")
                    || (length, eol, end) == ("/Length 4", "\r", "endstream")
                    || (length, eol, end) == ("/Length 4", "\r\n", "endstream")
                    || (length, eol, end) == ("/Length 5", "\r\n", "endstream")
                    || (end.is_empty() && length.starts_with("/Length") && length.len() == 9)
                {
                    // The length takes in the end of line, which is right.
                    continue;
                }
                let (content, repaired) = read(body.as_bytes());
                // Without `endstream` the end of line is that of `endobj`.
                let content = content.strip_suffix(eol.as_bytes()).unwrap_or(&content);
                assert_eq!((content, repaired), (&b"abc"[..], 1), "{body}");
            }
        }
    }
    assert_eq!(read(b"<< /Length 9 >> stream\nendstream"), (vec![], 1));
    // The last byte of the data is a CR.
    let body = b"<< /Length 1 >> stream\nabc\r\nendstream";
    assert_eq!(read(body), (b"abc\r".to_vec(), 1));
    // Data that could pass for whitespace.
    for data in [&[0; 4][..], &[b' '; 40]] {
        let body = [&b"<< /Length 1 >> stream\n"[..], data, b"\nendstream"].concat();
        assert_eq!(read(&body), (data.to_vec(), 1));
    }
    // Data with the keywords in it, whose own end is told apart.
    for data in [
        "(endstream) x",
        "(endobj) x",
        "/endstreamGS gs",
        "a\nendstreams b",
        "endobj endobj x",
        "a endstream b",
    ] {
        for length in ["3", "9999", "99 0 R"] {
            for end in ["\nendstream", "endstream", "\nendstream % x", ""] {
                let body = format!("<< /Length {length} >> stream\n{data}{end}");
                assert_eq!(read(body.as_bytes()), (data.into(), 1), "{body}");
            }
        }
    }
    // Right lengths found late, then more than a few blanks or a comment.
    for (gap, extra) in [("     ", "     "), (" %x\n", " %x")] {
        let body = format!("<< /Length 5 0 R >> stream\n(ee)endstream) x{gap}endstream");
        let (content, _) = read(body.as_bytes());
        assert_eq!(content, format!("(ee)endstream) x{extra}").as_bytes());
    }
}

#[test]
fn an_object_stream_with_a_wrong_length_keeps_its_objects() {
    let (first, data) = object_stream_data(&[(6, "3"), (7, ")")]);
    let load = |length: &str, entries: &[u32]| {
        let mut pdf = Pdf::new();
        let dict = format!("/Type /ObjStm /N 2 /First {first} {length}");
        pdf.stream(9, &dict, &data);
        for &n in entries {
            pdf.entries.insert(n, (2, 9, 0));
        }
        pdf.stream(1, "/Length 6 0 R", b"abc");
        crate::load::load(&pdf.finish()).unwrap()
    };
    for length in ["/Length 2", "", "/Length /x", "/Length 99 0 R"] {
        // One that does not parse only matters if an entry names it.
        let loaded = load(length, &[6]);
        assert_eq!((loaded.lost, loaded.repaired), (None, vec![(9, 0)]));
        let object = |n| &loaded.doc.objects[&(n, 0)];
        assert_eq!(object(6).as_i64().unwrap(), 3);
        // A length in it is found too.
        assert_eq!(object(1).as_stream().unwrap().content, b"abc");
        assert_eq!(load(length, &[6, 7]).lost, Some(9));
    }
}

#[test]
fn a_page_with_a_wrong_length_keeps_its_content() {
    let mut pdf = Pdf::new();
    pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R >>");
    pdf.object(2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>");
    let page = "/Type /Page /Parent 2 0 R /MediaBox [0 0 9 9] /Contents 4 0 R";
    pdf.object(3, format!("<< {page} >>").as_bytes());
    pdf.stream(4, "/Length 7", b"1 0 0 rg 1 2 3 4 re f");
    pdf.trailer = "/Root 1 0 R".into();
    let (out, stats) = crate::compress_bytes(&pdf.finish(), &Default::default()).unwrap();
    assert_eq!(
        stats.log,
        ["repaired obj 4 0: end of its stream found without its /Length"]
    );
    let out = lopdf::Document::load_mem(&out).unwrap();
    let page = *out.get_pages().values().next().unwrap();
    let content = out.get_page_content(page);
    assert!(content.starts_with(b"1 0 0 rg 1 2 3 4 re f"), "{content:?}");
}

#[test]
fn repairs_of_object_streams_are_logged_if_used() {
    let log = |used: bool| {
        let mut pdf = Pdf::new();
        let pages = "<< /Type /Pages /Kids [3 0 R] /Count 1 >>";
        let (first, data) = object_stream_data(&[(2, pages)]);
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R >>");
        pdf.object(2, pages.as_bytes());
        pdf.object(3, b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 9 9] >>");
        let dict = format!("/Type /ObjStm /N 1 /First {first} /Length 2");
        pdf.stream(9, &dict, &data);
        if used {
            pdf.entries.insert(2, (2, 9, 0));
        }
        pdf.trailer = "/Root 1 0 R".into();
        let (_, stats) = crate::compress_bytes(&pdf.finish(), &Default::default()).unwrap();
        stats.log
    };
    assert_eq!(
        log(true),
        ["repaired obj 9 0: end of its stream found without its /Length"]
    );
    assert!(log(false).is_empty());
}

#[test]
fn repairs_change_nothing_else() {
    let mut rng = Rng(0x4e9a_12d5);
    let mut whole = 0;
    for _ in 0..10_000 {
        let pdf = random_document(&mut rng, None);
        let (Ok(repaired), Ok(before)) =
            (crate::load::load(&pdf), crate::load::load_with(&pdf, false))
        else {
            continue;
        };
        if repaired.repaired.is_empty() && repaired.lost.is_none() {
            for (id, object) in &before.doc.objects {
                let found = repaired.doc.objects.get(id);
                let table = &repaired.doc.reference_table;
                if found.is_none() {
                    // A copy that is out of date, or in an object stream that
                    // is: then the document is refused.
                    let has = |number| repaired.doc.objects.keys().any(|id| id.0 == number);
                    assert!(match table.get(id.0) {
                        Some(XrefEntry::Normal { .. }) => true,
                        Some(XrefEntry::Compressed { container, .. }) => !has(*container),
                        None => table.freed.contains(&id.0) || has(id.0),
                    });
                    continue;
                }
                // Where the entry leads to something else, either copy that
                // was found is a guess.
                if let Some(XrefEntry::Normal { offset, .. }) = table.get(id.0)
                    && let header = format!("{} {} obj", id.0, id.1)
                    && !pdf[*offset as usize..].starts_with(header.as_bytes())
                {
                    continue;
                }
                if !matches!(object, Object::Dictionary(_)) {
                    assert_eq!(found, Some(object));
                    whole += 1;
                }
            }
        }
    }
    assert!(whole > 10_000, "{whole}");
}

#[test]
fn lengths_through_many_references_are_followed() {
    let mut pdf = Pdf::new();
    pdf.stream(1, "/Length 10 0 R", b"a\nendstream b");
    for n in 10..26 {
        pdf.object(n, format!("{} 0 R", n + 1).as_bytes());
    }
    pdf.object(26, b"13");
    let loaded = crate::load::load(&pdf.finish()).unwrap();
    let stream = loaded.doc.objects[&(1, 0)].as_stream().unwrap();
    assert_eq!(stream.content, b"a\nendstream b");
    assert_eq!(loaded.repaired, []);
    // With more in a row, a document is not read.
    let mut pdf = Pdf::new();
    for n in 10..27 {
        pdf.object(n, format!("{} 0 R", n + 1).as_bytes());
    }
    pdf.object(27, b"13");
    let err = crate::load::load(&pdf.finish()).unwrap_err().to_string();
    assert_eq!(err, "too much work reading references");
}

#[test]
fn repaired_streams_spend_what_they_copy() {
    let data = vec![b'x'; 100_000];
    for length in ["/Length 1", "", "/Length 99 0 R"] {
        let mut pdf = Pdf::new();
        pdf.stream(1, length, &data);
        let (_, spent) = load_spending(&pdf.finish()).unwrap();
        assert!(
            spent.bytes >= 100_000 && spent.scanned >= 100_000,
            "{spent:?}"
        );
        // Without an end at all, up to that of the file.
        let mut bytes = format!("%PDF-1.5\n1 0 obj << {length} >> stream\n").into_bytes();
        let start = bytes.len();
        bytes.extend(&data);
        let at = bytes.len() + 1;
        bytes.extend(b"\nxref\n0 2\n0000000000 65535 f \n0000000009 00000 n \n");
        bytes.extend(format!("trailer << /Size 2 >>\nstartxref\n{at}\n%%EOF").bytes());
        let (doc, spent) = load_spending(&bytes).unwrap();
        let stream = doc.objects[&(1, 0)].as_stream().unwrap();
        assert_eq!(stream.content, bytes[start..]);
        assert!(
            spent.bytes >= 100_000 && spent.scanned >= 100_000,
            "{spent:?}"
        );
    }
}

#[test]
fn wrong_lengths_do_not_spend_what_they_skip() {
    let mut pdf = Pdf::new();
    for n in 1..2_000 {
        pdf.stream(n, "/Length 999999", &[b'x'; 1000]);
    }
    let (_, spent) = load_spending(&pdf.finish()).unwrap();
    assert!(spent.scanned < 10_000_000, "{spent:?}");
}

#[test]
fn searches_for_the_end_of_streams_spend_the_budget() {
    // Many headers in one long run without an end.
    let mut pdf = Pdf::new();
    let mut body = Vec::new();
    let mut starts = Vec::new();
    for n in 10..20_000 {
        starts.push((n, body.len() as u32));
        body.extend(format!("{n} 0 obj<<>>stream\n").bytes());
    }
    let at = pdf.object(1, &body) + "1 0 obj\n".len() as u32;
    for (n, start) in starts {
        pdf.entries.insert(n, (1, at + start, 0));
    }
    let err = load(&pdf.finish()).unwrap_err().to_string();
    assert_eq!(err, "too much work reading objects");
}

#[test]
fn huge_object_numbers_are_refused() {
    let mut pdf = Pdf::new();
    pdf.object(1, b"(one)");
    let mut bytes = pdf.bytes;
    let at = bytes.len();
    bytes.extend(b"xref\n0 1\n0000000000 65535 f \n4294967293 1\n0000000009 00000 n \n");
    bytes.extend(b"trailer\n<< /Size 4294967294 >>\nstartxref\n");
    bytes.extend(format!("{at}\n%%EOF\n").bytes());
    let err = load(&bytes).unwrap_err().to_string();
    assert_eq!(err, "too much work reading object numbers");
}

#[test]
fn large_documents_may_take_more() {
    let small = crate::load::allowance(1000);
    let large = crate::load::allowance(3 << 30);
    // A small file may not hold values by the gigabyte.
    assert!(small.values < 7_001_000 && small.bytes < 257 << 20);
    // A large one may be all stream data, or all small objects.
    assert!(large.bytes > 6 << 30 && large.scanned > 12 << 30);
    assert!(large.values > 700_000_000);
}

#[test]
fn an_empty_filter_list_decodes_to_nothing() {
    // An object stream, and a length read from it.
    let mut pdf = Pdf::new();
    let (first, data) = object_stream_data(&[(2, "(two)"), (3, "42")]);
    let dict = format!(
        "/Type /ObjStm /N 2 /First {first} /Filter [] /Length {}",
        data.len()
    );
    pdf.stream(1, &dict, &data);
    pdf.entries.insert(2, (2, 1, 0));
    pdf.entries.insert(3, (2, 1, 1));
    pdf.stream(4, "/Length 3 0 R", &[b'a'; 40]);
    same(&pdf.finish());
    // A cross-reference stream.
    let mut pdf = Pdf::new();
    pdf.object(1, b"(one)");
    let mut pdf = pdf.finish();
    let at = pdf.windows(11).position(|w| w == b"/Type /XRef").unwrap() + 11;
    pdf.splice(at..at, *b" /Filter []");
    same(&pdf);
}

#[test]
fn members_at_one_offset_spend_what_they_scan() {
    // Each number names the start of an unterminated string, or of a long
    // run of spaces: nothing is built, but every read scans to the end.
    for (open, fill) in [(b'(', b'a'), (b' ', b' ')] {
        let k = 300;
        let index = "2 0 ".repeat(k);
        let mut data = index.clone().into_bytes();
        data.push(open);
        data.extend(std::iter::repeat_n(fill, 8 << 20));
        let deflated = stored_zlib(&data);
        let mut pdf = Pdf::new();
        let dict = format!(
            "/Type /ObjStm /N {k} /First {} /Filter /FlateDecode /Length {}",
            index.len(),
            deflated.len()
        );
        pdf.stream(1, &dict, &deflated);
        let err = load(&pdf.finish()).unwrap_err().to_string();
        assert_eq!(err, "too much work reading objects");
    }
}

#[test]
fn entries_into_one_long_object_spend_what_they_scan() {
    // Entries at every offset into a run of spaces before an unterminated
    // string: each read scans the rest.
    let mut pdf = Pdf::new();
    let base = pdf.bytes.len() as u32;
    pdf.bytes.extend(std::iter::repeat_n(b' ', 1000));
    pdf.bytes.extend_from_slice(b"1 0 obj (");
    pdf.bytes.extend(std::iter::repeat_n(b'a', 8 << 20));
    for i in 0..1000 {
        pdf.entries.insert(i + 1, (1, base + i, 0));
    }
    let err = load(&pdf.finish()).unwrap_err().to_string();
    assert_eq!(err, "too much work reading objects");
}

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }

    fn pick<'a>(&mut self, from: &[&'a str]) -> &'a str {
        from[self.below(from.len())]
    }
}

const VALUES: &[&str] = &[
    "0",
    "5",
    "-3",
    "4.5",
    "null",
    "true",
    "(s)",
    "<41>",
    "/N",
    "[1 2]",
    "<< /A 1 >>",
    "1 0 R",
    "[[[]]]",
    "(",
    ")",
    "]",
    "<<",
    "12abc",
];

/// A small document mixing objects, streams, object streams and lengths
/// of every kind, with entries that are mostly right, encrypted if `scheme`
/// says how (which must not change lengths).
fn random_document(rng: &mut Rng, scheme: Option<Scheme>) -> Vec<u8> {
    let mut pdf = Pdf::new();
    if let Some(scheme) = scheme {
        pdf.encrypt(13, scheme);
    }
    let mut offsets = Vec::new();
    for _ in 0..1 + rng.below(8) {
        let n = 1 + rng.below(12) as u32;
        let at = match rng.below(5) {
            0 | 1 => pdf.object(n, rng.pick(VALUES).as_bytes()),
            2 => {
                let data = &b"stream data"[..rng.below(12)];
                let length = match rng.below(4) {
                    0 => format!("{}", data.len()),
                    1 => format!("{}", rng.below(14)),
                    _ => format!("{} {} R", 1 + rng.below(12), rng.below(4) / 3),
                };
                pdf.stream(n, &format!("/Length {length}"), data)
            }
            _ => {
                let members: Vec<(u32, &str)> = (0..rng.below(5))
                    .map(|_| (1 + rng.below(12) as u32, rng.pick(VALUES)))
                    .collect();
                let (first, mut data) = object_stream_data(&members);
                if rng.below(4) == 0 && !data.is_empty() {
                    let i = rng.below(data.len());
                    data[i] = b"0 9[(\n"[rng.below(6)];
                }
                let first = if rng.below(5) == 0 {
                    rng.below(20)
                } else {
                    first
                };
                let mut dict = format!("/Type /ObjStm /First {first}");
                if rng.below(8) != 0 {
                    dict += &format!(" /N {}", members.len());
                }
                let data = if rng.below(2) == 0 {
                    dict += " /Filter /FlateDecode";
                    stored_zlib(&data)
                } else {
                    data
                };
                dict += &format!(" /Length {}", data.len());
                let at = pdf.stream(n, &dict, &data);
                for (i, (member, _)) in members.iter().enumerate() {
                    if rng.below(4) != 0 {
                        pdf.entries.insert(*member, (2, n, i as u16));
                    }
                }
                at
            }
        };
        offsets.push(at);
    }
    for _ in 0..rng.below(4) {
        let n = 1 + rng.below(12) as u32;
        let entry = match rng.below(3) {
            0 => (1, offsets[rng.below(offsets.len())], rng.below(2) as u16),
            1 => (2, 1 + rng.below(12) as u32, rng.below(3) as u16),
            _ => (0, 0, 0),
        };
        pdf.entries.insert(n, entry);
    }
    pdf.finish()
}

#[test]
fn random_documents_read_as_before() {
    let mut rng = Rng(0x05ee_d0b1_ec75);
    let (mut compared, mut with_members) = (0, 0);
    for case in 0..40_000 {
        let pdf = random_document(&mut rng, None);
        // The loader replaced recursed without end on a length that
        // leads back into its own object stream, and refused some object
        // streams that it would have read.
        if lopdf_would_recurse(&pdf)
            || has_strays(&pdf)
            || matches!(crate::load::before::load(&pdf), Ok((_, Some(_))))
        {
            continue;
        }
        compared += 1;
        if let Some(why) = difference(&pdf) {
            panic!("case {case}: {why}\n{}", String::from_utf8_lossy(&pdf));
        }
        if let Ok(doc) = load(&pdf)
            && doc.reference_table.entries.iter().any(|(&n, entry)| {
                matches!(entry, XrefEntry::Compressed { .. }) && doc.objects.contains_key(&(n, 0))
            })
        {
            with_members += 1;
        }
    }
    assert!(
        compared > 14_000 && with_members > 3_500,
        "{compared} {with_members}"
    );
}

#[test]
fn random_encrypted_documents_read_as_before() {
    let mut rng = Rng(0x0dec_0de5_eed5);
    let schemes = [Scheme::rc4(40), Scheme::rc4(128)];
    let (mut compared, mut with_members) = (0, 0);
    for case in 0..30_000 {
        let pdf = random_document(&mut rng, Some(schemes[case % 2].clone()));
        // An object ended at the first `endobj`, even in a string.
        let open_string = b"obj\n(\nendobj";
        if lopdf_would_recurse(&pdf)
            || has_strays(&pdf)
            || pdf.windows(12).any(|w| w == open_string)
        {
            continue;
        }
        let doc = load(&pdf).unwrap();
        // Object streams were unpacked in no fixed order, which showed when
        // one held another.
        let placed = |entry: &XrefEntry| match *entry {
            XrefEntry::Compressed { container, .. } => Some(container),
            _ => None,
        };
        let entries = &doc.reference_table.entries;
        if entries
            .values()
            .filter_map(placed)
            .any(|container| entries.get(&container).and_then(placed).is_some())
        {
            continue;
        }
        compared += 1;
        if let Some(why) = difference(&pdf) {
            panic!("case {case}: {why}\n{}", String::from_utf8_lossy(&pdf));
        }
        assert!(doc.decrypted);
        if entries
            .iter()
            .any(|(&n, entry)| placed(entry).is_some() && doc.objects.contains_key(&(n, 0)))
        {
            with_members += 1;
        }
    }
    assert!(
        compared > 14_000 && with_members > 3_500,
        "{compared} {with_members}"
    );
}

/// Whether an entry leads to a copy of an object that has another entry of
/// its own. Which copy counted used to depend on their numbers.
fn has_strays(pdf: &[u8]) -> bool {
    let Ok(doc) = load(pdf) else { return false };
    let xref = &doc.reference_table;
    xref.entries.iter().any(|(&n, entry)| {
        let XrefEntry::Normal { offset, .. } = *entry else {
            return false;
        };
        let rest = pdf.get(offset as usize..).unwrap_or_default();
        let digits = rest.iter().take_while(|c| c.is_ascii_digit()).count();
        let Ok(number) = String::from_utf8_lossy(&rest[..digits]).parse::<u32>() else {
            return false;
        };
        number != n
            && match xref.get(number) {
                Some(&XrefEntry::Normal { offset: own, .. }) => own != offset,
                entry => matches!(entry, Some(XrefEntry::Compressed { .. })),
            }
    })
}

/// Whether resolving lengths would go round forever in the loader being
/// replaced: an object stream is read through its entry, which may place
/// it in another object stream, and a stream's length is read through the
/// entry it names. Rings of entries only at offsets are caught there.
fn lopdf_would_recurse(pdf: &[u8]) -> bool {
    let Ok(doc) = load(pdf) else { return false };
    let xref = &doc.reference_table;
    let mut next = BTreeMap::new();
    for (&n, entry) in &xref.entries {
        match *entry {
            XrefEntry::Compressed { container, .. } => {
                next.insert(n, container);
            }
            XrefEntry::Normal { offset, .. } => {
                let Some(rest) = pdf.get(offset as usize..) else {
                    continue;
                };
                let text = String::from_utf8_lossy(rest);
                let head = text.split("stream").next().unwrap_or("");
                if let Some(rest) = head.split("/Length ").nth(1)
                    && let Some(target) = rest.split(' ').next().and_then(|t| t.parse().ok())
                {
                    next.insert(n, target);
                }
            }
        }
    }
    let compressed = |n: &u32| matches!(xref.get(*n), Some(XrefEntry::Compressed { .. }));
    next.keys().any(|&start| {
        let mut ring = vec![start];
        let mut at = start;
        while let Some(&to) = next.get(&at) {
            if to == start {
                return ring.iter().any(compressed);
            }
            if ring.contains(&to) || ring.len() > next.len() {
                return false;
            }
            ring.push(to);
            at = to;
        }
        false
    })
}

/// Real documents read as before:
/// `PDFDIET_PDF_LIST=list.txt cargo test --release objects_of_real -- --ignored --nocapture`
#[test]
#[ignore]
fn objects_of_real_documents_read_as_before() {
    let list = std::env::var("PDFDIET_PDF_LIST").expect("PDFDIET_PDF_LIST");
    let (mut compared, mut encrypted) = (0, 0);
    let mut differ = Vec::new();
    let mut worst = (0, 0, 0, 0);
    for path in std::fs::read_to_string(list).unwrap().lines() {
        let Ok(pdf) = std::fs::read(path) else {
            continue;
        };
        if let Ok((_, spent)) = load_spending(&pdf) {
            worst.0 = worst.0.max(spent.values);
            worst.1 = worst.1.max(spent.bytes);
            worst.2 = worst.2.max(spent.objstm);
            worst.3 = worst.3.max(spent.scanned);
            println!(
                "SPENT {} {} {} {} {} {path}",
                spent.values,
                spent.bytes,
                spent.objstm,
                spent.scanned,
                pdf.len()
            );
        }
        if load(&pdf).is_ok_and(|doc| doc.decrypted || crate::load::is_closed(&doc)) {
            encrypted += 1;
            println!("ENCRYPTED {path}");
        }
        compared += 1;
        if let Some(why) = difference(&pdf) {
            differ.push(format!("{path}: {}", &why[..why.len().min(2000)]));
        }
    }
    println!("compared {compared}, of them encrypted {encrypted}, worst {worst:?}");
    assert!(differ.is_empty(), "{}", differ.join("\n"));
}

/// What the dictionary `body` of object 1 reads as.
fn dictionary(body: &str) -> Option<crate::model::Dictionary> {
    let mut pdf = Pdf::new();
    pdf.object(1, format!("<< {body} >>").as_bytes());
    let doc = load(&pdf.finish()).unwrap();
    let object = doc.objects.get(&(1, 0))?;
    Some(object.as_dict().unwrap().clone())
}

#[test]
fn odd_numbers_are_read_as_viewers_do() {
    let integers = [
        ("--5", -5),
        ("12-3", 123),
        ("-1-2", -12),
        ("+7", 7),
        ("9223372036854775807", i64::MAX),
    ];
    for (text, value) in integers {
        let read = dictionary(&format!("/K {text} /Z 7")).unwrap();
        assert_eq!(read.get(b"K").unwrap(), &Object::Integer(value), "{text}");
        assert_eq!(read.get(b"Z").unwrap(), &Object::Integer(7), "{text}");
    }
    let reals = [
        ("1e-05", 1e-5),
        ("1.5E3", 1500.0),
        ("-2e+2", -200.0),
        ("--.5", -0.5),
        ("4.", 4.0),
        ("99999999999999999999", 1e20),
        ("1e99", f32::MAX.into()),
        ("-1e99", f32::MIN.into()),
    ];
    for (text, value) in reals {
        let read = dictionary(&format!("/K {text} /Z 7")).unwrap();
        assert_eq!(read.get(b"K").unwrap(), &Object::Real(value), "{text}");
        assert_eq!(read.get(b"Z").unwrap(), &Object::Integer(7), "{text}");
    }
    // No viewer reads these.
    for text in ["-", ".", "+-5", "-."] {
        assert!(dictionary(&format!("/K {text} /Z 7")).is_none(), "{text}");
    }
}

#[test]
fn what_is_not_well_formed_does_not_take_its_object_along() {
    let null = Object::Null;
    let name = |name: &[u8]| Object::Name(name.to_vec());
    let int = Object::Integer;
    let deep = format!("{}x{}", "(".repeat(300), ")".repeat(300));
    let cases = [
        ("/K /A#", name(b"A#")),
        ("/K /A#1", name(b"A#1")),
        ("/K /A#G1#42", name(b"A#G1B")),
        // References to objects that cannot be.
        ("/K 18446744073386459286 0 R", null.clone()),
        ("/K 5 65536 R", null.clone()),
        (
            "/K [1 5 65536 R 2]",
            vec![int(1), null.clone(), int(2)].into(),
        ),
        // Words that are no objects.
        ("/K foo", null.clone()),
        ("/K [1 foo 2]", vec![int(1), null.clone(), int(2)].into()),
        ("/K { /L 1", int(1)),
        ("foo /K 1", int(1)),
        ("5 /K 1", int(1)),
        ("/K 1.2.3", Object::Real(1.2)),
    ];
    for (body, value) in cases {
        let read = dictionary(&format!("{body} /Z 7")).unwrap_or_else(|| panic!("{body}"));
        let key: &[u8] = if body.contains("/L") { b"L" } else { b"K" };
        assert_eq!(read.get(key).unwrap(), &value, "{body}");
        assert_eq!(read.get(b"Z").unwrap(), &int(7), "{body}");
    }
    let read = dictionary("/K <4G1> /L <4142>").unwrap();
    assert_eq!(read.get(b"K").unwrap().as_str().unwrap(), b"A");
    assert_eq!(read.get(b"L").unwrap().as_str().unwrap(), b"AB");
    let read = dictionary(&format!("/K {deep} /Z 7")).unwrap();
    assert_eq!(read.get(b"K").unwrap().as_str().unwrap().len(), 599);
    // An object that is cut off is not made up from what follows.
    for body in ["<< /K endobj", "<< /K 1 /L endobj", "[1 endobj", "<< /K"] {
        let mut pdf = Pdf::new();
        pdf.object(1, body.as_bytes());
        pdf.object(2, b"<< /Z 7 >>");
        let doc = load(&pdf.finish()).unwrap();
        assert!(!doc.objects.contains_key(&(1, 0)), "{body}");
        assert!(doc.objects.contains_key(&(2, 0)), "{body}");
    }
    let mut pdf = Pdf::new();
    for (n, body) in [(1, "<< /K 1"), (2, ">>"), (3, "[1"), (4, "]")] {
        pdf.object(n, body.as_bytes());
    }
    let doc = load(&pdf.finish()).unwrap();
    assert!(!doc.objects.contains_key(&(1, 0)) && !doc.objects.contains_key(&(3, 0)));
    // None at all is null.
    let mut pdf = Pdf::new();
    pdf.object(1, b"");
    assert_eq!(load(&pdf.finish()).unwrap().objects[&(1, 0)], null);
}

/// A page that needs object 5, whose content is `five`.
fn page_with(five: &[u8]) -> Pdf {
    let mut pdf = Pdf::new();
    pdf.trailer = "/Root 1 0 R".into();
    pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R >>");
    pdf.object(2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>");
    pdf.object(3, b"<< /Type /Page /Parent 2 0 R /Resources 5 0 R >>");
    pdf.object(5, five);
    pdf
}

#[test]
fn needed_objects_that_cannot_be_read_are_not_lost_silently() {
    let missing = |pdf: Pdf| {
        let pdf = pdf.finish();
        let missing = crate::load::load(&pdf).unwrap().missing;
        let refused = crate::compress_bytes(&pdf, &Default::default()).err();
        assert_eq!(missing.is_some(), refused.is_some(), "{refused:?}");
        if let Some((number, _)) = missing {
            let why = refused.unwrap().to_string();
            assert!(
                why.contains(&format!("object {number} 0 could not")),
                "{why}"
            );
        }
        missing
    };
    let bad = b"<< /A 1 ) >>";
    assert_eq!(missing(page_with(b"<< /A 1 >>")), None);
    assert_eq!(missing(page_with(bad)), Some((5, 0)));
    // What nothing refers to does not matter.
    let mut pdf = page_with(b"<< /A 1 >>");
    pdf.object(6, bad);
    assert_eq!(missing(pdf), None);
    // Nor does what is said to be nowhere, or not at all.
    let mut pdf = page_with(b"<< /A 6 0 R /B 9 0 R >>");
    pdf.entries.insert(6, (1, 0, 0));
    assert_eq!(missing(pdf), None);
    // An entry that leads past the end does.
    let mut pdf = page_with(b"<< /A 6 0 R >>");
    pdf.entries.insert(6, (1, 1 << 30, 0));
    assert_eq!(missing(pdf), Some((6, 0)));
}

#[test]
fn old_copies_do_not_stand_in_for_what_cannot_be_read() {
    let bad = b"<< /A 1 ) >>";
    // In an object stream.
    let mut pdf = page_with(b"null");
    pdf.object_stream(9, &[(5, "<< /Old 1 >>")], false);
    pdf.object(5, bad);
    let loaded = crate::load::load(&pdf.finish()).unwrap();
    assert_eq!(loaded.missing, Some((5, 0)));
    // At an offset that another entry leads to.
    let mut pdf = page_with(b"<< /Old 1 >>");
    let old = pdf.entries[&5].1;
    pdf.object(5, bad);
    pdf.entries.insert(8, (1, old, 0));
    let loaded = crate::load::load(&pdf.finish()).unwrap();
    assert_eq!(loaded.missing, Some((5, 0)));
}

#[test]
fn deleted_members_of_object_streams_stay_deleted() {
    let mut pdf = page_with(b"<< /A 6 0 R /B 7 0 R >>");
    pdf.object_stream(9, &[(6, "(six)"), (7, "(seven)")], false);
    pdf.entries.remove(&6);
    let doc = load(&pdf.finish()).unwrap();
    assert!(!doc.objects.contains_key(&(6, 0)));
    assert!(doc.objects.contains_key(&(7, 0)));
}

#[test]
fn numbers_in_use_again_name_the_new_object() {
    // The entry says generation 1; entry 8 leads to the old object.
    let mut pdf = page_with(b"(old)");
    let old = pdf.entries[&5].1;
    let at = pdf.object(6, b"(new)");
    let header = at as usize..at as usize + 7;
    pdf.bytes[header].copy_from_slice(b"5 1 obj");
    pdf.entries.remove(&6);
    pdf.entries.insert(5, (1, at, 1));
    pdf.entries.insert(8, (1, old, 0));
    let doc = load(&pdf.finish()).unwrap();
    let five: Vec<_> = doc.objects.keys().filter(|id| id.0 == 5).collect();
    assert_eq!(five, [&(5, 1)]);
}

#[test]
fn encrypted_objects_with_a_comment_in_the_header_are_read() {
    let mut pdf = page_with(b"null");
    pdf.encrypt(13, Scheme::rc4(128));
    pdf.trailer += " /Root 1 0 R";
    let at = pdf.object(5, b"<< /A 1 >>") as usize;
    pdf.bytes.splice(at..at + 7, *b"5 0 %c\nobj");
    let loaded = crate::load::load(&pdf.finish()).unwrap();
    assert_eq!(loaded.missing, None);
    assert!(loaded.doc.decrypted);
    assert!(loaded.doc.objects.contains_key(&(5, 0)));
    // And one that cannot be read is missed.
    let mut pdf = page_with(b"null");
    pdf.encrypt(13, Scheme::rc4(128));
    pdf.trailer += " /Root 1 0 R";
    pdf.object(5, b"<< /A 1 ) >>");
    let loaded = crate::load::load(&pdf.finish()).unwrap();
    assert_eq!(loaded.missing, Some((5, 0)));
}

#[test]
fn object_streams_with_unusual_filters_are_read() {
    let (first, data) = object_stream_data(&[(2, "(two)"), (3, "(three)")]);
    let padded = [&data[..], &[b' '; 8][..]].concat();
    let rows: Vec<u8> = padded[..padded.len() / 4 * 4]
        .chunks(4)
        .flat_map(|row| [&[0], row].concat())
        .collect();
    let rows = stored_zlib(&rows);
    let params = "<< /Predictor 12 /Columns 4 >>";
    let good = [
        (" /Filter []".to_string(), &data),
        (" /Filter null".to_string(), &data),
        (" /Filter /Fl".to_string(), &stored_zlib(&data)),
        (
            format!(" /Filter [/FlateDecode] /DecodeParms [{params}]"),
            &rows,
        ),
        // Not what viewers do, but what was read before.
        (
            format!(" /Filter [/FlateDecode] /DecodeParms {params}"),
            &rows,
        ),
    ];
    for (filter, data) in good {
        let mut pdf = Pdf::new();
        let dict = format!(
            "/Type /ObjStm /N 2 /First {first} /Length {}{filter}",
            data.len()
        );
        pdf.stream(9, &dict, data);
        pdf.entries.insert(2, (2, 9, 0));
        pdf.entries.insert(3, (2, 9, 1));
        let loaded = crate::load::load(&pdf.finish()).unwrap();
        assert_eq!(loaded.lost, None, "{filter}");
        let three = loaded.doc.objects.get(&(3, 0));
        assert_eq!(three.unwrap().as_str().unwrap(), b"three", "{filter}");
    }
}
