//! The objects of a document: one for every cross-reference entry in use,
//! the members of its object streams, and stream data whose `/Length` was
//! only known once everything else was read.
//!
//! As in [`super::parse`], the result matches how documents were read
//! before, which was lax and in places costly:
//! - Every entry is read at its offset whatever its generation. An object is
//!   the copy that the entry with its number leads to; a copy that only
//!   another entry leads to (one left in use at offset 0 leads to the first
//!   object in the file) counts when there is no other. A member of an
//!   object stream never replaces an object read at an offset, and is
//!   kept only if the cross-reference sections place it in that stream (or
//!   do not place it at all).
//! - An object stream that cannot be read is dropped with all its members.
//! - A `/Length` that is a reference is resolved as the stream is read:
//!   from the object at that entry's offset, or from a member, by reading
//!   the whole object stream that holds it. If it does not resolve, the
//!   data is read after everything else, through the objects read by then.
//!
//! What differs is that the work is bounded per document. Every parse
//! spends from one [`Budget`]; object streams have their own allowance of
//! bytes, stored plus inflated; an offset is read again only when the
//! copy would be kept, and a `/Length` is resolved once however many
//! streams name it. Resolving a length that leads back to its own object stream,
//! or through more than [`MAX_DEPTH`] object streams, fails instead of
//! recursing without end.

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::model::{Dictionary, Object, ObjectId, Stream, Xref, XrefEntry};

use super::crypt::Decryptor;
use super::parse::{Budget, ParseError, Parser};
use super::{Limits, LoadError, inflate};

/// Bytes all object streams of one document may hold, stored plus
/// inflated, counting each time one is read to resolve a `/Length`. The
/// most of 2,328 documents took 2.2 MB.
pub(crate) const MAX_OBJSTM_BYTES: usize = 64 << 20;
/// How many object streams deep a `/Length` may be resolved.
pub(crate) const MAX_DEPTH: usize = 16;
/// References followed in a row to find a `/Length` read late.
const MAX_REFERENCES: usize = 128;

const OBJECT_STREAMS: Limits = Limits {
    bytes: "object stream bytes",
    rows: "object stream predictor rows",
};

/// The objects of a document.
#[derive(Default)]
pub(crate) struct Read {
    pub(crate) objects: BTreeMap<ObjectId, Object>,
    /// Bytes of [`MAX_OBJSTM_BYTES`] taken.
    pub(crate) objstm: usize,
    /// An object stream with an object that could not be read, though no
    /// newer copy of it takes its place.
    pub(crate) lost: Option<u32>,
    /// Whether an encrypted document was decrypted. If not, `objects` holds
    /// at most its encryption dictionary.
    pub(crate) opened: bool,
    /// Streams whose `/Length` does not lead to their end, read up to it.
    pub(crate) repaired: Vec<ObjectId>,
}

/// The objects of a document whose sections are `xref`, read from `buf`
/// (which starts at the document's `%PDF-`) within `budget`.
///
/// With `repair`, a stream whose `/Length` is wrong, missing or cannot be
/// found is read up to its `endstream`. Without, as before: wrong, it becomes
/// its dictionary alone, else it is empty.
pub(crate) fn read(
    buf: &[u8],
    xref: &Xref,
    repair: bool,
    budget: &mut Budget,
) -> Result<Read, LoadError> {
    let mut reader = Reader::new(buf, xref, None, repair);
    let mut read = Read::default();
    let mut unread = Vec::new();
    let mut seen = HashSet::new();
    let mut offsets = Vec::new();
    for entry in xref.entries.values() {
        if let XrefEntry::Normal { offset, .. } = *entry
            && offset as usize <= buf.len()
            && seen.insert(offset)
        {
            offsets.push(offset);
        }
    }
    // Copies that are not where the entry with their number leads wait for
    // the second round.
    let mut strays = Vec::new();
    // Objects that are where their entries lead but cannot be read. Another
    // copy would be out of date.
    let mut unreadable = HashSet::new();
    for round in 0..2 {
        let mut members = Vec::new();
        for offset in std::mem::take(&mut offsets) {
            let found = reader.object(offset as usize, None, budget);
            reader.check()?;
            let (id, mut object) = match found {
                Ok(found) => found,
                Err(ParseError::Budget) => return Err(LoadError::Budget("objects")),
                Err(_) => {
                    if repair && let Some(id) = reader.header(offset as usize, budget)? {
                        unreadable.insert(id);
                    }
                    continue;
                }
            };
            let repaired = reader.repaired;
            if read.objects.contains_key(&id) {
                continue;
            }
            let elsewhere = match xref.get(id.0) {
                Some(&XrefEntry::Normal { offset: own, .. }) => own != offset,
                Some(XrefEntry::Compressed { .. }) => true,
                _ => false,
            };
            if round == 0 && elsewhere {
                strays.push((id, offset));
                continue;
            }
            if let Object::Stream(stream) = &mut object {
                if stream.dict.has_type(b"ObjStm") {
                    let Some(found) = reader.object_stream(stream, budget)? else {
                        read.lost.get_or_insert(id.0);
                        continue;
                    };
                    for number in found.failed {
                        let current = match xref.get(number) {
                            Some(XrefEntry::Compressed { container, .. }) => *container == id.0,
                            entry => entry.is_none(),
                        };
                        // What a repaired one holds that no entry names was
                        // never read.
                        if current && !(repaired && xref.get(number).is_none()) {
                            read.lost.get_or_insert(id.0);
                        }
                    }
                    members.extend(found.objects.into_iter().filter(|(number, _)| {
                        match xref.get(*number) {
                            Some(XrefEntry::Compressed { container, .. }) => *container == id.0,
                            Some(XrefEntry::Normal { .. }) => !repair,
                            None => !xref.freed.contains(number),
                        }
                    }));
                } else if stream.content.is_empty() {
                    unread.push(id);
                }
            }
            if repaired {
                read.repaired.push(id);
            }
            read.objects.insert(id, object);
        }
        for (number, object) in members {
            read.objects.entry((number, 0)).or_insert(object);
        }
        strays.retain(|(id, _)| !read.objects.contains_key(id) && !unreadable.contains(id));
        offsets = strays.iter().map(|&(_, offset)| offset).collect();
    }
    for id in unread {
        if read_data(buf, &mut read.objects, id, repair, false, budget)? {
            read.repaired.push(id);
        }
    }
    read.objstm = MAX_OBJSTM_BYTES - reader.objstm_room;
    Ok(read)
}

/// [`read`] for a document whose `trailer` has an `/Encrypt`.
///
/// Encrypted documents were read by other rules, kept here: of several
/// copies of an object that entries with other numbers lead to the last one
/// counts, going by the headers alone; an object with a comment in its header
/// is not read (without `repair`); an object stream is read only for the
/// numbers that entries place in it, and its members replace objects read at
/// offsets; a `/Length` that does not resolve leaves the stream empty (without
/// `repair`); and an encryption dictionary must be an object of its own at an
/// offset.
///
/// One rule is not kept: an object used to end at the first `endobj` after
/// its header, which cut off a stream with those bytes in its data.
pub(crate) fn read_encrypted(
    buf: &[u8],
    xref: &Xref,
    trailer: &Dictionary,
    repair: bool,
    budget: &mut Budget,
) -> Result<Read, LoadError> {
    let mut offsets = BTreeMap::new();
    // Objects found where the entry with their number leads.
    let mut own = HashSet::new();
    // Numbers wanted from each object stream.
    let mut wanted: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
    let mut parser = Parser::new(buf, *budget);
    parser.lenient = repair;
    for (&number, entry) in &xref.entries {
        match *entry {
            XrefEntry::Normal { offset, .. } if offset as usize <= buf.len() => {
                match parser.header(offset as usize) {
                    Ok(Some(id)) => {
                        if id.0 == number {
                            own.insert(id);
                        }
                        if id.0 == number || !own.contains(&id) {
                            offsets.insert(id, offset as usize);
                        }
                    }
                    Ok(None) => {}
                    Err(_) => return Err(LoadError::Budget("objects")),
                }
            }
            XrefEntry::Compressed { container, .. } => {
                wanted.entry(container).or_default().push(number);
            }
            _ => {}
        }
    }
    *budget = parser.budget();

    let mut read = Read::default();
    let Ok(encrypt_id) = trailer.get(b"Encrypt").and_then(Object::as_reference) else {
        return Ok(read);
    };
    if offsets.is_empty() {
        return Err(LoadError::NoEntry);
    }
    let Some(&offset) = offsets.get(&encrypt_id) else {
        return Ok(read);
    };
    let mut parser = Parser::new(buf, *budget);
    parser.lenient = repair;
    let encrypt = parser.indirect_object(offset, Some(encrypt_id), &mut |_, _| None);
    *budget = parser.budget();
    let encrypt = match encrypt {
        Ok((_, encrypt)) => encrypt,
        Err(ParseError::Budget) => return Err(LoadError::Budget("objects")),
        Err(_) => return Ok(read),
    };
    let decryptor = match &encrypt {
        Object::Dictionary(encrypt) => Decryptor::new(encrypt, trailer)?,
        _ => None,
    };
    let Some(decryptor) = decryptor else {
        read.objects.insert(encrypt_id, encrypt);
        return Ok(read);
    };
    read.opened = true;
    offsets.remove(&encrypt_id);

    let mut reader = Reader::new(buf, xref, Some(&decryptor), repair);
    let objects = &mut read.objects;
    // Streams to decrypt once the objects that say how are read.
    let mut waiting = Vec::new();
    for (id, offset) in offsets {
        let found = reader.object(offset, Some(id), budget);
        reader.check()?;
        match found {
            Ok((_, mut object)) => {
                if reader.repaired {
                    read.repaired.push(id);
                }
                match &object {
                    // Its length may be among the objects not read yet.
                    Object::Stream(stream) if repair && is_unread(stream) => waiting.push(id),
                    Object::Stream(stream)
                        if !wanted.contains_key(&id.0) && decryptor.needs_lookup(stream) =>
                    {
                        waiting.push(id);
                    }
                    _ => {
                        decryptor.decrypt(id, &mut object, &|_| None);
                    }
                }
                objects.insert(id, object);
            }
            Err(ParseError::Budget) => return Err(LoadError::Budget("objects")),
            Err(_) => {}
        }
    }
    let mut replaced = HashSet::new();
    for (container, numbers) in wanted {
        let Some(Object::Stream(stream)) = objects.get_mut(&(container, 0)) else {
            continue;
        };
        // One that does not inflate stays as it is.
        let mut inflated = stream.clone();
        let mut members = HashMap::new();
        if reader.inflate(&mut inflated)? {
            if let Some(found) = reader.members(&inflated, budget)? {
                members.extend(found.objects);
            }
            *stream = inflated;
        }
        for number in numbers {
            match members.remove(&number) {
                Some(object) => {
                    objects.insert((number, 0), object);
                    replaced.insert((number, 0));
                }
                None => {
                    read.lost.get_or_insert(container);
                }
            }
        }
    }
    read.repaired.retain(|id| !replaced.contains(id));
    for id in waiting {
        if let Some(Object::Stream(stream)) = objects.get(&id)
            && is_unread(stream)
            && read_data(buf, objects, id, repair, decryptor.in_blocks(), budget)?
        {
            read.repaired.push(id);
        }
        // A member may have taken its place, which is never a stream.
        if let Some(Object::Stream(_)) = objects.get(&id)
            && let Some(mut object) = objects.remove(&id)
        {
            // One that is listed but could not be read is not null.
            decryptor.decrypt(id, &mut object, &|id| {
                let is_listed = || match xref.get(id.0) {
                    Some(XrefEntry::Normal { offset, generation }) => {
                        *offset > 0 && *generation == id.1
                    }
                    Some(XrefEntry::Compressed { .. }) => id.1 == 0,
                    _ => false,
                };
                objects
                    .get(&id)
                    .or_else(|| (!is_listed()).then_some(&Object::Null))
            });
            objects.insert(id, object);
        }
    }
    objects.remove(&encrypt_id);
    read.objstm = MAX_OBJSTM_BYTES - reader.objstm_room;
    Ok(read)
}

/// The numbers of the objects that each of the object streams `containers`
/// lists; None for one that cannot be read.
pub(crate) fn member_numbers(
    buf: &[u8],
    xref: &Xref,
    containers: &[u32],
    decryptor: Option<&Decryptor>,
    budget: &mut Budget,
) -> Result<Vec<Option<Vec<u32>>>, LoadError> {
    let mut reader = Reader::new(buf, xref, decryptor, true);
    let mut all = Vec::new();
    for &container in containers {
        let mut numbers = None;
        if let Some(mut stream) = reader.container(container, budget)
            && reader.inflate(&mut stream)?
            && let Some((_, index)) = member_index(&stream)
        {
            // An index in it has 16 bits; one more shows that there are too
            // many. Each number comes with an offset.
            let words = index.split_whitespace().take((2 << 16) + 2);
            let words: Option<Vec<u32>> = words.map(|word| word.parse().ok()).collect();
            numbers = words.map(|words| words.into_iter().step_by(2).collect());
        }
        reader.check()?;
        all.push(numbers);
    }
    Ok(all)
}

/// Where the objects of an inflated object stream start, and the index
/// before them.
fn member_index(stream: &Stream) -> Option<(usize, &str)> {
    let first = stream.dict.get(b"First").and_then(Object::as_i64).ok()?;
    let first = usize::try_from(first).ok()?;
    let index = std::str::from_utf8(stream.content.get(..first)?).ok()?;
    stream.dict.get(b"N").and_then(Object::as_i64).ok()?;
    Some((first, index))
}

/// Read the data of the stream `id` from where it starts, now that the
/// objects its `/Length` may name are all read. Whether it was repaired.
fn read_data(
    buf: &[u8],
    objects: &mut BTreeMap<ObjectId, Object>,
    id: ObjectId,
    repair: bool,
    blocks: bool,
    budget: &mut Budget,
) -> Result<bool, LoadError> {
    let Some(Object::Stream(stream)) = objects.get(&id) else {
        return Ok(false);
    };
    let mut length = stream.dict.get(b"Length").ok();
    let mut followed = 0;
    while let Some(Object::Reference(target)) = length {
        length = objects.get(target).filter(|_| followed < MAX_REFERENCES);
        followed += 1;
    }
    let length = length.and_then(|length| length.as_i64().ok());
    let Some(Object::Stream(stream)) = objects.get_mut(&id) else {
        return Ok(false);
    };
    if repair {
        return fill(buf, stream, length, blocks, budget);
    }
    let (Some(length), Some(start)) = (length, stream.start_position) else {
        return Ok(false);
    };
    let Some(end) = usize::try_from(length)
        .ok()
        .and_then(|length| start.checked_add(length))
        .filter(|&end| end <= buf.len())
    else {
        return Ok(false);
    };
    set_data(buf, stream, start, end, budget)?;
    Ok(false)
}

/// Whether a stream has only where its data starts.
fn is_unread(stream: &Stream) -> bool {
    stream.content.is_empty() && stream.start_position.is_some()
}

/// Read the data of a stream that has only where it starts, up to its end.
/// Whether `length` did not lead there.
fn fill(
    buf: &[u8],
    stream: &mut Stream,
    length: Option<i64>,
    blocks: bool,
    budget: &mut Budget,
) -> Result<bool, LoadError> {
    let Some(start) = stream.start_position.filter(|_| is_unread(stream)) else {
        return Ok(false);
    };
    let mut parser = Parser::new(buf, *budget);
    parser.blocks = blocks;
    let found = parser.stream_end(start, length);
    *budget = parser.budget();
    let (end, repaired) = found.map_err(|_| LoadError::Budget("objects"))?;
    set_data(buf, stream, start, end, budget)?;
    Ok(repaired)
}

fn set_data(
    buf: &[u8],
    stream: &mut Stream,
    start: usize,
    end: usize,
    budget: &mut Budget,
) -> Result<(), LoadError> {
    budget.bytes = budget
        .bytes
        .checked_sub((end - start) as u64)
        .ok_or(LoadError::Budget("objects"))?;
    stream.set_content(buf[start..end].to_vec());
    Ok(())
}

/// What an object stream holds.
struct Members {
    /// In the order its index lists them, a later one replacing an earlier
    /// one with the same number.
    objects: Vec<(u32, Object)>,
    /// Numbers listed with something that is not an object.
    failed: Vec<u32>,
}

struct Reader<'a> {
    buf: &'a [u8],
    xref: &'a Xref,
    /// For the object streams of an encrypted document.
    decryptor: Option<&'a Decryptor>,
    /// What is left of [`MAX_OBJSTM_BYTES`].
    objstm_room: usize,
    /// `/Length` references resolved so far.
    lengths: HashMap<ObjectId, Option<i64>>,
    /// The integer members of object streams read to resolve a `/Length`,
    /// or None for one that could not be read.
    containers: HashMap<u32, Option<HashMap<u32, i64>>>,
    /// Object streams being read to resolve a `/Length`, outermost first.
    open: Vec<u32>,
    /// Why the document cannot be read, found while resolving a length.
    failed: Option<LoadError>,
    /// See [`Parser::repair`].
    repair: bool,
    /// Whether the last object read is a stream that was repaired.
    repaired: bool,
}

impl<'a> Reader<'a> {
    fn new(buf: &'a [u8], xref: &'a Xref, decryptor: Option<&'a Decryptor>, repair: bool) -> Self {
        Reader {
            buf,
            xref,
            decryptor,
            objstm_room: MAX_OBJSTM_BYTES,
            lengths: HashMap::new(),
            containers: HashMap::new(),
            open: Vec::new(),
            failed: None,
            repair,
            repaired: false,
        }
    }

    fn check(&mut self) -> Result<(), LoadError> {
        self.failed.take().map_or(Ok(()), Err)
    }

    fn fail(&mut self, why: LoadError) {
        self.failed.get_or_insert(why);
    }

    /// The object at `offset`, resolving its `/Length` if it names one.
    fn object(
        &mut self,
        offset: usize,
        expected: Option<ObjectId>,
        budget: &mut Budget,
    ) -> Result<(ObjectId, Object), ParseError> {
        let mut parser = Parser::new(self.buf, *budget);
        parser.repair = self.repair;
        parser.lenient = self.repair;
        parser.blocks = self.in_blocks();
        let mut found =
            parser.indirect_object(offset, expected, &mut |id, budget| self.length(id, budget));
        *budget = parser.budget();
        self.repaired = parser.repaired;
        // The objects in an object stream are wanted before every length can
        // be known.
        if self.repair
            && let Ok((_, Object::Stream(stream))) = &mut found
            && stream.dict.has_type(b"ObjStm")
        {
            match fill(self.buf, stream, None, self.in_blocks(), budget) {
                Ok(repaired) => self.repaired |= repaired,
                Err(_) => return Err(ParseError::Budget),
            }
        }
        found
    }

    /// The number and generation of the object at `offset`, if one starts
    /// there.
    fn header(&self, offset: usize, budget: &mut Budget) -> Result<Option<ObjectId>, LoadError> {
        let mut parser = Parser::new(self.buf, *budget);
        parser.lenient = true;
        let header = parser.header(offset);
        *budget = parser.budget();
        header.map_err(|_| LoadError::Budget("objects"))
    }

    fn in_blocks(&self) -> bool {
        self.decryptor.is_some_and(Decryptor::in_blocks)
    }

    /// The value of `id` if it is an integer.
    fn length(&mut self, id: ObjectId, budget: &mut Budget) -> Option<i64> {
        if self.failed.is_some() {
            return None;
        }
        if let Some(&known) = self.lengths.get(&id) {
            return known;
        }
        let found = match *self.xref.get(id.0)? {
            XrefEntry::Compressed { container, .. } => self.member(container, id, budget),
            XrefEntry::Normal { offset, generation } if generation == id.1 => {
                let offset = offset as usize;
                if offset > self.buf.len() {
                    return None;
                }
                // An integer has no length of its own, so whatever lengths
                // the object there names cannot make it one.
                let mut parser = Parser::new(self.buf, *budget);
                parser.lenient = self.repair;
                let found = parser.indirect_object(offset, Some(id), &mut |_, _| None);
                *budget = parser.budget();
                match found {
                    Ok((_, object)) => object.as_i64().ok(),
                    Err(ParseError::Budget) => {
                        self.fail(LoadError::Budget("objects"));
                        None
                    }
                    Err(_) => None,
                }
            }
            _ => None,
        };
        self.lengths.insert(id, found);
        found
    }

    /// The value of `id`, in the object stream `container`, if it is an
    /// integer.
    fn member(&mut self, container: u32, id: ObjectId, budget: &mut Budget) -> Option<i64> {
        if id.1 != 0 {
            return None;
        }
        if !self.containers.contains_key(&container) {
            if self.open.contains(&container) || self.open.len() >= MAX_DEPTH {
                return None;
            }
            self.open.push(container);
            let integers = self.integers(container, budget);
            self.open.pop();
            self.containers.insert(container, integers);
        }
        self.containers[&container].as_ref()?.get(&id.0).copied()
    }

    /// The object stream `container`, decrypted but not inflated.
    fn container(&mut self, container: u32, budget: &mut Budget) -> Option<Stream> {
        let &XrefEntry::Normal { offset, generation } = self.xref.get(container)? else {
            return None;
        };
        if generation != 0 || offset as usize > self.buf.len() {
            return None;
        }
        let found = self.object(offset as usize, Some((container, 0)), budget);
        if let Err(ParseError::Budget) = found {
            self.fail(LoadError::Budget("objects"));
        }
        let (id, mut object) = found.ok()?;
        if let Some(decryptor) = self.decryptor
            && !decryptor.decrypt(id, &mut object, &|_| None)
        {
            return None;
        }
        match object {
            Object::Stream(stream) => Some(stream),
            _ => None,
        }
    }

    /// The integer members of the object stream `container`.
    fn integers(&mut self, container: u32, budget: &mut Budget) -> Option<HashMap<u32, i64>> {
        let mut stream = self.container(container, budget)?;
        match self.object_stream(&mut stream, budget) {
            Ok(members) => Some(
                members?
                    .objects
                    .into_iter()
                    .filter_map(|(number, object)| Some((number, object.as_i64().ok()?)))
                    .collect(),
            ),
            Err(why) => {
                self.fail(why);
                None
            }
        }
    }

    /// Inflate an object stream in place and read its members; None if it
    /// cannot be read.
    fn object_stream(
        &mut self,
        stream: &mut Stream,
        budget: &mut Budget,
    ) -> Result<Option<Members>, LoadError> {
        if self.inflate(stream)? {
            self.members(stream, budget)
        } else {
            Ok(None)
        }
    }

    /// Inflate an object stream in place; false if it cannot be, which
    /// leaves it without data.
    fn inflate(&mut self, stream: &mut Stream) -> Result<bool, LoadError> {
        // The stored bytes count too, so that streams inflating to nothing
        // are not free.
        let stored = stream.content.len();
        self.objstm_room = self
            .objstm_room
            .checked_sub(stored)
            .ok_or(LoadError::Budget(OBJECT_STREAMS.bytes))?;
        let inflated = if stream.dict.get(b"Filter").is_ok() {
            inflate(stream, self.repair, &mut self.objstm_room, OBJECT_STREAMS)
        } else {
            // Charged already: only drop its parameters and fix /Length.
            inflate(stream, self.repair, &mut stored.clone(), OBJECT_STREAMS)
        };
        match inflated {
            Ok(()) => Ok(true),
            Err(why @ LoadError::Budget(_)) => Err(why),
            Err(_) => Ok(false),
        }
    }

    /// The members of an inflated object stream, as [`Self::object_stream`]
    /// gives them.
    fn members(&self, stream: &Stream, budget: &mut Budget) -> Result<Option<Members>, LoadError> {
        let content = &stream.content;
        if content.is_empty() {
            return Ok(Some(Members {
                objects: Vec::new(),
                failed: Vec::new(),
            }));
        }
        let Some((first, index)) = member_index(stream) else {
            return Ok(None);
        };
        let last = content.trim_ascii_end().len();
        let mut parser = Parser::new(content, *budget);
        parser.lenient = self.repair;
        let mut members = Vec::new();
        let mut failed = Vec::new();
        let mut numbers = index.split_whitespace().map(|n| n.parse::<u32>().ok());
        while let (Some(number), Some(offset)) = (numbers.next(), numbers.next()) {
            let (Some(number), Some(offset)) = (number, offset) else {
                continue;
            };
            // Wrapping only on 32-bit targets, as before.
            let at = first.wrapping_add(offset as usize);
            if at >= content.len() {
                continue;
            }
            match parser.member(at) {
                Ok(object) => members.push((number, object)),
                Err(ParseError::Budget) => return Err(LoadError::Budget("objects")),
                // Nothing but whitespace, which `last` is the end of, is no
                // object that could be lost.
                Err(_) if at >= last => {}
                Err(_) => failed.push(number),
            }
        }
        *budget = parser.budget();
        // Keep the last of each number, in index order.
        let mut last = HashMap::new();
        for (i, (number, _)) in members.iter().enumerate() {
            last.insert(*number, i);
        }
        let mut i = 0;
        members.retain(|(number, _)| {
            i += 1;
            last[number] == i - 1
        });
        Ok(Some(Members {
            objects: members,
            failed,
        }))
    }
}

#[cfg(test)]
pub(super) mod tests;
