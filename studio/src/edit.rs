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
                            run_bytes: hit.run_bytes,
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

    // Carry a pending selection edit into the run inspector so the user
    // can choose a different font without retyping or guessing which
    // occurrence of a repeated word was selected.
    pub fn edit_full_run(&mut self) -> Result<()> {
        let Some(s) = &self.selection else {
            return Ok(());
        };
        let Item::Fragment {
            value,
            replaceable: true,
            run_bytes: Some(range),
            ..
        } = &s.item
        else {
            return Ok(());
        };
        let doc = self.editor.document();
        let mut run = Selection::read(doc, self.page, HitKind::Text, s.index)?;
        if let Item::Text { value: text, .. } = &mut run.item {
            if text.get(range.clone()) != Some(s.original_text.as_str()) {
                return Err(Error::Invalid("selected text has changed".into()));
            }
            text.replace_range(range.clone(), value);
        }
        run.check_font(doc, self.page);
        self.tool = Tool::Objects;
        self.selection = Some(run);
        Ok(())
    }

    pub fn paragraph(&mut self) -> Result<()> {
        let Some(s) = &self.selection else {
            return Ok(());
        };
        let Item::Text {
            target: TextTarget::Run { .. },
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
            if let Ok(pages) = self.editor.document().page_count() {
                self.pages = pages;
                self.page = self.page.min(pages.saturating_sub(1));
            }
            self.selection = None;
            self.revision += 1;
            self.since_save = self.since_save.map(|n| if redo { n + 1 } else { n - 1 });
        }
    }

    pub fn apply(&mut self) -> Result<()> {
        if self.pending() {
            if let Some((ch, _)) = self.selection.as_ref().and_then(Selection::missing_glyph) {
                return Err(Error::Unsupported(format!(
                    "The original PDF font can’t write {ch:?}. Choose a replacement font in the inspector before saving."
                )));
            }
            self.commit(false)?;
        }
        Ok(())
    }

    pub fn apply_with_font(&mut self, ttf: Option<&[u8]>) -> Result<()> {
        let Some(s) = &self.selection else {
            return Ok(());
        };
        let Item::Text {
            value,
            mode: Mode::Original,
            target: TextTarget::Run { .. },
            ..
        } = &s.item
        else {
            return Ok(());
        };
        self.selection = self.editor.edit("Replace text with another font", |doc| {
            let font = match ttf {
                Some(bytes) => doc.embed_ttf(bytes, value)?,
                None => Font::Helvetica,
            };
            s.move_run(doc, self.page)?;
            doc.replace_text_run_with_font(self.page, s.index, value, font)?;
            Selection::read(doc, self.page, s.kind, s.index).map(Some)
        })?;
        self.edited();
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

    pub(crate) fn edited(&mut self) {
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
    Run {
        resource: Vec<u8>,
        missing: Option<(char, bool)>,
    },
    Block {
        end: usize,
        size: f64,
    },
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
        run_bytes: Option<std::ops::Range<usize>>,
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
        destination: Option<usize>,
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
                        target: TextTarget::Run {
                            resource: g.run.font,
                            missing: None,
                        },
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
                        destination: if a.subtype == "Link" {
                            doc.page_link_target(page, index).ok().flatten()
                        } else {
                            None
                        },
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

    // Check only when typing, not on every GUI frame. A PDF font can have
    // a large ToUnicode table and a name that isn't valid UTF-8.
    pub fn check_font(&mut self, doc: &Document, page: usize) {
        if let Item::Text {
            target: TextTarget::Run { resource, missing },
            value,
            ..
        } = &mut self.item
        {
            *missing = if *value == self.original_text || value.contains(['\r', '\n']) {
                None
            } else {
                doc.missing_text_glyph(page, resource, value)
                    .ok()
                    .flatten()
                    .map(|ch| (ch, Font::Helvetica.can_encode(doc, value)))
            };
        }
    }

    pub fn missing_glyph(&self) -> Option<(char, bool)> {
        match &self.item {
            Item::Text {
                target: TextTarget::Run { missing, .. },
                mode: Mode::Original,
                ..
            } => *missing,
            _ => None,
        }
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

    fn move_run(&self, doc: &mut Document, page: usize) -> Result<()> {
        if self.bounds != self.original {
            doc.move_text_run(
                page,
                self.index,
                self.bounds.x - self.original.x,
                self.bounds.y - self.original.y,
            )?;
        }
        Ok(())
    }

    fn write(&self, doc: &mut Document, page: usize) -> Result<()> {
        let i = self.index;
        let (old, new) = (self.original, self.bounds);
        match &self.item {
            Item::Fragment {
                value, run_bytes, ..
            } => match doc.replace_selected_text(page, old, value) {
                Ok(true) => {}
                Ok(false) => return Err(Error::Invalid("no text selected".into())),
                Err(Error::Unsupported(reason)) if run_bytes.is_some() => {
                    return Err(Error::Unsupported(format!(
                        "{reason}. Choose Edit full run… to keep your draft and change the font."
                    )));
                }
                Err(e) => return Err(e),
            },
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
                        TextTarget::Run { .. } => {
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
                self.move_run(doc, page)?;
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
    fn missing_letter_can_be_recovered_without_losing_the_draft_or_original_ink() -> Result<()> {
        use pdfweave::{Dict, Object, Stream};

        let mut doc = Document::new();
        doc.add_page(400., 300.)?;
        let map = b"6 beginbfchar <0001> <0041> <0002> <0062> <0003> <0068>
                    <0004> <0069> <0005> <0073> <0006> <0065> endbfchar";
        let mut font = Dict::new();
        font.insert("Subtype", Object::name("Type0"));
        font.insert("Encoding", Object::name("Identity-H"));
        font.insert(
            "ToUnicode",
            doc.add_object(Stream::new(Dict::new(), map.to_vec())),
        );
        doc.set_resource(0, "Font", b"Small", font.into())?;
        doc.set_page_content(
            0,
            b"0.2 0.4 0.6 rg BT /Small 11 Tf 40 200 Td <00010002> Tj <0006> Tj ET",
        )?;
        let original = doc.page_content(0)?;
        let mut file = Workspace::new("draft.pdf".into(), doc)?;
        file.pick((42., 202.))?;
        let sel = file.selection.as_mut().unwrap();
        let Item::Text { value, .. } = &mut sel.item else {
            panic!()
        };
        *value = "Abhishek".into();
        sel.check_font(file.editor.document(), 0);
        assert_eq!(sel.missing_glyph(), Some(('k', true)));
        assert!(file.apply().is_err());
        assert!(file.apply_with_font(Some(b"invalid font")).is_err());
        assert!(file.pending());
        assert!(file.editor.undo_label().is_none());
        assert_eq!(file.editor.document().page_content(0)?, original);
        file.apply_with_font(None)?;
        assert!(!file.pending());
        let saved = Document::from_bytes(&file.editor.document().to_bytes()?)?;
        let runs = saved.text_runs(0)?;
        assert_eq!(runs[0].text, "Abhishek");
        assert_eq!((runs[0].x, runs[0].y, runs[0].font_size), (40., 200., 11.));
        assert_eq!(runs[1].font, b"Small");
        assert!((runs[1].x - 62.).abs() < 1e-6);
        let ops = saved.operations(0)?;
        assert_eq!(ops.iter().filter(|o| o.operator == "rg").count(), 1);
        assert_eq!(ops[0].operands[0].as_f64(), Some(0.2));
        file.history(false);
        assert!(!file.dirty());
        assert_eq!(file.editor.document().page_content(0)?, original);
        Ok(())
    }

    #[test]
    fn selection_draft_opens_the_right_word_in_a_positioned_run_and_undo_restores_gaps()
    -> Result<()> {
        use pdfweave::{Dict, Object, Stream};

        let mut doc = Document::new();
        doc.add_page(300., 200.)?;
        let mut font = Dict::new();
        font.insert("Subtype", Object::name("Type0"));
        font.insert("Encoding", Object::name("Identity-H"));
        let map = b"3 beginbfchar <0001> <00E9> <0002> <0061> <0003> <0062> endbfchar";
        font.insert(
            "ToUnicode",
            doc.add_object(Stream::new(Dict::new(), map.to_vec())),
        );
        doc.set_resource(0, "Font", b"F", font.into())?;
        doc.set_page_content(
            0,
            b"BT /F 10 Tf 20 120 Td [<0001> -200 <00020003> -304 <00020003>] TJ ET",
        )?;
        let original = doc.page_content(0)?;
        let last = doc.find_text(0, "ab")?[1].bounds;
        let mut file = Workspace::new("words.pdf".into(), doc)?;
        file.tool = Tool::SelectText;
        file.select_box(last)?;
        let Item::Fragment { value, .. } = &mut file.selection.as_mut().unwrap().item else {
            panic!()
        };
        *value = "ak".into();
        assert!(
            file.apply()
                .unwrap_err()
                .to_string()
                .contains("Edit full run")
        );
        file.edit_full_run()?;
        let sel = file.selection.as_mut().unwrap();
        assert_eq!(sel.missing_glyph(), Some(('k', true)));
        let Item::Text { value, .. } = &mut sel.item else {
            panic!()
        };
        assert_eq!(value, "é ab ak");
        *value = "é ab a b".into();
        sel.check_font(file.editor.document(), 0);
        assert_eq!(sel.missing_glyph(), None);
        assert_eq!(file.editor.document().page_content(0)?, original);
        file.apply()?;
        let edited = file.editor.document().glyph_runs(0)?;
        assert_eq!(edited[0].run.text, "é ab a b");
        assert_eq!(edited[0].run.font, b"F");
        file.history(false);
        assert_eq!(file.editor.document().page_content(0)?, original);
        file.history(true);
        assert_eq!(file.editor.document().glyph_runs(0)?, edited);
        Ok(())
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
