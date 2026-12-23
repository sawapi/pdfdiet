use std::sync::Arc;

use lopdf::Document;

use crate::load::crypt::tests::{Scheme, page_with_a_palette};
use crate::load::objects::tests::Pdf;
use crate::load::{LoadError, Loaded, allowance, load, load_with};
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
/// Between two revisions.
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
    let page = doc.page_iter().next().unwrap();
    doc.get_page_content(page)
}

#[track_caller]
fn same(pdf: Vec<u8>) {
    let listed = load(&pdf).unwrap();
    assert!(!listed.rebuilt);
    let doc = rebuilt(&lost(pdf));
    assert_eq!(doc.objects, listed.doc.objects);
    assert_eq!(root(&doc), root(&listed.doc));
    assert_eq!(
        doc.encryption_state.is_some(),
        listed.doc.encryption_state.is_some()
    );
}

#[test]
fn documents_are_the_same_without_their_table() {
    same(page().finish());
    // An object replaced by an update, one in an object stream, and one of
    // those replaced by an update and the other way around.
    let mut pdf = page();
    pdf.object(6, b"(old)");
    pdf.object(7, b"(old)");
    pdf.object_stream(10, &[(8, "(old)")], true);
    pdf.bytes.extend(BREAK.bytes());
    pdf.object_stream(9, &[(5, "(five)"), (6, "(new)")], true);
    pdf.object(7, b"(new)");
    pdf.object(8, b"(new)");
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
    let pdf = first(&[]) + &update(&[NEW]);
    assert_eq!(content(&rebuilt(pdf.as_bytes())).trim_ascii(), b"new");
    // As it was for the tests that compare with that.
    assert!(load_with(pdf.as_bytes(), false).is_err());
    // Neither does how lines end, or what comes before the header.
    assert_eq!(read(pdf.replace('\n', "\r\n")).unwrap(), "new");
    assert_eq!(read(pdf.replace('\n', "\r")).unwrap(), "new");
    assert_eq!(read(format!("junk\n{pdf}\0\0")).unwrap(), "new");
    assert_eq!(read(pdf.replace("%%EOF\n", "%%EOF")).unwrap(), "new");
    assert_eq!(read(pdf.replace("endobj\n", "")).unwrap(), "new");
    // A table that counts from 1 though it starts with object 0.
    let table = "xref\n0 1\n0000000000 65535 f \n1 1\n";
    let from_one = "xref\n1 2\n0000000000 65535 f \n";
    assert_eq!(read(first(&[]).replace(table, from_one)).unwrap(), "old");
}

/// Documents of several revisions whose last one has the content `new`.
fn updated() -> Vec<Vec<u8>> {
    let mut pdf = page();
    pdf.object_stream(6, &[(5, "(old)")], false);
    pdf.bytes.extend(BREAK.bytes());
    pdf.object(NEW.0, NEW.1.as_bytes());
    let plain = lost(pdf.finish());
    // The page itself is replaced, by one in an object stream.
    let mut pdf = page();
    pdf.bytes.extend(BREAK.bytes());
    pdf.object(5, NEW.1.as_bytes());
    let new = PAGE[2].1.replace("4 0 R", "5 0 R");
    pdf.object_stream(6, &[(3, &new)], false);
    vec![
        (first(&[]) + &update(&[NEW])).into_bytes(),
        (first(&[]) + &update(&[(7, "(x)")]) + &update(&[(8, "(x)"), NEW])).into_bytes(),
        plain,
        lost(pdf.finish()),
    ]
}

#[test]
fn damage_never_brings_back_what_was_replaced() {
    for (n, pdf) in updated().into_iter().enumerate() {
        assert_eq!(read(&pdf).as_deref(), Some("new"), "{n}");
        let eofs = pdf.windows(5).enumerate().filter(|(_, w)| *w == b"%%EOF");
        // Up to here the last revision has left no trace.
        let last = eofs.map(|(at, _)| at + 6).rev().nth(1).unwrap();
        let check = |damaged: &[u8], what: &str, at: usize| {
            assert_ne!(
                read(damaged).as_deref(),
                Some("old"),
                "{n}: {what} at {at}: {}",
                String::from_utf8_lossy(damaged)
            );
        };
        for at in last + 1..pdf.len() {
            check(&pdf[..at], "cut", at);
        }
        for at in 0..pdf.len() {
            for gone in [1, 2, 9, 30] {
                // Not all there is of the last revision.
                if at <= last && at + gone >= pdf.len() {
                    continue;
                }
                let end = (at + gone).min(pdf.len());
                check(&[&pdf[..at], &pdf[end..]].concat(), "gap", at);
                let zeros = vec![0; end - at];
                check(&[&pdf[..at], &zeros, &pdf[end..]].concat(), "zeros", at);
            }
            for byte in *b"x7 %\n" {
                let mut damaged = pdf.clone();
                damaged[at] = byte;
                check(&damaged, "change", at);
            }
        }
    }
}

#[test]
fn a_trailer_is_needed() {
    // Nothing else tells whether the document is encrypted, or complete.
    let body = format!("%PDF-1.5\n{}", objects(&PAGE));
    assert_eq!(read(&body), None);
    let with = |trailer: &str| read(format!("{body}{trailer}"));
    assert_eq!(with("trailer << /Size 5 >>"), None);
    assert_eq!(with("trailer << /Root 1 0 R"), None);
    // One that leads nowhere is no better than none.
    assert_eq!(with("trailer << /Root 77 0 R >>"), None);
    assert_eq!(with("trailer << /Root 1 0 R >>").unwrap(), "old");
    // Its table may be missing or damaged, but then nothing may depend on it.
    let damaged = |pdf: String| read(pdf.replace("0000000009 00000 n", "00000000zz"));
    assert_eq!(damaged(first(&[])).unwrap(), "old");
    assert_eq!(damaged(first(&[]) + &update(&[NEW])), None);
    let count = |pdf: String| read(pdf.replace("4 1\n", "4 2\n"));
    assert_eq!(count(first(&[])).unwrap(), "old");
    assert_eq!(count(first(&[]) + &update(&[NEW])), None);
    let [_, _, stream, _] = &updated()[..] else {
        unreachable!()
    };
    let at = stream.windows(2).rposition(|w| w == b"/W").unwrap();
    let mut stream = stream.clone();
    stream[at + 1] = b'X';
    assert_eq!(read(stream), None);
    // Nothing may come after the last one.
    let more = |object: &str| read(first(&[]).replace(BREAK, object));
    assert_eq!(more("").unwrap(), "old");
    assert_eq!(more("8 0 obj (x) endobj"), None);
    // The last one counts, and must have a root.
    let catalog = (8, PAGE[0].1);
    let pdf = first(&[]) + &update(&[catalog]).replace("/Root 1", "/Root 8");
    assert_eq!(root(&rebuilt(pdf.as_bytes())), 8);
    assert_eq!(read(pdf.replace("/Root 8", "/Rxxt 8")), None);
    // Not so the second one of a linearized file.
    let linearized = |key: &str| {
        let hint = objects(&[(9, &format!("<< /{key} 1 >>"))]);
        let front = section(&[3, 4, 9], UPDATE) + &objects(&PAGE[2..]);
        let back = objects(&PAGE[..2]) + &section(&[1, 2], "/Size 3");
        read(format!("%PDF-1.5\n{hint}{front}{BREAK}{back}"))
    };
    assert_eq!(linearized("Linearized").unwrap(), "old");
    assert_eq!(linearized("Other"), None);
}

#[test]
fn nothing_may_be_left_unexplained() {
    let with = |between: &str| read(first(&[]) + between + &update(&[(7, "(x)")]));
    assert_eq!(with("% a comment\n").unwrap(), "old");
    for between in [
        "junk\n",
        "endobj\n",
        "endstream\n",
        "12\n",
        "% 4 0 obj\n",
        "% trailer\n",
        "%PDF-1.5\n",
        "xref\n0 1\n",
        "4 0 obj << /A ) >> endobj\n",
        "4 0 obj endobj\n",
        "4 0 %\nobj (x) endobj\n",
        "0 0 obj (x) endobj\n",
        "4294967294 0 obj (x) endobj\n",
    ] {
        assert_eq!(with(between), None, "{between}");
    }
}

#[test]
fn sections_must_agree_with_what_is_found() {
    // An update that lists what it does not hold.
    let pdf = first(&[]) + &objects(&[(7, "(x)")]) + &section(&[4, 7], UPDATE);
    assert_eq!(read(pdf), None);
    // What it frees is gone.
    let free = |n: u32| {
        let section = section(&[7], UPDATE);
        let row = format!("trailer\n{n} 1\n0000000000 00001 f \ntrailer\n");
        let section = section
            .replace("trailer\n", &row)
            .replacen("trailer\n", "", 1);
        load((first(&[(5, "(x)")]) + &objects(&[(7, "(x)")]) + &section).as_bytes())
    };
    assert!(!free(5).unwrap().doc.objects.contains_key(&(5, 0)));
    assert!(free(4).is_err());
    // Unless it says so only to readers that do not know object streams.
    let hybrid = |key: &str| {
        let mut pdf = page();
        pdf.object_stream(6, &[(5, "(x)")], false);
        let mut pdf = pdf.finish();
        pdf.truncate(pdf.len() - BREAK.len() - 2);
        let table = section(&[1, 2, 3, 4], &format!("{ROOT} /{key} 9"));
        let free = "5 1\n0000000000 00000 f \ntrailer";
        pdf.extend(table.replace("trailer", free).bytes());
        let (xref, _) = super::rebuild(&pdf, &mut allowance(pdf.len())).unwrap();
        xref.get(5).is_some()
    };
    assert!(hybrid("XRefStm"));
    assert!(!hybrid("Prev"));
    // The same number twice in one revision.
    let twice = format!("%PDF-1.5\n{}{}", objects(&PAGE), objects(&[NEW]));
    assert_eq!(read(twice + &section(&[1, 2, 3, 4], ROOT)), None);
    // An object stream that is not what the cross-reference stream lists.
    let write = |listed: bool| {
        let mut pdf = page();
        pdf.object(5, b"(own)");
        let own = pdf.entries[&5];
        pdf.bytes.extend(BREAK.bytes());
        pdf.object_stream(6, &[(5, "(member)")], false);
        if !listed {
            pdf.entries.insert(5, own);
        }
        load(&lost(pdf.finish())).is_ok()
    };
    assert!(write(true));
    assert!(!write(false));
}

#[test]
fn data_that_may_go_on_is_not_guessed_at() {
    let with = |length: &str, data: &str| {
        let stream = format!("<< /Length {length} >> stream\n{data}\nendstream");
        read(first(&[(7, &stream)])).is_some()
    };
    let inner = "4 0 obj << /Length 2 >> stream\nno\nendstream endobj\n8 0 obj (no) endobj\n";
    assert!(with(&inner.len().to_string(), inner));
    assert!(with("1", "no more"));
    for length in ["1", "99999", "77 0 R", "(x)"] {
        assert!(!with(length, inner), "{length}");
        // One that ends before the first of them.
        let early = "endstream endobj\n4 0 obj (no) endobj\n8 0 obj << >> stream\n";
        assert!(!with(length, early), "{length}");
    }
    // It does not start as it must.
    for start in [" stream ", " strxam\n", "\n12 stream\n"] {
        let stream = format!("<< /Length 2 >>{start}no\nendstream");
        assert_eq!(read(first(&[(7, &stream)])), None, "{start}");
    }
    // The file ends in it.
    let body = objects(&PAGE);
    let cut = "7 0 obj << /Type /XRef /Root 1 0 R /Length 9 >> stream\nno";
    assert_eq!(read(format!("%PDF-1.5\n{body}{cut}")), None);
}

#[test]
fn signs_of_encryption_are_not_ignored() {
    let loads = |object: &str| read(first(&[(7, object)])).is_some();
    assert!(loads("<< /Filter /X /V 1 >>"));
    for keys in ["/O (o) /U (u)", "/Recipients [(r)]", "/CF << >>"] {
        assert!(!loads(&format!("<< /Filter 12 0 R {keys} >>")), "{keys}");
    }
    assert!(!loads("<< /Encrypt 5 0 R >>"));
    // Trailers that do not agree.
    let with = |old: &str, new: &str| {
        let first = first(&[]).replace("/Root", &format!("{old} /Root"));
        read(first + &update(&[NEW]).replace("/Root", &format!("{new} /Root"))).is_some()
    };
    assert!(with("", ""));
    assert!(with("", "/Encrypt null"));
    assert!(with("/Encrypt null", ""));
    assert!(!with("", "/Encrypt 5 0 R"));
    assert!(!with("/Encrypt 5 0 R", ""));
    // Even one that need not have a root.
    let hint = objects(&[(9, "<< /Linearized 1 >>")]);
    let front = section(&[9], ROOT) + &objects(&PAGE);
    let back = section(&[1, 2, 3, 4], "/Encrypt << >>");
    assert_eq!(read(format!("%PDF-1.5\n{hint}{front}{back}")), None);
}

#[test]
fn object_streams_no_longer_used_are_ignored() {
    // As in a file written anew that still carries those of the old one.
    let write = |end: &str| {
        let mut pdf = page();
        pdf.object_stream(9, &[(3, "(stale)")], true);
        pdf.bytes.extend(section(&[1, 2, 3, 4], end).bytes());
        read(&pdf.bytes)
    };
    assert_eq!(write(ROOT).unwrap(), "old");
    // They count if the trailer may lead to a cross-reference stream.
    assert_eq!(write("/Root 1 0 R /Prev 5"), None);
    assert_eq!(write("/Root 1 0 R /XRefStm 5"), None);
}

#[test]
fn object_streams_are_read_or_the_document_is_refused() {
    let with = |container: &str| {
        let mut pdf = page();
        pdf.object(6, container.as_bytes());
        pdf.entries.insert(5, (2, 6, 0));
        load(&lost(pdf.finish())).is_ok()
    };
    let stream = "<< /Type /ObjStm /N 1 /First 4 /Length 7 >> stream\n5 0 (x)\nendstream";
    assert!(with(stream));
    assert!(!with(&stream.replace("/N 1", "/N 1 /Filter /FlateDecode")));
    assert!(!with(&stream.replace("5 0 (", "z 0 (")));
    let two = |members: [(u32, &str); 2], listed: Option<u32>| {
        let mut pdf = page();
        pdf.object_stream(6, &members[..1], false);
        pdf.bytes.extend(BREAK.bytes());
        pdf.object_stream(7, &members[1..], false);
        if let Some(container) = listed {
            pdf.entries.insert(5, (2, container, 0));
        }
        load(&lost(pdf.finish())).is_ok()
    };
    // One inside another is not possible.
    assert!(two([(5, "(x)"), (8, "(x)")], None));
    assert!(!two([(5, "(x)"), (6, "(x)")], None));
    // Of two that hold the object, the later one must be listed.
    assert!(two([(5, "(x)"), (5, "(x)")], Some(7)));
    assert!(!two([(5, "(x)"), (5, "(x)")], Some(6)));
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
    let pdf = first(&[]) + &update(&[(1, &signed)]);
    assert_eq!(refusal(pdf.as_bytes()), Refusal::Signed);
}

#[test]
fn rebuilding_is_logged() {
    let pdf = first(&[]).replace("/Contents", "/MediaBox [0 0 9 9] /Contents");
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
        let pdf = first(&[]) + &repeated.repeat(100_000);
        assert_eq!(read(pdf).is_some(), repeated == "%\n", "{repeated}");
    }
    assert!(start.elapsed().as_secs() < 20);
}
