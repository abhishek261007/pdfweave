//! Page-level vector paths. One painting operator, including all of its
//! subpaths, is the unit of selection and editing.

use crate::{Color, Dict, Document, Error, Object, Operation, Rect, Result, viewport::Matrix};
use std::sync::Arc;
use tiny_skia::{
    LineCap, LineJoin, Path, PathBuilder, PathSegment, PathStroker, Point, Stroke, StrokeDash,
    Transform,
};

/// A path painted directly in a page's content stream.
#[derive(Clone, Debug)]
pub struct VectorPath {
    /// Zero-based index in [`Document::vector_paths`].
    pub index: usize,
    /// Index of the painting instruction in [`Document::operations`].
    pub operation_index: usize,
    /// Page-space paint bounds, intersected with the bounds of active path
    /// clips. For nonrectangular clips, use [`Self::contains`] for precision.
    pub bounds: Rect,
    /// False if the path itself sets a clip or contains unrelated instructions.
    pub editable: bool,
    /// Current transformation matrix at the painting operator.
    pub ctm: [f64; 6],
    first: usize,
    ink: Vec<Area>,
    clips: Arc<Vec<Area>>,
}

impl VectorPath {
    /// Test the actual fill or stroke in unrotated page units, including holes,
    /// dashes and path clipping. Device hairlines use one page unit at 72 dpi.
    pub fn contains(&self, x: f64, y: f64) -> bool {
        let b = self.bounds;
        b.width > 0.
            && b.height > 0.
            && x >= b.x
            && y >= b.y
            && x <= b.x + b.width
            && y <= b.y + b.height
            && self.ink.iter().any(|area| area.contains(x, y))
            && self.clips.iter().all(|area| area.contains(x, y))
    }
}

#[derive(Clone, Debug)]
struct Area {
    path: Arc<Path>,
    even_odd: bool,
    bounds: tiny_skia::Rect,
}

impl Area {
    fn new(path: Path, even_odd: bool) -> Result<Self> {
        let bounds = path
            .compute_tight_bounds()
            .ok_or_else(|| Error::Invalid("non-finite path bounds".into()))?;
        Ok(Self {
            path: Arc::new(path),
            even_odd,
            bounds,
        })
    }

    fn contains(&self, x: f64, y: f64) -> bool {
        // Translate the test point to the origin. A fill implicitly closes
        // *each* contour, even when the PDF didn't include an explicit h.
        let relative = |p: Point| (f64::from(p.x) - x, f64::from(p.y) - y);
        let mut ray = Ray::default();
        let mut start = (0., 0.);
        let mut prev = start;
        for segment in self.path.segments() {
            prev = match segment {
                PathSegment::MoveTo(p) => {
                    ray.line(prev, start);
                    start = relative(p);
                    start
                }
                PathSegment::LineTo(p) => {
                    let end = relative(p);
                    ray.line(prev, end);
                    end
                }
                PathSegment::QuadTo(control, p) => {
                    // Quadratics occur in the generated stroke outline.
                    let (u, v) = relative(control);
                    let handle = |(a, b): XY| ((a + 2. * u) / 3., (b + 2. * v) / 3.);
                    let end = relative(p);
                    ray.cubic([prev, handle(prev), handle(end), end], 24);
                    end
                }
                PathSegment::CubicTo(a, b, p) => {
                    let end = relative(p);
                    ray.cubic([prev, relative(a), relative(b), end], 24);
                    end
                }
                PathSegment::Close => {
                    ray.line(prev, start);
                    start
                }
            };
        }
        ray.line(prev, start);
        ray.boundary
            || if self.even_odd {
                ray.winding % 2 != 0
            } else {
                ray.winding != 0
            }
    }
}

type XY = (f64, f64);

#[derive(Default)]
struct Ray {
    winding: i32,
    boundary: bool,
}

impl Ray {
    fn line(&mut self, a: XY, b: XY) {
        if a == b {
            return;
        }
        let cross = a.0 * b.1 - b.0 * a.1;
        if cross == 0. && a.0 * b.0 <= 0. && a.1 * b.1 <= 0. {
            self.boundary = true;
        } else if a.1 <= 0. && b.1 > 0. && cross > 0. {
            self.winding += 1;
        } else if b.1 <= 0. && a.1 > 0. && cross < 0. {
            self.winding -= 1;
        }
    }

    fn cubic(&mut self, points: [XY; 4], depth: u8) {
        // Only subdivide when the control hull can contain the query point.
        // Otherwise curve and chord contribute the same signed crossing count.
        let [a, b, c, d] = points;
        if depth == 0
            || self.boundary
            || points.iter().all(|&p| p == a)
            || points.iter().all(|p| p.0 > 0.)
            || points.iter().all(|p| p.0 < 0.)
            || points.iter().all(|p| p.1 > 0.)
            || points.iter().all(|p| p.1 < 0.)
        {
            self.line(a, d);
            return;
        }
        let mid = |p: XY, q: XY| ((p.0 + q.0) * 0.5, (p.1 + q.1) * 0.5);
        let (ab, bc, cd) = (mid(a, b), mid(b, c), mid(c, d));
        let (abc, bcd) = (mid(ab, bc), mid(bc, cd));
        let m = mid(abc, bcd);
        self.cubic([a, ab, abc, m], depth - 1);
        self.cubic([m, bcd, cd, d], depth - 1);
    }
}

fn bounds(ink: &[Area], clips: &[Area]) -> Rect {
    let mut left = f64::INFINITY;
    let mut bottom = f64::INFINITY;
    let mut right = f64::NEG_INFINITY;
    let mut top = f64::NEG_INFINITY;
    for area in ink {
        let b = area.bounds;
        left = left.min(b.left().into());
        bottom = bottom.min(b.top().into());
        right = right.max(b.right().into());
        top = top.max(b.bottom().into());
    }
    for area in clips {
        let b = area.bounds;
        left = left.max(b.left().into());
        bottom = bottom.max(b.top().into());
        right = right.min(b.right().into());
        top = top.min(b.bottom().into());
    }
    if left >= right || bottom >= top {
        return Rect::new(0., 0., 0., 0.);
    }
    Rect::new(left, bottom, right - left, top - bottom)
}

fn transform(matrix: Matrix) -> Result<Transform> {
    let [a, b, c, d, e, f] = matrix.0.map(|v| v as f32);
    let ts = Transform::from_row(a, b, c, d, e, f);
    let det = a * d - b * c;
    if !ts.is_finite() || !det.is_finite() || det == 0. || matrix.inverse().is_none() {
        return Err(Error::Invalid("invalid or singular path transform".into()));
    }
    Ok(ts)
}

fn project(path: Path, ts: Transform) -> Result<Path> {
    path.transform(ts)
        .ok_or_else(|| Error::Invalid("non-finite transformed path".into()))
}

fn number(obj: &Object) -> Result<f64> {
    obj.as_f64()
        .filter(|&v| (v as f32).is_finite())
        .ok_or_else(|| Error::Invalid("invalid path number".into()))
}

fn numbers<const N: usize>(args: &[Object]) -> Result<[f64; N]> {
    if args.len() != N {
        return Err(Error::Invalid(format!("expected {N} path operands")));
    }
    let mut values = [0.; N];
    for (value, arg) in values.iter_mut().zip(args) {
        *value = number(arg)?;
    }
    Ok(values)
}

#[derive(Clone)]
struct State {
    ctm: Matrix,
    stroke: Stroke,
    clips: Arc<Vec<Area>>,
}

impl State {
    fn line_style(&mut self, doc: &Document, op: &str, args: &[Object]) -> Result<()> {
        let invalid = || Error::Invalid(format!("invalid path style for {op}"));
        if op == "d" {
            let [array, phase] = args else {
                return Err(invalid());
            };
            let pattern = doc.resolve(array)?.as_array().ok_or_else(invalid)?;
            if pattern.len() > 2048 {
                return Err(Error::Limit("dash pattern"));
            }
            let mut lengths = pattern
                .iter()
                .map(|v| Ok(number(doc.resolve(v)?)? as f32))
                .collect::<Result<Vec<_>>>()?;
            let offset = number(doc.resolve(phase)?)? as f32;
            if lengths.len() % 2 != 0 {
                lengths.extend_from_within(..);
            }
            self.stroke.dash = if lengths.is_empty() {
                None
            } else {
                Some(StrokeDash::new(lengths, offset).ok_or_else(invalid)?)
            };
            return Ok(());
        }
        let [v] = numbers(args)?;
        match (op, v) {
            ("w", v) if v >= 0. => self.stroke.width = v as f32,
            ("M", v) if v >= 1. => self.stroke.miter_limit = v as f32,
            ("J", 0.) => self.stroke.line_cap = LineCap::Butt,
            ("J", 1.) => self.stroke.line_cap = LineCap::Round,
            ("J", 2.) => self.stroke.line_cap = LineCap::Square,
            ("j", 0.) => self.stroke.line_join = LineJoin::Miter,
            ("j", 1.) => self.stroke.line_join = LineJoin::Round,
            ("j", 2.) => self.stroke.line_join = LineJoin::Bevel,
            _ => return Err(invalid()),
        }
        Ok(())
    }

    fn graphics_state(&mut self, doc: &Document, resources: &Dict, args: &[Object]) -> Result<()> {
        let invalid = || Error::Invalid("invalid path graphics state".into());
        let [Object::Name(name)] = args else {
            return Err(invalid());
        };
        let states = doc
            .resolve(resources.get("ExtGState").ok_or_else(invalid)?)?
            .as_dict()
            .ok_or_else(invalid)?;
        let state = doc
            .resolve(states.get(name).ok_or_else(invalid)?)?
            .as_dict()
            .ok_or_else(invalid)?;
        for (key, op) in [
            ("LW", "w"),
            ("LC", "J"),
            ("LJ", "j"),
            ("ML", "M"),
            ("D", "d"),
        ] {
            if let Some(value) = state.get(key) {
                let value = doc.resolve(value)?;
                let args = if op == "d" {
                    value.as_array().ok_or_else(invalid)?
                } else {
                    std::slice::from_ref(value)
                };
                self.line_style(doc, op, args)?;
            }
        }
        Ok(())
    }

    fn outline(&self, path: &Path, ts: Transform) -> Result<Option<Area>> {
        // Dash and outline in user space *before* projecting: no single
        // page-space width is correct under non-uniform scale or shear.
        let scale = (16. * PathStroker::compute_resolution_scale(&ts)).clamp(1., 1024.);
        let dashed;
        let path = if let Some(dash) = &self.stroke.dash {
            let Some(result) = path.dash(dash, scale) else {
                return Ok(None);
            };
            dashed = result;
            &dashed
        } else {
            path
        };
        let outline = if self.stroke.width == 0. {
            let hairline = Stroke {
                width: 1.,
                ..self.stroke.clone()
            };
            project(path.clone(), ts)?.stroke(&hairline, 16.)
        } else {
            path.stroke(&self.stroke, scale)
                .map(|p| project(p, ts))
                .transpose()?
        };
        outline.map(|p| Area::new(p, false)).transpose()
    }
}

// The current path is not part of the q/Q graphics state.
#[derive(Default)]
struct Pending {
    first: usize,
    builder: PathBuilder,
    origin: [f32; 2],
    point: [f32; 2],
    clip: Option<bool>,
    mixed: bool,
}

impl Pending {
    fn push(&mut self, index: usize, op: &Operation) -> Result<()> {
        let name = op.operator.as_str();
        if self.builder.is_empty() {
            if !matches!(name, "m" | "re") {
                return Err(Error::Invalid("path has no starting point".into()));
            }
            self.first = index;
        }
        let args = &op.operands;
        match name {
            "m" | "l" => {
                let [x, y] = numbers(args)?.map(|v| v as f32);
                if name == "m" {
                    self.builder.move_to(x, y);
                    self.origin = [x, y];
                } else {
                    self.builder.line_to(x, y);
                }
                self.point = [x, y];
            }
            "c" => {
                let [a, b, c, d, x, y] = numbers(args)?.map(|v| v as f32);
                self.builder.cubic_to(a, b, c, d, x, y);
                self.point = [x, y];
            }
            "v" | "y" => {
                let [a, b, x, y] = numbers(args)?.map(|v| v as f32);
                let [cx, cy] = self.point;
                if name == "v" {
                    self.builder.cubic_to(cx, cy, a, b, x, y);
                } else {
                    self.builder.cubic_to(a, b, x, y, x, y);
                }
                self.point = [x, y];
            }
            "h" => {
                numbers::<0>(args)?;
                self.builder.close();
                self.point = self.origin;
            }
            "re" => {
                // Preserve signed dimensions: reversing one axis reverses winding.
                let [x, y, w, h] = numbers(args)?.map(|v| v as f32);
                self.builder.move_to(x, y);
                self.builder.line_to(x + w, y);
                self.builder.line_to(x + w, y + h);
                self.builder.line_to(x, y + h);
                self.builder.close();
                self.origin = [x, y];
                self.point = self.origin;
            }
            _ => unreachable!(),
        }
        Ok(())
    }

    fn finish(
        mut self,
        op: &str,
        operation_index: usize,
        state: &mut State,
        paths: &mut Vec<VectorPath>,
    ) -> Result<()> {
        if op == "n" && self.clip.is_none() {
            return Ok(());
        }
        if matches!(op, "s" | "b" | "b*") {
            self.builder.close();
        }
        if self.builder.len() < 2 && self.clip.is_none() {
            return Ok(());
        }
        let path = self
            .builder
            .finish()
            .ok_or_else(|| Error::Unsupported("empty clip or invalid path".into()))?;
        let ts = transform(state.ctm)?;
        let (fill, stroke) = paints(op);
        let mut ink = Vec::with_capacity(usize::from(stroke) + usize::from(fill));
        if stroke && let Some(outline) = state.outline(&path, ts)? {
            ink.push(outline);
        }
        let mut clip = None;
        if fill || self.clip.is_some() {
            let area = Area::new(project(path, ts)?, op.ends_with('*'))?;
            if let Some(even_odd) = self.clip {
                clip = Some(Area {
                    even_odd,
                    ..area.clone()
                });
            }
            if fill {
                ink.push(area);
            }
        }
        if op != "n" {
            paths.push(VectorPath {
                index: paths.len(),
                operation_index,
                bounds: bounds(&ink, &state.clips),
                editable: !self.mixed && self.clip.is_none(),
                ctm: state.ctm.0,
                first: self.first,
                ink,
                clips: state.clips.clone(),
            });
        }
        // W/W* take effect only after the terminating paint, never on it.
        if let Some(clip) = clip {
            if state.clips.len() >= 256 {
                return Err(Error::Limit("nested vector path clips"));
            }
            Arc::make_mut(&mut state.clips).push(clip);
        }
        Ok(())
    }
}

fn paints(op: &str) -> (bool, bool) {
    (
        !matches!(op, "S" | "s" | "n"),
        matches!(op, "S" | "s" | "B" | "B*" | "b" | "b*"),
    )
}

enum Edit {
    Transform([f64; 6]),
    Recolor(Color),
    Delete,
}

impl Document {
    /// Enumerate page-level path paints in drawing order. Clip-only and
    /// discarded paths (`n`) are not drawings and have no selection index.
    pub fn vector_paths(&self, page: usize) -> Result<Vec<VectorPath>> {
        self.paths_in(page, &self.operations(page)?)
    }

    fn paths_in(&self, page: usize, ops: &[Operation]) -> Result<Vec<VectorPath>> {
        let resources = self.page_resources(page)?;
        let mut state = State {
            ctm: Matrix::IDENTITY,
            stroke: Stroke {
                miter_limit: 10.,
                ..Stroke::default()
            },
            clips: Arc::default(),
        };
        let mut stack = Vec::new();
        let mut paths = Vec::new();
        let mut path = Pending::default();
        let mut text = false;
        for (i, op) in ops.iter().enumerate() {
            let name = op.operator.as_str();
            let args = &op.operands;
            match name {
                "S" | "s" | "f" | "F" | "f*" | "B" | "B*" | "b" | "b*" | "n" => {
                    numbers::<0>(args)?;
                    std::mem::take(&mut path).finish(name, i, &mut state, &mut paths)?;
                }
                _ if path.clip.is_some() => {
                    return Err(Error::Unsupported(
                        "expected paint or n after path clip".into(),
                    ));
                }
                "m" | "l" | "c" | "v" | "y" | "h" | "re" => {
                    if text {
                        return Err(Error::Unsupported("path inside a text object".into()));
                    }
                    path.push(i, op)?;
                }
                "W" | "W*" => {
                    numbers::<0>(args)?;
                    path.clip = Some(name == "W*");
                }
                _ => {
                    if !path.builder.is_empty() {
                        if matches!(name, "q" | "Q" | "cm") {
                            return Err(Error::Unsupported(
                                "graphics transform inside a path".into(),
                            ));
                        }
                        path.mixed = true;
                    }
                    match name {
                        "BT" => text = true,
                        "ET" => text = false,
                        "q" => {
                            if stack.len() >= 4096 {
                                return Err(Error::Limit("path graphics state stack"));
                            }
                            stack.push(state.clone());
                        }
                        "Q" => {
                            state = stack
                                .pop()
                                .ok_or_else(|| Error::Invalid("unmatched Q on page".into()))?
                        }
                        "cm" => state.ctm = state.ctm.concat(Matrix(numbers(args)?)),
                        "w" | "J" | "j" | "M" | "d" => state.line_style(self, name, args)?,
                        "gs" => state.graphics_state(self, &resources, args)?,
                        _ => {}
                    }
                }
            }
        }
        if path.clip.is_some() || !path.builder.is_empty() {
            return Err(Error::Invalid("unterminated path".into()));
        }
        Ok(paths)
    }

    /// Apply a page-space affine transform to one isolated path, including its
    /// stroke. Use `[1., 0., 0., 1., dx, dy]` for a translation.
    pub fn transform_path(&mut self, page: usize, index: usize, matrix: [f64; 6]) -> Result<()> {
        self.edit_path(page, index, Edit::Transform(matrix))
    }

    /// Set the fill and/or stroke used by this paint to a DeviceRGB color.
    pub fn recolor_path(&mut self, page: usize, index: usize, color: Color) -> Result<()> {
        self.edit_path(page, index, Edit::Recolor(color))
    }

    /// Delete one isolated path. Later path indices shift down by one.
    pub fn delete_path(&mut self, page: usize, index: usize) -> Result<()> {
        self.edit_path(page, index, Edit::Delete)
    }

    fn edit_path(&mut self, page: usize, index: usize, edit: Edit) -> Result<()> {
        let mut ops = self.operations(page)?;
        let paths = self.paths_in(page, &ops)?;
        let p = paths
            .get(index)
            .ok_or_else(|| Error::Invalid("path index out of range".into()))?;
        if !p.editable {
            return Err(Error::Unsupported(
                "path sets a clip or has interleaved instructions".into(),
            ));
        }
        let mut prefix = vec![Operation::new("q", vec![])];
        match edit {
            Edit::Transform(matrix) => {
                // The inserted cm acts locally: C * local = page_transform * C.
                let ctm = Matrix(p.ctm);
                let inverse = ctm
                    .inverse()
                    .ok_or_else(|| Error::Invalid("singular path CTM".into()))?;
                let matrix = Matrix(matrix);
                let ts = transform(matrix)?;
                let local = inverse.concat(matrix.concat(ctm));
                transform(local)?;
                transform(ctm.concat(local))?;
                if p.ink
                    .iter()
                    .any(|a| a.path.bounds().transform(ts).is_none())
                {
                    return Err(Error::Invalid(
                        "path transform overflows coordinates".into(),
                    ));
                }
                prefix.push(Operation::new("cm", local.0.map(Object::Real).into()));
            }
            Edit::Recolor(color) => {
                let rgb = color.components()?;
                let (fill, stroke) = paints(&ops[p.operation_index].operator);
                if fill {
                    prefix.push(Operation::new("rg", rgb.clone()));
                }
                if stroke {
                    prefix.push(Operation::new("RG", rgb));
                }
            }
            Edit::Delete => {
                ops.drain(p.first..=p.operation_index);
            }
        }
        if !matches!(edit, Edit::Delete) {
            ops.insert(p.operation_index + 1, Operation::new("Q", vec![]));
            ops.splice(p.first..p.first, prefix);
        }
        self.transaction(|doc| doc.set_operations(page, &ops))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(raw: &[u8]) -> Result<Document> {
        let mut doc = Document::new();
        doc.add_page(200., 200.)?;
        doc.set_page_content(0, raw)?;
        Ok(doc)
    }

    #[test]
    fn holes_winding_and_implicit_closure_use_all_subpaths() -> Result<()> {
        let doc = page(
            b"0 0 100 100 re 20 20 60 60 re f*
                         0 0 100 100 re 20 20 60 60 re F
                         0 0 100 100 re 80 20 -60 60 re f
                         0 0 m 10 0 l 0 10 l 20 0 m 30 0 l 20 10 l f",
        )?;
        let paths = doc.vector_paths(0)?;
        assert_eq!(paths.len(), 4);
        assert_eq!((paths[1].index, paths[1].operation_index), (1, 5));
        assert!(paths[0].contains(5., 5.));
        assert!(!paths[0].contains(50., 50.));
        assert!(paths[1].contains(50., 50.));
        assert!(!paths[2].contains(50., 50.));
        assert!(paths[3].contains(1., 3.) && paths[3].contains(21., 3.));
        assert!(!paths[3].contains(8., 8.) && !paths[3].contains(12., 1.));
        Ok(())
    }

    #[test]
    fn cubic_extrema_and_curve_hits_exclude_control_hull() -> Result<()> {
        let doc = page(
            b"0 0 m 0 100 100 100 100 0 c f
                         2 w 0 0 m 0 100 100 100 100 0 c S
                         0 0 m 90 90 90 0 v f
                         0 0 m 0 90 90 0 y f
                         0 0 m 20 0 l 20 20 l s",
        )?;
        let paths = doc.vector_paths(0)?;
        assert_eq!(paths[0].bounds, Rect::new(0., 0., 100., 75.));
        assert!(paths[0].contains(50., 74.99));
        assert!(!paths[0].contains(2., 70.));
        assert!(paths[1].contains(50., 75.5));
        assert!(!paths[1].contains(50., 70.));
        assert!((paths[1].bounds.height - 76.).abs() < 0.05);
        assert!((paths[2].bounds.height - 40.).abs() < 0.001);
        assert!((paths[3].bounds.height - 40.).abs() < 0.001);
        assert!(paths[2].contains(65., 38.) && !paths[3].contains(65., 38.));
        assert!(paths[4].contains(10., 10.) && !paths[4].contains(15., 5.));
        Ok(())
    }

    #[test]
    fn stroke_geometry_precedes_the_ctm_and_obeys_saved_style() -> Result<()> {
        let mut doc = page(
            b"2 0 0 3 10 22 cm
                             q 0 1 -1 0 40 0 cm 4 w 0 10 m 20 10 l S Q
                             q /Dash gs 0 0 m 20 0 l S Q
                             q 2 w 2 J 0 10 m 20 10 l S Q
                             q 4 w 2 j 10 10 20 20 re S Q
                             0 w 0 0 m 20 0 l S",
        )?;
        let style = doc.add_object(Object::parse(b"<< /D [[4] 1] /LW 2 >>")?);
        doc.set_resource(0, "ExtGState", b"Dash", style.into())?;
        let paths = doc.vector_paths(0)?;
        assert_eq!(paths[0].bounds, Rect::new(66., 22., 8., 60.));
        assert!(paths[0].contains(73.9, 70.));
        assert!(!paths[0].contains(70., 21.9));
        assert!(paths[1].contains(12., 24.9) && paths[1].contains(26., 22.));
        assert!(!paths[1].contains(20., 22.));
        assert_eq!(paths[2].bounds, Rect::new(8., 49., 44., 6.));
        assert!(paths[2].contains(8.1, 49.1));
        assert_eq!(paths[3].bounds, Rect::new(26., 46., 48., 72.));
        assert!(paths[3].contains(26.1, 70.));
        assert!(!paths[3].contains(26.1, 46.1) && !paths[3].contains(50., 82.));
        assert_eq!(paths[4].bounds, Rect::new(10., 21.5, 40., 1.));
        Ok(())
    }

    #[test]
    fn clips_apply_after_the_paint_and_survive_edits_inside_them() -> Result<()> {
        let mut doc = page(
            b"q 0 0 80 80 re 20 20 40 40 re W* n
                             4 w 10 10 60 60 re W S
                             0 0 100 100 re f 0 0 100 100 re f Q
                             0 0 100 100 re f",
        )?;
        let paths = doc.vector_paths(0)?;
        assert_eq!(paths.len(), 4);
        assert!(!paths[0].editable && paths[0].contains(9., 15.));
        assert_eq!(paths[1].bounds, Rect::new(10., 10., 60., 60.));
        assert!(!paths[1].contains(9., 15.) && !paths[1].contains(30., 30.));
        assert!(paths[1].contains(15., 15.) && paths[3].contains(30., 30.));
        doc.transform_path(0, 1, [1., 0., 0., 1., 20., 0.])?;
        let moved = doc.vector_paths(0)?;
        assert!(!moved[1].contains(15., 15.) && moved[2].contains(15., 15.));
        doc.delete_path(0, 1)?;
        let remaining = doc.vector_paths(0)?;
        assert_eq!(remaining[1].bounds, paths[2].bounds);
        assert!(!remaining[1].contains(30., 30.) && remaining[2].contains(30., 30.));
        Ok(())
    }

    #[test]
    fn only_one_repeated_draw_changes_even_with_shared_contents() -> Result<()> {
        let mut doc = page(
            b"1 0 0 rg 0 1 0 RG 2 w 0 2 -3 0 110 12 cm
                             2 4 10 8 re B 2 4 10 8 re B 2 4 10 8 re B",
        )?;
        doc.add_page(200., 200.)?;
        let contents = doc.page_dict(0)?.get("Contents").unwrap().clone();
        doc.page_dict_mut(1)?.insert("Contents", contents);
        let original = doc.page_content(1)?;
        doc.transform_path(0, 1, [1., 0., 0., 1., 9., -4.])?;
        doc.recolor_path(0, 1, Color::BLUE)?;
        let mut saved = Document::from_bytes(&doc.to_bytes()?)?;
        let paths = saved.vector_paths(0)?;
        assert_eq!(paths[0].bounds, Rect::new(71., 14., 30., 24.));
        assert_eq!(paths[1].bounds, Rect::new(80., 10., 30., 24.));
        assert_eq!(paths[2].bounds, paths[0].bounds);
        let ops = saved.operations(0)?;
        let i = paths[1].operation_index;
        assert_eq!(ops[i - 4].operator, "q");
        assert_eq!(ops[i - 3], Operation::new("rg", Color::BLUE.components()?));
        assert_eq!(ops[i - 2], Operation::new("RG", Color::BLUE.components()?));
        assert_eq!(ops[i + 1].operator, "Q");
        saved.delete_path(0, 1)?;
        let remaining = saved.vector_paths(0)?;
        assert_eq!(remaining.len(), 2);
        assert!(remaining.iter().all(|p| p.bounds == paths[0].bounds));
        assert_eq!(saved.page_content(1)?, original);
        Ok(())
    }

    #[test]
    fn unsafe_ranges_and_invalid_edits_are_atomic() -> Result<()> {
        let mut doc = page(b"0 0 m 4 w 10 0 l S 0 0 10 10 re W B 1 1 2 2 re f")?;
        let original = doc.to_bytes()?;
        let count = doc.objects().len();
        for index in [0, 1] {
            assert!(matches!(
                doc.delete_path(0, index),
                Err(Error::Unsupported(_))
            ));
            assert!(doc.recolor_path(0, index, Color::GREEN).is_err());
            assert!(
                doc.transform_path(0, index, [1., 0., 0., 1., 2., 3.])
                    .is_err()
            );
        }
        assert!(doc.delete_path(0, 3).is_err());
        assert!(doc.recolor_path(0, 2, Color::rgb(1.1, 0., 0.)).is_err());
        assert!(
            doc.transform_path(0, 2, [1., 0., 0., 1., f64::NAN, 0.])
                .is_err()
        );
        assert!(doc.transform_path(0, 2, [0.; 6]).is_err());
        assert_eq!(doc.to_bytes()?, original);
        assert_eq!(doc.objects().len(), count);
        let mut mixed = page(b"0 0 m 1 0 0 1 10 0 cm 20 0 l S")?;
        assert!(matches!(
            mixed.delete_path(0, 0),
            Err(Error::Unsupported(_))
        ));
        Ok(())
    }
}
