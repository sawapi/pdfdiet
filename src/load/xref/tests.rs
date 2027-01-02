use super::*;
use crate::limits::MAX_INFLATE;
use crate::load::parse::Budget;
use crate::model::{Document, Stream};

const PLENTY: Budget = Budget {
    values: u64::MAX,
    bytes: u64::MAX,
    scanned: u64::MAX,
};

fn ours(pdf: &[u8]) -> Result<Sections, String> {
    let start = document_start(pdf);
    let mut parser = Parser::new(&pdf[start..], PLENTY);
    read(pdf, &mut parser).map_err(|e| e.to_string())
}

fn theirs(pdf: &[u8]) -> Result<lopdf::Document, String> {
    let options = lopdf::LoadOptions::with_max_decompressed_size(MAX_INFLATE);
    lopdf::Document::load_mem_with_options(pdf, options).map_err(crate::model::tests::reworded)
}

/// Where the two readings differ, if they do.
fn difference(pdf: &[u8]) -> Option<String> {
    match (ours(pdf), theirs(pdf)) {
        (Ok(ours), Ok(doc)) => {
            let (xref_start, max_id) = (doc.xref_start, doc.max_id);
            let doc = Document::from(doc);
            let default_mark = Document::new().binary_mark;
            let checks = [
                ("version", ours.version == doc.version),
                (
                    "binary mark",
                    ours.binary_mark.unwrap_or(default_mark) == doc.binary_mark,
                ),
                ("xref start", ours.xref_start == xref_start),
                ("trailer", ours.trailer == doc.trailer),
                ("entries", ours.xref.entries == doc.reference_table.entries),
                ("max id", ours.xref.max_id() == max_id),
            ];
            let wrong: Vec<_> = checks
                .iter()
                .filter(|(_, ok)| !ok)
                .map(|(what, _)| *what)
                .collect();
            (!wrong.is_empty()).then(|| format!("{wrong:?}"))
        }
        (Err(ours), Err(theirs)) => {
            (ours != theirs).then(|| format!("ours {ours:?}, theirs {theirs:?}"))
        }
        (Ok(_), Err(theirs)) => Some(format!("only theirs fails: {theirs}")),
        (Err(ours), Ok(_)) => Some(format!("only ours fails: {ours}")),
    }
}

#[track_caller]
fn same(pdf: &[u8]) {
    if let Some(difference) = difference(pdf) {
        panic!("{difference} in {:?}", String::from_utf8_lossy(pdf));
    }
}

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }

    fn pick<'a, T: ?Sized>(&mut self, from: &[&'a T]) -> &'a T {
        from[self.below(from.len())]
    }

    fn chance(&mut self, one_in: usize) -> bool {
        self.below(one_in) == 0
    }
}

/// A cross-reference stream object `id` with these rows.
fn xref_stream_object(
    id: u32,
    extra: &str,
    widths: [usize; 3],
    rows: &[(u32, u32, u32)],
    deflate: bool,
) -> Vec<u8> {
    let mut data = Vec::new();
    for &(kind, a, b) in rows {
        for (value, width) in [(kind, widths[0]), (a, widths[1]), (b, widths[2])] {
            for i in (0..width).rev() {
                data.push(if i >= 4 { 0 } else { (value >> (i * 8)) as u8 });
            }
        }
    }
    let mut filter = "";
    if deflate {
        let mut stream = Stream::new(Dictionary::new(), data.clone());
        crate::filters::compress(&mut stream);
        if stream.dict.has(b"Filter") {
            data = stream.content;
            filter = " /Filter /FlateDecode";
        }
    }
    let mut out = format!(
        "{id} 0 obj\n<< /Type /XRef /W [{} {} {}]{extra}{filter} /Length {} >>\nstream\n",
        widths[0],
        widths[1],
        widths[2],
        data.len()
    )
    .into_bytes();
    out.extend_from_slice(&data);
    out.extend_from_slice(b"\nendstream\nendobj\n");
    out
}

fn tail(pdf: &mut Vec<u8>, xref: usize) {
    pdf.extend_from_slice(format!("startxref\n{xref}\n%%EOF\n").as_bytes());
}

/// Where the first table is.
fn table_at(pdf: &[u8]) -> usize {
    pdf.windows(6).position(|w| w == b"\nxref\n").unwrap() + 1
}

/// Two objects and a classic table.
fn classic(trailer: &str) -> Vec<u8> {
    let mut pdf = b"%PDF-1.7\n%\xE2\xE3\xCF\xD3\n".to_vec();
    let one = pdf.len();
    pdf.extend_from_slice(b"1 0 obj\n<< /Type /Catalog >>\nendobj\n");
    let two = pdf.len();
    pdf.extend_from_slice(b"2 0 obj\n(two)\nendobj\n");
    let xref = pdf.len();
    pdf.extend_from_slice(
        format!(
            "xref\n0 3\n0000000000 65535 f \n{one:010} 00000 n \n{two:010} 00000 n \ntrailer\n<< {trailer} >>\n"
        )
        .as_bytes(),
    );
    tail(&mut pdf, xref);
    pdf
}

#[test]
fn headers_and_startxref_read_as_before() {
    let good = classic("/Size 3 /Root 1 0 R");
    same(&good);
    let text = |pdf: &[u8]| String::from_utf8_lossy(pdf).into_owned();
    let body = text(&good);
    for (from, to) in [
        ("%PDF-1.7\n", "%PDF-1.7 junk\n"),
        ("%PDF-1.7\n", "%PDF-\n"),
        ("%PDF-1.7\n", "%PDF-1.7"),
        ("%PDF-1.7\n", "%PDF-1.7\r"),
        ("%PDF-1.7\n", "%PDF-1.x7\r\n"),
        ("%PDF-1.7\n", "%PDF1.7\n"),
        ("startxref\n", "startxref \n"),
        ("startxref\n", "startxref  \n"),
        ("startxref\n", "startxref\r\n   "),
        ("startxref\n", "startxref"),
        ("\n%%EOF", "   \r%%EOF"),
        ("\n%%EOF", "%%EOF"),
        ("\n%%EOF\n", "\n%%EOF"),
        ("\n%%EOF\n", "\n%%EOF\n%%EOF\n"),
        ("startxref\n", "startxref\n+"),
        ("startxref\n", "startxref\n-"),
        ("startxref\n", "startxref\n9"),
        ("startxref\n", "startxref\n99999999999999999999"),
        ("startxref\n", "startxref\n                              "),
    ] {
        same(body.replacen(from, to, 1).as_bytes());
    }
    for mark in [
        &b"%\n"[..],
        b"%abc\n",
        b"%\x80\xFFz\n",
        b"%\x80\xFF",
        b"\x80\n",
        b"%\x80\r\n",
    ] {
        let mut pdf = b"%PDF-1.7\n".to_vec();
        pdf.extend_from_slice(mark);
        pdf.extend_from_slice(&good[b"%PDF-1.7\n%\xE2\xE3\xCF\xD3\n".len()..]);
        // Offsets moved; what matters here is the mark and the header.
        same(&pdf);
    }
    let shifted = [b"junk before ".to_vec(), good.clone()].concat();
    same(&shifted);
    assert_eq!(ours(&shifted).unwrap().start, b"junk before ".len());
    same(&[good.clone(), vec![b' '; 600]].concat());
    same(&[good.clone(), vec![b' '; 400]].concat());
    same(b"");
    same(b"%PDF-1.7\n");
    same(b"%PDF-1.7\nstartxref\n0\n%%EOF\n");
}

/// Reading an updated document of which the end is gone must not lead to the
/// older revision, unless next to nothing is left of the update.
#[test]
fn an_update_that_is_cut_off_does_not_bring_the_old_revision_back() {
    let old = classic("/Size 3 /Root 1 0 R");
    let mut pdf = old.clone();
    let two = pdf.len();
    pdf.extend_from_slice(b"2 0 obj\n(new)\nendobj\n");
    let xref = pdf.len();
    let prev = table_at(&old);
    pdf.extend_from_slice(
        format!("xref\n2 1\n{two:010} 00000 n \ntrailer\n<< /Size 3 /Root 1 0 R /Prev {prev} >>\n")
            .as_bytes(),
    );
    tail(&mut pdf, xref);
    let start = |pdf: &[u8]| {
        let mut parser = Parser::new(pdf, PLENTY);
        parser.lenient = true;
        read(pdf, &mut parser).ok().map(|s| s.xref_start)
    };
    assert_eq!(start(&old), Some(prev));
    assert_eq!(start(&pdf), Some(xref));
    let number_ends = pdf.len() - b"\n%%EOF\n".len();
    for end in old.len()..pdf.len() {
        let expected = match end {
            _ if end >= number_ends => Some(xref),
            _ if end < two + b"2 0 obj".len() => Some(prev),
            _ => None,
        };
        assert_eq!(start(&pdf[..end]), expected, "{end} of {}", pdf.len());
    }
    // What is no part of a document may follow, but not after a loose end.
    let ends = |tail: &[u8]| start(&[&pdf[..number_ends], tail].concat());
    assert_eq!(ends(b"\n%%EOF\n<html>"), Some(xref));
    assert_eq!(ends(b"\r\n  \n"), Some(xref));
    assert_eq!(ends(b"\n<html>"), None);
    // Text is no update, whatever its words are, nor is another document.
    for text in [
        "Warning: readfile(/x): failed to open stream: No such file",
        "Content-Type: application/octet-stream",
        "Cannot use object of type stdClass, see xref and trailer",
        "%PDF-1.5\n1 0 obj\n<< >>\nendobj\n",
    ] {
        let tail = format!("\n%%EOF\n{text}");
        assert_eq!(ends(tail.as_bytes()), Some(xref), "{text}");
    }
    for update in [
        "% by X\r\n9 0 obj\n<<",
        "\0 9  0\nobj",
        "xref\n0 1",
        "\nendstream\n",
    ] {
        let tail = format!("\n%%EOF\n{update}");
        assert_eq!(ends(tail.as_bytes()), None, "{update}");
    }
}

#[test]
fn tables_read_as_before() {
    let good = classic("/Size 3 /Root 1 0 R");
    let body = String::from_utf8_lossy(&good).into_owned();
    for (from, to) in [
        ("xref\n", "xref \n"),
        ("xref\n", "xref\r\n"),
        ("xref\n", "xref  \n"),
        ("0 3\n", "0 3 \n"),
        ("0 3\n", "0 2\n"),
        ("0 3\n", "0 9\n"),
        ("0 3\n", "0  3\n"),
        ("0 3\n", "5 3\n"),
        (" f \n", " f\r\n"),
        (" f \n", " f \r\n"),
        (" f \n", " f\n"),
        (" n \n", " n \r"),
        ("00000 n", "65536 n"),
        ("00000 n", "00001 n"),
        ("00000 n", "00000 x"),
        ("trailer\n", "trailer"),
        ("trailer\n", "%c\ntrailer\n%d\n"),
        ("trailer\n", "trailers\n"),
        ("/Size 3", "/Size 1"),
        ("/Size 3", "/Size 3.0"),
        ("/Size 3", ""),
        ("/Size 3", "/Size -1"),
        ("/Size 3", "/Size 99999999999"),
        ("/Root 1 0 R", "/Root 1 0 R /Prev 999999"),
        ("/Root 1 0 R", "/Root 1 0 R /Prev -1"),
        ("/Root 1 0 R", "/Root 1 0 R /Prev 1 0 R"),
        (">>\n", ">"),
    ] {
        same(body.replacen(from, to, 1).as_bytes());
    }
}

/// An update appended to `classic`, with a table or a stream, its `/Prev`
/// pointing back.
#[test]
fn updates_read_as_before() {
    let base = classic("/Size 3 /Root 1 0 R");
    let prev = table_at(&base);
    for extra in ["", " /Size 9", " /Info 2 0 R"] {
        for update_kind in 0..3 {
            let mut pdf = base.clone();
            let three = pdf.len();
            pdf.extend_from_slice(b"3 0 obj\n(three)\nendobj\n");
            // Claims object 2 lives in a stream, but nothing leads to it.
            pdf.extend_from_slice(&xref_stream_object(
                4,
                " /Size 5",
                [1, 4, 1],
                &[(1, three as u32, 0), (2, 9, 0)],
                false,
            ));
            let xref = pdf.len();
            match update_kind {
                0 => pdf.extend_from_slice(
                    format!(
                        "xref\n3 1\n{three:010} 00000 n \ntrailer\n<< /Size 4 /Root 1 0 R /Prev {prev:05}{extra} >>\n"
                    )
                    .as_bytes(),
                ),
                1 => pdf.extend_from_slice(&xref_stream_object(
                    5,
                    &format!(" /Size 6 /Index [3 1 5 1] /Prev {prev:05}{extra}"),
                    [1, 2, 1],
                    &[(1, three as u32, 0), (1, 0, 0)],
                    true,
                )),
                _ => pdf.extend_from_slice(
                    format!("xref\n3 1\n{three:010} 00000 n \ntrailer\n<< /Size 4 /Root 1 0 R{extra} >>\n").as_bytes(),
                ),
            }
            tail(&mut pdf, xref);
            same(&pdf);
            let read = ours(&pdf).unwrap();
            assert_eq!(read.xref.get(2).is_some(), update_kind < 2);
            // A /Prev loop back to the newest section.
            let entry = format!("/Prev {prev:05}");
            if let Some(at) = pdf.windows(entry.len()).position(|w| w == entry.as_bytes()) {
                let to_itself = format!("/Prev {xref:05}");
                pdf[at..at + entry.len()].copy_from_slice(to_itself.as_bytes());
                same(&pdf);
                assert!(ours(&pdf).unwrap().xref.get(2).is_none());
            }
        }
    }
}

/// A document of one section for each of `revisions`: the rows of a table
/// and of the cross-reference stream that its `/XRefStm` leads to, as number
/// and offset or container. The offset of that is `stm` if it is given.
fn hybrid_of(revisions: &[(&[(u32, u32)], &[(u32, u32)])], stm: Option<i64>) -> Vec<u8> {
    let mut pdf = b"%PDF-1.7\n".to_vec();
    let mut prev = None;
    for (own, hidden) in revisions {
        let at = pdf.len() as i64;
        let index: String = hidden.iter().map(|(n, _)| format!("{n} 1 ")).collect();
        let rows: Vec<_> = hidden.iter().map(|(_, c)| (2, *c, 0)).collect();
        let dict = format!(" /Size 9 /Index [{index}]");
        pdf.extend(xref_stream_object(90, &dict, [1, 4, 1], &rows, false));
        let xref = pdf.len();
        let mut table = "xref\n0 1\n0000000000 65535 f \n".to_string();
        for (n, offset) in *own {
            table += &format!("{n} 1\n{offset:010} 00000 n \n");
        }
        for (n, _) in *hidden {
            table += &format!("{n} 1\n0000000000 00000 f \n");
        }
        table += "trailer\n<< /Size 9";
        if !hidden.is_empty() {
            table += &format!(" /XRefStm {}", stm.unwrap_or(at));
        }
        if let Some(prev) = prev {
            table += &format!(" /Prev {prev}");
        }
        pdf.extend(format!("{table} >>\n").bytes());
        prev = Some(xref);
    }
    tail(&mut pdf, prev.unwrap());
    pdf
}

#[test]
fn hidden_objects_rank_with_the_section_that_lists_them() {
    // Where object 3 is: at an offset, or in an object stream.
    let place = |revisions: &[(&[(u32, u32)], &[(u32, u32)])]| {
        let read = ours(&hybrid_of(revisions, None)).unwrap();
        assert!(!read.trailer.has(b"XRefStm") && !read.trailer.has(b"Prev"));
        match read.xref.get(3) {
            Some(XrefEntry::Normal { offset, .. }) => (Some(*offset), None),
            Some(XrefEntry::Compressed { container, .. }) => (None, Some(*container)),
            _ => (None, None),
        }
    };
    let (at, hidden) = (|n| (Some(n), None), |n| (None, Some(n)));
    assert_eq!(place(&[(&[(1, 9)], &[(3, 20)])]), hidden(20));
    // The table comes before the stream of the same section.
    assert_eq!(place(&[(&[(3, 9)], &[(3, 20)])]), at(9));
    let other: (&[(u32, u32)], &[(u32, u32)]) = (&[(4, 9)], &[]);
    assert_eq!(place(&[(&[(3, 9)], &[(3, 20)]), other]), at(9));
    // Updates that move it into an object stream, and out of it.
    assert_eq!(place(&[(&[(3, 9)], &[]), (&[], &[(3, 20)])]), hidden(20));
    assert_eq!(place(&[(&[], &[(3, 20)]), (&[(3, 9)], &[])]), at(9));
    assert_eq!(place(&[(&[], &[(3, 20)]), (&[], &[(3, 21)])]), hidden(21));
    // Sections in between count too.
    assert_eq!(
        place(&[(&[(3, 9)], &[]), (&[], &[(3, 20)]), other]),
        hidden(20)
    );
    assert_eq!(place(&[(&[], &[(3, 20)]), other]), hidden(20));
}

#[test]
fn a_stream_of_hidden_objects_is_needed_if_there_are_older_ones() {
    for stm in [3, -5, 99_999_999] {
        let first: (&[(u32, u32)], &[(u32, u32)]) = (&[(3, 9)], &[]);
        let update: (&[(u32, u32)], &[(u32, u32)]) = (&[], &[(3, 20)]);
        assert!(ours(&hybrid_of(&[first, update], Some(stm))).is_err());
        assert!(ours(&hybrid_of(&[first, update, first], Some(stm))).is_err());
        let only = ours(&hybrid_of(&[update], Some(stm))).unwrap();
        assert!(only.xref.get(3).is_none() && !only.trailer.has(b"XRefStm"));
        // Nor can it be done without if the document is encrypted.
        let with = |entry: &str| {
            let pdf = hybrid_of(&[update], Some(stm));
            let table = pdf.windows(5).position(|w| w == b"xref\n").unwrap();
            let end = String::from_utf8_lossy(&pdf[table..]);
            let end = end.replace("/XRefStm", &format!("{entry} /XRefStm"));
            ours(&[&pdf[..table], end.as_bytes()].concat()).is_ok()
        };
        assert!(with("/Encrypt null"));
        assert!(!with("/Encrypt 5 0 R"));
    }
    // One that is no number leads nowhere; null is as good as none.
    for (value, loads) in [
        ("(x)", false),
        ("1.5", false),
        ("9 0 R", false),
        ("null", true),
    ] {
        let mut pdf = classic("/Size 3 /Root 1 0 R");
        let prev = table_at(&pdf);
        let xref = pdf.len();
        let trailer = format!("<< /Size 3 /Prev {prev} /XRefStm {value} >>");
        pdf.extend(format!("xref\n0 1\n0000000000 65535 f \ntrailer\n{trailer}\n").bytes());
        tail(&mut pdf, xref);
        assert_eq!(ours(&pdf).is_ok(), loads, "{value}");
    }
}

#[test]
fn what_many_sections_name_is_read_once() {
    let mut pdf = b"%PDF-1.7\n".to_vec();
    let shared = pdf.len();
    pdf.extend(b"xref\n");
    pdf.extend(b"0 0\n".repeat(1 << 20));
    pdf.extend(b"trailer\n<< /Size 1 >>\n");
    let mut prev = shared;
    for _ in 0..5000 {
        let at = pdf.len();
        let trailer = format!("<< /Size 1 /XRefStm {shared} /Prev {prev} >>");
        pdf.extend(format!("xref\n0 0\ntrailer\n{trailer}\n").bytes());
        prev = at;
    }
    tail(&mut pdf, prev);
    let start = std::time::Instant::now();
    assert!(ours(&pdf).is_ok());
    assert!(start.elapsed().as_secs() < 5);
}

#[test]
fn cross_reference_streams_read_as_before() {
    let rows = [
        (0, 0, 65535),
        (1, 15, 0),
        (2, 7, 3),
        (3, 1, 1),
        (1, 40, 70000),
    ];
    for widths in [
        [1, 4, 2],
        [1, 2, 1],
        [0, 3, 1],
        [1, 3, 0],
        [1, 6, 2],
        [2, 8, 3],
        [1, 0, 0],
        [0, 0, 0],
    ] {
        for extra in [
            " /Size 5",
            " /Size 5 /Index [0 5]",
            " /Size 5 /Index [0 2 10 3]",
            " /Size 5 /Index [0 2 10]",
            " /Size 5 /Index [0 -2 3 3]",
            " /Size 5 /Index [-3 5]",
            " /Size 5 /Index (x)",
            " /Size 5 /Index [0 6]",
            " /Size 5 /Index [4294967295 3]",
            " /Size 2",
            " /Size 9",
            " /Size 5.0",
            "",
        ] {
            for deflate in [false, true] {
                let mut pdf = b"%PDF-1.7\n".to_vec();
                let xref = pdf.len();
                pdf.extend_from_slice(&xref_stream_object(9, extra, widths, &rows, deflate));
                tail(&mut pdf, xref);
                same(&pdf);
            }
        }
    }
    let mut pdf = b"%PDF-1.7\n".to_vec();
    pdf.extend_from_slice(
        b"9 0 obj\n<< /Type /XRef /Size 2 /W [1 -1 1] /Length 0 >>\nstream\n\nendstream\nendobj\n",
    );
    tail(&mut pdf, 9);
    same(&pdf);
    let with = |dict: &str| {
        let mut pdf = b"%PDF-1.7\n".to_vec();
        pdf.extend_from_slice(
            format!("9 0 obj\n{dict}\nstream\nabc\nendstream\nendobj\n").as_bytes(),
        );
        tail(&mut pdf, 9);
        pdf
    };
    for dict in [
        "<< /Type /XRef /Size 1 /W [1 1 1] /Length 3 >>",
        "<< /Type /XRef /Size 1 /W [1 1] /Length 3 >>",
        "<< /Type /XRef /Size 1 /W 3 /Length 3 >>",
        "<< /Type /XRef /Size 1 /W [1 1 1] /Length 2 0 R >>",
        "<< /Type /XRef /Size 1 /W [1 1 1] /Length 3 /Filter /FlateDecode >>",
        "<< /Type /XRef /Size 1 /W [1 1 1] /Length 3 /Filter /Nope >>",
        "<< /Type /XRef /Size 1 /W [0 0 0] /Index [0 1000] /Length 3 >>",
        "[1 2 3]",
    ] {
        same(&with(dict));
    }
}

const NOISE: &[&[u8]] = &[
    b"0",
    b"1",
    b"9",
    b" ",
    b"\n",
    b"\r",
    b"\r\n",
    b"xref",
    b"trailer",
    b"<<",
    b">>",
    b"/Prev 9 ",
    b"/Size",
    b"startxref",
    b"%%EOF",
    b"%",
    b"n",
    b"f",
    b"-",
    b"stream",
    b"endstream",
    b"/W [1 2 1]",
    b"R",
];

/// One document: a few objects and up to three sections of random kinds.
fn random_document(rng: &mut Rng) -> Vec<u8> {
    let mut pdf = rng
        .pick(&[
            &b"%PDF-1.7\n"[..],
            b"%PDF-1.4\r\n",
            b"%PDF-2.0 x\n",
            b"junk%PDF-1.5\n",
        ])
        .to_vec();
    pdf.extend_from_slice(rng.pick(&[&b"%\xE2\xE3\xCF\xD3\n"[..], b"%abc\n", b"", b"%\n"]));
    let mut offsets = Vec::new();
    for id in 1..=1 + rng.below(6) as u32 {
        offsets.push((id, pdf.len() - document_start(&pdf)));
        pdf.extend_from_slice(format!("{id} 0 obj\n<< /N {id} >>\nendobj\n").as_bytes());
    }
    let base = document_start(&pdf);
    let mut prev: Option<usize> = None;
    let mut next_id = offsets.len() as u32 + 1;
    let mut last = 0;
    for _ in 0..1 + rng.below(3) {
        let listed: Vec<_> = offsets
            .iter()
            .filter(|_| rng.below(4) != 0)
            .copied()
            .collect();
        let prev_entry = prev.map(|p| format!(" /Prev {p}")).unwrap_or_default();
        let at = pdf.len() - base;
        if rng.chance(2) {
            let eol = rng.pick(&[" \n", " \n", " \r", "\r\n", "\n"]);
            let mut table = String::from(rng.pick(&["xref\n", "xref \n", "xref\r\n"]));
            table.push_str(&format!("0 1\n0000000000 65535 f{eol}"));
            for (id, offset) in &listed {
                table.push_str(&format!("{id} 1\n{offset:010} 00000 n{eol}"));
            }
            let size = if rng.chance(8) {
                String::new()
            } else {
                format!(" /Size {}", next_id)
            };
            table.push_str(&format!("trailer\n<<{size} /Root 1 0 R{prev_entry} >>\n"));
            pdf.extend_from_slice(table.as_bytes());
        } else {
            let widths = *rng.pick(&[&[1, 4, 2], &[1, 2, 1], &[0, 3, 1], &[1, 3, 0]]);
            let mut rows = vec![(0, 0, 65535)];
            let mut index = Vec::new();
            for (id, offset) in &listed {
                rows.push((1, *offset as u32, 0));
                index.push(format!("{id} 1"));
            }
            if rng.chance(3) {
                rows.push((2, 1, 0));
                index.push(format!("{} 1", next_id + 1));
            }
            let extra = format!(
                " /Size {} /Index [0 1 {}]{prev_entry}",
                next_id + 2,
                index.join(" ")
            );
            pdf.extend_from_slice(&xref_stream_object(
                next_id,
                &extra,
                widths,
                &rows,
                rng.chance(2),
            ));
            next_id += 1;
        }
        prev = Some(at);
        last = at;
    }
    tail(&mut pdf, last);
    for _ in 0..rng.below(4).saturating_sub(1) {
        let at = rng.below(pdf.len() + 1);
        match rng.below(3) {
            0 => {
                let noise = rng.pick(NOISE).to_vec();
                pdf.splice(at..at, noise);
            }
            1 if at < pdf.len() => {
                pdf.remove(at);
            }
            _ if at < pdf.len() => pdf[at] = rng.pick(NOISE)[0],
            _ => {}
        }
    }
    pdf
}

#[test]
fn random_documents_read_as_before() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let (mut read, mut differ) = (0, Vec::new());
    for _ in 0..20_000 {
        let pdf = random_document(&mut rng);
        read += usize::from(theirs(&pdf).is_ok());
        if let Some(difference) = difference(&pdf) {
            differ.push(format!("{difference}: {:?}", String::from_utf8_lossy(&pdf)));
        }
    }
    assert!(
        differ.is_empty(),
        "{} differ, first {:?}",
        differ.len(),
        &differ[..differ.len().min(3)]
    );
    // Most documents must load, or the comparison says little.
    assert!(read > 7_000, "only {read} loaded");
}

#[test]
fn rows_are_bounded() {
    // Zero-width rows cost no data, so only the row budget stops them. The
    // error shows that it did; a time limit here failed on busy machines.
    let mut pdf = b"%PDF-1.7\n".to_vec();
    pdf.extend_from_slice(
        b"9 0 obj\n<< /Type /XRef /Size 1 /W [0 0 0] /Index [0 4000000000] /Length 0 >>\nstream\n\nendstream\nendobj\n",
    );
    tail(&mut pdf, 9);
    assert_eq!(
        ours(&pdf).unwrap_err(),
        "too much work reading cross-reference rows"
    );

    // So it does those of a hybrid file, though they are not needed.
    pdf.truncate(pdf.windows(9).rposition(|w| w == b"startxref").unwrap());
    let xref = pdf.len();
    pdf.extend(b"xref\n0 1\n0000000000 65535 f \ntrailer\n<< /Size 1 /XRefStm 9 >>\n");
    tail(&mut pdf, xref);
    assert_eq!(
        ours(&pdf).unwrap_err(),
        "too much work reading cross-reference rows"
    );

    // A width far past the data allocates nothing.
    let mut pdf = b"%PDF-1.7\n".to_vec();
    pdf.extend_from_slice(
        b"9 0 obj\n<< /Type /XRef /Size 1 /W [1 4000000000000 1] /Length 3 >>\nstream\n\x01\x00\x00\nendstream\nendobj\n",
    );
    tail(&mut pdf, 9);
    assert_eq!(
        ours(&pdf).unwrap_err(),
        "IO error: failed to fill whole buffer"
    );
}

#[test]
fn inflated_bytes_are_bounded_per_document() {
    // A chain of streams that each inflate to 40 MB of free rows.
    let mut stream = Stream::new(Dictionary::new(), vec![0; 40 << 20]);
    crate::filters::compress(&mut stream);
    let mut pdf = b"%PDF-1.7\n".to_vec();
    let mut prev = None;
    for id in 1..=8 {
        let at = pdf.len();
        let prev_entry = prev.map(|p| format!(" /Prev {p}")).unwrap_or_default();
        pdf.extend_from_slice(
            format!(
                "{id} 0 obj\n<< /Type /XRef /Size 1 /W [1 1 1] /Index [0 1]{prev_entry} /Filter /FlateDecode /Length {} >>\nstream\n",
                stream.content.len()
            )
            .as_bytes(),
        );
        pdf.extend_from_slice(&stream.content);
        pdf.extend_from_slice(b"\nendstream\nendobj\n");
        prev = Some(at);
    }
    tail(&mut pdf, prev.unwrap());
    assert_eq!(
        ours(&pdf).unwrap_err(),
        "too much work reading cross-reference stream bytes"
    );
    // The loader replaced read every one.
    assert!(theirs(&pdf).is_ok());
}

/// The sections of the PDFs listed in `PDFDIET_PDF_LIST`, read both ways:
/// `cargo test --release -- --ignored sections_of_real_documents`.
#[test]
#[ignore]
fn sections_of_real_documents_read_as_before() {
    let list = std::env::var("PDFDIET_PDF_LIST").expect("PDFDIET_PDF_LIST names a file of paths");
    let (mut documents, mut rows, mut inflated) = (0, 0, 0);
    let mut differ = Vec::new();
    for path in std::fs::read_to_string(list).unwrap().lines() {
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        // Decryption may change the trailer; that is a later step.
        if ours(&bytes).is_ok_and(|s| s.trailer.has(b"Encrypt")) {
            continue;
        }
        documents += 1;
        if let Some(difference) = difference(&bytes) {
            differ.push(format!("{path}: {difference}"));
        }
        if let Ok(sections) = ours(&bytes) {
            rows = rows.max(sections.spent.0);
            inflated = inflated.max(sections.spent.1);
        }
    }
    eprintln!("{documents} documents; at most {rows} rows and {inflated} bytes inflated");
    assert!(
        differ.is_empty(),
        "{} differ, first {:?}",
        differ.len(),
        &differ[..differ.len().min(10)]
    );
}

/// A cross-reference stream object 9 with no rows and this dictionary.
fn empty_stream(dict: &str, data: &[u8]) -> Vec<u8> {
    let mut pdf = b"%PDF-1.7\n".to_vec();
    pdf.extend_from_slice(
        format!(
            "9 0 obj\n<< /Type /XRef /Size 0 /W [1 1 1]{dict} /Length {} >>\nstream\n",
            data.len()
        )
        .as_bytes(),
    );
    pdf.extend_from_slice(data);
    pdf.extend_from_slice(b"\nendstream\nendobj\n");
    tail(&mut pdf, 9);
    pdf
}

fn deflate(data: &[u8]) -> Vec<u8> {
    let mut stream = Stream::new(Dictionary::new(), data.to_vec());
    crate::filters::compress(&mut stream);
    assert!(stream.dict.has(b"Filter"));
    stream.content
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
fn filter_chains_read_as_before() {
    let rows = [1u8, 0, 0].repeat(40);
    let once = deflate(&rows);
    let twice = stored_zlib(&once);
    let huge_rows = " /DecodeParms << /Predictor 12 /Columns 100000000 >>";
    for (dict, data) in [
        (" /Filter /FlateDecode", &once[..]),
        (" /Filter [/FlateDecode /FlateDecode]", &twice[..]),
        (" /Filter [/FlateDecode]", &once[..]),
        (" /Filter [/FlateDecode /Nope]", &once[..]),
        (" /Filter 5", b"\x01\x00\x00"),
        (" /Filter [/FlateDecode 5]", &once[..]),
        (" /Filter /ASCII85Decode", b"~>"),
        (" /Filter /FlateDecode /DecodeParms 3 0 R", &once[..]),
        (
            " /Filter /FlateDecode /DecodeParms << /Predictor 1 >>",
            &once[..],
        ),
        (
            " /Filter /FlateDecode /DecodeParms << /Predictor 12 /Columns 3 >>",
            &once[..],
        ),
    ] {
        same(&empty_stream(dict, data));
    }
    assert!(
        theirs(&empty_stream(
            " /Filter [/FlateDecode /FlateDecode]",
            &twice
        ))
        .is_ok()
    );
    // Rows a predictor would need never matter to a filter without one.
    same(&empty_stream(
        &format!(" /Filter /ASCII85Decode{huge_rows}"),
        b"~>",
    ));
    same(&empty_stream(
        &format!(" /Filter /DCTDecode{huge_rows}"),
        b"xx",
    ));
    assert_eq!(
        ours(&empty_stream(
            &format!(" /Filter /FlateDecode{huge_rows}"),
            &once
        ))
        .unwrap_err(),
        "too much work reading cross-reference predictor rows"
    );
}

/// Each layer of a chain is charged, not only what the last one leaves:
/// here a first layer inflates to 100 MB and a second makes nothing of it.
#[test]
fn every_layer_of_a_filter_chain_is_charged() {
    let inner = deflate(&vec![0xFF; 100 << 20]);
    let mut pdf = b"%PDF-1.7\n".to_vec();
    let mut prev = None;
    for id in 1..=3 {
        let at = pdf.len();
        let prev_entry = prev.map(|p| format!(" /Prev {p}")).unwrap_or_default();
        pdf.extend_from_slice(
            format!(
                "{id} 0 obj\n<< /Type /XRef /Size 0 /W [1 1 1]{prev_entry} /Filter [/FlateDecode /FlateDecode] /Length {} >>\nstream\n",
                inner.len()
            )
            .as_bytes(),
        );
        pdf.extend_from_slice(&inner);
        pdf.extend_from_slice(b"\nendstream\nendobj\n");
        prev = Some(at);
    }
    tail(&mut pdf, prev.unwrap());
    assert!(theirs(&pdf).is_ok());
    assert_eq!(
        ours(&pdf).unwrap_err(),
        "too much work reading cross-reference stream bytes"
    );
}

/// Whether object 3 is listed by `pdf`, read with or without repairs.
fn lists_three(pdf: &[u8], lenient: bool) -> bool {
    let mut parser = Parser::new(pdf, PLENTY);
    parser.lenient = lenient;
    read(pdf, &mut parser).unwrap().xref.get(3).is_some()
}

/// A document of one table for each of `revisions`, with these rows.
fn tables(revisions: &[&str]) -> Vec<u8> {
    let mut pdf = b"%PDF-1.7\n".to_vec();
    let mut prev = String::new();
    let mut xref = 0;
    for rows in revisions {
        xref = pdf.len();
        pdf.extend(format!("xref\n{rows}trailer\n<< /Size 9{prev} >>\n").bytes());
        prev = format!(" /Prev {xref}");
    }
    tail(&mut pdf, xref);
    pdf
}

#[test]
fn deleted_objects_stay_deleted() {
    let used = "3 1\n0000000009 00000 n \n";
    let freed = "3 1\n0000000000 00001 f \n";
    let other = "4 1\n0000000009 00000 n \n";
    let zero = "0 1\n0000000000 65535 f \n";
    let both = &[zero, freed].concat();
    for (revisions, listed) in [
        (&[used][..], true),
        (&[used, freed], false),
        (&[used, both], false),
        (&[used, freed, other], false),
        (&[used, other, freed], false),
        // In use again.
        (&[used, freed, used], true),
        (&[freed, used], true),
    ] {
        assert_eq!(
            lists_three(&tables(revisions), true),
            listed,
            "{revisions:?}"
        );
        assert!(lists_three(&tables(revisions), false));
    }
    // A table that counts from the wrong number has object 0 first.
    let shifted = "3 1\n0000000000 65535 f \n";
    assert!(lists_three(&tables(&[used, shifted]), true));
    let later = &[zero, shifted].concat();
    assert!(!lists_three(&tables(&[used, later]), true));
}

#[test]
fn deleted_objects_in_streams_stay_deleted() {
    for (kind, listed) in [(0, false), (1, true)] {
        let mut pdf = b"%PDF-1.7\n".to_vec();
        let first = pdf.len();
        let row = |kind| [(kind, 9, 0)];
        let dict = " /Size 9 /Index [3 1]";
        pdf.extend(xref_stream_object(7, dict, [1, 4, 2], &row(1), false));
        let xref = pdf.len();
        let dict = format!("{dict} /Prev {first}");
        pdf.extend(xref_stream_object(8, &dict, [1, 4, 2], &row(kind), false));
        tail(&mut pdf, xref);
        assert_eq!(lists_three(&pdf, true), listed);
        assert!(lists_three(&pdf, false));
    }
}

#[test]
fn hidden_objects_are_listed_as_deleted_but_are_not() {
    let used: (&[(u32, u32)], &[(u32, u32)]) = (&[(3, 9)], &[]);
    let hidden: (&[(u32, u32)], &[(u32, u32)]) = (&[], &[(3, 20)]);
    for revisions in [&[hidden][..], &[used, hidden], &[hidden, hidden]] {
        let pdf = hybrid_of(revisions, None);
        let mut parser = Parser::new(&pdf, PLENTY);
        parser.lenient = true;
        let xref = read(&pdf, &mut parser).unwrap().xref;
        let is_hidden = matches!(
            xref.get(3),
            Some(XrefEntry::Compressed { container: 20, .. })
        );
        assert!(is_hidden, "{revisions:?}");
        assert!(!xref.freed.contains(&3));
    }
}

/// Where the sections that `pdf` is read by with repairs start, newest first,
/// as far as they can be told by the objects they list.
fn listed(pdf: &[u8]) -> Result<(usize, Vec<u32>), String> {
    let mut parser = Parser::new(pdf, PLENTY);
    parser.lenient = true;
    let sections = read(pdf, &mut parser).map_err(|e| e.to_string())?;
    let mut numbers: Vec<u32> = sections.xref.entries.keys().copied().collect();
    numbers.sort();
    Ok((sections.xref_start, numbers))
}

#[test]
fn the_offset_may_have_any_space_around_it() {
    let pdf = tables(&["3 1\n0000000009 00000 n \n", "4 1\n0000000009 00000 n \n"]);
    let (xref, all) = listed(&pdf).unwrap();
    assert_eq!(all, [3, 4]);
    let body = &pdf[..pdf.windows(9).rposition(|w| w == b"startxref").unwrap()];
    let with = |tail: &str| [body, tail.replace('@', &xref.to_string()).as_bytes()].concat();
    let zeros = "\0".repeat(600);
    for tail in [
        "startxref\n@\n\n%%EOF\n",
        "startxref\r\n@\r\n\r\n%%EOF\r\n",
        "startxref\n\n@\n%%EOF\n",
        "startxref @\n%%EOF\n",
        "startxref\n@ %%EOF",
        "startxref\n@                              \n%%EOF",
    ] {
        assert_eq!(listed(&with(tail)), Ok((xref, all.clone())), "{tail:?}");
    }
    // Anything else there is no longer about the end of this document.
    for tail in [
        "startxref@\n%%EOF",
        "startxref\n\n%%EOF",
        "startxref\n@\nx\n%%EOF",
        "startxref\n@ 1\n%%EOF",
        // Something may have been there.
        "startxref\n@\n\0\0\0%%EOF",
        "startxref\n\0\0@\n%%EOF",
        &format!("startxref\n@\n%%EOF\n{zeros}"),
    ] {
        assert!(listed(&with(tail)).is_err(), "{tail:?}");
    }
}

/// Servers append web pages to documents, longer than where the end is looked
/// for otherwise.
#[test]
fn any_amount_of_text_may_follow_but_no_trace_of_an_update() {
    let pdf = tables(&["3 1\n0000000009 00000 n \n"]);
    let (xref, all) = listed(&pdf).unwrap();
    let page = "<!DOCTYPE html>\r\n<p>\u{e9} 1 object, trailer, xref</p>\t\n".repeat(99);
    let with = |text: &str| {
        let [before, after] = [&page, &page].map(|page| page.as_bytes());
        listed(&[&pdf, before, text.as_bytes(), after].concat())
    };
    for text in ["", "5 objects", "obj", "trailer: 1", "% 1 0 ob"] {
        assert_eq!(with(text), Ok((xref, all.clone())), "{text:?}");
    }
    for trace in [
        "%PDF-1.4",
        "1 0 obj",
        "1 0\nobj<<",
        "endobj",
        "endstream",
        "startxref",
        "trailer<<",
        "trailer \n<<",
        "\0",
        "\u{1}",
        "\u{1b}",
        "\u{7f}",
        "0000000009 00000 n",
    ] {
        assert!(with(trace).is_err(), "{trace:?}");
    }
    assert!(listed(&[&pdf, page.as_bytes(), &[0xFF]].concat()).is_err());
    // Spaces are no more than that, but an update may start after them.
    let spaces = " ".repeat(600);
    let after = |tail: &str| listed(&[&pdf, format!("{spaces}{tail}").as_bytes()].concat());
    assert_eq!(after(""), Ok((xref, all)));
    assert!(after("xref\n0 1").is_err());
    // As it was for the tests that compare with that.
    let long = [&pdf, page.as_bytes()].concat();
    assert!(read(&long, &mut Parser::new(&long, PLENTY)).is_err());
}

#[test]
fn offsets_may_lead_to_the_space_before_a_section() {
    let rows = |number| format!("xref\n{number} 1\n0000000009 00000 n \ntrailer\n<< /Size 9");
    let pdf = |space: &str, back: usize, prev: Option<usize>| {
        let mut pdf = format!("%PDF-1.7\n%{space}").into_bytes();
        let first = pdf.len();
        pdf.extend(format!("{} >>\n%{space}", rows(3)).bytes());
        let second = pdf.len();
        let prev = prev.unwrap_or(first - back);
        pdf.extend(format!("{} /Prev {prev} >>\n", rows(4)).bytes());
        tail(&mut pdf, second - back);
        pdf
    };
    let numbers = |pdf: &[u8]| listed(pdf).map(|(_, numbers)| numbers);
    assert_eq!(numbers(&pdf("\n", 0, None)), Ok(vec![3, 4]));
    assert_eq!(numbers(&pdf("\n", 1, None)), Ok(vec![3, 4]));
    assert_eq!(numbers(&pdf("\r\n\r\n", 4, None)), Ok(vec![3, 4]));
    assert!(numbers(&pdf("\n\n\n\n\n", 5, None)).is_err());
    assert!(numbers(&pdf("\0", 1, None)).is_err());
    // There has to be an older section, or its objects would be lost.
    assert!(numbers(&pdf("\n", 0, Some(0))).is_err());
}
