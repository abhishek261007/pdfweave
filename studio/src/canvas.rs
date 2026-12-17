use crate::{edit::Workspace, theme};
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

    pub fn show(&mut self, ui: &mut Ui, file: &mut Workspace) -> Result<()> {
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
        if let Some(old) = self.last_sheet {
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
    if !file.pending() && (start || response.clicked()) {
        *drag = None;
        let pointer = if start {
            ui.input(|i| i.pointer.press_origin())
        } else {
            response.interact_pointer_pos()
        };
        if let Some(pos) = pointer.filter(|p| map.sheet.contains(*p)) {
            let point = map.page_point(pos);
            file.pick(point)?;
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
    let released = response.drag_stopped_by(PointerButton::Primary);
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
    let painter = ui
        .painter()
        .with_clip_rect(ui.clip_rect().intersect(map.sheet.expand(3.)));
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
