//! Where images are shown: walks every page's content stream (and nested form XObjects),
//! tracking the transformation matrix, and records the largest size at which each image
//! XObject is drawn. The image rewriter turns that into an effective DPI.

use std::collections::{HashMap, HashSet};

use lopdf::content::Content;
use lopdf::{Dictionary, Document, Object, ObjectId};

/// Largest drawn size of one image, in PDF points (1/72 inch) along its own x and y axes.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Shown {
    pub width_pt: f64,
    pub height_pt: f64,
}

/// Result of [`find_placements`].
#[derive(Debug, Default)]
pub struct Placements {
    pub shown: HashMap<ObjectId, Shown>,
    /// Images also listed in a resource dictionary the walk never used (patterns, Type 3
    /// fonts, annotation appearances, unparsable content): their largest size is unknown.
    pub unknown: HashSet<ObjectId>,
}

impl Placements {
    /// The largest size `id` is drawn at, when every use of it was seen.
    pub fn get(&self, id: ObjectId) -> Option<Shown> {
        if self.unknown.contains(&id) {
            return None;
        }
        self.shown.get(&id).copied()
    }
}

type Matrix = [f64; 6];
const IDENTITY: Matrix = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
const MAX_DEPTH: usize = 12;
const MAX_CONTENT_BUDGET: usize = 256 << 20;

/// `m × ctm` in PDF's row-vector convention (the result of `m cm` on a state with `ctm`).
fn multiply(m: &Matrix, c: &Matrix) -> Matrix {
    [
        m[0] * c[0] + m[1] * c[2],
        m[0] * c[1] + m[1] * c[3],
        m[2] * c[0] + m[3] * c[2],
        m[2] * c[1] + m[3] * c[3],
        m[4] * c[0] + m[5] * c[2] + c[4],
        m[4] * c[1] + m[5] * c[3] + c[5],
    ]
}

fn number(o: &Object) -> Option<f64> {
    match o {
        Object::Integer(i) => Some(*i as f64),
        Object::Real(r) => Some(*r),
        _ => None,
    }
}

fn matrix_from(objs: &[Object]) -> Option<Matrix> {
    if objs.len() != 6 {
        return None;
    }
    let mut m = [0.0; 6];
    for (slot, o) in m.iter_mut().zip(objs) {
        *slot = number(o)?;
    }
    Some(m)
}

fn deref<'a>(doc: &'a Document, o: &'a Object) -> &'a Object {
    doc.dereference(o).map(|(_, o)| o).unwrap_or(o)
}

fn dict_of<'a>(doc: &'a Document, o: Option<&'a Object>) -> Option<&'a Dictionary> {
    match deref(doc, o?) {
        Object::Dictionary(d) => Some(d),
        _ => None,
    }
}

fn is_image(doc: &Document, id: ObjectId) -> bool {
    matches!(doc.get_object(id), Ok(Object::Stream(s)) if s.dict.get(b"Subtype").and_then(Object::as_name).is_ok_and(|n| n == b"Image"))
}

/// The page's own or nearest inherited `/Resources`.
pub(crate) fn page_resources(doc: &Document, page: ObjectId) -> Option<&Dictionary> {
    let mut node = doc.get_dictionary(page).ok()?;
    for _ in 0..64 {
        if let Some(r) = dict_of(doc, node.get(b"Resources").ok()) {
            return Some(r);
        }
        node = doc
            .get_dictionary(node.get(b"Parent").and_then(Object::as_reference).ok()?)
            .ok()?;
    }
    None
}

struct Walker<'a> {
    doc: &'a Document,
    out: Placements,
    /// Addresses of the XObject dictionaries the walk looked names up in.
    used_xobject_dicts: HashSet<usize>,
    /// Remaining decompressed content byte budget across all pages and nested Form XObjects.
    budget: usize,
    /// Images whose use could not be fully followed.
    failed: bool,
}

impl<'a> Walker<'a> {
    fn walk(
        &mut self,
        content: &[u8],
        resources: Option<&'a Dictionary>,
        start: Matrix,
        depth: usize,
        forms: &mut Vec<ObjectId>,
    ) {
        let Ok(content) = Content::decode(content) else {
            self.failed = true;
            return;
        };
        let xobjects = resources.and_then(|r| dict_of(self.doc, r.get(b"XObject").ok()));
        if let Some(x) = xobjects {
            self.used_xobject_dicts
                .insert(x as *const Dictionary as usize);
        }
        let mut ctm = start;
        let mut stack: Vec<Matrix> = Vec::new();
        for op in &content.operations {
            match op.operator.as_str() {
                "q" => stack.push(ctm),
                "Q" => ctm = stack.pop().unwrap_or(start),
                "cm" => {
                    if let Some(m) = matrix_from(&op.operands) {
                        ctm = multiply(&m, &ctm);
                    }
                }
                "Do" => {
                    let Some(Ok(name)) = op.operands.first().map(Object::as_name) else {
                        continue;
                    };
                    let Some(Ok(id)) = xobjects
                        .and_then(|x| x.get(name).ok())
                        .map(Object::as_reference)
                    else {
                        continue;
                    };
                    self.draw(id, resources, ctm, depth, forms);
                }
                _ => {}
            }
        }
    }

    fn draw(
        &mut self,
        id: ObjectId,
        parent_res: Option<&'a Dictionary>,
        ctm: Matrix,
        depth: usize,
        forms: &mut Vec<ObjectId>,
    ) {
        let Ok(Object::Stream(s)) = self.doc.get_object(id) else {
            return;
        };
        match s.dict.get(b"Subtype").and_then(Object::as_name) {
            Ok(b"Image") => {
                let w = ctm[0].hypot(ctm[1]);
                let h = ctm[2].hypot(ctm[3]);
                let e = self.out.shown.entry(id).or_default();
                e.width_pt = e.width_pt.max(w);
                e.height_pt = e.height_pt.max(h);
            }
            Ok(b"Form") => {
                if depth >= MAX_DEPTH || forms.contains(&id) {
                    self.failed = true;
                    return;
                }
                let m = match s.dict.get(b"Matrix") {
                    Ok(obj) => {
                        let resolved = match obj {
                            Object::Reference(rid) => self.doc.get_object(*rid).ok(),
                            o => Some(o),
                        };
                        let Some(mat) = resolved.and_then(|o| o.as_array().ok()).and_then(|a| matrix_from(a)) else {
                            self.failed = true;
                            return;
                        };
                        mat
                    }
                    Err(_) => IDENTITY,
                };
                let ctm = multiply(&m, &ctm);
                let res = dict_of(self.doc, s.dict.get(b"Resources").ok()).or(parent_res);
                let Ok(content) = s.decompressed_content_with_limit(self.budget) else {
                    self.failed = true;
                    return;
                };
                self.budget = self.budget.saturating_sub(content.len());
                forms.push(id);
                self.walk(&content, res, ctm, depth + 1, forms);
                forms.pop();
            }
            _ => {}
        }
    }
}

/// Every XObject dictionary in the document (by address) with the images it names.
fn all_xobject_dicts(doc: &Document) -> Vec<(usize, Vec<ObjectId>)> {
    fn scan<'a>(
        doc: &'a Document,
        o: &'a Object,
        out: &mut Vec<(usize, Vec<ObjectId>)>,
        depth: usize,
    ) {
        if depth > 32 {
            return;
        }
        let dict = match o {
            Object::Dictionary(d) => d,
            Object::Stream(s) => &s.dict,
            Object::Array(a) => {
                a.iter().for_each(|o| scan(doc, o, out, depth + 1));
                return;
            }
            _ => return,
        };
        for (key, value) in dict.iter() {
            if key == b"XObject"
                && let Some(x) = dict_of(doc, Some(value))
            {
                let images = x
                    .iter()
                    .filter_map(|(_, v)| v.as_reference().ok())
                    .filter(|id| is_image(doc, *id))
                    .collect();
                out.push((x as *const Dictionary as usize, images));
            }
            if !matches!(value, Object::Reference(_)) {
                scan(doc, value, out, depth + 1);
            }
        }
    }
    let mut out = Vec::new();
    for o in doc.objects.values() {
        scan(doc, o, &mut out, 0);
    }
    out
}

pub(crate) fn page_content_bounded(doc: &Document, page: ObjectId, budget: &mut usize) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    for id in doc.get_page_contents(page) {
        let stream = doc.get_object(id).ok()?.as_stream().ok()?;
        if !out.is_empty() {
            *budget = budget.checked_sub(1)?;
            out.push(b'\n');
        }
        let chunk = stream.decompressed_content_with_limit(*budget).ok()?;
        *budget = budget.checked_sub(chunk.len())?;
        out.extend_from_slice(&chunk);
    }
    Some(out)
}

/// Walks every page. Images used anywhere the walk could not follow end up in `unknown`.
pub fn find_placements(doc: &Document) -> Placements {
    find_placements_with_budget(doc, MAX_CONTENT_BUDGET)
}

pub(crate) fn find_placements_with_budget(doc: &Document, budget: usize) -> Placements {
    let mut w = Walker {
        doc,
        out: Placements::default(),
        used_xobject_dicts: HashSet::new(),
        budget,
        failed: false,
    };
    for (_, page) in doc.get_pages() {
        let unit = doc
            .get_dictionary(page)
            .ok()
            .and_then(|p| p.get(b"UserUnit").ok())
            .and_then(number)
            .filter(|u| *u > 0.0)
            .unwrap_or(1.0);
        let start = [unit, 0.0, 0.0, unit, 0.0, 0.0];
        let res = page_resources(doc, page);
        let Some(content) = page_content_bounded(doc, page, &mut w.budget) else {
            w.failed = true;
            continue;
        };
        w.walk(&content, res, start, 0, &mut Vec::new());
    }
    let failed = w.failed;
    let used = w.used_xobject_dicts;
    let mut out = w.out;
    for (addr, images) in all_xobject_dicts(doc) {
        if failed || !used.contains(&addr) {
            out.unknown.extend(images);
        }
    }
    out
}
