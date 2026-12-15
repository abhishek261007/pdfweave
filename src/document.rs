use crate::{Dict, Error, ObjId, Object, Result, reader, writer};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Write,
    path::Path,
    sync::{Arc, OnceLock},
};

#[derive(Clone)]
pub(crate) struct Source {
    pub bytes: Arc<[u8]>,
    pub startxref: usize,
}

/// An editable object graph. Clones share the original file and unmodified objects.
#[derive(Clone)]
pub struct Document {
    version: String,
    objects: BTreeMap<ObjId, Arc<Object>>,
    trailer: Dict,
    next: u32,
    pub(crate) dirty: BTreeSet<ObjId>,
    pub(crate) source: Option<Source>,
    pub(crate) pages: OnceLock<Vec<ObjId>>,
}

impl Default for Document {
    fn default() -> Self {
        Self::new()
    }
}

impl Document {
    /// Start an empty PDF 1.7 document. Add a page before saving.
    pub fn new() -> Self {
        let mut pages = Dict::new();
        pages.insert("Type", Object::name("Pages"));
        pages.insert("Count", 0);
        pages.insert("Kids", Vec::new());
        let mut catalog = Dict::new();
        catalog.insert("Type", Object::name("Catalog"));
        catalog.insert("Pages", ObjId(2, 0));
        let mut trailer = Dict::new();
        trailer.insert("Root", ObjId(1, 0));
        Self {
            version: "1.7".to_string(),
            objects: BTreeMap::from([
                (ObjId(1, 0), Arc::new(catalog.into())),
                (ObjId(2, 0), Arc::new(pages.into())),
            ]),
            trailer,
            next: 3,
            dirty: BTreeSet::new(),
            source: None,
            pages: OnceLock::new(),
        }
    }

    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        Self::from_shared(fs::read(path)?.into())
    }

    pub fn from_bytes(data: &[u8]) -> Result<Self> {
        Self::from_shared(data.into())
    }

    pub fn from_shared(bytes: Arc<[u8]>) -> Result<Self> {
        let reader::Parsed {
            version,
            objects,
            trailer,
            startxref,
        } = reader::read(&bytes)?;
        let highest = objects.keys().next_back().map_or(0, |id| id.0);
        let declared = trailer.get("Size").and_then(Object::as_i64).unwrap_or(0);
        let next = (i64::from(highest) + 1).max(declared);
        if next > i64::from(i32::MAX) {
            return Err(Error::Limit("object number"));
        }
        let doc = Self {
            version,
            objects: objects
                .into_iter()
                .map(|(id, obj)| (id, Arc::new(obj)))
                .collect(),
            trailer,
            next: next as u32,
            dirty: BTreeSet::new(),
            source: Some(Source { bytes, startxref }),
            pages: OnceLock::new(),
        };
        doc.catalog()?;
        Ok(doc)
    }

    pub fn version(&self) -> &str {
        &self.version
    }

    pub fn trailer(&self) -> &Dict {
        &self.trailer
    }

    pub fn objects(&self) -> impl ExactSizeIterator<Item = (ObjId, &Object)> {
        self.objects.iter().map(|(id, obj)| (*id, obj.as_ref()))
    }

    pub fn get(&self, id: ObjId) -> Result<&Object> {
        self.objects
            .get(&id)
            .map(Arc::as_ref)
            .ok_or(Error::Missing(id))
    }

    /// Mutating arbitrary objects may change the page tree. Invalidate its index.
    pub fn get_mut(&mut self, id: ObjId) -> Result<&mut Object> {
        self.pages.take();
        self.edit_object(id)
    }

    /// Used only for writes known not to alter page tree membership or order.
    pub(crate) fn edit_object(&mut self, id: ObjId) -> Result<&mut Object> {
        let obj = self.objects.get_mut(&id).ok_or(Error::Missing(id))?;
        self.dirty.insert(id);
        Ok(Arc::make_mut(obj))
    }

    /// New indirect objects become part of a full save when linked into the graph.
    pub fn add_object(&mut self, obj: impl Into<Object>) -> ObjId {
        let id = ObjId(self.next, 0);
        self.next += 1;
        self.objects.insert(id, Arc::new(obj.into()));
        self.dirty.insert(id);
        id
    }

    pub fn resolve<'a>(&'a self, mut obj: &'a Object) -> Result<&'a Object> {
        for _ in 0..64 {
            match obj {
                Object::Ref(id) => obj = self.get(*id)?,
                _ => return Ok(obj),
            }
        }
        Err(Error::Limit("indirect reference chain or cycle"))
    }

    fn root(&self) -> Result<ObjId> {
        self.trailer
            .get("Root")
            .and_then(Object::as_ref_id)
            .ok_or_else(|| Error::Invalid("missing /Root reference".into()))
    }

    pub fn catalog(&self) -> Result<&Dict> {
        self.get(self.root()?)?
            .as_dict()
            .ok_or_else(|| Error::Invalid("invalid catalog".into()))
    }

    pub fn catalog_mut(&mut self) -> Result<&mut Dict> {
        self.get_mut(self.root()?)?
            .as_dict_mut()
            .ok_or_else(|| Error::Invalid("invalid catalog".into()))
    }

    /// Stage several edits and publish them together only on success.
    pub fn transaction<T>(&mut self, edit: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let mut staged = self.clone();
        let output = edit(&mut staged)?;
        *self = staged;
        Ok(output)
    }

    /// Read a document information dictionary field, such as Title or Author.
    pub fn metadata(&self, key: &str) -> Result<Option<String>> {
        let Some(info) = self.trailer.get("Info") else {
            return Ok(None);
        };
        let Some(value) = self.resolve(info)?.as_dict().and_then(|d| d.get(key)) else {
            return Ok(None);
        };
        Ok(self.resolve(value)?.as_text())
    }

    /// Set an Info entry. XMP, if present, remains independently accessible via the catalog.
    pub fn set_metadata(&mut self, key: &str, value: &str) -> Result<()> {
        let id = match self.trailer.get("Info").and_then(Object::as_ref_id) {
            Some(id) => id,
            None => {
                let dict = self
                    .trailer
                    .get("Info")
                    .and_then(Object::as_dict)
                    .cloned()
                    .unwrap_or_default();
                let id = self.add_object(dict);
                self.trailer.insert("Info", id);
                id
            }
        };
        let d = self
            .get_mut(id)?
            .as_dict_mut()
            .ok_or_else(|| Error::Invalid("invalid /Info".into()))?;
        d.insert(key, Object::text(value));
        Ok(())
    }

    /// Rewrite the reachable graph, removing superseded revisions and orphaned objects.
    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        writer::write(self, false)
    }

    /// Append a revision to the original file. Earlier content remains recoverable.
    pub fn to_incremental_bytes(&self) -> Result<Vec<u8>> {
        writer::write(self, true)
    }

    pub fn save(&self, path: impl AsRef<Path>) -> Result<()> {
        save_bytes(path.as_ref(), &self.to_bytes()?)
    }

    pub fn save_incremental(&self, path: impl AsRef<Path>) -> Result<()> {
        save_bytes(path.as_ref(), &self.to_incremental_bytes()?)
    }
}

// A failed serialization or write must not truncate a document being edited in place.
fn save_bytes(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    for attempt in 0..64 {
        let temp = dir.join(format!(".pdfweave-{}-{attempt}.tmp", std::process::id()));
        let mut file = match fs::File::create_new(&temp) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        };
        let write = file.write_all(bytes).and_then(|()| file.sync_all());
        drop(file);
        if let Err(e) = write.and_then(|()| fs::rename(&temp, path)) {
            let _ = fs::remove_file(temp);
            return Err(e.into());
        }
        return Ok(());
    }
    Err(Error::Invalid(
        "could not reserve a temporary output file".into(),
    ))
}
