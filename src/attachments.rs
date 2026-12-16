use crate::{Dict, Document, Error, Object, Result, Stream};
use std::collections::{BTreeMap, HashSet};

const MAX_DEPTH: usize = 64;
const MAX_ITEMS: usize = 100_000;
const MAX_TEXT: usize = 16 << 20;
const MAX_PAYLOAD: usize = 256 << 20;

/// A file in the catalog's `/Names /EmbeddedFiles` name tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attachment {
    /// Exact, case-sensitive name-tree key used for lookup and edits.
    pub name: String,
    /// File specification `/UF` or `/F`, which can differ from the key.
    pub filename: Option<String>,
    pub description: Option<String>,
    pub mime_type: Option<String>,
    /// Declared uncompressed byte count from `/Params /Size`, not verified.
    pub size: Option<usize>,
}

impl Document {
    /// List attachments by decoded key without decompressing any payloads.
    /// Duplicate decoded keys are ambiguous and rejected by all four operations.
    /// Traversal accepts 64 levels, 100,000 child links and entries combined,
    /// and 16 MiB each of encoded keys and descriptive metadata.
    pub fn attachments(&self) -> Result<Vec<Attachment>> {
        let mut remaining = MAX_TEXT;
        let mut result = Vec::new();
        for (name, (_, value)) in read_tree(self)?.entries {
            let (spec, stream) = embedded_file(self, value)?;
            let filename = file_value(self, spec)?
                .map(|v| text(v, &mut remaining))
                .transpose()?;
            let description = entry(self, spec, "Desc")?
                .map(|v| text(v, &mut remaining))
                .transpose()?;
            let mime_type = match entry(self, &stream.dict, "Subtype")? {
                Some(Object::Name(bytes)) => {
                    charge(&mut remaining, bytes.len())?;
                    Some(String::from_utf8_lossy(bytes).into_owned())
                }
                _ => None,
            };
            let size = match entry(self, &stream.dict, "Params")? {
                Some(Object::Dict(params)) => entry(self, params, "Size")?
                    .and_then(Object::as_i64)
                    .and_then(|n| usize::try_from(n).ok()),
                _ => None,
            };
            result.push(Attachment {
                name,
                filename,
                description,
                mime_type,
                size,
            });
        }
        Ok(result)
    }

    /// Decode one embedded file by [`Attachment::name`], limited to 256 MiB.
    pub fn attachment_data(&self, name: &str) -> Result<Vec<u8>> {
        let tree = read_tree(self)?;
        let (_, value) = tree
            .entries
            .get(name)
            .ok_or_else(|| Error::Invalid(format!("no attachment named {name:?}")))?;
        let (_, stream) = embedded_file(self, value)?;
        self.decode_stream(stream, MAX_PAYLOAD)
    }

    /// Add a compressed file or replace the entire file specification at `name`.
    /// Names must be nonempty and NUL-free. Payloads are limited to 256 MiB.
    /// Edits flatten the embedded-file tree, retaining other keys and file specs.
    pub fn attach_file(&mut self, name: &str, bytes: &[u8]) -> Result<()> {
        if name.is_empty() || name.contains('\0') {
            return Err(Error::Invalid(
                "empty attachment name or embedded NUL".into(),
            ));
        }
        edit(self, name, Some(bytes))?;
        Ok(())
    }

    /// Unlink one name-tree key. Returns `false` if the key is absent.
    /// Other references to the same file specification remain valid.
    pub fn remove_attachment(&mut self, name: &str) -> Result<bool> {
        edit(self, name, None)
    }
}

fn entry<'a>(doc: &'a Document, dict: &'a Dict, key: &str) -> Result<Option<&'a Object>> {
    Ok(dict
        .get(key)
        .map(|v| doc.resolve(v))
        .transpose()?
        .filter(|v| !matches!(v, Object::Null)))
}

fn file_value<'a>(doc: &'a Document, dict: &'a Dict) -> Result<Option<&'a Object>> {
    match entry(doc, dict, "UF")? {
        Some(v) => Ok(Some(v)),
        None => entry(doc, dict, "F"),
    }
}

fn embedded_file<'a>(doc: &'a Document, value: &'a Object) -> Result<(&'a Dict, &'a Stream)> {
    let Object::Dict(spec) = doc.resolve(value)? else {
        return Err(Error::Invalid(
            "invalid attachment file specification".into(),
        ));
    };
    let Some(Object::Dict(ef)) = entry(doc, spec, "EF")? else {
        return Err(Error::Invalid("missing attachment /EF dictionary".into()));
    };
    let Some(Object::Stream(stream)) = file_value(doc, ef)? else {
        return Err(Error::Invalid("missing embedded file stream".into()));
    };
    Ok((spec, stream))
}

// A single indirect string or file spec can be reused by many entries.
fn charge(remaining: &mut usize, amount: usize) -> Result<()> {
    *remaining = remaining
        .checked_sub(amount)
        .ok_or(Error::Limit("attachment name tree or metadata"))?;
    Ok(())
}

fn text(value: &Object, remaining: &mut usize) -> Result<String> {
    if let Object::String(bytes) = value {
        charge(remaining, bytes.len())?;
    }
    value
        .as_text()
        .ok_or_else(|| Error::Invalid("expected an attachment string".into()))
}

struct Tree<'a> {
    names: Option<&'a Dict>,
    // Keep the encoded key and unresolved file spec for lossless reuse on edits.
    entries: BTreeMap<String, (&'a Object, &'a Object)>,
    key_budget: usize,
}

fn read_tree(doc: &Document) -> Result<Tree<'_>> {
    let mut tree = Tree {
        names: None,
        entries: BTreeMap::new(),
        key_budget: MAX_TEXT,
    };
    let names = match entry(doc, doc.catalog()?, "Names")? {
        None => return Ok(tree),
        Some(Object::Dict(names)) => names,
        _ => return Err(Error::Invalid("invalid catalog /Names".into())),
    };
    tree.names = Some(names);
    let Some(root) = entry(doc, names, "EmbeddedFiles")? else {
        return Ok(tree);
    };
    let mut pending = vec![(root, 0)];
    let mut seen = HashSet::new();
    let mut remaining = MAX_ITEMS;
    while let Some((raw, depth)) = pending.pop() {
        if depth >= MAX_DEPTH {
            return Err(Error::Limit("attachment name tree depth"));
        }
        if let Some(id) = raw.as_ref_id()
            && !seen.insert(id)
        {
            return Err(Error::Invalid(
                "cycle or repeated attachment tree node".into(),
            ));
        }
        let Object::Dict(node) = doc.resolve(raw)? else {
            return Err(Error::Invalid("invalid attachment tree node".into()));
        };
        match (entry(doc, node, "Kids")?, entry(doc, node, "Names")?) {
            (Some(Object::Array(kids)), None) => {
                charge(&mut remaining, kids.len())?;
                pending.extend(kids.iter().map(|kid| (kid, depth + 1)));
            }
            (None, Some(Object::Array(pairs))) if pairs.len().is_multiple_of(2) => {
                charge(&mut remaining, pairs.len() / 2)?;
                for [key, spec] in pairs.as_chunks::<2>().0 {
                    let key = doc.resolve(key)?;
                    let name = text(key, &mut tree.key_budget)?;
                    if tree.entries.insert(name, (key, spec)).is_some() {
                        return Err(Error::Invalid("duplicate attachment key".into()));
                    }
                }
            }
            (None, None) if node.is_empty() => (),
            _ => {
                return Err(Error::Invalid(
                    "invalid attachment /Kids or /Names array".into(),
                ));
            }
        }
    }
    Ok(tree)
}

fn new_file(doc: &mut Document, name: &str, bytes: &[u8]) -> Result<Object> {
    let mut params = Dict::new();
    params.insert("Size", bytes.len() as i64);
    let mut dict = Dict::new();
    dict.insert("Type", Object::name("EmbeddedFile"));
    dict.insert("Params", params);
    let stream = doc.add_object(Stream::compressed(dict, bytes)?);
    let mut ef = Dict::new();
    ef.insert("F", stream);
    ef.insert("UF", stream);
    let mut spec = Dict::new();
    spec.insert("Type", Object::name("Filespec"));
    spec.insert(
        "F",
        Object::string(name.replace(|c: char| !c.is_ascii(), "_")),
    );
    spec.insert("UF", Object::text(name));
    spec.insert("EF", ef);
    Ok(Object::Ref(doc.add_object(spec)))
}

fn edit(doc: &mut Document, name: &str, bytes: Option<&[u8]>) -> Result<bool> {
    let mut tree = read_tree(doc)?;
    let old = tree.entries.remove(name);
    if old.is_none() && bytes.is_none() {
        return Ok(false);
    }
    let mut names = Dict::new();
    if let Some(original) = tree.names {
        for (key, value) in original.iter() {
            if key != b"EmbeddedFiles" {
                names.insert(key, value.clone());
            }
        }
    }
    let mut pairs: Vec<_> = tree
        .entries
        .into_values()
        .map(|(key, spec)| [key.clone(), spec.clone()])
        .collect();
    if let Some(bytes) = bytes {
        let key = if let Some((key, _)) = old {
            key.clone()
        } else {
            if pairs.len() >= MAX_ITEMS || name.len() > MAX_TEXT {
                return Err(Error::Limit("attachment name tree"));
            }
            let key = Object::text(name);
            charge(&mut tree.key_budget, key.as_bytes().unwrap().len())?;
            key
        };
        pairs.push([key, new_file(doc, name, bytes)?]);
    }
    if !pairs.is_empty() {
        // PDF name trees use byte ordering, not decoded Unicode collation.
        pairs.sort_unstable_by(|a, b| a[0].as_bytes().cmp(&b[0].as_bytes()));
        let mut root = Dict::new();
        root.insert("Names", pairs.into_iter().flatten().collect::<Vec<_>>());
        // Keep the root direct so repeated edits don't retain every prior index.
        names.insert("EmbeddedFiles", root);
    }
    if names.is_empty() {
        doc.catalog_mut()?.remove("Names");
    } else {
        doc.catalog_mut()?.insert("Names", names);
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set_tree(doc: &mut Document, root: impl Into<Object>) -> Result<()> {
        let mut names = Dict::new();
        names.insert("EmbeddedFiles", root);
        let id = doc.add_object(names);
        doc.catalog_mut()?.insert("Names", id);
        Ok(())
    }

    #[test]
    fn compressed_files_survive_full_and_incremental_edits() -> Result<()> {
        let mut doc = Document::new();
        doc.add_page(300., 400.)?;
        let dests = doc.add_object(Dict::new());
        let mut names = Dict::new();
        names.insert("Dests", dests);
        let id = doc.add_object(names.clone());
        doc.catalog_mut()?.insert("Names", id);
        assert!(doc.attachments()?.is_empty());
        assert!(doc.attach_file("", b"bad").is_err());
        assert!(doc.attach_file("a\0b", b"bad").is_err());
        assert!(!doc.remove_attachment("missing")?);
        assert_eq!(doc.catalog()?.get("Names"), Some(&Object::Ref(id)));

        let raw = [0, 0xff, 42, 0, 10];
        doc.attach_file("图.bin", &raw)?;
        doc.attach_file("A", b"")?;
        let mut doc = Document::from_bytes(&doc.to_bytes()?)?;
        let files = doc.attachments()?;
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].name, "A");
        assert_eq!(files[0].size, Some(0));
        assert_eq!(files[1].filename.as_deref(), Some("图.bin"));
        assert_eq!(files[1].size, Some(raw.len()));
        assert!(doc.attachment_data("A")?.is_empty());
        assert_eq!(doc.attachment_data("图.bin")?, raw);
        assert!(doc.attachment_data("a").is_err());
        let (_, stream) = embedded_file(&doc, read_tree(&doc)?.entries["图.bin"].1)?;
        assert!(stream.dict.get("Type").unwrap().is_name("EmbeddedFile"));
        assert!(stream.dict.get("Filter").unwrap().is_name("FlateDecode"));

        doc.attach_file("A", b"updated")?;
        assert!(doc.remove_attachment("图.bin")?);
        let mut doc = Document::from_bytes(&doc.to_incremental_bytes()?)?;
        assert_eq!(doc.attachments()?.len(), 1);
        assert_eq!(doc.attachment_data("A")?, b"updated");
        assert!(!doc.remove_attachment("图.bin")?);
        assert!(doc.remove_attachment("A")?);
        let doc = Document::from_bytes(&doc.to_bytes()?)?;
        assert_eq!(
            entry(&doc, doc.catalog()?, "Names")?,
            Some(&Object::Dict(names))
        );
        Ok(())
    }

    #[test]
    fn indirect_kids_shared_specs_and_distinct_display_names() -> Result<()> {
        let mut doc = Document::new();
        doc.add_page(300., 400.)?;
        let mut params = Dict::new();
        params.insert("Size", 1); // Deliberately stale: extraction must not trust this.
        let mut stream = Stream::compressed(Dict::new(), b"contents")?;
        stream
            .dict
            .insert("Filter", doc.add_object(Object::name("FlateDecode")));
        stream.dict.insert("Params", doc.add_object(params));
        stream.dict.insert("Subtype", Object::name("text/plain"));
        let mut ef = Dict::new();
        ef.insert("F", doc.add_object(stream));
        let mut spec = Dict::new();
        spec.insert("EF", doc.add_object(ef));
        spec.insert("F", Object::text("fallback.txt"));
        spec.insert("UF", doc.add_object(Object::text("文.txt")));
        spec.insert("Desc", Object::text("Shared file"));
        let spec = doc.add_object(spec);
        let legacy = Object::string([0xe9]);
        let mut kids = Vec::new();
        for key in [Object::text("alias"), legacy.clone()] {
            let mut leaf = Dict::new();
            let key = doc.add_object(key);
            leaf.insert(
                "Names",
                doc.add_object(vec![Object::Ref(key), Object::Ref(spec)]),
            );
            kids.push(Object::Ref(doc.add_object(leaf)));
        }
        let mut root = Dict::new();
        root.insert("Kids", doc.add_object(kids));
        let root = doc.add_object(root);
        set_tree(&mut doc, root)?;

        let mut doc = Document::from_bytes(&doc.to_bytes()?)?;
        let files = doc.attachments()?;
        assert_eq!(files.len(), 2);
        assert_eq!(
            files[1],
            Attachment {
                name: "é".into(),
                filename: Some("文.txt".into()),
                description: Some("Shared file".into()),
                mime_type: Some("text/plain".into()),
                size: Some(1),
            }
        );
        assert!(doc.attachment_data("文.txt").is_err());
        assert_eq!(doc.attachment_data("é")?, b"contents");
        doc.attach_file("alias", b"new data")?;
        doc.attach_file("À", b"another")?;
        let doc = Document::from_bytes(&doc.to_bytes()?)?;
        assert_eq!(doc.attachment_data("alias")?, b"new data");
        assert_eq!(doc.attachment_data("é")?, b"contents");
        let names = entry(&doc, doc.catalog()?, "Names")?
            .unwrap()
            .as_dict()
            .unwrap();
        let root = entry(&doc, names, "EmbeddedFiles")?
            .unwrap()
            .as_dict()
            .unwrap();
        let pairs = root.get("Names").unwrap().as_array().unwrap();
        // Legacy E9 sorts before UTF-16 FEFF00C0, despite Unicode text order.
        assert_eq!(&pairs[2..4], &[legacy, Object::Ref(spec)]);
        assert_eq!(pairs[4], Object::text("À"));
        Ok(())
    }

    #[test]
    fn unsupported_payload_is_listable_and_removable() -> Result<()> {
        let mut doc = Document::new();
        let mut dict = Dict::new();
        dict.insert("Filter", Object::name("Unsupported"));
        let mut ef = Dict::new();
        ef.insert(
            "UF",
            doc.add_object(Stream::new(dict, b"opaque".as_slice())),
        );
        let mut spec = Dict::new();
        spec.insert("EF", ef);
        let mut leaf = Dict::new();
        leaf.insert("Names", vec![Object::text("key"), spec.into()]);
        set_tree(&mut doc, leaf)?;
        assert_eq!(doc.attachments()?[0].size, None);
        assert!(matches!(
            doc.attachment_data("key"),
            Err(Error::Unsupported(_))
        ));
        assert!(doc.remove_attachment("key")?);
        assert!(!doc.catalog()?.contains_key("Names"));
        Ok(())
    }

    #[test]
    fn ambiguous_or_malformed_trees_fail_before_writing() -> Result<()> {
        let mut doc = Document::new();
        for pairs in [
            vec![
                Object::string([0xe9]),
                Object::Null,
                Object::text("é"),
                Object::Null,
            ],
            vec![Object::text("orphan")],
            vec![Object::name("not-a-string"), Object::Null],
        ] {
            let mut leaf = Dict::new();
            leaf.insert("Names", pairs);
            set_tree(&mut doc, leaf)?;
            let catalog = doc.catalog()?.clone();
            let count = doc.objects().len();
            assert!(matches!(doc.attachments(), Err(Error::Invalid(_))));
            assert!(doc.attachment_data("é").is_err());
            assert!(doc.attach_file("é", b"new").is_err());
            assert!(doc.remove_attachment("é").is_err());
            assert_eq!(doc.objects().len(), count);
            assert_eq!(doc.catalog()?, &catalog);
        }
        Ok(())
    }

    #[test]
    fn cyclic_deep_and_wide_trees_are_bounded() -> Result<()> {
        let mut doc = Document::new();
        let cycle = doc.add_object(Dict::new());
        doc.get_mut(cycle)?
            .as_dict_mut()
            .unwrap()
            .insert("Kids", vec![Object::Ref(cycle)]);
        set_tree(&mut doc, cycle)?;
        assert!(matches!(doc.attachments(), Err(Error::Invalid(_))));

        let mut root = doc.add_object(Dict::new());
        for _ in 0..MAX_DEPTH {
            let mut node = Dict::new();
            node.insert("Kids", vec![Object::Ref(root)]);
            root = doc.add_object(node);
        }
        set_tree(&mut doc, root)?;
        assert!(matches!(doc.attachments(), Err(Error::Limit(_))));
        let mut wide = Dict::new();
        wide.insert("Kids", vec![Object::Null; MAX_ITEMS + 1]);
        set_tree(&mut doc, wide)?;
        assert!(matches!(doc.attachments(), Err(Error::Limit(_))));
        Ok(())
    }
}
