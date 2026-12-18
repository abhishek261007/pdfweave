use crate::{app::Action, edit::Workspace, theme};
use eframe::egui::{Button, Ui};
use pdfweave::{Document, Error, Result};

#[derive(Clone, Copy)]
pub enum PageEdit {
    RotateLeft,
    RotateRight,
    Duplicate,
    InsertBlank,
    MoveEarlier,
    MoveLater,
    Delete,
}

impl PageEdit {
    fn enabled(self, file: &Workspace) -> bool {
        !file.pending()
            && match self {
                Self::MoveEarlier => file.page > 0,
                Self::MoveLater => file.page + 1 < file.pages,
                Self::Delete => file.pages > 1,
                _ => true,
            }
    }

    fn label(self) -> &'static str {
        match self {
            Self::RotateLeft => "Rotate left",
            Self::RotateRight => "Rotate right",
            Self::Duplicate => "Duplicate",
            Self::InsertBlank => "Insert blank after",
            Self::MoveEarlier => "Move earlier",
            Self::MoveLater => "Move later",
            Self::Delete => "Delete page",
        }
    }
}

pub fn controls(ui: &mut Ui, file: &Workspace, action: &mut Option<Action>) {
    use PageEdit::*;
    theme::section(ui, "MANAGE PAGE");
    for row in [
        &[RotateLeft, RotateRight][..],
        &[MoveEarlier, MoveLater],
        &[Duplicate, InsertBlank],
        &[Delete],
    ] {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().button_padding.x = 7.;
            for &op in row {
                if ui
                    .add_enabled(op.enabled(file), Button::new(op.label()))
                    .clicked()
                {
                    *action = Some(Action::PageEdit(op));
                }
            }
        });
    }
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().button_padding.x = 7.;
        if ui
            .button("Save page as…")
            .on_hover_text("Export this page to a separate PDF")
            .clicked()
        {
            *action = Some(Action::SavePage);
        }
        if ui
            .button("Append PDF…")
            .on_hover_text("Add another PDF after the last page")
            .clicked()
        {
            *action = Some(Action::AppendPdf);
        }
    });
}

impl Workspace {
    pub fn append_pdf(&mut self, source: &Document) -> Result<()> {
        if self.pending() || source.page_count()? == 0 {
            return Err(Error::Invalid(
                "cannot append an empty PDF or append during an edit".into(),
            ));
        }
        let first = self.pages;
        self.pages = self.editor.edit("Append PDF", |doc| {
            doc.append_document(source)?;
            doc.page_count()
        })?;
        self.page = first;
        self.selection = None;
        self.edited();
        Ok(())
    }

    pub fn edit_page(&mut self, op: PageEdit) -> Result<()> {
        use PageEdit::*;
        if !op.enabled(self) {
            return Err(Error::Invalid("page edit unavailable".into()));
        }
        let page = self.page;
        let target = match op {
            Duplicate | InsertBlank | MoveLater => page + 1,
            MoveEarlier => page - 1,
            Delete => page.min(self.pages - 2),
            _ => page,
        };
        self.pages = self.editor.edit(op.label(), |doc| {
            match op {
                RotateLeft => doc.rotate_page(page, -90)?,
                RotateRight => doc.rotate_page(page, 90)?,
                Duplicate => {
                    let copy = doc.duplicate_page(page)?;
                    if copy != target {
                        doc.move_page(copy, target)?;
                    }
                }
                InsertBlank => {
                    let crop = doc.crop_box(page)?;
                    let angle = doc.rotation(page)?;
                    doc.insert_page(target, crop.width, crop.height)?;
                    doc.rotate_page(target, angle)?;
                }
                MoveEarlier | MoveLater => doc.move_page(page, target)?,
                Delete => doc.remove_page(page)?,
            }
            doc.page_count()
        })?;
        self.page = target;
        self.selection = None;
        self.edited();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn undoing_a_duplicate_clamps_the_current_page() -> Result<()> {
        let mut doc = pdfweave::Document::new();
        doc.add_page(400., 500.)?;
        let mut file = Workspace::new("proof.pdf".into(), doc)?;
        file.edit_page(PageEdit::Duplicate)?;
        assert_eq!((file.page, file.pages), (1, 2));
        file.history(false);
        assert_eq!((file.page, file.pages), (0, 1));
        assert!(!file.dirty());
        assert!(file.edit_page(PageEdit::Delete).is_err());
        file.history(true);
        assert_eq!(file.pages, 2);
        assert!(file.dirty());
        Ok(())
    }

    #[test]
    fn page_edits_keep_the_selected_content_and_round_trip() -> Result<()> {
        use PageEdit::*;
        let mut doc = Document::new();
        doc.add_page(300., 500.)?;
        doc.draw_text(0, "First", 10., 50., 12.)?;
        let mut file = Workspace::new("first.pdf".into(), doc)?;
        let mut extra = Document::new();
        extra.add_page(500., 400.)?;
        extra.draw_text(0, "Second", 10., 60., 12.)?;
        file.append_pdf(&extra)?;
        assert_eq!((file.page, file.pages), (1, 2));
        file.edit_page(MoveEarlier)?;
        file.edit_page(RotateLeft)?;
        file.edit_page(InsertBlank)?;
        assert_eq!((file.page, file.pages), (1, 3));
        assert_eq!(file.editor.document().rotation(1)?, 270);
        assert!(file.editor.document().extract_text(1)?.is_empty());
        file.edit_page(Delete)?;
        assert_eq!(file.editor.document().extract_text(file.page)?, "First");
        file.edit_page(MoveEarlier)?;
        file.edit_page(MoveLater)?;
        let saved = Document::from_bytes(&file.editor.document().to_bytes()?)?;
        assert_eq!(saved.extract_text(0)?, "Second");
        assert_eq!(saved.rotation(0)?, 270);
        assert_eq!(saved.extract_pages(&[1])?.extract_text(0)?, "First");
        file.history(false);
        assert_eq!(file.editor.document().extract_text(0)?, "First");
        Ok(())
    }
}
