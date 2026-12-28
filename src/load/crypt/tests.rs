use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::Arc;

use lopdf::encryption::crypt_filters::*;
use lopdf::{EncryptionState, EncryptionVersion, Permissions};

use crate::load::objects::tests::{Pdf, difference, load, load_spending};
use crate::model::{Dictionary, Document, Object, dictionary};

/// Whether `doc` is encrypted still, and has the dictionary that says how.
fn is_closed(doc: &Document) -> bool {
    let id = doc.trailer.get(b"Encrypt").and_then(Object::as_reference);
    !doc.decrypted && id.is_ok_and(|id| doc.get_dictionary(id).is_ok())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// `object` in PDF syntax, for the kinds an encryption dictionary has.
fn syntax(object: &Object) -> String {
    match object {
        Object::Boolean(value) => value.to_string(),
        Object::Integer(value) => value.to_string(),
        Object::Name(name) => format!("/{}", String::from_utf8_lossy(name)),
        Object::String(text, _) => format!("<{}>", hex(text)),
        Object::Dictionary(dict) => {
            let entries: Vec<String> = dict
                .iter()
                .map(|(key, value)| format!("/{} {}", String::from_utf8_lossy(key), syntax(value)))
                .collect();
            format!("<< {} >>", entries.join(" "))
        }
        _ => unreachable!(),
    }
}

/// A way to encrypt a document, done by the library whose reading was
/// replaced, so that nothing here checks itself.
#[derive(Clone, Debug)]
pub(in crate::load) struct Scheme {
    dictionary: Dictionary,
    file_key: Vec<u8>,
    strings: Arc<dyn CryptFilter>,
    streams: Arc<dyn CryptFilter>,
}

impl Scheme {
    /// The first part of the document's `/ID`, in hexadecimal.
    pub(in crate::load) const ID: &str = "0123456789";

    fn new(version: EncryptionVersion) -> Self {
        let state = EncryptionState::try_from(version).unwrap();
        Scheme {
            dictionary: state.encode().unwrap().into(),
            file_key: state.file_encryption_key().to_vec(),
            strings: state.get_string_filter(),
            streams: state.get_stream_filter(),
        }
    }

    /// A document with the identifier that keys depend on.
    fn document() -> lopdf::Document {
        let mut document = lopdf::Document::new();
        let id = lopdf::Object::string_literal(vec![0x01, 0x23, 0x45, 0x67, 0x89]);
        document.trailer.set("ID", vec![id.clone(), id]);
        document
    }

    pub(in crate::load) fn rc4(bits: usize) -> Self {
        Self::rc4_with(bits, "owner", "")
    }

    fn rc4_with(bits: usize, owner_password: &str, user_password: &str) -> Self {
        let document = &Self::document();
        let permissions = Permissions::PRINTABLE;
        Self::new(match bits {
            40 => EncryptionVersion::V1 {
                document,
                owner_password,
                user_password,
                permissions,
            },
            key_length => EncryptionVersion::V2 {
                document,
                owner_password,
                user_password,
                key_length,
                permissions,
            },
        })
    }

    /// Revision 4, 5 or 6 with `filter` for strings and streams.
    pub(in crate::load) fn filtered(
        revision: u8,
        filter: Arc<dyn CryptFilter>,
        encrypt_metadata: bool,
        owner_password: &str,
        user_password: &str,
    ) -> Self {
        let document = &Self::document();
        let crypt_filters = BTreeMap::from([(b"StdCF".to_vec(), filter)]);
        let (stream_filter, string_filter) = (b"StdCF".to_vec(), b"StdCF".to_vec());
        let permissions = Permissions::PRINTABLE;
        let file_encryption_key = &std::array::from_fn::<u8, 32, _>(|i| i as u8 * 7);
        Self::new(match revision {
            4 => EncryptionVersion::V4 {
                document,
                encrypt_metadata,
                crypt_filters,
                stream_filter,
                string_filter,
                owner_password,
                user_password,
                permissions,
            },
            #[allow(deprecated)]
            5 => EncryptionVersion::R5 {
                encrypt_metadata,
                crypt_filters,
                file_encryption_key,
                stream_filter,
                string_filter,
                owner_password,
                user_password,
                permissions,
            },
            _ => EncryptionVersion::V5 {
                encrypt_metadata,
                crypt_filters,
                file_encryption_key,
                stream_filter,
                string_filter,
                owner_password,
                user_password,
                permissions,
            },
        })
    }

    /// Every kind, each opening with the empty user password.
    fn all() -> Vec<Self> {
        let mut all: Vec<Self> = [40, 48, 64, 128].map(Self::rc4).into();
        for metadata in [true, false] {
            all.extend([
                Self::filtered(4, Arc::new(Rc4CryptFilter), metadata, "owner", ""),
                Self::filtered(4, Arc::new(Aes128CryptFilter), metadata, "owner", ""),
                Self::filtered(5, Arc::new(Aes256CryptFilter), metadata, "owner", ""),
                Self::filtered(6, Arc::new(Aes256CryptFilter), metadata, "owner", ""),
                Self::filtered(6, Arc::new(Aes128CryptFilter), metadata, "owner", ""),
            ]);
        }
        all
    }

    pub(in crate::load) fn dictionary(&self) -> String {
        syntax(&Object::Dictionary(self.dictionary.clone()))
    }

    fn encrypt(&self, filter: &dyn CryptFilter, n: u32, data: &[u8]) -> Vec<u8> {
        let key = filter.compute_key(&self.file_key, (n, 0)).unwrap();
        filter.encrypt(&key, data).unwrap()
    }

    pub(in crate::load) fn stream_data(&self, n: u32, data: &[u8]) -> Vec<u8> {
        self.encrypt(&*self.streams, n, data)
    }

    fn encrypts_metadata(&self) -> bool {
        !matches!(
            self.dictionary.get(b"EncryptMetadata"),
            Ok(Object::Boolean(false))
        )
    }
}

const ENCRYPT: u32 = 30;

/// Objects written alike with and without encryption.
struct Writer {
    pdf: Pdf,
    scheme: Option<Scheme>,
}

impl Writer {
    fn new(scheme: Option<&Scheme>) -> Self {
        let mut pdf = Pdf::new();
        if let Some(scheme) = scheme {
            pdf.encrypt(ENCRYPT, scheme.clone());
            // Streams are encrypted here, where their length is written.
            pdf.scheme = None;
        }
        Writer {
            pdf,
            scheme: scheme.cloned(),
        }
    }

    /// A string in object `n`.
    fn text(&self, n: u32, text: &[u8]) -> String {
        match &self.scheme {
            Some(scheme) => format!("<{}>", hex(&scheme.encrypt(&*scheme.strings, n, text))),
            None => format!("<{}>", hex(text)),
        }
    }

    /// A stream; `length` replaces its number of bytes.
    fn stream(&mut self, n: u32, dict: &str, data: &[u8], length: Option<&str>) -> usize {
        let data = match &self.scheme {
            Some(scheme) => scheme.stream_data(n, data),
            None => data.to_vec(),
        };
        self.plain_stream(n, dict, &data, length)
    }

    fn plain_stream(&mut self, n: u32, dict: &str, data: &[u8], length: Option<&str>) -> usize {
        let length = length.map_or(data.len().to_string(), str::to_string);
        self.pdf
            .stream(n, &format!("{dict} /Length {length}"), data);
        data.len()
    }
}

/// The objects of `encrypted` are those of `plain`, but for its
/// cross-reference stream and the lengths of streams, which are written
/// into them as they are decrypted.
#[track_caller]
fn same_objects(encrypted: &[u8], plain: &[u8]) {
    let (encrypted, plain) = (load(encrypted).unwrap(), load(plain).unwrap());
    assert!(encrypted.decrypted);
    assert!(encrypted.trailer.get(b"Encrypt").is_err());
    assert!(!encrypted.objects.contains_key(&(ENCRYPT, 0)));
    let kept = |doc: &Document| -> BTreeMap<_, _> {
        doc.objects
            .iter()
            .filter(|(_, object)| !matches!(object, Object::Stream(stream) if stream.dict.has_type(b"XRef")))
            .map(|(&id, object)| {
                let mut object = object.clone();
                if let Object::Stream(stream) = &mut object {
                    let content = std::mem::take(&mut stream.content);
                    stream.set_content(content);
                    // Taken out as it is decrypted.
                    let lookup = |id| Some(doc.objects.get(&id).unwrap_or(&Object::Null));
                    super::remove_crypt_filter(&mut stream.dict, &lookup, &Cell::new(1000));
                }
                (id, object)
            })
            .collect()
    };
    let (encrypted, plain) = (kept(&encrypted), kept(&plain));
    assert!(!plain.is_empty());
    assert_eq!(encrypted, plain);
}

/// A document with strings and streams of many lengths, an object stream,
/// a length inside it, and metadata.
fn document(scheme: Option<&Scheme>) -> Vec<u8> {
    let mut w = Writer::new(scheme);
    let texts: Vec<String> = (0..40).map(|len| w.text(1, &vec![b'x'; len])).collect();
    let nested = format!(
        "<< /Type /Catalog /T [{}] /D << /S {} >> /N 5 /R 2 0 R >>",
        texts.join(" "),
        w.text(1, b"deep")
    );
    w.pdf.object(1, nested.as_bytes());
    let single = w.text(2, b"a string alone");
    w.pdf.object(2, single.as_bytes());
    for (n, len) in [(3, 0), (4, 1), (5, 15), (6, 16), (7, 1000)] {
        let data: Vec<u8> = (0..len).map(|i| i as u8).collect();
        w.stream(n, "/Kind /Data", &data, None);
    }
    let length = w.stream(8, "", b"its length is in an object stream", Some("20 0 R"));
    let mut index = String::new();
    let mut members = String::new();
    for (n, member) in [
        (20, length.to_string()),
        (21, "(not encrypted on its own)".to_string()),
        (22, "<< /A [(x) <00>] >>".to_string()),
    ] {
        index += &format!("{n} {} ", members.len());
        members += &(member + " ");
        w.pdf.entries.insert(n, (2, 9, n as u16 - 20));
    }
    let first = index.len();
    w.stream(
        9,
        &format!("/Type /ObjStm /N 3 /First {first}"),
        (index + &members).as_bytes(),
        None,
    );
    let metadata = b"<x:xmpmeta/>";
    if scheme.is_some_and(|scheme| !scheme.encrypts_metadata()) {
        w.plain_stream(10, "/Type /Metadata", metadata, None);
    } else {
        w.stream(10, "/Type /Metadata", metadata, None);
    }
    w.pdf.finish()
}

#[test]
fn every_scheme_decrypts() {
    for scheme in Scheme::all() {
        let encrypted = document(Some(&scheme));
        assert_eq!(difference(&encrypted), None, "{scheme:?}");
        // The member that is a length differs, being that of the encrypted
        // data: compare with a document that has the same.
        let mut plain = load(&document(None)).unwrap();
        let ours = load(&encrypted).unwrap();
        plain
            .objects
            .insert((20, 0), ours.objects[&(20, 0)].clone());
        let texts = |doc: &Document| {
            (1..=22)
                .filter_map(|n| doc.objects.get(&(n, 0)).cloned())
                .map(|object| match object {
                    Object::Stream(stream) if stream.dict.has_type(b"ObjStm") => Object::Null,
                    Object::Stream(stream) => Object::string_literal(stream.content),
                    object => object,
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(texts(&ours).len(), 13);
        assert_eq!(texts(&ours), texts(&plain), "{scheme:?}");
    }
}

#[test]
fn documents_that_need_a_password_stay_closed() {
    let aes128 = || Arc::new(Aes128CryptFilter);
    let aes256 = || Arc::new(Aes256CryptFilter);
    for scheme in [
        Scheme::rc4_with(40, "owner", "user"),
        Scheme::rc4_with(128, "owner", "user"),
        Scheme::filtered(4, aes128(), true, "owner", "user"),
        Scheme::filtered(5, aes256(), true, "owner", "user"),
        Scheme::filtered(6, aes256(), true, "owner", "user"),
    ] {
        let pdf = document(Some(&scheme));
        assert_eq!(difference(&pdf), None, "{scheme:?}");
        let doc = load(&pdf).unwrap();
        assert!(is_closed(&doc));
        assert_eq!(doc.objects.len(), 1);
    }
}

#[test]
fn an_empty_owner_password_opens() {
    // Revisions 2 to 4 used to take the key of an empty user password.
    let aes256 = || Arc::new(Aes256CryptFilter);
    for scheme in [
        Scheme::rc4_with(40, "", "user"),
        Scheme::rc4_with(128, "", "user"),
        Scheme::filtered(4, Arc::new(Aes128CryptFilter), true, "", "user"),
        Scheme::filtered(5, aes256(), true, "", "user"),
        Scheme::filtered(6, aes256(), true, "", "user"),
    ] {
        let write = |scheme: Option<&Scheme>| {
            let mut w = Writer::new(scheme);
            w.stream(1, "", b"some data", None);
            let text = w.text(2, b"text");
            w.pdf.object(2, text.as_bytes());
            w.pdf.finish()
        };
        same_objects(&write(Some(&scheme)), &write(None));
    }
}

/// Encryption dictionaries with one entry missing or replaced.
#[test]
fn broken_dictionaries_read_as_before() {
    let long = |len: usize| Object::string_literal(vec![0; len]);
    let mut values = vec![
        None,
        Some(Object::Boolean(false)),
        Some("Other".into()),
        Some("Standard".into()),
        Some(long(16)),
        Some(long(32)),
        Some(long(48)),
    ];
    values.extend([-1, 0, 1, 2, 3, 4, 5, 6, 7, 40, 44, 128, 136, 256].map(|n| Some(n.into())));
    let (mut opened, mut closed, mut failed) = (0, 0, 0);
    for scheme in Scheme::all() {
        let has_filters = scheme.dictionary.get(b"CF").is_ok();
        for key in [
            "Filter",
            "V",
            "R",
            "Length",
            "EncryptMetadata",
            "O",
            "U",
            "P",
            "OE",
            "UE",
            "Perms",
        ] {
            for value in &values {
                if key == "V" && !has_filters && matches!(value, Some(Object::Integer(4 | 5))) {
                    // Without /StmF, which is not read as before.
                    continue;
                }
                let mut scheme = scheme.clone();
                match value {
                    Some(value) => scheme.dictionary.set(key, value.clone()),
                    None => drop(scheme.dictionary.remove(key.as_bytes())),
                }
                if matches!(scheme.dictionary.get(b"V"), Ok(Object::Integer(1 | 2)))
                    && !scheme.encrypts_metadata()
                {
                    // /EncryptMetadata used to count before version 4 too.
                    continue;
                }
                let pdf = document(Some(&scheme));
                if let Some(why) = difference(&pdf) {
                    // Strings left encrypted: all of them now, where the
                    // first used to keep the rest from being tried.
                    panic!("{key} {value:?}: {why}\n{scheme:?}");
                }
                match load(&pdf) {
                    Ok(doc) if doc.decrypted => opened += 1,
                    Ok(_) => closed += 1,
                    Err(_) => failed += 1,
                }
            }
        }
        // Padded /O and /U.
        if scheme.dictionary.get(b"OE").is_ok() {
            let mut scheme = scheme.clone();
            for key in [b"O", b"U"] {
                let mut value = scheme
                    .dictionary
                    .get(key)
                    .unwrap()
                    .as_str()
                    .unwrap()
                    .to_vec();
                value.resize(127, 0);
                scheme
                    .dictionary
                    .set(key.to_vec(), Object::string_literal(value));
            }
            let pdf = document(Some(&scheme));
            assert_eq!(difference(&pdf), None);
            assert!(load(&pdf).unwrap().decrypted);
        }
    }
    assert!(
        opened > 200 && closed > 1000 && failed > 50,
        "{opened} {closed} {failed}"
    );
}

#[test]
fn broken_references_to_the_dictionary_read_as_before() {
    let scheme = Scheme::rc4(128);
    for encrypt in ["99 0 R", "30 1 R", "1 0 R", "2 0 R", "5", "<< /V 1 >>"] {
        let mut w = Writer::new(Some(&scheme));
        w.pdf.object(1, b"(not a dictionary)");
        w.pdf.object(2, b"30 0 R");
        w.pdf.trailer = format!("/Encrypt {encrypt} /ID [<00>]");
        let pdf = w.pdf.finish();
        assert_eq!(difference(&pdf), None, "{encrypt}");
        assert!(!load(&pdf).unwrap().decrypted);
    }
    for trailer in ["", "/ID 5", "/ID []", "/ID [5]"] {
        let mut w = Writer::new(Some(&scheme));
        w.pdf.trailer = format!("/Encrypt {ENCRYPT} 0 R {trailer}");
        let pdf = w.pdf.finish();
        assert_eq!(difference(&pdf), None, "{trailer}");
        assert!(is_closed(&load(&pdf).unwrap()));
    }
}

#[test]
fn copies_and_headers_read_as_before() {
    let scheme = Scheme::rc4(128);
    let mut w = Writer::new(Some(&scheme));
    // The last copy wins, even one that does not parse, among those that
    // only entries with other numbers lead to.
    let texts = [b"first", b"later"].map(|text| w.text(1, text));
    let first = w.pdf.object(1, texts[0].as_bytes());
    let later = w.pdf.object(1, texts[1].as_bytes());
    w.pdf.entries.remove(&1);
    w.pdf.entries.insert(5, (1, later, 0));
    w.pdf.entries.insert(6, (1, first, 0));
    let good = w.pdf.object(2, b"5");
    let broken = w.pdf.object(2, b")");
    w.pdf.entries.remove(&2);
    w.pdf.entries.insert(16, (1, good, 0));
    w.pdf.entries.insert(17, (1, broken, 0));
    // A comment before the header, as when an entry points at the start of
    // the file.
    w.pdf.entries.insert(7, (1, 0, 0));
    // A member in the place of an object at an offset.
    w.stream(9, "/Type /ObjStm /N 1 /First 4", b"3 0 (member)", None);
    let at = w.pdf.object(3, b"6");
    w.pdf.entries.insert(8, (1, at, 0));
    w.pdf.entries.insert(3, (2, 9, 0));
    // Streams whose data does not decrypt, inflate, or have a length.
    w.stream(10, "", b"data", Some("99 0 R"));
    w.stream(
        11,
        "/Type /ObjStm /N 1 /First 4 /Filter /FlateDecode",
        b"4 0 1",
        None,
    );
    w.pdf.entries.insert(4, (2, 11, 0));
    w.stream(12, "/Type /ObjStm /N 1", b"4 0 1", None);
    w.pdf.entries.insert(14, (2, 12, 0));
    let pdf = w.pdf.finish();
    assert_eq!(difference(&pdf), None);
    let doc = load(&pdf).unwrap();
    assert_eq!(doc.objects[&(1, 0)].as_str().unwrap(), b"first");
    assert_eq!(doc.objects[&(3, 0)].as_str().unwrap(), b"member");
    assert!(!doc.objects.contains_key(&(2, 0)));
}

#[test]
fn data_that_does_not_decrypt_stays() {
    let scheme = Scheme::filtered(4, Arc::new(Aes128CryptFilter), true, "owner", "");
    let mut w = Writer::new(Some(&scheme));
    w.pdf.object(1, b"(not whole blocks)");
    w.plain_stream(2, "", b"not whole blocks", None);
    w.plain_stream(3, "", b"not whole blocks!", None);
    w.plain_stream(4, "", &[b'z'; 48], None);
    let good = w.text(5, b"good");
    let pdf = {
        w.pdf.object(6, good.replace('<', "[<").as_bytes());
        w.pdf.finish()
    };
    assert_eq!(difference(&pdf), None);
    // One that fails does not keep the others from decrypting.
    let mut w = Writer::new(Some(&scheme));
    w.pdf.object(5, format!("[(bad) {good}]").as_bytes());
    let doc = load(&w.pdf.finish()).unwrap();
    let texts = doc.objects[&(5, 0)].as_array().unwrap();
    assert_eq!(texts[0].as_str().unwrap(), b"bad");
    assert_eq!(texts[1].as_str().unwrap(), b"good");
}

/// What used to be read wrong in valid documents.
#[test]
fn valid_documents_decrypt_whole() {
    let write = |scheme: Option<&Scheme>| {
        let mut w = Writer::new(scheme);
        // Strings in the dictionary of a stream.
        let palette = w.text(1, b"\x00\x00\x00\xff\xff\xff");
        let dict = format!("/ColorSpace [/Indexed /DeviceRGB 1 {palette}]");
        w.stream(1, &dict, b"pixels", None);
        // Streams that say they are not encrypted.
        for (n, dict) in [
            (2, "/Filter /Crypt"),
            (3, "/Filter [/Crypt]"),
            (4, "/Filter [/Crypt] /DecodeParms [null]"),
            (
                5,
                "/Filter [/ASCIIHexDecode /Crypt] /DecodeParms [null << /Name /Identity >>]",
            ),
            (6, "/Filter /Crypt /DecodeParms << /Name /Identity >>"),
            (9, "/Filter /Crypt /DP << /Name /Identity >>"),
            // Not in the same form, so viewers ignore them.
            (14, "/Filter [/Crypt] /DP << /Name /StdCF >>"),
            (15, "/Filter /Crypt /DP [<< /Name /StdCF >>]"),
            (
                10,
                "/Filter /Crypt /DecodeParms << /Name /Identity >> /DP << /Name /StdCF >>",
            ),
        ] {
            w.plain_stream(n, dict, b"616263>", None);
        }
        // One that says it is, and one with `endobj` in what is stored.
        if scheme.is_none_or(|scheme| scheme.dictionary.get(b"CF").is_ok()) {
            for (n, dict) in [
                (7, "/Filter [/Crypt] /DecodeParms [<< /Name /StdCF >>]"),
                (11, "/Filter [/Crypt] /DP [<< /Name /StdCF >>]"),
                (
                    13,
                    "/Filter [/Crypt] /DecodeParms 99 0 R /DP [<< /Name /StdCF >>]",
                ),
                (
                    12,
                    "/Filter /Crypt /DecodeParms null /DP << /Name /StdCF >>",
                ),
            ] {
                w.stream(n, dict, b"data", None);
            }
        }
        w.plain_stream(8, "/Filter /Crypt", b"1 0 obj endobj endstream", None);
        w.pdf.finish()
    };
    for scheme in Scheme::all() {
        if scheme.dictionary.get(b"CF").is_ok() {
            same_objects(&write(Some(&scheme)), &write(None));
        }
    }
}

#[test]
fn default_filters_follow_the_specification() {
    let aes = Scheme::filtered(4, Arc::new(Aes128CryptFilter), true, "owner", "");
    let write = |scheme: Option<&Scheme>| {
        let mut w = Writer::new(scheme);
        let text = w.text(1, b"text");
        w.pdf.object(1, text.as_bytes());
        w.stream(2, "", b"data", None);
        w.pdf.finish()
    };
    let identity: Arc<dyn CryptFilter> = Arc::new(IdentityCryptFilter);
    for value in [None, Some("Identity")] {
        for key in ["StmF", "StrF"] {
            let mut scheme = aes.clone();
            match value {
                Some(value) => scheme.dictionary.set(key, value),
                None => drop(scheme.dictionary.remove(key.as_bytes())),
            }
            if key == "StmF" {
                scheme.streams = identity.clone();
            } else {
                scheme.strings = identity.clone();
            }
            same_objects(&write(Some(&scheme)), &write(None));
        }
    }
    // One that is not defined means RC4, as before.
    let mut scheme = aes.clone();
    scheme.dictionary.set("StmF", "Undefined");
    scheme.streams = Arc::new(Rc4CryptFilter);
    let pdf = write(Some(&scheme));
    assert_eq!(difference(&pdf), None);
    same_objects(&pdf, &write(None));
    // One with a method not known leaves the document closed.
    let mut scheme = aes;
    let filter = dictionary! { "CFM" => "AESV9" };
    let filters = dictionary! { "StdCF" => filter };
    scheme.dictionary.set("CF", filters);
    let doc = load(&write(Some(&scheme))).unwrap();
    assert!(is_closed(&doc));
}

#[test]
fn object_streams_of_encrypted_documents_spend_the_budget() {
    let index: String = (100..1100).map(|n| format!("{n} 0 ")).collect();
    let data = format!("{index}[{}]", "0 ".repeat(10_000));
    let mut w = Writer::new(Some(&Scheme::rc4(128)));
    let dict = format!("/Type /ObjStm /N 1000 /First {}", index.len());
    w.stream(9, &dict, data.as_bytes(), None);
    w.pdf.entries.insert(100, (2, 9, 0));
    let err = load(&w.pdf.finish()).unwrap_err().to_string();
    assert_eq!(err, "too much work reading objects");
}

#[test]
fn keys_depend_on_the_whole_object_id() {
    for scheme in Scheme::all() {
        let mut w = Writer::new(Some(&scheme));
        let ids = [(70_000, 0), (1, 5), (2, 65535), (20_000_000, 258)];
        for (i, id) in (1..).zip(ids) {
            let key = scheme.strings.compute_key(&scheme.file_key, id).unwrap();
            let text = hex(&scheme.strings.encrypt(&key, b"text").unwrap());
            let at = w.pdf.bytes.len() as u32;
            let object = format!("{} {} obj <{text}> endobj\n", id.0, id.1);
            w.pdf.bytes.extend(object.bytes());
            w.pdf.entries.insert(i, (1, at, id.1));
        }
        let pdf = w.pdf.finish();
        assert_eq!(difference(&pdf), None);
        let doc = load(&pdf).unwrap();
        for id in ids {
            assert_eq!(doc.objects[&id].as_str().unwrap(), b"text", "{id:?}");
        }
    }
}

#[test]
fn crypt_filters_are_found_through_references() {
    let write = |scheme: Option<&Scheme>| {
        let mut w = Writer::new(scheme);
        w.pdf.object(20, b"<< /Name /Identity >>");
        w.pdf.object(21, b"/Crypt");
        w.pdf.object(22, b"[/Crypt]");
        w.pdf.object(23, b"[20 0 R]");
        w.pdf.object(24, b"/Identity");
        w.pdf.object(25, b"<< /Name /StdCF >>");
        w.pdf.object(26, b"/ASCIIHexDecode");
        w.pdf.object(27, b"27 0 R");
        for (n, dict) in [
            (1, "/Filter /Crypt /DecodeParms 20 0 R"),
            (2, "/Filter [/Crypt] /DecodeParms [20 0 R]"),
            (3, "/Filter 21 0 R"),
            (4, "/Filter 22 0 R /DecodeParms 23 0 R"),
            (5, "/Filter [21 0 R] /DecodeParms << /Name 24 0 R >>"),
        ] {
            w.plain_stream(n, dict, b"sixteen bytes ..", None);
        }
        for (n, dict) in [
            (6, "/Filter /Crypt /DecodeParms 25 0 R"),
            (7, "/Filter 26 0 R"),
            (8, "/Filter 99 0 R"),
            (9, "/Filter 27 0 R"),
        ] {
            w.stream(n, dict, b"616263>", None);
        }
        w.pdf.finish()
    };
    let aes = Scheme::filtered(4, Arc::new(Aes128CryptFilter), true, "owner", "");
    same_objects(&write(Some(&aes)), &write(None));
}

#[test]
fn embedded_files_signatures_and_metadata_have_their_own_rules() {
    // Only embedded files are encrypted.
    let aes = Scheme::filtered(4, Arc::new(Aes128CryptFilter), true, "owner", "");
    let write = |scheme: Option<&Scheme>| {
        let mut w = Writer::new(scheme);
        w.stream(1, "/Type /EmbeddedFile", b"attached", None);
        w.plain_stream(2, "", b"in the clear", None);
        w.pdf.finish()
    };
    let mut files = aes.clone();
    files.dictionary.set("StmF", "Identity");
    files.dictionary.set("EFF", "StdCF");
    same_objects(&write(Some(&files)), &write(None));

    // The /Contents of a signature is not, but its other strings are.
    let write = |scheme: Option<&Scheme>| {
        let mut w = Writer::new(scheme);
        let reason = w.text(1, b"reason");
        let body = format!(
            "<< /Type /Sig /ByteRange [0 1 2 3] /Contents <{}> /Reason {reason} >>",
            "30".repeat(32)
        );
        w.pdf.object(1, body.as_bytes());
        // Another /Contents is.
        let note = w.text(2, b"a note");
        w.pdf
            .object(2, format!("<< /Contents {note} >>").as_bytes());
        w.pdf.finish()
    };
    for scheme in [&aes, &Scheme::rc4(128)] {
        same_objects(&write(Some(scheme)), &write(None));
    }

    // Before version 4 metadata is always encrypted.
    let write = |scheme: Option<&Scheme>| {
        let mut w = Writer::new(scheme);
        w.stream(1, "/Type /Metadata", b"<x:xmpmeta/>", None);
        w.pdf.finish()
    };
    let mut old = Scheme::rc4(128);
    old.dictionary
        .set("EncryptMetadata", Object::Boolean(false));
    same_objects(&write(Some(&old)), &write(None));
}

#[test]
fn lengths_in_object_streams_read_as_before() {
    let aes = Scheme::filtered(4, Arc::new(Aes128CryptFilter), true, "owner", "");
    let write = |dict: &str, encrypted: bool| {
        let mut w = Writer::new(Some(&aes));
        w.stream(1, "", b"data", Some("20 0 R"));
        let dict = format!("/Type /ObjStm /N 1 /First 5 {dict}");
        if encrypted {
            w.stream(9, &dict, b"20 0 32", None);
        } else {
            w.plain_stream(9, &dict, b"20 0 32", None);
        }
        w.pdf.entries.insert(20, (2, 9, 0));
        let pdf = w.pdf.finish();
        assert_eq!(difference(&pdf), None);
        let loaded = crate::load::load(&pdf).unwrap();
        let stream = loaded.doc.objects[&(1, 0)].as_stream().unwrap();
        assert_eq!(stream.content, b"data");
        loaded.repaired
    };
    assert_eq!(write("", true), []);
    // A string in its dictionary that does not decrypt does not matter.
    assert_eq!(write("/X (bad)", true), []);
    // Its data not decrypting does, until its members are read as they are.
    assert_eq!(write("", false), []);
}

#[test]
fn streams_with_a_wrong_length_decrypt() {
    let schemes = [
        Scheme::rc4(128),
        Scheme::filtered(4, Arc::new(Aes128CryptFilter), true, "owner", ""),
    ];
    for scheme in &schemes {
        for length in ["1", "99999", "-1", "/x", "99 0 R"] {
            let mut w = Writer::new(Some(scheme));
            w.stream(1, "", b"some data", Some(length));
            let loaded = crate::load::load(&w.pdf.finish()).unwrap();
            let stream = loaded.doc.objects[&(1, 0)].as_stream().unwrap();
            assert_eq!(stream.content, b"some data", "{length}");
            assert_eq!(loaded.repaired, [(1, 0)]);
        }
    }
}

#[test]
fn encrypted_data_that_ends_like_a_line_is_whole() {
    let scheme = Scheme::filtered(4, Arc::new(Aes128CryptFilter), true, "owner", "");
    let mut ends = [0; 2];
    for n in 0..3_000 {
        let text = format!("some data {n}");
        let data = scheme.stream_data(1, text.as_bytes());
        let end = match data.last() {
            Some(b'\n') => 0,
            Some(b'\r') => 1,
            _ => continue,
        };
        ends[end] += 1;
        for (before, after) in [("\n", ""), ("\n", "\n"), ("\r\n", "\n"), ("\r\n", "\r\n")] {
            for length in ["", "/Length 9999"] {
                let mut w = Writer::new(Some(&scheme));
                let mut body = format!("<< {length} >> stream{before}").into_bytes();
                body.extend(&data);
                body.extend(format!("{after}endstream").bytes());
                w.pdf.object(1, &body);
                let doc = load(&w.pdf.finish()).unwrap();
                let stream = doc.objects[&(1, 0)].as_stream().unwrap();
                assert_eq!(stream.content, text.as_bytes(), "{before:?} {after:?}");
            }
        }
    }
    assert!(ends[0] > 0 && ends[1] > 0, "{ends:?}");
}

#[test]
fn encrypted_streams_find_lengths_through_references() {
    let scheme = Scheme::rc4(128);
    let mut w = Writer::new(Some(&scheme));
    let length = w.stream(1, "", b"some data", Some("2 0 R"));
    w.pdf.object(2, b"3 0 R");
    w.pdf.object(3, length.to_string().as_bytes());
    // Replaced by a member of an object stream, so its repair is no news.
    w.stream(5, "", b"old", Some("1"));
    let old = w.pdf.entries[&5];
    w.stream(9, "/Type /ObjStm /N 1 /First 4", b"5 0 (new)", None);
    w.pdf.entries.insert(5, (2, 9, 0));
    w.pdf.entries.insert(6, old);
    let loaded = crate::load::load(&w.pdf.finish()).unwrap();
    let object = |n| &loaded.doc.objects[&(n, 0)];
    assert_eq!(object(1).as_stream().unwrap().content, b"some data");
    assert_eq!(object(5).as_str().unwrap(), b"new");
    assert_eq!(loaded.repaired, []);
}

#[test]
fn keys_of_the_wrong_size_and_taken_numbers_read_as_before() {
    let mut scheme = Scheme::filtered(4, Arc::new(Aes128CryptFilter), true, "owner", "");
    let filter = dictionary! { "CFM" => "AESV3" };
    let filters = dictionary! { "StdCF" => filter };
    scheme.dictionary.set("CF", filters);
    let pdf = document(Some(&scheme));
    assert_eq!(difference(&pdf), None);
    assert!(load(&pdf).unwrap().decrypted);

    // A member with the number of the encryption dictionary.
    let mut w = Writer::new(Some(&Scheme::rc4(128)));
    w.stream(9, "/Type /ObjStm /N 1 /First 5", b"30 0 (member)", None);
    let entry = w.pdf.entries[&ENCRYPT];
    w.pdf.entries.insert(1, entry);
    w.pdf.entries.insert(ENCRYPT, (2, 9, 0));
    let pdf = w.pdf.finish();
    assert_eq!(difference(&pdf), None);
    assert!(!load(&pdf).unwrap().objects.contains_key(&(ENCRYPT, 0)));
}

#[test]
fn encrypted_documents_spend_what_they_scan_and_inflate() {
    // Entries into a run of spaces with no object after it.
    let mut w = Writer::new(Some(&Scheme::rc4(128)));
    let at = w.pdf.bytes.len() as u32;
    w.pdf.bytes.extend(std::iter::repeat_n(b' ', 8 << 20));
    for i in 0..1000 {
        w.pdf.entries.insert(100 + i, (1, at + i, 0));
    }
    let err = load(&w.pdf.finish()).unwrap_err().to_string();
    assert_eq!(err, "too much work reading objects");

    // What the headers took stays spent when the objects are read.
    let mut w = Writer::new(Some(&Scheme::rc4(128)));
    let at = w.pdf.bytes.len() as u32;
    w.pdf.bytes.extend(std::iter::repeat_n(b' ', 1 << 20));
    for i in 0..100 {
        w.pdf.entries.insert(100 + i, (1, at + i, 0));
    }
    let (_, spent) = load_spending(&w.pdf.finish()).unwrap();
    assert!(spent.scanned > 99 << 20, "{spent:?}");

    // Object streams that are too large only together.
    let mut w = Writer::new(Some(&Scheme::rc4(128)));
    let data = vec![b' '; 20 << 20];
    for n in 1..=4 {
        w.stream(n, "/Type /ObjStm /N 0 /First 0", &data, None);
        w.pdf.entries.insert(100 + n, (2, n, 0));
    }
    let err = load(&w.pdf.finish()).unwrap_err().to_string();
    assert!(err.contains("object stream bytes"), "{err}");
}

#[test]
fn an_old_copy_does_not_replace_an_encrypted_object() {
    let scheme = Scheme::rc4(128);
    let mut w = Writer::new(Some(&scheme));
    let texts = [b"old", b"new"].map(|text| w.text(4, text));
    let old = w.pdf.object(4, texts[0].as_bytes());
    w.pdf.object(4, texts[1].as_bytes());
    w.pdf.entries.insert(3, (1, old, 0));
    w.pdf.entries.insert(5, (1, old, 0));
    let doc = load(&w.pdf.finish()).unwrap();
    assert_eq!(doc.objects[&(4, 0)].as_str().unwrap(), b"new");
}

#[test]
fn crypt_filters_are_taken_out() {
    let mut pdf = Pdf::new();
    pdf.object(20, b"null");
    pdf.object(21, b"/Crypt");
    pdf.object(22, b"[/Crypt /FlateDecode]");
    pdf.object(23, b"[<< /Name /Identity >> << /Predictor 12 >>]");
    pdf.object(24, b"<< /Predictor 12 >>");
    pdf.object(25, b"23 0 R");
    pdf.object(26, b"[null << /Text (long) >>]");
    let long = format!("[/Crypt{}]", " /FlateDecode".repeat(64));
    pdf.object(27, long.as_bytes());
    // The entries before and after, the same if there is nothing after.
    let cases = [
        ("/Filter /Crypt", "/X 1"),
        ("/Filter [/Crypt] /DecodeParms << /Name /StdCF >>", "/X 1"),
        ("/Filter 21 0 R /DP 20 0 R", "/X 1"),
        ("/Filter [21 0 R] /DP [23 0 R]", "/X 1"),
        ("/Filter [/Crypt /FlateDecode]", "/Filter [/FlateDecode]"),
        ("/Filter [/FlateDecode 21 0 R]", "/Filter [/FlateDecode]"),
        ("/Filter 22 0 R", "/Filter [/FlateDecode]"),
        ("/Filter [/FlateDecode] /DecodeParms << /A 1 >>", ""),
        ("/Filter [] /DP 20 0 R", ""),
        // The parameters of the others stay, whichever key they are under.
        (
            "/Filter [/Crypt /FlateDecode] /DecodeParms [<< /Name /A >> 24 0 R]",
            "/Filter [/FlateDecode] /DecodeParms [24 0 R]",
        ),
        (
            "/Filter [/Crypt /FlateDecode] /DP [<< /Name /A >> << /Predictor 1 >>]",
            "/Filter [/FlateDecode] /DecodeParms [<< /Predictor 1 >>]",
        ),
        (
            "/Filter [/Crypt /FlateDecode] /DecodeParms << /Name /StdCF >>",
            "/Filter [/FlateDecode]",
        ),
        // Written elsewhere.
        (
            "/Filter [/Crypt /FlateDecode] /DecodeParms 23 0 R /DP [null 1]",
            "/Filter [/FlateDecode] /DecodeParms [<< /Predictor 12 >>]",
        ),
        (
            "/Filter 22 0 R /DP 25 0 R",
            "/Filter [/FlateDecode] /DecodeParms [<< /Predictor 12 >>]",
        ),
        // The short key counts if the other is null or refers to nothing.
        (
            "/Filter [/Crypt /FlateDecode] /DecodeParms 20 0 R /DP 23 0 R",
            "/Filter [/FlateDecode] /DecodeParms [<< /Predictor 12 >>]",
        ),
        (
            "/Filter [/Crypt /FlateDecode] /DecodeParms 99 0 R /DP [null 24 0 R]",
            "/Filter [/FlateDecode] /DecodeParms [24 0 R]",
        ),
        // Too much to write into each stream that refers to it.
        ("/Filter [/Crypt /FlateDecode] /DecodeParms 26 0 R", ""),
        ("/Filter 27 0 R", ""),
    ];
    let mut number = 100;
    for (before, after) in cases {
        for entries in [before, if after.is_empty() { before } else { after }] {
            pdf.object(number, format!("<< /X 1 {entries} >>").as_bytes());
            number += 1;
        }
    }
    let doc = load(&pdf.finish()).unwrap();
    let dictionary = |number| doc.objects[&(number, 0)].as_dict().unwrap().clone();
    let lookup = |id| Some(doc.objects.get(&id).unwrap_or(&Object::Null));
    let entries = |dict: &Dictionary| -> BTreeMap<Vec<u8>, Object> {
        dict.iter()
            .map(|(key, value)| (key.to_vec(), value.clone()))
            .collect()
    };
    for ((before, _), number) in cases.iter().zip((100..).step_by(2)) {
        let mut dict = dictionary(number);
        super::remove_crypt_filter(&mut dict, &lookup, &Cell::new(1000));
        assert_eq!(entries(&dict), entries(&dictionary(number + 1)), "{before}");

        // What cannot be looked up is not taken for null.
        let mut dict = dictionary(number);
        super::remove_crypt_filter(&mut dict, &|_| None, &Cell::new(1000));
        if before.contains("/DecodeParms 20 0 R") {
            assert_eq!(dict, dictionary(number));
        }
    }

    // There is an end to writing shared lists into streams.
    let room = Cell::new(12);
    let taken = (0..5).map(|_| {
        let mut dict = dictionary(100 + 2 * 13);
        super::remove_crypt_filter(&mut dict, &lookup, &room);
        dict.has(b"DP")
    });
    assert_eq!(taken.collect::<Vec<_>>(), [false, false, true, true, true]);
}

/// A reference to parameters that cannot be read does not go unnoticed.
#[test]
fn parameters_that_cannot_be_read_are_missed() {
    let scheme = Scheme::filtered(4, Arc::new(Aes128CryptFilter), true, "owner", "");
    for filter in ["/Crypt", "[/Crypt]", "[/Crypt /FlateDecode]"] {
        for key in ["DecodeParms", "DP"] {
            let mut w = Writer::new(Some(&scheme));
            w.pdf.trailer += " /Root 1 0 R";
            w.pdf.object(1, b"<< /Type /Catalog /S 2 0 R >>");
            let dict = format!("/Filter {filter} /{key} 20 0 R");
            w.plain_stream(2, &dict, b"data", None);
            // Without the end of the list.
            w.pdf.object(20, b"[<< /Name /StdCF >> << /Predictor 12 >>");
            let doc = load(&w.pdf.finish()).unwrap();
            assert_eq!(super::super::missing(&doc), Some((20, 0)), "{filter} {key}");
        }
    }
}

/// A document of one page showing a black and white image, its palette a
/// string, with the page tree in an object stream.
pub(in crate::load) fn page_with_a_palette(scheme: &Scheme) -> Vec<u8> {
    let mut w = Writer::new(Some(scheme));
    w.pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R >>");
    let members = "2 0 3 40 \
        << /Type /Pages /Kids [3 0 R] /Count 1 >>\
        << /Type /Page /Parent 2 0 R /MediaBox [0 0 9 9] /Contents 5 0 R \
        /Resources << /XObject << /I 4 0 R >> >> >>";
    let first = members.find('<').unwrap();
    let second = members.rfind("<< /Type /Page ").unwrap() - first;
    let members = members.replacen("40", &second.to_string(), 1);
    w.stream(
        9,
        &format!("/Type /ObjStm /N 2 /First {first}"),
        members.as_bytes(),
        None,
    );
    w.pdf.entries.insert(2, (2, 9, 0));
    w.pdf.entries.insert(3, (2, 9, 1));
    let palette = w.text(4, b"\x00\x00\x00\xff\xff\xff");
    let image = format!(
        "/Type /XObject /Subtype /Image /Width 8 /Height 1 /BitsPerComponent 1 \
         /ColorSpace [/Indexed /DeviceRGB 1 {palette}]"
    );
    w.stream(4, &image, b"\x55", None);
    w.stream(5, "", b"q 9 0 0 9 0 0 cm /I Do Q", None);
    w.pdf.trailer += " /Root 1 0 R";
    w.pdf.finish()
}

#[test]
fn protected_documents_compress_or_are_refused() {
    use crate::{CompressOptions, Error, Refusal, compress_bytes, inspect_bytes};
    let aes = |user| Scheme::filtered(4, Arc::new(Aes128CryptFilter), true, "owner", user);
    let options = CompressOptions::default;

    // One that needs a password says so, not that objects were lost.
    let closed = compress_bytes(&page_with_a_palette(&aes("user")), &options());
    assert!(matches!(closed, Err(Error::Refused(Refusal::Encrypted))));
    // Nor does it have no images.
    let closed = inspect_bytes(&page_with_a_palette(&aes("user")));
    assert!(matches!(closed, Err(Error::Refused(Refusal::Encrypted))));
    let images = inspect_bytes(&page_with_a_palette(&aes(""))).unwrap();
    assert_eq!(images.len(), 1);

    // Nor can one whose encryption dictionary cannot be found be read.
    for encrypt in ["/Encrypt 99 0 R", "/Encrypt << /V 9 >>"] {
        let mut w = Writer::new(Some(&aes("")));
        w.pdf.object(1, b"<< /Type /Catalog >>");
        w.pdf.trailer = format!("{encrypt} /Root 1 0 R");
        let closed = compress_bytes(&w.pdf.finish(), &options());
        assert!(matches!(closed, Err(Error::Refused(Refusal::Encrypted))));
    }

    let pdf = page_with_a_palette(&aes(""));
    let protected = compress_bytes(&pdf, &options());
    assert!(matches!(protected, Err(Error::Refused(Refusal::Protected))));
    let (out, _) = compress_bytes(&pdf, &options().strip_protection(true)).unwrap();
    let out = load(&out).unwrap();
    assert!(out.trailer.get(b"Encrypt").is_err());
    let image = out
        .objects
        .values()
        .filter_map(|object| object.as_stream().ok())
        .find(|stream| stream.dict.get(b"ColorSpace").is_ok())
        .unwrap();
    let space = image.dict.get(b"ColorSpace").unwrap().as_array().unwrap();
    // The colors used to stay encrypted.
    assert_eq!(space[3].as_str().unwrap(), b"\x00\x00\x00\xff\xff\xff");
}
