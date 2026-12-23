use super::*;

/// How documents were written up to version 0.6.0.
fn before(doc: &Document) -> Vec<u8> {
    let mut out = Vec::new();
    let options = lopdf::SaveOptions {
        use_object_streams: true,
        use_xref_streams: true,
        linearize: false,
        object_stream_config: Default::default(),
    };
    doc.clone().save_with_options(&mut out, options).unwrap();
    out
}

/// `doc` as it is written, which is as it was before.
fn same(doc: &Document) -> Vec<u8> {
    let ours = write(doc).unwrap();
    let theirs = before(doc);
    assert!(
        ours == theirs,
        "{}\n--- before:\n{}",
        String::from_utf8_lossy(&ours),
        String::from_utf8_lossy(&theirs)
    );
    ours
}

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }

    /// Mostly bytes that need care.
    fn bytes(&mut self) -> Vec<u8> {
        let special = b"()()()\\\r\n\t #/<>[]{}%\0\x0c\x7f\x80\xff!~az09";
        let len = self.below(12);
        (0..len)
            .map(|_| special[self.below(special.len())])
            .collect()
    }

    fn dictionary(&mut self, depth: usize) -> Dictionary {
        let mut dict = Dictionary::new();
        for _ in 0..self.below(5) {
            dict.set(self.bytes(), self.object(depth + 1));
        }
        if self.below(4) == 0 {
            let types = ["ObjStm", "XRef", "Catalog", "Page", "Linearized"];
            dict.set("Type", types[self.below(types.len())]);
        }
        dict
    }

    fn object(&mut self, depth: usize) -> Object {
        let integers = [0, 1, -1, 42, i64::MAX, i64::MIN];
        let reals = [
            0.0,
            -0.0,
            0.5,
            -1.25,
            1.0,
            1e-9,
            3.4e38,
            0.1,
            f32::MIN_POSITIVE,
        ];
        match self.below(if depth < 4 { 11 } else { 8 }) {
            0 => Object::Null,
            1 => Object::Boolean(self.below(2) == 0),
            2 => Object::Integer(integers[self.below(integers.len())]),
            3 => Object::Real(reals[self.below(reals.len())]),
            4 => Object::Name(self.bytes()),
            5 => Object::String(self.bytes(), StringFormat::Literal),
            6 => Object::String(self.bytes(), StringFormat::Hexadecimal),
            7 => Object::Reference((self.below(500) as u32, self.below(3) as u16)),
            8 => {
                let len = self.below(6);
                Object::Array((0..len).map(|_| self.object(depth + 1)).collect())
            }
            _ => Object::Dictionary(self.dictionary(depth)),
        }
    }

    fn document(&mut self) -> Document {
        let versions = ["1.0", "1.4", "1.5", "1.7", "2.0", "", "x"];
        let mut doc = Document::with_version(versions[self.below(versions.len())]);
        if self.below(3) == 0 {
            doc.binary_mark = vec![0x80; self.below(6)];
        }
        let count = [0, 3, 40, 250][self.below(4)];
        let spread = [1, 1, 3][self.below(3)];
        for _ in 0..count {
            let number = self.below(count * spread + 1) as u32;
            let generation = [0, 0, 0, 0, 0, 0, 0, 1, 65535][self.below(9)];
            let object = if self.below(4) == 0 {
                Object::Stream(Stream::new(self.dictionary(1), self.bytes()))
            } else {
                self.object(0)
            };
            doc.objects.insert((number, generation), object);
        }
        let last = doc.objects.keys().next_back().map_or(0, |id| id.0);
        doc.max_id = last + self.below(3) as u32;
        doc.trailer = self.dictionary(1);
        for key in ["Filter", "Length", "Size", "W", "Index", "Type"] {
            if self.below(3) == 0 {
                doc.trailer.set(key, self.object(3));
            }
        }
        if self.below(4) == 0 {
            let id = (self.below(count + 1) as u32, 0);
            doc.trailer.set("Encrypt", id);
        }
        if self.below(4) == 0 {
            let mut dict = Dictionary::new();
            dict.set("Linearized", 1);
            doc.objects.insert(
                (last + 1, 0),
                if self.below(2) == 0 {
                    Object::Dictionary(dict)
                } else {
                    Object::Null
                },
            );
            doc.max_id += 1;
        }
        doc
    }
}

#[test]
fn random_documents_are_written_as_before() {
    let cases = std::env::var("PDFDIET_CASES").map_or(3000, |n| n.parse().unwrap());
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    for _ in 0..cases {
        same(&rng.document());
    }
}

#[test]
fn object_streams_hold_a_hundred() {
    for (count, streams) in [(0, 0), (1, 1), (100, 1), (101, 2), (200, 2)] {
        let mut doc = Document::with_version("1.4");
        for i in 0..count {
            doc.add_object(i64::from(i));
        }
        let out = same(&doc);
        assert!(out.starts_with(b"%PDF-1.5\n"));
        let found = out.windows(12).filter(|w| *w == b"/Type/ObjStm").count();
        assert_eq!(found, streams, "{count}");
    }
}

#[test]
fn what_is_written_reads_back() {
    let mut doc = Document::with_version("1.7");
    let text = b"a)b(c\\(d)\r\n((".to_vec();
    let string = doc.add_object(Object::String(text.clone(), StringFormat::Literal));
    let stream = doc.add_object(Stream::new(Dictionary::new(), b"data".to_vec()));
    doc.trailer.set("Root", string);
    let read = crate::load::load(&same(&doc)).unwrap().doc;
    assert_eq!(read.get_object(string).unwrap().as_str().unwrap(), text);
    let stream = read.get_object(stream).unwrap().as_stream().unwrap();
    assert_eq!(stream.content, b"data");
}

/// The strings and the catalogs would have taken minutes before.
#[test]
fn time_grows_with_the_size_only() {
    let start = std::time::Instant::now();
    let mut doc = Document::with_version("1.7");
    let mut catalog = Dictionary::new();
    catalog.set("Type", "Catalog");
    for _ in 0..200_000 {
        doc.add_object(catalog.clone());
    }
    for text in [b"(".repeat(4 << 20), b")".repeat(4 << 20)] {
        doc.add_object(Object::String(text, StringFormat::Literal));
    }
    doc.max_id = u32::MAX - 5000;
    assert!(write(&doc).is_ok());
    assert!(start.elapsed().as_secs() < 5);
}

#[test]
fn numbers_and_offsets_do_not_wrap() {
    let mut doc = Document::with_version("1.7");
    doc.objects.insert((1, 0), Object::Null);
    for (last, fits) in [
        (u32::MAX, false),
        (u32::MAX - 1, false),
        (u32::MAX - 2, true),
    ] {
        doc.max_id = last;
        assert_eq!(write(&doc).is_ok(), fits, "{last}");
    }
    assert_eq!(offset(u32::MAX as usize), Ok(u32::MAX));
    #[cfg(target_pointer_width = "64")]
    assert_eq!(offset(1 << 32), Err(TooLarge));
}

/// Set PDFDIET_PDF_LIST to a file with a path on each line.
#[test]
#[ignore = "needs PDFs"]
fn real_documents_are_written_as_before() {
    let list = std::env::var("PDFDIET_PDF_LIST").expect("PDFDIET_PDF_LIST");
    let mut written = 0;
    for path in std::fs::read_to_string(list).unwrap().lines() {
        let Ok(input) = std::fs::read(path) else {
            continue;
        };
        if let Ok(loaded) = crate::load::load(&input) {
            assert!(write(&loaded.doc).unwrap() == before(&loaded.doc), "{path}");
            written += 1;
        }
    }
    println!("{written} written");
}
