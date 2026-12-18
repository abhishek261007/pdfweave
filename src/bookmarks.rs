use std::collections::{HashMap, HashSet};

use crate::graphics::Rect;
use crate::{Dict, Document, Error, ObjId, Object, Result};

const MAX_DEPTH: usize = 64;
const MAX_ITEMS: usize = 100_000;

/// An outline entry. Pages are zero-based; `None` represents a heading or
/// an action without a recognized local page destination.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bookmark {
    pub title: String,
    pub page: Option<usize>,
    /// Whether the entry's children are initially expanded.
    pub open: bool,
    pub children: Vec<Bookmark>,
}

impl Bookmark {
    /// Make an expanded bookmark. Pass `None` for a heading.
    pub fn new(title: impl Into<String>, page: impl Into<Option<usize>>) -> Self {
        Self {
            title: title.into(),
            page: page.into(),
            open: true,
            children: Vec::new(),
        }
    }

    pub fn with_children(mut self, children: impl Into<Vec<Self>>) -> Self {
        self.children = children.into();
        self
    }
}

impl Document {
    /// Read the outline in display order, following local `/Dest` and GoTo
    /// actions, including named destinations. Repeated items end that branch.
    /// At most 64 levels and 100,000 items are accepted.
    pub fn bookmarks(&self) -> Result<Vec<Bookmark>> {
        let catalog = self.catalog()?;
        let Some(root) = field(self, catalog, "Outlines")? else {
            return Ok(Vec::new());
        };
        let root = root
            .as_dict()
            .ok_or_else(|| Error::Invalid("invalid outline dictionary".into()))?;
        let Some(first) = root.get("First") else {
            return Ok(Vec::new());
        };
        let mut reader = OutlineReader::new(self)?;
        if let Some(id) = catalog.get("Outlines").and_then(Object::as_ref_id) {
            reader.seen.insert(id);
        }
        reader.level(Some(first), 0)
    }

    /// Resolve a local page link by its annotation index. External links and
    /// actions other than GoTo are never followed.
    pub fn page_link_target(&self, page: usize, index: usize) -> Result<Option<usize>> {
        let entry = self
            .annotation_entries(page)?
            .get(index)
            .ok_or_else(|| Error::Invalid("annotation index out of range".into()))?;
        let Some(link) = self.resolve(entry)?.as_dict() else {
            return Ok(None);
        };
        if !field(self, link, "Subtype")?.is_some_and(|s| s.is_name("Link")) {
            return Ok(None);
        }
        OutlineReader::new(self)?.page(link)
    }

    /// Replace the entire outline, or remove it with `&[]`. Targets are written
    /// as fit-page destinations; original zoom, styles and actions are not kept.
    pub fn set_bookmarks(&mut self, bookmarks: &[Bookmark]) -> Result<()> {
        if bookmarks.is_empty() {
            self.catalog_mut()?.remove("Outlines");
            return Ok(());
        }
        self.catalog()?;
        let mut remaining = MAX_ITEMS;
        let mut targets = HashMap::new();
        collect_targets(self, bookmarks, 0, &mut remaining, &mut targets)?;
        let root = self.add_object(Object::Null);
        let mut dict = Dict::new();
        dict.insert("Type", Object::name("Outlines"));
        write_children(self, root, dict, true, bookmarks, &targets)?;
        self.catalog_mut()?.insert("Outlines", root);
        Ok(())
    }

    /// Add a borderless link to another page and return its annotation ID.
    /// Both pages are zero-based. The rectangle uses unrotated, bottom-left
    /// PDF coordinates and must have positive width and height.
    pub fn add_page_link(&mut self, page: usize, rect: Rect, target_page: usize) -> Result<ObjId> {
        let right = rect.x + rect.width;
        let top = rect.y + rect.height;
        let bounds = [rect.x, rect.y, right, top];
        if !bounds.iter().all(|v| v.is_finite()) || right <= rect.x || top <= rect.y {
            return Err(Error::Invalid("invalid page link rectangle".into()));
        }
        let source = self.page_id(page)?;
        let target = self.page_id(target_page)?;
        // An indirect annotation array can be shared by more than one page.
        let mut annots = match field(self, self.page_dict(page)?, "Annots")? {
            None => Vec::new(),
            Some(Object::Array(items)) => items.clone(),
            Some(_) => return Err(Error::Invalid("page Annots is not an array".into())),
        };
        let mut link = Dict::new();
        link.insert("Type", Object::name("Annot"));
        link.insert("Subtype", Object::name("Link"));
        link.insert("P", source);
        link.insert("Rect", bounds.map(Object::Real).to_vec());
        link.insert("Border", vec![Object::Int(0); 3]);
        link.insert("Dest", destination(target));
        let id = self.add_object(link);
        annots.push(Object::Ref(id));
        self.page_dict_mut(page)?.insert("Annots", annots);
        Ok(id)
    }
}

fn destination(page: ObjId) -> Object {
    Object::Array(vec![Object::Ref(page), Object::name("Fit")])
}

fn check_limits(depth: usize, count: usize, remaining: &mut usize) -> Result<()> {
    if depth >= MAX_DEPTH {
        return Err(Error::Limit("outline depth"));
    }
    *remaining = remaining
        .checked_sub(count)
        .ok_or(Error::Limit("outline items"))?;
    Ok(())
}

// Validate before allocating objects. Resolve page IDs together because
// filling the reserved outline objects invalidates the document's page index.
fn collect_targets(
    doc: &Document,
    items: &[Bookmark],
    depth: usize,
    remaining: &mut usize,
    targets: &mut HashMap<usize, ObjId>,
) -> Result<()> {
    check_limits(depth, items.len(), remaining)?;
    for item in items {
        if let Some(page) = item.page {
            targets.insert(page, doc.page_id(page)?);
        }
        if !item.children.is_empty() {
            collect_targets(doc, &item.children, depth + 1, remaining, targets)?;
        }
    }
    Ok(())
}

// Return the number of descendants visible through this node to its parent.
fn write_children(
    doc: &mut Document,
    parent: ObjId,
    mut dict: Dict,
    open: bool,
    items: &[Bookmark],
    targets: &HashMap<usize, ObjId>,
) -> Result<i64> {
    let mut visible = 0;
    if !items.is_empty() {
        // Reserve sibling IDs before emitting either direction of the list.
        let ids: Vec<_> = items.iter().map(|_| doc.add_object(Object::Null)).collect();
        dict.insert("First", ids[0]);
        dict.insert("Last", ids[ids.len() - 1]);
        for (i, item) in items.iter().enumerate() {
            let mut entry = Dict::new();
            entry.insert("Title", Object::text(&item.title));
            entry.insert("Parent", parent);
            if i > 0 {
                entry.insert("Prev", ids[i - 1]);
            }
            if let Some(&next) = ids.get(i + 1) {
                entry.insert("Next", next);
            }
            if let Some(page) = item.page {
                entry.insert("Dest", destination(targets[&page]));
            }
            visible += 1 + write_children(doc, ids[i], entry, item.open, &item.children, targets)?;
        }
        dict.insert("Count", if open { visible } else { -visible });
    }
    *doc.get_mut(parent)? = Object::Dict(dict);
    Ok(if open { visible } else { 0 })
}

fn field<'a>(
    doc: &'a Document,
    dict: &'a Dict,
    key: impl AsRef<[u8]>,
) -> Result<Option<&'a Object>> {
    let Some(value) = dict.get(key) else {
        return Ok(None);
    };
    Ok(match doc.resolve(value)? {
        Object::Null => None,
        obj => Some(obj),
    })
}

struct OutlineReader<'a> {
    doc: &'a Document,
    pages: HashMap<ObjId, usize>,
    names: Option<HashMap<&'a [u8], &'a Object>>,
    seen: HashSet<ObjId>,
    remaining: usize,
}

impl<'a> OutlineReader<'a> {
    fn new(doc: &'a Document) -> Result<Self> {
        let mut pages = HashMap::new();
        for index in 0..doc.page_count()? {
            pages.insert(doc.page_id(index)?, index);
        }
        Ok(Self {
            doc,
            pages,
            names: None,
            seen: HashSet::new(),
            remaining: MAX_ITEMS,
        })
    }

    fn level(&mut self, mut next: Option<&'a Object>, depth: usize) -> Result<Vec<Bookmark>> {
        let mut items = Vec::new();
        while let Some(raw) = next {
            if let Some(id) = raw.as_ref_id()
                && !self.seen.insert(id)
            {
                break;
            }
            let obj = self.doc.resolve(raw)?;
            if matches!(obj, Object::Null) {
                break;
            }
            check_limits(depth, 1, &mut self.remaining)?;
            let item = obj
                .as_dict()
                .ok_or_else(|| Error::Invalid("invalid outline item".into()))?;
            let title = field(self.doc, item, "Title")?
                .and_then(Object::as_text)
                .ok_or_else(|| Error::Invalid("missing or invalid outline title".into()))?;
            let open = field(self.doc, item, "Count")?
                .and_then(Object::as_i64)
                .is_none_or(|n| n >= 0);
            items.push(Bookmark {
                title,
                page: self.page(item)?,
                open,
                children: self.level(item.get("First"), depth + 1)?,
            });
            next = item.get("Next");
        }
        Ok(items)
    }

    fn page(&mut self, item: &'a Dict) -> Result<Option<usize>> {
        let doc = self.doc;
        let dest = if let Some(dest) = field(doc, item, "Dest")? {
            Some(dest)
        } else if let Some(action) = field(doc, item, "A")?.and_then(Object::as_dict)
            && field(doc, action, "S")?.is_some_and(|s| s.is_name("GoTo"))
        {
            field(doc, action, "D")?
        } else {
            None
        };
        let dest = match dest {
            Some(Object::Name(name)) => {
                let Some(dests) = field(doc, doc.catalog()?, "Dests")?.and_then(Object::as_dict)
                else {
                    return Ok(None);
                };
                field(doc, dests, name)?
            }
            Some(Object::String(name)) => {
                if self.names.is_none() {
                    self.names = Some(destination_names(doc)?);
                }
                self.names
                    .as_ref()
                    .and_then(|names| names.get(name.as_slice()))
                    .map(|value| doc.resolve(value))
                    .transpose()?
            }
            other => other,
        };
        let dest = match dest {
            Some(Object::Dict(dict)) => field(doc, dict, "D")?,
            other => other,
        };
        // Keep the page reference itself: resolving it would lose its identity.
        Ok(
            match dest.and_then(Object::as_array).and_then(|a| a.first()) {
                Some(Object::Ref(id)) => self.pages.get(id).copied(),
                Some(Object::Int(n)) => usize::try_from(*n).ok().filter(|&i| i < self.pages.len()),
                _ => None,
            },
        )
    }
}

// Index the name tree once, only if the outline uses string destinations.
fn destination_names(doc: &Document) -> Result<HashMap<&[u8], &Object>> {
    let mut names = HashMap::new();
    let Some(root) = field(doc, doc.catalog()?, "Names")?
        .and_then(Object::as_dict)
        .and_then(|names| names.get("Dests"))
    else {
        return Ok(names);
    };
    let mut pending = vec![root];
    let mut seen = HashSet::new();
    let mut remaining = MAX_ITEMS;
    while let Some(raw) = pending.pop() {
        if let Some(id) = raw.as_ref_id()
            && !seen.insert(id)
        {
            continue;
        }
        let Some(node) = doc.resolve(raw)?.as_dict() else {
            continue;
        };
        let kids = field(doc, node, "Kids")?
            .and_then(Object::as_array)
            .unwrap_or_default();
        let pairs = field(doc, node, "Names")?
            .and_then(Object::as_array)
            .unwrap_or_default();
        remaining = remaining
            .checked_sub(kids.len() + pairs.len() / 2)
            .ok_or(Error::Limit("destination name tree"))?;
        pending.extend(kids);
        for [name, destination] in pairs.as_chunks::<2>().0 {
            if let Some(key) = doc.resolve(name)?.as_bytes() {
                names.insert(key, destination);
            }
        }
    }
    Ok(names)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn document() -> Result<Document> {
        let mut doc = Document::new();
        for _ in 0..3 {
            doc.add_page(300.0, 400.0)?;
        }
        Ok(doc)
    }

    fn id(dict: &Dict, key: &str) -> ObjId {
        dict.get(key).unwrap().as_ref_id().unwrap()
    }

    #[test]
    fn nested_outline_counts_and_replacement() -> Result<()> {
        let mut doc = document()?;
        assert!(doc.bookmarks()?.is_empty());
        let mut closed = Bookmark::new("Closed", 1).with_children([
            Bookmark::new("Open", 2).with_children([Bookmark::new("Leaf", 0)]),
            Bookmark::new("Another", 1),
        ]);
        closed.open = false;
        let items = [
            Bookmark::new("目录", None).with_children([closed, Bookmark::new("Visible", 0)]),
            Bookmark::new("End", 2),
        ];
        doc.set_bookmarks(&items)?;
        assert_eq!(doc.bookmarks()?, items);

        let root_id = id(doc.catalog()?, "Outlines");
        let root = doc.get(root_id)?.as_dict().unwrap();
        assert_eq!(root.get("Count"), Some(&Object::Int(4)));
        let first_id = id(root, "First");
        let first = doc.get(first_id)?.as_dict().unwrap();
        let last = doc.get(id(root, "Last"))?.as_dict().unwrap();
        assert_eq!(id(first, "Parent"), root_id);
        assert_eq!(id(first, "Next"), id(root, "Last"));
        assert_eq!(id(last, "Prev"), first_id);
        assert!(!first.contains_key("Prev") && !last.contains_key("Next"));
        assert_eq!(first.get("Count"), Some(&Object::Int(2)));
        let branch = doc.get(id(first, "First"))?.as_dict().unwrap();
        assert_eq!(id(branch, "Parent"), first_id);
        assert_eq!(branch.get("Count"), Some(&Object::Int(-3)));
        assert_eq!(id(branch, "Next"), id(first, "Last"));

        assert!(doc.set_bookmarks(&[Bookmark::new("Invalid", 3)]).is_err());
        assert_eq!(id(doc.catalog()?, "Outlines"), root_id);
        doc.set_bookmarks(&items[1..])?;
        assert_eq!(doc.bookmarks()?, items[1..]);
        doc.set_bookmarks(&[])?;
        assert!(!doc.catalog()?.contains_key("Outlines"));
        Ok(())
    }

    #[test]
    fn navigation_survives_save_and_reload() -> Result<()> {
        let mut doc = document()?;
        let items = [Bookmark::new("目录", None).with_children([Bookmark::new("Chapter", 1)])];
        doc.set_bookmarks(&items)?;
        doc.add_page_link(0, Rect::new(20.0, 40.0, 100.0, 18.0), 2)?;
        let doc = Document::from_bytes(&doc.to_bytes()?)?;
        assert_eq!(doc.bookmarks()?, items);
        let links = doc.page_dict(0)?.get("Annots").unwrap().as_array().unwrap();
        let link = doc.resolve(&links[0])?.as_dict().unwrap();
        assert_eq!(link.get("Dest"), Some(&destination(doc.page_id(2)?)));
        Ok(())
    }

    #[test]
    fn resolves_indirect_goto_and_stops_child_and_sibling_cycles() -> Result<()> {
        let mut doc = document()?;
        let target = doc.add_object(vec![
            Object::Ref(doc.page_id(1)?),
            Object::name("XYZ"),
            Object::Null,
            Object::Null,
            Object::Int(1),
        ]);
        let mut action = Dict::new();
        action.insert("S", Object::name("GoTo"));
        action.insert("D", target);
        let mut first = Dict::new();
        first.insert("Title", Object::text("Local"));
        first.insert("A", doc.add_object(action.clone()));
        let first_id = doc.add_object(first);
        action.insert("S", Object::name("GoToR"));
        let mut child = Dict::new();
        child.insert("Title", Object::text("Remote"));
        child.insert("A", action);
        child.insert("First", first_id);
        let child_id = doc.add_object(child);
        let first = doc.get_mut(first_id)?.as_dict_mut().unwrap();
        first.insert("First", child_id);
        first.insert("Next", first_id);
        let mut root = Dict::new();
        root.insert("First", first_id);
        doc.catalog_mut()?.insert("Outlines", root);
        assert_eq!(
            doc.bookmarks()?,
            [Bookmark::new("Local", 1).with_children([Bookmark::new("Remote", None)])]
        );
        Ok(())
    }

    #[test]
    fn reads_legacy_names_and_string_destinations_in_a_name_tree() -> Result<()> {
        let mut doc = document()?;
        let mut legacy = Dict::new();
        legacy.insert("start", destination(doc.page_id(0)?));
        doc.catalog_mut()?.insert("Dests", legacy);
        let mut value = Dict::new();
        value.insert("D", destination(doc.page_id(2)?));
        let mut leaf = Dict::new();
        leaf.insert("Names", vec![Object::string("end"), Object::Dict(value)]);
        let tree = doc.add_object(Dict::new());
        let kids = vec![Object::Ref(tree), Object::Ref(doc.add_object(leaf))];
        doc.get_mut(tree)?
            .as_dict_mut()
            .unwrap()
            .insert("Kids", kids);
        let mut names = Dict::new();
        names.insert("Dests", tree);
        doc.catalog_mut()?.insert("Names", names);

        let mut last = Dict::new();
        last.insert("Title", Object::text("Last"));
        last.insert("Dest", Object::string("end"));
        let mut first = Dict::new();
        first.insert("Title", Object::text("First"));
        first.insert("Dest", Object::name("start"));
        first.insert("Next", doc.add_object(last));
        let mut root = Dict::new();
        root.insert("First", doc.add_object(first));
        doc.catalog_mut()?.insert("Outlines", root);
        assert_eq!(
            doc.bookmarks()?,
            [Bookmark::new("First", 0), Bookmark::new("Last", 2)]
        );
        Ok(())
    }

    #[test]
    fn limits_deep_input_in_both_directions() -> Result<()> {
        let mut doc = document()?;
        let mut item = Bookmark::new("Leaf", 0);
        for _ in 0..MAX_DEPTH {
            item = Bookmark::new("Parent", None).with_children([item]);
        }
        assert!(matches!(doc.set_bookmarks(&[item]), Err(Error::Limit(_))));
        let mut raw = Object::Null;
        for _ in 0..=MAX_DEPTH {
            let mut node = Dict::new();
            node.insert("Title", Object::text("Deep"));
            node.insert("First", raw);
            raw = Object::Ref(doc.add_object(node));
        }
        let mut root = Dict::new();
        root.insert("First", raw);
        doc.catalog_mut()?.insert("Outlines", root);
        assert!(matches!(doc.bookmarks(), Err(Error::Limit(_))));
        Ok(())
    }

    #[test]
    fn page_links_preserve_shared_annotations_and_validate_inputs() -> Result<()> {
        let mut doc = document()?;
        let other = Object::Ref(doc.add_object(Dict::new()));
        let shared = doc.add_object(vec![other.clone()]);
        doc.page_dict_mut(0)?.insert("Annots", shared);
        doc.page_dict_mut(1)?.insert("Annots", shared);
        let rect = Rect::new(10.5, 20.0, 90.0, 30.0);
        assert!(
            doc.add_page_link(0, Rect::new(0.0, 0.0, f64::NAN, 1.0), 1)
                .is_err()
        );
        assert!(
            doc.add_page_link(0, Rect::new(0.0, 0.0, 1.0, 0.0), 1)
                .is_err()
        );
        assert!(
            doc.add_page_link(0, Rect::new(0.0, 0.0, 1.0, 1.0), 3)
                .is_err()
        );
        assert_eq!(id(doc.page_dict(0)?, "Annots"), shared);
        let link = doc.add_page_link(0, rect, 2)?;
        let second = doc.add_page_link(0, Rect::new(0.0, 0.0, 1.0, 1.0), 1)?;
        assert_eq!(id(doc.page_dict(1)?, "Annots"), shared);
        assert_eq!(
            doc.get(shared)?.as_array().unwrap(),
            std::slice::from_ref(&other)
        );
        assert_eq!(
            doc.page_dict(0)?.get("Annots").unwrap().as_array().unwrap(),
            &[other, Object::Ref(link), Object::Ref(second)]
        );
        let annot = doc.get(link)?.as_dict().unwrap();
        assert!(annot.get("Subtype").unwrap().is_name("Link"));
        assert_eq!(id(annot, "P"), doc.page_id(0)?);
        assert_eq!(
            annot.get("Rect"),
            Some(&Object::Array(
                [10.5, 20.0, 100.5, 50.0].map(Object::Real).to_vec()
            ))
        );
        assert_eq!(
            annot.get("Dest"),
            Some(&Object::Array(vec![
                Object::Ref(doc.page_id(2)?),
                Object::name("Fit")
            ]))
        );
        Ok(())
    }
}
