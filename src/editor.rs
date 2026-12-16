use crate::{Document, Result};
use std::collections::VecDeque;

struct Step {
    label: String,
    document: Document,
}

/// A bounded undo/redo history. Each successful [`Editor::edit`] is one
/// undoable action regardless of how many individual objects it changes.
/// Snapshots share the input bytes, stream payloads and unchanged objects.
///
/// ```
/// use pdfweave::{Document, Editor, Result};
/// # fn main() -> Result<()> {
/// let mut document = Document::new();
/// document.add_page(595., 842.)?;
/// let mut editor = Editor::new(document, 20);
/// editor.edit("Rotate right", |doc| doc.rotate_page(0, 90))?;
/// assert!(editor.undo());
/// assert_eq!(editor.document().rotation(0)?, 0);
/// assert!(editor.redo());
/// assert_eq!(editor.document().rotation(0)?, 90);
/// # Ok(()) }
/// ```
pub struct Editor {
    current: Document,
    past: VecDeque<Step>,
    future: Vec<Step>,
    capacity: usize,
}

impl Editor {
    /// The limit counts actions, not bytes. A capacity of zero disables history.
    pub fn new(document: Document, capacity: usize) -> Self {
        Self {
            current: document,
            past: VecDeque::new(),
            future: Vec::new(),
            capacity,
        }
    }

    pub fn document(&self) -> &Document {
        &self.current
    }

    pub fn into_document(self) -> Document {
        self.current
    }

    /// A failed action preserves both the current state and the redo branch.
    pub fn edit<T>(
        &mut self,
        label: impl Into<String>,
        action: impl FnOnce(&mut Document) -> Result<T>,
    ) -> Result<T> {
        let mut next = self.current.clone();
        let result = action(&mut next)?;
        let before = std::mem::replace(&mut self.current, next);
        self.future.clear();
        if self.capacity > 0 {
            if self.past.len() == self.capacity {
                self.past.pop_front();
            }
            self.past.push_back(Step {
                label: label.into(),
                document: before,
            });
        }
        Ok(result)
    }

    pub fn undo_label(&self) -> Option<&str> {
        self.past.back().map(|step| step.label.as_str())
    }

    pub fn redo_label(&self) -> Option<&str> {
        self.future.last().map(|step| step.label.as_str())
    }

    pub fn undo(&mut self) -> bool {
        let Some(mut step) = self.past.pop_back() else {
            return false;
        };
        std::mem::swap(&mut self.current, &mut step.document);
        self.future.push(step);
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(mut step) = self.future.pop() else {
            return false;
        };
        std::mem::swap(&mut self.current, &mut step.document);
        self.past.push_back(step);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn undo_restores_source_revision_and_failed_action_keeps_redo() -> Result<()> {
        let mut doc = Document::new();
        doc.add_page(300., 400.)?;
        doc.draw_text(0, "Old", 20., 20., 12.)?;
        let bytes = doc.to_bytes()?;
        let mut editor = Editor::new(Document::from_bytes(&bytes)?, 2);
        editor.edit("Approve", |doc| {
            doc.replace_text(0, "Old", "New")?;
            doc.set_metadata("Title", "Final")
        })?;
        assert!(editor.undo());
        assert_eq!(editor.document().to_incremental_bytes()?, bytes);
        let failed = editor.edit("Broken", |doc| {
            doc.remove_page(0)?;
            doc.rotate_page(0, 90)
        });
        assert!(failed.is_err());
        assert_eq!(editor.redo_label(), Some("Approve"));
        assert!(editor.redo());
        let saved = Document::from_bytes(&editor.document().to_incremental_bytes()?)?;
        assert_eq!(saved.extract_text(0)?, "New");
        assert_eq!(saved.metadata("Title")?.as_deref(), Some("Final"));

        editor.edit("One", |d| d.rotate_page(0, 90))?;
        editor.edit("Two", |d| d.rotate_page(0, 90))?;
        assert!(editor.undo() && editor.undo());
        assert!(!editor.undo());
        editor.edit("Branch", |d| d.rotate_page(0, -90))?;
        assert_eq!(editor.undo_label(), Some("Branch"));
        assert!(!editor.redo());
        assert_eq!(editor.document().rotation(0)?, 270);
        Ok(())
    }
}
