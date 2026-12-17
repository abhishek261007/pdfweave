use pdfweave::{
    Color, Document, Editor, Error, FieldKind, Font, FormField, HitKind, Rect, Result,
    TextBoxStyle, TextStyle,
};
use std::path::PathBuf;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Tool {
    Objects,
    SelectText,
    AddText,
}

pub struct Workspace {
    pub path: PathBuf,
    pub editor: Editor,
    pub pages: usize,
    pub page: usize,
    pub tool: Tool,
    pub selection: Option<Selection>,
    pub revision: u64,
    // Signed distance from the last save. None means a branch discarded that state.
    since_save: Option<i64>,
}

impl Workspace {
    pub fn new(path: PathBuf, doc: Document) -> Result<Self> {
        let pages = doc.page_count()?;
        if pages == 0 {
            return Err(Error::Invalid("the document has no pages".into()));
        }
        Ok(Self {
            path,
            editor: Editor::new(doc, 50),
            pages,
            page: 0,
            tool: Tool::Objects,
            selection: None,
            revision: 0,
            since_save: Some(0),
        })
    }

    pub fn pending(&self) -> bool {
        self.selection.as_ref().is_some_and(Selection::changed)
    }

    pub fn dirty(&self) -> bool {
        self.since_save != Some(0) || self.pending()
    }

    pub fn save(&mut self, path: PathBuf) -> Result<()> {
        self.apply()?;
        self.editor.document().save(&path)?;
        self.path = path;
        self.since_save = Some(0);
        Ok(())
    }

    pub fn pick(&mut self, (x, y): (f64, f64)) -> Result<()> {
        let doc = self.editor.document();
        self.selection = doc
            .hit_test(self.page, x, y)?
            .map(|hit| Selection::read(doc, self.page, hit.kind, hit.index))
            .transpose()?;
        Ok(())
    }

    pub fn select_box(&mut self, rect: Rect) -> Result<()> {
        self.selection = match self.tool {
            Tool::Objects => return Ok(()),
            Tool::SelectText => {
                self.editor
                    .document()
                    .text_selection(self.page, rect)?
                    .map(|hit| Selection {
                        kind: HitKind::Text,
                        index: hit.runs.start,
                        bounds: rect,
                        original: rect,
                        original_text: hit.text.clone(),
                        item: Item::Fragment {
                            value: hit.text,
                            quads: hit.quads,
                            replaceable: hit.replaceable,
                        },
                    })
            }
            Tool::AddText => Some(Selection::text_box(
                0,
                rect,
                String::new(),
                12.,
                TextTarget::New,
            )),
        };
        Ok(())
    }

    pub fn paragraph(&mut self) -> Result<()> {
        let Some(s) = &self.selection else {
            return Ok(());
        };
        let Item::Text {
            target: TextTarget::Run(_),
            ..
        } = s.item
        else {
            return Ok(());
        };
        let block = self
            .editor
            .document()
            .text_blocks(self.page)?
            .into_iter()
            .find(|b| b.runs.contains(&s.index))
            .ok_or_else(|| {
                Error::Unsupported("this text has no upright, editable paragraph".into())
            })?;
        // Use page-space em height, since Tf may be 1 with a scaled text matrix.
        let size = s.original.height;
        self.selection = Some(Selection::text_box(
            block.runs.start,
            block.bounds,
            block.text,
            size,
            TextTarget::Block {
                end: block.runs.end,
                size,
            },
        ));
        Ok(())
    }

    pub fn highlight(&mut self) -> Result<()> {
        let Some(Selection {
            item: Item::Fragment { .. },
            bounds,
            ..
        }) = &self.selection
        else {
            return Ok(());
        };
        self.editor.edit("Highlight selection", |doc| {
            if !doc.highlight_selection(self.page, *bounds, Color::YELLOW)? {
                return Err(Error::Invalid("no text selected".into()));
            }
            Ok(())
        })?;
        self.selection = None;
        self.edited();
        Ok(())
    }

    pub fn reset(&mut self) -> Result<()> {
        if let Some(s) = &mut self.selection {
            match &mut s.item {
                Item::Fragment { value, .. } => value.clone_from(&s.original_text),
                Item::Text {
                    target: TextTarget::New,
                    ..
                } => self.selection = None,
                _ => {
                    self.selection = Some(Selection::read(
                        self.editor.document(),
                        self.page,
                        s.kind,
                        s.index,
                    )?)
                }
            }
        }
        Ok(())
    }

    pub fn history(&mut self, redo: bool) {
        let changed = if redo {
            self.editor.redo()
        } else {
            self.editor.undo()
        };
        if changed {
            self.selection = None;
            self.revision += 1;
            self.since_save = self.since_save.map(|n| if redo { n + 1 } else { n - 1 });
        }
    }

    pub fn apply(&mut self) -> Result<()> {
        if self.pending() {
            self.commit(false)?;
        }
        Ok(())
    }

    pub fn commit(&mut self, remove: bool) -> Result<()> {
        let Some(s) = &self.selection else {
            return Ok(());
        };
        if remove && !s.deletable() {
            return Ok(());
        }
        let action = if remove { "Delete" } else { "Edit" };
        let label = format!("{action} {}", s.title().to_lowercase());
        self.selection = self.editor.edit(label, |doc| {
            if remove {
                s.delete(doc, self.page)?;
                return Ok(None);
            }
            s.write(doc, self.page)?;
            if matches!(s.item, Item::Fragment { .. })
                || matches!(&s.item, Item::Text { value, mode, .. } if value.is_empty() || *mode == Mode::Wrap) {
                return Ok(None); // deletion and reflow can renumber runs
            }
            Selection::read(doc, self.page, s.kind, s.index).map(Some)
        })?;
        if self.tool == Tool::AddText {
            self.tool = Tool::Objects;
        }
        self.edited();
        Ok(())
    }

    fn edited(&mut self) {
        self.since_save = self.since_save.filter(|&n| n >= 0).map(|n| n + 1);
        self.revision += 1;
    }
}

#[derive(PartialEq, Eq, Clone, Copy)]
pub enum Mode {
    Original,
    Styled,
    Fit,
    Wrap,
}

pub enum TextTarget {
    Run(String),
    Block { end: usize, size: f64 },
    New,
}

pub enum Item {
    Text {
        value: String,
        target: TextTarget,
        mode: Mode,
        size: f64,
        font: Font,
        rgb: [u8; 3],
    },
    Fragment {
        value: String,
        quads: Vec<[f64; 8]>,
        replaceable: bool,
    },
    Image {
        name: Vec<u8>,
        uses: usize,
        replacement: Option<PathBuf>,
    },
    Form {
        name: String,
        find: String,
        replace: String,
    },
    Path {
        editable: bool,
        recolor: bool,
        rgb: [u8; 3],
    },
    Annotation {
        subtype: String,
        contents: String,
    },
    Widget {
        field: Option<FormField>,
        value: String,
    },
}

pub struct Selection {
    pub kind: HitKind,
    pub index: usize,
    pub item: Item,
    pub bounds: Rect,
    pub original: Rect,
    original_text: String,
}

impl Selection {
    fn text_box(index: usize, bounds: Rect, value: String, size: f64, target: TextTarget) -> Self {
        Self {
            kind: HitKind::Text,
            index,
            bounds,
            original: bounds,
            original_text: value.clone(),
            item: Item::Text {
                value,
                target,
                mode: Mode::Wrap,
                size,
                font: Font::Helvetica,
                rgb: [0; 3],
            },
        }
    }

    fn read(doc: &Document, page: usize, kind: HitKind, index: usize) -> Result<Self> {
        let missing = || Error::Invalid("selected object no longer exists".into());
        let (bounds, item) = match kind {
            HitKind::Text => {
                let g = doc
                    .glyph_runs(page)?
                    .into_iter()
                    .nth(index)
                    .ok_or_else(missing)?;
                (
                    g.bounds,
                    Item::Text {
                        value: g.run.text,
                        target: TextTarget::Run(String::from_utf8_lossy(&g.run.font).into_owned()),
                        mode: Mode::Original,
                        size: g.run.font_size.abs(),
                        font: Font::Helvetica,
                        rgb: [0; 3],
                    },
                )
            }
            HitKind::Image | HitKind::Form => {
                let placements = doc.placements(page)?;
                let p = placements.get(index).ok_or_else(missing)?;
                let item = if kind == HitKind::Image {
                    Item::Image {
                        name: p.name.clone(),
                        uses: placements.iter().filter(|q| q.name == p.name).count(),
                        replacement: None,
                    }
                } else {
                    Item::Form {
                        name: String::from_utf8_lossy(&p.name).into_owned(),
                        find: String::new(),
                        replace: String::new(),
                    }
                };
                (p.bounds, item)
            }
            HitKind::Path => {
                let path = doc
                    .vector_paths(page)?
                    .into_iter()
                    .find(|p| p.index == index)
                    .ok_or_else(missing)?;
                (
                    path.bounds,
                    Item::Path {
                        editable: path.editable,
                        recolor: false,
                        rgb: [0, 125, 116],
                    },
                )
            }
            HitKind::Annotation => {
                // Null entries in /Annots are skipped without renumbering.
                let a = doc
                    .annotations(page)?
                    .into_iter()
                    .find(|a| a.index == index)
                    .ok_or_else(missing)?;
                let item = if a.subtype == "Widget" {
                    let field = widget_field(doc, page, index)?;
                    let value = field
                        .as_ref()
                        .and_then(|f| f.value.clone())
                        .unwrap_or_default();
                    Item::Widget { field, value }
                } else {
                    Item::Annotation {
                        subtype: a.subtype,
                        contents: a.contents.unwrap_or_default(),
                    }
                };
                (a.bounds, item)
            }
        };
        let original_text = match &item {
            Item::Text { value, .. } | Item::Widget { value, .. } => value.clone(),
            Item::Annotation { contents, .. } => contents.clone(),
            _ => String::new(),
        };
        Ok(Self {
            kind,
            index,
            item,
            bounds,
            original: bounds,
            original_text,
        })
    }

    pub fn title(&self) -> &'static str {
        match self.item {
            Item::Text {
                target: TextTarget::New,
                ..
            } => "New text box",
            Item::Text {
                target: TextTarget::Block { .. },
                ..
            } => "Paragraph",
            Item::Text { .. } => "Text run",
            Item::Fragment { .. } => "Selected text",
            Item::Image { .. } => "Image",
            Item::Form { .. } => "Form placement",
            Item::Path { .. } => "Vector path",
            Item::Annotation { .. } => "Annotation",
            Item::Widget { .. } => "Form field",
        }
    }

    pub fn movable(&self) -> bool {
        !matches!(
            self.item,
            Item::Widget { .. }
                | Item::Fragment { .. }
                | Item::Path {
                    editable: false,
                    ..
                }
        )
    }

    pub fn deletable(&self) -> bool {
        self.movable()
            && !matches!(
                self.item,
                Item::Text {
                    target: TextTarget::Block { .. } | TextTarget::New,
                    ..
                }
            )
    }

    pub fn paragraph_selected(&self) -> bool {
        matches!(
            self.item,
            Item::Text {
                target: TextTarget::Block { .. },
                ..
            }
        )
    }

    pub fn changed(&self) -> bool {
        if let Item::Text {
            target: TextTarget::New,
            value,
            ..
        } = &self.item
        {
            return !value.trim().is_empty();
        }
        self.bounds != self.original
            || match &self.item {
                Item::Fragment { value, .. } => *value != self.original_text,
                Item::Text {
                    value,
                    target: TextTarget::Block { size: original, .. },
                    size,
                    font,
                    rgb,
                    ..
                } => {
                    *value != self.original_text
                        || size != original
                        || *font != Font::Helvetica
                        || *rgb != [0; 3]
                }
                Item::Text { value, mode, .. } => {
                    *value != self.original_text || *mode != Mode::Original
                }
                Item::Image { replacement, .. } => replacement.is_some(),
                Item::Form { find, replace, .. } => !find.is_empty() || !replace.is_empty(),
                Item::Path { recolor, .. } => *recolor,
                Item::Annotation { contents, .. } => *contents != self.original_text,
                Item::Widget { value, .. } => *value != self.original_text,
            }
    }

    fn delete(&self, doc: &mut Document, page: usize) -> Result<()> {
        match self.kind {
            HitKind::Text => doc.replace_text_run(page, self.index, ""),
            HitKind::Image | HitKind::Form => doc.delete_placement(page, self.index),
            HitKind::Path => doc.delete_path(page, self.index),
            HitKind::Annotation => doc.remove_annotation(page, self.index),
        }
    }

    fn write(&self, doc: &mut Document, page: usize) -> Result<()> {
        let i = self.index;
        let (old, new) = (self.original, self.bounds);
        let (dx, dy) = (new.x - old.x, new.y - old.y);
        match &self.item {
            Item::Fragment { value, .. } => {
                if !doc.replace_selected_text(page, old, value)? {
                    return Err(Error::Invalid("no text selected".into()));
                }
            }
            Item::Text {
                value,
                target,
                mode,
                size,
                font,
                rgb,
            } => {
                let style = TextStyle::new(*font, *size).with_color(color(*rgb));
                if *mode == Mode::Wrap {
                    let options = TextBoxStyle::new(style).shrink_to_fit(size.min(6.));
                    match target {
                        TextTarget::New => doc.draw_text_box(page, value, new, options)?,
                        TextTarget::Block { end, .. } => {
                            doc.reflow_text(page, i..*end, value, new, options)?
                        }
                        TextTarget::Run(_) => {
                            doc.reflow_text(page, i..i + 1, value, new, options)?
                        }
                    };
                    return Ok(());
                }
                if value.contains(['\r', '\n']) {
                    return Err(Error::Invalid(
                        "choose Wrap in box for multiple lines".into(),
                    ));
                }
                if old != new {
                    doc.move_text_run(page, i, dx, dy)?;
                }
                match mode {
                    Mode::Original if *value != self.original_text => {
                        doc.replace_text_run(page, i, value)?
                    }
                    Mode::Styled => doc.replace_text_run_styled(page, i, value, style)?,
                    Mode::Fit => doc.replace_text_run_fitted(page, i, value, style)?,
                    _ => (),
                }
            }
            Item::Image {
                name, replacement, ..
            } => {
                if old != new {
                    doc.set_placement_bounds(page, i, new)?;
                }
                if let Some(path) = replacement {
                    if std::fs::metadata(path)?.len() > 64 << 20 {
                        return Err(Error::Limit("image file exceeds 64 MiB"));
                    }
                    doc.replace_image(page, name, &std::fs::read(path)?)?;
                }
            }
            Item::Form { find, replace, .. } => {
                if old != new {
                    doc.set_placement_bounds(page, i, new)?;
                }
                if (!find.is_empty() || !replace.is_empty())
                    && (find == replace || doc.replace_form_text(page, i, find, replace)? == 0)
                {
                    return Err(Error::Invalid(
                        "no matching text to change in this form".into(),
                    ));
                }
            }
            Item::Path { recolor, rgb, .. } => {
                if old != new {
                    let sx = if old.width > 0. {
                        new.width / old.width
                    } else {
                        1.
                    };
                    let sy = if old.height > 0. {
                        new.height / old.height
                    } else {
                        1.
                    };
                    doc.transform_path(
                        page,
                        i,
                        [sx, 0., 0., sy, new.x - sx * old.x, new.y - sy * old.y],
                    )?;
                }
                if *recolor {
                    doc.recolor_path(page, i, color(*rgb))?;
                }
            }
            Item::Annotation { contents, .. } => {
                if old != new {
                    doc.set_annotation_bounds(page, i, new)?;
                }
                if *contents != self.original_text {
                    doc.set_annotation_contents(page, i, contents)?;
                }
            }
            Item::Widget {
                field: Some(field),
                value,
            } => doc.set_field_value(&field.name, value)?,
            Item::Widget { field: None, .. } => {
                return Err(Error::Unsupported("unnamed widget".into()));
            }
        }
        Ok(())
    }
}

fn color([r, g, b]: [u8; 3]) -> Color {
    Color::rgb8(r, g, b)
}

// A widget can be a terminal field itself, or inherit a name from its parents.
fn widget_field(doc: &Document, page: usize, index: usize) -> Result<Option<FormField>> {
    let Some(entries) = doc.page_dict(page)?.get("Annots") else {
        return Ok(None);
    };
    let mut entry = doc.resolve(entries)?.as_array().and_then(|a| a.get(index));
    let mut names = Vec::new();
    for _ in 0..64 {
        let Some(object) = entry else { break };
        let Some(dict) = doc.resolve(object)?.as_dict() else {
            return Ok(None);
        };
        if let Some(t) = dict.get("T")
            && let Some(name) = doc.resolve(t)?.as_text()
        {
            names.push(name);
        }
        entry = dict.get("Parent");
    }
    if names.is_empty() || entry.is_some() {
        return Ok(None);
    }
    names.reverse();
    let name = names.join(".");
    Ok(doc.form_fields()?.into_iter().find(|f| {
        f.name == name
            && matches!(
                f.kind,
                FieldKind::Text | FieldKind::Choice | FieldKind::Checkbox | FieldKind::Radio
            )
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Result<Workspace> {
        let mut doc = Document::new();
        doc.add_page(400., 500.)?;
        doc.draw_text(0, "Old first line", 50., 340., 12.)?;
        doc.draw_text(0, "Old next line", 50., 325., 12.)?;
        doc.draw_text(0, "Other column", 240., 340., 12.)?;
        Workspace::new("proof.pdf".into(), Document::from_bytes(&doc.to_bytes()?)?)
    }

    #[test]
    fn paragraph_edit_is_atomic_and_leaves_the_other_column_in_place() -> Result<()> {
        let mut file = sample()?;
        let before = file.editor.document().text_runs(0)?;
        file.pick((53., 327.))?;
        file.paragraph()?;
        assert!(!file.dirty());
        let sel = file.selection.as_mut().unwrap();
        let Item::Text { value, .. } = &mut sel.item else {
            panic!()
        };
        assert_eq!(value, "Old first line\nOld next line");
        *value = "Updated text".into();
        sel.bounds.width = 0.01;
        assert!(file.apply().is_err());
        assert!(file.pending());
        assert_eq!(file.editor.document().text_runs(0)?, before);
        assert!(file.editor.undo_label().is_none());
        file.selection.as_mut().unwrap().bounds.width = 100.;
        file.apply()?;
        let doc = file.editor.document();
        let saved = Document::from_bytes(&doc.to_bytes()?)?;
        let after = saved.text_runs(0)?;
        assert_eq!(after.len(), 2);
        assert_eq!(after[0].text, "Other column");
        assert_eq!((after[0].x, after[0].y), (before[2].x, before[2].y));
        assert_eq!(after[1].text, "Updated text");
        file.history(false);
        assert_eq!(file.editor.document().text_runs(0)?, before);
        assert!(!file.dirty());
        Ok(())
    }

    #[test]
    fn multiline_highlight_and_add_text_are_independent_undo_steps() -> Result<()> {
        let mut file = sample()?;
        file.tool = Tool::SelectText;
        file.select_box(Rect::new(40., 320., 100., 40.))?;
        assert!(matches!(
            file.selection.as_ref().map(|s| &s.item),
            Some(Item::Fragment {
                replaceable: false,
                ..
            })
        ));
        let original = file.editor.document().page_content(0)?;
        file.highlight()?;
        assert_eq!(file.editor.document().page_content(0)?, original);
        assert_eq!(
            file.editor.document().annotations(0)?[0].subtype,
            "Highlight"
        );
        file.tool = Tool::AddText;
        file.select_box(Rect::new(40., 130., 100., 40.))?;
        file.commit(true)?;
        assert_eq!(file.editor.document().page_content(0)?, original);
        let Item::Text { value, .. } = &mut file.selection.as_mut().unwrap().item else {
            panic!()
        };
        *value = "Approved".into();
        file.apply()?;
        let saved = Document::from_bytes(&file.editor.document().to_bytes()?)?;
        assert_eq!(saved.find_text(0, "Approved")?.len(), 1);
        assert_eq!(saved.annotations(0)?.len(), 1);
        file.history(false);
        assert_eq!(file.editor.document().page_content(0)?, original);
        assert_eq!(file.editor.document().annotations(0)?.len(), 1);
        file.history(false);
        assert!(!file.dirty());
        assert!(file.editor.document().annotations(0)?.is_empty());
        file.history(true);
        assert_eq!(file.editor.document().annotations(0)?.len(), 1);
        Ok(())
    }
}
