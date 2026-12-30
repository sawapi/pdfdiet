//! Bounds on the work done for untrusted input: stream inflation, content
//! parsing and form recursion.

use crate::filters;
use crate::model::{Document, Object, ObjectId, Stream};

use crate::content::{self, Operation};
use crate::resolve;

/// Upper bound for inflating any one stream whose expected size is not
/// known in advance (font programs, content streams, JPEG data inside a
/// Flate wrapper), and for loading object streams. Deflate alone expands up
/// to ~1000x and filter chains multiply that, so every inflation is bounded;
/// real streams stay far below this.
pub(crate) const MAX_INFLATE: usize = 256 << 20;

/// Upper bound on the bytes a whole pass keeps inflated at once (the font
/// passes hold every candidate program side by side).
pub(crate) const MAX_PASS_BYTES: usize = 1 << 30;

/// Upper bound on one content stream's inflated size in the walkers (the
/// largest real page seen is 4.7 MB).
pub(crate) const MAX_CONTENT: usize = 32 << 20;
/// Parse cost (see `parse_cost`) a walk may hold at once: a page plus the
/// forms open inside it. Parsed operations take far more than their source,
/// so this, not the byte size, bounds the walkers' memory (at some 360 MB,
/// for one array of numbers). The costliest real page seen (two nested
/// forms) holds 0.41M.
pub(crate) const MAX_LIVE_COST: usize = 800_000;
/// Parse cost one walk of a document may spend in total, counting every
/// invocation of a reused form. Repeated large parses also grow the heap
/// (fragmentation, ~40-65 bytes per operation parsed), so this bounds
/// memory as well as time. The costliest real document seen spends 1.5M;
/// past this, pages take the walkers' conservative fallbacks.
pub(crate) const MAX_WALK_COST: usize = 6_000_000;
/// Bytes one walk may inflate from content, form and glyph-procedure streams
/// in total, counting every use and what every filter gives. Parse cost alone does not bound this:
/// whitespace costs nothing to parse but still has to be inflated and
/// scanned, and a reused form is inflated again at every use.
pub(crate) const MAX_WALK_BYTES: usize = 1 << 30;
/// What inflating a stream counts for besides, in bytes: an empty one takes
/// time too.
const STREAM_COST: usize = 2 << 10;

/// Upper estimate of what parsing content bytes costs, in operations: one
/// per operator-like token (a run starting with a letter, ' or "), half one
/// per token or delimiter inside an array or dictionary, an eighth one per
/// other operand token (few of those are kept). String contents and inline
/// image data count too, which only overestimates.
fn parse_cost(data: &[u8]) -> usize {
    let (mut ops, mut in_array, mut other) = (0usize, 0usize, 0usize);
    let mut depth = 0usize;
    let mut in_run = false;
    let operand = |depth: usize, in_array: &mut usize, other: &mut usize| {
        if depth > 0 {
            *in_array += 1
        } else {
            *other += 1
        }
    };
    for &b in data {
        match b {
            b' ' | b'\n' | b'\r' | b'\t' | b'\x0c' | 0 => in_run = false,
            b'/' => {
                operand(depth, &mut in_array, &mut other);
                in_run = true; // the name's characters follow
            }
            // Arrays and dictionaries (and, overestimating, hex strings).
            b'[' | b']' | b'<' | b'>' => {
                operand(depth, &mut in_array, &mut other);
                depth = if matches!(b, b'[' | b'<') {
                    depth + 1
                } else {
                    depth.saturating_sub(1)
                };
                in_run = false;
            }
            b'(' | b')' | b'{' | b'}' | b'%' => {
                operand(depth, &mut in_array, &mut other);
                in_run = false;
            }
            _ => {
                if !in_run {
                    if depth == 0 && (b.is_ascii_alphabetic() || b == b'\'' || b == b'"') {
                        ops += 1;
                    } else {
                        operand(depth, &mut in_array, &mut other);
                    }
                }
                in_run = true;
            }
        }
    }
    ops + in_array.div_ceil(2) + other.div_ceil(8)
}

/// Steps of a walk: more than a file can have objects, so that only one whose
/// pages share long lists runs out of them.
const MAX_STEPS: usize = 10_000_000;

/// Budgets for one content-stream walk of a document.
pub(crate) struct Walk {
    /// Form/glyph-procedure invocations left.
    pub(crate) forms: u32,
    live: usize,
    parsed: usize,
    inflated: usize,
    steps: usize,
}

/// What one parse holds open in a Walk, to give back with `close`.
pub(crate) struct Opened(usize);

impl Walk {
    pub(crate) fn new(forms: u32) -> Self {
        Walk {
            forms,
            live: 0,
            parsed: 0,
            inflated: 0,
            steps: MAX_STEPS,
        }
    }

    /// Count `n` steps to things that pages may share, such as the nodes above
    /// them or a list of annotations. None if there were too many.
    pub(crate) fn step(&mut self, n: usize) -> Option<()> {
        self.steps = self.steps.checked_sub(n)?;
        Some(())
    }

    /// Count a search for a name in `n` resources. A few are free, as every
    /// operator with a name has to look.
    pub(crate) fn search(&mut self, n: usize) -> Option<()> {
        self.step(n / 4)
    }

    /// Start a new page: nothing is open.
    pub(crate) fn page(&mut self) {
        self.live = 0;
    }

    /// Parse content bytes within both bounds. On success the cost counts
    /// as open until `close` (callers that abandon the walk need not).
    pub(crate) fn parse(&mut self, data: &[u8]) -> Option<(Vec<Operation>, Opened)> {
        let cost = parse_cost(data);
        let live = self
            .live
            .checked_add(cost)
            .filter(|&v| v <= MAX_LIVE_COST)?;
        let parsed = self
            .parsed
            .checked_add(cost)
            .filter(|&v| v <= MAX_WALK_COST)?;
        // A parse that fails (at its last token, say) took as long as one
        // that succeeds, so it is charged to the walk's total all the same;
        // it holds nothing open.
        self.parsed = parsed;
        let operations = content::parse(data)?;
        self.live = live;
        Some((operations, Opened(cost)))
    }

    /// The data of a stream, charged to the walk with all that its filters
    /// give on the way and what it takes to look at any stream.
    fn inflate(&mut self, stream: &Stream) -> Option<Vec<u8>> {
        let room = MAX_WALK_BYTES - self.inflated;
        let mut room = room.checked_sub(STREAM_COST.saturating_add(stream.content.len()))?;
        let data = filters::decode_charged(stream, MAX_CONTENT, &mut room);
        self.inflated = MAX_WALK_BYTES - room;
        data.ok()
    }

    /// Inflate and parse a form or glyph-procedure stream.
    pub(crate) fn parse_stream(&mut self, stream: &Stream) -> Option<(Vec<Operation>, Opened)> {
        let data = self.inflate(stream)?;
        self.parse(&data)
    }

    /// A page's content streams, concatenated, inflated with MAX_CONTENT
    /// applied to each stream and to the total (a Contents array may name the
    /// same stream any number of times, and so may other pages). None if
    /// anything cannot be read.
    pub(crate) fn page_content(&mut self, doc: &Document, page_id: ObjectId) -> Option<Vec<u8>> {
        let page = doc.get_dictionary(page_id).ok()?;
        let mut data = Vec::new();
        let Ok(contents) = page.get(b"Contents") else {
            return Some(data);
        };
        let streams = match resolve(doc, contents).ok()? {
            Object::Array(streams) => streams.as_slice(),
            one => std::slice::from_ref(one),
        };
        for stream in streams {
            let Object::Stream(stream) = resolve(doc, stream).ok()? else {
                return None;
            };
            data.extend(self.inflate(stream)?);
            data.push(b'\n');
            if data.len() > MAX_CONTENT {
                return None;
            }
        }
        Some(data)
    }

    pub(crate) fn close(&mut self, opened: Opened) {
        self.live -= opened.0;
    }
}

/// Inflate a stream, refusing output beyond `limit` bytes.
pub(crate) fn inflate(stream: &Stream, limit: usize) -> Result<Vec<u8>, filters::Error> {
    filters::decode(stream, limit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Dictionary;

    #[test]
    fn form_inflation_is_charged_to_the_walk() {
        // Whitespace costs nothing to parse, so a form of 32 MiB of spaces
        // reused over and over was bounded only by the invocation count.
        let mut form = Stream::new(Dictionary::new(), vec![b' '; MAX_CONTENT]);
        crate::filters::compress(&mut form);
        let mut walk = Walk::new(u32::MAX);
        let mut n = 0;
        while let Some((_c, opened)) = walk.parse_stream(&form) {
            walk.close(opened);
            n += 1;
            assert!(n < MAX_WALK_BYTES / MAX_CONTENT);
        }
        // Looking at a stream costs a little too.
        assert_eq!(n, MAX_WALK_BYTES / MAX_CONTENT - 1);
    }

    #[test]
    fn page_contents_and_what_filters_give_are_charged() {
        // 32 MiB that come to nothing in the end, named over and over.
        let mut bytes = miniz_oxide::deflate::compress_to_vec_zlib(b"", 6);
        bytes.resize(MAX_CONTENT, 0);
        let bytes = miniz_oxide::deflate::compress_to_vec_zlib(&bytes, 6);
        let mut stream = Stream::new(Dictionary::new(), bytes);
        let twice = vec!["FlateDecode".into(), "FlateDecode".into()];
        stream.dict.set("Filter", Object::Array(twice));
        let mut doc = Document::with_version("1.7");
        let page = |doc: &mut Document, stream: Stream, times| {
            let id = doc.add_object(Object::Stream(stream));
            let mut page = Dictionary::new();
            page.set("Contents", vec![Object::Reference(id); times]);
            doc.add_object(Object::from(page))
        };
        let few = page(&mut doc, stream.clone(), 3);
        let many = page(&mut doc, stream, 40);
        assert_eq!(Walk::new(0).page_content(&doc, few).unwrap(), b"\n\n\n");
        assert!(Walk::new(0).page_content(&doc, many).is_none());
        // Pages that share it have one budget.
        let mut walk = Walk::new(0);
        let read = (0..40).take_while(|_| walk.page_content(&doc, few).is_some());
        assert_eq!(read.count(), 10);
        // Nor are streams of nothing free.
        let nothing = Stream::new(Dictionary::new(), Vec::new());
        let empty = page(&mut doc, nothing, MAX_WALK_BYTES / STREAM_COST + 1);
        assert!(Walk::new(0).page_content(&doc, empty).is_none());
    }

    #[test]
    fn content_walks_are_bounded_by_parse_cost() {
        // A 2 MB form of 1M "q" operations parses to ~650 MB: over the live
        // bound on its own, so the walk stops before it is parsed.
        let q = b"q\n".repeat(1_000_000);
        assert!(parse_cost(&q) > MAX_LIVE_COST);
        assert!(Walk::new(1).parse(&q).is_none());
        // Operators count one, array elements (and brackets) half, other
        // operands an eighth: 2 + 4/2 + 3/8 rounded up.
        assert_eq!(parse_cost(b"/Fm12 Do 0 0 m [1 2]"), 2 + 2 + 1);
        // A form under the live bound but invoked over and over: the total
        // bound stops the walk after a dozen parses, not 50k.
        let form = b"q\n".repeat(500_000);
        let mut walk = Walk::new(u32::MAX);
        let mut n = 0;
        while let Some((_c, opened)) = walk.parse(&form) {
            walk.close(opened);
            n += 1;
            assert!(n < 50_000);
        }
        assert_eq!(n, MAX_WALK_COST / 500_000);
    }

    #[test]
    fn failed_parses_are_charged_to_the_walk_total() {
        // A parse that fails at its last token takes as long as one that
        // succeeds: the total bound stops a walk over such content too.
        let mut bad = b"q\n".repeat(500_000);
        bad.extend_from_slice(b")");
        assert!(content::parse(&bad).is_none());
        // Each failure costs a little over 500k, so after all but one of
        // the parses the total allows, a good one of 500k no longer fits.
        let good = b"q\n".repeat(500_000);
        let mut walk = Walk::new(u32::MAX);
        for _ in 1..MAX_WALK_COST / 500_000 {
            assert!(walk.parse(&bad).is_none());
        }
        assert!(walk.parse(&good).is_none());
        assert!(Walk::new(u32::MAX).parse(&good).is_some());
    }

    #[test]
    fn inflation_is_bounded() {
        let mut st = Stream::new(Dictionary::new(), vec![0u8; 1 << 20]);
        crate::filters::compress(&mut st);
        assert!(inflate(&st, 1 << 20).is_ok());
        assert!(inflate(&st, 1000).is_err());
    }
}
