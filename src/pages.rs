use crate::{Dict, Document, Error, ObjId, Object, Rect, Result, Stream};
use std::collections::BTreeSet;

const INHERITED: [&str; 4] = ["Resources", "MediaBox", "CropBox", "Rotate"];
const CONTENT_LIMIT: usize = 128 * 1024 * 1024;

fn invalid(what: &str) -> Error {
    Error::Invalid(format!("invalid page tree: {what}"))
}

fn rectangle(r: Rect) -> Result<Object> {
    let coords = [r.x, r.y, r.x + r.width, r.y + r.height];
    if !coords.iter().all(|v| v.is_finite()) || r.width <= 0.0 || r.height <= 0.0 {
        return Err(Error::Invalid(
            "expected finite positive page dimensions".into(),
        ));
    }
    Ok(Object::Array(coords.map(Object::Real).into()))
}

impl Document {
    pub(crate) fn page_root(&self) -> Result<ObjId> {
        self.catalog()?
            .get("Pages")
            .and_then(Object::as_ref_id)
            .ok_or_else(|| invalid("missing /Pages"))
    }

    fn page_tree(&self) -> Result<Vec<ObjId>> {
        let mut pages = Vec::new();
        let mut pending = vec![(self.page_root()?, 0)];
        let mut seen = BTreeSet::new();
        while let Some((id, depth)) = pending.pop() {
            if depth > 128 {
                return Err(Error::Limit("page tree depth"));
            }
            if !seen.insert(id) {
                return Err(invalid("cycle or duplicate node"));
            }
            let node = self
                .get(id)?
                .as_dict()
                .ok_or_else(|| invalid("non-dictionary page node"))?;
            match node.get("Type").and_then(Object::as_name) {
                Some(b"Page") => pages.push(id),
                Some(b"Pages") | None if node.contains_key("Kids") => {
                    let kids = self
                        .resolve(node.get("Kids").unwrap())?
                        .as_array()
                        .ok_or_else(|| invalid("expected /Kids array"))?;
                    for child in kids.iter().rev() {
                        pending.push((
                            child
                                .as_ref_id()
                                .ok_or_else(|| invalid("expected child reference"))?,
                            depth + 1,
                        ));
                    }
                }
                _ => return Err(invalid("expected /Page or /Pages")),
            }
        }
        Ok(pages)
    }

    /// Page references in reading order. Indices in this library are zero-based.
    pub fn page_ids(&self) -> Result<&[ObjId]> {
        if self.pages.get().is_none() {
            let _ = self.pages.set(self.page_tree()?);
        }
        Ok(self.pages.get().expect("initialized above"))
    }

    pub fn page_count(&self) -> Result<usize> {
        Ok(self.page_ids()?.len())
    }

    pub fn page_id(&self, index: usize) -> Result<ObjId> {
        self.page_ids()?
            .get(index)
            .copied()
            .ok_or_else(|| Error::Invalid(format!("no page at index {index}")))
    }

    pub fn page_dict(&self, index: usize) -> Result<&Dict> {
        self.get(self.page_id(index)?)?
            .as_dict()
            .ok_or_else(|| invalid("expected page dictionary"))
    }

    pub fn page_dict_mut(&mut self, index: usize) -> Result<&mut Dict> {
        let id = self.page_id(index)?;
        self.get_mut(id)?
            .as_dict_mut()
            .ok_or_else(|| invalid("expected page dictionary"))
    }

    pub(crate) fn edit_leaf(&mut self, index: usize) -> Result<&mut Dict> {
        let id = self.page_id(index)?;
        self.edit_object(id)?
            .as_dict_mut()
            .ok_or_else(|| invalid("expected page dictionary"))
    }

    fn inherited(&self, id: ObjId, key: &str) -> Result<Option<&Object>> {
        let mut at = id;
        for _ in 0..=128 {
            let node = self
                .get(at)?
                .as_dict()
                .ok_or_else(|| invalid("bad ancestor"))?;
            if let Some(value) = node.get(key).filter(|v| !matches!(v, Object::Null)) {
                return Ok(Some(value));
            }
            match node.get("Parent").and_then(Object::as_ref_id) {
                Some(parent) => at = parent,
                None => return Ok(None),
            }
        }
        Err(invalid("cyclic /Parent chain"))
    }

    pub(crate) fn detached_page(&self, id: ObjId) -> Result<Dict> {
        let mut page = self
            .get(id)?
            .as_dict()
            .ok_or_else(|| invalid("missing page"))?
            .clone();
        page.remove("Parent");
        for key in INHERITED {
            if let Some(value) = self.inherited(id, key)? {
                page.insert(key, value.clone());
            }
        }
        Ok(page)
    }

    fn page_rect(&self, page: usize, key: &str) -> Result<Option<Rect>> {
        let Some(value) = self.inherited(self.page_id(page)?, key)? else {
            return Ok(None);
        };
        let Some([a, b, c, d]) = self.resolve(value)?.as_array() else {
            return Err(invalid("invalid page box"));
        };
        let num = |v| {
            self.resolve(v)?
                .as_f64()
                .filter(|n| n.is_finite())
                .ok_or_else(|| invalid("invalid page coordinate"))
        };
        let (x1, y1, x2, y2) = (num(a)?, num(b)?, num(c)?, num(d)?);
        Ok(Some(Rect::new(
            x1.min(x2),
            y1.min(y2),
            (x2 - x1).abs(),
            (y2 - y1).abs(),
        )))
    }

    pub fn media_box(&self, page: usize) -> Result<Rect> {
        self.page_rect(page, "MediaBox")?
            .ok_or_else(|| invalid("missing /MediaBox"))
    }

    pub fn crop_box(&self, page: usize) -> Result<Rect> {
        match self.page_rect(page, "CropBox")? {
            Some(r) => Ok(r),
            None => self.media_box(page),
        }
    }

    pub fn set_crop_box(&mut self, page: usize, rect: Rect) -> Result<()> {
        let bounds = rectangle(rect)?;
        self.edit_leaf(page)?.insert("CropBox", bounds);
        Ok(())
    }

    pub fn set_media_box(&mut self, page: usize, rect: Rect) -> Result<()> {
        let bounds = rectangle(rect)?;
        self.edit_leaf(page)?.insert("MediaBox", bounds);
        Ok(())
    }

    pub fn rotation(&self, page: usize) -> Result<i32> {
        let Some(value) = self.inherited(self.page_id(page)?, "Rotate")? else {
            return Ok(0);
        };
        let rotation = self
            .resolve(value)?
            .as_i64()
            .ok_or_else(|| invalid("invalid /Rotate"))?;
        Ok(rotation.rem_euclid(360) as i32)
    }

    /// Rotate clockwise relative to the existing, possibly inherited, rotation.
    pub fn rotate_page(&mut self, page: usize, degrees: i32) -> Result<()> {
        if degrees % 90 != 0 {
            return Err(Error::Invalid(
                "page rotation must be a multiple of 90".into(),
            ));
        }
        let angle = (self.rotation(page)? + degrees.rem_euclid(360)) % 360;
        self.edit_leaf(page)?.insert("Rotate", angle);
        Ok(())
    }

    pub fn add_page(&mut self, width: f64, height: f64) -> Result<usize> {
        let index = self.page_count()?;
        self.insert_page(index, width, height)?;
        Ok(index)
    }

    pub fn insert_page(&mut self, index: usize, width: f64, height: f64) -> Result<()> {
        if index > self.page_count()? {
            return Err(Error::Invalid("page insertion index out of range".into()));
        }
        let mut page = Dict::new();
        page.insert("Type", Object::name("Page"));
        page.insert("Parent", self.page_root()?);
        page.insert("MediaBox", rectangle(Rect::new(0.0, 0.0, width, height))?);
        page.insert("Resources", Dict::new());
        page.insert("Rotate", 0);
        page.insert("CropBox", rectangle(Rect::new(0.0, 0.0, width, height))?);
        let id = self.add_object(page);
        if index == self.page_count()? {
            self.append_ids(&[id])
        } else {
            let mut ids = self.page_ids()?.to_vec();
            ids.insert(index, id);
            self.reorder(&ids)
        }
    }

    pub(crate) fn append_ids(&mut self, ids: &[ObjId]) -> Result<()> {
        let root = self.page_root()?;
        let count = self.page_count()? + ids.len();
        let node = self
            .get(root)?
            .as_dict()
            .ok_or_else(|| invalid("missing /Pages node"))?;
        let inherited_kids = match node.get("Kids") {
            Some(Object::Array(_)) => None,
            Some(value) => Some(
                self.resolve(value)?
                    .as_array()
                    .ok_or_else(|| invalid("invalid /Kids"))?
                    .to_vec(),
            ),
            None => return Err(invalid("missing /Kids")),
        };
        let node = self
            .edit_object(root)?
            .as_dict_mut()
            .ok_or_else(|| invalid("missing /Pages node"))?;
        if let Some(kids) = inherited_kids {
            node.insert("Kids", kids);
        }
        let Some(Object::Array(kids)) = node.get_mut("Kids") else {
            return Err(invalid("invalid /Kids"));
        };
        kids.extend(ids.iter().copied().map(Object::Ref));
        node.insert("Count", count as i64);
        if let Some(pages) = self.pages.get_mut() {
            pages.extend_from_slice(ids);
        }
        Ok(())
    }

    fn reorder(&mut self, ids: &[ObjId]) -> Result<()> {
        let root = self.page_root()?;
        // Snapshot inherited properties before any parent links change. Already
        // flat pages can keep their dictionaries and incremental object IDs.
        let mut detached = Vec::new();
        for &id in ids {
            if self
                .get(id)?
                .as_dict()
                .and_then(|d| d.get("Parent"))
                .and_then(Object::as_ref_id)
                != Some(root)
            {
                let mut page = self.detached_page(id)?;
                page.insert("Parent", root);
                detached.push((id, page));
            }
        }
        for (id, page) in detached {
            *self.get_mut(id)? = Object::Dict(page);
        }
        let node = self
            .get_mut(root)?
            .as_dict_mut()
            .ok_or_else(|| invalid("bad root"))?;
        node.insert(
            "Kids",
            ids.iter().copied().map(Object::Ref).collect::<Vec<_>>(),
        );
        node.insert("Count", ids.len() as i64);
        Ok(())
    }

    pub fn remove_page(&mut self, index: usize) -> Result<()> {
        self.page_id(index)?;
        let mut ids = self.page_ids()?.to_vec();
        ids.remove(index);
        self.reorder(&ids)
    }

    /// Move one page to its desired final index.
    pub fn move_page(&mut self, from: usize, to: usize) -> Result<()> {
        self.page_id(from)?;
        self.page_id(to)?;
        let mut ids = self.page_ids()?.to_vec();
        let id = ids.remove(from);
        ids.insert(to, id);
        self.reorder(&ids)
    }

    pub fn page_resources(&self, index: usize) -> Result<Dict> {
        let Some(value) = self.inherited(self.page_id(index)?, "Resources")? else {
            return Ok(Dict::new());
        };
        self.resolve(value)?
            .as_dict()
            .cloned()
            .ok_or_else(|| invalid("invalid /Resources"))
    }

    fn resource_group(&self, resources: &Dict, category: &str) -> Result<Dict> {
        match resources.get(category) {
            None | Some(Object::Null) => Ok(Dict::new()),
            Some(value) => self
                .resolve(value)?
                .as_dict()
                .cloned()
                .ok_or_else(|| invalid("invalid resource category")),
        }
    }

    /// Copy inherited/shared resource dictionaries before changing this page only.
    pub fn set_resource(
        &mut self,
        index: usize,
        category: &str,
        name: &[u8],
        value: Object,
    ) -> Result<()> {
        let mut resources = self.page_resources(index)?;
        let mut group = self.resource_group(&resources, category)?;
        group.insert(name, value);
        resources.insert(category, group);
        self.edit_leaf(index)?.insert("Resources", resources);
        Ok(())
    }

    pub fn add_resource(
        &mut self,
        index: usize,
        category: &str,
        prefix: &str,
        value: Object,
    ) -> Result<Vec<u8>> {
        let mut resources = self.page_resources(index)?;
        let mut group = self.resource_group(&resources, category)?;
        for n in 1..=group.len() + 1 {
            let key = format!("{prefix}{n}").into_bytes();
            if !group.contains_key(&key) {
                group.insert(&key, value);
                resources.insert(category, group);
                self.edit_leaf(index)?.insert("Resources", resources);
                return Ok(key);
            }
        }
        unreachable!("at least one resource name is free")
    }

    fn contents(&self, page: usize) -> Result<Vec<Object>> {
        let Some(value) = self.page_dict(page)?.get("Contents") else {
            return Ok(Vec::new());
        };
        match self.resolve(value)? {
            Object::Array(parts) => Ok(parts.clone()),
            Object::Stream(_) => Ok(vec![value.clone()]),
            Object::Null => Ok(Vec::new()),
            _ => Err(invalid("expected stream or array in /Contents")),
        }
    }

    /// Join and decode content streams, with a cumulative 128 MiB per-page limit.
    pub fn page_content(&self, page: usize) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        for part in self.contents(page)? {
            let obj = self.resolve(&part)?;
            if matches!(obj, Object::Null) {
                continue;
            }
            let stream = obj
                .as_stream()
                .ok_or_else(|| invalid("invalid content stream"))?;
            if !bytes.is_empty() {
                bytes.push(b'\n');
            }
            let remaining = CONTENT_LIMIT
                .checked_sub(bytes.len())
                .ok_or(Error::Limit("page content"))?;
            let decoded = self.decode_stream(stream, remaining)?;
            bytes.extend_from_slice(&decoded);
        }
        Ok(bytes)
    }

    /// Replace the stream reference on one page, even if other pages share its contents.
    pub fn set_page_content(&mut self, page: usize, raw: &[u8]) -> Result<()> {
        self.page_id(page)?;
        let stream = if raw.len() < 256 {
            Stream::new(Dict::new(), raw)
        } else {
            Stream::compressed(Dict::new(), raw)?
        };
        let id = self.add_object(stream);
        self.edit_leaf(page)?.insert("Contents", id);
        Ok(())
    }

    /// Isolate pre-existing graphics state and preserve original streams byte-for-byte.
    pub fn append_page_content(&mut self, page: usize, raw: &[u8]) -> Result<()> {
        const MARK: &[u8] = b"\n%pdfweave-isolated\n";
        let mut parts = self.contents(page)?;
        let isolated = parts
            .last()
            .and_then(|obj| self.resolve(obj).ok())
            .and_then(Object::as_stream)
            .is_some_and(|s| s.data.ends_with(MARK));
        let mut bytes = Vec::new();
        if !parts.is_empty() && !isolated {
            let guard = self.add_object(Stream::new(Dict::new(), b"q\n".as_slice()));
            parts.insert(0, Object::Ref(guard));
            bytes.extend_from_slice(b"\nQ\n");
        }
        bytes.extend_from_slice(b"q\n");
        bytes.extend_from_slice(raw);
        bytes.extend_from_slice(b"\nQ");
        bytes.extend_from_slice(MARK);
        parts.push(Object::Ref(
            self.add_object(Stream::new(Dict::new(), bytes)),
        ));
        self.edit_leaf(page)?.insert("Contents", parts);
        Ok(())
    }
}
