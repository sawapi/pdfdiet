//! How large the images of a document are drawn.
//!
//! An image is only made smaller if every place that draws it is known, and
//! how large it is there. That is measured for what the pages draw, directly
//! or in forms. Whatever else draws an image (an annotation, a tiling
//! pattern, a glyph, a soft mask) or could, going by its resources, makes
//! the size of that image unknown, and so does all that cannot be read.

use std::collections::{HashMap, HashSet};

use crate::content::Operation;
use crate::limits::Walk;
use crate::model::{Dictionary, Document, Object, ObjectId, Stream};
use crate::{as_f64, reachable, resolve, resolve_dict};

/// PDF 2D affine transformation matrix [a b c d e f].
#[derive(Clone, Copy)]
struct Mat {
    a: f64,
    b: f64,
    c: f64,
    d: f64,
    e: f64,
    f: f64,
}

impl Mat {
    const ID: Mat = Mat {
        a: 1.0,
        b: 0.0,
        c: 0.0,
        d: 1.0,
        e: 0.0,
        f: 0.0,
    };

    fn from_numbers(doc: &Document, numbers: &[Object]) -> Option<Mat> {
        let number = |object| as_f64(resolve(doc, object).ok()?);
        let numbers: Option<Vec<f64>> = numbers.iter().map(number).collect();
        let [a, b, c, d, e, f] = numbers?[..] else {
            return None;
        };
        Some(Mat { a, b, c, d, e, f })
    }

    /// Apply `self` first, then `rhs` (CTM' = M × CTM).
    fn then(&self, rhs: &Mat) -> Mat {
        Mat {
            a: self.a * rhs.a + self.b * rhs.c,
            b: self.a * rhs.b + self.b * rhs.d,
            c: self.c * rhs.a + self.d * rhs.c,
            d: self.c * rhs.b + self.d * rhs.d,
            e: self.e * rhs.a + self.f * rhs.c + rhs.e,
            f: self.e * rhs.b + self.f * rhs.d + rhs.f,
        }
    }
}

/// Largest physical size (in inches) at which an image is rendered. When an
/// image is used multiple times we keep the maximum: preserving quality at the
/// largest rendering automatically satisfies every smaller one.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Extent {
    pub(crate) w_inch: f64,
    pub(crate) h_inch: f64,
}

impl Extent {
    fn merge(&mut self, other: Extent) {
        self.w_inch = self.w_inch.max(other.w_inch);
        self.h_inch = self.h_inch.max(other.h_inch);
    }
}

/// The images that are drawn, each with the largest size, for those where it
/// is known.
pub(crate) fn extents(doc: &Document) -> HashMap<ObjectId, Extent> {
    let pages = doc.pages();
    if !pages.is_sure {
        // A page not found could draw any of them larger.
        return HashMap::new();
    }
    let mut measure = Measure {
        doc,
        // One parse budget for the document: a form reused on every page
        // counts each time.
        walk: Walk::new(0),
        extents: HashMap::new(),
        unknown: HashSet::new(),
        marked: HashSet::new(),
        marked_from: HashSet::new(),
        walked: HashSet::new(),
        alone: HashSet::new(),
        within: HashSet::new(),
        lowest: usize::MAX,
    };
    for &page in &pages.ids {
        if measure.page(page).is_none() {
            return HashMap::new();
        }
    }
    measure.not_walked(&pages.ids);
    measure.masks();
    let Measure {
        mut extents,
        unknown,
        ..
    } = measure;
    extents.retain(|id, _| !unknown.contains(id));
    extents
}

/// Forms and other streams entered per page: those that use each other
/// multiply exponentially.
const MAX_FORMS: u32 = 100_000;
/// Resources that a page has from the nodes above it: every name is looked
/// for in all of them.
const MAX_RESOURCES: usize = 256;
/// Forms open within each other.
const MAX_DEPTH: usize = 12;

struct Measure<'a> {
    doc: &'a Document,
    walk: Walk,
    extents: HashMap<ObjectId, Extent>,
    /// Images drawn at a size that is not known, or that could be.
    unknown: HashSet<ObjectId>,
    /// Objects that [`Self::mark`] was at, and dictionaries it was called for.
    marked: HashSet<ObjectId>,
    marked_from: HashSet<*const Dictionary>,
    /// What was walked, by where it is in memory (as it does not change).
    walked: HashSet<*const Dictionary>,
    /// Of what [`Self::enter`] walked: what found all its resources itself,
    /// and the others together with the resources around them.
    alone: HashSet<*const Dictionary>,
    within: HashSet<(*const Dictionary, Vec<*const Dictionary>)>,
    /// The outermost resources that something was found in, counted from the
    /// outermost ones as 1; 0 if something was not found.
    lowest: usize,
}

impl<'a> Measure<'a> {
    /// None if this took too many steps.
    fn page(&mut self, id: ObjectId) -> Option<()> {
        let doc = self.doc;
        let Ok(page) = doc.get_dictionary(id) else {
            return Some(());
        };
        self.walked.insert(page);
        let resources = doc.page_resources(id, || self.walk.step(1))?;
        self.walk.page();
        self.walk.forms = MAX_FORMS;
        let done = match resources.len() {
            0..=MAX_RESOURCES => self.content(id, page, &resources),
            _ => None,
        };
        if done.is_none() {
            // Readers skip what they cannot read, each in its own way, and
            // keep drawing.
            for dict in &resources {
                self.mark(dict);
            }
        }
        if resources.len() > MAX_RESOURCES {
            // Its annotations count as not walked.
            return Some(());
        }
        self.walk.page();
        let annotations = page.get(b"Annots").and_then(|o| resolve(self.doc, o));
        for annotation in annotations.and_then(Object::as_array).into_iter().flatten() {
            self.annotation(annotation, &resources)?;
        }
        Some(())
    }

    fn content(
        &mut self,
        id: ObjectId,
        page: &Dictionary,
        resources: &[&'a Dictionary],
    ) -> Option<()> {
        let content = self.walk.page_content(self.doc, id)?;
        let (operations, _) = self.walk.parse(&content)?;
        let unit = page.get(b"UserUnit").and_then(|o| resolve(self.doc, o));
        // Not all readers know it, so it does not make a page smaller.
        let unit = unit.ok().and_then(as_f64).unwrap_or(1.0).max(1.0);
        let base = Mat {
            a: unit,
            d: unit,
            ..Mat::ID
        };
        self.operations(&operations, resources, Some(base), 0)
    }

    /// The appearances of an annotation, in all its states.
    /// None if this took too many steps.
    fn annotation(&mut self, annotation: &'a Object, resources: &[&'a Dictionary]) -> Option<()> {
        self.walk.step(1)?;
        let appearances = resolve_dict(self.doc, annotation)
            .and_then(|dict| dict.get(b"AP"))
            .and_then(|o| resolve_dict(self.doc, o));
        for (_, appearance) in appearances.into_iter().flat_map(Dictionary::iter) {
            // To compare the resources with those of the last time takes long
            // if there are many.
            self.walk.step(1 + resources.len())?;
            match resolve(self.doc, appearance) {
                Ok(Object::Stream(stream)) => self.enter(stream, resources, 0),
                Ok(Object::Dictionary(states)) => {
                    for (_, state) in states.iter() {
                        self.walk.step(1 + resources.len())?;
                        if let Ok(Object::Stream(stream)) = resolve(self.doc, state) {
                            self.enter(stream, resources, 0);
                        }
                    }
                }
                _ => {}
            }
        }
        Some(())
    }

    /// Follow the operations of a content stream that uses `resources`, the
    /// nearest first, and is drawn with the matrix `base`, or at a size that
    /// is not known. None if the size of what it draws cannot be found out.
    fn operations(
        &mut self,
        operations: &[Operation],
        resources: &[&'a Dictionary],
        base: Option<Mat>,
        depth: usize,
    ) -> Option<()> {
        let mut ctm = base;
        let mut stack = Vec::new();
        for Operation { operator, operands } in operations {
            if matches!(*operator, "Do" | "scn" | "SCN" | "Tf" | "gs") {
                self.walk.search(resources.len())?;
            }
            let mut named = |category: &[u8]| match operands.last() {
                Some(Object::Name(name)) => self.lookup(resources, category, name),
                _ => None,
            };
            match *operator {
                "q" => stack.push(ctm),
                "Q" => ctm = stack.pop().unwrap_or(ctm),
                "cm" => {
                    let matrix = Mat::from_numbers(self.doc, operands);
                    ctm = matrix.zip(ctm).map(|(matrix, ctm)| matrix.then(&ctm));
                }
                "Do" => {
                    if let Some(object) = named(b"XObject") {
                        self.object(object, resources, ctm, depth)?;
                    }
                }
                // A tiling pattern.
                "scn" | "SCN" => {
                    if let Some(pattern) = named(b"Pattern")
                        && let Ok(Object::Stream(pattern)) = resolve(self.doc, pattern)
                    {
                        self.enter(pattern, resources, depth);
                    }
                }
                "Tf" => {
                    let font = match operands.first() {
                        Some(Object::Name(name)) => self.lookup(resources, b"Font", name),
                        _ => None,
                    };
                    if let Some(font) = font {
                        self.font(font, resources, depth);
                    }
                }
                "gs" => {
                    if let Some(state) = named(b"ExtGState")
                        && let Ok(state) = resolve_dict(self.doc, state)
                    {
                        self.graphics_state(state, resources, depth);
                    }
                }
                _ => {}
            }
        }
        Some(())
    }

    /// What `Do` draws.
    fn object(
        &mut self,
        object: &'a Object,
        resources: &[&'a Dictionary],
        ctm: Option<Mat>,
        depth: usize,
    ) -> Option<()> {
        // Always a reference, as it has to be a stream.
        let Object::Reference(id) = object else {
            return Some(());
        };
        let Ok(id) = self.doc.follow(*id) else {
            return Some(());
        };
        let Some(Object::Stream(stream)) = self.doc.objects.get(&id) else {
            return Some(());
        };
        let subtype = stream.dict.get(b"Subtype");
        match subtype.and_then(|o| resolve(self.doc, o)?.as_name()) {
            Ok(b"Image") => {
                // The CTM maps the unit square onto the target rectangle;
                // the basis vector lengths are the rendered size in points.
                let size = ctm.map(|m| (m.a.hypot(m.b), m.c.hypot(m.d)));
                match size {
                    Some((w, h)) if w.is_finite() && h.is_finite() => {
                        self.extents.entry(id).or_default().merge(Extent {
                            w_inch: w / 72.0,
                            h_inch: h / 72.0,
                        });
                    }
                    _ => {
                        self.unknown.insert(id);
                    }
                }
                Some(())
            }
            Ok(b"Form") => {
                let Some(ctm) = ctm else {
                    self.enter(stream, resources, depth);
                    return Some(());
                };
                if depth >= MAX_DEPTH || self.walk.forms == 0 {
                    return None;
                }
                self.walk.forms -= 1;
                let inner = match stream.dict.get(b"Matrix") {
                    Ok(matrix) => match resolve(self.doc, matrix) {
                        Ok(Object::Array(numbers)) => Mat::from_numbers(self.doc, numbers),
                        _ => None,
                    },
                    Err(_) => Some(Mat::ID),
                };
                let inner = inner.map(|matrix| matrix.then(&ctm));
                self.walked.insert(&stream.dict);
                let resources = self.with_own(&stream.dict, resources);
                let (operations, opened) = self.walk.parse_stream(stream)?;
                self.operations(&operations, &resources, inner, depth + 1)?;
                self.walk.close(opened);
                Some(())
            }
            _ => {
                self.mark(&stream.dict);
                Some(())
            }
        }
    }

    /// The fonts and the soft mask that a graphics state sets.
    fn graphics_state(
        &mut self,
        state: &'a Dictionary,
        resources: &[&'a Dictionary],
        depth: usize,
    ) {
        let doc = self.doc;
        if let Ok(Object::Array(font)) = state.get(b"Font").and_then(|o| resolve(doc, o))
            && let Some(font) = font.first()
        {
            self.font(font, resources, depth);
        }
        if let Ok(Object::Dictionary(mask)) = state.get(b"SMask").and_then(|o| resolve(doc, o))
            && let Ok(Object::Stream(group)) = mask.get(b"G").and_then(|o| resolve(doc, o))
        {
            self.enter(group, resources, depth);
        }
    }

    /// The glyphs of a Type 3 font.
    fn font(&mut self, font: &'a Object, resources: &[&'a Dictionary], depth: usize) {
        let doc = self.doc;
        let Ok(font) = resolve_dict(doc, font) else {
            return;
        };
        let Ok(glyphs) = font.get(b"CharProcs").and_then(|o| resolve_dict(doc, o)) else {
            return;
        };
        self.once(font, resources, |this, resources| {
            for (_, glyph) in glyphs.iter() {
                if let Ok(Object::Stream(glyph)) = resolve(doc, glyph) {
                    this.enter(glyph, resources, depth);
                }
            }
        });
    }

    /// Walk a stream that is drawn at a size that is not known.
    fn enter(&mut self, stream: &'a Stream, resources: &[&'a Dictionary], depth: usize) {
        self.once(&stream.dict, resources, |this, resources| {
            let done = if depth >= MAX_DEPTH || this.walk.forms == 0 {
                None
            } else {
                this.walk.forms -= 1;
                let parsed = this.walk.parse_stream(stream);
                parsed.and_then(|(operations, opened)| {
                    let done = this.operations(&operations, resources, None, depth + 1);
                    this.walk.close(opened);
                    done
                })
            };
            if done.is_none() {
                // What it does not have itself, it may take from around it.
                this.lowest = 0;
                let own = usize::from(stream.dict.has(b"Resources"));
                let used = if own == 1 { 1 } else { resources.len() };
                for dict in resources.iter().take(used) {
                    this.mark(dict);
                }
            }
        });
    }

    /// Call `walk` with the resources that `dict`, a stream's or a font's, has
    /// itself and those around it, unless that would find nothing new.
    fn once(
        &mut self,
        dict: &'a Dictionary,
        around: &[&'a Dictionary],
        walk: impl FnOnce(&mut Self, &[&'a Dictionary]),
    ) {
        let key: *const Dictionary = dict;
        if self.alone.contains(&key) {
            return;
        }
        let places = around.iter().map(|&dict| dict as *const _).collect();
        if !self.within.insert((key, places)) {
            return;
        }
        self.walked.insert(key);
        let resources = self.with_own(dict, around);
        let lowest = std::mem::replace(&mut self.lowest, usize::MAX);
        walk(self, &resources);
        if self.lowest > around.len() {
            self.alone.insert(key);
        }
        self.lowest = self.lowest.min(lowest);
    }

    fn with_own(&self, dict: &'a Dictionary, around: &[&'a Dictionary]) -> Vec<&'a Dictionary> {
        let own = dict
            .get(b"Resources")
            .and_then(|o| resolve_dict(self.doc, o));
        own.into_iter().chain(around.iter().copied()).collect()
    }

    fn lookup(
        &mut self,
        resources: &[&'a Dictionary],
        category: &[u8],
        name: &[u8],
    ) -> Option<&'a Object> {
        for (i, dict) in resources.iter().enumerate() {
            let category = dict.get(category).and_then(|o| resolve_dict(self.doc, o));
            if let Ok(object) = category.and_then(|dict| dict.get(name)) {
                self.lowest = self.lowest.min(resources.len() - i);
                return Some(object);
            }
        }
        self.lowest = 0;
        None
    }

    /// Images that something draws which is not known to be drawn: templates,
    /// icons of buttons, whatever has resources.
    fn not_walked(&mut self, pages: &[ObjectId]) {
        let doc = self.doc;
        let pages: HashSet<ObjectId> = pages.iter().copied().collect();
        for id in reachable(doc) {
            let dict = match doc.objects.get(&id) {
                Some(Object::Dictionary(dict)) => dict,
                Some(Object::Stream(stream)) => &stream.dict,
                _ => continue,
            };
            // Those of a node of the page tree are for its pages.
            let is_known = pages.contains(&id)
                || self.walked.contains(&(dict as *const _))
                || dict.has(b"Kids");
            if !is_known && let Ok(resources) = dict.get(b"Resources") {
                self.mark_object(resources);
            }
        }
    }

    /// Make the size of all images unknown that can be reached from `dict`.
    fn mark(&mut self, dict: &'a Dictionary) {
        if self.marked_from.insert(dict) {
            self.mark_all(dict.iter().collect());
        }
    }

    fn mark_object(&mut self, object: &'a Object) {
        const RESOURCES: &Vec<u8> = &Vec::new();
        self.mark_all(vec![(RESOURCES, object)]);
    }

    fn mark_all(&mut self, mut todo: Vec<(&'a Vec<u8>, &'a Object)>) {
        while let Some((key, object)) = todo.pop() {
            // These lead to the rest of the document and draw nothing.
            if matches!(
                &key[..],
                b"Parent" | b"Properties" | b"PieceInfo" | b"OC" | b"Metadata"
            ) {
                continue;
            }
            let mut object = object;
            if let Object::Reference(id) = object {
                let Ok(id) = self.doc.follow(*id) else {
                    continue;
                };
                if !self.marked.insert(id) {
                    continue;
                }
                object = &self.doc.objects[&id];
                if let Object::Stream(_) = object {
                    // Only those of images matter.
                    self.unknown.insert(id);
                }
            }
            match object {
                Object::Array(items) => todo.extend(items.iter().map(|item| (key, item))),
                Object::Dictionary(dict) => todo.extend(dict.iter()),
                Object::Stream(stream) => todo.extend(stream.dict.iter()),
                _ => {}
            }
        }
    }

    /// A mask is stretched onto the same rectangle as its image, so it is
    /// drawn at least as large.
    fn masks(&mut self) {
        let doc = self.doc;
        let mut links = Vec::new();
        for (&image, object) in &doc.objects {
            let Object::Stream(stream) = object else {
                continue;
            };
            for key in [b"SMask".as_slice(), b"Mask"] {
                if let Ok(Object::Reference(mask)) = stream.dict.get(key)
                    && let Ok(mask) = doc.follow(*mask)
                    && let Some(Object::Stream(stream)) = doc.objects.get(&mask)
                {
                    links.push((image, mask, key == b"SMask", stream.dict.has(b"Matte")));
                }
            }
        }
        for &(image, mask, is_soft, _) in &links {
            if self.unknown.contains(&image) {
                self.unknown.insert(mask);
            } else if let Some(&extent) = self.extents.get(&image) {
                if is_soft {
                    self.extents.entry(mask).or_default().merge(extent);
                } else if let Some(known) = self.extents.get_mut(&mask) {
                    known.merge(extent);
                }
            }
        }
        // An image that is premultiplied with its mask changes its size
        // together with it.
        for &(image, mask, _, has_matte) in &links {
            if !has_matte {
                continue;
            }
            if self.unknown.contains(&mask) {
                self.unknown.insert(image);
            } else if let Some(&extent) = self.extents.get(&mask)
                && let Some(known) = self.extents.get_mut(&image)
            {
                known.merge(extent);
            }
        }
    }
}

#[cfg(test)]
mod tests;
