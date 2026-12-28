//! Decrypting documents that open with the empty password: the standard
//! security handler, revisions 2 to 6. Nothing is ever encrypted again.
//!
//! What opens, and what is made of a document that breaks the rules, matches
//! how documents were read before: a string or stream that does not decrypt
//! is left as it is, and a crypt filter nobody defines means RC4. That
//! reading got parts of valid documents wrong, leaving or making them
//! garbage, and those are read as the specification says:
//! - Strings in a stream's dictionary are decrypted (the colors of an
//!   `/Indexed` image can be one), and so are those of a dictionary that
//!   only calls itself `/Metadata`.
//! - `/StmF` or `/StrF` missing or `/Identity` means not encrypted, and so
//!   does a stream's own `/Crypt` filter without a name, whichever way its
//!   parameters are written.
//! - Embedded files are encrypted as `/EFF` says, signatures not at all, and
//!   `/EncryptMetadata` counts from version 4 on.
//! - If it is the owner password that is empty, the key comes from the user
//!   password it gives.
//! - A crypt filter with a method this does not know leaves the document
//!   closed.
//! - A string that does not decrypt does not keep the ones after it from
//!   decrypting.
//!
//! One kind of valid document stays closed, as before: version 4 without
//! `/Length`, which is taken for a 40-bit key.

mod cipher;
mod hash;

use std::cell::Cell;
use std::collections::BTreeMap;

use crate::model::{Dictionary, Object, ObjectId, Stream};

use super::LoadError;
use crate::filters::{MAX_ALL_ENTRIES, simple_entries};
use cipher::Rc4;
use hash::{md5, sha256, sha384, sha512};

/// What passwords of revisions 2 to 4 are padded with, and so all of the
/// empty one.
const PADDING: [u8; 32] = [
    0x28, 0xbf, 0x4e, 0x5e, 0x4e, 0x75, 0x8a, 0x41, 0x64, 0x00, 0x4e, 0x56, 0xff, 0xfa, 0x01, 0x08,
    0x2e, 0x2e, 0x00, 0xb6, 0xd0, 0x68, 0x3e, 0x80, 0x2f, 0x0c, 0xa9, 0xfe, 0x64, 0x53, 0x69, 0x7a,
];

/// Filters of a stream looked through for `/Crypt`, and references followed
/// in a row to find what it says. Many streams may name one long array.
const MAX_FILTERS: usize = 64;
const MAX_REFERENCES: usize = 8;

/// Finds an object that a stream's dictionary refers to, null if there is none;
/// None if that is not known.
pub(crate) type Lookup<'a> = &'a dyn Fn(ObjectId) -> Option<&'a Object>;

/// How a crypt filter encrypts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Method {
    Identity,
    Rc4,
    Aes128,
    Aes256,
}

/// The entries of an encryption dictionary that lead to the file key.
struct Handler<'a> {
    revision: i64,
    /// Bytes in the file key, for revisions 2 to 4.
    key_length: usize,
    encrypt_metadata: bool,
    owner: &'a [u8],
    user: &'a [u8],
    permissions: i64,
    /// `/OE`, `/UE` and `/Perms`, for revisions 5 and 6.
    owner_key: &'a [u8],
    user_key: &'a [u8],
    encrypted_permissions: &'a [u8],
    /// The first part of the document's `/ID`.
    id: Option<&'a [u8]>,
}

impl<'a> Handler<'a> {
    /// None if an entry is missing or is not as its version and revision
    /// demand.
    fn new(encrypt: &'a Dictionary, trailer: &'a Dictionary) -> Option<Self> {
        let integer = |key: &[u8]| encrypt.get(key).and_then(Object::as_i64).ok();
        let string = |key: &[u8]| encrypt.get(key).and_then(Object::as_str).ok();
        let encrypt_metadata = match encrypt.get(b"EncryptMetadata") {
            Ok(object) => object.as_bool().ok()?,
            Err(_) => true,
        };
        let version = integer(b"V")?;
        let length = match encrypt.get(b"Length") {
            Ok(object) => Some(object.as_i64().ok()?),
            Err(_) => None,
        };
        let allowed = match (version, length) {
            (1 | 2 | 4 | 5, None) => true,
            (1, Some(length)) => length == 40,
            (2, Some(length)) => length % 8 == 0 && (40..=128).contains(&length),
            (4, Some(length)) => length == 128,
            (5, Some(length)) => length == 256,
            _ => false,
        };
        let revision = integer(b"R")?;
        if !allowed || !(2..=6).contains(&revision) {
            return None;
        }
        let key_length = match revision {
            2 => 5,
            _ => length.unwrap_or(40) as usize / 8,
        };
        let (mut owner, mut user) = (string(b"O")?, string(b"U")?);
        let mut keys = [&[][..]; 3];
        if revision <= 4 {
            if owner.len() != 32 || user.len() != 32 || key_length > 16 {
                return None;
            }
        } else {
            // Some writers pad these with zeros.
            owner = owner.get(..48)?;
            user = user.get(..48)?;
            keys = [string(b"OE")?, string(b"UE")?, string(b"Perms")?];
            if keys.map(<[u8]>::len) != [32, 32, 16] {
                return None;
            }
        }
        let [owner_key, user_key, encrypted_permissions] = keys;
        Some(Handler {
            revision,
            key_length,
            encrypt_metadata,
            owner,
            user,
            permissions: integer(b"P")?,
            owner_key,
            user_key,
            encrypted_permissions,
            id: trailer
                .get(b"ID")
                .and_then(Object::as_array)
                .ok()
                .and_then(|id| id.first()?.as_str().ok()),
        })
    }

    /// The file key, if the empty password opens the document.
    fn file_key(&self) -> Result<Option<Vec<u8>>, LoadError> {
        if self.revision >= 5 {
            return self.file_key_r5();
        }
        Ok(self
            .file_key_r2(&PADDING)
            .or_else(|| self.file_key_r2(&self.user_password_r2())))
    }

    /// The file key from a padded user password, if it is the right one
    /// (algorithms 2, 4 and 5 of ISO 32000-2, 7.6.4).
    fn file_key_r2(&self, password: &[u8; 32]) -> Option<Vec<u8>> {
        let id = self.id?;
        let mut input = [password, self.owner].concat();
        input.extend_from_slice(&(self.permissions as u32).to_le_bytes());
        input.extend_from_slice(id);
        if self.revision >= 4 && !self.encrypt_metadata {
            input.extend_from_slice(&[0xff; 4]);
        }
        let mut hash = md5(&input);
        if self.revision >= 3 {
            for _ in 0..50 {
                hash = md5(&hash[..self.key_length]);
            }
        }
        let key = &hash[..self.key_length];
        let right = if self.revision == 2 {
            let mut check = PADDING;
            Rc4::new(key).apply(&mut check);
            check == self.user
        } else {
            let mut check = md5(&[&PADDING, id].concat());
            for i in 0..20 {
                rc4_variant(key, i).apply(&mut check);
            }
            // The rest is arbitrary.
            check == self.user[..16]
        };
        right.then(|| key.to_vec())
    }

    /// The padded user password that the empty owner password gives, right
    /// or not (algorithm 7).
    fn user_password_r2(&self) -> [u8; 32] {
        let mut hash = md5(&PADDING);
        if self.revision >= 3 {
            for _ in 0..50 {
                hash = md5(&hash);
            }
        }
        let rounds = if self.revision == 2 { 1 } else { 20 };
        let mut password: [u8; 32] = std::array::from_fn(|i| self.owner[i]);
        for i in (0..rounds).rev() {
            rc4_variant(&hash[..self.key_length], i).apply(&mut password);
        }
        password
    }

    /// Algorithm 2.A, trying the empty password as the owner's and then as
    /// the user's.
    fn file_key_r5(&self) -> Result<Option<Vec<u8>>, LoadError> {
        let unwrap = |salt: &[u8], user: &[u8], wrapped: &[u8]| {
            let mut key = wrapped.to_vec();
            let aes = cipher::Decryptor::new(&self.hash(salt, user));
            let mut previous = [0; 16];
            for block in key.as_chunks_mut().0 {
                let plain = aes.single(block);
                let chained = std::array::from_fn(|i| plain[i] ^ previous[i]);
                previous = std::mem::replace(block, chained);
            }
            key
        };
        // Each is a hash, the salt it is checked with, and the key's salt.
        if self.hash(&self.owner[32..40], self.user) == self.owner[..32] {
            return Ok(Some(unwrap(&self.owner[40..], self.user, self.owner_key)));
        }
        if self.hash(&self.user[32..40], &[]) != self.user[..32] {
            return Ok(None);
        }
        let key = unwrap(&self.user[40..], &[], self.user_key);
        // Algorithm 13.
        let block = std::array::from_fn(|i| self.encrypted_permissions[i]);
        let permissions = cipher::Decryptor::new(&key).single(&block);
        let metadata = if self.encrypt_metadata { b'T' } else { b'F' };
        if permissions[..3] != self.permissions.to_le_bytes()[..3]
            || permissions[8] != metadata
            || &permissions[9..12] != b"adb"
        {
            return Err(LoadError::Permissions);
        }
        Ok(Some(key))
    }

    /// The hash of the empty password with `salt`, and `user` when it is the
    /// owner's: algorithm 2.B, or for revision 5 only its first step.
    fn hash(&self, salt: &[u8], user: &[u8]) -> Vec<u8> {
        let mut k = sha256(&[salt, user].concat());
        if self.revision == 5 {
            return k;
        }
        // Ends by round 287: the last byte is at most 255.
        for round in 1u32.. {
            let mut e = [&k[..], user].concat().repeat(64);
            let iv = std::array::from_fn(|i| k[16 + i]);
            cipher::Encryptor::new(&k[..16]).cbc(&iv, &mut e);
            // 256 is 1 modulo 3, so the sum of the bytes stands for the
            // number they make.
            k = match e[..16].iter().map(|&b| u32::from(b)).sum::<u32>() % 3 {
                0 => sha256(&e),
                1 => sha384(&e),
                _ => sha512(&e),
            };
            if round >= 64 && u32::from(e[e.len() - 1]) <= round - 32 {
                break;
            }
        }
        k.truncate(32);
        k
    }
}

/// RC4 with every byte of `key` XORed with `i`.
fn rc4_variant(key: &[u8], i: u8) -> Rc4 {
    let key: Vec<u8> = key.iter().map(|b| b ^ i).collect();
    Rc4::new(&key)
}

/// Decrypts the objects of one document.
#[derive(Debug)]
pub(crate) struct Decryptor {
    file_key: Vec<u8>,
    encrypt_metadata: bool,
    /// The crypt filters defined; None for a method not known.
    filters: BTreeMap<Vec<u8>, Option<Method>>,
    strings: Method,
    streams: Method,
    /// Streams that are embedded files.
    files: Method,
    /// Entries of shared filters and parameters that may still be written
    /// into the dictionaries of streams.
    room: Cell<usize>,
}

impl Decryptor {
    /// Whether streams are encrypted in blocks of 16 bytes, unless their
    /// filters say otherwise.
    pub(crate) fn in_blocks(&self) -> bool {
        matches!(self.streams, Method::Aes128 | Method::Aes256)
    }

    /// None if the document does not open with the empty password.
    pub(crate) fn new(
        encrypt: &Dictionary,
        trailer: &Dictionary,
    ) -> Result<Option<Self>, LoadError> {
        let Some(handler) = Handler::new(encrypt, trailer) else {
            return Ok(None);
        };
        let file_key = handler.file_key();
        if let Ok(None) = file_key {
            return Ok(None);
        }
        match encrypt.get(b"Filter").and_then(Object::as_name) {
            Ok(b"Standard") => {}
            Ok(_) => return Err(LoadError::Handler),
            Err(_) => return Err(LoadError::NoHandler),
        }
        let Some(file_key) = file_key? else {
            return Ok(None);
        };
        let mut decryptor = Decryptor {
            file_key,
            encrypt_metadata: handler.encrypt_metadata,
            filters: BTreeMap::new(),
            strings: Method::Rc4,
            streams: Method::Rc4,
            files: Method::Rc4,
            room: Cell::new(MAX_ALL_ENTRIES),
        };
        if !matches!(encrypt.get(b"V"), Ok(Object::Integer(4 | 5))) {
            decryptor.encrypt_metadata = true;
        } else {
            decryptor.filters = crypt_filters(encrypt);
            let method = |key: &[u8]| match encrypt.get(key).and_then(Object::as_name) {
                Ok(name) => match decryptor.filters.get(name) {
                    Some(&method) => method,
                    None if name == b"Identity" => Some(Method::Identity),
                    None => Some(Method::Rc4),
                },
                Err(_) => Some(Method::Identity),
            };
            let (Some(strings), Some(streams)) = (method(b"StrF"), method(b"StmF")) else {
                return Ok(None);
            };
            let files = match encrypt.get(b"EFF") {
                Ok(_) => method(b"EFF"),
                Err(_) => Some(streams),
            };
            let Some(files) = files else {
                return Ok(None);
            };
            decryptor.strings = strings;
            decryptor.streams = streams;
            decryptor.files = files;
        }
        Ok(Some(decryptor))
    }

    /// Whether decrypting `stream` takes looking up another object.
    pub(crate) fn needs_lookup(&self, stream: &Stream) -> bool {
        let asked = Cell::new(false);
        self.stream_method(stream, &|_| {
            asked.set(true);
            None
        });
        asked.get()
    }

    /// Decrypt every string and the stream data of the object `id` in place.
    /// False if it is a stream whose data did not decrypt.
    pub(crate) fn decrypt(&self, id: ObjectId, object: &mut Object, lookup: Lookup) -> bool {
        let mut ciphers = Ciphers {
            file_key: &self.file_key,
            id,
            made: Default::default(),
        };
        let Object::Stream(stream) = object else {
            self.strings(object, &mut ciphers);
            return true;
        };
        // Cross-reference streams are never encrypted.
        if stream.dict.has_type(b"XRef") {
            return true;
        }
        self.dictionary(&mut stream.dict, &mut ciphers);
        if stream.dict.has_type(b"Metadata") && !self.encrypt_metadata {
            remove_crypt_filter(&mut stream.dict, lookup, &self.room);
            return true;
        }
        let Some(method) = self.stream_method(stream, &|id| lookup(id)) else {
            return false;
        };
        let mut content = std::mem::take(&mut stream.content);
        let decrypted = ciphers.get(method).apply(&mut content);
        if decrypted {
            stream.set_content(content);
            remove_crypt_filter(&mut stream.dict, lookup, &self.room);
        } else {
            stream.content = content;
        }
        decrypted
    }

    /// Decrypt the strings in `object`, leaving those that do not decrypt.
    fn strings(&self, object: &mut Object, ciphers: &mut Ciphers) {
        match object {
            Object::String(text, _) => {
                ciphers.get(self.strings).apply(text);
            }
            Object::Array(items) => {
                for item in items {
                    self.strings(item, ciphers);
                }
            }
            Object::Dictionary(dict) => self.dictionary(dict, ciphers),
            _ => {}
        }
    }

    fn dictionary(&self, dict: &mut Dictionary, ciphers: &mut Ciphers) {
        // The /Contents of a signature, which has a /ByteRange, is written
        // after everything else is encrypted.
        let signature = dict.get(b"ByteRange").is_ok();
        for (key, value) in dict.iter_mut() {
            if !(signature && key == b"Contents") {
                self.strings(value, ciphers);
            }
        }
    }

    /// How the data of `stream` is encrypted, which its own `/Crypt` filter
    /// may say; None for a method not known.
    fn stream_method<'a>(&self, stream: &'a Stream, lookup: Lookup<'a>) -> Option<Method> {
        let Some((filter, place)) = crypt_filter(&stream.dict, lookup) else {
            return Some(if stream.dict.has_type(b"EmbeddedFile") {
                self.files
            } else {
                self.streams
            });
        };
        let is_list = |object: &Object| matches!(object, Object::Array(_));
        let params = filter_params(&stream.dict, lookup).flatten();
        // Viewers ignore parameters in a list for a filter that is not, and the
        // other way round. Those under the usual key are read all the same.
        let params = params
            .filter(|(key, params)| *key == PARAMS || is_list(filter) == is_list(params))
            .and_then(|(_, params)| match params {
                Object::Array(params) => follow(params.get(place)?, lookup),
                params => Some(params),
            });
        let name = match params {
            Some(Object::Dictionary(params)) => params
                .get(b"Name")
                .ok()
                .and_then(|name| follow(name, lookup)?.as_name().ok()),
            _ => None,
        };
        name.and_then(|name| self.filters.get(name).copied())
            .unwrap_or(Some(Method::Identity))
    }
}

/// Take `/Crypt` out of a decrypted stream's filters, with its
/// parameters: readers may not know what it means without `/Encrypt`, and
/// then do not show the stream. A list that others may share is written
/// into the dictionary without it. It stays if that cannot be done.
fn remove_crypt_filter(dict: &mut Dictionary, lookup: Lookup, room: &Cell<usize>) {
    let lookup: Lookup = &|id| lookup(id);
    let Some((filter, place)) = crypt_filter(dict, lookup) else {
        return;
    };
    let params = filter_params(dict, lookup);
    let filters = match filter {
        Object::Array(filters) if filters.len() > 1 => filters,
        _ => {
            // A reference to what could not be read stays, to be noticed.
            let is_known = params.is_some();
            dict.remove(b"Filter");
            if is_known {
                dict.remove(PARAMS);
                dict.remove(SHORT_PARAMS);
            }
            return;
        }
    };
    let Some(params) = params else {
        return;
    };
    let without = |key: &[u8], list: &[Object]| {
        if let Ok(Object::Reference(_)) = dict.get(key) {
            if list.len() > MAX_FILTERS {
                return None;
            }
            let entries = list.iter().map(simple_entries).sum::<Option<usize>>()?;
            room.set(room.get().checked_sub(entries)?);
        }
        let mut list = list.to_vec();
        if place < list.len() {
            list.remove(place);
        }
        Some(Object::Array(list))
    };
    let Some(filters) = without(b"Filter", filters) else {
        return;
    };
    let params = match params {
        Some((key, Object::Array(params))) => match without(key, params) {
            Some(params) => Some((key, params)),
            None => return,
        },
        // The one dictionary is what /Crypt read.
        None | Some((_, Object::Dictionary(_))) => None,
        Some((key, other)) => Some((key, other.clone())),
    };
    dict.remove(PARAMS);
    dict.remove(SHORT_PARAMS);
    dict.set("Filter", filters);
    if let Some((_, params)) = params {
        dict.set("DecodeParms", params);
    }
}

/// What `object` refers to, None if that is not known.
fn follow<'a>(mut object: &'a Object, lookup: Lookup<'a>) -> Option<&'a Object> {
    for _ in 0..MAX_REFERENCES {
        let Object::Reference(id) = object else {
            return Some(object);
        };
        object = lookup(*id)?;
    }
    None
}

/// The /Filter of a stream with a `/Crypt` filter, and the place of that in it.
fn crypt_filter<'a>(dict: &'a Dictionary, lookup: Lookup<'a>) -> Option<(&'a Object, usize)> {
    let is_crypt = |object: &Object| matches!(object, Object::Name(name) if name == b"Crypt");
    let filter = follow(dict.get(b"Filter").ok()?, lookup)?;
    let place = match filter {
        Object::Array(filters) => filters
            .iter()
            .take(MAX_FILTERS)
            .position(|filter| follow(filter, lookup).is_some_and(is_crypt)),
        filter => is_crypt(filter).then_some(0),
    };
    Some((filter, place?))
}

const PARAMS: &[u8] = b"DecodeParms";
const SHORT_PARAMS: &[u8] = b"DP";

/// The parameters of a stream's filters and their key: some viewers read the
/// short one too, and it counts if there is no other. `Some(None)` if there
/// are none, None if that is not known.
#[allow(clippy::type_complexity)]
fn filter_params<'a>(
    dict: &'a Dictionary,
    lookup: Lookup<'a>,
) -> Option<Option<(&'static [u8], &'a Object)>> {
    for key in [PARAMS, SHORT_PARAMS] {
        if let Ok(params) = dict.get(key) {
            match follow(params, lookup)? {
                Object::Null => {}
                params => return Some(Some((key, params))),
            }
        }
    }
    Some(None)
}

/// The crypt filters `/CF` defines.
fn crypt_filters(encrypt: &Dictionary) -> BTreeMap<Vec<u8>, Option<Method>> {
    let mut filters = BTreeMap::new();
    let Ok(defined) = encrypt.get(b"CF").and_then(Object::as_dict) else {
        return filters;
    };
    for (name, filter) in defined.iter() {
        let Ok(filter) = filter.as_dict() else {
            continue;
        };
        if filter.get(b"Type").is_ok() && !filter.has_type(b"CryptFilter") {
            continue;
        }
        let method = match filter.get(b"CFM").and_then(Object::as_name) {
            Ok(b"V2") => Some(Method::Rc4),
            Ok(b"AESV2") => Some(Method::Aes128),
            Ok(b"AESV3") => Some(Method::Aes256),
            Ok(b"Identity") | Err(_) => Some(Method::Identity),
            Ok(_) => None,
        };
        filters.insert(name.clone(), method);
    }
    filters
}

/// The ciphers of one object, each set up when first needed: a string may
/// be far shorter than the setup takes.
struct Ciphers<'a> {
    file_key: &'a [u8],
    id: ObjectId,
    made: [Option<Cipher>; 4],
}

enum Cipher {
    Identity,
    Rc4(Box<Rc4>),
    Aes(cipher::Decryptor),
    /// The file key is not of the size the method takes.
    Unusable,
}

impl Ciphers<'_> {
    fn get(&mut self, method: Method) -> &Cipher {
        let (file_key, id) = (self.file_key, self.id);
        self.made[method as usize].get_or_insert_with(|| {
            // Algorithm 1.
            let object_key = |salt: &[u8]| {
                let mut input = file_key.to_vec();
                input.extend_from_slice(&id.0.to_le_bytes()[..3]);
                input.extend_from_slice(&id.1.to_le_bytes());
                input.extend_from_slice(salt);
                md5(&input)[..(file_key.len() + 5).min(16)].to_vec()
            };
            match method {
                Method::Identity => Cipher::Identity,
                Method::Rc4 => Cipher::Rc4(Box::new(Rc4::new(&object_key(b"")))),
                Method::Aes128 => match object_key(b"sAlT") {
                    key if key.len() == 16 => Cipher::Aes(cipher::Decryptor::new(&key)),
                    _ => Cipher::Unusable,
                },
                // Algorithm 1.A.
                Method::Aes256 if file_key.len() == 32 => {
                    Cipher::Aes(cipher::Decryptor::new(file_key))
                }
                Method::Aes256 => Cipher::Unusable,
            }
        })
    }
}

impl Cipher {
    /// Decrypt `data` in place; false, leaving it, if that fails.
    fn apply(&self, data: &mut Vec<u8>) -> bool {
        match self {
            Cipher::Identity => true,
            Cipher::Rc4(rc4) => {
                rc4.apply(data);
                true
            }
            Cipher::Aes(aes) => aes.message(data),
            Cipher::Unusable => false,
        }
    }
}

#[cfg(test)]
pub(super) mod tests;
