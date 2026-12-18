use crate::{app::Action, edit::Workspace, theme};
use eframe::egui::{self, Button, Context, Key, TextEdit};
use pdfweave::{Color, Error, Rect, Result, TextMatch};
use std::sync::mpsc::{self, Receiver, TryRecvError};

#[cfg(test)]
mod tests {
    use super::{FindAction::*, *};
    use pdfweave::{Document, Object};

    fn sample() -> Result<(Workspace, Find)> {
        let mut doc = Document::new();
        doc.add_page(300., 200.)?;
        doc.draw_text(0, "ab ab", 20., 90., 12.)?;
        doc.add_page(300., 200.)?;
        let font = Object::parse(b"<< /Subtype /Type1 /BaseFont /ABCDEF+Tiny /Encoding /WinAnsiEncoding /FirstChar 97 /LastChar 98 /Widths [500 500] >>")?;
        doc.set_resource(1, "Font", b"F", font)?;
        doc.set_page_content(1, b"BT /F 12 Tf 20 60 Td (ab) Tj ET")?;
        let mut file = Workspace::new("sample.pdf".into(), doc)?;
        let mut find = Find {
            open: true,
            query: "ab".into(),
            replacement: "ba".into(),
            ..Find::default()
        };
        find.start(&Context::default(), &file)?;
        // Replay the worker's output together, as on a single UI frame.
        let worker = find.scan.take().unwrap();
        let (tx, rx) = mpsc::channel();
        for _ in 0..file.pages {
            tx.send(
                worker
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .unwrap(),
            )
            .unwrap();
        }
        find.scan = Some(rx);
        find.collect(&mut file);
        Ok((file, find))
    }

    #[test]
    fn result_jump_and_export_leave_the_working_document_clean() -> Result<()> {
        let (mut file, mut find) = sample()?;
        find.perform(&Context::default(), &mut file, Jump(2))?;
        assert_eq!(file.page, 1);
        let pack = find.pack(&file)?;
        assert_eq!(pack.page_count()?, 3);
        assert_eq!(pack.page_link_target(0, 1)?, Some(2));
        assert_eq!(pack.annotations(1)?.len(), 2);
        assert!(!file.dirty());
        file.edit_page(crate::pages::PageEdit::RotateRight)?;
        assert!(find.pack(&file).is_err());
        Ok(())
    }

    #[test]
    fn navigate_replace_and_highlight_keep_occurrences_and_history_in_sync() -> Result<()> {
        let (mut file, mut find) = sample()?;
        let ctx = Context::default();
        find.perform(&ctx, &mut file, Previous)?;
        assert_eq!(file.page, 1);
        assert!(find.take_center(1).is_some());
        find.perform(&ctx, &mut file, Next)?;
        find.perform(&ctx, &mut file, Next)?;
        assert_eq!(find.active().unwrap().occurrence, 1);
        find.perform(&ctx, &mut file, Replace)?;
        assert_eq!(file.editor.document().extract_text(0)?, "ab ba");
        assert_eq!(file.page, 1);
        assert_eq!(find.hits.len(), 2);
        find.perform(&ctx, &mut file, HighlightPage)?;
        let saved = Document::from_bytes(&file.editor.document().to_bytes()?)?;
        assert_eq!(saved.annotations(1)?.len(), 1);
        assert!(saved.annotations(0)?.is_empty());
        file.history(false);
        find.collect(&mut file);
        assert!(find.hits.is_empty());
        assert!(file.editor.document().annotations(1)?.is_empty());
        file.history(false);
        assert!(!file.dirty());
        Ok(())
    }

    #[test]
    fn replace_all_is_atomic_even_if_a_later_font_lacks_the_letter() -> Result<()> {
        let (mut file, mut find) = sample()?;
        let ctx = Context::default();
        find.replacement = "x".into();
        assert!(find.perform(&ctx, &mut file, ReplaceAll).is_err());
        assert_eq!(file.editor.document().extract_text(0)?, "ab ab");
        assert!(!file.dirty());
        assert_eq!(find.hits.len(), 3);
        find.replacement = "ba".into();
        find.perform(&ctx, &mut file, ReplaceAll)?;
        assert_eq!(file.editor.document().extract_text(0)?, "ba ba");
        assert_eq!(file.editor.document().extract_text(1)?, "ba");
        assert!(find.hits.is_empty());
        file.history(false);
        assert_eq!(file.editor.document().extract_text(1)?, "ab");
        assert!(!file.dirty());
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub enum FindAction {
    Open,
    Close,
    Search,
    Previous,
    Next,
    Jump(usize),
    Replace,
    ReplaceAll,
    HighlightPage,
}

#[derive(Default)]
pub struct Find {
    pub open: bool,
    focus: bool,
    list: bool,
    query: String,
    replacement: String,
    revision: u64,
    scan: Option<Receiver<Result<Vec<TextMatch>>>>,
    scanned: usize,
    hits: Vec<TextMatch>,
    current: usize,
    center: bool,
    message: String,
}

impl Find {
    fn clear(&mut self) {
        self.scan = None;
        self.scanned = 0;
        self.hits.clear();
        self.current = 0;
        self.center = false;
        self.message.clear();
    }

    // Scan a snapshot off the UI thread. Dropping the receiver cancels the
    // worker at the next page boundary, including on document edits or close.
    fn start(&mut self, ctx: &Context, file: &Workspace) -> Result<()> {
        self.clear();
        if self.query.is_empty() {
            return Ok(());
        }
        let doc = file.editor.document().clone();
        let query = self.query.clone();
        let pages = file.pages;
        let ctx = ctx.clone();
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("find text".into())
            .spawn(move || {
                let mut total = 0;
                for page in 0..pages {
                    let result = doc.find_text(page, &query).and_then(|hits| {
                        total += hits.len();
                        if total > 100_000 {
                            return Err(Error::Limit("too many matches; enter a longer phrase"));
                        }
                        Ok(hits)
                    });
                    let failed = result.is_err();
                    if tx.send(result).is_err() {
                        return;
                    }
                    if failed || page + 1 == pages || page % 16 == 0 {
                        ctx.request_repaint();
                    }
                    if failed {
                        return;
                    }
                }
            })?;
        self.revision = file.revision;
        self.scan = Some(rx);
        Ok(())
    }

    pub fn collect(&mut self, file: &mut Workspace) {
        if self.revision != file.revision {
            self.clear();
            self.revision = file.revision;
        }
        while let Some(rx) = &self.scan {
            match rx.try_recv() {
                Ok(Ok(hits)) => self.hits.extend(hits),
                Err(TryRecvError::Empty) => break,
                other => {
                    self.clear();
                    self.message = match other {
                        Ok(Err(e)) => e.to_string(),
                        _ => "Search stopped".into(),
                    };
                    break;
                }
            }
            self.scanned += 1;
            if self.scanned == file.pages {
                self.scan = None;
                if self.hits.is_empty() {
                    self.message = "No matches".into();
                } else {
                    self.current =
                        self.hits.partition_point(|h| h.page < file.page) % self.hits.len();
                    if !file.pending() {
                        self.reveal(file);
                    }
                }
            }
        }
    }

    fn reveal(&mut self, file: &mut Workspace) {
        file.page = self.hits[self.current].page;
        file.selection = None;
        self.center = true;
    }

    pub fn active(&self) -> Option<&TextMatch> {
        self.hits.get(self.current).filter(|_| self.scan.is_none())
    }

    pub fn pack(&self, file: &Workspace) -> Result<pdfweave::Document> {
        if self.active().is_none() || self.revision != file.revision || file.pending() {
            return Err(Error::Invalid("refresh the search before exporting".into()));
        }
        file.editor
            .document()
            .study_pack_from_matches(&self.query, &self.hits)
    }

    pub fn take_center(&mut self, page: usize) -> Option<Rect> {
        if !std::mem::take(&mut self.center) {
            return None;
        }
        self.active().filter(|m| m.page == page).map(|m| m.bounds)
    }

    pub fn on_page(&self, page: usize) -> &[TextMatch] {
        let start = self.hits.partition_point(|h| h.page < page);
        let end = self.hits.partition_point(|h| h.page <= page);
        &self.hits[start..end]
    }

    pub fn perform(
        &mut self,
        ctx: &Context,
        file: &mut Workspace,
        action: FindAction,
    ) -> Result<()> {
        use FindAction::*;
        if file.pending() {
            return Ok(());
        }
        match action {
            Open => {
                self.open = true;
                self.focus = true;
            }
            Close => {
                self.open = false;
                self.clear();
            }
            Search => self.start(ctx, file)?,
            Jump(index)
                if self.scan.is_none()
                    && index < self.hits.len()
                    && self.revision == file.revision =>
            {
                self.current = index;
                self.reveal(file);
            }
            Next | Previous if self.scan.is_none() => {
                let n = self.hits.len();
                if n == 0 {
                    return self.start(ctx, file);
                }
                self.current = if matches!(action, Previous) {
                    (self.current + n - 1) % n
                } else {
                    (self.current + 1) % n
                };
                self.reveal(file);
            }
            Replace | ReplaceAll | HighlightPage
                if self.active().is_some() && self.revision == file.revision =>
            {
                self.edit(file, action)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn edit(&mut self, file: &mut Workspace, action: FindAction) -> Result<()> {
        let page = file.page;
        let hit = &self.hits[self.current];
        let query = &self.query;
        let new = &self.replacement;
        if matches!(action, FindAction::HighlightPage) {
            if self.on_page(page).is_empty() {
                return Ok(());
            }
            let n = file.editor.edit("Highlight matches", |doc| {
                doc.highlight_text(page, query, Color::YELLOW)
            })?;
            self.message = format!("Highlighted {n} on page {}", page + 1);
        } else if new == query {
            return Ok(());
        } else if matches!(action, FindAction::ReplaceAll) {
            // Only parse pages with hits. Editor discards the staged document
            // if any later occurrence can't be written in its original font.
            file.editor.edit("Replace all", |doc| {
                for group in self.hits.chunk_by(|a, b| a.page == b.page) {
                    let page = group[0].page;
                    let changed = doc.replace_text(page, query, new).map_err(|e| match e {
                        Error::Unsupported(reason) => Error::Unsupported(format!(
                            "Page {}: {reason}. No replacements were applied.",
                            page + 1
                        )),
                        other => other,
                    })?;
                    if changed != group.len() {
                        return Err(Error::Invalid("search results changed".into()));
                    }
                }
                Ok(())
            })?;
            let n = self.hits.len();
            self.clear();
            self.message = format!("Replaced {n} matches");
        } else {
            if hit.page != page {
                return Ok(());
            }
            let refreshed = file.editor.edit("Replace match", |doc| {
                if !doc.replace_text_occurrence(page, query, new, hit.occurrence)? {
                    return Err(Error::Invalid("search result changed".into()));
                }
                doc.find_text(page, query)
            })?;
            let first = self.current - hit.occurrence;
            let old_len = self.on_page(page).len();
            self.current += refreshed.len().saturating_sub(old_len - 1);
            self.hits.splice(first..first + old_len, refreshed);
            if self.hits.is_empty() {
                self.clear();
                self.message = "Replaced the last match".into();
            } else {
                self.current %= self.hits.len();
                self.reveal(file);
                self.message = "Replaced one match".into();
            }
        }
        file.selection = None;
        file.edited();
        self.revision = file.revision;
        Ok(())
    }

    pub fn show(&mut self, ctx: &Context, file: &Workspace, action: &mut Option<Action>) {
        use FindAction::*;
        if !self.open {
            return;
        }
        egui::TopBottomPanel::top("find text").show(ctx, |ui| {
            ui.add_enabled_ui(!file.pending(), |ui| {
                ui.horizontal_wrapped(|ui| {
                    let input = ui.add(
                        TextEdit::singleline(&mut self.query)
                            .desired_width(230.)
                            .hint_text("Find text (case sensitive)"),
                    );
                    if input.changed() {
                        self.clear();
                    }
                    if std::mem::take(&mut self.focus) {
                        input.request_focus();
                    }
                    let enter = input.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                    let ready = self.active().is_some();
                    if enter {
                        input.request_focus();
                        *action = Some(Action::Find(if ui.input(|i| i.modifiers.shift) {
                            Previous
                        } else {
                            Next
                        }));
                    }
                    if ui
                        .add_enabled(
                            !self.query.is_empty() && self.scan.is_none(),
                            Button::new("Search"),
                        )
                        .clicked()
                    {
                        *action = Some(Action::Find(Search));
                    }
                    for (label, op) in [("Previous", Previous), ("Next", Next)] {
                        if ui.add_enabled(ready, Button::new(label)).clicked() {
                            *action = Some(Action::Find(op));
                        }
                    }
                    if self.scan.is_some() {
                        ui.spinner();
                        ui.label(theme::hint(format!(
                            "Scanning {} / {}",
                            self.scanned, file.pages
                        )));
                    } else if let Some(hit) = self.active() {
                        ui.label(format!(
                            "{} of {}  ·  page {}",
                            self.current + 1,
                            self.hits.len(),
                            hit.page + 1
                        ));
                    }
                    if ready && ui.selectable_label(self.list, "Results").clicked() {
                        self.list = !self.list;
                    }
                    if ui.button("Close").clicked() {
                        *action = Some(Action::Find(Close));
                    }
                });
                ui.horizontal_wrapped(|ui| {
                    ui.add(
                        TextEdit::singleline(&mut self.replacement)
                            .desired_width(230.)
                            .hint_text("Replace with (empty deletes)"),
                    );
                    let ready = self.active().is_some();
                    let changed = self.query != self.replacement;
                    let here = self.active().is_some_and(|h| h.page == file.page);
                    for (label, enabled, op) in [
                        ("Replace", here && changed, Replace),
                        ("Replace all", ready && changed, ReplaceAll),
                        (
                            "Highlight on page",
                            ready && !self.on_page(file.page).is_empty(),
                            HighlightPage,
                        ),
                    ] {
                        if ui.add_enabled(enabled, Button::new(label)).clicked() {
                            *action = Some(Action::Find(op));
                        }
                    }
                    if ui
                        .add_enabled(ready, Button::new("Study pack…"))
                        .on_hover_text(
                            "Save matching pages with a linked index and editable highlights",
                        )
                        .clicked()
                    {
                        *action = Some(Action::StudyPack);
                    }
                    if !self.message.is_empty() {
                        ui.label(theme::hint(&self.message));
                    }
                });
                if self.list && self.active().is_some() {
                    egui::ScrollArea::vertical()
                        .id_salt("matches")
                        .max_height(138.)
                        .show_rows(ui, 28., self.hits.len(), |ui, range| {
                            for i in range {
                                let hit = &self.hits[i];
                                let text = format!(
                                    "Page {}   ·   {}     {}",
                                    hit.page + 1,
                                    hit.occurrence + 1,
                                    hit.excerpt
                                );
                                let rich = if i == self.current {
                                    egui::RichText::new(text).strong().color(theme::TEAL)
                                } else {
                                    egui::RichText::new(text)
                                };
                                if ui
                                    .add_sized(
                                        [ui.available_width(), 28.],
                                        egui::Label::new(rich)
                                            .truncate()
                                            .sense(egui::Sense::click()),
                                    )
                                    .clicked()
                                {
                                    *action = Some(Action::Find(Jump(i)));
                                }
                            }
                        });
                }
            });
        });
    }
}
