use crate::{Document, Error, ObjId, Object, Result};
use std::collections::BTreeMap;

impl Document {
    /// Copy selected pages from another document in the requested order.
    /// Their resources are deep-copied once. Page indices must be distinct.
    pub fn import_pages(&mut self, source: &Document, pages: &[usize]) -> Result<Vec<usize>> {
        if pages.is_empty() {
            return Ok(Vec::new());
        }
        self.transaction(|target| {
            let root = target.page_root()?;
            let first = target.page_count()?;
            let mut mapped = BTreeMap::new();
            let mut ids = Vec::with_capacity(pages.len());
            let mut pending = Vec::new();
            for &index in pages {
                let old = source.page_id(index)?;
                let new = target.add_object(Object::Null);
                if mapped.insert(old, new).is_some() {
                    return Err(Error::Invalid("duplicate page in one import".into()));
                }
                ids.push(new);
                let mut page = source.detached_page(old)?;
                // Structure tree indices belong to the original catalog.
                page.remove("StructParents");
                pending.push((new, Object::Dict(page)));
            }

            // Allocate a destination reference before following its edges, so
            // circular references (e.g. a link's /P) and shared objects survive.
            while let Some((new, mut obj)) = pending.pop() {
                remap(&mut obj, source, target, &mut mapped, &mut pending, 0)?;
                *target.get_mut(new)? = obj;
            }
            for &id in &ids {
                let page = target
                    .get_mut(id)?
                    .as_dict_mut()
                    .ok_or_else(|| Error::Invalid("expected page".into()))?;
                page.insert("Parent", root);
            }
            target.append_ids(&ids)?;
            Ok((first..first + ids.len()).collect())
        })
    }

    pub fn append_document(&mut self, source: &Document) -> Result<Vec<usize>> {
        self.import_pages(source, &(0..source.page_count()?).collect::<Vec<_>>())
    }

    pub fn extract_pages(&self, pages: &[usize]) -> Result<Self> {
        let mut extracted = Self::new();
        extracted.import_pages(self, pages)?;
        Ok(extracted)
    }

    /// Append an independent copy, including the page's content and annotations.
    pub fn duplicate_page(&mut self, page: usize) -> Result<usize> {
        let source = self.clone();
        Ok(self.import_pages(&source, &[page])?[0])
    }
}

fn remap(
    obj: &mut Object,
    source: &Document,
    target: &mut Document,
    mapped: &mut BTreeMap<ObjId, ObjId>,
    pending: &mut Vec<(ObjId, Object)>,
    depth: usize,
) -> Result<()> {
    if depth > 128 {
        return Err(Error::Limit("page import object depth"));
    }
    match obj {
        Object::Ref(old) => {
            if let Some(&new) = mapped.get(old) {
                *old = new;
            } else {
                let value = source.get(*old)?;
                // Don't follow a destination into unselected pages or the
                // source catalog: that would accidentally import the whole file.
                let kind = value
                    .as_dict()
                    .and_then(|d| d.get("Type"))
                    .and_then(Object::as_name);
                if matches!(kind, Some(b"Catalog" | b"Pages" | b"Page")) {
                    *obj = Object::Null;
                } else {
                    let new = target.add_object(Object::Null);
                    mapped.insert(*old, new);
                    pending.push((new, value.clone()));
                    *old = new;
                }
            }
        }
        Object::Array(items) => {
            for item in items {
                remap(item, source, target, mapped, pending, depth + 1)?;
            }
        }
        Object::Stream(_) | Object::Dict(_) => {
            if let Object::Stream(s) = obj {
                s.dict.remove("Length");
            }
            for value in obj.as_dict_mut().unwrap().values_mut() {
                remap(value, source, target, mapped, pending, depth + 1)?;
            }
        }
        _ => (),
    }
    Ok(())
}
