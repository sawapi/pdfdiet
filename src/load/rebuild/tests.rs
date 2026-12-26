use std::sync::Arc;

use crate::load::crypt::tests::{Scheme, page_with_a_palette};
use crate::load::objects::tests::Pdf;
use crate::load::{LoadError, Loaded, load, load_with};
use crate::model::Document;
use crate::{Error, Refusal, compress_bytes, inspect_bytes};

/// The objects of a document of one page with the content `old`.
const PAGE: [(u32, &str); 4] = [
    (1, "<< /Type /Catalog /Pages 2 0 R >>"),
    (2, "<< /Type /Pages /Kids [3 0 R] /Count 1 >>"),
    (3, "<< /Type /Page /Parent 2 0 R /Contents 4 0 R >>"),
    (4, "<< /Length 3 >> stream\nold\nendstream"),
];
const NEW: (u32, &str) = (4, "<< /Length 3 >> stream\nnew\nendstream");
const ROOT: &str = "/Root 1 0 R";
const UPDATE: &str = "/Root 1 0 R /Prev 9";
/// The end of a revision, with a table that is not there.
const BREAK: &str = "startxref\n3\n%%EOF\n";

fn objects(objects: &[(u32, &str)]) -> String {
    let write = |(n, body): &(u32, &str)| format!("{n} 0 obj\n{body}\nendobj\n");
    objects.iter().map(write).collect()
}

/// A table that lists `numbers`, at offsets that are wrong, and its trailer.
fn section(numbers: &[u32], trailer: &str) -> String {
    let row = |n: &u32| format!("{n} 1\n0000000009 00000 n \n");
    let rows: String = numbers.iter().map(row).collect();
    format!("xref\n0 1\n0000000000 65535 f \n{rows}trailer\n<< {trailer} >>\n{BREAK}")
}

/// [`PAGE`] and more objects.
fn first(more: &[(u32, &str)]) -> String {
    let all = [&PAGE, more].concat();
    let numbers: Vec<u32> = all.iter().map(|(n, _)| *n).collect();
    format!("%PDF-1.5\n{}{}", objects(&all), section(&numbers, ROOT))
}

fn update(changed: &[(u32, &str)]) -> String {
    let numbers: Vec<u32> = changed.iter().map(|(n, _)| *n).collect();
    objects(changed) + &section(&numbers, UPDATE)
}

/// [`PAGE`], for a cross-reference stream to list.
fn page() -> Pdf {
    let mut pdf = Pdf::new();
    for (n, body) in PAGE {
        pdf.object(n, body.as_bytes());
    }
    pdf.trailer = ROOT.into();
    pdf
}

/// `pdf` with a `startxref` that leads nowhere.
fn lost(mut pdf: Vec<u8>) -> Vec<u8> {
    let at = pdf.windows(9).rposition(|w| w == b"startxref").unwrap();
    pdf.truncate(at);
    pdf.extend(BREAK.bytes());
    pdf
}

/// The content of the page, if the document is read.
fn read(pdf: impl AsRef<[u8]>) -> Option<String> {
    let loaded = load(pdf.as_ref()).ok()?;
    let content = content(&loaded.doc);
    Some(String::from_utf8_lossy(content.trim_ascii()).into_owned())
}

fn rebuilt(pdf: &[u8]) -> Document {
    let Loaded {
        doc, rebuilt, lost, ..
    } = load(pdf).unwrap();
    assert!(rebuilt);
    assert_eq!(lost, None);
    doc
}

fn root(doc: &Document) -> u32 {
    let root = doc.trailer.get(b"Root").unwrap();
    root.as_reference().unwrap().0
}

fn content(doc: &Document) -> Vec<u8> {
    let page = doc.pages().ids[0];
    let mut walk = crate::limits::Walk::new(0);
    walk.page_content(doc, page).unwrap()
}

#[track_caller]
fn same(pdf: Vec<u8>) {
    let listed = load(&pdf).unwrap();
    assert!(!listed.rebuilt);
    let doc = rebuilt(&lost(pdf));
    assert_eq!(doc.objects, listed.doc.objects);
    assert_eq!(root(&doc), root(&listed.doc));
    assert_eq!(doc.decrypted, listed.doc.decrypted);
}

#[test]
fn documents_are_the_same_without_their_table() {
    same(page().finish());
    let mut pdf = page();
    pdf.object_stream(9, &[(5, "(five)"), (6, "(six)")], true);
    pdf.object_stream(10, &[(8, "(eight)")], false);
    pdf.object(7, b"(seven)");
    same(pdf.finish());
    // A length that is a reference, and data that holds objects.
    let mut pdf = page();
    let data = b"%PDF-1.5\n1 0 obj\n(no)\nendobj\n4 0 obj << >> stream\nno\nendstream\nendobj\ntrailer << /Root 7 0 R >>";
    pdf.stream(5, "/Length 6 0 R", data);
    pdf.object(6, data.len().to_string().as_bytes());
    pdf.object(7, b"(\n3 0 obj (no) endobj )");
    same(pdf.finish());
    // Encrypted ones.
    same(page_with_a_palette(&Scheme::rc4(128)));
    let aes = Arc::new(lopdf::encryption::crypt_filters::Aes128CryptFilter);
    same(page_with_a_palette(&Scheme::filtered(
        4, aes, true, "owner", "",
    )));
}

#[test]
fn offsets_do_not_matter() {
    let pdf = first(&[]);
    assert_eq!(content(&rebuilt(pdf.as_bytes())).trim_ascii(), b"old");
    // As it was for the tests that compare with that.
    assert!(load_with(pdf.as_bytes(), false).is_err());
    // Neither does how lines end, or what comes before the header.
    assert_eq!(read(pdf.replace('\n', "\r\n")).unwrap(), "old");
    assert_eq!(read(pdf.replace('\n', "\r")).unwrap(), "old");
    assert_eq!(read(format!("junk\n{pdf}\n\0")).unwrap(), "old");
    assert_eq!(read(pdf.replace("%%EOF\n", "%%EOF")).unwrap(), "old");
    assert_eq!(read(pdf.replace("endobj\n", "")).unwrap(), "old");
    // A table that counts from 1 though it starts with object 0.
    let table = "xref\n0 1\n0000000000 65535 f \n1 1\n";
    let from_one = "xref\n1 2\n0000000000 65535 f \n";
    assert_eq!(read(pdf.replace(table, from_one)).unwrap(), "old");
    // An object at 0 is none.
    let none = "9 1\n0000000000 00000 n \ntrailer";
    assert_eq!(read(pdf.replace("trailer", none)).unwrap(), "old");
    let none = none.replace("0000000000", "0000000007");
    assert_eq!(read(pdf.replace("trailer", &none)), None);
    // But one after `startxref` that is past the table tells that something
    // is gone.
    let at = |offset: usize| {
        let end = format!("startxref\n{offset}\n");
        read(pdf.replace("startxref\n3\n", &end))
    };
    let table = pdf.find("xref\n0").unwrap();
    assert_eq!(at(table).unwrap(), "old");
    assert_eq!(at(table + 1), None);
}

#[test]
fn updated_documents_are_refused() {
    assert_eq!(read(first(&[]) + &update(&[NEW])), None);
    assert_eq!(read(first(&[]) + &update(&[(7, "(x)")])), None);
    // Nor is there any telling what else an update held.
    assert_eq!(read(first(&[]).replace(ROOT, UPDATE)), None);
    let hybrid = "/Root 1 0 R /XRefStm 9";
    assert_eq!(read(first(&[]).replace(ROOT, hybrid)), None);
}

/// Updated documents whose content was `old` and is `new`. The last two list
/// all objects anew.
fn updated() -> [Vec<u8>; 4] {
    let text = "(some more to be found in both)";
    let mut plain = page();
    plain.object(5, text.as_bytes());
    plain.object(6, b"(x)");
    let mut packed = Pdf {
        bytes: lost(plain.finish()),
        ..page()
    };
    let new = PAGE[2].1.replace("4 0 R", "7 0 R");
    let mut whole = Pdf {
        bytes: packed.bytes.clone(),
        ..page()
    };
    packed.object(7, NEW.1.as_bytes());
    packed.object_stream(8, &[(3, &new)], false);
    for (n, body) in PAGE {
        whole.object(n, if n == 4 { NEW.1 } else { body }.as_bytes());
    }
    [
        (first(&[(5, text)]) + &update(&[(5, text), NEW])).into_bytes(),
        (first(&[]) + &update(&[(7, text)]) + &update(&[(8, text), NEW])).into_bytes(),
        lost(packed.finish()),
        lost(whole.finish()),
    ]
}

/// What every damage of a kind makes of `pdf`, with a name for it.
fn damaged(pdf: &[u8], mut check: impl FnMut(&[u8], &str)) {
    for at in 0..pdf.len() {
        check(&pdf[..at], "cut");
        for byte in *b"x7 %\n\0" {
            let mut changed = pdf.to_vec();
            changed[at] = byte;
            check(&changed, "change");
        }
        for gone in [1, 2, 9, 30, 100, 200, 300, 400, 500, 600] {
            let Some(rest) = pdf.get(at + gone..) else {
                continue;
            };
            check(&[&pdf[..at], rest].concat(), "gap");
            if gone > 7 {
                check(&[&pdf[..at], &vec![0; gone], rest].concat(), "zeros");
                check(&[&pdf[..at], &vec![0xe9; gone], rest].concat(), "junk");
            }
        }
    }
}

#[test]
fn damage_never_brings_back_what_was_replaced() {
    for (n, pdf) in updated().into_iter().enumerate() {
        assert_eq!(read(&pdf), None);
        // Cut there, nothing is left of the update.
        let eof = pdf.windows(5).position(|w| w == b"%%EOF").unwrap() + 5;
        damaged(&pdf, |damaged, what| {
            if damaged.len() > eof + 1 || !pdf.starts_with(damaged) {
                assert_eq!(
                    read(damaged),
                    None,
                    "{n}: {what}: {}",
                    String::from_utf8_lossy(damaged)
                );
            }
        });
    }
}

#[test]
fn a_damaged_document_is_whole_or_refused() {
    let mut pdf = page();
    pdf.object_stream(6, &[(5, "(x)")], false);
    for pdf in [first(&[(5, "(x)")]).into_bytes(), lost(pdf.finish())] {
        assert_eq!(read(&pdf).unwrap(), "old");
        let all = load(&pdf).unwrap().doc.objects.len();
        damaged(&pdf, |damaged, what| {
            if let Ok(loaded) = load(damaged) {
                let text = String::from_utf8_lossy(damaged);
                assert_eq!(loaded.doc.objects.len(), all, "{what}: {text}");
            }
        });
    }
}

#[test]
fn a_table_and_its_trailer_are_needed() {
    let body = format!("%PDF-1.5\n{}", objects(&PAGE));
    let table = section(&[1, 2, 3, 4], ROOT);
    let with = |end: &str| read(format!("{body}{end}"));
    assert_eq!(with(&table).unwrap(), "old");
    assert_eq!(with(""), None);
    // Nor may what ends it be missing.
    for end in ["trailer", "/Root", "startxref", "3\n%", "%%EOF", "F\n"] {
        assert_eq!(with(&table[..table.rfind(end).unwrap()]), None, "{end}");
    }
    let replaced = |a: &str, b: &str| with(&table.replace(a, b));
    assert_eq!(replaced("/Root 1", "/Root 77"), None);
    assert_eq!(replaced("/Root", "/Rxxt"), None);
    assert_eq!(replaced("%%EOF", "%%EOFx"), None);
    assert_eq!(replaced("0000000009 00000 n", "00000000zz"), None);
    // It must list what is there, and nothing else.
    assert_eq!(replaced("4 1\n", "4 2\n"), None);
    assert_eq!(replaced("4 1\n", "5 1\n"), None);
    assert_eq!(
        replaced("trailer", "7 1\n0000000009 00000 n \ntrailer"),
        None
    );
    assert_eq!(replaced("0000000009 00000 n", "0000000009 00000 f"), None);
    // Nothing may come after it.
    assert_eq!(with(&(table.clone() + "8 0 obj (x) endobj")), None);
    assert_eq!(with(&(table.clone() + BREAK)), None);
    assert_eq!(with(&(table.clone() + "% more\n")).unwrap(), "old");
    assert_eq!(with(&(table + "%%EOF\n")), None);
}

#[test]
fn linearized_documents_have_two_tables() {
    let with = |key: &str, first: &str, second: &str| {
        let hint = objects(&[(9, &format!("<< /{key} 1 >>"))]);
        let front = section(&[3, 4, 9], first) + &objects(&PAGE[2..]);
        let back = objects(&PAGE[..2]) + &section(&[1, 2], second);
        read(format!("%PDF-1.5\n{hint}{front}{back}"))
    };
    assert_eq!(with("Linearized", UPDATE, "/Size 3").unwrap(), "old");
    assert_eq!(with("Linearized", UPDATE, ROOT).unwrap(), "old");
    assert_eq!(with("Other", UPDATE, "/Size 3"), None);
    assert_eq!(with("Linearized", ROOT, "/Size 3"), None);
    assert_eq!(with("Linearized", UPDATE, UPDATE), None);
    assert_eq!(with("Linearized", UPDATE, "/Root 2 0 R"), None);
    assert_eq!(with("Linearized", UPDATE, "/Encrypt 5 0 R"), None);
    // One of them is missing.
    assert_eq!(
        read(first(&[]).replace("/Pages 2", "/Linearized 1 /Pages 2")),
        None
    );
}

#[test]
fn nothing_may_be_left_unexplained() {
    let with = |between: &str| read(first(&[]).replace("xref\n0", &format!("{between}xref\n0")));
    assert_eq!(with("% a comment\n").unwrap(), "old");
    let zeros = "\0".repeat(8);
    for between in [
        "junk\n",
        "endobj\n",
        "endstream\n",
        "12\n",
        "% 7 0 obj\n",
        "% trailer\n",
        "%PDF-1.5\n",
        "%%EOF\n",
        "startxref\n3\n%%EOF\n",
        "xref\n0 1\n",
        "7 0 obj (x) endobj\n",
        "4 0 obj (x) endobj\n",
        "4 0 obj << /A ) >> endobj\n",
        "4 0 obj endobj\n",
        "4 0 %\nobj (x) endobj\n",
        "0 0 obj (x) endobj\n",
        "4294967294 0 obj (x) endobj\n",
        &zeros,
        &format!("% {zeros}\n"),
    ] {
        assert_eq!(with(between), None, "{between}");
    }
    // Inside of what is there, too, but for the data of a stream.
    let zeroed = |at: &str| read(first(&[]).replace(at, &format!("{zeros}{at}")));
    assert_eq!(zeroed("/Count"), None);
    assert_eq!(zeroed("/Length"), None);
    assert_eq!(zeroed("/Root"), None);
    assert_eq!(zeroed("%%EOF"), None);
    let stream = format!("<< /Length 9 >> stream\n{zeros}x\nendstream");
    assert!(read(first(&[(7, &stream)])).is_some());
}

#[test]
fn streams_must_have_the_length_they_say() {
    let with = |stream: &str| read(first(&[(7, stream)])).is_some();
    assert!(with("<< /Length 2 >> stream\nab\nendstream"));
    for length in ["1", "3", "99999", "77 0 R", "(x)"] {
        let stream = format!("<< /Length {length} >> stream\nab\nendstream");
        assert!(!with(&stream.replace("ab", "abcd")), "{length}");
    }
    assert!(!with("<< /Length 77 0 R >> stream\n\nendstream"));
    assert!(!with("<< /Length 2 >> stream ab\nendstream"));
    assert!(!with("<< /Length 2 >> strxam\nab\nendstream"));
}

#[test]
fn signs_of_encryption_are_not_ignored() {
    let loads = |object: &str| read(first(&[(7, object)])).is_some();
    assert!(loads("<< /Filter /X /V 1 >>"));
    for keys in ["/O (o) /U (u)", "/Recipients [(r)]", "/CF << >>"] {
        assert!(!loads(&format!("<< /Filter 12 0 R {keys} >>")), "{keys}");
    }
    assert!(!loads("<< /Encrypt 5 0 R >>"));
    let trailer = "/Root 1 0 R /Encrxpt << /Filter /Standard /O (o) /U (u) >>";
    assert_eq!(read(first(&[]).replace(ROOT, trailer)), None);
    let null = first(&[]).replace(ROOT, "/Root 1 0 R /Encrypt null");
    assert_eq!(read(null).unwrap(), "old");
}

#[test]
fn object_streams_are_read_or_the_document_is_refused() {
    let with = |container: &str, listed: (u8, u32, u16)| {
        let mut pdf = page();
        pdf.object(6, container.as_bytes());
        pdf.entries.insert(5, listed);
        load(&lost(pdf.finish())).is_ok()
    };
    let stream = "<< /Type /ObjStm /N 1 /First 4 /Length 7 >> stream\n5 0 (x)\nendstream";
    assert!(with(stream, (2, 6, 0)));
    // Something else is listed.
    assert!(!with(stream, (2, 4, 0)));
    assert!(!with(stream, (1, 9, 0)));
    assert!(!with(stream, (0, 0, 0)));
    let filtered = stream.replace("/N 1", "/N 1 /Filter /FlateDecode");
    assert!(!with(&filtered, (0, 0, 0)));
    assert!(!with(&stream.replace("5 0 (", "z 0 ("), (0, 0, 0)));
    assert!(!with(&stream.replace("/ObjStm", "/ObjStn"), (2, 6, 0)));
    // It cannot hold itself, or what is there already.
    assert!(!with(&stream.replace("5 0 (", "6 0 ("), (0, 0, 0)));
    assert!(!with(&stream.replace("5 0 (", "4 0 ("), (0, 0, 0)));
}

#[test]
fn errors_stay_when_nothing_is_found() {
    let error = |pdf: &[u8]| load(pdf).unwrap_err().to_string();
    let empty = b"%PDF-1.5\nnothing here\n";
    assert_eq!(
        error(empty),
        load_with(empty, false).unwrap_err().to_string()
    );
    // Not a PDF, whatever it holds.
    let pdf = first(&[]);
    assert!(matches!(load(&pdf.as_bytes()[5..]), Err(LoadError::Header)));
    // One with a table but no pages still loads, for the reason to be given.
    let mut pdf = Pdf::new();
    pdf.object(1, b"<< /Type /Catalog >>");
    pdf.trailer = ROOT.into();
    assert!(!load(&pdf.finish()).unwrap().rebuilt);
}

#[test]
fn a_document_with_something_missing_is_refused() {
    // Object 6 is not used, so what it lacks does not matter.
    let with = |font: &str| {
        let page = PAGE[2].1.replace("/Type", &format!("/F {font} /Type"));
        first(&[(5, "(x)"), (6, "[99 0 R]")]).replace(PAGE[2].1, &page)
    };
    assert!(read(with("5 0 R")).is_some());
    assert_eq!(read(with("7 0 R")), None);
}

#[test]
fn rebuilt_documents_are_refused_like_others() {
    let refusal = |pdf: &[u8]| match compress_bytes(pdf, &Default::default()) {
        Err(Error::Refused(refusal)) => refusal,
        other => panic!("{:?}", other.map(|(_, stats)| stats.log)),
    };
    let aes = |user| {
        let aes = Arc::new(lopdf::encryption::crypt_filters::Aes128CryptFilter);
        lost(page_with_a_palette(&Scheme::filtered(
            4, aes, true, "owner", user,
        )))
    };
    assert_eq!(refusal(&aes("user")), Refusal::Encrypted);
    assert_eq!(refusal(&aes("")), Refusal::Protected);
    let signed = PAGE[0].1.replace(" >>", " /AcroForm << /SigFlags 3 >> >>");
    let pdf = first(&[]).replace(PAGE[0].1, &signed);
    assert_eq!(refusal(pdf.as_bytes()), Refusal::Signed);
}

#[test]
fn rebuilding_is_logged() {
    let pdf = first(&[]).replace("/Contents", "/MediaBox [0 0 9 9] /Contents");
    let pdf = pdf.replace("\nold\n", "\nq Q\n");
    let (out, stats) = compress_bytes(pdf.as_bytes(), &Default::default()).unwrap();
    assert_eq!(
        stats.log,
        ["rebuilt the cross-reference table: the one in the file is broken"]
    );
    assert!(!load(&out).unwrap().rebuilt);
    assert!(inspect_bytes(pdf.as_bytes()).unwrap().is_empty());
}

#[test]
fn looking_for_objects_is_bounded() {
    // Each could be looked at up to the end of the file, over and over.
    let start = std::time::Instant::now();
    for repeated in [
        "7 0 obj(",
        "7 0 obj[",
        "7 0 obj<</A(",
        "7 0 obj%",
        "trailer%",
        "xref ",
        "xref 1 1 ",
        "7 0 obj<<>>stream\n",
        "7 ",
        "%\n",
    ] {
        let pdf = first(&[]).replace("xref\n0", &(repeated.repeat(100_000) + "\nxref\n0"));
        assert_eq!(read(pdf).is_some(), repeated == "%\n", "{repeated}");
    }
    assert!(start.elapsed().as_secs() < 20);
}

#[test]
fn a_document_with_one_wrong_offset_is_rebuilt() {
    let mut pdf = page();
    pdf.entries.insert(4, (1, 11, 0));
    let pdf = pdf.finish();
    // The page is there without its content.
    assert!(!load_with(&pdf, false).unwrap().rebuilt);
    assert_eq!(content(&rebuilt(&pdf)).trim_ascii(), b"old");
    // Where that may bring back what was replaced, it is refused.
    let mut pdf = page();
    pdf.object(4, NEW.1.as_bytes());
    pdf.entries.insert(4, (1, 11, 0));
    let pdf = pdf.finish();
    assert_eq!(load(&pdf).unwrap().missing, Some((4, 0)));
    assert!(compress_bytes(&pdf, &Default::default()).is_err());
}
