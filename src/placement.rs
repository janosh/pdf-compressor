//! Finds out how large pages show each image, by following what they draw.

use std::collections::{HashMap, HashSet};

use lopdf::content::Content;
use lopdf::{Dictionary, Document, Object, ObjectId};

use crate::images::dimensions;
use crate::pdf::{resolve, unpack};

type Matrix = [f64; 6];

fn concat(inner: Matrix, outer: Matrix) -> Matrix {
    let [a, b, c, d, e, f] = inner;
    let [oa, ob, oc, od, oe, of] = outer;
    [
        a * oa + b * oc,
        a * ob + b * od,
        c * oa + d * oc,
        c * ob + d * od,
        e * oa + f * oc + oe,
        e * ob + f * od + of,
    ]
}

fn matrix(operands: &[Object]) -> Option<Matrix> {
    let numbers = operands
        .iter()
        .map(|num| num.as_float().ok().map(f64::from));
    numbers.collect::<Option<Vec<_>>>()?.try_into().ok()
}

/// How pages use an image.
#[derive(Default)]
pub struct Shown {
    /// At the largest size it's shown at.
    pub inch_per_px: f64,
    /// Sets the transparency of another image.
    pub is_mask: bool,
}

struct Walker<'a> {
    doc: &'a Document,
    shown: HashMap<ObjectId, Shown>,
    forms: HashSet<ObjectId>,
    n_draws: usize,
    forgotten: HashSet<ObjectId>,
}

/// Every image whose uses are all known, including soft masks. None if a page can't be read.
pub fn shown_images(doc: &Document) -> Option<HashMap<ObjectId, Shown>> {
    let mut walker = Walker {
        doc,
        shown: HashMap::new(),
        forms: HashSet::new(),
        n_draws: 0,
        forgotten: HashSet::new(),
    };
    for page in doc.page_iter() {
        let unit = inherited(doc, page, b"UserUnit")
            .and_then(|unit| unit.as_float().ok())
            .map_or(1.0, f64::from);
        let resources = inherited(doc, page, b"Resources").and_then(|res| res.as_dict().ok());
        let mut content = Vec::new();
        for id in doc.get_page_contents(page) {
            let part = doc.get_object(id).and_then(Object::as_stream);
            content.extend(unpack(part.ok()?)?);
            content.push(b'\n');
        }
        let scale = unit / 72.0;
        let base = [scale, 0.0, 0.0, scale, 0.0, 0.0];
        walker.visit(&content, resources, base, 0)?;
    }
    for (id, object) in &doc.objects {
        // draws images but isn't part of a page's content, e.g. a pattern
        let is_unwalked = object
            .as_stream()
            .is_ok_and(|stream| stream.dict.has(b"Resources"))
            && !walker.forms.contains(id);
        walker.forget(object, is_unwalked);
    }
    Some(walker.shown)
}

// A page attribute, looked up in parent nodes if the page doesn't set it.
fn inherited<'a>(doc: &'a Document, page: ObjectId, key: &[u8]) -> Option<&'a Object> {
    let mut node = doc.get_dictionary(page).ok()?;
    for _ in 0..100 {
        if let Some(value) = resolve(doc, node.get(key).ok()) {
            return Some(value);
        }
        node = resolve(doc, node.get(b"Parent").ok())?.as_dict().ok()?;
    }
    None
}

fn soft_mask(doc: &Document, image: ObjectId) -> Option<(ObjectId, &Dictionary)> {
    let image = &doc.get_object(image).ok()?.as_stream().ok()?.dict;
    let id = image.get(b"SMask").ok()?.as_reference().ok()?;
    Some((id, &doc.get_object(id).ok()?.as_stream().ok()?.dict))
}

impl Walker<'_> {
    // None if the content can't be understood, so image sizes are unknown.
    fn visit(
        &mut self,
        content: &[u8],
        resources: Option<&Dictionary>,
        base: Matrix,
        depth: u8,
    ) -> Option<()> {
        let (doc, mut ctm, mut stack) = (self.doc, base, Vec::new());
        for op in Content::decode(content).ok()?.operations {
            match op.operator.as_str() {
                "q" => stack.push(ctm),
                "Q" => ctm = stack.pop().unwrap_or(ctm),
                "cm" => ctm = concat(matrix(&op.operands)?, ctm),
                "Do" => {
                    let name = op.operands.first()?.as_name().ok()?;
                    let dict = resolve(doc, resources.and_then(|res| res.get(b"XObject").ok()));
                    let Some(Ok(id)) = dict
                        .and_then(|dict| dict.as_dict().ok()?.get(name).ok())
                        .map(Object::as_reference)
                    else {
                        continue;
                    };
                    let stream = doc.get_object(id).ok()?.as_stream().ok()?;
                    match stream.dict.get(b"Subtype").and_then(Object::as_name) {
                        Ok(b"Image") => {
                            if let Some((mask_id, mask)) = soft_mask(doc, id) {
                                let shown = self.record(mask_id, mask, ctm)?;
                                shown.is_mask = true;
                                if mask.has(b"Matte") {
                                    // ties the mask's pixels to the image's, so keep both
                                    shown.inch_per_px = f64::INFINITY;
                                    continue;
                                }
                            }
                            self.record(id, &stream.dict, ctm)?;
                        }
                        Ok(b"Form") => {
                            // forms that draw each other can take forever
                            self.n_draws += 1;
                            if depth > 20 || self.n_draws > 1_000_000 {
                                return None;
                            }
                            self.forms.insert(id);
                            let own = resolve(doc, stream.dict.get(b"Resources").ok());
                            let own = own.and_then(|res| res.as_dict().ok()).or(resources);
                            let form = resolve(doc, stream.dict.get(b"Matrix").ok());
                            let form = match form {
                                Some(form) => concat(matrix(form.as_array().ok()?)?, ctm),
                                None => ctm,
                            };
                            let content = unpack(stream)?;
                            self.visit(&content, own, form, depth + 1)?;
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        Some(())
    }

    fn record(
        &mut self,
        id: ObjectId,
        image: &Dictionary,
        [a, b, c, d, ..]: Matrix,
    ) -> Option<&mut Shown> {
        let (width, height) = dimensions(image)?;
        let inch_per_px = (a.hypot(b) / width as f64).max(c.hypot(d) / height as f64);
        let shown = self.shown.entry(id).or_default();
        shown.inch_per_px = shown.inch_per_px.max(inch_per_px);
        Some(shown)
    }

    // Drop images that annotations, Type 3 fonts, soft mask groups or anything else that wasn't
    // walked (`is_unwalked`) also draw, since they may be shown larger there.
    fn forget(&mut self, object: &Object, is_unwalked: bool) {
        let dict = match object {
            Object::Reference(id) if is_unwalked && self.forgotten.insert(*id) => {
                self.shown.remove(id);
                if let Ok(object) = self.doc.get_object(*id) {
                    self.forget(object, true);
                }
                return;
            }
            Object::Array(items) => {
                for item in items {
                    self.forget(item, is_unwalked);
                }
                return;
            }
            Object::Dictionary(dict) => dict,
            Object::Stream(stream) => &stream.dict,
            _ => return,
        };
        let is_unwalked = is_unwalked || dict.has(b"CharProcs");
        for (key, value) in dict {
            let is_group = key == b"G" && dict.has(b"S");
            self.forget(value, is_unwalked || is_group || key == b"AP");
        }
    }
}
