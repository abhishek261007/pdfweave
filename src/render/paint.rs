use super::{Matrix, Renderer, ink::Plates, numbers, resource};
use crate::{Color, Dict, Error, Object, Operation, Result};
use std::sync::Arc;
use tiny_skia::{
    BlendMode, FillRule, LineCap, LineJoin, Mask, Paint, Path, PathBuilder, Pixmap, PixmapPaint,
    Stroke, StrokeDash, Transform,
};

#[derive(Clone, Copy)]
enum Space {
    Gray,
    Rgb,
    Process(Plates),
    Other,
}

#[derive(Clone)]
pub(super) struct State {
    pub ctm: Matrix,
    pub fill: Color,
    pub alpha: f32,
    pub blend: BlendMode,
    pub clip: Option<Arc<Mask>>,
    stroke_color: Color,
    stroke_alpha: f32,
    fill_space: Space,
    stroke_space: Space,
    stroke: Stroke,
    dash: Option<(Arc<[f32]>, f32)>,
    clip_depth: usize,
}

impl Matrix {
    pub(super) fn skia(self) -> Result<Transform> {
        let [a, b, c, d, e, f] = self.0.map(|n| n as f32);
        if ![a, b, c, d, e, f].iter().all(|v| v.is_finite()) {
            return Err(Error::Invalid("nonfinite drawing transform".into()));
        }
        Ok(Transform::from_row(a, b, c, d, e, f))
    }
}

fn paint(color: Color, opacity: f32, blend_mode: BlendMode) -> Paint<'static> {
    let byte = |c: f64| (c.clamp(0., 1.) * 255.).round() as u8;
    let mut paint = Paint {
        blend_mode,
        anti_alias: true,
        ..Paint::default()
    };
    paint.set_color_rgba8(
        byte(color.r),
        byte(color.g),
        byte(color.b),
        byte(opacity.into()),
    );
    paint
}

impl State {
    pub fn new(ctm: Matrix) -> Self {
        Self {
            ctm,
            fill: Color::BLACK,
            alpha: 1.,
            blend: BlendMode::SourceOver,
            clip: None,
            stroke_color: Color::BLACK,
            stroke_alpha: 1.,
            fill_space: Space::Gray,
            stroke_space: Space::Gray,
            stroke: Stroke {
                miter_limit: 10.,
                ..Stroke::default()
            },
            dash: None,
            clip_depth: 0,
        }
    }

    /// An isolated transparency group applies the parent's alpha and blend
    /// mode once to the composite, not to each mark within the group.
    pub fn begin_group(&mut self) -> PixmapPaint {
        let composite = PixmapPaint {
            opacity: self.alpha,
            blend_mode: self.blend,
            ..PixmapPaint::default()
        };
        self.alpha = 1.;
        self.stroke_alpha = 1.;
        self.blend = BlendMode::SourceOver;
        composite
    }

    pub fn intersect(
        &mut self,
        pixmap: &Pixmap,
        path: Option<&Path>,
        rule: FillRule,
    ) -> Result<()> {
        let (width, height) = (pixmap.width(), pixmap.height());
        if self.clip.as_ref().is_none_or(|m| Arc::strong_count(m) > 1) {
            self.clip_depth += 1;
            if self.clip_depth * width as usize * height as usize > 128 * 1024 * 1024 {
                return Err(Error::Limit("nested preview clip masks"));
            }
        }
        if let Some(mask) = &mut self.clip {
            let mask = Arc::make_mut(mask);
            if let Some(path) = path {
                mask.intersect_path(path, rule, true, Transform::identity());
            } else {
                mask.clear();
            }
        } else {
            let mut mask = Mask::new(width, height).ok_or(Error::Limit("clip mask"))?;
            if let Some(path) = path {
                mask.fill_path(path, rule, true, Transform::identity());
            }
            self.clip = Some(Arc::new(mask));
        }
        Ok(())
    }

    pub fn draw(&self, canvas: &mut Pixmap, path: &Path, fill: Option<FillRule>, stroke: bool) {
        let mask = self.clip.as_deref();
        if let Some(rule) = fill {
            canvas.fill_path(
                path,
                &paint(self.fill, self.alpha, self.blend),
                rule,
                Transform::identity(),
                mask,
            );
        }
        if stroke {
            // Paths are built in device space, as `cm` can change between
            // segments. Stroke in the local coordinate system at paint time.
            let mut pen = self.stroke.clone();
            if let Some((pattern, offset)) = &self.dash {
                pen.dash = StrokeDash::new(pattern.to_vec(), *offset);
            }
            if let Some(inv) = self.ctm.inverse()
                && let (Ok(inverse), Ok(forward)) = (inv.skia(), self.ctm.skia())
                && let Some(local) = path.clone().transform(inverse)
            {
                canvas.stroke_path(
                    &local,
                    &paint(self.stroke_color, self.stroke_alpha, self.blend),
                    &pen,
                    forward,
                    mask,
                );
            }
        }
    }
}

fn rgb(space: Space, args: &[Object]) -> Option<Color> {
    let n = |i: usize| Some(args.get(i)?.as_f64()?.clamp(0., 1.));
    match space {
        Space::Gray => Some(Color::rgb(n(0)?, n(0)?, n(0)?)),
        Space::Rgb => Some(Color::rgb(n(0)?, n(1)?, n(2)?)),
        Space::Process(plates) => {
            if args.len() != plates.channels {
                return None;
            }
            let mut values = [0.; 32];
            for (i, v) in values.iter_mut().take(args.len()).enumerate() {
                *v = n(i)?;
            }
            Some(plates.color(|i| values[i]))
        }
        Space::Other => None,
    }
}

fn device(name: &[u8]) -> Space {
    match name {
        b"DeviceGray" | b"CalGray" | b"G" => Space::Gray,
        b"DeviceRGB" | b"CalRGB" | b"RGB" => Space::Rgb,
        b"DeviceCMYK" | b"CMYK" => Space::Process(Plates::CMYK),
        _ => Space::Other,
    }
}

impl Renderer<'_> {
    fn space(&mut self, res: &Dict, name: &[u8]) -> Space {
        let space = device(name);
        if !matches!(space, Space::Other) {
            return space;
        }
        if let Ok(def) = resource(self.doc, res, "ColorSpace", name) {
            if let Some(value) = def.as_name() {
                return device(value);
            }
            if let Some([kind, profile, ..]) = def.as_array() {
                if kind.is_name("ICCBased") {
                    let channels = self
                        .doc
                        .resolve(profile)
                        .ok()
                        .and_then(Object::as_dict)
                        .and_then(|d| d.get("N"))
                        .and_then(Object::as_i64);
                    self.warn("ICC colors approximated with device colors");
                    return match channels {
                        Some(1) => Space::Gray,
                        Some(3) => Space::Rgb,
                        Some(4) => Space::Process(Plates::CMYK),
                        _ => Space::Other,
                    };
                }
                if let Some(kind) = kind.as_name() {
                    if matches!(kind, b"Separation" | b"DeviceN") {
                        return Plates::read(self.doc, kind, profile)
                            .map_or(Space::Other, Space::Process);
                    }
                    return device(kind);
                }
            }
        }
        Space::Other
    }

    pub(super) fn graphics_state(
        &mut self,
        state: &mut State,
        res: &Dict,
        op: &Operation,
    ) -> Result<bool> {
        let args = &op.operands;
        let name = || {
            args.first()
                .and_then(Object::as_name)
                .ok_or_else(|| Error::Invalid("expected resource name".into()))
        };
        let num = || {
            args.first()
                .and_then(Object::as_f64)
                .ok_or_else(|| Error::Invalid("expected numeric graphics state operand".into()))
        };
        let key = op.operator.as_str();
        match key {
            "g" | "G" | "rg" | "RG" | "k" | "K" | "sc" | "SC" | "scn" | "SCN" | "cs" | "CS" => {
                let fill = key.as_bytes()[0].is_ascii_lowercase();
                let (color, space) = if fill {
                    (&mut state.fill, &mut state.fill_space)
                } else {
                    (&mut state.stroke_color, &mut state.stroke_space)
                };
                *space = match key {
                    "g" | "G" => Space::Gray,
                    "rg" | "RG" => Space::Rgb,
                    "k" | "K" => Space::Process(Plates::CMYK),
                    "cs" | "CS" => {
                        *space = self.space(res, name()?);
                        *color = match *space {
                            Space::Process(plates) => plates.initial(),
                            _ => Color::BLACK,
                        };
                        return Ok(true);
                    }
                    _ => *space,
                };
                if let Some(v) = rgb(*space, args) {
                    *color = v;
                } else {
                    self.warn("Unsupported color space or pattern; using previous color");
                }
            }
            "w" => state.stroke.width = num()?.abs() as f32,
            "M" => state.stroke.miter_limit = num()?.max(1.) as f32,
            "J" => {
                state.stroke.line_cap = match num()? as i32 {
                    1 => LineCap::Round,
                    2 => LineCap::Square,
                    _ => LineCap::Butt,
                }
            }
            "j" => {
                state.stroke.line_join = match num()? as i32 {
                    1 => LineJoin::Round,
                    2 => LineJoin::Bevel,
                    _ => LineJoin::Miter,
                }
            }
            "d" => {
                let Some([Object::Array(a), offset]) = args.get(..) else {
                    return Err(Error::Invalid("invalid dash pattern".into()));
                };
                if a.len() > 2048 {
                    return Err(Error::Limit("dash pattern"));
                }
                let mut d: Vec<_> = a
                    .iter()
                    .filter_map(Object::as_f64)
                    .map(|n| n as f32)
                    .collect();
                if d.len() % 2 == 1 {
                    d.extend_from_within(..);
                }
                state.dash =
                    (!d.is_empty()).then(|| (d.into(), offset.as_f64().unwrap_or(0.) as f32));
            }
            "gs" => {
                let gs = resource(self.doc, res, "ExtGState", name()?)?
                    .as_dict()
                    .ok_or_else(|| Error::Invalid("bad graphics state".into()))?;
                let value = |k: &str| gs.get(k).and_then(|v| self.doc.resolve(v).ok());
                if let Some(alpha) = value("ca").and_then(Object::as_f64) {
                    state.alpha = alpha.clamp(0., 1.) as f32;
                }
                if let Some(alpha) = value("CA").and_then(Object::as_f64) {
                    state.stroke_alpha = alpha.clamp(0., 1.) as f32;
                }
                if let Some(width) = value("LW").and_then(Object::as_f64) {
                    state.stroke.width = width.abs() as f32;
                }
                let soft = value("SMask").is_some_and(|s| !s.is_name("None"));
                if let Some(bm) = value("BM") {
                    let blend = bm
                        .as_array()
                        .and_then(|v| v.first())
                        .unwrap_or(bm)
                        .as_name()
                        .unwrap_or_default();
                    state.blend = match blend {
                        b"Normal" | b"Compatible" => BlendMode::SourceOver,
                        b"Multiply" => BlendMode::Multiply,
                        b"Screen" => BlendMode::Screen,
                        b"Darken" => BlendMode::Darken,
                        b"Lighten" => BlendMode::Lighten,
                        b"HardLight" => BlendMode::HardLight,
                        b"SoftLight" => BlendMode::SoftLight,
                        b"Overlay" => BlendMode::Overlay,
                        b"ColorDodge" => BlendMode::ColorDodge,
                        b"ColorBurn" => BlendMode::ColorBurn,
                        b"Difference" => BlendMode::Difference,
                        b"Exclusion" => BlendMode::Exclusion,
                        b"Hue" => BlendMode::Hue,
                        b"Saturation" => BlendMode::Saturation,
                        b"Color" => BlendMode::Color,
                        b"Luminosity" => BlendMode::Luminosity,
                        _ => {
                            self.warn("Unrecognized blend mode");
                            BlendMode::SourceOver
                        }
                    }
                }
                if soft {
                    self.warn("Graphics state soft mask omitted");
                }
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
}

pub(super) fn polygon(ctm: Matrix, [x, y, w, h]: [f64; 4], path: &mut PathBuilder) -> Result<()> {
    for (i, (x, y)) in [(x, y), (x + w, y), (x + w, y + h), (x, y + h)]
        .into_iter()
        .enumerate()
    {
        let (x, y) = point(ctm, x, y)?;
        if i == 0 {
            path.move_to(x, y)
        } else {
            path.line_to(x, y)
        }
    }
    path.close();
    Ok(())
}

fn point(matrix: Matrix, x: f64, y: f64) -> Result<(f32, f32)> {
    let (x, y) = matrix.point(x, y);
    if !x.is_finite() || !y.is_finite() || x.abs() > 1e9 || y.abs() > 1e9 {
        return Err(Error::Limit("preview path coordinates"));
    }
    Ok((x as f32, y as f32))
}

#[derive(Default)]
pub(super) struct CurrentPath {
    path: PathBuilder,
    clip: Option<FillRule>,
}

impl CurrentPath {
    pub fn instruction(
        &mut self,
        op: &Operation,
        state: &mut State,
        canvas: &mut Pixmap,
    ) -> Result<bool> {
        let a = &op.operands;
        let path = &mut self.path;
        let key = op.operator.as_str();
        let xy = |x, y| point(state.ctm, x, y);
        match key {
            "m" | "l" => {
                let [x, y] = numbers(a)?;
                let (x, y) = xy(x, y)?;
                if key == "m" {
                    path.move_to(x, y)
                } else {
                    path.line_to(x, y)
                }
            }
            "h" => path.close(),
            "re" => polygon(state.ctm, numbers(a)?, path)?,
            "c" => {
                let [a, b, c, d, e, f] = numbers(a)?;
                let (a, b) = xy(a, b)?;
                let (c, d) = xy(c, d)?;
                let (e, f) = xy(e, f)?;
                path.cubic_to(a, b, c, d, e, f);
            }
            "v" | "y" => {
                let [a, b, c, d] = numbers(a)?;
                let (a, b) = xy(a, b)?;
                let (c, d) = xy(c, d)?;
                if key == "v" {
                    let prev = path
                        .last_point()
                        .ok_or_else(|| Error::Invalid("no current point for v".into()))?;
                    path.cubic_to(prev.x, prev.y, a, b, c, d);
                } else {
                    path.cubic_to(a, b, c, d, c, d);
                }
            }
            "W" | "W*" => self.clip = Some(rule(key)),
            "n" | "s" | "S" | "f" | "F" | "f*" | "B" | "B*" | "b" | "b*" => {
                if matches!(key, "s" | "b" | "b*") {
                    path.close();
                }
                let shape = std::mem::take(path).finish();
                if let Some(ref shape) = shape {
                    let fill = (!matches!(key, "s" | "S" | "n")).then(|| rule(key));
                    let stroke = matches!(key, "s" | "S" | "B" | "B*" | "b" | "b*");
                    state.draw(canvas, shape, fill, stroke);
                }
                // A pending W/W* takes effect only after the painting operator.
                if let Some(rule) = self.clip.take() {
                    state.intersect(canvas, shape.as_ref(), rule)?;
                }
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
}

fn rule(op: &str) -> FillRule {
    if op.ends_with('*') {
        FillRule::EvenOdd
    } else {
        FillRule::Winding
    }
}
