//! Inspect and edit existing annotations in unrotated page coordinates.

use crate::{Color, Dict, Document, Error, ObjId, Object, Rect, Result};
use std::collections::{BTreeMap, HashMap, HashSet};

/// A snapshot of an entry in a page's `/Annots` array.
#[derive(Clone, Debug, PartialEq)]
pub struct Annotation {
    /// Zero-based array index. Refresh indices after a removal.
    pub index: usize,
    /// PDF subtype without the leading slash, e.g. `Text`, `Link` or `Highlight`.
    pub subtype: String,
    pub bounds: Rect,
    pub contents: Option<String>,
    /// `/C` as RGB. DeviceGray is expanded and DeviceCMYK is approximated.
    pub color: Option<Color>,
}

fn field<'a>(doc: &'a Document, d: &'a Dict, key: &str) -> Result<Option<&'a Object>> {
    Ok(d.get(key)
        .map(|v| doc.resolve(v))
        .transpose()?
        .filter(|v| !matches!(v, Object::Null)))
}

fn subtype<'a>(doc: &'a Document, d: &'a Dict) -> Result<&'a [u8]> {
    field(doc, d, "Subtype")?
        .and_then(Object::as_name)
        .ok_or_else(|| Error::Invalid("missing or invalid annotation /Subtype".into()))
}

fn coordinate(doc: &Document, v: &Object) -> Result<f64> {
    doc.resolve(v)?
        .as_f64()
        .filter(|n| n.is_finite())
        .ok_or_else(|| Error::Invalid("invalid annotation coordinate".into()))
}

fn bounds(doc: &Document, d: &Dict) -> Result<Rect> {
    let Some([a, b, c, d]) = field(doc, d, "Rect")?.and_then(Object::as_array) else {
        return Err(Error::Invalid("missing or invalid annotation /Rect".into()));
    };
    let (x0, y0) = (coordinate(doc, a)?, coordinate(doc, b)?);
    let (x1, y1) = (coordinate(doc, c)?, coordinate(doc, d)?);
    let (w, h) = ((x1 - x0).abs(), (y1 - y0).abs());
    if !w.is_finite() || !h.is_finite() {
        return Err(Error::Invalid("non-finite annotation bounds".into()));
    }
    Ok(Rect::new(x0.min(x1), y0.min(y1), w, h))
}

pub(crate) fn color(doc: &Document, d: &Dict) -> Option<Color> {
    let component = |v| {
        doc.resolve(v)
            .ok()?
            .as_f64()
            .filter(|n| (0.0..=1.0).contains(n))
    };
    Some(match doc.resolve(d.get("C")?).ok()?.as_array()? {
        [gray] => {
            let g = component(gray)?;
            Color::rgb(g, g, g)
        }
        [r, g, b] => Color::rgb(component(r)?, component(g)?, component(b)?),
        [c, m, y, k] => {
            let light = 1. - component(k)?;
            Color::rgb(
                (1. - component(c)?) * light,
                (1. - component(m)?) * light,
                (1. - component(y)?) * light,
            )
        }
        _ => return None,
    })
}

// Like Document::resolve, but retain the final object ID: two different
// reference chains can lead to the same annotation.
fn target<'a>(doc: &'a Document, mut item: &'a Object) -> Result<(Option<ObjId>, &'a Object)> {
    let mut id = None;
    for _ in 0..64 {
        let Object::Ref(next) = item else {
            return Ok((id, item));
        };
        id = Some(*next);
        item = doc.get(*next)?;
    }
    Err(Error::Limit("annotation reference chain or cycle"))
}

impl Document {
    pub(crate) fn annotation_entries(&self, page: usize) -> Result<&[Object]> {
        match field(self, self.page_dict(page)?, "Annots")? {
            None => Ok(&[]),
            Some(Object::Array(items)) => Ok(items),
            _ => Err(Error::Invalid("page /Annots is not an array".into())),
        }
    }

    /// List annotations in page order, including form widgets. Null slots are
    /// skipped without renumbering the remaining entries.
    pub fn annotations(&self, page: usize) -> Result<Vec<Annotation>> {
        let mut result = Vec::new();
        for (index, item) in self.annotation_entries(page)?.iter().enumerate() {
            let d = match self.resolve(item)? {
                Object::Null => continue,
                Object::Dict(d) => d,
                _ => return Err(Error::Invalid("expected annotation dictionary".into())),
            };
            result.push(Annotation {
                index,
                subtype: String::from_utf8_lossy(subtype(self, d)?).into_owned(),
                bounds: bounds(self, d)?,
                contents: field(self, d, "Contents")?.and_then(Object::as_text),
                color: color(self, d),
            });
        }
        Ok(result)
    }

    fn editable_annotation(&self, page: usize, index: usize) -> Result<&Dict> {
        let item = self
            .annotation_entries(page)?
            .get(index)
            .ok_or_else(|| Error::Invalid(format!("no annotation at index {index}")))?;
        let Object::Dict(d) = self.resolve(item)? else {
            return Err(Error::Invalid("expected annotation dictionary".into()));
        };
        if field(self, d, "Type")?.is_some_and(|kind| !kind.is_name("Annot")) {
            return Err(Error::Invalid("expected an annotation /Type".into()));
        }
        if subtype(self, d)? == b"Widget" || d.contains_key("FT") {
            return Err(Error::Unsupported(
                "editing form widgets as annotations".into(),
            ));
        }
        Ok(d)
    }

    /// Replace a note or markup comment with plain Unicode text. A rich-text
    /// override is discarded. Edit the parent note rather than its popup.
    /// FreeText appearances and form widgets are unsupported.
    pub fn set_annotation_contents(
        &mut self,
        page: usize,
        index: usize,
        contents: &str,
    ) -> Result<()> {
        let mut d = self.editable_annotation(page, index)?.clone();
        match subtype(self, &d)? {
            b"Popup" => {
                return Err(Error::Unsupported(
                    "edit the popup's parent annotation".into(),
                ));
            }
            b"FreeText" => return Err(Error::Unsupported("rewriting FreeText appearances".into())),
            _ => (),
        }
        d.insert("Contents", Object::text(contents));
        d.remove("RC");
        self.write_annotation(page, index, Some(d))
    }

    /// Move and resize an annotation. All quadrilaterals are mapped relative
    /// to the original rectangle. Viewers fit the existing appearance to `/Rect`.
    /// Widgets and annotations with separate path or callout geometry are unsupported.
    pub fn set_annotation_bounds(&mut self, page: usize, index: usize, target: Rect) -> Result<()> {
        let coords = [
            target.x,
            target.y,
            target.x + target.width,
            target.y + target.height,
        ];
        if !coords.iter().all(|v| v.is_finite()) || coords[2] <= target.x || coords[3] <= target.y {
            return Err(Error::Invalid(
                "expected finite positive annotation bounds".into(),
            ));
        }
        let mut d = self.editable_annotation(page, index)?.clone();
        if ["InkList", "Vertices", "Path", "CL", "L"]
            .iter()
            .any(|key| d.contains_key(key))
        {
            return Err(Error::Unsupported(
                "annotation has additional page-space geometry".into(),
            ));
        }
        if let Some(points) = field(self, &d, "QuadPoints")? {
            let old = bounds(self, &d)?;
            let points = points
                .as_array()
                .filter(|a| !a.is_empty() && a.len() % 8 == 0)
                .ok_or_else(|| Error::Invalid("invalid annotation /QuadPoints".into()))?;
            if old.width == 0. || old.height == 0. {
                return Err(Error::Invalid(
                    "cannot scale quads from an empty /Rect".into(),
                ));
            }
            let mut mapped = Vec::with_capacity(points.len());
            for [px, py] in points.as_chunks::<2>().0 {
                let x = target.x + (coordinate(self, px)? - old.x) / old.width * target.width;
                let y = target.y + (coordinate(self, py)? - old.y) / old.height * target.height;
                if !x.is_finite() || !y.is_finite() {
                    return Err(Error::Invalid("non-finite transformed /QuadPoints".into()));
                }
                mapped.extend([Object::Real(x), Object::Real(y)]);
            }
            d.insert("QuadPoints", mapped);
        }
        d.insert("Rect", coords.map(Object::Real).to_vec());
        self.write_annotation(page, index, Some(d))
    }

    /// Remove an annotation and its attached popup from this page. Remove
    /// replies before their parent. Widgets belong to the AcroForm field tree.
    pub fn remove_annotation(&mut self, page: usize, index: usize) -> Result<()> {
        self.editable_annotation(page, index)?;
        self.write_annotation(page, index, None)
    }

    // Keep indirect identities for ordinary edits (including external links
    // from the structure tree). Only split IDs shared by multiple occurrences.
    fn write_annotation(&mut self, page: usize, index: usize, value: Option<Dict>) -> Result<()> {
        let page_id = self.page_id(page)?;
        let items = self.annotation_entries(page)?;
        let mut ids = Vec::with_capacity(items.len());
        let mut local = HashSet::new();
        let mut repeated = HashSet::new();
        let mut incoming = HashMap::<ObjId, Vec<(usize, &str)>>::new();
        for (i, item) in items.iter().enumerate() {
            let (id, object) = target(self, item)?;
            ids.push(id);
            if let Some(id) = id
                && !local.insert(id)
            {
                repeated.insert(id);
            }
            if let Object::Dict(d) = object {
                for key in ["Popup", "Parent", "IRT"] {
                    if let Some(link) = d.get(key)
                        && let Some(id) = target(self, link)?.0
                    {
                        incoming.entry(id).or_default().push((i, key));
                    }
                }
            }
        }
        for other in 0..self.page_count()? {
            if local.is_empty() {
                break;
            }
            if other != page {
                for item in self.annotation_entries(other)? {
                    if let Some(id) = target(self, item)?.0 {
                        local.remove(&id);
                    }
                }
            }
        }

        // Follow incoming links only when an ID will disappear from this page.
        // Plan all changes before publishing any, including both sides of a
        // note/popup cycle and replies to a copied note.
        let mut changes = BTreeMap::from([(index, value)]);
        let mut pending = vec![index];
        let mut split = Vec::new();
        while let Some(i) = pending.pop() {
            let remove = changes[&i].is_none();
            if !remove && ids[i].is_some_and(|id| local.contains(&id) && !repeated.contains(&id)) {
                continue;
            }
            if self
                .editable_annotation(page, i)?
                .contains_key("StructParent")
            {
                return Err(Error::Unsupported("detaching a tagged annotation".into()));
            }
            let Some(id) = ids[i] else { continue };
            if !remove {
                split.push((id, i));
            }
            let Some(links) = incoming.get(&id) else {
                continue;
            };
            if repeated.contains(&id) {
                return Err(Error::Unsupported(
                    "ambiguous repeated annotation links".into(),
                ));
            }
            for &(j, key) in links {
                if changes.contains_key(&j) {
                    continue;
                }
                let d = self.editable_annotation(page, j)?;
                let next = match (remove, key) {
                    (true, "Parent") if subtype(self, d)? == b"Popup" => None,
                    (true, "Popup") => {
                        let mut parent = d.clone();
                        parent.remove("Popup");
                        Some(parent)
                    }
                    (true, _) => {
                        return Err(Error::Unsupported("remove annotation replies first".into()));
                    }
                    _ => Some(d.clone()),
                };
                changes.insert(j, next);
                pending.push(j);
            }
        }

        // Never change the original /Annots array or delete an object that
        // another page might still use. Reserve IDs before fixing back-links.
        let mut items = items.to_vec();
        for (old, i) in split {
            let new = self.add_object(Object::Null);
            ids[i] = Some(new);
            items[i] = new.into();
            for (j, key) in incoming.remove(&old).unwrap_or_default() {
                if let Some(Some(d)) = changes.get_mut(&j) {
                    d.insert(key, new);
                }
            }
        }
        for (i, change) in changes.into_iter().rev() {
            let Some(mut d) = change else {
                items.remove(i);
                continue;
            };
            d.insert("P", page_id);
            if let Some(id) = ids[i] {
                *self.edit_object(id)? = d.into();
            } else {
                items[i] = d.into();
            }
        }
        let page = self.page_dict_mut(page)?;
        if items.is_empty() {
            page.remove("Annots");
        } else {
            page.insert("Annots", items);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edits_round_trip_with_original_appearances_and_actions() -> Result<()> {
        let mut doc = Document::new();
        doc.add_page(300., 300.)?;
        assert!(doc.annotations(0)?.is_empty());
        let rect = Rect::new(5., 10., 20., 8.);
        let note = doc.add_sticky_note(0, rect, "draft")?;
        doc.get_mut(note)?
            .as_dict_mut()
            .unwrap()
            .insert("RC", Object::text("stale"));
        let link = doc.add_link(0, rect, "https://example.org/")?;
        let mark = doc.add_highlight(0, rect, Color::GREEN)?;
        let original = Document::from_bytes(&doc.to_bytes()?)?;
        let mut edited = original.clone();
        let target = Rect::new(-2., 40., 32., 6.);
        edited.set_annotation_contents(0, 0, "確認 ✓")?;
        edited.set_annotation_bounds(0, 1, target)?;
        edited.set_annotation_bounds(0, 2, target)?;
        let mut edited = Document::from_bytes(&edited.to_incremental_bytes()?)?;
        let items = edited.annotations(0)?;
        assert_eq!(items[0].contents.as_deref(), Some("確認 ✓"));
        assert_eq!(items[0].color, Some(Color::YELLOW));
        assert!(!edited.get(note)?.as_dict().unwrap().contains_key("RC"));
        assert_eq!(
            original.annotations(0)?[0].contents.as_deref(),
            Some("draft")
        );
        assert_eq!(items[1].subtype, "Link");
        assert_eq!(items[1].bounds, target);
        assert_eq!(items[1].color, None);
        assert_eq!(items[2].color, Some(Color::GREEN));
        for (id, key) in [(mark, "AP"), (link, "A")] {
            assert_eq!(
                edited.get(id)?.as_dict().unwrap().get(key),
                original.get(id)?.as_dict().unwrap().get(key)
            );
        }
        edited.remove_annotation(0, 1)?;
        let saved = Document::from_bytes(&edited.to_bytes()?)?;
        let items = saved.annotations(0)?;
        assert_eq!(items.len(), 2);
        assert_eq!(
            (items[1].index, items[1].subtype.as_str(), items[1].bounds),
            (1, "Highlight", target)
        );
        assert!(saved.get(link).is_err());
        Ok(())
    }

    #[test]
    fn direct_markup_in_shared_array_preserves_indices_and_each_quad() -> Result<()> {
        let mut doc = Document::new();
        doc.add_page(300., 300.)?;
        doc.add_page(300., 300.)?;
        let mut mark = Dict::new();
        mark.insert("Subtype", doc.add_object(Object::name("Underline")));
        mark.insert("Rect", doc.add_object(Object::parse(b"[30 20 10 10]")?));
        mark.insert("C", doc.add_object(Object::parse(b"[0.5]")?));
        let quads = doc.add_object(Object::parse(
            b"[10 20 30 20 10 16 30 16 12 14 22 14 12 10 22 10]",
        )?);
        mark.insert("QuadPoints", quads);
        let shared = doc.add_object(vec![Object::Null, mark.into()]);
        for page in 0..2 {
            doc.page_dict_mut(page)?.insert("Annots", shared);
        }
        let items = doc.annotations(0)?;
        assert_eq!(items[0].index, 1);
        assert_eq!(items[0].bounds, Rect::new(10., 10., 20., 10.));
        assert_eq!(items[0].color, Some(Color::rgb(0.5, 0.5, 0.5)));
        doc.set_annotation_bounds(0, items[0].index, Rect::new(0., 100., 40., 40.))?;
        let doc = Document::from_bytes(&doc.to_bytes()?)?;
        let d = doc.annotation_entries(0)?[1].as_dict().unwrap();
        let expected = [
            0., 140., 40., 140., 0., 124., 40., 124., 4., 116., 24., 116., 4., 100., 24., 100.,
        ];
        assert_eq!(
            d.get("QuadPoints"),
            Some(&Object::Array(expected.map(Object::Real).into()))
        );
        assert_eq!(doc.page_dict(1)?.get("Annots"), Some(&shared.into()));
        assert_eq!(doc.annotations(1)?, items);
        assert_eq!(
            doc.annotation_entries(1)?[1]
                .as_dict()
                .unwrap()
                .get("QuadPoints"),
            Some(&quads.into())
        );
        Ok(())
    }

    #[test]
    fn shared_notes_keep_page_local_popups_and_replies() -> Result<()> {
        let mut doc = Document::new();
        doc.add_page(100., 100.)?;
        doc.add_page(100., 100.)?;
        let rect = Rect::new(0., 0., 10., 10.);
        let note = doc.add_sticky_note(1, rect, "old")?;
        let mut popup = Object::parse(b"<</Subtype /Popup /Rect [0 0 50 50]>>")?;
        popup.as_dict_mut().unwrap().insert("Parent", note);
        let popup = doc.add_object(popup);
        doc.get_mut(note)?
            .as_dict_mut()
            .unwrap()
            .insert("Popup", popup);
        let reply = doc.add_sticky_note(1, rect, "reply")?;
        doc.get_mut(reply)?
            .as_dict_mut()
            .unwrap()
            .insert("IRT", note);
        let shared = doc.add_object(vec![note.into(), popup.into(), reply.into()]);
        for page in 0..2 {
            doc.page_dict_mut(page)?.insert("Annots", shared);
        }
        doc.set_annotation_contents(0, 0, "new")?;
        let mut doc = Document::from_bytes(&doc.to_bytes()?)?;
        let entries = doc.annotation_entries(0)?;
        assert_eq!(doc.annotations(0)?[0].contents.as_deref(), Some("new"));
        assert_eq!(doc.annotations(1)?[0].contents.as_deref(), Some("old"));
        for (i, key, target) in [(0, "Popup", 1), (1, "Parent", 0), (2, "IRT", 0)] {
            let d = doc.resolve(&entries[i])?.as_dict().unwrap();
            assert_eq!(d.get(key), Some(&entries[target]));
            assert_eq!(d.get("P"), Some(&doc.page_id(0)?.into()));
        }
        let before = doc.to_bytes()?;
        assert!(doc.remove_annotation(0, 0).is_err());
        assert_eq!(doc.to_bytes()?, before);
        doc.remove_annotation(0, 2)?;
        doc.remove_annotation(0, 0)?;
        assert!(doc.annotations(0)?.is_empty());
        doc.remove_annotation(1, 1)?;
        let doc = Document::from_bytes(&doc.to_bytes()?)?;
        assert_eq!(doc.annotations(1)?.len(), 2);
        assert!(!doc.get(note)?.as_dict().unwrap().contains_key("Popup"));
        assert_eq!(
            doc.get(reply)?.as_dict().unwrap().get("IRT"),
            Some(&note.into())
        );
        Ok(())
    }

    #[test]
    fn repeated_indirect_annotation_only_changes_selected_occurrence() -> Result<()> {
        let mut doc = Document::new();
        doc.add_page(100., 100.)?;
        let note = doc.add_sticky_note(0, Rect::new(1., 2., 3., 4.), "old")?;
        let alias = doc.add_object(note);
        doc.page_dict_mut(0)?
            .insert("Annots", vec![alias.into(), note.into()]);
        doc.set_annotation_contents(0, 1, "new")?;
        let items = doc.annotations(0)?;
        assert_eq!(items[0].contents.as_deref(), Some("old"));
        assert_eq!(items[1].contents.as_deref(), Some("new"));
        Ok(())
    }

    #[test]
    fn widgets_and_invalid_edits_leave_no_incremental_changes() -> Result<()> {
        let mut doc = Document::new();
        doc.add_page(100., 100.)?;
        let widget = doc.add_object(Object::parse(
            b"<</Subtype /Widget /FT /Tx /T (name) /Rect [0 0 40 20]>>",
        )?);
        let mut form = Dict::new();
        form.insert("Fields", vec![widget.into()]);
        doc.catalog_mut()?.insert("AcroForm", form);
        let bad = Object::parse(b"<</Subtype /Highlight /Rect [0 0 10 10] /QuadPoints [1 2 3]>>")?;
        doc.page_dict_mut(0)?
            .insert("Annots", vec![widget.into(), bad]);
        let rect = Rect::new(1., 1., 5., 5.);
        doc.add_sticky_note(0, rect, "original")?;
        let bytes = doc.to_bytes()?;
        let mut doc = Document::from_bytes(&bytes)?;
        assert_eq!(doc.annotations(0)?[0].subtype, "Widget");
        assert!(doc.remove_annotation(0, 0).is_err());
        assert!(doc.set_annotation_contents(0, 0, "oops").is_err());
        assert!(doc.set_annotation_bounds(0, 0, rect).is_err());
        assert!(doc.set_annotation_bounds(0, 1, rect).is_err());
        assert!(
            doc.set_annotation_bounds(0, 2, Rect::new(1., 1., 0., 10.))
                .is_err()
        );
        assert!(
            doc.set_annotation_bounds(0, 2, Rect::new(f64::NAN, 1., 5., 10.))
                .is_err()
        );
        assert!(doc.remove_annotation(0, 3).is_err());
        assert_eq!(doc.to_incremental_bytes()?, bytes);
        Ok(())
    }
}
