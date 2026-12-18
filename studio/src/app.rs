use crate::{
    canvas::Canvas,
    edit::{Item, Tool, Workspace},
    find::{Find, FindAction},
    inspector,
    theme::{self, hint},
};
use eframe::egui::{
    self, Align, Button, Color32, Context, Frame, Key, Label, Layout, Margin, Modifiers, RichText,
    Stroke, TopBottomPanel, ViewportCommand, vec2,
};
use pdfweave::{Document, Error, Result};
use rfd::FileDialog;
use std::path::PathBuf;

pub struct Studio {
    file: Option<Workspace>,
    canvas: Canvas,
    find: Find,
    logo: egui::TextureHandle,
    dialog: Option<Dialog>,
    closing: bool,
    title: String,
    status: String,
}

enum Leave {
    Open(PathBuf),
    Exit,
}

enum Dialog {
    Confirm(Leave),
    Error(String),
    Warnings,
}

pub enum Action {
    Open,
    Save,
    Export,
    Warnings,
    Page(usize),
    PageEdit(crate::pages::PageEdit),
    AppendPdf,
    SavePage,
    StudyPack,
    Find(FindAction),
    Undo,
    Redo,
    Apply,
    ApplyHelvetica,
    ApplyTrueType,
    EditFullRun,
    Reset,
    Clear,
    Delete,
    Paragraph,
    Highlight,
    ChooseImage,
}

impl Studio {
    pub fn new(ctx: &Context, input: Option<PathBuf>) -> Self {
        theme::configure(ctx);
        let icon = egui::ColorImage::from_rgba_unmultiplied([32, 32], &theme::icon().rgba);
        let mut app = Self {
            file: None,
            canvas: Canvas::default(),
            find: Find::default(),
            logo: ctx.load_texture("Studio", icon, egui::TextureOptions::LINEAR),
            dialog: None,
            closing: false,
            title: String::new(),
            status: String::new(),
        };
        if let Some(path) = input {
            app.leave(ctx, Leave::Open(path));
        }
        app
    }

    fn request_leave(&mut self, ctx: &Context, next: Leave) {
        if self.file.as_ref().is_some_and(Workspace::dirty) {
            self.dialog = Some(Dialog::Confirm(next));
        } else {
            self.leave(ctx, next);
        }
    }

    fn leave(&mut self, ctx: &Context, next: Leave) {
        match next {
            Leave::Exit => {
                self.closing = true;
                ctx.send_viewport_cmd(ViewportCommand::Close);
            }
            Leave::Open(path) => {
                // Keep the active document and its history until the new one opens.
                match Document::load(&path).and_then(|doc| Workspace::new(path.clone(), doc)) {
                    Ok(file) => {
                        self.file = Some(file);
                        self.canvas = Canvas::default();
                        self.find = Find::default();
                        self.status.clear();
                    }
                    Err(e) => {
                        self.dialog = Some(Dialog::Error(format!(
                            "Could not open {}\n\n{e}",
                            path.display()
                        )))
                    }
                }
            }
        }
        ctx.request_repaint();
    }

    fn save_as(&mut self, frame: &eframe::Frame) -> Result<bool> {
        let Some(file) = &mut self.file else {
            return Ok(false);
        };
        let Some(path) = destination(frame, file, "Save PDF as", "-edited", "pdf")? else {
            return Ok(false);
        };
        file.save(path)?;
        self.status = format!("Saved {}", file.path.display());
        Ok(true)
    }

    fn dispatch(&mut self, ctx: &Context, frame: &eframe::Frame, action: Action) -> Result<()> {
        if matches!(action, Action::Open) {
            if let Some(path) = FileDialog::new()
                .set_parent(frame)
                .set_title("Open PDF")
                .add_filter("PDF document", &["pdf"])
                .pick_file()
            {
                self.request_leave(ctx, Leave::Open(path));
            }
            return Ok(());
        }
        let Some(file) = &mut self.file else {
            return Ok(());
        };
        if file.pending()
            && !matches!(
                action,
                Action::Apply
                    | Action::ApplyHelvetica
                    | Action::ApplyTrueType
                    | Action::EditFullRun
                    | Action::Reset
                    | Action::Save
                    | Action::Warnings
                    | Action::ChooseImage
            )
        {
            return Ok(());
        }
        self.status.clear();
        match action {
            Action::Save => {
                self.save_as(frame)?;
            }
            Action::Export => {
                let suffix = format!("-page-{}", file.page + 1);
                if let Some(preview) = &self.canvas.preview
                    && let Some(path) =
                        destination(frame, file, "Export page preview", &suffix, "png")?
                {
                    preview.page.save_png(&path)?;
                    self.status = format!("Exported {}", path.display());
                }
            }
            Action::Warnings => self.dialog = Some(Dialog::Warnings),
            Action::Page(page) if page < file.pages => {
                file.page = page;
                file.selection = None;
            }
            Action::PageEdit(op) => file.edit_page(op)?,
            Action::StudyPack => {
                if let Some(path) = destination(frame, file, "Save study pack", "-study", "pdf")? {
                    self.find.pack(file)?.save(&path)?;
                    self.status = format!("Saved study pack to {}", path.display());
                }
            }
            Action::AppendPdf => {
                if let Some(path) = FileDialog::new()
                    .set_parent(frame)
                    .set_title("Append PDF")
                    .add_filter("PDF document", &["pdf"])
                    .pick_file()
                {
                    file.append_pdf(&Document::load(path)?)?;
                    self.status = format!("Appended {} pages", file.pages - file.page);
                }
            }
            Action::SavePage => {
                let suffix = format!("-page-{}", file.page + 1);
                if let Some(path) =
                    destination(frame, file, "Save current page as PDF", &suffix, "pdf")?
                {
                    file.editor
                        .document()
                        .extract_pages(&[file.page])?
                        .save(&path)?;
                    self.status = format!("Exported {}", path.display());
                }
            }
            Action::Find(op) => self.find.perform(ctx, file, op)?,
            Action::Undo | Action::Redo => file.history(matches!(action, Action::Redo)),
            Action::Apply => file.apply()?,
            Action::EditFullRun => file.edit_full_run()?,
            Action::ApplyHelvetica => file.apply_with_font(None)?,
            Action::ApplyTrueType => {
                if let Some(path) = FileDialog::new()
                    .set_parent(frame)
                    .set_title("Choose a TrueType font to embed for this text")
                    .add_filter("TrueType font", &["ttf"])
                    .pick_file()
                {
                    if std::fs::metadata(&path)?.len() > 32 << 20 {
                        return Err(Error::Limit("font file exceeds 32 MiB"));
                    }
                    file.apply_with_font(Some(&std::fs::read(path)?))?;
                }
            }
            Action::Reset => file.reset()?,
            Action::Clear => file.selection = None,
            Action::Delete => file.commit(true)?,
            Action::Paragraph => file.paragraph()?,
            Action::Highlight => file.highlight()?,
            Action::ChooseImage => {
                if let Some(Item::Image { replacement, .. }) =
                    file.selection.as_mut().map(|s| &mut s.item)
                    && let Some(path) = FileDialog::new()
                        .set_parent(frame)
                        .set_title("Replace image on this page")
                        .add_filter("PNG or JPEG", &["png", "jpg", "jpeg"])
                        .pick_file()
                {
                    *replacement = Some(path);
                }
            }
            _ => (),
        }
        Ok(())
    }

    fn toolbar(&self, ctx: &Context, action: &mut Option<Action>) {
        TopBottomPanel::top("brand")
            .exact_height(60.)
            .show_separator_line(false)
            .frame(
                Frame::new()
                    .fill(theme::NAVY)
                    .inner_margin(Margin::symmetric(18, 0)),
            )
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    ui.image((self.logo.id(), vec2(34., 34.)));
                    ui.label(
                        RichText::new("PDFWeave")
                            .color(Color32::WHITE)
                            .strong()
                            .size(20.),
                    );
                    ui.label(RichText::new("Studio").size(19.).color(theme::MINT));
                    ui.add_space(14.);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let secondary = |label: &str| {
                            Button::new(RichText::new(label).color(Color32::WHITE))
                                .fill(theme::INK)
                                .stroke(Stroke::new(1_f32, theme::MUTED))
                                .min_size(vec2(86., 34.))
                        };
                        if let Some(file) = &self.file {
                            if ui
                                .add(theme::primary("Save As…"))
                                .on_hover_text("Save the editable PDF   Ctrl+S")
                                .clicked()
                            {
                                *action = Some(Action::Save);
                            }
                            if ui
                                .add_enabled(
                                    self.canvas.preview.is_some() && !file.pending(),
                                    secondary("Export PNG…"),
                                )
                                .on_hover_text(
                                    "Export the current page preview without selection outlines",
                                )
                                .clicked()
                            {
                                *action = Some(Action::Export);
                            }
                        }
                        if ui
                            .add(secondary("Open PDF…"))
                            .on_hover_text("Ctrl+O")
                            .clicked()
                        {
                            *action = Some(Action::Open);
                        }
                        if let Some(file) = &self.file {
                            ui.add_space(14.);
                            if file.dirty() {
                                ui.label(RichText::new("Unsaved").size(12.).color(theme::MINT));
                            }
                            let filename =
                                file.path.file_name().unwrap_or_default().to_string_lossy();
                            ui.add(
                                Label::new(RichText::new(filename).color(theme::LINE)).truncate(),
                            )
                            .on_hover_text(file.path.display().to_string());
                        }
                    });
                });
            });
    }

    fn welcome(&self, ui: &mut egui::Ui, action: &mut Option<Action>) {
        ui.vertical_centered(|ui| {
            ui.add_space(((ui.available_height() - 274.) * 0.44).max(8.));
            Frame::new()
                .fill(Color32::WHITE)
                .corner_radius(14)
                .stroke(Stroke::new(1_f32, theme::LINE))
                .inner_margin(32)
                .show(ui, |ui| {
                    ui.set_width(380.);
                    ui.image((self.logo.id(), vec2(52., 52.)));
                    ui.add_space(8.);
                    ui.label(
                        RichText::new("Open a PDF to start editing")
                            .size(23.)
                            .strong(),
                    );
                    ui.label(hint("Drop a file here or choose one from your computer."));
                    ui.add_space(16.);
                    if ui
                        .add(theme::primary("Open PDF…").min_size(vec2(158., 38.)))
                        .clicked()
                    {
                        *action = Some(Action::Open);
                    }
                });
        });
    }

    fn controls(&mut self, ctx: &Context, action: &mut Option<Action>) {
        let Some(file) = &self.file else { return };
        let ready = !file.pending();
        TopBottomPanel::top("controls")
            .exact_height(48.)
            .frame(
                Frame::new()
                    .fill(Color32::WHITE)
                    .inner_margin(Margin::symmetric(18, 0)),
            )
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    for (name, label, command) in [
                        ("Undo", file.editor.undo_label(), Action::Undo),
                        ("Redo", file.editor.redo_label(), Action::Redo),
                    ] {
                        if ui
                            .add_enabled(ready && label.is_some(), Button::new(name))
                            .on_hover_text(format!("{name} {}", label.unwrap_or_default()))
                            .clicked()
                        {
                            *action = Some(command);
                        }
                    }
                    ui.add_space(8.);
                    ui.separator();
                    ui.add_space(8.);
                    if ui
                        .add_enabled(ready && file.page > 0, Button::new("Prev"))
                        .on_hover_text("Previous page   PgUp")
                        .clicked()
                    {
                        *action = Some(Action::Page(file.page.saturating_sub(1)));
                    }
                    let mut page = file.page + 1;
                    let jump = egui::DragValue::new(&mut page)
                        .range(1..=file.pages)
                        .update_while_editing(false);
                    if ui
                        .add_enabled(ready, jump)
                        .on_hover_text("Click to enter a page number")
                        .changed()
                    {
                        *action = Some(Action::Page(page - 1));
                    }
                    ui.label(hint(format!("of {}", file.pages)));
                    if ui
                        .add_enabled(ready && page < file.pages, Button::new("Next"))
                        .on_hover_text("Next page   PgDn")
                        .clicked()
                    {
                        *action = Some(Action::Page(file.page + 1));
                    }
                    if ui
                        .add_enabled(ready, Button::new("Find…"))
                        .on_hover_text("Find and replace   Ctrl+F")
                        .clicked()
                    {
                        *action = Some(Action::Find(FindAction::Open));
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui
                            .selectable_label(self.canvas.zoom.is_none(), "Fit page")
                            .on_hover_text("Ctrl+0")
                            .clicked()
                        {
                            self.canvas.zoom = None;
                        }
                        if ui.button("+").clicked() {
                            self.canvas.zoom_by(1.25);
                        }
                        let label = format!("{:.0}%", self.canvas.factor() * 100.);
                        if ui
                            .add(Button::new(label).frame(false).min_size(vec2(58., 28.)))
                            .on_hover_text("Actual size")
                            .clicked()
                        {
                            self.canvas.zoom = Some(1.);
                        }
                        if ui.button("−").clicked() {
                            self.canvas.zoom_by(0.8);
                        }
                    });
                });
            });
    }

    fn footer(&self, ctx: &Context, action: &mut Option<Action>) {
        let Some(file) = &self.file else { return };
        TopBottomPanel::bottom("status")
            .exact_height(36.)
            .frame(
                Frame::new()
                    .fill(Color32::WHITE)
                    .inner_margin(Margin::symmetric(18, 0)),
            )
            .show(ctx, |ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if let Some(preview) = &self.canvas.preview {
                        let v = preview.page.viewport;
                        ui.label(hint(format!(
                            "{} × {} px   /   {:.0} dpi",
                            v.width, v.height, preview.dpi
                        )));
                        let n = preview.page.warnings.len();
                        if n > 0 {
                            let label =
                                format!("{n} preview warning{}…", if n == 1 { "" } else { "s" });
                            let button = Button::new(RichText::new(label).color(theme::AMBER))
                                .fill(Color32::from_rgb(255, 244, 218))
                                .stroke(Stroke::NONE);
                            if ui.add(button).clicked() {
                                *action = Some(Action::Warnings);
                            }
                        }
                    }
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        let status = if file.pending() {
                            "Inspector changes pending   /   Ctrl+Enter to apply"
                        } else if !self.status.is_empty() {
                            &self.status
                        } else {
                            match file.tool {
                                Tool::Objects => {
                                    "Click to inspect   /   Drag to move   /   Esc to deselect"
                                }
                                Tool::SelectText => "Drag a box around words   /   Esc to deselect",
                                Tool::AddText => "Drag a new text box   /   Type in the inspector",
                            }
                        };
                        ui.add(Label::new(hint(status)).truncate());
                    });
                });
            });
    }

    fn shortcuts(&mut self, ctx: &Context) -> Option<Action> {
        let typing = ctx.wants_keyboard_input();
        let cmd = Modifiers::COMMAND;
        ctx.input_mut(|i| {
            if i.consume_key(cmd, Key::O) {
                return Some(Action::Open);
            }
            if i.consume_key(cmd, Key::S) {
                return Some(Action::Save);
            }
            let file = self.file.as_ref()?;
            if !file.pending() {
                if i.consume_key(cmd, Key::F) || i.consume_key(cmd, Key::H) {
                    return Some(Action::Find(FindAction::Open));
                }
                if self.find.open {
                    if i.consume_key(Modifiers::NONE, Key::Escape) {
                        return Some(Action::Find(FindAction::Close));
                    }
                    if i.consume_key(Modifiers::SHIFT, Key::F3) {
                        return Some(Action::Find(FindAction::Previous));
                    }
                    if i.consume_key(Modifiers::NONE, Key::F3) {
                        return Some(Action::Find(FindAction::Next));
                    }
                }
            }
            if i.consume_key(cmd, Key::Enter) {
                return Some(Action::Apply);
            }
            if i.consume_key(cmd, Key::Equals) || i.consume_key(cmd, Key::Plus) {
                self.canvas.zoom_by(1.25);
            } else if i.consume_key(cmd, Key::Minus) {
                self.canvas.zoom_by(0.8);
            } else if i.consume_key(cmd, Key::Num0) {
                self.canvas.zoom = None;
            } else if i.zoom_delta() != 1. {
                self.canvas.zoom_by(i.zoom_delta());
            }
            if typing || file.pending() {
                return None;
            }
            if i.consume_key(cmd, Key::Home) {
                return Some(Action::Page(0));
            }
            if i.consume_key(cmd, Key::End) {
                return Some(Action::Page(file.pages - 1));
            }
            if i.consume_key(cmd | Modifiers::SHIFT, Key::Z) || i.consume_key(cmd, Key::Y) {
                return Some(Action::Redo);
            }
            if i.consume_key(cmd, Key::Z) {
                return Some(Action::Undo);
            }
            if i.consume_key(Modifiers::NONE, Key::Delete) {
                return Some(Action::Delete);
            }
            if i.consume_key(Modifiers::NONE, Key::Escape) {
                return Some(Action::Clear);
            }
            if i.consume_key(Modifiers::NONE, Key::PageDown) {
                return Some(Action::Page(file.page + 1));
            }
            if file.page > 0 && i.consume_key(Modifiers::NONE, Key::PageUp) {
                return Some(Action::Page(file.page - 1));
            }
            None
        })
    }

    fn modal(&mut self, ctx: &Context, frame: &eframe::Frame) {
        let Some(dialog) = self.dialog.take() else {
            return;
        };
        let mut cancel = false;
        let mut discard = false;
        let mut save = false;
        let response = egui::Modal::new("studio-dialog".into())
            .frame(Frame::window(&ctx.style()).inner_margin(24).corner_radius(12))
            .show(ctx, |ui| {
                ui.set_width(400.);
                match &dialog {
                    Dialog::Confirm(_) => {
                        ui.heading("Save your changes?");
                        ui.label("Your PDF has unsaved changes. Save As will also apply pending inspector edits.");
                        ui.add_space(12.);
                        ui.horizontal(|ui| {
                            save = ui.add(theme::primary("Save As…")).clicked();
                            discard = ui.button(RichText::new("Discard").color(theme::RED)).clicked();
                            cancel = ui.button("Cancel").clicked();
                        });
                    }
                    Dialog::Error(message) => {
                        ui.heading("Couldn’t complete the action");
                        egui::ScrollArea::vertical().max_height(240.).show(ui, |ui| { ui.label(message); });
                        cancel = ui.button("OK").clicked();
                    }
                    Dialog::Warnings => {
                        ui.heading("Preview warnings");
                        ui.label(hint("The preview and exported PNG may differ from the PDF."));
                        egui::ScrollArea::vertical().max_height(260.).show(ui, |ui| {
                            if let Some(p) = &self.canvas.preview {
                                for warning in &p.page.warnings {
                                    ui.separator();
                                    ui.label(warning);
                                }
                            }
                        });
                        cancel = ui.button("Close").clicked();
                    }
                }
            });
        if cancel || response.should_close() {
            return;
        }
        if (discard || save)
            && let Dialog::Confirm(next) = dialog
        {
            match if save { self.save_as(frame) } else { Ok(true) } {
                Ok(true) => self.leave(ctx, next),
                Ok(false) => (),
                Err(e) => self.dialog = Some(Dialog::Error(e.to_string())),
            }
        } else {
            self.dialog = Some(dialog);
        }
    }
}

impl eframe::App for Studio {
    fn update(&mut self, ctx: &Context, frame: &mut eframe::Frame) {
        if ctx.input(|i| i.viewport().close_requested())
            && !self.closing
            && self.file.as_ref().is_some_and(Workspace::dirty)
        {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            self.request_leave(ctx, Leave::Exit);
        }
        if self.dialog.is_none()
            && let Some(path) =
                ctx.input(|i| i.raw.dropped_files.iter().find_map(|f| f.path.clone()))
        {
            self.request_leave(ctx, Leave::Open(path));
        }
        if let Some(file) = &mut self.file {
            self.find.collect(file);
            self.canvas.prepare(ctx, file);
            let title = format!(
                "{}{} — PDFWeave Studio",
                if file.dirty() { "* " } else { "" },
                file.path.file_name().unwrap_or_default().to_string_lossy()
            );
            if self.title != title {
                ctx.send_viewport_cmd(ViewportCommand::Title(title.clone()));
                self.title = title;
            }
        }
        let mut action = if self.dialog.is_none() {
            self.shortcuts(ctx)
        } else {
            None
        };
        self.toolbar(ctx, &mut action);
        self.controls(ctx, &mut action);
        if let Some(file) = &self.file {
            self.find.show(ctx, file, &mut action);
        }
        self.footer(ctx, &mut action);
        if let Some(file) = &mut self.file {
            inspector::show(ctx, file, &mut action);
        }
        egui::CentralPanel::default()
            .frame(Frame::new().fill(theme::CANVAS))
            .show(ctx, |ui| {
                if let Some(file) = &mut self.file {
                    if let Err(e) = self.canvas.show(ui, file, &mut self.find) {
                        self.dialog = Some(Dialog::Error(e.to_string()));
                    }
                } else {
                    self.welcome(ui, &mut action);
                }
            });
        if self.dialog.is_none()
            && let Some(action) = action
        {
            if let Err(e) = self.dispatch(ctx, frame, action) {
                self.dialog = Some(Dialog::Error(e.to_string()));
            }
            ctx.request_repaint();
        }
        self.modal(ctx, frame);
        if ctx.input(|i| !i.raw.hovered_files.is_empty()) && self.dialog.is_none() {
            let overlay = ctx.layer_painter(egui::LayerId::new(
                egui::Order::Foreground,
                "file-drop".into(),
            ));
            overlay.rect_filled(ctx.screen_rect(), 0., Color32::from_black_alpha(165));
            overlay.text(
                ctx.screen_rect().center(),
                egui::Align2::CENTER_CENTER,
                "Drop PDF to open",
                egui::FontId::proportional(26.),
                Color32::WHITE,
            );
        }
    }
}

fn destination(
    frame: &eframe::Frame,
    file: &Workspace,
    title: &str,
    suffix: &str,
    ext: &str,
) -> Result<Option<PathBuf>> {
    let stem = file.path.file_stem().unwrap_or_default().to_string_lossy();
    let mut dialog = FileDialog::new()
        .set_parent(frame)
        .set_title(title)
        .add_filter(ext.to_ascii_uppercase(), &[ext])
        .set_file_name(format!("{stem}{suffix}.{ext}"));
    if let Some(dir) = file.path.parent() {
        dialog = dialog.set_directory(dir);
    }
    let Some(mut path) = dialog.save_file() else {
        return Ok(None);
    };
    if path.extension().is_none() {
        path.set_extension(ext);
        if path.exists() {
            return Err(Error::Invalid(format!(
                "{} already exists. Select the full filename to replace it.",
                path.display()
            )));
        }
    }
    if !path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case(ext))
    {
        return Err(Error::Invalid(format!(
            "choose a filename ending in .{ext}"
        )));
    }
    Ok(Some(path))
}
