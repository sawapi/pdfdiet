//! What a document is made of: objects, and what they are known by.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;

/// An object's number and generation.
pub(crate) type ObjectId = (u32, u16);

/// The entry or object asked for is missing, or is of another type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Absent;

pub(crate) type Result<T> = std::result::Result<T, Absent>;

#[derive(Clone, PartialEq)]
pub(crate) enum Object {
    Null,
    Boolean(bool),
    Integer(i64),
    Real(f64),
    Name(Vec<u8>),
    String(Vec<u8>, StringFormat),
    Array(Vec<Object>),
    Dictionary(Dictionary),
    Stream(Stream),
    Reference(ObjectId),
}

/// How a string is written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StringFormat {
    Literal,
    Hexadecimal,
}

impl Object {
    #[cfg(test)]
    pub(crate) fn string_literal(text: impl Into<Vec<u8>>) -> Self {
        Object::String(text.into(), StringFormat::Literal)
    }

    pub(crate) fn as_bool(&self) -> Result<bool> {
        match self {
            Object::Boolean(value) => Ok(*value),
            _ => Err(Absent),
        }
    }

    pub(crate) fn as_i64(&self) -> Result<i64> {
        match self {
            Object::Integer(value) => Ok(*value),
            _ => Err(Absent),
        }
    }

    pub(crate) fn as_name(&self) -> Result<&[u8]> {
        match self {
            Object::Name(name) => Ok(name),
            _ => Err(Absent),
        }
    }

    pub(crate) fn as_str(&self) -> Result<&[u8]> {
        match self {
            Object::String(text, _) => Ok(text),
            _ => Err(Absent),
        }
    }

    pub(crate) fn as_reference(&self) -> Result<ObjectId> {
        match self {
            Object::Reference(id) => Ok(*id),
            _ => Err(Absent),
        }
    }

    pub(crate) fn as_array(&self) -> Result<&Vec<Object>> {
        match self {
            Object::Array(items) => Ok(items),
            _ => Err(Absent),
        }
    }

    pub(crate) fn as_dict(&self) -> Result<&Dictionary> {
        match self {
            Object::Dictionary(dict) => Ok(dict),
            _ => Err(Absent),
        }
    }

    #[cfg(test)]
    pub(crate) fn as_stream(&self) -> Result<&Stream> {
        match self {
            Object::Stream(stream) => Ok(stream),
            _ => Err(Absent),
        }
    }
}

/// Short, close to how it is written in a file.
impl fmt::Debug for Object {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Object::Null => f.write_str("null"),
            Object::Boolean(value) => write!(f, "{value}"),
            Object::Integer(value) => write!(f, "{value}"),
            Object::Real(value) => write!(f, "{value:?}"),
            Object::Name(name) => write!(f, "/{}", name.escape_ascii()),
            Object::String(text, StringFormat::Literal) => write!(f, "({})", text.escape_ascii()),
            Object::String(text, StringFormat::Hexadecimal) => {
                write!(f, "<{}>", text.escape_ascii())
            }
            Object::Array(items) => f.debug_list().entries(items).finish(),
            Object::Dictionary(dict) => dict.fmt(f),
            Object::Stream(stream) => stream.fmt(f),
            Object::Reference((number, generation)) => write!(f, "{number} {generation} R"),
        }
    }
}

macro_rules! object_from {
    ($($from:ty => |$value:ident| $object:expr;)+) => {
        $(impl From<$from> for Object {
            fn from($value: $from) -> Self {
                $object
            }
        })+
    };
}

object_from! {
    i32 => |value| Object::Integer(value.into());
    u32 => |value| Object::Integer(value.into());
    i64 => |value| Object::Integer(value);
    &str => |name| Object::Name(name.into());
    Vec<Object> => |items| Object::Array(items);
    Dictionary => |dict| Object::Dictionary(dict);
    Stream => |stream| Object::Stream(stream);
    ObjectId => |id| Object::Reference(id);
}

/// Entries in the order they were set in. Two are equal if they have the
/// same entries in any order.
#[derive(Clone, Default)]
pub(crate) struct Dictionary {
    entries: Vec<(Vec<u8>, Object)>,
    /// Where each key is, once there were more than [`FEW`]. In a box, as every
    /// object is as large as the largest kind.
    #[allow(clippy::box_collection)]
    places: Option<Box<HashMap<Vec<u8>, u32>>>,
}

/// Up to this many keys are looked through one by one. Almost no dictionary
/// has more, but one with a million must not take the square of that.
const FEW: usize = 16;

impl Dictionary {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    fn place(&self, key: &[u8]) -> Option<usize> {
        match &self.places {
            Some(places) => places.get(key).map(|&place| place as usize),
            None => self.entries.iter().position(|(k, _)| k == key),
        }
    }

    pub(crate) fn has(&self, key: &[u8]) -> bool {
        self.place(key).is_some()
    }

    pub(crate) fn get(&self, key: &[u8]) -> Result<&Object> {
        let place = self.place(key).ok_or(Absent)?;
        Ok(&self.entries[place].1)
    }

    #[cfg(test)]
    pub(crate) fn get_mut(&mut self, key: &[u8]) -> Result<&mut Object> {
        let place = self.place(key).ok_or(Absent)?;
        Ok(&mut self.entries[place].1)
    }

    /// Set an entry, in the place of the one with the same key or as the last.
    pub(crate) fn set(&mut self, key: impl Into<Vec<u8>>, value: impl Into<Object>) {
        let (key, value) = (key.into(), value.into());
        if let Some(place) = self.place(&key) {
            self.entries[place].1 = value;
            return;
        }
        if let Some(places) = &mut self.places {
            places.insert(key.clone(), self.entries.len() as u32);
        }
        self.entries.push((key, value));
        if self.places.is_none() && self.entries.len() > FEW {
            let keys = self.entries.iter().map(|(key, _)| key.clone());
            self.places = Some(Box::new(keys.zip(0..).collect()));
        }
    }

    /// Give back the room for more entries.
    pub(crate) fn shrink_to_fit(&mut self) {
        self.entries.shrink_to_fit();
    }

    #[cfg(test)]
    pub(crate) fn capacity(&self) -> usize {
        self.entries.capacity()
    }

    /// Take out an entry. The last one takes its place.
    pub(crate) fn remove(&mut self, key: &[u8]) -> Option<Object> {
        let place = self.place(key)?;
        let (_, value) = self.entries.swap_remove(place);
        if let Some(places) = &mut self.places {
            places.remove(key);
            if let Some((moved, _)) = self.entries.get(place) {
                *places.get_mut(moved)? = place as u32;
            }
        }
        Some(value)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether `/Type` is `name`.
    pub(crate) fn has_type(&self, name: &[u8]) -> bool {
        self.get(b"Type").and_then(Object::as_name) == Ok(name)
    }

    pub(crate) fn has_subtype(&self, name: &[u8]) -> bool {
        self.get(b"Subtype").and_then(Object::as_name) == Ok(name)
    }

    pub(crate) fn iter(&self) -> impl DoubleEndedIterator<Item = (&Vec<u8>, &Object)> {
        self.entries.iter().map(|(key, value)| (key, value))
    }

    pub(crate) fn iter_mut(&mut self) -> impl Iterator<Item = (&Vec<u8>, &mut Object)> {
        self.entries.iter_mut().map(|(key, value)| (&*key, value))
    }
}

impl PartialEq for Dictionary {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && self.iter().all(|(key, value)| other.get(key) == Ok(value))
    }
}

impl fmt::Debug for Dictionary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let entries = self
            .iter()
            .map(|(key, value)| (key.escape_ascii().to_string(), value));
        f.debug_map().entries(entries).finish()
    }
}

/// A stream object. Its data is as in the file, with the filters applied.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Stream {
    pub(crate) dict: Dictionary,
    pub(crate) content: Vec<u8>,
    /// Whether it may be compressed at the end if it has no filter. Not if
    /// that was tried already.
    pub(crate) allows_compression: bool,
    /// Where its data starts in the file, for one that is not read yet.
    pub(crate) start_position: Option<usize>,
}

impl Stream {
    pub(crate) fn new(dict: Dictionary, content: Vec<u8>) -> Self {
        let mut stream = Stream {
            dict,
            content: Vec::new(),
            allows_compression: true,
            start_position: None,
        };
        stream.set_content(content);
        stream
    }

    /// One whose data, at `start`, could not be read yet.
    pub(crate) fn unread(dict: Dictionary, start: usize) -> Self {
        Stream {
            dict,
            content: Vec::new(),
            allows_compression: true,
            start_position: Some(start),
        }
    }

    /// Replace the data, and `/Length` with it.
    pub(crate) fn set_content(&mut self, content: Vec<u8>) {
        self.dict.set("Length", content.len() as i64);
        self.content = content;
    }
}

/// Where the cross-reference sections say that objects are.
#[derive(Clone, Debug, Default)]
pub(crate) struct Xref {
    pub(crate) entries: BTreeMap<u32, XrefEntry>,
    /// Numbers of objects that were deleted: older entries for them do not
    /// count.
    pub(crate) freed: HashSet<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum XrefEntry {
    Normal {
        offset: u32,
        generation: u16,
    },
    /// The object is a member of the object stream `container`.
    Compressed {
        container: u32,
        index: u16,
    },
}

impl Xref {
    pub(crate) fn get(&self, number: u32) -> Option<&XrefEntry> {
        self.entries.get(&number)
    }

    pub(crate) fn insert(&mut self, number: u32, entry: XrefEntry) {
        self.entries.insert(number, entry);
    }

    /// Add the entries of an older section. Those here win.
    pub(crate) fn merge(&mut self, older: Xref) {
        for (number, entry) in older.entries {
            if !self.freed.contains(&number) {
                self.entries.entry(number).or_insert(entry);
            }
        }
        self.freed.extend(older.freed);
    }

    /// Add the entries for what this section hides from old readers, which
    /// it lists as deleted.
    pub(crate) fn merge_hidden(&mut self, hidden: Xref) {
        self.freed
            .retain(|number| !hidden.entries.contains_key(number));
        self.merge(hidden);
    }

    pub(crate) fn max_id(&self) -> u32 {
        self.entries.keys().next_back().copied().unwrap_or(0)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Document {
    pub(crate) version: String,
    /// The comment after the header that marks the file as binary.
    pub(crate) binary_mark: Vec<u8>,
    pub(crate) trailer: Dictionary,
    pub(crate) reference_table: Xref,
    pub(crate) objects: BTreeMap<ObjectId, Object>,
    /// The largest number given to an object added.
    #[cfg(test)]
    pub(crate) max_id: u32,
    /// Whether it was encrypted, and is not any more.
    pub(crate) decrypted: bool,
}

/// References followed in a row to get to an object. Documents with more are
/// not read, see [`Document::has_long_chain`].
const MAX_REFERENCES: usize = 16;
/// Levels of the page tree gone down.
const MAX_LEVELS: usize = 256;

impl Document {
    pub(crate) fn new() -> Self {
        Document {
            version: "1.4".into(),
            binary_mark: vec![0xbb, 0xad, 0xc0, 0xde],
            trailer: Dictionary::new(),
            reference_table: Xref::default(),
            objects: BTreeMap::new(),
            #[cfg(test)]
            max_id: 0,
            decrypted: false,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_version(version: &str) -> Self {
        Document {
            version: version.into(),
            ..Self::new()
        }
    }

    /// A number not in use, nor given before.
    #[cfg(test)]
    pub(crate) fn new_object_id(&mut self) -> ObjectId {
        let last = self.objects.keys().next_back().map_or(0, |id| id.0);
        self.max_id = self.max_id.max(last) + 1;
        (self.max_id, 0)
    }

    #[cfg(test)]
    pub(crate) fn add_object(&mut self, object: impl Into<Object>) -> ObjectId {
        let id = self.new_object_id();
        self.objects.insert(id, object.into());
        id
    }

    /// The last of the references that lead from `id` to an object that is
    /// none.
    pub(crate) fn follow(&self, mut id: ObjectId) -> Result<ObjectId> {
        for _ in 0..=MAX_REFERENCES {
            match self.objects.get(&id).ok_or(Absent)? {
                Object::Reference(next) => id = *next,
                _ => return Ok(id),
            }
        }
        Err(Absent)
    }

    /// Whether something is behind more references than are followed. It would
    /// count as missing. (What is in a ring leads nowhere.)
    pub(crate) fn has_long_chain(&self) -> bool {
        let next = |id: &ObjectId| match self.objects.get(id) {
            Some(Object::Reference(next)) => Some(*next),
            _ => None,
        };
        // How many references there are from each to the end, 0 in a ring.
        let mut known: HashMap<ObjectId, usize> = HashMap::new();
        for id in self.objects.keys() {
            let mut way = Vec::new();
            let mut at = *id;
            let mut length = loop {
                if let Some(&length) = known.get(&at) {
                    // Also if this is on the way itself.
                    break length;
                }
                let Some(to) = next(&at) else { break 0 };
                known.insert(at, 0);
                way.push(at);
                at = to;
            };
            let is_ring = length == 0 && next(&at).is_some();
            for id in way.into_iter().rev().filter(|_| !is_ring) {
                length += 1;
                if length > MAX_REFERENCES {
                    return true;
                }
                known.insert(id, length);
            }
        }
        false
    }

    /// The object `id`, or what it leads to if it is a reference itself.
    pub(crate) fn get_object(&self, id: ObjectId) -> Result<&Object> {
        self.objects.get(&self.follow(id)?).ok_or(Absent)
    }

    /// Like [`Self::get_object`].
    #[cfg(test)]
    pub(crate) fn get_object_mut(&mut self, id: ObjectId) -> Result<&mut Object> {
        let id = self.follow(id)?;
        self.objects.get_mut(&id).ok_or(Absent)
    }

    pub(crate) fn get_dictionary(&self, id: ObjectId) -> Result<&Dictionary> {
        self.get_object(id)?.as_dict()
    }

    pub(crate) fn catalog(&self) -> Result<&Dictionary> {
        self.get_dictionary(self.trailer.get(b"Root")?.as_reference()?)
    }

    /// Write names in place of references to them, and the numbers that are
    /// looked at like names (which kind of pattern or font it is). What looks
    /// for objects of some type needs no care for these then.
    pub(crate) fn inline_names(&mut self) {
        /// Longer names are no keywords, and could take much room.
        const MAX_NAME: usize = 40;
        let mut names = HashMap::new();
        let mut numbers = HashMap::new();
        for (&id, object) in &self.objects {
            match object {
                Object::Name(name) if name.len() <= MAX_NAME => names.insert(id, object.clone()),
                Object::Integer(_) => numbers.insert(id, object.clone()),
                _ => None,
            };
        }
        if names.is_empty() && numbers.is_empty() {
            return;
        }
        for object in self.objects.values_mut() {
            // An object that is a reference stays: not all readers follow it,
            // and they would find the name then.
            if !matches!(object, Object::Reference(_)) {
                inline_names(object, &names, &numbers);
            }
        }
    }

    /// The pages in order, as readers find them: whatever the tree has that is
    /// not a node, even if it does not say that it is a page.
    pub(crate) fn pages(&self) -> Pages {
        let mut pages = Pages {
            ids: Vec::new(),
            is_sure: true,
        };
        let root = self.catalog().and_then(|catalog| catalog.get(b"Pages"));
        let Ok(root) = root.and_then(Object::as_reference) else {
            pages.is_sure = false;
            return pages;
        };
        // The nodes on the way down, with what is left of their kids.
        let mut levels = Vec::new();
        let enter = |levels: &mut Vec<_>, node| match self.kids(node) {
            Ok(kids) if levels.len() <= MAX_LEVELS => {
                levels.push((node, kids.iter()));
                true
            }
            _ => false,
        };
        pages.is_sure &= enter(&mut levels, root);
        // A tree that contains itself has to end.
        let mut steps = self.objects.len();
        while let Some((parent, kids)) = levels.last_mut() {
            let (parent, Some(kid)) = (*parent, kids.next()) else {
                levels.pop();
                continue;
            };
            let Some(left) = steps.checked_sub(1) else {
                pages.is_sure = false;
                break;
            };
            steps = left;
            let id = match kid {
                Object::Reference(id) => *id,
                Object::Null => continue,
                // A page or node without a number.
                _ => {
                    pages.is_sure = false;
                    continue;
                }
            };
            let Ok(node) = self.get_dictionary(id) else {
                continue;
            };
            let is_page = node.has_type(b"Page") || !node.has(b"Kids");
            // Some readers look for what a page inherits on the way down, and
            // we on the way up.
            if !node.has(b"Resources") && node.get(b"Parent") != Ok(&Object::Reference(parent)) {
                pages.is_sure = false;
            }
            if is_page {
                pages.ids.push(id);
            } else {
                pages.is_sure &= enter(&mut levels, id);
            }
        }
        pages
    }

    /// Whether there is a page that says that it is one.
    pub(crate) fn has_page(&self) -> bool {
        let is_page = |id: &ObjectId| {
            let page = self.get_dictionary(*id);
            page.is_ok_and(|page| page.has_type(b"Page"))
        };
        self.pages().ids.iter().any(is_page)
    }

    fn kids(&self, node: ObjectId) -> Result<&Vec<Object>> {
        match self.get_dictionary(node)?.get(b"Kids")? {
            Object::Reference(id) => self.get_object(*id)?,
            kids => kids,
        }
        .as_array()
    }

    /// The resources of a page, and those of the nodes above it, nearest
    /// first. None if `step`, called for each of them, returns that.
    pub(crate) fn page_resources(
        &self,
        page: ObjectId,
        mut step: impl FnMut() -> Option<()>,
    ) -> Option<Vec<&Dictionary>> {
        let mut found = Vec::new();
        let mut seen = HashSet::new();
        let mut next = Ok(page);
        while let Ok(id) = next
            && seen.insert(id)
            && let Ok(node) = self.get_dictionary(id)
        {
            step()?;
            found.extend(match node.get(b"Resources") {
                Ok(Object::Reference(id)) => self.get_dictionary(*id),
                resources => resources.and_then(Object::as_dict),
            });
            next = node.get(b"Parent").and_then(Object::as_reference);
        }
        Some(found)
    }
}

fn inline_names(
    object: &mut Object,
    names: &HashMap<ObjectId, Object>,
    numbers: &HashMap<ObjectId, Object>,
) {
    match object {
        Object::Reference(id) => {
            if let Some(name) = names.get(id) {
                *object = name.clone();
            }
        }
        Object::Array(items) => {
            for item in items {
                inline_names(item, names, numbers);
            }
        }
        Object::Dictionary(dict) | Object::Stream(Stream { dict, .. }) => {
            for (key, value) in dict.iter_mut() {
                match value {
                    Object::Reference(id) if key == b"PatternType" || key == b"Flags" => {
                        if let Some(number) = numbers.get(id) {
                            *value = number.clone();
                        }
                    }
                    _ => inline_names(value, names, numbers),
                }
            }
        }
        _ => {}
    }
}

/// Call `f` for every dictionary in `object`, itself included. (Objects nest no
/// deeper than the loader reads them.)
pub(crate) fn each_dict<'a>(object: &'a Object, f: &mut impl FnMut(&'a Dictionary)) {
    let dict = match object {
        Object::Array(items) => return items.iter().for_each(|o| each_dict(o, f)),
        Object::Dictionary(dict) => dict,
        Object::Stream(stream) => &stream.dict,
        _ => return,
    };
    f(dict);
    dict.iter().for_each(|(_, o)| each_dict(o, f));
}

/// The pages of a document.
pub(crate) struct Pages {
    pub(crate) ids: Vec<ObjectId>,
    /// Whether readers find no others, and the same resources for them. Not if
    /// the tree is broken.
    pub(crate) is_sure: bool,
}

/// A [`Dictionary`] with these entries.
#[cfg(test)]
macro_rules! dictionary {
    ($($key:expr => $value:expr),* $(,)?) => {{
        #[allow(unused_mut)]
        let mut dict = $crate::model::Dictionary::new();
        $(dict.set($key, $value);)*
        dict
    }};
}
#[cfg(test)]
pub(crate) use dictionary;

#[cfg(test)]
pub(crate) mod tests;
