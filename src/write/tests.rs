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

/// `doc` as it is written, which reads as what was written before does.
fn same(doc: &Document) -> Vec<u8> {
    let ours = write(doc).unwrap();
    let theirs = before(doc);
    let readers: [fn(&[u8]) -> Option<Document>; 2] = [
        |bytes| crate::load::load(bytes).ok().map(|loaded| loaded.doc),
        |bytes| Document::load_mem(bytes).ok(),
    ];
    for read in readers {
        let (Some(mut a), Some(mut b)) = (read(&ours), read(&theirs)) else {
            let read = (read(&ours).is_some(), read(&theirs).is_some());
            assert_eq!(read, (false, false), "{}", String::from_utf8_lossy(&ours));
            continue;
        };
        for read in [&mut a, &mut b] {
            // Those of the file itself.
            read.objects.retain(|id, _| id.0 <= doc.max_id);
            for key in [
                "Type",
                "Size",
                "W",
                "Index",
                "Length",
                "Filter",
                "DecodeParms",
            ] {
                read.trailer.remove(key.as_bytes());
            }
        }
        assert_eq!((&a.version, &a.binary_mark), (&b.version, &b.binary_mark));
        assert_eq!(a.trailer, b.trailer);
        assert!(a.objects == b.objects, "{}", String::from_utf8_lossy(&ours));
    }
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
fn random_documents_read_as_before() {
    let cases = std::env::var("PDFDIET_CASES").map_or(3000, |n| n.parse().unwrap());
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    for _ in 0..cases {
        same(&rng.document());
    }
}

#[test]
fn objects_are_spelled_as_before() {
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    for _ in 0..2000 {
        let mut theirs = lopdf::ObjectStream::builder().build();
        let objects: Vec<Object> = (0..rng.below(100)).map(|_| rng.object(0)).collect();
        for (number, object) in objects.iter().enumerate() {
            theirs
                .add_object((number as u32, 0), object.clone())
                .unwrap();
        }
        let numbered: Vec<_> = (0..).zip(&objects).collect();
        let ours = object_stream(&numbered);
        let ours = crate::limits::inflate(&ours, 1 << 24).unwrap();
        assert!(ours == theirs.build_stream_content().unwrap());
    }
}

fn count(out: &[u8], text: &[u8]) -> usize {
    out.windows(text.len()).filter(|w| *w == text).count()
}

#[test]
fn object_streams_are_full() {
    for (objects, streams) in [(0, 0), (1, 1), (256, 1), (257, 2), (512, 2)] {
        let mut doc = Document::with_version("1.4");
        for i in 0..objects {
            doc.add_object(i64::from(i));
        }
        let out = same(&doc);
        assert!(out.starts_with(b"%PDF-1.5\n"));
        assert_eq!(count(&out, b"/Type/ObjStm"), streams, "{objects}");
    }
}

#[test]
fn fields_are_as_wide_as_they_need_to_be() {
    // The widths and where the cross-reference stream is, with one stream of
    // `len` bytes.
    let written = |len: usize, generation: u16| {
        let mut doc = Document::with_version("1.7");
        doc.max_id = 1;
        let stream = Stream::new(Dictionary::new(), vec![b'x'; len]);
        doc.objects.insert((1, generation), stream.into());
        let out = String::from_utf8_lossy(&same(&doc)).into_owned();
        let after = |key: &str| &out[out.rfind(key).unwrap() + key.len()..];
        let start: usize = after("startxref\n")
            .lines()
            .next()
            .unwrap()
            .parse()
            .unwrap();
        (after("/W[")[..5].to_string(), start)
    };
    let mut seen = std::collections::BTreeSet::new();
    for len in (100..300).chain(65_400..65_600) {
        let (widths, start) = written(len, 0);
        let second = if start > 0xffff {
            3
        } else if start > 0xff {
            2
        } else {
            1
        };
        assert_eq!(widths, format!("1 {second} 1"), "{start}");
        seen.insert(start);
    }
    for edge in [0xff, 0x100, 0xffff, 0x1_0000] {
        assert!(seen.contains(&edge), "{edge}");
    }
    assert_eq!(written(0, 255).0, "1 1 1");
    assert_eq!(written(0, 256).0, "1 1 2");
}

#[test]
fn cross_references_are_compressed_if_that_is_smaller() {
    let mut doc = Document::with_version("1.7");
    let mut before = usize::MAX;
    for objects in 0..200 {
        let out = same(&doc);
        let is_deflated = count(&out, b"/Predictor 12") == 1;
        if !(5..=50).contains(&objects) {
            assert_eq!(is_deflated, objects > 50, "{objects}");
        }
        // No jump where it changes.
        assert!(before == usize::MAX || out.len() < before + 70, "{objects}");
        before = out.len();
        doc.add_object(Stream::new(Dictionary::new(), Vec::new()));
    }
}

/// The trailer may come from a cross-reference stream.
#[test]
fn entries_of_the_stream_read_do_not_stay() {
    for objects in [1, 1000] {
        let mut doc = Document::with_version("1.7");
        for i in 0..objects {
            doc.add_object(i64::from(i));
            doc.add_object(Stream::new(Dictionary::new(), Vec::new()));
        }
        doc.trailer.set("Filter", "ASCIIHexDecode");
        let mut parms = Dictionary::new();
        parms.set("Predictor", 2);
        doc.trailer.set("DecodeParms", parms);
        let out = same(&doc);
        assert_eq!(count(&out, b"ASCIIHex") + count(&out, b"/Predictor 2"), 0);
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
fn real_documents_read_as_before() {
    let list = std::env::var("PDFDIET_PDF_LIST").expect("PDFDIET_PDF_LIST");
    let mut written = 0;
    for path in std::fs::read_to_string(list).unwrap().lines() {
        let Ok(input) = std::fs::read(path) else {
            continue;
        };
        if let Ok(loaded) = crate::load::load(&input) {
            println!("{path}");
            let ours = same(&loaded.doc).len();
            assert!(ours <= before(&loaded.doc).len());
            written += 1;
        }
    }
    println!("{written} written");
}
