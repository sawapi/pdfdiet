use std::sync::Arc;

use lopdf::Document;

use crate::load::crypt::tests::{Scheme, page_with_a_palette};
use crate::load::objects::tests::Pdf;
use crate::load::{LoadError, Loaded, load, load_with};
use crate::{Error, Refusal, compress_bytes, inspect_bytes};

/// A document of one page whose content is `content`.
fn page(content: &str) -> Pdf {
    let mut pdf = Pdf::new();
    pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R >>");
    pdf.object(2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>");
    let page = "/Type /Page /Parent 2 0 R /MediaBox [0 0 9 9] /Contents 4 0 R";
    pdf.object(3, format!("<< {page} >>").as_bytes());
    pdf.stream(4, &format!("/Length {}", content.len()), content.as_bytes());
    pdf.trailer = "/Root 1 0 R".into();
    pdf
}

/// `pdf` with a `startxref` that leads nowhere.
fn lost(mut pdf: Vec<u8>) -> Vec<u8> {
    let at = pdf.windows(9).rposition(|w| w == b"startxref").unwrap();
    pdf.truncate(at);
    pdf.extend(b"startxref\n3\n%%EOF\n");
    pdf
}

/// The end of a revision whose table cannot be found.
const END: &str = "\ntrailer << /Root 1 0 R >> startxref\n3\n%%EOF\n";

/// `pdf` up to its cross-reference stream, then `end`.
fn without_table(pdf: Pdf, end: &str) -> Vec<u8> {
    let mut bytes = pdf.bytes;
    bytes.extend(end.bytes());
    bytes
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
    same(page("q Q").finish());
    // An object replaced by an update, one in an object stream, and one of
    // those replaced by an update and the other way around.
    let mut pdf = page("q Q");
    pdf.object(6, b"(old)");
    pdf.object(7, b"(old)");
    pdf.object_stream(9, &[(5, "(five)"), (6, "(new)"), (8, "(old)")], true);
    pdf.object(7, b"(new)");
    pdf.object(8, b"(new)");
    same(pdf.finish());
    // A length that is a reference, and data that holds objects.
    let mut pdf = page("q Q");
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
fn entries_that_lead_astray_are_not_used() {
    let mut pdf = page("q Q");
    for entry in pdf.entries.values_mut() {
        entry.1 += 3;
    }
    let pdf = pdf.finish();
    assert_eq!(content(&rebuilt(&pdf)).trim_ascii(), b"q Q");
    // As they were for the tests that compare with that.
    assert!(!load_with(&pdf, false).unwrap().rebuilt);
}

#[test]
fn a_trailer_is_needed() {
    // Nothing else tells whether the document is encrypted, or complete.
    assert!(load(&without_table(page("q Q"), "")).is_err());
    let end = "trailer << /Size 5 >> startxref\n3\n%%EOF";
    assert!(load(&without_table(page("q Q"), end)).is_err());
    assert!(load(&without_table(page("q Q"), "trailer << /Root 1 0 R")).is_err());
    // One that leads nowhere is no better than none.
    assert!(load(&without_table(page("q Q"), &END.replace("1 0", "77 0"))).is_err());
    // The last one counts.
    let mut pdf = page("q Q");
    pdf.object(8, b"<< /Type /Catalog /Pages 2 0 R >>");
    let end = format!("{END}{}", END.replace("1 0", "8 0"));
    assert_eq!(root(&rebuilt(&without_table(pdf, &end))), 8);
}

#[test]
fn updates_count_only_if_they_are_whole() {
    let with = |update: &str| {
        let pdf = without_table(page("q Q"), &format!("{END}{update}"));
        load(&pdf)
            .ok()
            .map(|loaded| content(&loaded.doc).trim_ascii().to_vec())
    };
    let new = "4 0 obj << /Length 3 >> stream\nnew\nendstream endobj";
    assert_eq!(with("").unwrap(), b"q Q");
    assert_eq!(with(&format!("{new}{END}")).unwrap(), b"new");
    let comment = format!("% 4 0 obj (no) endobj\n{END}");
    assert_eq!(with(&comment).unwrap(), b"q Q");
    // Cut short, wherever that is.
    for cut in 1..=new.len() {
        assert_eq!(with(&new[..cut]), None, "{}", &new[..cut]);
    }
    // The new copy cannot be read, or not be told to be one.
    for bad in [
        "4 0 obj endobj",
        "4 0 obj << /A ) >> endobj",
        "4 0 %\nobj (new) endobj",
    ] {
        assert_eq!(with(&format!("{bad}{END}")), None, "{bad}");
    }
    // An object stream that cannot be read may hold a new copy.
    let bad = "9 0 obj << /Type /ObjStm /N 1 /First 4 /Filter /No /Length 3 >> stream\nnew\nendstream endobj";
    let end = END.replace("/Root", "/Prev 5 /Root");
    assert_eq!(with(&format!("{bad}{end}")), None);
}

#[test]
fn data_that_may_go_on_is_not_guessed_at() {
    let with = |length: &str, data: &str| {
        let mut pdf = page("q Q");
        pdf.stream(7, &format!("/Length {length}"), data.as_bytes());
        load(&without_table(pdf, END)).is_ok()
    };
    let inner = "4 0 obj << /Length 2 >> stream\nno\nendstream endobj\n8 0 obj (no) endobj\n";
    assert!(with(&inner.len().to_string(), inner));
    assert!(with("1", "no objects"));
    for length in ["1", "99999", "77 0 R", "(x)"] {
        assert!(!with(length, inner), "{length}");
    }
    // The file ends in it, or it does not start as it must.
    for object in [
        "8 0 obj << /Length 9 >> stream\nno",
        "8 0 obj << /Length 2 >> stream no\nendstream endobj",
    ] {
        let end = format!("\ntrailer << /Root 1 0 R >>\n{object}");
        assert!(load(&without_table(page("q Q"), &end)).is_err(), "{object}");
    }
}

#[test]
fn signs_of_encryption_are_not_ignored() {
    let loads = |object: &str, end: &str| {
        let mut pdf = page("q Q");
        pdf.object(7, object.as_bytes());
        load(&without_table(pdf, end)).is_ok()
    };
    assert!(loads("<< /Filter /X /V 1 >>", END));
    for keys in ["/O (o) /U (u)", "/Recipients [(r)]", "/CF << >>"] {
        let dict = format!("<< /Filter 12 0 R /V 1 {keys} >>");
        assert!(!loads(&dict, END), "{keys}");
    }
    assert!(!loads("<< /Encrypt 5 0 R >>", END));
    assert!(!loads("(x)", &format!("\n/Encrypt 5 0 R >>{END}")));
    // Trailers that do not agree.
    let encrypted = END.replace("/Root", "/Encrypt 5 0 R /Root");
    assert!(!loads("(x)", &format!("{encrypted}{END}")));
    assert!(!loads("(x)", &format!("{END}{encrypted}")));
    let null = END.replace("/Root", "/Encrypt null /Root");
    assert!(loads("(x)", &format!("{null}{END}")));
}

#[test]
fn object_streams_no_longer_used_are_ignored() {
    // As in a file written anew that still carries those of the old one.
    let write = |end: &str| {
        let mut pdf = page("q Q");
        pdf.object_stream(9, &[(3, "(stale)")], true);
        without_table(pdf, end)
    };
    let doc = rebuilt(&write("trailer << /Root 1 0 R >> startxref\n3\n%%EOF"));
    assert_eq!(content(&doc).trim_ascii(), b"q Q");
    // They count if the trailer may lead to a cross-reference stream.
    for key in ["/Prev 5", "/XRefStm 5"] {
        let end = format!("trailer << /Root 1 0 R {key} >> startxref\n3\n%%EOF");
        assert!(load(&write(&end)).is_err());
    }
}

#[test]
fn object_streams_count_from_where_they_are_written() {
    let write = |containers: [(u32, u32, &str); 2]| {
        let mut pdf = page("q Q");
        pdf.bytes.extend(b"\ntrailer << /Root 1 0 R >>\n");
        for (container, number, member) in containers {
            pdf.object_stream(container, &[(number, member)], true);
        }
        load(&without_table(pdf, "")).map(|loaded| loaded.doc)
    };
    // They are in use if they come after a trailer that leads to none.
    let doc = write([(9, 6, "(old)"), (8, 6, "(new)")]).unwrap();
    let string = doc.get_object((6, 0)).unwrap().as_str().unwrap();
    assert_eq!(string, b"new");
    // One inside another is not possible.
    assert!(write([(8, 6, "(x)"), (9, 8, "(x)")]).is_err());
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
    let pdf = lost(page("q Q").finish());
    assert!(matches!(load(&pdf[5..]), Err(LoadError::Header)));
    // One with a table but no pages still loads, for the reason to be given.
    let mut pdf = Pdf::new();
    pdf.object(1, b"<< /Type /Catalog >>");
    pdf.trailer = "/Root 1 0 R".into();
    assert!(!load(&pdf.finish()).unwrap().rebuilt);
}

#[test]
fn a_document_with_something_missing_is_refused() {
    let loads = |font: &str| {
        let mut pdf = page("q Q");
        let page = "/Type /Page /Parent 2 0 R /MediaBox [0 0 9 9] /Contents 4 0 R";
        let page = format!("<< {page} /Resources << /Font << /F {font} >> >> >>");
        pdf.object(3, page.as_bytes());
        pdf.object(5, b"<< /Type /Font >>");
        // Not used, so what it lacks does not matter.
        pdf.object(6, b"[99 0 R]");
        load(&without_table(pdf, END)).is_ok()
    };
    assert!(loads("5 0 R"));
    assert!(!loads("7 0 R"));
}

#[test]
fn rebuilt_documents_are_refused_like_others() {
    let options = crate::CompressOptions::default;
    let refusal = |pdf: &[u8]| match compress_bytes(pdf, &options()) {
        Err(Error::Refused(refusal)) => refusal,
        other => panic!("{:?}", other.map(|(_, stats)| stats.log)),
    };
    let aes = |user| {
        let aes = Arc::new(lopdf::encryption::crypt_filters::Aes128CryptFilter);
        page_with_a_palette(&Scheme::filtered(4, aes, true, "owner", user))
    };
    assert_eq!(refusal(&lost(aes("user"))), Refusal::Encrypted);
    assert_eq!(refusal(&lost(aes(""))), Refusal::Protected);
    // Signed.
    let mut pdf = page("q Q");
    pdf.object(
        1,
        b"<< /Type /Catalog /Pages 2 0 R /AcroForm << /SigFlags 3 >> >>",
    );
    assert_eq!(refusal(&lost(pdf.finish())), Refusal::Signed);
}

#[test]
fn rebuilding_is_logged() {
    let pdf = lost(page("q 1 0 0 rg 1 2 3 4 re f Q").finish());
    let (out, stats) = compress_bytes(&pdf, &Default::default()).unwrap();
    assert_eq!(
        stats.log,
        ["rebuilt the cross-reference table: the one in the file is broken"]
    );
    assert!(!load(&out).unwrap().rebuilt);
    assert!(inspect_bytes(&pdf).unwrap().is_empty());
}

#[test]
fn looking_for_objects_is_bounded() {
    // Each could be looked at up to the end of the file, over and over.
    for (repeated, fails) in [
        ("7 0 obj(", false),
        ("7 0 obj[", false),
        ("7 0 obj<</A(", false),
        ("7 0 obj%", false),
        ("trailer%", true),
    ] {
        let mut pdf = page("q Q").bytes;
        pdf.extend(END.replace("startxref\n3\n%%EOF", "").bytes());
        pdf.extend(format!(" {repeated}").repeat(100_000).bytes());
        let start = std::time::Instant::now();
        assert_eq!(load(&pdf).is_err(), fails, "{repeated}");
        assert!(start.elapsed().as_secs() < 20, "{repeated}");
    }
    // Numbers that would take long to write.
    let mut pdf = page("q Q").bytes;
    pdf.extend(b"4294967294 0 obj (x) endobj");
    pdf.extend(END.bytes());
    assert_eq!(rebuilt(&pdf).max_id, 4);
}
