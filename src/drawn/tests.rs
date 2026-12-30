use super::*;

/// The size in points at which image 5 is drawn. Page 3 draws it at 36 by 36;
/// page 4 has these entries and this content, and there are these other
/// objects, streams if they have data.
fn size(page: &str, content: &str, others: &[(u32, &str, Option<&str>)]) -> Option<(f64, f64)> {
    let image = "/Type/XObject/Subtype/Image/Width 600/Height 600/BitsPerComponent 8";
    let mut objects = vec![
        (1, "/Type/Catalog/Pages 2 0 R/Names 90 0 R", None),
        (2, "/Type/Pages/Kids[3 0 R 4 0 R]/Count 2", None),
        (
            3,
            "/Type/Page/Parent 2 0 R/Contents 6 0 R/Resources<</XObject<</I 5 0 R>>>>",
            None,
        ),
        (5, image, Some("x")),
        (6, "", Some("q 36 0 0 36 0 0 cm /I Do Q")),
        (7, "", Some(content)),
    ];
    let page = format!("/Type/Page/Parent 2 0 R/MediaBox[0 0 500 500]/Contents 7 0 R{page}");
    objects.push((4, &page, None));
    objects.extend_from_slice(others);
    let mut file = b"%PDF-1.7\n".to_vec();
    let mut rows = std::collections::BTreeMap::new();
    for (number, dict, data) in objects {
        let body = match data {
            Some(data) => format!("<<{dict}/Length {}>>stream\n{data}\nendstream", data.len()),
            // Anything but a dictionary as it is.
            None if dict.starts_with(' ') => dict.into(),
            None => format!("<<{dict}>>"),
        };
        rows.insert(number, file.len());
        file.extend(format!("{number} 0 obj\n{body}\nendobj\n").bytes());
    }
    let start = file.len();
    file.extend(b"xref\n");
    for (number, offset) in rows {
        file.extend(format!("{number} 1\n{offset:010} 00000 n \n").bytes());
    }
    let end = format!("trailer\n<</Root 1 0 R/Size 100>>\nstartxref\n{start}\n%%EOF\n");
    file.extend(end.bytes());
    let doc = crate::load::load(&file).unwrap().doc;
    let points = |inches: f64| (inches * 72.0 * 100.0).round() / 100.0;
    let extent = extents(&doc).get(&(5, 0)).copied();
    extent.map(|e| (points(e.w_inch), points(e.h_inch)))
}

const IMAGE: &str = "/Resources<</XObject<</I 5 0 R>>>>";
const LARGE: &str = "q 360 0 0 180 0 0 cm /I Do Q";
const SMALL: Option<(f64, f64)> = Some((36.0, 36.0));

#[test]
fn what_pages_draw_is_measured() {
    let form = "/Subtype/Form/Resources<</XObject<</I 5 0 R>>>>";
    let uses = "/Resources<</XObject<</F 8 0 R>>>>";
    let large = Some((360.0, 180.0));
    assert_eq!(size("", "", &[]), SMALL);
    assert_eq!(size(IMAGE, LARGE, &[]), large);
    // Units of the page: 1/7.2 inch, and one that not all readers know.
    let unit = |value: &str| size(&format!("{IMAGE}/UserUnit {value}"), LARGE, &[]);
    assert_eq!(unit("10"), Some((3600.0, 1800.0)));
    assert_eq!(unit("0.1"), large);
    let unit = size(
        &format!("{IMAGE}/UserUnit 8 0 R"),
        LARGE,
        &[(8, " 2", None)],
    );
    assert_eq!(unit, Some((720.0, 360.0)));
    // Forms, with a matrix.
    assert_eq!(size(uses, "/F Do", &[(8, form, Some(LARGE))]), large);
    let doubled = format!("{form}/Matrix[9 0 R 0 0 2 0 0]");
    let others = [(8, &doubled[..], Some(LARGE)), (9, " 2", None)];
    assert_eq!(size(uses, "/F Do", &others), Some((720.0, 360.0)));
    let by_reference = form.replace("/Form", " 9 0 R");
    let others = [(8, &by_reference[..], Some(LARGE)), (9, " /Form", None)];
    assert_eq!(size(uses, "/F Do", &others), large);
    // The image by a reference to a reference.
    let alias = "/Resources<</XObject<</I 8 0 R>>>>";
    assert_eq!(size(alias, LARGE, &[(8, " 5 0 R", None)]), large);
    // Resources named like others that lead nowhere.
    let other = "/Resources<</XObject<</I 5 0 R>>/Pattern<</P 77 0 R>>/Font 5>>";
    assert_eq!(size(other, &format!("/P scn /F 1 Tf {LARGE}"), &[]), large);
}

#[test]
fn what_else_draws_makes_the_size_unknown() {
    let form = "/Subtype/Form/Resources<</XObject<</I 5 0 R>>>>";
    let drawn = Some("/I Do");
    let annotation = |ap: &str| format!("/Annots[<</Subtype/Stamp/AP<<{ap}>>>>]");
    assert_eq!(size(&annotation("/N 8 0 R"), "", &[(8, form, drawn)]), None);
    let states = annotation("/D<</Off null/On 8 0 R>>");
    assert_eq!(size(&states, "", &[(8, form, drawn)]), None);
    // An annotation that draws something else.
    let nothing = [(8, "/Subtype/Form/Resources 9 0 R", Some("q Q"))];
    let others = [nothing[0], (9, "/XObject<</I 5 0 R>>", None)];
    assert_eq!(size(&annotation("/N 8 0 R"), "", &others), SMALL);

    let states = annotation("/D<</Off null/On 8 0 R>>");
    assert_eq!(size(&states, "", &others), SMALL);

    let pattern = "/PatternType 1/Resources<</XObject<</I 5 0 R>>>>";
    let uses = "/Resources<</Pattern<</P 8 0 R>>>>";
    for operator in ["scn", "SCN"] {
        let content = format!("/Pattern cs /P {operator}");
        assert_eq!(size(uses, &content, &[(8, pattern, drawn)]), None);
    }
    for operator in ["scn", "SCN"] {
        // One that does not draw the image it could.
        let content = format!("/P {operator}");
        assert_eq!(size(uses, &content, &[(8, pattern, Some("q"))]), SMALL);
    }
    // One without resources takes them from the page.
    let both = "/Resources<</Pattern<</P 8 0 R>>/XObject<</I 5 0 R>>>>";
    let bare = [(8, "/PatternType 1", drawn)];
    assert_eq!(size(both, "/P scn", &bare), None);

    // Glyphs, with resources from the font or from the page.
    let font = "/Subtype/Type3/CharProcs<</a 9 0 R>>/Resources<</XObject<</I 5 0 R>>>>";
    let glyph = (9, "", Some("1 0 d0 /I Do"));
    let uses = "/Resources<</Font<</F 8 0 R>>/ExtGState<</G<</Font[8 0 R 1]>>>>>>";
    assert_eq!(size(uses, "/F 1 Tf", &[(8, font, None), glyph]), None);
    assert_eq!(size(uses, "/G gs", &[(8, font, None), glyph]), None);
    let font = "/Subtype/Type3/CharProcs<</a 9 0 R>>";
    let uses = "/Resources<</Font<</F 8 0 R>>/XObject<</I 5 0 R>>>>";
    assert_eq!(size(uses, "/F 1 Tf", &[(8, font, None), glyph]), None);

    let uses = "/Resources<</ExtGState<</G<</SMask<</S/Alpha/G 8 0 R>>>>>>>>";
    assert_eq!(size(uses, "/G gs", &[(8, form, drawn)]), None);
    // A form within one of them.
    let outer = (
        9,
        "/Subtype/Form/Resources<</XObject<</F 8 0 R>>>>",
        Some("/F Do"),
    );
    let uses = annotation("/N 9 0 R");
    assert_eq!(size(&uses, "", &[(8, form, drawn), outer]), None);
    // What no page has: a template.
    let names = (90, "/Templates<</Names[(t) 8 0 R]>>", None);
    let template = "/Type/Template/Resources<</XObject<</I 5 0 R>>>>";
    assert_eq!(size("", "", &[names, (8, template, None)]), None);
    // The same, but nothing leads to it.
    assert_eq!(size("", "", &[(8, template, None)]), SMALL);
}

#[test]
fn resources_around_a_glyph_count_each_time() {
    // The font has no resources, so what its glyph draws is up to the page:
    // nothing on one, image 5 on the other.
    let font = (8, "/Subtype/Type3/CharProcs<</a 9 0 R>>", None);
    let glyph = (9, "", Some("1 0 d0 /I Do"));
    let inner = "/Subtype/Form/Resources<</Font<</F 8 0 R>>/XObject<</I 5 0 R>>>>";
    let uses = "/Resources<</Font<</F 8 0 R>>/XObject<</X 10 0 R/J 5 0 R>>>>";
    let others = [font, glyph, (10, inner, Some("/F 1 Tf"))];
    assert_eq!(size(uses, "/F 1 Tf", &others[..2]), SMALL);
    assert_eq!(size(uses, "/F 1 Tf /X Do", &others), None);
}

#[test]
fn what_cannot_be_read_makes_the_size_unknown() {
    let form = "/Subtype/Form/Resources<</XObject<</I 5 0 R>>>>";
    let uses = "/Resources<</XObject<</F 8 0 R>>>>";
    let bad = [
        "0.0.1 w",
        "1 foo",
        "1w",
        "5 1 0 0 1 0 0 cm",
        "1 0",
        ")",
        "]",
        ">>",
        "{ }",
        "- w",
        "EI",
        "1e-5 w",
        "1 0 R",
        "BT (abc",
        "/a 0 0 1 0 0 cm /I Do",
    ];
    for bad in bad {
        let content = format!("{LARGE} {bad}");
        assert_eq!(size(IMAGE, &content, &[]), None, "{bad}");
        // In a form, in the page that uses it, and in an annotation.
        let others = [(8, form, Some(&content[..]))];
        assert_eq!(size(uses, "/F Do", &others), None, "{bad}");
        let others = [(8, form, Some(LARGE))];
        let last = bad.strip_suffix("/I Do").unwrap_or(bad);
        if last == bad {
            let content = format!("/F Do {bad}");
            assert_eq!(size(uses, &content, &others), None, "{bad}");
        }
        let annotation = "/Annots[<</AP<</N 8 0 R>>>>]";
        let others = [(8, form, Some(bad))];
        assert_eq!(size(annotation, "", &others), None, "{bad}");
    }
    // A matrix that is there and is none.
    for matrix in ["[1 0 0 1 0]", "[/a 0 0 1 0 0]", "5", "88 0 R"] {
        let form = format!("{form}/Matrix {matrix}");
        let others = [(8, &form[..], Some(LARGE))];
        assert_eq!(size(uses, "/F Do", &others), None, "{matrix}");
    }
    // Forms in forms without end.
    let own = "/Subtype/Form/Resources<</XObject<</F 8 0 R/I 5 0 R>>>>";
    let others = [(8, own, Some("/F Do"))];
    assert_eq!(size(uses, "/F Do", &others), None);
    // Too much to read.
    let content = "0 0 m ".repeat(crate::limits::MAX_LIVE_COST + 1);
    assert_eq!(size(IMAGE, &content, &[]), None);
    // In what has no resources, so that all around it count.
    let inner = "/Subtype/Form/Resources<</Pattern<</P 9 0 R>>>>";
    let uses = "/Resources<</XObject<</F 8 0 R/I 5 0 R>>>>";
    let others = [
        (8, inner, Some("/P scn")),
        (9, "/PatternType 1", Some("foo")),
    ];
    assert_eq!(size(uses, "/F Do", &others), None);
    // Numbers out of range.
    let huge = format!("1{}.0 0 0 1 0 0 cm ", "0".repeat(38));
    let content = format!("{}/I Do", huge.repeat(9));
    assert_eq!(size(IMAGE, &content, &[]), None);
}

#[test]
fn masks_are_as_large_as_their_images() {
    let image = "/Subtype/Image/Width 9/Height 9";
    let uses = "/Resources<</XObject<</J 8 0 R/I 5 0 R>>>>";
    let large = "360 0 0 180 0 0 cm /J Do";
    // Image 5 is the mask of 8.
    let soft = format!("{image}/SMask 5 0 R");
    let hard = format!("{image}/Mask 5 0 R");
    for mask in [&soft, &hard] {
        let others = [(8, &mask[..], Some("x"))];
        assert_eq!(size(uses, large, &others), Some((360.0, 180.0)));
        assert_eq!(size(uses, &format!("{large} foo"), &others), None);
    }
    // At a size that is not known only for the image.
    let form = "/Subtype/Form/Resources<</XObject<</J 8 0 R>>>>";
    let others = [(8, &soft[..], Some("x")), (9, form, Some("/J Do"))];
    let annotation = "/Annots[<</AP<</N 9 0 R>>>>]";
    assert_eq!(size(annotation, "", &others), None);
    // Image 5 has the mask 9, which is drawn larger by itself.
    let run = |matte: &str, entries: &str, content: &str| {
        let mask = format!("{image}{matte}");
        let others = [
            (9, &mask[..], Some("x")),
            // The last of two objects with the same number counts.
            (5, "/Subtype/Image/SMask 9 0 R", Some("x")),
            (8, &form.replace("8 0", "9 0")[..], Some("/J Do")),
        ];
        size(entries, content, &others)
    };
    let uses = "/Resources<</XObject<</J 9 0 R>>>>";
    let annotation = "/Annots[<</AP<</N 8 0 R>>>>]";
    assert_eq!(run("", uses, large), SMALL);
    assert_eq!(run("/Matte[0]", uses, large), Some((360.0, 180.0)));
    assert_eq!(run("", annotation, ""), SMALL);
    assert_eq!(run("/Matte[0]", annotation, ""), None);
}

#[test]
fn pages_that_share_a_long_list_do_not_take_forever() {
    use crate::model::{Document, Object, dictionary};
    // Walking this in full would take a step for each pair of a page and an
    // annotation.
    let measure = |n: usize| {
        let mut doc = Document::new();
        let image = doc.add_object(Stream::new(
            dictionary! { "Subtype" => "Image", "Width" => 9, "Height" => 9 },
            Vec::new(),
        ));
        let content = Stream::new(Dictionary::new(), b"72 0 0 72 0 0 cm /I Do".to_vec());
        let content = doc.add_object(content);
        let annotation = doc.add_object(Dictionary::new());
        let annotations = doc.add_object(vec![Object::Reference(annotation); n]);
        let pages = doc.add_object(Dictionary::new());
        let page = |_| {
            doc.add_object(dictionary! {
                "Type" => "Page", "Parent" => pages, "Annots" => annotations,
                "Contents" => content,
                "Resources" => dictionary! { "XObject" => dictionary! { "I" => image } },
            })
        };
        let kids: Vec<Object> = (0..n).map(page).map(Object::from).collect();
        let node = dictionary! { "Type" => "Pages", "Kids" => kids };
        doc.objects.insert(pages, node.into());
        let root = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages });
        doc.trailer.set("Root", root);
        extents(&doc).get(&image).map(|extent| extent.w_inch)
    };
    assert_eq!(measure(500), Some(1.0));
    assert_eq!(measure(3_300), None);
}

#[test]
fn searches_in_many_resources_do_not_take_forever() {
    // 80 nodes above page 4, each with resources that do not have the name.
    let dicts: Vec<String> = (10..90)
        .map(|n| format!("/Parent {} 0 R/Resources<</N {n}>>", n + 1))
        .collect();
    let mut nodes: Vec<_> = (10..).zip(&dicts).map(|(n, d)| (n, &**d, None)).collect();
    nodes.last_mut().unwrap().1 = "/Resources<<>>";
    let page = format!("{IMAGE}/Parent 10 0 R");
    let after = |searches: usize| {
        let content = "/P scn ".repeat(searches) + LARGE;
        size(&page, &content, &nodes)
    };
    assert_eq!(after(1000), Some((360.0, 180.0)));
    // Not walked to the end, so the size is not known.
    assert_eq!(after(600_000), None);
}
