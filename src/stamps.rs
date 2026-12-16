use crate::{Dict, Document, Error, Object, Operation, Rect, Result, Stream, encode_content};

impl Document {
    /// Stamp the visible contents of `source_page` as a vector Form XObject.
    /// The rotated crop is stretched to fill `bounds` in unrotated destination
    /// coordinates. `opacity` is in 0..=1. A background stamp paints first.
    /// Annotations are excluded. The source and destination may be the same page.
    pub fn stamp_page(
        &mut self,
        page: usize,
        source_page: usize,
        bounds: Rect,
        opacity: f64,
        background: bool,
    ) -> Result<()> {
        if !(0.0..=1.0).contains(&opacity) {
            return Err(Error::Invalid("stamp opacity must be in 0..=1".into()));
        }
        let parts = content_parts(self, page)?;
        let underlay = background.then(|| parts.to_vec());
        let [l, b, r, t] = corners(self.crop_box(source_page)?)?;
        let [ml, mb, mr, mt] = corners(self.media_box(source_page)?)?;
        let bbox = [l.max(ml), b.max(mb), r.min(mr), t.min(mt)];
        let matrix = stamp_matrix(bbox, self.rotation(source_page)?, bounds)?;

        // Snapshot resources before registering the form, especially for self-stamps.
        let mut form = Dict::new();
        form.insert("Type", Object::name("XObject"));
        form.insert("Subtype", Object::name("Form"));
        form.insert("BBox", bbox.map(Object::Real).to_vec());
        form.insert("Resources", self.page_resources(source_page)?);

        // Composite once at the requested opacity, even when source marks overlap
        // or set their own alpha. Retain the page group's color space and knockout.
        let mut group = match self
            .page_dict(source_page)?
            .get("Group")
            .map(|value| self.resolve(value))
            .transpose()?
        {
            Some(Object::Dict(dict)) => dict.clone(),
            None | Some(Object::Null) => Dict::new(),
            _ => return Err(Error::Invalid("invalid stamp source /Group".into())),
        };
        group.insert("S", Object::name("Transparency"));
        group.insert("I", true);
        form.insert("Group", group);
        let form = Stream::compressed(form, &self.page_content(source_page)?)?;

        self.transaction(|doc| {
            let id = doc.add_object(form);
            let name = doc.add_resource(page, "XObject", "PWStamp", id.into())?;
            let mut state = Dict::new();
            state.insert("Type", Object::name("ExtGState"));
            state.insert("ca", opacity);
            state.insert("CA", opacity);
            let alpha = doc.add_resource(page, "ExtGState", "PWAlpha", state.into())?;
            let draw = encode_content(&[
                Operation::new("cm", matrix.map(Object::Real).to_vec()),
                Operation::new("gs", vec![Object::Name(alpha)]),
                Operation::new("Do", vec![Object::Name(name)]),
            ])?;
            if let Some(mut parts) = underlay {
                let bytes = [b"q\n".as_slice(), &draw, b"Q\n"].concat();
                let id = doc.add_object(Stream::new(Dict::new(), bytes));
                parts.insert(0, id.into());
                doc.page_dict_mut(page)?.insert("Contents", parts);
                Ok(())
            } else {
                doc.append_page_content(page, &draw)
            }
        })
    }
}

// Check the destination without decoding or rewriting any existing streams.
fn content_parts(doc: &Document, page: usize) -> Result<&[Object]> {
    let Some(value) = doc.page_dict(page)?.get("Contents") else {
        return Ok(&[]);
    };
    let parts = match doc.resolve(value)? {
        Object::Null => return Ok(&[]),
        Object::Array(parts) => parts.as_slice(),
        _ => std::slice::from_ref(value),
    };
    for part in parts {
        if part.as_ref_id().is_none() || doc.resolve(part)?.as_stream().is_none() {
            return Err(Error::Invalid(
                "expected stream references in /Contents".into(),
            ));
        }
    }
    Ok(parts)
}

fn corners(rect: Rect) -> Result<[f64; 4]> {
    let right = rect.x + rect.width;
    let top = rect.y + rect.height;
    let values = [rect.x, rect.y, right, top];
    if !values.into_iter().all(f64::is_finite) || right <= rect.x || top <= rect.y {
        return Err(Error::Invalid("invalid stamp rectangle".into()));
    }
    Ok(values)
}

fn stamp_matrix([l, b, r, t]: [f64; 4], rotation: i32, bounds: Rect) -> Result<[f64; 6]> {
    let [x, y, ..] = corners(bounds)?;
    let (w, h) = if matches!(rotation, 90 | 270) {
        (t - b, r - l)
    } else {
        (r - l, t - b)
    };
    let (sx, sy) = (bounds.width / w, bounds.height / h);
    if ![sx, sy].into_iter().all(|s| s.is_finite() && s > 0.) {
        return Err(Error::Invalid("empty or invalid stamp crop".into()));
    }
    // /Rotate is clockwise. Translate the rotated crop's lower left to (x, y).
    Ok(match rotation {
        0 => [sx, 0., 0., sy, x - sx * l, y - sy * b],
        90 => [0., -sy, sx, 0., x - sx * b, y + sy * r],
        180 => [-sx, 0., 0., -sy, x + sx * r, y + sy * t],
        270 => [0., sy, -sx, 0., x + sx * t, y - sy * l],
        _ => {
            return Err(Error::Invalid(
                "stamp rotation must be a multiple of 90".into(),
            ));
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PlacementKind;

    #[test]
    fn rotated_crop_stamp_preserves_text_and_isolates_foreground() -> Result<()> {
        let mut doc = Document::new();
        doc.add_page(400., 400.)?;
        doc.add_page(200., 100.)?;
        doc.set_page_content(0, b"2 0 0 2 10 10 cm")?;
        doc.draw_text(1, "Proof", 15., 30., 12.)?;
        doc.set_crop_box(1, Rect::new(10., 20., 100., 40.))?;
        doc.rotate_page(1, 90)?;
        let bounds = Rect::new(7., 13., 80., 300.);
        doc.stamp_page(0, 1, bounds, 0.4, false)?;
        doc.remove_page(1)?;

        let doc = Document::from_bytes(&doc.to_bytes()?)?;
        let stamp = &doc.placements(0)?[0];
        assert_eq!(stamp.kind, PlacementKind::Form);
        assert_eq!(stamp.bounds, bounds);
        assert_eq!(stamp.ctm, [0., -3., 2., 0., -33., 343.]);
        assert_eq!(doc.extract_form_text(0, 0)?, "Proof");
        let resources = doc.page_resources(0)?;
        let ops = doc.operations(0)?;
        let gs = ops.iter().find(|op| op.operator == "gs").unwrap();
        let states = resources.get("ExtGState").unwrap().as_dict().unwrap();
        let state = states
            .get(gs.operands[0].as_name().unwrap())
            .unwrap()
            .as_dict()
            .unwrap();
        assert_eq!(state.get("CA"), Some(&Object::Real(0.4)));
        assert_eq!(state.get("ca"), Some(&Object::Real(0.4)));
        Ok(())
    }

    #[test]
    fn self_stamp_snapshots_resources_and_prepends_to_private_contents() -> Result<()> {
        let mut doc = Document::new();
        doc.add_page(100., 100.)?;
        doc.add_page(100., 100.)?;
        let path = doc.add_object(Stream::new(Dict::new(), b"0 0 10 20 re".as_slice()));
        let fill = doc.add_object(Stream::new(Dict::new(), b"f".as_slice()));
        let parts = vec![Object::Ref(path), Object::Ref(fill)];
        let shared = doc.add_object(parts.clone());
        for page in 0..2 {
            doc.page_dict_mut(page)?.insert("Contents", shared);
        }
        let original = doc.page_content(0)?;
        let resources = doc.page_resources(0)?;
        doc.stamp_page(0, 0, Rect::new(2., 3., 50., 50.), 1., true)?;
        assert_eq!(doc.page_content(1)?, original);
        assert_eq!(doc.get(shared)?.as_array(), Some(parts.as_slice()));
        let ops = doc.operations(0)?;
        let order: Vec<_> = ops.iter().map(|op| op.operator.as_str()).collect();
        assert_eq!(order, ["q", "cm", "gs", "Do", "Q", "re", "f"]);
        let updated = doc.page_resources(0)?;
        let objects = updated.get("XObject").unwrap().as_dict().unwrap();
        let form = doc
            .resolve(objects.get(&doc.placements(0)?[0].name).unwrap())?
            .as_stream()
            .unwrap();
        assert_eq!(form.decoded()?, original);
        assert_eq!(form.dict.get("Resources"), Some(&Object::Dict(resources)));
        Ok(())
    }

    #[test]
    fn invalid_stamps_leave_no_partial_objects() -> Result<()> {
        let mut doc = Document::new();
        doc.add_page(100., 100.)?;
        doc.add_page(100., 100.)?;
        let bounds = Rect::new(0., 0., 30., 40.);
        let count = doc.objects().len();
        assert!(doc.stamp_page(0, 1, bounds, f64::NAN, false).is_err());
        assert!(
            doc.stamp_page(0, 1, Rect::new(0., 0., 0., 1.), 1., true)
                .is_err()
        );
        doc.page_dict_mut(1)?.insert("Rotate", 45);
        assert!(doc.stamp_page(0, 1, bounds, 1., false).is_err());
        doc.page_dict_mut(1)?.insert("Rotate", 0);
        doc.page_dict_mut(0)?
            .insert("Contents", vec![Object::Int(42)]);
        assert!(doc.stamp_page(0, 1, bounds, 0.5, true).is_err());
        doc.page_dict_mut(0)?.remove("Contents");
        doc.page_dict_mut(0)?
            .insert("Resources", Object::parse(b"<</ExtGState 42>>")?);
        let before = doc.to_bytes()?;
        assert!(doc.stamp_page(0, 1, bounds, 0.5, false).is_err());
        assert_eq!(doc.to_bytes()?, before);
        assert_eq!(doc.objects().len(), count);
        Ok(())
    }
}
