//! Page preview interpreter. All drawing is in device space after applying
//! the page viewport and the PDF graphics state's CTM, in that order.
mod fonts;
mod images;
mod ink;
mod paint;

use crate::{
    Color, Dict, Document, Error, GlyphRun, Object, Operation, PageViewport, Result, Stream,
    forms::{appearance_matrix, coordinates, entry},
    parse_content,
    text::glyph_runs_for,
    viewport::Matrix,
};
use fonts::FontStore;
use paint::{CurrentPath, State, polygon};
use std::path::Path;
use tiny_skia::{BlendMode, FillRule, FilterQuality, PathBuilder, Pixmap, PixmapPaint};

/// Preview resolution and visibility of annotation and widget appearances.
#[derive(Clone, Copy, Debug)]
pub struct RenderOptions {
    pub dpi: f64,
    pub annotations: bool,
}

impl Default for RenderOptions {
    fn default() -> Self {
        Self {
            dpi: 144.,
            annotations: true,
        }
    }
}

/// Opaque RGBA pixels in row-major order, starting at the upper left.
#[derive(Debug)]
pub struct RenderedPage {
    pub viewport: PageViewport,
    pub rgba: Vec<u8>,
    /// Substituted fonts, skipped content and other preview approximations.
    pub warnings: Vec<String>,
}

impl RenderedPage {
    pub fn png_bytes(&self) -> Result<Vec<u8>> {
        let (w, h) = (self.viewport.width, self.viewport.height);
        if u64::from(w) * u64::from(h) > 24_000_000
            || self.rgba.len() != w as usize * h as usize * 4
        {
            return Err(Error::Invalid("incorrect preview pixel buffer size".into()));
        }
        crate::images::encode_png((w, h), png::ColorType::Rgba, &self.rgba)
    }

    pub fn save_png(&self, path: impl AsRef<Path>) -> Result<()> {
        Ok(std::fs::write(path, self.png_bytes()?)?)
    }
}

impl Document {
    /// Render a page, including visible annotation and form field appearances.
    /// Inspect [`RenderedPage::warnings`] for omissions and approximations.
    pub fn render_page(&self, page: usize, dpi: f64) -> Result<RenderedPage> {
        self.render_page_with_options(
            page,
            RenderOptions {
                dpi,
                annotations: true,
            },
        )
    }

    /// Render the visible crop, enforcing per-page pixel and interpreter limits.
    pub fn render_page_with_options(
        &self,
        page: usize,
        options: RenderOptions,
    ) -> Result<RenderedPage> {
        let viewport = self.viewport(page, options.dpi)?;
        let res = self.page_resources(page)?;
        let mut canvas =
            Pixmap::new(viewport.width, viewport.height).ok_or(Error::Limit("preview size"))?;
        canvas.fill(tiny_skia::Color::WHITE);
        let mut renderer = Renderer {
            doc: self,
            canvas,
            warnings: Vec::new(),
            forms: Vec::new(),
            ops_left: 2_000_000,
            form_bytes_left: 64 * 1024 * 1024,
            image_pixels_left: 128_000_000,
            layer_pixels: 0,
        };
        renderer.content(
            &res,
            &self.operations(page)?,
            State::new(viewport.transform),
        )?;
        if options.annotations {
            for item in self.annotation_entries(page)? {
                if let Err(e) = renderer.annotation(item, &res, viewport.transform) {
                    renderer.omission("Annotation", e)?;
                }
            }
        }
        Ok(RenderedPage {
            viewport,
            rgba: renderer.canvas.take(),
            warnings: renderer.warnings,
        })
    }
}

fn resource<'a>(doc: &'a Document, res: &'a Dict, group: &str, name: &[u8]) -> Result<&'a Object> {
    let item = entry(doc, res, group)?
        .and_then(Object::as_dict)
        .and_then(|d| d.get(name))
        .ok_or_else(|| {
            Error::Invalid(format!(
                "missing /{group} resource /{}",
                String::from_utf8_lossy(name)
            ))
        })?;
    doc.resolve(item)
}

fn numbers<const N: usize>(args: &[Object]) -> Result<[f64; N]> {
    if args.len() != N {
        return Err(Error::Invalid(format!("expected {N} drawing operands")));
    }
    let mut out = [0.; N];
    for (n, arg) in out.iter_mut().zip(args) {
        *n = arg
            .as_f64()
            .filter(|v| v.is_finite())
            .ok_or_else(|| Error::Invalid("expected a drawing coordinate".into()))?;
    }
    Ok(out)
}

struct Renderer<'a> {
    doc: &'a Document,
    canvas: Pixmap,
    warnings: Vec<String>,
    forms: Vec<&'a Stream>,
    ops_left: usize,
    form_bytes_left: usize,
    image_pixels_left: usize,
    layer_pixels: usize,
}

impl<'a> Renderer<'a> {
    fn warn(&mut self, message: &str) {
        if self.warnings.len() < 64 && !self.warnings.iter().any(|s| s == message) {
            self.warnings.push(message.chars().take(512).collect());
        }
    }

    fn omission(&mut self, item: &str, err: Error) -> Result<()> {
        if matches!(err, Error::Limit(_)) {
            return Err(err);
        }
        self.warn(&format!("{item} omitted: {err}"));
        Ok(())
    }

    fn content(&mut self, res: &'a Dict, ops: &[Operation], mut state: State) -> Result<()> {
        self.ops_left = self
            .ops_left
            .checked_sub(ops.len())
            .ok_or(Error::Limit("expanded preview instructions"))?;
        // Glyph geometry already incorporates every cm in *this* stream. Only
        // the incoming page/form transform needs to be applied to those paths.
        let base = state.ctm;
        let runs = match glyph_runs_for(self.doc, res, ops) {
            Ok(v) => v,
            Err(e) => {
                self.omission("Text", e)?;
                Vec::new()
            }
        };
        let mut runs = runs.into_iter().peekable();
        let mut fonts = FontStore::default();
        let mut text_clip: Option<PathBuilder> = None;
        let mut stack = Vec::new();
        let mut path = CurrentPath::default();
        for (index, op) in ops.iter().enumerate() {
            match op.operator.as_str() {
                "q" => {
                    if stack.len() >= 4096 {
                        return Err(Error::Limit("preview graphics state stack"));
                    }
                    stack.push(state.clone());
                }
                "Q" => match stack.pop() {
                    Some(saved) => state = saved,
                    None => self.warn("Unmatched Q in content stream"),
                },
                "cm" => state.ctm = state.ctm.concat(Matrix(numbers(&op.operands)?)),
                "Tj" | "TJ" | "'" | "\"" => {
                    if let Some(run) = runs.next_if(|g| g.run.operation_index == index) {
                        self.text(&state, base, res, &run, &mut fonts, &mut text_clip)?;
                    }
                }
                "ET" => {
                    if let Some(clip) = text_clip.take() {
                        state.intersect(&self.canvas, clip.finish().as_ref(), FillRule::Winding)?;
                    }
                }
                "Do" => {
                    let [Object::Name(name)] = op.operands.as_slice() else {
                        return Err(Error::Invalid("expected XObject name".into()));
                    };
                    if let Err(e) = self.xobject(res, name, &state) {
                        self.omission("XObject", e)?;
                    }
                }
                "BI" => {
                    let raw = op
                        .inline_image
                        .as_deref()
                        .ok_or_else(|| Error::Invalid("missing inline image".into()))?;
                    match images::inline(self.doc, res, raw, state.fill) {
                        Ok(pixmap) => self.image(&state, &pixmap, false)?,
                        Err(e) => self.omission("Inline image", e)?,
                    }
                }
                "sh" => self.warn("Shading omitted"),
                "BDC" if op.operands.first().is_some_and(|v| v.is_name("OC")) => {
                    self.warn("Optional content shown without layer filtering")
                }
                "BT" | "Tf" | "Tr" | "Tc" | "Tw" | "Tz" | "TL" | "Ts" | "Tm" | "Td" | "TD"
                | "T*" | "BMC" | "BDC" | "EMC" | "MP" | "DP" | "BX" | "EX" | "ri" | "i" => {}
                key => {
                    if !path.instruction(op, &mut state, &mut self.canvas)?
                        && !self.graphics_state(&mut state, res, op)?
                    {
                        self.warn(&format!("Unknown drawing operator: {key}"));
                    }
                }
            }
        }
        for warning in fonts.substitutions() {
            self.warn(&warning);
        }
        if !stack.is_empty() {
            self.warn("Unmatched q in content stream");
        }
        Ok(())
    }

    fn text(
        &mut self,
        state: &State,
        base: Matrix,
        res: &Dict,
        run: &GlyphRun,
        fonts: &mut FontStore,
        clip: &mut Option<PathBuilder>,
    ) -> Result<()> {
        let mode = run.run.render_mode;
        if mode == 3 {
            return Ok(());
        }
        let fill = matches!(mode, 0 | 2 | 4 | 6).then_some(FillRule::Winding);
        let stroke = matches!(mode, 1 | 2 | 5 | 6);
        let clipping = matches!(mode, 4..=7);
        if clipping {
            clip.get_or_insert_default();
        }
        for glyph in &run.glyphs {
            let path = match fonts.outline(self.doc, res, &run.run.font, &glyph.code, &glyph.text) {
                Ok(Some(path)) => path,
                Ok(None) => continue,
                Err(e) => {
                    self.omission("Glyph", e)?;
                    continue;
                }
            };
            let matrix = base.concat(Matrix(glyph.matrix));
            if matrix.inverse().is_none() {
                continue;
            }
            let Some(shape) = path.as_ref().clone().transform(matrix.skia()?) else {
                continue;
            };
            if clipping && let Some(builder) = clip.as_mut() {
                if builder.len() + shape.len() > 1_000_000 {
                    return Err(Error::Limit("preview text clip path"));
                }
                builder.push_path(&shape);
            }
            state.draw(&mut self.canvas, &shape, fill, stroke);
        }
        Ok(())
    }

    fn xobject(&mut self, res: &'a Dict, name: &[u8], state: &State) -> Result<()> {
        let stream = resource(self.doc, res, "XObject", name)?
            .as_stream()
            .ok_or_else(|| Error::Invalid("XObject is not a stream".into()))?;
        let dict = &stream.dict;
        match entry(self.doc, dict, "Subtype")?.and_then(Object::as_name) {
            Some(b"Form") => self.form(res, stream, state.clone()),
            Some(b"Image") => {
                let interpolate = matches!(
                    entry(self.doc, dict, "Interpolate")?,
                    Some(Object::Bool(true))
                );
                let pixmap = images::decode(self.doc, res, stream, state.fill)?;
                self.image(state, &pixmap, interpolate)
            }
            _ => Err(Error::Unsupported("unknown XObject subtype".into())),
        }
    }

    fn image(&mut self, state: &State, image: &Pixmap, interpolate: bool) -> Result<()> {
        let (w, h) = (image.width(), image.height());
        self.image_pixels_left = self
            .image_pixels_left
            .checked_sub(w as usize * h as usize)
            .ok_or(Error::Limit("expanded preview image pixels"))?;
        // PDF images occupy a unit square and their first row is the top row.
        let matrix = state
            .ctm
            .concat(Matrix([1. / w as f64, 0., 0., -1. / h as f64, 0., 1.]));
        let paint = PixmapPaint {
            opacity: state.alpha,
            blend_mode: state.blend,
            quality: if interpolate {
                FilterQuality::Bilinear
            } else {
                FilterQuality::Nearest
            },
        };
        self.canvas.draw_pixmap(
            0,
            0,
            image.as_ref(),
            &paint,
            matrix.skia()?,
            state.clip.as_deref(),
        );
        Ok(())
    }

    fn form(&mut self, res: &'a Dict, stream: &'a Stream, mut state: State) -> Result<()> {
        if self.forms.len() >= 16 || self.forms.iter().any(|f| std::ptr::eq(*f, stream)) {
            return Err(Error::Limit("recursive preview Form XObject"));
        }
        let dict = &stream.dict;
        let resources = match entry(self.doc, dict, "Resources")? {
            None => res,
            Some(v) => v
                .as_dict()
                .ok_or_else(|| Error::Invalid("invalid form resources".into()))?,
        };
        let mut composite = None;
        if let Some(group) = entry(self.doc, dict, "Group")?.and_then(Object::as_dict) {
            if matches!(entry(self.doc, group, "I")?, Some(Object::Bool(true))) {
                composite = Some(state.begin_group());
            } else {
                self.warn("Non-isolated form group composited directly");
            }
            if matches!(entry(self.doc, group, "K")?, Some(Object::Bool(true))) {
                self.warn("Knockout compositing not applied");
            }
        }
        if entry(self.doc, dict, "Matrix")?.is_some() {
            state.ctm = state
                .ctm
                .concat(Matrix(coordinates(self.doc, dict, "Matrix")?));
        }
        let [x, y, r, t] = coordinates(self.doc, dict, "BBox")?;
        let mut clip = PathBuilder::new();
        polygon(state.ctm, [x, y, r - x, t - y], &mut clip)?;
        state.intersect(&self.canvas, clip.finish().as_ref(), FillRule::Winding)?;
        let bytes = self.doc.decode_stream(stream, self.form_bytes_left)?;
        self.form_bytes_left -= bytes.len();
        let ops = parse_content(&bytes)?;
        let (w, h) = (self.canvas.width(), self.canvas.height());
        let pixels = w as usize * h as usize;
        let layer = if let Some(paint) = composite {
            if self.layer_pixels + pixels > 48_000_000 {
                return Err(Error::Limit("nested preview transparency groups"));
            }
            let empty = Pixmap::new(w, h).ok_or(Error::Limit("transparency group"))?;
            self.layer_pixels += pixels;
            Some((std::mem::replace(&mut self.canvas, empty), paint))
        } else {
            None
        };
        self.forms.push(stream);
        let result = self.content(resources, &ops, state);
        self.forms.pop();
        if let Some((canvas, paint)) = layer {
            let group = std::mem::replace(&mut self.canvas, canvas);
            self.layer_pixels -= pixels;
            if result.is_ok() {
                self.canvas.draw_pixmap(
                    0,
                    0,
                    group.as_ref(),
                    &paint,
                    tiny_skia::Transform::identity(),
                    None,
                );
            }
        }
        result
    }

    fn annotation(&mut self, item: &'a Object, res: &'a Dict, ctm: Matrix) -> Result<()> {
        let doc = self.doc;
        let Some(dict) = doc.resolve(item)?.as_dict() else {
            return Ok(());
        };
        let flags = entry(doc, dict, "F")?.and_then(Object::as_i64).unwrap_or(0);
        if flags & (1 | 2 | 32) != 0 {
            return Ok(());
        }
        let mut state = State::new(ctm);
        if let Some(ap) = entry(doc, dict, "AP")?.and_then(Object::as_dict)
            && let Some(mut normal) = entry(doc, ap, "N")?
        {
            if let Object::Dict(states) = normal {
                let key = entry(doc, dict, "AS")?
                    .and_then(Object::as_name)
                    .unwrap_or(b"Off");
                normal = doc.resolve(states.get(key).ok_or_else(|| {
                    Error::Invalid("missing annotation appearance state".into())
                })?)?;
            }
            let form = normal
                .as_stream()
                .ok_or_else(|| Error::Invalid("invalid annotation appearance".into()))?;
            state.ctm = ctm.concat(Matrix(appearance_matrix(doc, dict, &form.dict)?));
            return self.form(res, form, state);
        }
        let kind = entry(doc, dict, "Subtype")?
            .and_then(Object::as_name)
            .unwrap_or_default();
        if matches!(kind, b"Link" | b"Popup") {
            return Ok(());
        }
        let [x, y, r, t] = coordinates(doc, dict, "Rect")?;
        state.fill = crate::annotations::color(doc, dict).unwrap_or(Color::YELLOW);
        let mut path = PathBuilder::new();
        match kind {
            b"Text" => {
                polygon(ctm, [x, y, r - x, t - y], &mut path)?;
                for i in [0.32, 0.52, 0.72] {
                    let (a, b) = ctm.point(x + (r - x) * 0.2, y + (t - y) * i);
                    let (c, d) = ctm.point(x + (r - x) * 0.8, y + (t - y) * i);
                    path.move_to(a as f32, b as f32);
                    path.line_to(c as f32, d as f32);
                }
            }
            b"Highlight" => {
                state.blend = BlendMode::Multiply;
                state.alpha = entry(doc, dict, "CA")?
                    .and_then(Object::as_f64)
                    .unwrap_or(0.4)
                    .clamp(0., 1.) as f32;
                if let Some(q) = entry(doc, dict, "QuadPoints")?
                    .and_then(Object::as_array)
                    .filter(|q| !q.is_empty() && q.len().is_multiple_of(8))
                {
                    for quad in q.as_chunks::<8>().0 {
                        let p = numbers::<8>(quad)?;
                        for i in [0, 2, 6, 4] {
                            let (a, b) = ctm.point(p[i], p[i + 1]);
                            if i == 0 {
                                path.move_to(a as f32, b as f32);
                            } else {
                                path.line_to(a as f32, b as f32);
                            }
                        }
                        path.close();
                    }
                } else {
                    polygon(ctm, [x, y, r - x, t - y], &mut path)?;
                }
            }
            _ => {
                return Err(Error::Unsupported(format!(
                    "no appearance for /{}",
                    String::from_utf8_lossy(kind)
                )));
            }
        }
        if let Some(shape) = path.finish() {
            state.draw(
                &mut self.canvas,
                &shape,
                Some(FillRule::Winding),
                kind == b"Text",
            );
        }
        Ok(())
    }
}
