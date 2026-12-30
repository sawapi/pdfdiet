//! In-place TrueType font subsetting.
//!
//! Embedded subsets produced by figure exporters often keep full-length
//! `loca`/`hmtx`/`cmap` tables for thousands of glyph slots while only a few
//! dozen have outlines: the tail is pure padding. This pass truncates a font
//! program's glyph count down to what the document can actually reach,
//! without renumbering glyph ids — so the `cmap`, the PDF text strings and
//! the PDF-level metrics (/Widths) all remain valid as they are.
//!
//! Safety comes from the shape of the kept set, not from trusting the text
//! interpreter: we keep every glyph that has an outline, every glyph any
//! shown character resolves to (under every plausible viewer lookup path),
//! the closure over composite-glyph components, and glyph 0. Dropping is
//! therefore restricted to empty glyphs past the cutoff that no shown text
//! reaches — and whenever any piece of the document cannot be interpreted
//! (an unknown encoding, an unresolvable character, a construct the walker
//! does not model), the affected font — or the whole document — is left
//! untouched. Implemented from ISO 32000 and the OpenType specification.

use std::collections::{BTreeSet, HashMap, HashSet};

use crate::model::{Dictionary, Document, Object, ObjectId, Stream, each_dict};

use crate::content::Operation;
use crate::{
    MAX_INFLATE, Walk, dict_int, filter_names, glyphnames, inflate, resolve, resolve_dict,
};

/// Character bytes shown per font dictionary, as raw PDF string bytes
/// (interpretation into codes depends on the font's class).
pub(crate) struct FontUsage {
    pub(crate) strings: HashMap<ObjectId, HashSet<Vec<u8>>>,
    /// Fonts whose usage could not be fully interpreted — never subset these.
    pub(crate) tainted: HashSet<ObjectId>,
    /// Streams, Type 3 fonts, pages, resources and graphics states the walk
    /// was at, by where they are in memory (the document does not change).
    walked: HashSet<*const Dictionary>,
    /// Resources all of whose fonts are tainted already.
    kept_whole: HashSet<*const Dictionary>,
}

#[cfg(test)]
impl FontUsage {
    /// These texts, each in a font of its own.
    pub(crate) fn of(texts: &[(ObjectId, &[u8])]) -> Self {
        let text = |&(font, text): &(ObjectId, &[u8])| (font, HashSet::from([text.to_vec()]));
        FontUsage {
            strings: texts.iter().map(text).collect(),
            tainted: HashSet::new(),
            walked: HashSet::new(),
            kept_whole: HashSet::new(),
        }
    }
}

/// Where a content stream finds its resources.
struct Resources<'a> {
    own: Option<&'a Dictionary>,
    /// Those of what it is drawn in, from the inside out.
    outer: Vec<&'a Dictionary>,
}

impl<'a> Resources<'a> {
    /// Those of a stream or font that is used where `self` counts. None if
    /// this took too many steps.
    fn within(
        &self,
        doc: &'a Document,
        dict: &'a Dictionary,
        usage: &mut FontUsage,
        budget: &mut Walk,
    ) -> Option<Self> {
        budget.search(self.outer.len())?;
        let own = dict.get(b"Resources").and_then(|o| resolve_dict(doc, o));
        let own = own.ok();
        usage.walked.extend(own.map(|d| d as *const _));
        let outer = self.own.iter().chain(&self.outer).copied().collect();
        Some(Resources { own, outer })
    }

    /// None if this took too many steps.
    fn of_page(
        doc: &'a Document,
        page: ObjectId,
        usage: &mut FontUsage,
        budget: &mut Walk,
    ) -> Option<Self> {
        let all = doc.page_resources(page, || budget.step(1))?;
        let mut all = all.into_iter();
        let own = all.next();
        let outer: Vec<_> = all.collect();
        usage
            .walked
            .extend(own.iter().chain(&outer).map(|&d| d as *const _));
        Some(Resources { own, outer })
    }

    /// What `name` may stand for. If the stream has it itself, that is it.
    /// Otherwise viewers differ in whose resources they look at, the page's or
    /// those of what is between, so all that have it count. None if this took
    /// too many steps.
    fn find(
        &self,
        doc: &'a Document,
        category: &[u8],
        name: &[u8],
        budget: &mut Walk,
    ) -> Option<Vec<&'a Object>> {
        let get = |res: &&'a Dictionary| {
            let entries = res.get(category).and_then(|o| resolve_dict(doc, o));
            entries.and_then(|d| d.get(name)).ok()
        };
        if let Some(found) = self.own.as_ref().and_then(get) {
            return Some(vec![found]);
        }
        budget.search(self.outer.len())?;
        let mut found: Vec<&Object> = Vec::new();
        for object in self.outer.iter().filter_map(get) {
            budget.search(found.len())?;
            // Values that are no references may be large, and only seem to be
            // the same after a long comparison: each counts.
            let is_same = |other: &&Object| match (other, object) {
                (Object::Reference(a), Object::Reference(b)) => a == b,
                _ => std::ptr::eq(*other, object),
            };
            if !found.iter().any(is_same) {
                found.push(object);
            }
        }
        Some(found)
    }
}

/// The font text is shown in: one, or more if viewers may differ. Empty if
/// none is set.
type Current = std::rc::Rc<[ObjectId]>;

/// Content streams are parsed to the last byte: viewers skip a token they
/// cannot read and keep drawing, so glyphs may be shown after it. Anything
/// not parsed to the end disables subsetting.
///
/// Walk every content stream that can mark glyphs as used: page contents,
/// Form XObjects (which inherit the text state of their invoker), tiling
/// patterns, soft-mask groups, annotation appearance streams, and Type 3
/// glyph procedures. Returns None when anything cannot be interpreted,
/// which disables subsetting for the whole document.
pub(crate) fn collect_font_usage(doc: &Document) -> Option<FontUsage> {
    let mut usage = FontUsage {
        strings: HashMap::new(),
        tainted: HashSet::new(),
        walked: HashSet::new(),
        kept_whole: HashSet::new(),
    };
    // Interactive forms can synthesize new appearance streams from /DA
    // default-appearance strings at fill time; way outside our model. A
    // form with no fields (and no XFA) has nothing to fill, though: editors
    // often leave such an empty /AcroForm behind. Its /DR fonts are still
    // what a viewer would draw new annotation text with, so they are kept
    // whole (tainted) rather than trusted.
    let mut form_fonts: Option<&Dictionary> = None;
    if let Ok(catalog) = doc.catalog()
        && let Ok(form) = catalog.get(b"AcroForm")
    {
        let form = resolve_dict(doc, form).ok()?;
        let has_fields = match form.get(b"Fields").and_then(|o| resolve(doc, o)) {
            Ok(Object::Array(a)) => !a.is_empty(),
            Ok(_) => true,
            Err(_) => false,
        };
        if has_fields || form.get(b"XFA").is_ok() {
            return None;
        }
        form_fonts = form.get(b"DR").and_then(|o| resolve_dict(doc, o)).ok();
    }
    if let Some(dr) = form_fonts {
        taint_resource_fonts(doc, dr, &mut usage)?;
    }
    // Document-wide stream-walk budget: nested forms multiply exponentially,
    // so a runaway document aborts the walk (and with it, subsetting), as
    // does one past the walk's parse bounds.
    let mut budget = Walk::new(200_000);
    let pages = doc.pages();
    if !pages.is_sure {
        return None;
    }
    for page_id in pages.ids {
        walk_page(doc, page_id, &mut usage, &mut budget)?;

        // Annotation appearance streams.
        let page = doc.get_dictionary(page_id).ok()?;
        let Ok(annots) = page.get(b"Annots").and_then(|o| resolve(doc, o)) else {
            continue;
        };
        let Object::Array(annots) = annots else {
            return None;
        };
        for annot in annots {
            budget.step(1)?;
            let annot = resolve_dict(doc, annot).ok()?;
            // An annotation with /DA (a FreeText note, say) can have its
            // appearance regenerated by a viewer, with new text, from the
            // fonts its appearance already uses or the form's /DR (tainted
            // above). Those fonts are kept whole; the rest of the document
            // is still subset.
            let regenerable = annot.get(b"DA").is_ok();
            let Ok(ap) = annot.get(b"AP").and_then(|o| resolve_dict(doc, o)) else {
                continue;
            };
            for (_key, val) in ap.iter() {
                // Each entry is a form stream or a dict of state -> stream.
                let streams: Vec<&Object> = match resolve(doc, val).ok()? {
                    Object::Dictionary(states) => states.iter().map(|(_k, v)| v).collect(),
                    other => vec![other],
                };
                budget.step(streams.len())?;
                for s in streams {
                    walk_form(doc, s, &NOWHERE, &no_font(), &mut usage, 0, &mut budget)?;
                    if regenerable {
                        let Object::Stream(st) = resolve(doc, s).ok()? else {
                            return None;
                        };
                        if let Ok(res) = st.dict.get(b"Resources") {
                            taint_resource_fonts(doc, resolve_dict(doc, res).ok()?, &mut usage)?;
                        }
                    }
                }
            }
        }
    }
    walk_the_rest(doc, &mut usage, &mut budget)?;
    Some(usage)
}

fn walk_page(
    doc: &Document,
    page: ObjectId,
    usage: &mut FontUsage,
    budget: &mut Walk,
) -> Option<()> {
    usage.walked.insert(doc.get_dictionary(page).ok()?);
    let resources = Resources::of_page(doc, page, usage, budget)?;
    // Strict, bounded fetch: any unreadable or oversized stream disables
    // subsetting (a page without /Contents shows no text).
    let data = budget.page_content(doc, page)?;
    budget.page();
    let (content, _) = budget.parse(&data)?;
    walk_ops(doc, &content, &resources, &no_font(), usage, 0, budget)
}

/// Walk what no page draws, but something else may bring to light: templates
/// of pages, what a redaction leaves in its place, alternatives. Fonts in
/// resources that no content uses are kept whole, as whoever has them may
/// still show text with them.
fn walk_the_rest(doc: &Document, usage: &mut FontUsage, budget: &mut Walk) -> Option<()> {
    // Streams with resources of their own first: they may draw the others,
    // which cannot be understood without them.
    for alone in [true, false] {
        for (&id, object) in &doc.objects {
            match object {
                Object::Stream(stream) => {
                    let dict = &stream.dict;
                    let draws = dict.has_subtype(b"Form")
                        || dict_int(dict, b"PatternType") == Some(1)
                        || !dict.has(b"Subtype") && dict.has(b"BBox");
                    if draws
                        && dict.has(b"Resources") == alone
                        && !usage.walked.contains(&(dict as *const _))
                    {
                        walk_form(doc, object, &NOWHERE, &no_font(), usage, 0, budget)?;
                    }
                }
                Object::Dictionary(dict) if !usage.walked.contains(&(dict as *const _)) => {
                    if dict.has(b"CharProcs") && dict.has(b"Resources") == alone {
                        walk_type3(doc, id, &NOWHERE, usage, 0, budget)?;
                    } else if alone
                        && dict.has(b"Contents")
                        && (dict.has_type(b"Page") || dict.has_type(b"Template"))
                    {
                        walk_page(doc, id, usage, budget)?;
                    }
                }
                _ => {}
            }
        }
    }
    // Many resources may refer to the same long list of fonts.
    let mut seen: HashSet<*const Object> = HashSet::new();
    for object in doc.objects.values() {
        each_dict(object, &mut |dict| {
            if usage.walked.contains(&(dict as *const _)) {
                return;
            }
            let fonts = dict.get(b"Font").and_then(|o| resolve(doc, o));
            if !fonts.as_ref().is_ok_and(|fonts| seen.insert(*fonts)) {
                return;
            }
            match fonts {
                Ok(Object::Dictionary(fonts)) => usage
                    .tainted
                    .extend(fonts.iter().filter_map(|(_, f)| target(doc, f))),
                // A graphics state: [font size].
                Ok(Object::Array(font)) => usage
                    .tainted
                    .extend(font.iter().filter_map(|f| target(doc, f))),
                _ => {}
            }
        });
    }
    Some(())
}

const NOWHERE: Resources<'static> = Resources {
    own: None,
    outer: Vec::new(),
};
fn no_font() -> Current {
    Current::from([])
}

/// Mark every font in a resource dictionary's /Font as tainted (never
/// subset). Fonts must be indirect, as everywhere in this walker.
fn taint_resource_fonts(doc: &Document, res: &Dictionary, usage: &mut FontUsage) -> Option<()> {
    let Ok(fonts) = res.get(b"Font") else {
        return Some(());
    };
    if !usage.kept_whole.insert(res) {
        return Some(());
    }
    for (_name, font) in resolve_dict(doc, fonts).ok()?.iter() {
        let Object::Reference(fid) = font else {
            return None;
        };
        usage.tainted.insert(doc.follow(*fid).ok()?);
    }
    Some(())
}

/// Walk one referenced form/pattern/glyph stream object.
fn walk_form<'a>(
    doc: &'a Document,
    obj: &'a Object,
    around: &Resources<'a>,
    cur_font: &Current,
    usage: &mut FontUsage,
    depth: u8,
    budget: &mut Walk,
) -> Option<()> {
    if depth > 12 || budget.forms == 0 {
        return None;
    }
    budget.forms -= 1;
    let Object::Stream(stream) = resolve(doc, obj).ok()? else {
        return None;
    };
    usage.walked.insert(&stream.dict);
    let resources = around.within(doc, &stream.dict, usage, budget)?;
    let (content, opened) = budget.parse_stream(stream)?;
    walk_ops(
        doc,
        &content,
        &resources,
        cur_font,
        usage,
        depth + 1,
        budget,
    )?;
    budget.close(opened);
    Some(())
}

fn walk_ops<'a>(
    doc: &'a Document,
    ops: &[Operation],
    resources: &Resources<'a>,
    start_font: &Current,
    usage: &mut FontUsage,
    depth: u8,
    budget: &mut Walk,
) -> Option<()> {
    if depth > 12 {
        return None;
    }
    let mut cur_font = start_font.clone();
    let mut gs_stack: Vec<Current> = Vec::new();
    for op in ops {
        match op.operator {
            "q" => gs_stack.push(cur_font.clone()),
            "Q" => {
                if let Some(f) = gs_stack.pop() {
                    cur_font = f;
                }
            }
            "Tf" => {
                let Some(Object::Name(name)) = op.operands.first() else {
                    return None;
                };
                let fonts = resources.find(doc, b"Font", name, budget)?;
                cur_font = set_font(doc, &fonts, resources, usage, depth, budget)?;
            }
            "gs" => {
                let Some(Object::Name(name)) = op.operands.first() else {
                    return None;
                };
                let mut fonts: Vec<&Object> = Vec::new();
                let states = resources.find(doc, b"ExtGState", name, budget)?;
                for &egs in &states {
                    let egs = resolve_dict(doc, egs).ok()?;
                    usage.walked.insert(egs);
                    if let Ok(font_entry) = egs.get(b"Font").and_then(|o| resolve(doc, o)) {
                        let Object::Array(a) = font_entry else {
                            return None;
                        };
                        fonts.push(a.first()?);
                    }
                    if let Ok(smask) = egs.get(b"SMask").and_then(|o| resolve(doc, o))
                        && let Object::Dictionary(sm) = smask
                        && let Ok(g) = sm.get(b"G")
                    {
                        walk_form(doc, g, resources, &cur_font, usage, depth, budget)?;
                    }
                }
                if !fonts.is_empty() {
                    let new = set_font(doc, &fonts, resources, usage, depth, budget)?;
                    // Not every state it may be sets one.
                    cur_font = match fonts.len() == states.len() {
                        true => new,
                        false => cur_font.iter().chain(new.iter()).copied().collect(),
                    };
                }
            }
            "Tj" | "'" | "\"" => {
                let Some(Object::String(bytes, _)) = op.operands.last() else {
                    return None;
                };
                record_string(usage, &cur_font, bytes)?;
            }
            "TJ" => {
                let Some(Object::Array(items)) = op.operands.first() else {
                    return None;
                };
                for item in items {
                    if let Object::String(bytes, _) = item {
                        record_string(usage, &cur_font, bytes)?;
                    }
                }
            }
            "Do" => {
                let Some(Object::Name(name)) = op.operands.first() else {
                    return None;
                };
                let found = resources.find(doc, b"XObject", name, budget)?;
                if found.is_empty() {
                    return None;
                }
                for xobj in found {
                    let Object::Stream(s) = resolve(doc, xobj).ok()? else {
                        return None;
                    };
                    if !s.dict.has_subtype(b"Image") {
                        walk_form(doc, xobj, resources, &cur_font, usage, depth, budget)?;
                    }
                }
            }
            "scn" | "SCN" => {
                // Tiling pattern content streams can draw text of their own.
                if let Some(Object::Name(name)) = op.operands.last() {
                    for pat in resources.find(doc, b"Pattern", name, budget)? {
                        if let Object::Stream(_) = resolve(doc, pat).ok()? {
                            walk_form(doc, pat, resources, &no_font(), usage, depth, budget)?;
                        }
                    }
                }
            }
            "BI" => return None, // inline image: parser reliability unproven
            _ => {}
        }
    }
    Some(())
}

/// Take note of `fonts` (None if there is none, or one that is not modelled).
fn set_font<'a>(
    doc: &'a Document,
    fonts: &[&'a Object],
    resources: &Resources<'a>,
    usage: &mut FontUsage,
    depth: u8,
    budget: &mut Walk,
) -> Option<Current> {
    let mut ids = Vec::new();
    for font in fonts {
        let Object::Reference(fid) = font else {
            return None; // inline font dicts: unmodelled
        };
        let fid = doc.follow(*fid).ok()?;
        ids.push(fid);
        usage.strings.entry(fid).or_default();
        // Type 3 glyph procedures can draw with other fonts.
        walk_type3(doc, fid, resources, usage, depth, budget)?;
    }
    (!ids.is_empty()).then(|| ids.into())
}

/// If `fid` is a Type 3 font, walk all its glyph procedures (they are content
/// streams and may use other fonts) and taint the font itself.
fn walk_type3<'a>(
    doc: &'a Document,
    fid: ObjectId,
    around: &Resources<'a>,
    usage: &mut FontUsage,
    depth: u8,
    budget: &mut Walk,
) -> Option<()> {
    let font = doc.get_dictionary(fid).ok()?;
    if !font.has_subtype(b"Type3") && !font.has(b"CharProcs") {
        return Some(());
    }
    usage.walked.insert(font);
    usage.tainted.insert(fid);
    let resources = around.within(doc, font, usage, budget)?;
    let procs = font
        .get(b"CharProcs")
        .and_then(|o| resolve_dict(doc, o))
        .ok()?;
    for (_name, proc) in procs.iter() {
        let Object::Stream(s) = resolve(doc, proc).ok()? else {
            return None;
        };
        if budget.forms == 0 {
            return None;
        }
        budget.forms -= 1;
        let (content, opened) = budget.parse_stream(s)?;
        walk_ops(
            doc,
            &content,
            &resources,
            &no_font(),
            usage,
            depth + 1,
            budget,
        )?;
        budget.close(opened);
    }
    Some(())
}

fn record_string(usage: &mut FontUsage, fonts: &Current, bytes: &[u8]) -> Option<()> {
    for &font in fonts.iter() {
        let shown = usage.strings.entry(font).or_default();
        if !shown.contains(bytes) {
            shown.insert(bytes.to_vec());
        }
    }
    (!fonts.is_empty()).then_some(())
}

/// Whether `dict` is a font. Viewers do not need it to say so.
pub(crate) fn is_font(dict: &Dictionary) -> bool {
    dict.has_type(b"Font") || dict.has(b"FontDescriptor") || dict.has(b"DescendantFonts")
}

/// The fonts text may be shown in whose text is known: all but the CIDFonts,
/// which count with the fonts above them. The programs of other fonts are the
/// second value: they must stay as they are.
pub(crate) fn known_fonts<'a>(
    doc: &'a Document,
    usage: &FontUsage,
) -> (Vec<(ObjectId, &'a Dictionary)>, HashSet<ObjectId>) {
    let mut known = Vec::new();
    let mut blocked = HashSet::new();
    let mut seen = HashSet::new();
    for (&id, object) in &doc.objects {
        each_dict(object, &mut |dict| {
            if !is_font(dict) {
                return;
            }
            let top = matches!(object, Object::Dictionary(d) if std::ptr::eq(d, dict));
            let descendant = dict.has_subtype(b"CIDFontType0") || dict.has_subtype(b"CIDFontType2");
            let shown = top && usage.strings.contains_key(&id);
            if descendant && !shown {
                return;
            }
            if top && !descendant && !usage.tainted.contains(&id) {
                known.push((id, dict));
            } else {
                blocked.extend(font_programs(doc, dict, &mut seen));
            }
        });
    }
    (known, blocked)
}

/// What `reference` leads to in the end, so that all ways to an object count as
/// one.
pub(crate) fn target(doc: &Document, reference: &Object) -> Option<ObjectId> {
    doc.follow(reference.as_reference().ok()?).ok()
}

/// All programs a font has, itself or through its descendants, but for lists
/// of these that are in `seen`: many fonts may share a long one.
pub(crate) fn font_programs(
    doc: &Document,
    font: &Dictionary,
    seen: &mut HashSet<*const Object>,
) -> Vec<ObjectId> {
    let descendants = font.get(b"DescendantFonts").and_then(|o| resolve(doc, o));
    let descendants = descendants.ok().filter(|&list| seen.insert(list));
    let descendants = descendants.and_then(|list| list.as_array().ok());
    descendants
        .into_iter()
        .flatten()
        .filter_map(|o| resolve_dict(doc, o).ok())
        .chain([font])
        .filter_map(|font| font_descriptor(doc, font))
        .flat_map(|d| [d.get(b"FontFile2"), d.get(b"FontFile3")])
        .filter_map(|file| target(doc, file.ok()?))
        .collect()
}

// ---------------------------------------------------------------------------
// Character-code to glyph-id resolution.

/// The character-code interpretation of one font dictionary.
enum FontClass {
    /// Simple TrueType: 1-byte codes -> Unicode via WinAnsi (+ Differences).
    SimpleWinAnsi {
        differences: HashMap<u8, (Vec<u8>, u16)>,
    },
    /// Simple TrueType flagged symbolic, no /Encoding: codes go directly to
    /// the (3,0) / (1,0) cmap subtables.
    SimpleSymbolic,
    /// CIDFontType2 behind Identity-H/V: 2-byte codes are CIDs; glyph ids
    /// via CIDToGIDMap (None = identity, Some = the map stream's bytes).
    CidIdentity { cid_to_gid: Option<Vec<u8>> },
}

/// Classify `font` and find its TrueType program. None = not eligible.
fn classify(doc: &Document, font: &Dictionary) -> Option<(ObjectId, FontClass)> {
    let subtype = match font.get(b"Subtype") {
        Ok(Object::Name(n)) => n.as_slice(),
        _ => return None,
    };
    match subtype {
        b"TrueType" => {
            let desc = font_descriptor(doc, font)?;
            let program = descriptor_program(doc, desc)?;
            let flags = dict_int(desc, b"Flags").unwrap_or(0);
            let symbolic = flags & 4 != 0 && flags & 32 == 0;
            match font.get(b"Encoding") {
                Ok(enc) => {
                    let enc = resolve(doc, enc).ok()?;
                    let (base, diff_obj) = match enc {
                        Object::Name(n) => (n.clone(), None),
                        Object::Dictionary(d) => {
                            // A dict without BaseEncoding falls back to the
                            // font's builtin encoding, which we do not model.
                            let Ok(Object::Name(base)) = d.get(b"BaseEncoding") else {
                                return None;
                            };
                            (base.clone(), d.get(b"Differences").ok())
                        }
                        _ => return None,
                    };
                    if base != b"WinAnsiEncoding" {
                        return None; // MacRoman etc.: unimplemented, skip
                    }
                    let mut differences = HashMap::new();
                    if let Some(dobj) = diff_obj {
                        let Object::Array(items) = resolve(doc, dobj).ok()? else {
                            return None;
                        };
                        // One number and one name for each code are all it
                        // takes. Many fonts may share a long list.
                        if items.len() > 2048 {
                            return None;
                        }
                        let mut code: i64 = -1;
                        for item in items {
                            match item {
                                Object::Integer(i) => code = *i,
                                Object::Name(n) => {
                                    if !(0..=255).contains(&code) {
                                        return None;
                                    }
                                    let unicode = glyphnames::unicode(n)?;
                                    differences.insert(code as u8, (n.clone(), unicode));
                                    code += 1;
                                }
                                _ => return None,
                            }
                        }
                    }
                    Some((program, FontClass::SimpleWinAnsi { differences }))
                }
                Err(_) if symbolic => Some((program, FontClass::SimpleSymbolic)),
                Err(_) => None, // nonsymbolic w/o encoding: builtin, unmodelled
            }
        }
        b"Type0" => {
            match font.get(b"Encoding") {
                Ok(Object::Name(n)) if n == b"Identity-H" || n == b"Identity-V" => {}
                _ => return None,
            }
            let descendants = resolve(doc, font.get(b"DescendantFonts").ok()?).ok()?;
            let Object::Array(a) = descendants else {
                return None;
            };
            if a.len() != 1 {
                return None;
            }
            let cid = resolve_dict(doc, a.first()?).ok()?;
            if !matches!(cid.get(b"Subtype"), Ok(Object::Name(n)) if n == b"CIDFontType2") {
                return None;
            }
            let desc = font_descriptor(doc, cid)?;
            let program = descriptor_program(doc, desc)?;
            let cid_to_gid = match cid.get(b"CIDToGIDMap") {
                Err(_) => None,
                Ok(Object::Name(n)) if n == b"Identity" => None,
                Ok(obj) => {
                    let Object::Stream(s) = resolve(doc, obj).ok()? else {
                        return None;
                    };
                    // Two bytes per CID: 128 KiB covers every CID.
                    Some(inflate(s, 1 << 20).ok()?)
                }
            };
            Some((program, FontClass::CidIdentity { cid_to_gid }))
        }
        _ => None,
    }
}

/// A font's /FontDescriptor, whether referenced or written inline (some
/// producers put the whole CIDFont and its descriptor inside the Type0
/// font's DescendantFonts array).
fn font_descriptor<'a>(doc: &'a Document, font: &'a Dictionary) -> Option<&'a Dictionary> {
    match font.get(b"FontDescriptor").ok()? {
        Object::Reference(did) => doc.get_dictionary(*did).ok(),
        Object::Dictionary(d) => Some(d),
        _ => None,
    }
}

fn descriptor_program(doc: &Document, desc: &Dictionary) -> Option<ObjectId> {
    let program = target(doc, desc.get(b"FontFile2").ok()?)?;
    matches!(doc.objects.get(&program), Some(Object::Stream(_))).then_some(program)
}

/// Resolve the glyph ids a font's shown strings can reach inside `program`.
/// Every plausible viewer lookup path contributes (union), so a glyph
/// survives no matter which path a given viewer takes. None = some code
/// could not be resolved -> do not subset this program.
fn used_gids(
    class: &FontClass,
    strings: &HashSet<Vec<u8>>,
    cmap: &CmapIndex,
) -> Option<BTreeSet<u16>> {
    let mut gids = BTreeSet::new();
    if let FontClass::SimpleWinAnsi { .. } | FontClass::SimpleSymbolic = class {
        if !cmap.readable {
            return None;
        }
        for code in codes(strings.iter()) {
            let found = cmap.simple(class, code);
            if found.is_empty() {
                return None;
            }
            gids.extend(found);
        }
    }
    if let FontClass::CidIdentity { cid_to_gid } = class {
        for s in strings {
            if s.len() % 2 != 0 {
                return None;
            }
            for pair in s.chunks(2) {
                let cid = u16::from_be_bytes([pair[0], pair[1]]);
                let gid = match cid_to_gid {
                    None => cid,
                    Some(map) => {
                        let i = cid as usize * 2;
                        if i + 2 > map.len() {
                            0
                        } else {
                            u16::from_be_bytes([map[i], map[i + 1]])
                        }
                    }
                };
                gids.insert(gid);
            }
        }
    }
    Some(gids)
}

/// The text shown with each TrueType program all users of which are fully
/// understood.
pub(crate) struct ProgramText<'a> {
    usage: &'a FontUsage,
    users: HashMap<ObjectId, Vec<(ObjectId, FontClass)>>,
}

impl<'a> ProgramText<'a> {
    pub(crate) fn of(doc: &Document, usage: &'a FontUsage) -> Self {
        let mut users: HashMap<ObjectId, Vec<(ObjectId, FontClass)>> = HashMap::new();
        let (fonts, mut blocked) = known_fonts(doc, usage);
        let mut seen = HashSet::new();
        for (id, font) in fonts {
            match classify(doc, font) {
                Some((program, class)) => users.entry(program).or_default().push((id, class)),
                // What is known of a program it shares is not all.
                None => blocked.extend(font_programs(doc, font, &mut seen)),
            }
        }
        users.retain(|program, _| !blocked.contains(program));
        ProgramText { usage, users }
    }

    fn ids(&self) -> Vec<ObjectId> {
        let mut ids: Vec<ObjectId> = self.users.keys().copied().collect();
        ids.sort();
        ids
    }

    /// The glyphs the text reaches through `cmap`, without the parts of
    /// composite ones. None if that is not known.
    pub(crate) fn glyphs(&self, program: ObjectId, cmap: &CmapIndex) -> Option<BTreeSet<u16>> {
        let mut glyphs = BTreeSet::new();
        for (font, class) in self.users.get(&program)? {
            if let Some(strings) = self.usage.strings.get(font) {
                glyphs.extend(used_gids(class, strings, cmap)?);
            }
        }
        Some(glyphs)
    }

    /// The `cmap` of `font`, the content of `program`. Empty if only CIDs are
    /// shown with it, which do not go through it: names take long to read.
    pub(crate) fn cmap(&self, program: ObjectId, font: &[u8]) -> CmapIndex {
        let mut users = self.users.get(&program).into_iter().flatten();
        let only_cids = users.all(|(_, class)| matches!(class, FontClass::CidIdentity { .. }));
        CmapIndex::parse(if only_cids { &[] } else { font })
    }

    /// Whether the text finds the same glyphs through `new` as through `old`,
    /// which has the same subtables with maybe fewer characters.
    pub(crate) fn finds_the_same(
        &self,
        program: ObjectId,
        old: &CmapIndex,
        new: &CmapIndex,
    ) -> bool {
        let users = self.users.get(&program).into_iter().flatten();
        users.into_iter().all(|(font, class)| {
            let strings = self.usage.strings.get(font).into_iter().flatten();
            // CIDs do not go through it.
            matches!(class, FontClass::CidIdentity { .. })
                || codes(strings).all(|code| {
                    let itself = old.maps_itself(class, code);
                    let (old, new) = (
                        old.find(class, code, !itself),
                        new.find(class, code, !itself),
                    );
                    // A viewer may know only one of the ways, and find nothing
                    // in `old`. (Every viewer finds a
                    // character that maps itself.)
                    match itself {
                        true => {
                            let gids = |ways: BTreeSet<(Way, u16)>| -> BTreeSet<u16> {
                                ways.into_iter().map(|(_, gid)| gid).collect()
                            };
                            gids(old) == gids(new)
                        }
                        false => old == new,
                    }
                })
        })
    }
}

/// The codes in the text of a simple font, each once.
fn codes<'a>(strings: impl Iterator<Item = &'a Vec<u8>>) -> impl Iterator<Item = u8> {
    let mut shown = [false; 256];
    for &code in strings.flatten() {
        shown[code as usize] = true;
    }
    (0..=255u8).filter(move |&c| shown[c as usize])
}

// ---------------------------------------------------------------------------
// TrueType parsing.

pub(crate) fn be16(d: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_be_bytes(d.get(o..o + 2)?.try_into().ok()?))
}
pub(crate) fn be32(d: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_be_bytes(d.get(o..o + 4)?.try_into().ok()?))
}

/// The platform and encoding of a `cmap` subtable, if it is one, and a
/// character: see [`CmapIndex::find`].
type Way = (Option<(u16, u16)>, u16);

/// The ways from a character to a glyph: a font's `cmap`, and the glyph names
/// of its `post`.
pub(crate) struct CmapIndex {
    /// (platform, encoding, offset) of the subtables that map characters.
    subtables: Vec<(u16, u16, usize)>,
    data: Vec<u8>,
    /// Whether all subtables are of a format that is read here, and in order.
    /// If not, viewers may find glyphs that are not found here.
    readable: bool,
    by_name: HashMap<Vec<u8>, Vec<u16>>,
    by_unicode: HashMap<u16, Vec<u16>>,
}

/// Subtables a `cmap` may have; real ones have a few.
const MAX_SUBTABLES: usize = 32;

impl CmapIndex {
    pub(crate) fn parse(font: &[u8]) -> CmapIndex {
        let mut index = CmapIndex {
            subtables: Vec::new(),
            data: Vec::new(),
            readable: true,
            by_name: HashMap::new(),
            by_unicode: HashMap::new(),
        };
        if let Some((off, len)) = find_table(font, b"cmap") {
            index.data = font[off..off + len].to_vec();
            index.readable = index.read_subtables().is_some();
        }
        if let Some((off, len)) = find_table(font, b"post") {
            index.read_names(&font[off..off + len]);
        }
        index
    }

    /// None unless [`Self::readable`].
    fn read_subtables(&mut self) -> Option<()> {
        let d = &self.data;
        let n = be16(d, 2)? as usize;
        if n > MAX_SUBTABLES {
            return None;
        }
        for i in 0..n {
            let rec = 4 + i * 8;
            let off = be32(d, rec + 4)? as usize;
            // Lookups search the ranges of codes by halves, so these have to
            // be in order.
            match be16(d, off)? {
                0 | 6 => {}
                4 => {
                    let ends = d.get(off + 14..off + 14 + be16(d, off + 6)? as usize)?;
                    if !ends.as_chunks::<2>().0.is_sorted() {
                        return None;
                    }
                }
                12 => {
                    let groups = d.get(off + 16..)?.as_chunks::<12>().0;
                    let groups = groups.get(..be32(d, off + 12)? as usize)?;
                    if !groups.is_sorted_by_key(|g| [g[4], g[5], g[6], g[7]]) {
                        return None;
                    }
                }
                // Only for characters followed by a variation selector.
                14 => continue,
                _ => return None,
            }
            self.subtables.push((be16(d, rec)?, be16(d, rec + 2)?, off));
        }
        Some(())
    }

    fn read_names(&mut self, post: &[u8]) -> Option<()> {
        let mut add = |gid: usize, name: &[u8]| {
            self.by_name
                .entry(name.to_vec())
                .or_default()
                .push(gid as u16);
            if let Some(u) = glyphnames::unicode(name) {
                self.by_unicode.entry(u).or_default().push(gid as u16);
            }
        };
        let mac = |i: usize| glyphnames::mac_name(i).map(str::as_bytes);
        match be32(post, 0)? {
            0x0001_0000 => (0..258).for_each(|g| add(g, mac(g).unwrap_or(b""))),
            0x0002_0000 => {
                let count = be16(post, 32)? as usize;
                let mut strings = Vec::new();
                let mut at = 34 + count * 2;
                while let Some(&len) = post.get(at) {
                    let Some(name) = post.get(at + 1..at + 1 + len as usize) else {
                        break;
                    };
                    strings.push(name);
                    at += 1 + len as usize;
                }
                for g in 0..count {
                    let i = be16(post, 34 + g * 2)? as usize;
                    let name = match i.checked_sub(258) {
                        Some(i) => strings.get(i).copied(),
                        None => mac(i),
                    };
                    add(g, name.unwrap_or(b""));
                }
            }
            0x0002_5000 => {
                for g in 0..be16(post, 32)? as usize {
                    let i = g.checked_add_signed(*post.get(34 + g)? as i8 as isize)?;
                    add(g, mac(i).unwrap_or(b""));
                }
            }
            _ => {}
        }
        Some(())
    }

    /// Every glyph that a viewer may take for `code` of a simple font. ISO
    /// 32000, 9.6.5.4, has several ways, depending on what kind of font it is
    /// and on what the program has, and not all viewers follow it: so all
    /// characters the code may stand for are looked up in all subtables.
    fn simple(&self, class: &FontClass, code: u8) -> BTreeSet<u16> {
        let ways = self.find(class, code, true);
        ways.into_iter().map(|(_, gid)| gid).collect()
    }

    /// Whether all Unicode subtables have the very character that `code`
    /// stands for, so that no viewer has to look for one like it.
    fn maps_itself(&self, class: &FontClass, code: u8) -> bool {
        let FontClass::SimpleWinAnsi { differences } = class else {
            return false;
        };
        let unicode = match differences.get(&code) {
            Some((_, unicode)) => Some(*unicode),
            // Viewers take these for a space and a hyphen.
            None if matches!(code, 0xA0 | 0xAD) => None,
            None => glyphnames::win_ansi(code),
        };
        let mut tables = self.subtables.iter().filter(|t| t.0 != 1).peekable();
        tables.peek().is_some()
            && unicode.is_some_and(|u| tables.all(|t| self.read(t.2, u as u32).is_some()))
    }

    /// [`Self::simple`], with or without the characters that are `alike`, and
    /// with the way to each glyph: the subtable (None for the glyph names) and
    /// the character looked up.
    fn find(&self, class: &FontClass, code: u8, alike: bool) -> BTreeSet<(Way, u16)> {
        let mut unicodes: Vec<u16> = Vec::new();
        let mut found: Vec<(Way, u16)> = Vec::new();
        match class {
            FontClass::SimpleWinAnsi { differences } => match differences.get(&code) {
                Some((name, unicode)) => {
                    unicodes.push(*unicode);
                    let named = self.by_name.get(name).into_iter().flatten();
                    found.extend(named.map(|&gid| ((None, *unicode), gid)));
                }
                None => unicodes.extend(glyphnames::win_ansi(code)),
            },
            // It has no encoding, but some viewers assume one.
            _ => {
                unicodes.extend(glyphnames::standard(code));
                unicodes.extend(glyphnames::mac_roman(code));
                unicodes.extend(glyphnames::win_ansi(code));
            }
        }
        let unicodes: BTreeSet<u16> = match alike {
            true => unicodes.into_iter().flat_map(glyphnames::alike).collect(),
            false => unicodes.into_iter().collect(),
        };
        for &u in &unicodes {
            let named = self.by_unicode.get(&u).into_iter().flatten();
            found.extend(named.map(|&gid| ((None, u), gid)));
        }
        let direct = [0, 0xF000, 0xF100, 0xF200].map(|high| high + code as u16);
        for &(platform, encoding, off) in &self.subtables {
            let mut look = |c: u16| {
                let gid = self.read(off, c as u32);
                found.extend(gid.map(|gid| ((Some((platform, encoding)), c), gid)));
            };
            unicodes.iter().copied().chain(direct).for_each(&mut look);
            if platform == 1 {
                let codes = unicodes.iter().filter_map(|&u| glyphnames::mac_code(u));
                codes.map(u16::from).for_each(&mut look);
            }
        }
        // Glyph 0 is as good as none (and is kept anyway).
        found.into_iter().filter(|&(_, g)| g != 0).collect()
    }

    /// Look `code` up in the (platform, encoding) subtable.
    #[cfg(test)]
    pub(crate) fn lookup(&self, platform: u16, encoding: u16, code: u32) -> Option<u16> {
        let mut subtables = self.subtables.iter();
        let &(_, _, off) = subtables.find(|&&(p, e, _)| p == platform && e == encoding)?;
        self.read(off, code)
    }

    /// Look `code` up in the subtable at `off`; None if it is not mapped, or
    /// to glyph 0.
    fn read(&self, off: usize, code: u32) -> Option<u16> {
        let d = &self.data;
        let gid = match be16(d, off)? {
            // Byte encoding table.
            0 if code < 256 => *d.get(off + 6 + code as usize)? as u16,
            // Segment mapping to delta values (BMP).
            4 => {
                let code = u16::try_from(code).ok()?;
                let segx2 = be16(d, off + 6)? as usize;
                let ends = off + 14;
                let starts = ends + segx2 + 2;
                let deltas = starts + segx2;
                let ranges = deltas + segx2;
                let i = 2 * d
                    .get(ends..ends + segx2)?
                    .as_chunks::<2>()
                    .0
                    .partition_point(|&end| u16::from_be_bytes(end) < code);
                if i >= segx2 {
                    return None;
                }
                let start = be16(d, starts + i)?;
                if start > code {
                    return None;
                }
                let delta = be16(d, deltas + i)?;
                let range_off = be16(d, ranges + i)? as usize;
                if range_off == 0 {
                    code.wrapping_add(delta)
                } else {
                    let idx = ranges + i + range_off + 2 * (code - start) as usize;
                    let g = be16(d, idx)?;
                    if g == 0 {
                        return None;
                    }
                    g.wrapping_add(delta)
                }
            }
            // Trimmed table mapping.
            6 => {
                let first = be16(d, off + 6)? as u32;
                let count = be16(d, off + 8)? as u32;
                if code < first || code >= first + count {
                    return None;
                }
                be16(d, off + 10 + 2 * (code - first) as usize)?
            }
            // Segmented coverage.
            12 => {
                let groups = d.get(off + 16..)?.as_chunks::<12>().0;
                let groups = groups.get(..be32(d, off + 12)? as usize)?;
                let i = groups.partition_point(|g| be32(g, 4).is_some_and(|end| end < code));
                let group = groups.get(i)?;
                let (start, first) = (be32(group, 0)?, be32(group, 8)?);
                u16::try_from(first.checked_add(code.checked_sub(start)?)?).ok()?
            }
            _ => return None,
        };
        (gid != 0).then_some(gid)
    }
}

/// Most tables a font may list. Real fonts have a few dozen; the directory is
/// scanned once per table on rebuild.
const MAX_TABLES: usize = 1024;

/// The directory's tags, in order. None when a tag repeats, the directory is
/// implausibly long, or the tables claim more bytes than the font holds: a
/// valid sfnt does none of these, and the rebuilds copy each listed table
/// once, so their output stays within the input size.
pub(crate) fn table_tags(font: &[u8]) -> Option<Vec<[u8; 4]>> {
    let n = be16(font, 4)? as usize;
    if n > MAX_TABLES {
        return None;
    }
    let mut tags = Vec::with_capacity(n);
    let mut seen = std::collections::BTreeSet::new();
    let mut total = 0usize;
    for i in 0..n {
        let rec = 12 + i * 16;
        let tag: [u8; 4] = font.get(rec..rec + 4)?.try_into().ok()?;
        if !seen.insert(tag) {
            return None;
        }
        total = total.checked_add(be32(font, rec + 12)? as usize)?;
        tags.push(tag);
    }
    (total <= font.len()).then_some(tags)
}

pub(crate) fn find_table(font: &[u8], tag: &[u8; 4]) -> Option<(usize, usize)> {
    let n = be16(font, 4)? as usize;
    for i in 0..n {
        let rec = 12 + i * 16;
        if font.get(rec..rec + 4)? == tag {
            let off = be32(font, rec + 8)? as usize;
            let len = be32(font, rec + 12)? as usize;
            if off.checked_add(len)? <= font.len() {
                return Some((off, len));
            }
        }
    }
    None
}

/// Tables that never index by glyph id: safe to carry over unchanged, but
/// for the glyph names in `post` (see truncate_post).
const CARRY_TABLES: &[&[u8; 4]] = &[
    b"cmap", b"cvt ", b"fpgm", b"prep", b"name", b"post", b"OS/2", b"gasp", b"PCLT", b"STAT",
];
/// Optional tables no PDF consumer reads: per-glyph acceleration caches,
/// ClearType merge classes and baseline data. Safe to drop outright.
const DROP_TABLES: &[&[u8; 4]] = &[b"hdmx", b"LTSH", b"VDMX", b"MERG", b"BASE"];

/// Truncate a TrueType font program to `count` glyph slots, rebuilding
/// glyf/loca/hmtx/maxp/hhea/head. Glyphs below the cutoff are byte-identical
/// to the original, except that with `keep`, glyphs outside it get an empty
/// outline (their slot, metrics and id stay). None = the font has a
/// structure we do not handle.
fn truncate_truetype(font: &[u8], count: u16, keep: Option<&BTreeSet<u16>>) -> Option<Vec<u8>> {
    if be32(font, 0)? != 0x0001_0000 {
        return None;
    }
    let numtables = table_tags(font)?.len();
    // Reject fonts with tables we have no policy for (e.g. vertical metrics,
    // which would also need truncating).
    for i in 0..numtables {
        let tag: &[u8; 4] = font.get(12 + i * 16..16 + i * 16)?.try_into().ok()?;
        let known = matches!(
            tag.as_slice(),
            b"glyf" | b"loca" | b"head" | b"hhea" | b"hmtx" | b"maxp" | b"vhea" | b"vmtx"
        ) || CARRY_TABLES.contains(&tag)
            || DROP_TABLES.contains(&tag);
        if !known {
            return None;
        }
    }

    let (head_o, head_l) = find_table(font, b"head")?;
    let (maxp_o, maxp_l) = find_table(font, b"maxp")?;
    let (hhea_o, hhea_l) = find_table(font, b"hhea")?;
    let (hmtx_o, hmtx_l) = find_table(font, b"hmtx")?;
    let (loca_o, loca_l) = find_table(font, b"loca")?;
    let (glyf_o, glyf_l) = find_table(font, b"glyf")?;
    if head_l < 54 || maxp_l < 6 || hhea_l < 36 {
        return None;
    }
    let old_count = be16(font, maxp_o + 4)? as usize;
    let count = count as usize;
    if count == 0 || count > old_count {
        return None;
    }
    let long_loca = match be16(font, head_o + 50)? {
        0 => false,
        1 => true,
        _ => return None,
    };
    let loca_at = |i: usize| -> Option<usize> {
        if long_loca {
            Some(be32(font, loca_o + i * 4)? as usize)
        } else {
            Some(be16(font, loca_o + i * 2)? as usize * 2)
        }
    };
    if long_loca && loca_l < (old_count + 1) * 4 {
        return None;
    }
    if !long_loca && loca_l < (old_count + 1) * 2 {
        return None;
    }

    // glyf/loca: glyph data below the cutoff is carried over verbatim.
    // Offsets must not go backwards anywhere: the data of a glyph could then
    // lie past the cutoff, and overlapping glyphs would each be copied in
    // full, growing the table far beyond its size.
    let mut prev = 0;
    for i in 0..=old_count {
        let v = loca_at(i)?;
        if v < prev {
            return None;
        }
        prev = v;
    }
    let glyf_end = loca_at(count)?;
    if glyf_end > glyf_l {
        return None;
    }
    let mut new_glyf;
    let mut new_loca = Vec::with_capacity((count + 1) * 4);
    let mut out_long = long_loca;
    match keep {
        None => {
            new_glyf = font.get(glyf_o..glyf_o + glyf_end)?.to_vec();
            for i in 0..=count {
                let v = loca_at(i)?;
                if long_loca {
                    new_loca.extend_from_slice(&(v as u32).to_be_bytes());
                } else {
                    new_loca.extend_from_slice(&((v / 2) as u16).to_be_bytes());
                }
            }
        }
        Some(keep) => {
            // Rebuilt glyph by glyph, long offsets, each glyph 4-aligned.
            out_long = true;
            new_glyf = Vec::new();
            for i in 0..count {
                new_loca.extend_from_slice(&(new_glyf.len() as u32).to_be_bytes());
                if keep.contains(&(i as u16)) {
                    let (s, e) = (loca_at(i)?, loca_at(i + 1)?);
                    if e < s || e > glyf_l {
                        return None;
                    }
                    new_glyf.extend_from_slice(font.get(glyf_o + s..glyf_o + e)?);
                    new_glyf.resize(new_glyf.len().div_ceil(4) * 4, 0);
                }
            }
            new_loca.extend_from_slice(&(new_glyf.len() as u32).to_be_bytes());
        }
    }

    // hmtx: full longHorMetric per kept glyph (numberOfHMetrics = count).
    let old_nhm = be16(font, hhea_o + 34)? as usize;
    if old_nhm == 0 {
        return None;
    }
    let metric = |gid: usize| -> Option<(u16, u16)> {
        if gid < old_nhm {
            Some((
                be16(font, hmtx_o + gid * 4)?,
                be16(font, hmtx_o + gid * 4 + 2)?,
            ))
        } else {
            let advance = be16(font, hmtx_o + (old_nhm - 1) * 4)?;
            let lsb_off = hmtx_o + old_nhm * 4 + (gid - old_nhm) * 2;
            if lsb_off + 2 <= hmtx_o + hmtx_l {
                Some((advance, be16(font, lsb_off)?))
            } else {
                Some((advance, 0))
            }
        }
    };
    let mut new_hmtx = Vec::with_capacity(count * 4);
    for gid in 0..count {
        let (adv, lsb) = metric(gid)?;
        new_hmtx.extend_from_slice(&adv.to_be_bytes());
        new_hmtx.extend_from_slice(&lsb.to_be_bytes());
    }

    // vmtx: the same layout as hmtx (numOfLongVerMetrics in vhea), so the
    // same rebuild: one full vertical metric per kept slot.
    let vertical = match (find_table(font, b"vhea"), find_table(font, b"vmtx")) {
        (Some((vhea_o, vhea_l)), Some((vmtx_o, vmtx_l))) if vhea_l >= 36 => {
            let nvm = be16(font, vhea_o + 34)? as usize;
            if nvm == 0 {
                return None;
            }
            let mut new_vmtx = Vec::with_capacity(count * 4);
            for gid in 0..count {
                let (adv, tsb) = if gid < nvm {
                    (
                        be16(font, vmtx_o + gid * 4)?,
                        be16(font, vmtx_o + gid * 4 + 2)?,
                    )
                } else {
                    let advance = be16(font, vmtx_o + (nvm - 1) * 4)?;
                    let off = vmtx_o + nvm * 4 + (gid - nvm) * 2;
                    (
                        advance,
                        if off + 2 <= vmtx_o + vmtx_l {
                            be16(font, off)?
                        } else {
                            0
                        },
                    )
                };
                new_vmtx.extend_from_slice(&adv.to_be_bytes());
                new_vmtx.extend_from_slice(&tsb.to_be_bytes());
            }
            let mut new_vhea = font.get(vhea_o..vhea_o + vhea_l)?.to_vec();
            new_vhea[34..36].copy_from_slice(&(count as u16).to_be_bytes());
            Some((new_vhea, new_vmtx))
        }
        (None, None) => None,
        _ => return None, // one without the other: malformed
    };

    let mut new_maxp = font.get(maxp_o..maxp_o + maxp_l)?.to_vec();
    new_maxp[4..6].copy_from_slice(&(count as u16).to_be_bytes());
    let mut new_hhea = font.get(hhea_o..hhea_o + hhea_l)?.to_vec();
    new_hhea[34..36].copy_from_slice(&(count as u16).to_be_bytes());
    let mut new_head = font.get(head_o..head_o + head_l)?.to_vec();
    new_head[8..12].fill(0); // checkSumAdjustment, recomputed below
    if out_long {
        new_head[50..52].copy_from_slice(&1u16.to_be_bytes());
    }

    // Reassemble, keeping the original table order for the survivors.
    let mut tables: Vec<([u8; 4], Vec<u8>)> = Vec::new();
    for i in 0..numtables {
        let tag: [u8; 4] = font.get(12 + i * 16..16 + i * 16)?.try_into().ok()?;
        if DROP_TABLES.contains(&&tag) {
            continue;
        }
        let content = match &tag {
            b"glyf" => new_glyf.clone(),
            b"loca" => new_loca.clone(),
            b"hmtx" => new_hmtx.clone(),
            b"maxp" => new_maxp.clone(),
            b"hhea" => new_hhea.clone(),
            b"head" => new_head.clone(),
            b"vhea" => vertical.as_ref()?.0.clone(),
            b"vmtx" => vertical.as_ref()?.1.clone(),
            b"post" => {
                let (o, l) = find_table(font, b"post")?;
                truncate_post(font.get(o..o + l)?, old_count, count)?
            }
            _ => {
                let (o, l) = find_table(font, &tag)?;
                font.get(o..o + l)?.to_vec()
            }
        };
        tables.push((tag, content));
    }
    Some(assemble_font(&tables))
}

/// A `post` table for the first `count` of `old_count` glyphs. The formats
/// that name glyphs start with their number, which must be that of `maxp`:
/// otherwise viewers ignore the names, and may find glyphs by name only. None
/// = the table cannot be read.
fn truncate_post(post: &[u8], old_count: usize, count: usize) -> Option<Vec<u8>> {
    const HEADER: usize = 32;
    /// Names that need no string: the Macintosh glyph order.
    const MAC_NAMES: usize = 258;
    let named = match be32(post, 0)? {
        0x0002_0000 => 2,
        0x0002_5000 => 1, // an offset per glyph, of one byte
        _ => return Some(post.to_vec()),
    };
    if be16(post, HEADER)? as usize != old_count {
        return Some(post.to_vec()); // ignored as it is
    }
    let list = HEADER + 2;
    let mut out = post.get(..HEADER)?.to_vec();
    out.extend_from_slice(&(count as u16).to_be_bytes());
    out.extend_from_slice(post.get(list..list + count * named)?);
    if named == 1 {
        return Some(out);
    }
    // The strings of glyphs that are gone usually come last.
    let used = (0..count)
        .filter_map(|g| (be16(post, list + g * 2)? as usize + 1).checked_sub(MAC_NAMES))
        .max()
        .unwrap_or(0);
    let start = list + old_count * 2;
    let mut end = start;
    for _ in 0..used {
        end += 1 + *post.get(end)? as usize;
    }
    out.extend_from_slice(post.get(start..end)?);
    Some(out)
}

fn table_checksum(data: &[u8]) -> u32 {
    let mut sum = 0u32;
    for chunk in data.chunks(4) {
        let mut word = [0u8; 4];
        word[..chunk.len()].copy_from_slice(chunk);
        sum = sum.wrapping_add(u32::from_be_bytes(word));
    }
    sum
}

/// Build an sfnt from (tag, content) pairs: directory (sorted by tag, as the
/// spec requires), checksums, and head.checkSumAdjustment.
pub(crate) fn assemble_font(tables: &[([u8; 4], Vec<u8>)]) -> Vec<u8> {
    let n = tables.len();
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by_key(|&i| tables[i].0);
    let entry_selector = (n as f32).log2() as u16;
    let search_range = (1u16 << entry_selector) * 16;
    let mut out = Vec::new();
    out.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    out.extend_from_slice(&(n as u16).to_be_bytes());
    out.extend_from_slice(&search_range.to_be_bytes());
    out.extend_from_slice(&entry_selector.to_be_bytes());
    out.extend_from_slice(&(n as u16 * 16 - search_range).to_be_bytes());

    let mut offset = 12 + n * 16;
    let mut head_pos = None;
    let mut records = Vec::new();
    for &i in &order {
        let (tag, content) = &tables[i];
        let padded = content.len().div_ceil(4) * 4;
        records.push((*tag, table_checksum(content), offset, content.len()));
        if tag == b"head" {
            head_pos = Some(offset);
        }
        offset += padded;
    }
    for (tag, cksum, off, len) in &records {
        out.extend_from_slice(tag);
        out.extend_from_slice(&cksum.to_be_bytes());
        out.extend_from_slice(&(*off as u32).to_be_bytes());
        out.extend_from_slice(&(*len as u32).to_be_bytes());
    }
    for &i in &order {
        let content = &tables[i].1;
        out.extend_from_slice(content);
        out.resize(out.len().div_ceil(4) * 4, 0);
    }
    if let Some(pos) = head_pos {
        let adjustment = 0xB1B0_AFBAu32.wrapping_sub(table_checksum(&out));
        out[pos + 8..pos + 12].copy_from_slice(&adjustment.to_be_bytes());
    }
    out
}

/// Glyph ids with a non-empty outline (their loca range has length > 0).
pub(crate) fn outlined_gids(font: &[u8]) -> Option<BTreeSet<u16>> {
    let (head_o, _) = find_table(font, b"head")?;
    let (maxp_o, _) = find_table(font, b"maxp")?;
    let (loca_o, loca_l) = find_table(font, b"loca")?;
    let count = be16(font, maxp_o + 4)? as usize;
    let long = be16(font, head_o + 50)? == 1;
    if (long && loca_l < (count + 1) * 4) || (!long && loca_l < (count + 1) * 2) {
        return None;
    }
    let at = |i: usize| -> Option<usize> {
        if long {
            Some(be32(font, loca_o + i * 4)? as usize)
        } else {
            Some(be16(font, loca_o + i * 2)? as usize * 2)
        }
    };
    let mut set = BTreeSet::new();
    for i in 0..count {
        if at(i + 1)? > at(i)? {
            set.insert(i as u16);
        }
    }
    Some(set)
}

/// Add the components of composite glyphs (transitively) to `gids`.
pub(crate) fn add_composite_closure(font: &[u8], gids: &mut BTreeSet<u16>) -> Option<()> {
    let (head_o, _) = find_table(font, b"head")?;
    let (loca_o, _) = find_table(font, b"loca")?;
    let (glyf_o, glyf_l) = find_table(font, b"glyf")?;
    let long = be16(font, head_o + 50)? == 1;
    let at = |i: usize| -> Option<usize> {
        if long {
            Some(be32(font, loca_o + i * 4)? as usize)
        } else {
            Some(be16(font, loca_o + i * 2)? as usize * 2)
        }
    };
    let mut queue: Vec<u16> = gids.iter().copied().collect();
    while let Some(gid) = queue.pop() {
        let (start, end) = (at(gid as usize)?, at(gid as usize + 1)?);
        if start == end {
            continue;
        }
        // Subtraction, not start + 10: offsets come from the font, and on
        // 32-bit targets (wasm) that sum can wrap past the check.
        if end > glyf_l || start > end || end - start < 10 {
            return None;
        }
        let g = font.get(glyf_o + start..glyf_o + end)?;
        let contours = i16::from_be_bytes([g[0], g[1]]);
        if contours >= 0 {
            continue;
        }
        // Composite glyph: walk the component records.
        let mut p = 10;
        loop {
            let flags = be16(g, p)?;
            let component = be16(g, p + 2)?;
            if gids.insert(component) {
                queue.push(component);
            }
            p += 4;
            p += if flags & 0x0001 != 0 { 4 } else { 2 }; // args
            if flags & 0x0008 != 0 {
                p += 2;
            } else if flags & 0x0040 != 0 {
                p += 4;
            } else if flags & 0x0080 != 0 {
                p += 8;
            }
            if flags & 0x0020 == 0 {
                break;
            }
        }
    }
    Some(())
}

// ---------------------------------------------------------------------------
// Top level.

/// Shrink embedded TrueType programs to the glyph slots the document can
/// reach. With `drop_outlines`, also empty the outlines of glyphs no shown
/// text reaches (opt-in; see CompressOptions::subset_outlines). Returns
/// (programs shrunk, stream bytes saved). `usage` is what
/// [`collect_font_usage`] found.
pub(crate) fn subset_truetype_fonts(
    doc: &mut Document,
    usage: Option<&FontUsage>,
    log: &mut Vec<String>,
    drop_outlines: bool,
) -> (usize, i64) {
    let batch = crate::parallel::batch_bytes();
    subset_truetype_fonts_in(doc, usage, log, drop_outlines, batch)
}

/// `subset_truetype_fonts`, compressing `batch` bytes of programs at a time
/// (any batch gives the same result).
fn subset_truetype_fonts_in(
    doc: &mut Document,
    usage: Option<&FontUsage>,
    log: &mut Vec<String>,
    drop_outlines: bool,
    batch: usize,
) -> (usize, i64) {
    let Some(usage) = usage else {
        log.push("font subsetting: skipped (document outside the walker's model)".into());
        return (0, 0);
    };
    let programs = ProgramText::of(doc, usage);

    // Truncated programs are compressed together (on several threads) and
    // then applied in program order, as one after another would be: each
    // program writes only its own stream, and one read through a reference
    // (which may lead to a pending one) is read after the pending ones are
    // applied.
    struct Truncated {
        program_id: ObjectId,
        old_stored: usize,
        old_slots: u16,
        count: u32,
        emptied: usize,
        stream: Stream,
    }
    let mut shrunk = 0usize;
    let mut saved = 0i64;
    let mut apply = |doc: &mut Document, pending: Vec<Truncated>| {
        let (meta, streams): (Vec<_>, Vec<_>) = pending
            .into_iter()
            .map(|t| {
                (
                    (t.program_id, t.old_stored, t.old_slots, t.count, t.emptied),
                    t.stream,
                )
            })
            .unzip();
        let compressed = crate::parallel::compress_streams(streams);
        for ((program_id, old_stored, old_slots, count, emptied), new_stream) in
            meta.into_iter().zip(compressed)
        {
            let new_stored = new_stream.content.len();
            if new_stored >= old_stored {
                continue;
            }
            doc.objects.insert(program_id, Object::Stream(new_stream));
            log.push(format!(
                "font program {} {}: {} -> {} glyph slots{}, {} -> {} bytes stored",
                program_id.0,
                program_id.1,
                old_slots,
                count,
                if emptied > 0 {
                    format!(", {emptied} unused outlines emptied")
                } else {
                    String::new()
                },
                old_stored,
                new_stored
            ));
            saved += old_stored as i64 - new_stored as i64;
            shrunk += 1;
        }
    };
    let mut pending: Vec<Truncated> = Vec::new();
    let mut held = 0usize;
    for program_id in programs.ids() {
        // A program reached through a reference may be one still pending:
        // apply those first, so it is read as it would be one at a time.
        if !matches!(doc.objects.get(&program_id), Some(Object::Stream(_))) {
            apply(doc, std::mem::take(&mut pending));
            held = 0;
        }
        let Ok(Object::Stream(stream)) = doc.get_object(program_id) else {
            continue;
        };
        if !matches!(
            filter_names(&stream.dict)
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .as_slice(),
            [] | ["FlateDecode"]
        ) {
            continue;
        }
        let old_stored = stream.content.len();
        let Ok(font) = inflate(stream, MAX_INFLATE) else {
            continue;
        };

        // Keep set: every outlined glyph, every glyph shown text resolves to,
        // composite closure, and glyph 0. By default outlines are never
        // dropped, so a wrong usage resolution can at worst keep too much.
        // With drop_outlines the outlined glyphs no text reaches go too; the
        // usage resolution (every viewer lookup path, unioned) is then what
        // keeps every shown glyph.
        let Some(outlined) = outlined_gids(&font) else {
            continue;
        };
        let mut keep: BTreeSet<u16> = if drop_outlines {
            BTreeSet::new()
        } else {
            outlined.clone()
        };
        keep.insert(0);
        let Some(shown) = programs.glyphs(program_id, &CmapIndex::parse(&font)) else {
            continue;
        };
        keep.extend(shown);
        if add_composite_closure(&font, &mut keep).is_none() {
            continue;
        }
        let count = keep.iter().max().map(|&m| m as u32 + 1).unwrap_or(1);
        if count > u16::MAX as u32 {
            continue;
        }
        let old_slots = find_table(&font, b"maxp")
            .and_then(|(o, _)| be16(&font, o + 4))
            .unwrap_or(0);
        let emptied = if drop_outlines {
            outlined.iter().filter(|g| !keep.contains(g)).count()
        } else {
            0
        };
        let Some(new_font) = truncate_truetype(&font, count as u16, (emptied > 0).then_some(&keep))
        else {
            continue;
        };
        if new_font.len() >= font.len() {
            continue;
        }

        // Build the replacement aside so the size guard can still reject it
        // after compression.
        let mut new_stream = stream.clone();
        new_stream.dict.set("Length1", new_font.len() as i64);
        for key in ["Filter", "DecodeParms", "DP"] {
            new_stream.dict.remove(key.as_bytes());
        }
        new_stream.dict.set("Length", new_font.len() as i64);
        new_stream.set_content(new_font);
        new_stream.allows_compression = true;
        held += new_stream.content.len();
        pending.push(Truncated {
            program_id,
            old_stored,
            old_slots,
            count,
            emptied,
            stream: new_stream,
        });
        // Compressed a batch at a time (see parallel::batch_bytes).
        if held > batch {
            apply(doc, std::mem::take(&mut pending));
            held = 0;
        }
    }
    apply(doc, pending);
    (shrunk, saved)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An sfnt directory listing `tags`, each pointing at `len` bytes at
    /// the same offset after the directory.
    fn directory(tags: &[&[u8; 4]], len: u32) -> Vec<u8> {
        let mut f = vec![0, 1, 0, 0];
        f.extend_from_slice(&(tags.len() as u16).to_be_bytes());
        f.extend_from_slice(&[0; 6]);
        let off = 12 + 16 * tags.len() as u32;
        for t in tags {
            f.extend_from_slice(*t);
            f.extend_from_slice(&[0; 4]);
            f.extend_from_slice(&off.to_be_bytes());
            f.extend_from_slice(&len.to_be_bytes());
        }
        f.resize(off as usize + len as usize, 0);
        f
    }

    #[test]
    fn table_directory_must_not_repeat_or_overclaim() {
        assert_eq!(
            table_tags(&directory(&[b"cvt ", b"kern"], 8)).map(|t| t.len()),
            Some(2)
        );
        // A repeated tag would be copied once per entry on rebuild.
        assert!(table_tags(&directory(&[b"cvt ", b"cvt "], 8)).is_none());
        // Distinct tags sharing one region claim more bytes than exist.
        let shared = directory(&[b"cvt ", b"fpgm", b"prep"], 1000);
        assert!(table_tags(&shared).is_none());
    }

    #[test]
    fn composite_closure_guard_does_not_rely_on_wrapping_addition() {
        // loca[0] = 0xFFFFFFFF, loca[1] = 9 with glyf at offset 0: on 32-bit
        // targets start + 10 used to wrap below end and slice backwards.
        let mut f = directory(&[b"glyf", b"head", b"loca"], 0);
        let n = 3usize;
        let set = |f: &mut Vec<u8>, i: usize, off: u32, len: u32| {
            f[12 + 16 * i + 8..12 + 16 * i + 12].copy_from_slice(&off.to_be_bytes());
            f[12 + 16 * i + 12..12 + 16 * i + 16].copy_from_slice(&len.to_be_bytes());
        };
        let head_at = 12 + 16 * n;
        let loca_at = head_at + 54;
        f.resize(loca_at + 8, 0);
        set(&mut f, 0, 0, 64);
        set(&mut f, 1, head_at as u32, 54);
        set(&mut f, 2, loca_at as u32, 8);
        f[head_at + 50..head_at + 52].copy_from_slice(&1u16.to_be_bytes());
        f[loca_at..loca_at + 4].copy_from_slice(&u32::MAX.to_be_bytes());
        f[loca_at + 4..loca_at + 8].copy_from_slice(&9u32.to_be_bytes());
        assert!(add_composite_closure(&f, &mut BTreeSet::from([0u16])).is_none());
    }

    /// One page drawing text with font F1; returns (doc, catalog, page,
    /// F1 id, spare font id F2).
    fn doc_with_text_page() -> (Document, ObjectId, ObjectId, ObjectId, ObjectId) {
        let mut doc = Document::with_version("1.5");
        let font = |name: &str| {
            let mut f = Dictionary::new();
            f.set("Type", Object::Name(b"Font".to_vec()));
            f.set("Subtype", Object::Name(b"TrueType".to_vec()));
            f.set("BaseFont", Object::Name(name.as_bytes().to_vec()));
            f
        };
        let f1 = doc.add_object(font("F1Font"));
        let f2 = doc.add_object(font("F2Font"));
        let content = doc.add_object(Stream::new(
            Dictionary::new(),
            b"BT /F1 12 Tf (A) Tj ET".to_vec(),
        ));
        let mut fonts = Dictionary::new();
        fonts.set("F1", Object::Reference(f1));
        let mut res = Dictionary::new();
        res.set("Font", Object::Dictionary(fonts));
        let pages_id = doc.new_object_id();
        let mut page = Dictionary::new();
        page.set("Type", Object::Name(b"Page".to_vec()));
        page.set("Parent", Object::Reference(pages_id));
        page.set("Contents", Object::Reference(content));
        page.set("Resources", Object::Dictionary(res));
        let page_id = doc.add_object(page);
        let mut pages = Dictionary::new();
        pages.set("Type", Object::Name(b"Pages".to_vec()));
        pages.set("Kids", Object::Array(vec![Object::Reference(page_id)]));
        pages.set("Count", 1i64);
        doc.objects.insert(pages_id, Object::Dictionary(pages));
        let mut catalog = Dictionary::new();
        catalog.set("Type", Object::Name(b"Catalog".to_vec()));
        catalog.set("Pages", Object::Reference(pages_id));
        let catalog_id = doc.add_object(catalog);
        doc.trailer.set("Root", Object::Reference(catalog_id));
        (doc, catalog_id, page_id, f1, f2)
    }

    fn font_resources(id: ObjectId) -> Dictionary {
        let mut fonts = Dictionary::new();
        fonts.set("Helv", Object::Reference(id));
        let mut res = Dictionary::new();
        res.set("Font", Object::Dictionary(fonts));
        res
    }

    #[test]
    fn empty_form_is_walked_but_its_fonts_are_kept_whole() {
        let (mut doc, catalog, _, f1, f2) = doc_with_text_page();
        let mut form = Dictionary::new();
        form.set("Fields", Object::Array(vec![]));
        form.set("DR", Object::Dictionary(font_resources(f2)));
        if let Ok(Object::Dictionary(c)) = doc.get_object_mut(catalog) {
            c.set("AcroForm", Object::Dictionary(form));
        }
        let usage = collect_font_usage(&doc).expect("an empty form is walkable");
        assert!(usage.strings.contains_key(&f1));
        assert!(usage.tainted.contains(&f2) && !usage.tainted.contains(&f1));

        // A form with a field can synthesize appearances: no subsetting.
        let field = doc.add_object(Dictionary::new());
        if let Ok(Object::Dictionary(c)) = doc.get_object_mut(catalog)
            && let Ok(Object::Dictionary(form)) = c.get_mut(b"AcroForm")
        {
            form.set("Fields", Object::Array(vec![Object::Reference(field)]));
        }
        assert!(collect_font_usage(&doc).is_none());
    }

    #[test]
    fn content_that_does_not_parse_to_the_end_stops_the_walk() {
        let (mut doc, _, page, _, _) = doc_with_text_page();
        // Garbage mid-stream: a lenient parser would return only the
        // first text object, missing (B), which a viewer still draws.
        let bad = doc.add_object(Stream::new(
            Dictionary::new(),
            b"BT /F1 12 Tf (A) Tj ET <zz> BT /F1 12 Tf (B) Tj ET".to_vec(),
        ));
        if let Ok(Object::Dictionary(p)) = doc.get_object_mut(page) {
            p.set("Contents", Object::Reference(bad));
        }
        assert!(collect_font_usage(&doc).is_none());
    }

    #[test]
    fn regenerable_annotation_fonts_are_kept_whole() {
        let (mut doc, _, page, f1, f2) = doc_with_text_page();
        let mut ap_dict = Dictionary::new();
        ap_dict.set("Subtype", Object::Name(b"Form".to_vec()));
        ap_dict.set("Resources", Object::Dictionary(font_resources(f2)));
        let ap = doc.add_object(Stream::new(ap_dict, b"BT /Helv 9 Tf (A) Tj ET".to_vec()));
        let mut n = Dictionary::new();
        n.set("N", Object::Reference(ap));
        let mut annot = Dictionary::new();
        annot.set("Subtype", Object::Name(b"FreeText".to_vec()));
        annot.set("DA", Object::string_literal("/Helv 9 Tf 0 g"));
        annot.set("AP", Object::Dictionary(n));
        let annot = doc.add_object(annot);
        if let Ok(Object::Dictionary(p)) = doc.get_object_mut(page) {
            p.set("Annots", Object::Array(vec![Object::Reference(annot)]));
        }
        let usage = collect_font_usage(&doc).expect("a /DA annotation no longer stops the walk");
        assert!(usage.tainted.contains(&f2) && !usage.tainted.contains(&f1));
    }

    #[test]
    fn subsetting_does_not_depend_on_the_batch() {
        // Program 2 is a reference to program 1, so reading it reads what
        // program 1 has become: applied one after another, the second user
        // sees the truncated program. Batched, it must too.
        let (mut doc, _, page, f1, f2) = doc_with_text_page();
        // Both fonts show text.
        let content = doc.add_object(Stream::new(
            Dictionary::new(),
            b"BT /F1 12 Tf (A) Tj /F2 12 Tf (A) Tj ET".to_vec(),
        ));
        let mut fonts = Dictionary::new();
        fonts.set("F1", Object::Reference(f1));
        fonts.set("F2", Object::Reference(f2));
        let mut res = Dictionary::new();
        res.set("Font", Object::Dictionary(fonts));
        if let Ok(Object::Dictionary(p)) = doc.get_object_mut(page) {
            p.set("Contents", Object::Reference(content));
            p.set("Resources", Object::Dictionary(res));
        }
        let p1 = doc.add_object(Stream::new(Dictionary::new(), mini_font()));
        let p2 = doc.add_object(Object::Reference(p1));
        for (font, program) in [(f1, p1), (f2, p2)] {
            let mut desc = Dictionary::new();
            desc.set("Type", Object::Name(b"FontDescriptor".to_vec()));
            desc.set("Flags", 32i64);
            desc.set("FontFile2", Object::Reference(program));
            let desc = doc.add_object(desc);
            if let Ok(Object::Dictionary(f)) = doc.get_object_mut(font) {
                f.set("FontDescriptor", Object::Reference(desc));
                f.set("Encoding", Object::Name(b"WinAnsiEncoding".to_vec()));
            }
        }
        let run = |batch: usize| {
            let mut doc = doc.clone();
            let mut log = Vec::new();
            let stats = {
                let usage = collect_font_usage(&doc);
                subset_truetype_fonts_in(&mut doc, usage.as_ref(), &mut log, true, batch)
            };
            (stats, log, format!("{:?}", doc.objects))
        };
        let one_by_one = run(0);
        assert!(one_by_one.0.0 >= 1, "{:?}", one_by_one.1);
        assert_eq!(run(usize::MAX), one_by_one);
    }

    /// Synthetic 5-slot font: glyph 1 = simple outline, glyph 2 = composite
    /// referencing glyph 4 (also outlined), glyphs 0/3 empty. Long loca,
    /// format 4 cmap mapping 'A' (U+0041) -> gid 1 under (3,1).
    fn mini_font() -> Vec<u8> {
        // glyf: gid1 simple (12 bytes), gid2 composite -> 4 (18 bytes), gid4 simple (12 bytes)
        let simple: Vec<u8> = {
            let mut g = vec![0u8; 12];
            g[0..2].copy_from_slice(&1i16.to_be_bytes()); // one contour
            g
        };
        let composite: Vec<u8> = {
            let mut g = vec![0u8; 18];
            g[0..2].copy_from_slice(&(-1i16).to_be_bytes());
            // flags: ARG_1_AND_2_ARE_WORDS, no MORE_COMPONENTS
            g[10..12].copy_from_slice(&0x0001u16.to_be_bytes());
            g[12..14].copy_from_slice(&4u16.to_be_bytes()); // component gid
            g
        };
        let mut glyf = Vec::new();
        let mut loca_vals = vec![0u32];
        for content in [&[][..], &simple, &composite, &[], &simple] {
            glyf.extend_from_slice(content);
            loca_vals.push(glyf.len() as u32);
        }
        let mut loca = Vec::new();
        for v in &loca_vals {
            loca.extend_from_slice(&v.to_be_bytes());
        }
        let mut head = vec![0u8; 54];
        head[50..52].copy_from_slice(&1i16.to_be_bytes()); // long loca
        let mut maxp = vec![0u8; 6];
        maxp[4..6].copy_from_slice(&5u16.to_be_bytes());
        let mut hhea = vec![0u8; 36];
        hhea[34..36].copy_from_slice(&5u16.to_be_bytes());
        let mut hmtx = Vec::new();
        for gid in 0u16..5 {
            hmtx.extend_from_slice(&(500 + gid * 10).to_be_bytes());
            hmtx.extend_from_slice(&(gid * 3).to_be_bytes());
        }
        // cmap: one (3,1) format-4 subtable, segments ['A'..'A'], [0xFFFF]
        let mut sub = Vec::new();
        sub.extend_from_slice(&4u16.to_be_bytes()); // format
        sub.extend_from_slice(&32u16.to_be_bytes()); // length
        sub.extend_from_slice(&0u16.to_be_bytes()); // language
        sub.extend_from_slice(&4u16.to_be_bytes()); // segCountX2
        sub.extend_from_slice(&[0, 4, 0, 1, 0, 0]); // search params (unused)
        for seg in [[0x41u16, 0xFFFF], [0x41, 0xFFFF], [0xFFC0, 1], [0, 0]] {
            // endCode[], pad, startCode[] handled below; build per-array:
            let _ = seg;
        }
        // arrays: endCode, reservedPad, startCode, idDelta, idRangeOffset
        for v in [0x41u16, 0xFFFF] {
            sub.extend_from_slice(&v.to_be_bytes());
        }
        sub.extend_from_slice(&0u16.to_be_bytes());
        for v in [0x41u16, 0xFFFF] {
            sub.extend_from_slice(&v.to_be_bytes());
        }
        for v in [0xFFC0u16, 1] {
            sub.extend_from_slice(&v.to_be_bytes()); // idDelta: 0x41+0xFFC0=1; 0xFFFF+1=0
        }
        for v in [0u16, 0] {
            sub.extend_from_slice(&v.to_be_bytes());
        }
        let mut cmap = Vec::new();
        cmap.extend_from_slice(&0u16.to_be_bytes());
        cmap.extend_from_slice(&1u16.to_be_bytes());
        cmap.extend_from_slice(&3u16.to_be_bytes());
        cmap.extend_from_slice(&1u16.to_be_bytes());
        cmap.extend_from_slice(&12u32.to_be_bytes());
        cmap.extend_from_slice(&sub);

        let tables: Vec<([u8; 4], Vec<u8>)> = vec![
            (*b"cmap", cmap),
            (*b"glyf", glyf),
            (*b"head", head),
            (*b"hhea", hhea),
            (*b"hmtx", hmtx),
            (*b"loca", loca),
            (*b"maxp", maxp),
        ];
        assemble_font(&tables)
    }

    #[test]
    fn outlines_and_cmap() {
        let font = mini_font();
        assert_eq!(
            outlined_gids(&font)
                .unwrap()
                .into_iter()
                .collect::<Vec<_>>(),
            vec![1, 2, 4]
        );
        let cmap = CmapIndex::parse(&font);
        assert_eq!(cmap.lookup(3, 1, 0x41), Some(1));
        assert_eq!(cmap.lookup(3, 1, 0x42), None);
        assert_eq!(cmap.lookup(3, 0, 0x41), None); // subtable absent
    }

    #[test]
    fn composite_closure_raises_cutoff() {
        let font = mini_font();
        let mut keep: BTreeSet<u16> = [0u16, 2].into_iter().collect();
        add_composite_closure(&font, &mut keep).unwrap();
        assert!(keep.contains(&4), "composite component must be kept");
    }

    #[test]
    fn glyph_names_are_cut_with_the_glyphs() {
        let post = |format: u32, count: u16, rest: &[u8]| {
            let mut t = format.to_be_bytes().to_vec();
            t.resize(32, 7);
            t.extend_from_slice(&count.to_be_bytes());
            t.extend_from_slice(rest);
            t
        };
        // Glyphs 0 .notdef, 1 "bb", 2 "a", 3 A (a Macintosh name), 4 "ccc".
        let list = |ids: &[u16]| ids.iter().flat_map(|i| i.to_be_bytes()).collect::<Vec<_>>();
        let names = [&list(&[0, 259, 258, 36, 260])[..], b"\x01a\x02bb\x03ccc"].concat();
        let full = post(0x0002_0000, 5, &names);
        assert_eq!(truncate_post(&full, 5, 5).unwrap(), full);
        let cut = |count, ids: &[u16], text: &[u8]| {
            assert_eq!(
                truncate_post(&full, 5, count as usize).unwrap(),
                post(0x0002_0000, count, &[&list(ids), text].concat())
            );
        };
        cut(4, &[0, 259, 258, 36], b"\x01a\x02bb");
        cut(1, &[0], b"");
        // One byte a glyph; none; a number that is not the font's.
        let short = post(0x0002_5000, 5, &[1, 2, 3, 4, 5]);
        assert_eq!(
            truncate_post(&short, 5, 2).unwrap(),
            post(0x0002_5000, 2, &[1, 2])
        );
        let none = post(0x0003_0000, 5, &[]);
        assert_eq!(truncate_post(&none, 5, 2).unwrap(), none);
        assert_eq!(truncate_post(&full, 6, 2).unwrap(), full);
        // Names that are not all there.
        assert_eq!(truncate_post(&full[..full.len() - 9], 5, 4), None);
        assert_eq!(truncate_post(&full[..40], 5, 5), None);

        // The whole font.
        let mut tables: Vec<([u8; 4], Vec<u8>)> = table_tags(&mini_font())
            .unwrap()
            .iter()
            .map(|t| {
                let font = mini_font();
                let (o, l) = find_table(&font, t).unwrap();
                (*t, font[o..o + l].to_vec())
            })
            .collect();
        tables.push((*b"post", full));
        let out = truncate_truetype(&assemble_font(&tables), 2, None).unwrap();
        let (o, _) = find_table(&out, b"post").unwrap();
        assert_eq!(be16(&out, o + 32), Some(2));
    }

    #[test]
    fn outlines_that_are_not_in_order_are_left_alone() {
        // Glyph 1 after glyph 4 in the table: cutting at glyph 2 would keep
        // only what is before glyph 2's start.
        let mut font = mini_font();
        let (o, _) = find_table(&font, b"loca").unwrap();
        for (i, v) in [30u32, 30, 0, 18, 18, 30].iter().enumerate() {
            font[o + i * 4..o + i * 4 + 4].copy_from_slice(&v.to_be_bytes());
        }
        assert_eq!(truncate_truetype(&font, 2, None), None);
        assert_eq!(truncate_truetype(&font, 1, None), None);
        assert_eq!(truncate_truetype(&font, 5, None), None);
    }

    /// A byte table (format 0), and one of single characters of format 4 or 12.
    fn bytes(map: &[(u8, u8)]) -> Vec<u8> {
        let mut t = vec![0u8; 262];
        for &(code, gid) in map {
            t[6 + code as usize] = gid;
        }
        t
    }

    fn segments(map: &[(u16, u16)]) -> Vec<u8> {
        let n = map.len() as u16;
        let mut t: Vec<u16> = vec![4, 16 + 8 * n, 0, 2 * n, 0, 0, 0];
        t.extend(map.iter().map(|m| m.0));
        t.push(0);
        t.extend(map.iter().map(|m| m.0));
        t.extend(map.iter().map(|m| m.1.wrapping_sub(m.0)));
        t.extend(map.iter().map(|_| 0));
        t.iter().flat_map(|v| v.to_be_bytes()).collect()
    }

    fn groups(map: &[(u32, u32)]) -> Vec<u8> {
        let mut t = vec![0, 12, 0, 0];
        let rest = [0, 0, map.len() as u32];
        let map = map.iter().flat_map(|&(code, gid)| [code, code, gid]);
        t.extend(rest.into_iter().chain(map).flat_map(u32::to_be_bytes));
        t
    }

    fn post(format: u32, count: u16, rest: &[u8]) -> Vec<u8> {
        let mut t = format.to_be_bytes().to_vec();
        t.resize(32, 0);
        t.extend_from_slice(&count.to_be_bytes());
        t.extend_from_slice(rest);
        t
    }

    #[test]
    fn a_character_is_looked_up_in_all_ways() {
        let gids = |class: &FontClass, cmap: &CmapIndex, code: u8| -> Option<Vec<u16>> {
            let strings = HashSet::from([vec![code]]);
            Some(used_gids(class, &strings, cmap)?.into_iter().collect())
        };
        let win = win_ansi(&[]);
        let dif = win_ansi(&[(1, "A"), (2, "quoteright"), (3, "eacute")]);
        let sym = FontClass::SimpleSymbolic;

        // ISO 32000, 9.6.5.4: a (1, 0) subtable by the code its name has in
        // the Macintosh character set (0xD5 is quoteright, 0x8E eacute).
        let mac = index(
            &[(1, 0, bytes(&[(0x41, 1), (0xD5, 2), (0x8E, 3), (0x92, 4)]))],
            None,
        );
        assert_eq!(gids(&win, &mac, 0x92), Some(vec![2, 4]));
        assert_eq!(gids(&win, &mac, 0xE9), Some(vec![3]));
        assert_eq!(gids(&dif, &mac, 1), Some(vec![1]));
        assert_eq!(gids(&dif, &mac, 2), Some(vec![2]));
        assert_eq!(gids(&dif, &mac, 3), Some(vec![3]));
        assert_eq!(gids(&win, &mac, 0x42), None);

        // Unicode, in any of its subtables.
        let map = [(0x41, 1), (0xAD, 5), (0x2019, 2), (0x2022, 6)];
        let wide = map.map(|(c, g)| (c as u32, g as u32));
        for (p, e, t) in [
            (3, 1, segments(&map)),
            (0, 3, segments(&map)),
            (3, 10, groups(&wide)),
        ] {
            let uni = index(&[(0, 5, vec![0, 14]), (p, e, t)], None);
            assert_eq!(gids(&win, &uni, 0x41), Some(vec![1]));
            assert_eq!(gids(&dif, &uni, 2), Some(vec![2]));
            // The hyphen that is written 0xAD, and codes not in use.
            assert_eq!(gids(&win, &uni, 0xAD), Some(vec![5]));
            assert_eq!(gids(&win, &uni, 0x2D), Some(vec![5]));
            assert_eq!(gids(&win, &uni, 0x81), Some(vec![6]));
            assert_eq!(gids(&win, &uni, 0x7F), Some(vec![6]));
            // Encodings that may be assumed: 0x27 is quoteright in the
            // standard one, 0xD5 in the Macintosh one.
            assert_eq!(gids(&sym, &uni, 0x27), Some(vec![2]));
            assert_eq!(gids(&sym, &uni, 0xD5), Some(vec![2]));
        }

        // The ranges a (3, 0) subtable may have.
        for high in [0, 0xF000, 0xF100, 0xF200] {
            let map = segments(&[(high + 0x41, 7)]);
            let cmap = index(&[(3, 0, map)], None);
            assert_eq!(gids(&sym, &cmap, 0x41), Some(vec![7]));
            assert_eq!(gids(&win, &cmap, 0x41), Some(vec![7]));
        }

        // Glyph names: glyph 1 "A" of the Macintosh order, 2 "eacute" and 3
        // "uni2019" written out.
        let ids: Vec<u8> = [0u16, 36, 258, 259]
            .iter()
            .flat_map(|i| i.to_be_bytes())
            .collect();
        let names = [&ids[..], b"\x06eacute\x07uni2019"].concat();
        let named = index(&[], Some(post(0x0002_0000, 4, &names)));
        assert_eq!(gids(&win, &named, 0x41), Some(vec![1]));
        assert_eq!(gids(&win, &named, 0xE9), Some(vec![2]));
        assert_eq!(gids(&dif, &named, 3), Some(vec![2]));
        assert_eq!(gids(&win, &named, 0x92), Some(vec![3]));
        let order = index(&[], Some(post(0x0001_0000, 0, &[])));
        assert_eq!(gids(&win, &order, 0x41), Some(vec![36]));
        // Glyph 1 is 35 further on in the order, glyph 40 is 4 before.
        let mut offsets = vec![0u8; 41];
        (offsets[1], offsets[40]) = (35, -4i8 as u8);
        let near = index(&[], Some(post(0x0002_5000, 41, &offsets)));
        assert_eq!(gids(&win, &near, 0x41), Some(vec![1, 36, 40]));
    }

    #[test]
    fn character_maps_that_are_not_understood_stop_it() {
        let strings = HashSet::from([vec![0x41]]);
        let a = (1, 0, bytes(&[(0x41, 1)]));
        let gids = |subtables: &[(u16, u16, Vec<u8>)]| {
            used_gids(&win_ansi(&[]), &strings, &index(subtables, None)).map(|g| g.len())
        };
        assert_eq!(gids(std::slice::from_ref(&a)), Some(1));
        // Another format; ranges that are not in order; more than there is.
        assert_eq!(gids(&[a.clone(), (3, 1, vec![0, 2, 0, 0])]), None);
        let turned = segments(&[(0x42, 1), (0x41, 2)]);
        assert_eq!(gids(&[a.clone(), (3, 1, turned)]), None);
        assert_eq!(
            gids(&[a.clone(), (3, 10, groups(&[(0x42, 1), (0x41, 2)]))]),
            None
        );
        assert_eq!(gids(&[a.clone(), (3, 1, vec![])]), None);
        assert_eq!(gids(&vec![a.clone(); MAX_SUBTABLES]), Some(1));
        assert_eq!(gids(&vec![a; MAX_SUBTABLES + 1]), None);
    }

    use crate::model::dictionary;

    fn name(n: &str) -> Object {
        Object::Name(n.as_bytes().to_vec())
    }

    fn drawing(mut dict: Dictionary, fonts: Option<Dictionary>, content: &str) -> Stream {
        if let Some(fonts) = fonts {
            dict.set(
                "Resources",
                Object::Dictionary(dictionary! { "Font" => fonts }),
            );
        }
        Stream::new(dict, content.as_bytes().to_vec())
    }

    /// What the walk finds shown in `font`.
    fn shown(doc: &Document, font: ObjectId) -> Vec<String> {
        let usage = collect_font_usage(doc).unwrap();
        let strings = usage.strings.get(&font).into_iter().flatten();
        let mut text: Vec<String> = strings
            .map(|s| String::from_utf8(s.clone()).unwrap())
            .collect();
        text.sort();
        text
    }

    #[test]
    fn content_without_resources_counts_for_all_it_may_mean() {
        // A form that has its own F1 draws a pattern that has none: it may
        // mean that of the form or that of the page.
        let (mut doc, _, page, f1, f2) = doc_with_text_page();
        let of_type = |t: &str| dictionary! { "Subtype" => name(t) };
        let inner = "BT /F1 9 Tf (B) Tj ET";
        let pattern = doc.add_object(drawing(dictionary! { "PatternType" => 1 }, None, inner));
        let mut form = drawing(
            of_type("Form"),
            Some(dictionary! { "F1" => Object::Reference(f2) }),
            "/P scn BT /F1 9 Tf (C) Tj ET",
        );
        if let Ok(Object::Dictionary(res)) = form.dict.get_mut(b"Resources") {
            let patterns = dictionary! { "P" => Object::Reference(pattern) };
            res.set("Pattern", Object::Dictionary(patterns));
        }
        let form = doc.add_object(form);
        let content = doc.add_object(drawing(
            Dictionary::new(),
            None,
            "BT /F1 9 Tf (A) Tj ET /X Do",
        ));
        if let Ok(Object::Dictionary(p)) = doc.get_object_mut(page) {
            p.set("Contents", Object::Reference(content));
            if let Ok(Object::Dictionary(res)) = p.get_mut(b"Resources") {
                let forms = dictionary! { "X" => Object::Reference(form) };
                res.set("XObject", Object::Dictionary(forms));
            }
        }
        assert_eq!(shown(&doc, f1), ["A", "B"]);
        assert_eq!(shown(&doc, f2), ["B", "C"]);
    }

    #[test]
    fn what_no_page_draws_counts_too() {
        let text = "BT /F2 9 Tf (B) Tj ET";
        let with = |make: &dyn Fn(&mut Document, Dictionary)| {
            let (mut doc, _, _, f1, f2) = doc_with_text_page();
            make(&mut doc, dictionary! { "F2" => Object::Reference(f2) });
            assert_eq!(shown(&doc, f1), ["A"]);
            shown(&doc, f2)
        };
        // A form (of a redaction, say), with and without saying so; a pattern.
        for dict in [
            dictionary! { "Subtype" => name("Form") },
            dictionary! { "BBox" => vec![Object::Integer(0); 4] },
            dictionary! { "PatternType" => 1 },
        ] {
            let found = with(&|doc, fonts| {
                doc.add_object(drawing(dict.clone(), Some(fonts), text));
            });
            assert_eq!(found, ["B"]);
        }
        // A form without resources that only such a form draws. It comes first
        // here, where nothing tells what F2 is.
        let found = with(&|doc, fonts| {
            let form = || dictionary! { "Subtype" => name("Form") };
            let inner = doc.add_object(drawing(form(), None, text));
            let mut outer = drawing(form(), Some(fonts), "/X Do");
            if let Ok(Object::Dictionary(res)) = outer.dict.get_mut(b"Resources") {
                let forms = dictionary! { "X" => Object::Reference(inner) };
                res.set("XObject", Object::Dictionary(forms));
            }
            doc.add_object(outer);
        });
        assert_eq!(found, ["B"]);
        // The template of a page, and a Type 3 font.
        let found = with(&|doc, fonts| {
            let content = doc.add_object(drawing(Dictionary::new(), None, text));
            doc.add_object(dictionary! {
                "Type" => name("Template"),
                "Contents" => Object::Reference(content),
                "Resources" => Object::Dictionary(dictionary! { "Font" => fonts }),
            });
        });
        assert_eq!(found, ["B"]);
        let found = with(&|doc, fonts| {
            let proc = doc.add_object(drawing(Dictionary::new(), None, text));
            doc.add_object(dictionary! {
                "CharProcs" => dictionary! { "a" => Object::Reference(proc) },
                "Resources" => Object::Dictionary(dictionary! { "Font" => fonts }),
            });
        });
        assert_eq!(found, ["B"]);

        // Text whose font nothing tells.
        let (mut doc, ..) = doc_with_text_page();
        let form = dictionary! { "Subtype" => name("Form") };
        doc.add_object(drawing(form, None, text));
        assert!(collect_font_usage(&doc).is_none());
    }

    #[test]
    fn fonts_in_resources_no_content_uses_are_kept_whole() {
        let (mut doc, _, _, f1, f2) = doc_with_text_page();
        let usage = collect_font_usage(&doc).unwrap();
        assert!(usage.tainted.is_empty());
        let fonts = dictionary! { "Helv" => Object::Reference(f2) };
        doc.add_object(dictionary! { "Other" => dictionary! { "Font" => fonts } });
        let f3 = doc.add_object(Dictionary::new());
        let state = vec![Object::Reference(f3), Object::Integer(9)];
        doc.add_object(dictionary! { "Font" => state });
        let usage = collect_font_usage(&doc).unwrap();
        assert_eq!(usage.tainted, HashSet::from([f2, f3]));
        assert!(!usage.tainted.contains(&f1));
    }

    #[test]
    fn every_font_that_uses_a_program_counts() {
        let (mut doc, _, _, f1, f2) = doc_with_text_page();
        let program = doc.add_object(Stream::new(Dictionary::new(), mini_font()));
        let detour = doc.add_object(Object::Reference(program));
        let descriptor = dictionary! { "FontFile2" => Object::Reference(detour) };
        let descriptor = || Object::Dictionary(descriptor.clone());
        for (font, typed) in [(f1, true), (f2, false)] {
            if let Ok(Object::Dictionary(f)) = doc.get_object_mut(font) {
                f.set("FontDescriptor", descriptor());
                if !typed {
                    f.remove(b"Type");
                }
            }
        }
        let known = |doc: &Document| {
            let usage = collect_font_usage(doc).unwrap();
            let (fonts, blocked) = known_fonts(doc, &usage);
            let ids: Vec<ObjectId> = fonts.iter().map(|f| f.0).collect();
            for (_, font) in fonts {
                assert_eq!(font_programs(doc, font, &mut HashSet::new()), [program]);
            }
            (ids, blocked)
        };
        assert_eq!(known(&doc), (vec![f1, f2], HashSet::new()));
        // A CIDFont counts through the font above it, unless text is shown in
        // it directly.
        let cid = doc.add_object(dictionary! {
            "Subtype" => name("CIDFontType2"), "FontDescriptor" => descriptor(),
        });
        assert_eq!(known(&doc), (vec![f1, f2], HashSet::new()));
        let direct = doc.clone();
        let above = dictionary! { "DescendantFonts" => vec![Object::Reference(cid)] };
        let above = doc.add_object(above);
        assert_eq!(known(&doc), (vec![f1, f2, above], HashSet::new()));
        let mut doc = direct;
        let fonts = dictionary! { "F" => Object::Reference(cid) };
        let form = dictionary! { "Subtype" => name("Form") };
        doc.add_object(drawing(form, Some(fonts), "BT /F 9 Tf (A) Tj ET"));
        assert_eq!(known(&doc), (vec![f1, f2], HashSet::from([program])));
        // A font written into the resources has no number to go by.
        let (mut doc, ..) = doc_with_text_page();
        let program = doc.add_object(Stream::new(Dictionary::new(), mini_font()));
        let font = dictionary! {
            "FontDescriptor" => dictionary! { "FontFile2" => Object::Reference(program) },
        };
        doc.add_object(dictionary! { "Font" => dictionary! { "F" => font } });
        let usage = collect_font_usage(&doc).unwrap();
        assert_eq!(known_fonts(&doc, &usage).1, HashSet::from([program]));
    }

    #[test]
    fn a_program_is_shortened_only_if_all_its_fonts_are_understood() {
        let shortened = |encoding: &str, unseen: bool| {
            let (mut doc, _, _, f1, f2) = doc_with_text_page();
            let program = doc.add_object(Stream::new(Dictionary::new(), mini_font()));
            for (font, encoding) in [(f1, "WinAnsiEncoding"), (f2, encoding)] {
                let descriptor = dictionary! {
                    "Flags" => 32, "FontFile2" => Object::Reference(program),
                };
                if let Ok(Object::Dictionary(f)) = doc.get_object_mut(font) {
                    f.set("FontDescriptor", Object::Dictionary(descriptor));
                    f.set("Encoding", name(encoding));
                }
            }
            if unseen {
                // Resources of nothing that is known to show text.
                let fonts = dictionary! { "Helv" => Object::Reference(f2) };
                doc.add_object(dictionary! { "Other" => dictionary! { "Font" => fonts } });
            }
            let usage = collect_font_usage(&doc);
            subset_truetype_fonts(&mut doc, usage.as_ref(), &mut Vec::new(), true).0
        };
        assert_eq!(shortened("WinAnsiEncoding", false), 1);
        assert_eq!(shortened("MacExpertEncoding", false), 0);
        assert_eq!(shortened("WinAnsiEncoding", true), 0);
    }

    #[test]
    fn parameters_of_the_old_data_do_not_stay() {
        let (mut doc, _, _, f1, f2) = doc_with_text_page();
        // As they would be for predicted rows, and one that is not read.
        let old = dictionary! {
            "DecodeParms" => dictionary! { "Predictor" => 1 }, "DP" => 1,
        };
        let program = doc.add_object(Stream::new(old, mini_font()));
        for font in [f1, f2] {
            let descriptor = dictionary! {
                "Flags" => 32, "FontFile2" => Object::Reference(program),
            };
            if let Ok(Object::Dictionary(f)) = doc.get_object_mut(font) {
                f.set("FontDescriptor", Object::Dictionary(descriptor));
                f.set("Encoding", name("WinAnsiEncoding"));
            }
        }
        let usage = collect_font_usage(&doc);
        let shrunk = subset_truetype_fonts(&mut doc, usage.as_ref(), &mut Vec::new(), true).0;
        assert_eq!(shrunk, 1);
        let stream = doc.get_object(program).unwrap().as_stream().unwrap();
        assert!(!crate::filters::has_params(&stream.dict));
    }

    #[test]
    fn a_font_behind_a_detour_is_the_font() {
        let (mut doc, _, _, f1, f2) = doc_with_text_page();
        let detour = doc.add_object(Object::Reference(f2));
        let fonts = dictionary! { "F" => Object::Reference(detour) };
        let form = dictionary! { "Subtype" => name("Form") };
        doc.add_object(drawing(form, Some(fonts), "BT /F 9 Tf (B) Tj ET"));
        assert_eq!(shown(&doc, f1), ["A"]);
        assert_eq!(shown(&doc, f2), ["B"]);
    }

    #[test]
    fn long_text_looks_every_code_up_once() {
        // 8,000 segments, none of which has the code, and 4 million codes.
        let segments = 8000usize;
        let mut sub = vec![0u8; 16 + segments * 8];
        sub[1] = 4;
        sub[6..8].copy_from_slice(&(segments as u16 * 2).to_be_bytes());
        let mut bytes = vec![0u8; 262];
        bytes[6 + 65] = 1;
        let cmap = index(&[(1, 0, bytes), (3, 1, sub.clone()), (3, 0, sub)], None);
        let strings = HashSet::from([vec![65u8; 4_000_000]]);
        let class = win_ansi(&[]);
        let t = std::time::Instant::now();
        for _ in 0..20 {
            let gids = used_gids(&class, &strings, &cmap).unwrap();
            assert_eq!(gids, BTreeSet::from([1]));
        }
        assert!(t.elapsed().as_secs() < 2);
    }

    /// The index of a font with these `cmap` subtables and `post`.
    fn index(subtables: &[(u16, u16, Vec<u8>)], post: Option<Vec<u8>>) -> CmapIndex {
        let mut cmap = vec![0, 0];
        cmap.extend_from_slice(&(subtables.len() as u16).to_be_bytes());
        let mut off = 4 + 8 * subtables.len();
        for (p, e, t) in subtables {
            cmap.extend_from_slice(&p.to_be_bytes());
            cmap.extend_from_slice(&e.to_be_bytes());
            cmap.extend_from_slice(&(off as u32).to_be_bytes());
            off += t.len();
        }
        cmap.extend(subtables.iter().flat_map(|(_, _, t)| t));
        let mut tables = vec![(*b"cmap", cmap)];
        tables.extend(post.map(|p| (*b"post", p)));
        CmapIndex::parse(&assemble_font(&tables))
    }

    fn win_ansi(differences: &[(u8, &str)]) -> FontClass {
        let entry = |&(code, name): &(u8, &str)| {
            let unicode = glyphnames::unicode(name.as_bytes()).unwrap();
            (code, (name.as_bytes().to_vec(), unicode))
        };
        FontClass::SimpleWinAnsi {
            differences: differences.iter().map(entry).collect(),
        }
    }

    #[test]
    fn truncation_preserves_prefix() {
        let font = mini_font();
        // Keep {0,1}: cutoff at 2 slots.
        let out = truncate_truetype(&font, 2, None).unwrap();
        let (maxp_o, _) = find_table(&out, b"maxp").unwrap();
        assert_eq!(be16(&out, maxp_o + 4), Some(2));
        let (hhea_o, _) = find_table(&out, b"hhea").unwrap();
        assert_eq!(be16(&out, hhea_o + 34), Some(2));
        let (hmtx_o, hmtx_l) = find_table(&out, b"hmtx").unwrap();
        assert_eq!(hmtx_l, 8);
        assert_eq!(be16(&out, hmtx_o), Some(500)); // gid 0 advance
        assert_eq!(be16(&out, hmtx_o + 4), Some(510)); // gid 1 advance
        assert_eq!(
            outlined_gids(&out).unwrap().into_iter().collect::<Vec<_>>(),
            vec![1]
        );
        // Glyph 1's bytes survive verbatim.
        let (g_new, _) = find_table(&out, b"glyf").unwrap();
        let (g_old, _) = find_table(&font, b"glyf").unwrap();
        assert_eq!(out[g_new..g_new + 12], font[g_old..g_old + 12]);
        // The whole-font checksum invariant holds.
        assert_eq!(table_checksum(&out), 0xB1B0_AFBA);
    }

    #[test]
    fn dropping_outlines_refuses_overlapping_glyph_ranges() {
        // loca[4] = 0: glyph 3 runs backwards (never kept, never checked
        // before) and glyph 4 spans the whole table, so every kept glyph
        // laid out like it would copy the table again.
        let mut font = mini_font();
        let (lo, _) = find_table(&font, b"loca").unwrap();
        font[lo + 16..lo + 20].copy_from_slice(&0u32.to_be_bytes());
        let keep: BTreeSet<u16> = [0, 2, 4].into_iter().collect();
        assert!(truncate_truetype(&font, 5, Some(&keep)).is_none());
    }

    #[test]
    fn dropping_outlines_keeps_ids_and_kept_bytes() {
        // mini_font: gid 1 simple, gid 2 composite -> 4, gid 4 simple.
        let font = mini_font();
        let keep: BTreeSet<u16> = [0, 2, 4].into_iter().collect();
        let out = truncate_truetype(&font, 5, Some(&keep)).unwrap();
        // gid 1 is emptied; 2 and 4 keep their outlines at the same ids.
        assert_eq!(outlined_gids(&out).unwrap(), [2, 4].into_iter().collect());
        let (maxp_o, _) = find_table(&out, b"maxp").unwrap();
        assert_eq!(be16(&out, maxp_o + 4), Some(5));
        let (head_o, _) = find_table(&out, b"head").unwrap();
        assert_eq!(be16(&out, head_o + 50), Some(1), "rebuilt loca is long");
        let glyph = |f: &[u8], gid: usize| {
            let (lo, _) = find_table(f, b"loca").unwrap();
            let (go, _) = find_table(f, b"glyf").unwrap();
            let s = be32(f, lo + gid * 4).unwrap() as usize;
            let e = be32(f, lo + gid * 4 + 4).unwrap() as usize;
            f[go + s..go + e].to_vec()
        };
        assert_eq!(glyph(&out, 4)[..12], glyph(&font, 4)[..12]);
        assert_eq!(glyph(&out, 2)[..18], glyph(&font, 2)[..18]);
        assert_eq!(table_checksum(&out), 0xB1B0_AFBA);
    }

    #[test]
    fn vertical_metrics_are_truncated_like_horizontal_ones() {
        let base = mini_font();
        // Rebuild mini_font's tables plus vhea (1 long metric) and vmtx.
        let mut tables: Vec<([u8; 4], Vec<u8>)> = Vec::new();
        let n = be16(&base, 4).unwrap() as usize;
        for i in 0..n {
            let tag: [u8; 4] = base[12 + i * 16..16 + i * 16].try_into().unwrap();
            let (o, l) = find_table(&base, &tag).unwrap();
            tables.push((tag, base[o..o + l].to_vec()));
        }
        let mut vhea = vec![0u8; 36];
        vhea[34..36].copy_from_slice(&1u16.to_be_bytes());
        let mut vmtx = Vec::new();
        vmtx.extend_from_slice(&1000u16.to_be_bytes());
        vmtx.extend_from_slice(&7u16.to_be_bytes());
        for tsb in [11u16, 12, 13, 14] {
            vmtx.extend_from_slice(&tsb.to_be_bytes());
        }
        tables.push((*b"vhea", vhea));
        tables.push((*b"vmtx", vmtx));
        let font = assemble_font(&tables);
        let out = truncate_truetype(&font, 3, None).unwrap();
        let (vhea_o, _) = find_table(&out, b"vhea").unwrap();
        assert_eq!(be16(&out, vhea_o + 34), Some(3));
        let (vmtx_o, vmtx_l) = find_table(&out, b"vmtx").unwrap();
        assert_eq!(vmtx_l, 12);
        // gid 2: advance from the last long metric, its own top bearing.
        assert_eq!(be16(&out, vmtx_o + 8), Some(1000));
        assert_eq!(be16(&out, vmtx_o + 10), Some(12));
    }
}
