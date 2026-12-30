//! Tests of the model, and conversion between it and that of the library used
//! before, for the tests that compare with it.

use super::*;

/// With reals as exact as the library used before had them.
pub(crate) fn rounded(object: Object) -> Object {
    let round = |dict: Dictionary| -> Dictionary {
        let mut dict = dict;
        for (_, value) in dict.iter_mut() {
            *value = rounded(std::mem::replace(value, Object::Null));
        }
        dict
    };
    match object {
        Object::Real(value) => Object::Real((value as f32).into()),
        Object::Array(items) => Object::Array(items.into_iter().map(rounded).collect()),
        Object::Dictionary(dict) => Object::Dictionary(round(dict)),
        Object::Stream(mut stream) => {
            stream.dict = round(stream.dict);
            Object::Stream(stream)
        }
        object => object,
    }
}

impl From<lopdf::Object> for Object {
    fn from(object: lopdf::Object) -> Self {
        match object {
            lopdf::Object::Null => Object::Null,
            lopdf::Object::Boolean(value) => Object::Boolean(value),
            lopdf::Object::Integer(value) => Object::Integer(value),
            lopdf::Object::Real(value) => Object::Real(value.into()),
            lopdf::Object::Name(name) => Object::Name(name),
            lopdf::Object::String(text, lopdf::StringFormat::Literal) => {
                Object::String(text, StringFormat::Literal)
            }
            lopdf::Object::String(text, lopdf::StringFormat::Hexadecimal) => {
                Object::String(text, StringFormat::Hexadecimal)
            }
            lopdf::Object::Array(items) => {
                Object::Array(items.into_iter().map(Object::from).collect())
            }
            lopdf::Object::Dictionary(dict) => Object::Dictionary(dict.into()),
            lopdf::Object::Stream(stream) => Object::Stream(stream.into()),
            lopdf::Object::Reference(id) => Object::Reference(id),
        }
    }
}

impl From<lopdf::Dictionary> for Dictionary {
    fn from(dict: lopdf::Dictionary) -> Self {
        let mut own = Dictionary::new();
        for (key, value) in dict {
            own.set(key, value);
        }
        own
    }
}

impl From<lopdf::Stream> for Stream {
    fn from(stream: lopdf::Stream) -> Self {
        Stream {
            dict: stream.dict.into(),
            content: stream.content,
            allows_compression: stream.allows_compression,
            start_position: stream.start_position,
        }
    }
}

impl From<lopdf::Document> for Document {
    fn from(doc: lopdf::Document) -> Self {
        let entries = doc.reference_table.entries.into_iter();
        let entries = entries.filter_map(|(number, entry)| {
            let entry = match entry {
                lopdf::xref::XrefEntry::Normal { offset, generation } => {
                    XrefEntry::Normal { offset, generation }
                }
                lopdf::xref::XrefEntry::Compressed { container, index } => {
                    XrefEntry::Compressed { container, index }
                }
                _ => return None,
            };
            Some((number, entry))
        });
        Document {
            version: doc.version,
            binary_mark: doc.binary_mark,
            trailer: doc.trailer.into(),
            reference_table: Xref {
                entries: entries.collect(),
                ..Xref::default()
            },
            objects: doc
                .objects
                .into_iter()
                .map(|(id, object)| (id, object.into()))
                .collect(),
            max_id: doc.max_id,
            decrypted: doc.encryption_state.is_some(),
        }
    }
}

impl From<&Object> for lopdf::Object {
    fn from(object: &Object) -> Self {
        match object {
            Object::Null => lopdf::Object::Null,
            Object::Boolean(value) => lopdf::Object::Boolean(*value),
            Object::Integer(value) => lopdf::Object::Integer(*value),
            Object::Real(value) => lopdf::Object::Real(*value as f32),
            Object::Name(name) => lopdf::Object::Name(name.clone()),
            Object::String(text, StringFormat::Literal) => {
                lopdf::Object::String(text.clone(), lopdf::StringFormat::Literal)
            }
            Object::String(text, StringFormat::Hexadecimal) => {
                lopdf::Object::String(text.clone(), lopdf::StringFormat::Hexadecimal)
            }
            Object::Array(items) => {
                lopdf::Object::Array(items.iter().map(lopdf::Object::from).collect())
            }
            Object::Dictionary(dict) => lopdf::Object::Dictionary(dict.into()),
            Object::Stream(stream) => lopdf::Object::Stream(stream.into()),
            Object::Reference(id) => lopdf::Object::Reference(*id),
        }
    }
}

impl From<&Dictionary> for lopdf::Dictionary {
    fn from(dict: &Dictionary) -> Self {
        let mut theirs = lopdf::Dictionary::new();
        for (key, value) in dict.iter() {
            theirs.set(key.clone(), value);
        }
        theirs
    }
}

impl From<&Stream> for lopdf::Stream {
    fn from(stream: &Stream) -> Self {
        lopdf::Stream {
            dict: (&stream.dict).into(),
            content: stream.content.clone(),
            allows_compression: stream.allows_compression,
            start_position: stream.start_position,
        }
    }
}

/// What this has and a document that is not read from a file has.
impl From<&Document> for lopdf::Document {
    fn from(doc: &Document) -> Self {
        let mut theirs = lopdf::Document::with_version(doc.version.clone());
        theirs.binary_mark.clone_from(&doc.binary_mark);
        theirs.trailer = (&doc.trailer).into();
        let last = doc.objects.keys().next_back().map_or(0, |id| id.0);
        theirs.max_id = doc.max_id.max(last);
        for (&id, object) in &doc.objects {
            theirs.objects.insert(id, object.into());
        }
        theirs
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
}

fn entries(dict: &Dictionary) -> Vec<(Vec<u8>, Object)> {
    let entries = dict.iter();
    entries.map(|(k, v)| (k.clone(), v.clone())).collect()
}

/// Entries set and removed at random are where the library used before has
/// them, since the output is written in that order.
#[test]
fn dictionaries_keep_their_order_as_before() {
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    let (mut largest, mut shrunk) = (0, 0);
    for round in 0..400 {
        let keys = [4, 20, 40, 300][round % 4];
        let mut ours = Dictionary::new();
        let mut theirs = lopdf::Dictionary::new();
        for step in 0..600i64 {
            let key = format!("K{}", rng.below(keys)).into_bytes();
            // More is set at first, more removed later.
            if rng.below(600) > step as usize / 2 + 100 {
                ours.set(key.clone(), step);
                theirs.set(key.clone(), step);
            } else {
                let removed = theirs.remove(&key).map(Object::from);
                assert_eq!(ours.remove(&key), removed);
            }
            let there = theirs.get(&key).ok().cloned().map(Object::from);
            assert_eq!(ours.get(&key).ok(), there.as_ref());
            assert_eq!(ours.get_mut(&key).ok().cloned(), there);
            assert_eq!(ours.has(&key), there.is_some());
            assert_eq!(
                (ours.len(), ours.is_empty()),
                (theirs.len(), theirs.is_empty())
            );
            largest = largest.max(ours.len());
            shrunk += usize::from(ours.places.is_some() && ours.len() <= FEW);
        }
        assert_eq!(entries(&ours), entries(&theirs.into()));
        for key in entries(&ours).into_iter().map(|(key, _)| key) {
            assert!(ours.has(&key));
        }
    }
    assert!(largest > 100 && shrunk > 1000, "{largest} {shrunk}");
}

#[test]
fn dictionaries_are_equal_in_any_order() {
    for count in [3, FEW, FEW + 1, 50] {
        let numbers = 0..count as i64;
        let with = |numbers: &mut dyn Iterator<Item = i64>| {
            let mut dict = Dictionary::new();
            numbers.for_each(|n| dict.set(n.to_string(), n));
            dict
        };
        let dict = with(&mut numbers.clone());
        let mut other = with(&mut numbers.clone().rev());
        assert_eq!(dict, other);
        other.set("0", 7);
        assert_ne!(dict, other);
        other.remove(b"0");
        assert_ne!(dict, other);
        assert_ne!(other, dict);
        other.set("x", 0);
        assert_ne!(dict, other);
    }
}

#[test]
fn large_dictionaries_take_no_longer_per_entry() {
    let start = std::time::Instant::now();
    let mut dict = Dictionary::new();
    for n in 0..500_000 {
        dict.set(n.to_string(), n);
    }
    let copy = dict.clone();
    assert!(dict == copy);
    for n in 0..500_000 {
        assert_eq!(dict.remove(n.to_string().as_bytes()), Some(n.into()));
    }
    assert!(dict.is_empty());
    assert!(start.elapsed().as_secs() < 10);
}

#[test]
fn references_are_followed_as_before() {
    let mut doc = Document::new();
    // Object n leads to n - 1, and 1 to nothing but itself; then a ring.
    doc.objects.insert((1, 0), 7.into());
    for n in 2..200 {
        doc.objects.insert((n, 0), (n - 1, 0).into());
    }
    doc.objects.insert((200, 0), (201, 0).into());
    doc.objects.insert((201, 0), (200, 0).into());
    doc.objects.insert((202, 0), (300, 0).into());
    let theirs = lopdf::Document::from(&doc);
    let mut found = 0;
    for n in 1..=203 {
        let there = theirs.get_object((n, 0)).ok().cloned().map(Object::from);
        // Fewer in a row than before; such documents are not read at all.
        let is_near = n as usize <= MAX_REFERENCES + 1 || n >= 200;
        let there = there.filter(|_| is_near);
        assert_eq!(doc.get_object((n, 0)).ok(), there.as_ref(), "{n}");
        assert_eq!(doc.get_object_mut((n, 0)).ok().cloned(), there, "{n}");
        found += usize::from(there.is_some());
    }
    assert_eq!(found, MAX_REFERENCES + 1);
}

#[test]
fn long_chains_of_references_are_noticed() {
    let chain = |count: usize, down: bool| {
        let mut doc = Document::new();
        let last = count as u32 + 1;
        for n in 1..last {
            let (from, to) = if down { (n + 1, n) } else { (n, n + 1) };
            doc.objects.insert((from, 0), (to, 0).into());
        }
        doc.objects
            .insert((if down { 1 } else { last }, 0), 7.into());
        doc
    };
    for down in [true, false] {
        assert!(!chain(0, down).has_long_chain());
        let most = chain(MAX_REFERENCES, down);
        assert!(!most.has_long_chain());
        let far = if down { MAX_REFERENCES as u32 + 1 } else { 1 };
        assert!(most.get_object((far, 0)).is_ok());
        assert!(chain(MAX_REFERENCES + 1, down).has_long_chain());
        assert!(chain(100_000, down).has_long_chain());
    }
    // A ring of any size, with a way into it, leads nowhere.
    let mut ring = chain(1000, false);
    ring.objects.insert((1001, 0), (500, 0).into());
    assert!(!ring.has_long_chain());
    assert!(ring.get_object((1, 0)).is_err());
    // So does what is missing at its end, but only a short way is known to.
    let mut gap = chain(MAX_REFERENCES, false);
    gap.objects.remove(&(MAX_REFERENCES as u32 + 1, 0));
    assert!(!gap.has_long_chain());
}

/// The same document for both. Every node of its page tree says what it is.
#[test]
fn pages_are_found_as_before() {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let mut pages = 0;
    for _ in 0..8000 {
        let mut doc = Document::new();
        let count = 2 + rng.below(12);
        let any = |rng: &mut Rng| (1 + rng.below(count + 1) as u32, 0);
        for n in 1..=count as u32 {
            let kind = if n > 1 && rng.below(2) == 0 {
                "Page"
            } else {
                "Pages"
            };
            let mut dict = dictionary! { "Type" => kind };
            if rng.below(6) > 0 {
                let kids = (0..rng.below(5)).map(|_| match rng.below(12) {
                    0 => Object::Null,
                    _ => any(&mut rng).into(),
                });
                dict.set("Kids", kids.collect::<Vec<Object>>());
            } else {
                dict.set("Kids", any(&mut rng));
            }
            let object = match rng.below(12) {
                0 if n > 1 => any(&mut rng).into(),
                1 if n > 1 => Object::Array(vec![any(&mut rng).into()]),
                _ => dict.into(),
            };
            doc.objects.insert((n, 0), object);
        }
        doc.trailer.set("Root", (50, 0));
        doc.objects
            .insert((50, 0), dictionary! { "Pages" => (1, 0) }.into());
        let theirs = lopdf::Document::from(&doc);
        let found = doc.pages().ids;
        assert_eq!(found, theirs.page_iter().collect::<Vec<_>>());
        assert_eq!(doc.has_page(), !found.is_empty());
        pages += found.len();
    }
    assert!(pages > 4000, "{pages}");
}

/// Two pages, 5 and 6, under the nodes 3 and 4 and the root 2.
fn two_pages() -> Document {
    let mut doc = Document::new();
    doc.trailer.set("Root", (1, 0));
    let node = |parent: u32, kids: &[u32]| {
        let kids: Vec<Object> = kids.iter().map(|&kid| (kid, 0).into()).collect();
        dictionary! { "Type" => "Pages", "Parent" => (parent, 0), "Kids" => kids }
    };
    let page = |parent: u32| dictionary! { "Type" => "Page", "Parent" => (parent, 0) };
    doc.add_object(dictionary! { "Pages" => (2, 0) });
    let mut root = node(0, &[3, 4]);
    root.remove(b"Parent");
    doc.add_object(root);
    doc.add_object(node(2, &[5]));
    doc.add_object(node(2, &[6]));
    doc.add_object(page(3));
    doc.add_object(page(4));
    doc
}

fn entry(doc: &mut Document, number: u32) -> &mut Dictionary {
    match doc.objects.get_mut(&(number, 0)) {
        Some(Object::Dictionary(dict)) => dict,
        other => panic!("{other:?}"),
    }
}

#[test]
fn pages_need_not_say_what_they_are() {
    let whole = [(5, 0), (6, 0)];
    type Change = fn(&mut Document);
    let cases: [(Change, &[ObjectId], bool); 18] = [
        (|_| {}, &whole, true),
        (|doc| _ = entry(doc, 5).remove(b"Type"), &whole, true),
        (|doc| entry(doc, 5).set("Type", "Pgae"), &whole, true),
        (|doc| _ = entry(doc, 3).remove(b"Type"), &whole, true),
        // Kids that are nothing.
        (
            |doc| entry(doc, 3).set("Kids", vec![Object::Null, (99, 0).into(), (5, 0).into()]),
            &whole,
            true,
        ),
        (
            |doc| {
                doc.objects.insert((7, 0), vec![(5, 0).into()].into());
                entry(doc, 3).set("Kids", (7, 0));
            },
            &whole,
            true,
        ),
        // Kids that readers may find, and we do not.
        (|doc| entry(doc, 3).set("Kids", 7), &whole[1..], false),
        (
            |doc| entry(doc, 3).set("Kids", vec![dictionary! { "Type" => "Page" }.into()]),
            &whole[1..],
            false,
        ),
        (
            |doc| {
                let pages = doc.objects[&(2, 0)].clone();
                entry(doc, 1).set("Pages", pages);
            },
            &[],
            false,
        ),
        // What they inherit is not the same on the way up.
        (|doc| entry(doc, 5).set("Parent", (4, 0)), &whole, false),
        (|doc| _ = entry(doc, 5).remove(b"Parent"), &whole, false),
        (|doc| entry(doc, 3).set("Parent", (4, 0)), &whole, false),
        // If it inherits any.
        (
            |doc| {
                entry(doc, 5).set("Parent", (4, 0));
                entry(doc, 5).set("Resources", Dictionary::new());
            },
            &whole,
            true,
        ),
        (
            |doc| {
                entry(doc, 3).set("Parent", (4, 0));
                entry(doc, 3).set("Resources", Dictionary::new());
            },
            &whole,
            true,
        ),
        (|doc| _ = entry(doc, 2).remove(b"Kids"), &[], false),
        // More of them than there are objects.
        (
            |doc| entry(doc, 4).set("Kids", vec![(6, 0).into(); 5]),
            &[(5, 0), (6, 0), (6, 0), (6, 0)],
            false,
        ),
        // One in itself.
        (
            |doc| entry(doc, 3).set("Kids", vec![(3, 0).into()]),
            &[],
            false,
        ),
        (|doc| _ = doc.trailer.remove(b"Root"), &[], false),
    ];
    for (case, (change, ids, is_sure)) in cases.into_iter().enumerate() {
        let mut doc = two_pages();
        change(&mut doc);
        let pages = doc.pages();
        assert_eq!((&pages.ids[..], pages.is_sure), (ids, is_sure), "{case}");
    }
}

#[test]
fn a_document_has_a_page_only_if_one_says_so() {
    let mut doc = two_pages();
    assert!(doc.has_page());
    entry(&mut doc, 5).remove(b"Type");
    assert!(doc.has_page());
    entry(&mut doc, 6).remove(b"Type");
    assert!(!doc.has_page() && doc.pages().ids.len() == 2);
}

#[test]
fn resources_are_those_of_a_page_and_the_nodes_above() {
    let named = |name: &str| dictionary! { name => 1 };
    let names = |doc: &Document| -> Vec<String> {
        let found = doc.page_resources((5, 0), || Some(())).unwrap().into_iter();
        found
            .flat_map(|dict| dict.iter().map(|(name, _)| name.escape_ascii().to_string()))
            .collect()
    };
    let mut doc = two_pages();
    assert!(names(&doc).is_empty());
    let own = doc.add_object(named("own"));
    let hop = doc.add_object(own);
    // Direct, and through references.
    entry(&mut doc, 2).set("Resources", named("root"));
    assert_eq!(names(&doc), ["root"]);
    entry(&mut doc, 5).set("Resources", hop);
    entry(&mut doc, 4).set("Resources", named("other"));
    assert_eq!(names(&doc), ["own", "root"]);
    entry(&mut doc, 3).set("Resources", named("node"));
    assert_eq!(names(&doc), ["own", "node", "root"]);
    // Ways up that lead nowhere, or round.
    entry(&mut doc, 2).set("Parent", (99, 0));
    assert_eq!(names(&doc), ["own", "node", "root"]);
    entry(&mut doc, 2).set("Parent", (3, 0));
    assert_eq!(names(&doc), ["own", "node", "root"]);
}

/// The image is small on page 6. Page 5 draws it large.
#[test]
fn images_are_measured_on_pages_of_any_kind() {
    let mut doc = two_pages();
    let image = dictionary! { "Subtype" => "Image", "Width" => 100, "Height" => 100 };
    let image = doc.add_object(Stream::new(image, Vec::new()));
    let resources = dictionary! { "XObject" => dictionary! { "I" => image } };
    for (page, content) in [
        (5, "720 0 0 720 0 0 cm /I Do"),
        (6, "72 0 0 72 0 0 cm /I Do"),
    ] {
        let content = doc.add_object(Stream::new(Dictionary::new(), content.into()));
        entry(&mut doc, page).set("Contents", content);
    }
    entry(&mut doc, 6).set("Resources", resources.clone());
    let width = |doc: &Document| {
        let extent = crate::images::collect_images(doc)[0].extent;
        extent.map(|extent| extent.w_inch.round())
    };
    assert_eq!(width(&doc), Some(1.0));
    entry(&mut doc, 2).set("Resources", resources);
    assert_eq!(width(&doc), Some(10.0));
    entry(&mut doc, 5).remove(b"Type");
    assert_eq!(width(&doc), Some(10.0));
    entry(&mut doc, 5).remove(b"Parent");
    assert_eq!(width(&doc), None);
}

#[test]
fn fonts_are_only_subset_if_all_pages_are_found() {
    let mut doc = two_pages();
    assert!(crate::subset::collect_font_usage(&doc).is_some());
    entry(&mut doc, 5).remove(b"Parent");
    assert!(crate::subset::collect_font_usage(&doc).is_none());
}

#[test]
fn deep_page_trees_end() {
    for levels in [100, 256, 257, 300] {
        let mut doc = Document::new();
        doc.trailer.set("Root", (1, 0));
        doc.add_object(dictionary! { "Pages" => (2, 0) });
        for n in 2..2 + levels {
            let kids = vec![Object::Reference((n + 1, 0))];
            doc.add_object(dictionary! { "Kids" => kids, "Parent" => (n - 1, 0) });
        }
        doc.add_object(dictionary! { "Type" => "Page", "Parent" => (1 + levels, 0) });
        let pages = doc.pages();
        let is_whole = levels as usize <= MAX_LEVELS + 1;
        assert_eq!(
            (pages.ids.len(), pages.is_sure),
            (usize::from(is_whole), is_whole)
        );
    }
    // This one used up the stack.
    let mut doc = Document::new();
    for n in 1..300_000 {
        doc.add_object(dictionary! { "Parent" => (n + 1, 0), "Resources" => (n, 0) });
    }
    doc.add_object(Dictionary::new());
    let all = doc.page_resources((1, 0), || Some(())).unwrap();
    assert_eq!(all.len(), 299_999);
    let mut steps = 0..1000;
    let cut = doc.page_resources((1, 0), || steps.next().map(|_| ()));
    assert!(cut.is_none());
}

/// An error of the library used before as it is worded now, not to send
/// anyone there.
pub(crate) fn reworded(error: impl fmt::Display) -> String {
    let text = error.to_string();
    if text.starts_with("missing feature of lopdf: decompression algorithms;") {
        return crate::filters::Error::Unknown.to_string();
    }
    text
}

#[test]
fn names_are_written_in_place_of_references() {
    let mut doc = Document::with_version("1.7");
    let name = doc.add_object(Object::Name(b"Form".to_vec()));
    let long = doc.add_object(Object::Name(vec![b'a'; 41]));
    let number = doc.add_object(Object::Integer(1));
    let detour = doc.add_object(Object::Reference(name));
    let refer = Object::Reference;
    let dict = |form: Object, one: Object| {
        dictionary! {
            "Subtype" => form.clone(),
            "In" => vec![form.clone(), dictionary! { "A" => form, "Flags" => one.clone() }.into()],
            "PatternType" => one,
            "Count" => refer(number),
            "Long" => refer(long),
            // Readers may not follow this.
            "Detour" => refer(detour),
        }
    };
    let before = dict(refer(name), refer(number));
    let after = dict(Object::Name(b"Form".to_vec()), Object::Integer(1));
    let plain = doc.add_object(before.clone());
    let stream = doc.add_object(Stream::new(before, Vec::new()));
    doc.inline_names();
    assert_eq!(doc.objects[&plain], Object::Dictionary(after.clone()));
    let after = Stream::new(after, Vec::new());
    assert_eq!(doc.objects[&stream].as_stream().unwrap().dict, after.dict);
    assert_eq!(doc.objects[&detour], refer(name));
}
