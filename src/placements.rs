use crate::graphics::Rect;
use crate::{Dict, Document, Error, Object, Operation, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlacementKind {
    Image,
    Form,
}

/// One image or form drawn directly by a page content stream.
#[derive(Clone, Debug)]
pub struct Placement {
    /// Zero-based index in `Document::placements` for this page.
    pub occurrence: usize,
    /// XObject resource name, without the leading slash.
    pub name: Vec<u8>,
    pub kind: PlacementKind,
    /// Current transformation matrix at `Do`, before any form `/Matrix`.
    pub ctm: [f64; 6],
    /// Unclipped, axis-aligned bounds in unrotated page coordinates.
    pub bounds: Rect,
    operation_index: usize,
}

const IDENTITY: [f64; 6] = [1., 0., 0., 1., 0., 0.];

// A point passes through `inner` first, then `outer`.
fn compose(outer: [f64; 6], inner: [f64; 6]) -> [f64; 6] {
    let [a, b, c, d, e, f] = outer;
    let [u, v, w, x, y, z] = inner;
    [
        a * u + c * v,
        b * u + d * v,
        a * w + c * x,
        b * w + d * x,
        a * y + c * z + e,
        b * y + d * z + f,
    ]
}

fn numbers<const N: usize>(doc: &Document, values: &[Object]) -> Result<[f64; N]> {
    if values.len() != N {
        return Err(Error::Invalid(format!(
            "expected {N} placement coordinates"
        )));
    }
    let mut result = [0.; N];
    for (number, value) in result.iter_mut().zip(values) {
        *number = doc
            .resolve(value)?
            .as_f64()
            .filter(|n| n.is_finite())
            .ok_or_else(|| Error::Invalid("invalid placement coordinate".into()))?;
    }
    Ok(result)
}

fn bounds(matrix: [f64; 6], [x0, y0, x1, y1]: [f64; 4]) -> Result<Rect> {
    // Project both intervals independently so rotation, reflection and shear
    // account for all four corners, including the off-diagonal pair.
    let axis = |a: f64, b: f64, offset: f64| {
        let (u, v) = (a * x0, a * x1);
        let (s, t) = (b * y0, b * y1);
        (u.min(v) + s.min(t) + offset, (u - v).abs() + (s - t).abs())
    };
    let [a, b, c, d, e, f] = matrix;
    let (x, width) = axis(a, c, e);
    let (y, height) = axis(b, d, f);
    if ![x, y, width, height].into_iter().all(f64::is_finite) {
        return Err(Error::Invalid("non-finite placement bounds".into()));
    }
    Ok(Rect::new(x, y, width, height))
}

fn geometry(doc: &Document, dict: &Dict, ctm: [f64; 6]) -> Result<Option<(PlacementKind, Rect)>> {
    let entry = |key: &str| dict.get(key).map(|obj| doc.resolve(obj)).transpose();
    match entry("Subtype")?.and_then(Object::as_name) {
        Some(b"Image") => Ok(Some((PlacementKind::Image, bounds(ctm, [0., 0., 1., 1.])?))),
        Some(b"Form") => {
            let bbox = entry("BBox")?
                .and_then(Object::as_array)
                .ok_or_else(|| Error::Invalid("missing form /BBox".into()))?;
            let matrix = match entry("Matrix")? {
                None | Some(Object::Null) => IDENTITY,
                Some(obj) => numbers(
                    doc,
                    obj.as_array()
                        .ok_or_else(|| Error::Invalid("invalid form /Matrix".into()))?,
                )?,
            };
            Ok(Some((
                PlacementKind::Form,
                bounds(compose(ctm, matrix), numbers(doc, bbox)?)?,
            )))
        }
        _ => Ok(None),
    }
}

impl Document {
    /// Enumerate page-level image and form `Do` occurrences in drawing order.
    pub fn placements(&self, page: usize) -> Result<Vec<Placement>> {
        self.placements_in(page, &self.operations(page)?)
    }

    fn placements_in(&self, page: usize, ops: &[Operation]) -> Result<Vec<Placement>> {
        let resources = self.page_resources(page)?;
        let objects = resources
            .get("XObject")
            .map(|obj| self.resolve(obj))
            .transpose()?
            .and_then(Object::as_dict);
        let mut placements = Vec::new();
        let mut ctm = IDENTITY;
        let mut stack = Vec::new();
        for (operation_index, op) in ops.iter().enumerate() {
            match op.operator.as_str() {
                "q" => stack.push(ctm),
                "Q" => {
                    ctm = stack
                        .pop()
                        .ok_or_else(|| Error::Invalid("unmatched Q on page".into()))?
                }
                "cm" => ctm = compose(ctm, numbers(self, &op.operands)?),
                "Do" => {
                    let [Object::Name(name)] = op.operands.as_slice() else {
                        return Err(Error::Invalid("expected a resource name for Do".into()));
                    };
                    let object = objects.and_then(|dict| dict.get(name)).ok_or_else(|| {
                        Error::Invalid(format!(
                            "missing XObject /{}",
                            String::from_utf8_lossy(name)
                        ))
                    })?;
                    let dict = self
                        .resolve(object)?
                        .as_dict()
                        .ok_or_else(|| Error::Invalid("invalid XObject".into()))?;
                    if let Some((kind, bounds)) = geometry(self, dict, ctm)? {
                        placements.push(Placement {
                            occurrence: placements.len(),
                            name: name.clone(),
                            kind,
                            ctm,
                            bounds,
                            operation_index,
                        });
                    }
                }
                _ => {}
            }
        }
        Ok(placements)
    }

    /// Apply a page-space affine transform to one placement. For example,
    /// `[1., 0., 0., 1., dx, dy]` moves it by `(dx, dy)` in page units.
    pub fn transform_placement(
        &mut self,
        page: usize,
        occurrence: usize,
        matrix: [f64; 6],
    ) -> Result<()> {
        self.edit_placement(page, occurrence, |_| Ok(Some(matrix)))
    }

    /// Move and scale one placement to the specified axis-aligned page bounds.
    pub fn set_placement_bounds(
        &mut self,
        page: usize,
        occurrence: usize,
        target: Rect,
    ) -> Result<()> {
        self.edit_placement(page, occurrence, |p| {
            let old = &p.bounds;
            if old.width <= 0. || old.height <= 0. || target.width <= 0. || target.height <= 0. {
                return Err(Error::Invalid(
                    "placement dimensions must be positive".into(),
                ));
            }
            let sx = target.width / old.width;
            let sy = target.height / old.height;
            Ok(Some([
                sx,
                0.,
                0.,
                sy,
                target.x - sx * old.x,
                target.y - sy * old.y,
            ]))
        })
    }

    /// Remove only this draw. Later occurrences shift down by one.
    pub fn delete_placement(&mut self, page: usize, occurrence: usize) -> Result<()> {
        self.edit_placement(page, occurrence, |_| Ok(None))
    }

    fn edit_placement(
        &mut self,
        page: usize,
        occurrence: usize,
        change: impl FnOnce(&Placement) -> Result<Option<[f64; 6]>>,
    ) -> Result<()> {
        let mut ops = self.operations(page)?;
        let placements = self.placements_in(page, &ops)?;
        let p = placements
            .get(occurrence)
            .ok_or_else(|| Error::Invalid("placement index out of range".into()))?;
        let i = p.operation_index;
        if let Some(matrix) = change(p)? {
            // `cm` acts in local coordinates: C * local = page_transform * C.
            let [a, b, c, d, e, f] = p.ctm;
            let det = a * d - b * c;
            if det == 0. || !det.is_finite() {
                return Err(Error::Invalid("non-invertible placement CTM".into()));
            }
            let inverse = [
                d / det,
                -b / det,
                -c / det,
                a / det,
                (c * f - d * e) / det,
                (b * e - a * f) / det,
            ];
            let local = compose(inverse, compose(matrix, p.ctm));
            if !local.into_iter().all(f64::is_finite) {
                return Err(Error::Invalid("non-finite placement transform".into()));
            }
            let draw = ops[i].clone();
            ops.splice(
                i..=i,
                [
                    Operation::new("q", vec![]),
                    Operation::new("cm", local.map(Object::Real).into()),
                    draw,
                    Operation::new("Q", vec![]),
                ],
            );
        } else {
            ops.remove(i);
        }
        self.set_operations(page, &ops)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Stream;

    fn assert_bounds(p: &Placement, expected: [f64; 4]) {
        let b = &p.bounds;
        assert_eq!([b.x, b.y, b.width, b.height], expected);
    }

    #[test]
    fn edits_only_one_draw_even_with_shared_contents_and_resources() -> Result<()> {
        let mut doc = Document::new();
        doc.add_page(300., 300.)?;
        doc.add_page(300., 300.)?;
        let mut image = Dict::new();
        image.insert("Subtype", Object::name("Image"));
        image.insert("Width", 32);
        image.insert("Height", 16);
        let id = doc.add_object(Stream::new(image, vec![]));
        let mut objects = Dict::new();
        objects.insert("Im", id);
        let mut resources = Dict::new();
        resources.insert("XObject", doc.add_object(objects));
        let resources = doc.add_object(resources);
        for page in 0..2 {
            doc.page_dict_mut(page)?.insert("Resources", resources);
        }
        let raw = b"2 0 0 4 10 20 cm q 0 1 -1 0 4 5 cm /Im Do /Im Do Q /Im Do";
        doc.set_page_content(0, raw)?;
        let original = doc.page_content(0)?;
        let contents = doc.page_dict(0)?.get("Contents").unwrap().clone();
        doc.page_dict_mut(1)?.insert("Contents", contents);

        let before = doc.placements(0)?;
        assert_eq!(before[1].kind, PlacementKind::Image);
        assert_eq!(before[1].name, b"Im");
        assert_eq!(before[1].occurrence, 1);
        assert_eq!(before[1].ctm, [0., 4., -2., 0., 18., 40.]);
        assert_bounds(&before[1], [16., 40., 2., 4.]);
        assert_bounds(&before[2], [10., 20., 2., 4.]);

        doc.transform_placement(0, 0, [1., 0., 0., 1., 8., -6.])?;
        assert_eq!(doc.placements(0)?[1].ctm, before[1].ctm);
        doc.set_placement_bounds(0, 1, Rect::new(42., 50., 8., 2.))?;
        let after = doc.placements(0)?;
        assert_bounds(&after[0], [24., 34., 2., 4.]);
        assert_bounds(&after[1], [42., 50., 8., 2.]);
        assert_eq!(after[2].ctm, before[2].ctm);
        doc.delete_placement(0, 1)?;
        let remaining = doc.placements(0)?;
        assert_eq!(remaining.len(), 2);
        assert_eq!(remaining[0].ctm, after[0].ctm);
        assert_eq!(remaining[1].ctm, before[2].ctm);
        assert_eq!(doc.page_content(1)?, original);
        assert_eq!(doc.placements(1)?[0].ctm, before[0].ctm);
        Ok(())
    }

    #[test]
    fn form_bounds_include_matrix_and_nonzero_bbox_origin() -> Result<()> {
        let mut doc = Document::new();
        doc.add_page(300., 300.)?;
        let mut form = Dict::new();
        form.insert("Subtype", Object::name("Form"));
        form.insert(
            "BBox",
            doc.add_object([2, -1, 5, 3].map(Object::Int).to_vec()),
        );
        form.insert("Matrix", [1, 1, -1, 1, 2, 1].map(Object::Int).to_vec());
        let id = doc.add_object(Stream::new(form, vec![]));
        doc.set_resource(0, "XObject", b"F", id.into())?;
        doc.set_page_content(0, b"2 0 0 4 10 20 cm /F Do /F Do")?;
        let items = doc.placements(0)?;
        assert_eq!(items[0].kind, PlacementKind::Form);
        assert_eq!(items[0].ctm, [2., 0., 0., 4., 10., 20.]);
        assert_bounds(&items[0], [12., 28., 14., 28.]);
        doc.set_placement_bounds(0, 0, Rect::new(0., 0., 28., 14.))?;
        let items = doc.placements(0)?;
        assert_bounds(&items[0], [0., 0., 28., 14.]);
        assert_bounds(&items[1], [12., 28., 14., 28.]);
        Ok(())
    }

    #[test]
    fn failed_transforms_leave_content_intact_and_singular_draw_can_be_deleted() -> Result<()> {
        let mut doc = Document::new();
        doc.add_page(100., 100.)?;
        let mut image = Dict::new();
        image.insert("Subtype", Object::name("Image"));
        let id = doc.add_object(Stream::new(image, vec![]));
        doc.set_resource(0, "XObject", b"Im", id.into())?;
        doc.set_page_content(0, b"0 0 0 1 5 6 cm /Im Do")?;
        let original = doc.page_content(0)?;
        assert!(doc.transform_placement(0, 0, IDENTITY).is_err());
        assert!(doc.delete_placement(0, 1).is_err());
        assert_eq!(doc.page_content(0)?, original);
        doc.delete_placement(0, 0)?;
        assert!(doc.placements(0)?.is_empty());
        assert_eq!(doc.operations(0)?[0].operator, "cm");
        Ok(())
    }
}
