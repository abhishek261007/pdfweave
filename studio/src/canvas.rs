use crate::{
    edit::{Item, Tool, Workspace},
    find::Find,
    theme,
};
use eframe::egui::{
    self, Color32, ColorImage, Context, PointerButton, Pos2, Rect, ScrollArea, Sense, StrokeKind,
    TextureHandle, TextureOptions, Ui, Vec2, pos2, vec2,
};
use pdfweave::{Document, Error, PageViewport, RenderedPage, Result};
use std::sync::mpsc::{self, Receiver, TryRecvError};

pub struct Preview {
    pub page: RenderedPage,
    pub dpi: f64,
    texture: TextureHandle,
}

struct Job {
    key: (usize, u64),
    result: Receiver<Result<(RenderedPage, f64)>>,
}

#[derive(Default)]
pub struct Canvas {
    pub preview: Option<Preview>,
    pub error: Option<String>,
    pub zoom: Option<f32>,
    fit: f32,
    key: Option<(usize, u64)>,
    job: Option<Job>,
    drag: Option<(f64, f64)>,
    last_sheet: Option<Rect>,
}

// The sheet is the actual on-screen texture rectangle after centering and
// scrolling. Only the renderer knows about the PDF's crop, rotation and units.
struct Mapping {
    sheet: Rect,
    view: PageViewport,
}

impl Mapping {
    fn page_point(&self, p: Pos2) -> (f64, f64) {
        let pixel = (p - self.sheet.min) / self.sheet.size();
        self.view.pixel_to_page(
            f64::from(pixel.x) * f64::from(self.view.width),
            f64::from(pixel.y) * f64::from(self.view.height),
        )
    }

    fn outline(&self, bounds: pdfweave::Rect) -> Rect {
        let r = self.view.rect_to_pixels(bounds);
        let scale = self.sheet.size() / vec2(self.view.width as f32, self.view.height as f32);
        Rect::from_min_size(
            self.sheet.min + vec2(r.x as f32, r.y as f32) * scale,
            vec2(r.width as f32, r.height as f32) * scale,
        )
    }

    fn screen_point(&self, x: f64, y: f64) -> Pos2 {
        let (x, y) = self.view.page_to_pixel(x, y);
        self.sheet.min
            + self.sheet.size()
                * vec2(
                    x as f32 / self.view.width as f32,
                    y as f32 / self.view.height as f32,
                )
    }
}

fn render(doc: &Document, page: usize, limit: usize) -> Result<(RenderedPage, f64)> {
    let mut dpi = 192.;
    // Bound the CPU and GPU copies of the page, including large-format PDFs.
    for _ in 0..20 {
        match doc.viewport(page, dpi) {
            Ok(v) if v.width.max(v.height) as usize <= limit => {
                return Ok((doc.render_page(page, dpi)?, dpi));
            }
            Ok(v) => dpi *= limit.saturating_sub(1) as f64 / f64::from(v.width.max(v.height)),
            Err(Error::Limit(_)) => dpi *= 0.5,
            Err(e) => return Err(e),
        }
    }
    Err(Error::Limit("page exceeds the preview size limit"))
}

impl Canvas {
    pub fn factor(&self) -> f32 {
        self.zoom
            .unwrap_or(if self.fit > 0. { self.fit } else { 1. })
    }

    pub fn zoom_by(&mut self, multiplier: f32) {
        self.zoom = Some((self.factor() * multiplier).clamp(0.05, 6.));
    }

    // Keep one render in flight. If the user skips pages, only the most recent
    // request gets rendered next; stale results never reach hit testing/export.
    pub fn prepare(&mut self, ctx: &Context, file: &Workspace) {
        let key = (file.page, file.revision);
        if self.key != Some(key) {
            if self.key.is_none_or(|k| k.0 != file.page) {
                self.last_sheet = None;
            }
            self.key = Some(key);
            self.preview = None;
            self.error = None;
            self.drag = None;
        }
        if let Some(job) = &self.job {
            let result = match job.result.try_recv() {
                Ok(value) => value,
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => Err(Error::Invalid("renderer stopped".into())),
            };
            if job.key == key {
                match result {
                    Ok((page, dpi)) => {
                        let v = page.viewport;
                        let size = [v.width as usize, v.height as usize];
                        let image = ColorImage::from_rgba_unmultiplied(size, &page.rgba);
                        let texture = ctx.load_texture("PDF page", image, TextureOptions::LINEAR);
                        self.preview = Some(Preview { page, dpi, texture });
                    }
                    Err(e) => self.error = Some(e.to_string()),
                }
            }
            self.job = None;
        }
        if self.preview.is_none() && self.error.is_none() {
            let (tx, result) = mpsc::channel();
            let doc = file.editor.document().clone();
            let ctx = ctx.clone();
            let limit = ctx.input(|i| i.max_texture_side.min(4096));
            match std::thread::Builder::new()
                .name("page preview".into())
                .spawn(move || {
                    let _ = tx.send(render(&doc, key.0, limit));
                    ctx.request_repaint();
                }) {
                Ok(_) => self.job = Some(Job { key, result }),
                Err(e) => self.error = Some(e.to_string()),
            }
        }
    }

    pub fn show(&mut self, ui: &mut Ui, file: &mut Workspace, find: &mut Find) -> Result<()> {
        let Some(preview) = &self.preview else {
            ui.vertical_centered(|ui| {
                ui.add_space(ui.available_height() * 0.4);
                if let Some(message) = &self.error {
                    ui.heading("Preview unavailable");
                    ui.colored_label(theme::RED, message);
                } else {
                    ui.spinner();
                    ui.label(theme::hint(format!("Rendering page {}…", file.page + 1)));
                }
            });
            return Ok(());
        };
        let area = ui.available_rect_before_wrap();
        let margin = Vec2::splat(24.);
        let natural = preview.texture.size_vec2() * (96. / preview.dpi as f32);
        let fit = (area.size() - 2. * margin) / natural;
        self.fit = fit.x.min(fit.y).clamp(0.000001, 6.);
        let sheet_size = natural * self.factor();
        let content = area.size().max(sheet_size + 2. * margin);
        let mut scroll = ScrollArea::both()
            .id_salt("document")
            .auto_shrink([false; 2])
            .drag_to_scroll(false);
        if let Some(bounds) = find.take_center(file.page) {
            let map = Mapping {
                sheet: Rect::from_center_size(Pos2::ZERO + content * 0.5, sheet_size),
                view: preview.page.viewport,
            };
            let offset = map.outline(bounds).center().to_vec2() - area.size() * 0.5;
            scroll = scroll.scroll_offset(offset.max(Vec2::ZERO));
        } else if let Some(old) = self.last_sheet {
            if (old.size() - sheet_size).length_sq() > 0.01 {
                // Keep the point under the cursor fixed for pinch/Ctrl+wheel zoom.
                let anchor = ui
                    .input(|i| i.pointer.hover_pos())
                    .filter(|p| area.contains(*p))
                    .unwrap_or(area.center());
                let frac = (anchor - old.min) / old.size();
                let offset = (content - sheet_size) * 0.5 + frac * sheet_size - (anchor - area.min);
                scroll = scroll.scroll_offset(offset.max(Vec2::ZERO));
            }
        } else {
            scroll = scroll.scroll_offset(vec2((content.x - area.width()) / 2., 0.));
        }
        scroll
            .show(ui, |ui| {
                let (space, _) = ui.allocate_exact_size(content, Sense::hover());
                let sheet = Rect::from_center_size(space.center(), sheet_size);
                self.last_sheet = Some(sheet);
                let painter = ui.painter();
                for (spread, alpha) in [(7., 4), (4., 7), (2., 12)] {
                    painter.rect_filled(
                        sheet.translate(vec2(0., 3.)).expand(spread),
                        4.,
                        Color32::from_black_alpha(alpha),
                    );
                }
                painter.rect_filled(sheet, 0., Color32::WHITE);
                painter.image(
                    preview.texture.id(),
                    sheet,
                    Rect::from_min_max(Pos2::ZERO, pos2(1., 1.)),
                    Color32::WHITE,
                );
                let map = Mapping {
                    sheet,
                    view: preview.page.viewport,
                };
                for hit in find.on_page(file.page) {
                    let active = find
                        .active()
                        .is_some_and(|m| m.page == hit.page && m.occurrence == hit.occurrence);
                    let color = if active {
                        Color32::from_rgba_unmultiplied(255, 140, 0, 125)
                    } else {
                        Color32::from_rgba_unmultiplied(255, 220, 0, 85)
                    };
                    for q in &hit.quads {
                        let points = [0, 2, 6, 4].map(|i| map.screen_point(q[i], q[i + 1]));
                        if painter.clip_rect().intersects(Rect::from_points(&points)) {
                            painter.add(egui::Shape::convex_polygon(
                                points.to_vec(),
                                color,
                                egui::Stroke::NONE,
                            ));
                        }
                    }
                }
                interact(ui, file, &map, &mut self.drag)
            })
            .inner
    }
}

fn interact(
    ui: &mut Ui,
    file: &mut Workspace,
    map: &Mapping,
    drag: &mut Option<(f64, f64)>,
) -> Result<()> {
    let response = ui.interact(map.sheet, ui.id().with("sheet"), Sense::click_and_drag());
    let start = response.drag_started_by(PointerButton::Primary);
    let released = response.drag_stopped_by(PointerButton::Primary);
    let painter = ui
        .painter()
        .with_clip_rect(ui.clip_rect().intersect(map.sheet.expand(3.)));
    let tint = Color32::from_rgba_unmultiplied(0, 180, 161, 56);
    if file.tool != Tool::Objects {
        if !file.pending() && response.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Crosshair);
        }
        if !file.pending() && (start || response.clicked()) {
            file.selection = None;
            *drag = ui
                .input(|i| i.pointer.press_origin())
                .filter(|p| start && map.sheet.contains(*p))
                .map(|p| map.page_point(p));
            ui.ctx().request_repaint();
        }
        if let (Some((x, y)), Some(pos)) = (*drag, response.interact_pointer_pos()) {
            let (u, v) = map.page_point(pos.clamp(map.sheet.min, map.sheet.max));
            let bounds = pdfweave::Rect::new(x.min(u), y.min(v), (x - u).abs(), (y - v).abs());
            let outline = map.outline(bounds);
            if released {
                *drag = None;
                if outline.width() >= 1. && outline.height() >= 1. {
                    file.select_box(bounds)?;
                }
                ui.ctx().request_repaint();
            } else if response.dragged() {
                painter.rect_filled(outline, 0., tint);
                painter.rect_stroke(outline, 0., (1., theme::TEAL), StrokeKind::Inside);
            }
        }
        if !response.dragged() {
            *drag = None;
        }
        if let Some(s) = &file.selection {
            if let Item::Fragment { quads, .. } = &s.item {
                for q in quads {
                    let corners = [0, 2, 6, 4].map(|i| map.screen_point(q[i], q[i + 1]));
                    if painter.clip_rect().intersects(Rect::from_points(&corners)) {
                        painter.add(egui::Shape::convex_polygon(
                            corners.to_vec(),
                            tint,
                            egui::Stroke::NONE,
                        ));
                    }
                }
            } else {
                let outline = map.outline(s.bounds);
                painter.rect_filled(outline, 2., tint);
                painter.rect_stroke(outline, 2., (2., theme::TEAL), StrokeKind::Middle);
            }
        }
        return Ok(());
    }
    if !file.pending() && (start || response.clicked()) {
        *drag = None;
        let pointer = if start {
            ui.input(|i| i.pointer.press_origin())
        } else {
            response.interact_pointer_pos()
        };
        if let Some(pos) = pointer.filter(|p| map.sheet.contains(*p)) {
            let point = map.page_point(pos);
            // Dragging an outlined paragraph should keep the entire range,
            // even when the pointer is between two of its lines.
            if !start
                || !file
                    .selection
                    .as_ref()
                    .is_some_and(|s| s.paragraph_selected() && map.outline(s.bounds).contains(pos))
            {
                file.pick(point)?;
            }
            if start && file.selection.as_ref().is_some_and(|s| s.movable()) {
                *drag = Some(point);
            }
            ui.ctx().request_repaint();
        }
    }
    let Some(s) = &mut file.selection else {
        *drag = None;
        return Ok(());
    };
    let mut target = s.bounds;
    if let (Some((x, y)), Some(pos)) = (*drag, response.interact_pointer_pos()) {
        let (end_x, end_y) = map.page_point(pos);
        target.x += end_x - x;
        target.y += end_y - y;
        ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
    } else if !s.changed()
        && s.movable()
        && response
            .hover_pos()
            .is_some_and(|p| map.outline(target).contains(p))
    {
        ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
    }
    let outline = map.outline(target).expand(2.);
    painter.rect_filled(
        outline,
        2.,
        Color32::from_rgba_unmultiplied(0, 180, 161, 24),
    );
    painter.rect_stroke(outline, 2., (4., Color32::WHITE), StrokeKind::Middle);
    painter.rect_stroke(outline, 2., (2., theme::TEAL), StrokeKind::Middle);
    if !response.dragged() && drag.take().is_some() && released && target != s.bounds {
        s.bounds = target;
        if s.paragraph_selected() {
            // Reflow changes the style as well as the position. Let the user
            // review the moved box before applying the paragraph settings.
            ui.ctx().request_repaint();
            return Ok(());
        }
        if let Err(e) = file.apply() {
            if let Some(s) = &mut file.selection {
                s.bounds = s.original;
            }
            return Err(e);
        }
        ui.ctx().request_repaint();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Event, Modifiers, RawInput};

    #[test]
    fn reverse_drag_on_rotated_crop_changes_only_the_second_word() -> Result<()> {
        let mut doc = Document::new();
        doc.add_page(300., 200.)?;
        doc.set_crop_box(0, pdfweave::Rect::new(30., 20., 240., 160.))?;
        doc.rotate_page(0, 90)?;
        doc.draw_text(0, "old old", 60., 110., 20.)?;
        let map = Mapping {
            sheet: Rect::from_min_size(pos2(40., 40.), vec2(240., 360.)),
            view: doc.viewport(0, 144.)?,
        };
        let mut file = Workspace::new("words.pdf".into(), doc)?;
        file.tool = Tool::SelectText;
        let ctx = Context::default();
        let mut drag = None;
        let pointer = |pos, pressed| Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        // At 1.5 logical pixels per point, enclose x=92..120 and y=104..127.
        let (start, end) = (pos2(200.5, 175.), pos2(166., 133.));
        for events in [
            vec![],
            vec![Event::PointerMoved(start), pointer(start, true)],
            vec![Event::PointerMoved(end)],
            vec![pointer(end, false)],
        ] {
            let input = RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(640., 480.))),
                events,
                ..Default::default()
            };
            let _ = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    interact(ui, &mut file, &map, &mut drag).unwrap();
                });
            });
        }
        assert!(!file.dirty());
        let Item::Fragment {
            value,
            quads,
            replaceable,
            ..
        } = &mut file.selection.as_mut().unwrap().item
        else {
            panic!("expected a text fragment")
        };
        assert!(*replaceable && quads.len() == 3);
        assert_eq!(value, "old");
        *value = "new".into();
        file.apply()?;
        let saved = Document::from_bytes(&file.editor.document().to_bytes()?)?;
        assert_eq!(saved.extract_text(0)?, "old new");
        assert!(saved.images(0)?.is_empty());
        file.history(false);
        assert!(!file.dirty());
        assert_eq!(file.editor.document().extract_text(0)?, "old old");
        Ok(())
    }
}
