use super::*;
use crate::Rect;

enum Initial<'a> {
    Text(&'a str),
    Checkbox(bool),
}

fn array<'a>(doc: &'a Document, dict: &'a Dict, key: &str) -> Result<&'a [Object]> {
    match entry(doc, dict, key)? {
        None => Ok(&[]),
        Some(Object::Array(items)) => Ok(items),
        _ => Err(Error::Invalid(format!("expected /{key} array"))),
    }
}

// Both operations change the form structure, even if the existing field
// values are untouched.
fn editable_fields<'a>(doc: &'a Document, form: &Node<'a>) -> Result<Vec<Field<'a>>> {
    if entry(doc, form.dict, "XFA")?.is_some() {
        return Err(Error::Unsupported("XFA forms".into()));
    }
    if !matches!(
        entry(doc, form.dict, "SigFlags")?,
        None | Some(Object::Int(0))
    ) || entry(doc, doc.catalog()?, "Perms")?.is_some()
    {
        return Err(Error::Unsupported("signed forms".into()));
    }
    let fields = fields(doc, form)?;
    for field in &fields {
        // Check the actual dictionaries as well as inherited field types:
        // some producers put /FT on a separate widget.
        let widgets = field.widgets.iter().map(|w| w.dict);
        for dict in field.ancestors.iter().copied().chain(widgets) {
            if entry(doc, dict, "FT")?.is_some_and(|t| t.is_name("Sig")) {
                return Err(Error::Unsupported("signature fields".into()));
            }
        }
    }
    Ok(fields)
}

impl Document {
    /// Add a single-line text field and return its merged field/widget ID.
    /// The top-level name must be unique, nonempty and contain no periods.
    /// Uses the form's default appearance font or WinAnsi Helvetica.
    pub fn add_text_field(
        &mut self,
        page: usize,
        name: &str,
        rect: Rect,
        value: &str,
    ) -> Result<ObjId> {
        self.add_widget(page, name, rect, Initial::Text(value))
    }

    /// Add a checkbox with `Yes` and `Off` states, returning its merged
    /// field/widget ID. Names follow the same rules as [`Self::add_text_field`].
    pub fn add_checkbox(
        &mut self,
        page: usize,
        name: &str,
        rect: Rect,
        checked: bool,
    ) -> Result<ObjId> {
        self.add_widget(page, name, rect, Initial::Checkbox(checked))
    }

    fn add_widget(
        &mut self,
        page: usize,
        name: &str,
        rect: Rect,
        initial: Initial<'_>,
    ) -> Result<ObjId> {
        if name.trim().is_empty() || name.contains('.') || name.chars().any(char::is_control) {
            return Err(Error::Invalid("invalid top-level field name".into()));
        }
        let bounds = [rect.x, rect.y, rect.x + rect.width, rect.y + rect.height];
        if !bounds.iter().all(|n| n.is_finite()) || bounds[2] <= rect.x || bounds[3] <= rect.y {
            return Err(Error::Invalid("invalid widget rectangle".into()));
        }
        let mut annots = array(self, self.page_dict(page)?, "Annots")?.to_vec();
        let mut widget = Dict::new();
        widget.insert("Type", Object::name("Annot"));
        widget.insert("Subtype", Object::name("Widget"));
        widget.insert("F", 4); // Print
        widget.insert("P", self.page_id(page)?);
        widget.insert("Rect", bounds.map(Object::Real).to_vec());
        widget.insert("T", Object::text(name));
        let mut mk = Dict::new();
        mk.insert("BG", vec![1.into()]);
        mk.insert("BC", vec![0.into()]);
        widget.insert("MK", mk);

        self.transaction(|doc| {
            if acroform(doc)?.is_none() {
                let id = doc.add_object(Dict::new());
                doc.catalog_mut()?.insert("AcroForm", id);
            }
            let form = acroform(doc)?.ok_or_else(|| Error::Invalid("missing /AcroForm".into()))?;
            if editable_fields(doc, &form)?
                .iter()
                .any(|f| f.name.split('.').next() == Some(name))
            {
                return Err(Error::Invalid(format!("duplicate field name {name:?}")));
            }
            let mut roots = array(doc, form.dict, "Fields")?.to_vec();
            let need = matches!(
                entry(doc, form.dict, "NeedAppearances")?,
                Some(Object::Bool(true))
            );
            let at = form.at;
            let value = match initial {
                Initial::Text(value) => {
                    widget.insert("FT", Object::name("Tx"));
                    widget.insert("DV", Object::text(value));
                    value
                }
                Initial::Checkbox(checked) => {
                    let state = if checked { "Yes" } else { "Off" };
                    widget.insert("FT", Object::name("Btn"));
                    widget.insert("DV", Object::name(state));
                    widget.insert("AP", doc.checkbox_appearances(&widget)?);
                    state
                }
            };
            // Link the same indirect object in both trees, detaching shared arrays.
            let id = doc.add_object(widget);
            annots.push(id.into());
            roots.push(id.into());
            doc.page_dict_mut(page)?.insert("Annots", annots);
            at.dict_mut(doc)?.insert("Fields", roots);
            doc.set_field_value(name, value)?;
            if need {
                // A new appearance says nothing about the pre-existing fields.
                at.dict_mut(doc)?.insert("NeedAppearances", true);
            }
            Ok(id)
        })
    }

    fn checkbox_appearances(&mut self, widget: &Dict) -> Result<Dict> {
        let mut states = Dict::new();
        for state in ["Off", "Yes"] {
            let stream = self.widget_appearance(widget, Dict::new(), |ops, w, h| {
                if state == "Yes" {
                    ops.extend([
                        numbers("G", &[0.]),
                        numbers("w", &[0.11 * w.min(h)]),
                        numbers("m", &[0.2 * w, 0.52 * h]),
                        numbers("l", &[0.42 * w, 0.27 * h]),
                        numbers("l", &[0.8 * w, 0.78 * h]),
                        numbers("S", &[]),
                    ]);
                }
                Ok(())
            })?;
            states.insert(state, self.add_object(stream));
        }
        let mut ap = Dict::new();
        ap.insert("N", states);
        Ok(ap)
    }

    /// Paint each current normal widget appearance in page annotation order
    /// and remove the form. Returns the number of widgets painted. Each widget
    /// must be indirect, attached to one page and have a current `/AP/N` (with
    /// `/AS` for state dictionaries). Signatures, XFA, visibility-dependent
    /// widgets and incomplete forms abort the entire edit.
    pub fn flatten_forms(&mut self) -> Result<usize> {
        let form = acroform(self)?;
        let mut remaining = HashSet::new();
        if let Some(form) = &form {
            if matches!(
                entry(self, form.dict, "NeedAppearances")?,
                Some(Object::Bool(true))
            ) {
                return Err(Error::Unsupported(
                    "form needs appearance regeneration".into(),
                ));
            }
            for field in editable_fields(self, form)? {
                if field.kind(self)?.0 == FieldKind::Unknown || field.widgets.is_empty() {
                    return Err(Error::Unsupported(format!(
                        "cannot flatten field {:?}",
                        field.name
                    )));
                }
                for widget in field.widgets {
                    let Some(id) = widget.at.id.filter(|_| widget.at.steps.is_empty()) else {
                        return Err(Error::Unsupported("direct widget dictionary".into()));
                    };
                    remaining.insert(id);
                }
            }
        }

        // Reconcile both trees: every field widget must be drawn exactly once,
        // and an unregistered page widget must never be silently discarded.
        let count = remaining.len();
        let mut edited = self.clone();
        for (page, &page_id) in self.page_ids()?.iter().enumerate() {
            let mut kept = Vec::new();
            let mut ops = Vec::new();
            for annot in array(self, self.page_dict(page)?, "Annots")? {
                let mut at = Address::default();
                let obj = at.follow(self, annot)?;
                if let Object::Dict(widget) = obj
                    && entry(self, widget, "Subtype")?.is_some_and(|s| s.is_name("Widget"))
                {
                    if !at.id.is_some_and(|id| remaining.remove(&id))
                        || widget.get("P").is_some_and(|p| {
                            !matches!(p, Object::Null) && p.as_ref_id() != Some(page_id)
                        })
                    {
                        return Err(Error::Invalid("unmatched or repeated page widget".into()));
                    }
                    let (id, matrix) = normal_appearance(self, widget)?;
                    let name = edited.add_resource(page, "XObject", "PWWidget", id.into())?;
                    ops.extend([
                        numbers("q", &[]),
                        numbers("cm", &matrix),
                        Operation::new("Do", vec![Object::Name(name)]),
                        numbers("Q", &[]),
                    ]);
                } else {
                    kept.push(annot.clone());
                }
            }
            if !ops.is_empty() {
                edited.append_page_content(page, &encode_content(&ops)?)?;
                let leaf = edited
                    .edit_object(page_id)?
                    .as_dict_mut()
                    .ok_or_else(|| Error::Invalid("expected page dictionary".into()))?;
                if kept.is_empty() {
                    leaf.remove("Annots");
                } else {
                    leaf.insert("Annots", kept);
                }
            }
        }
        if !remaining.is_empty() {
            return Err(Error::Invalid(
                "form widget missing from page /Annots".into(),
            ));
        }
        if form.is_some() {
            edited.catalog_mut()?.remove("AcroForm");
            *self = edited;
        }
        Ok(count)
    }
}

fn normal_appearance(doc: &Document, widget: &Dict) -> Result<(ObjId, [f64; 6])> {
    let flags = match entry(doc, widget, "F")? {
        None => 0,
        Some(Object::Int(flags)) => *flags,
        _ => return Err(Error::Invalid("invalid widget flags".into())),
    };
    // Hidden, non-viewable, conditional, or view-dependent widgets cannot
    // safely become unconditional page content.
    if flags & (1 | 2 | 8 | 16 | 32 | 256) != 0 || entry(doc, widget, "OC")?.is_some() {
        return Err(Error::Unsupported(
            "widget visibility or transform flags".into(),
        ));
    }
    let missing = || Error::Invalid("missing or invalid normal widget appearance".into());
    let Some(Object::Dict(ap)) = entry(doc, widget, "AP")? else {
        return Err(missing());
    };
    let mut at = Address::default();
    let mut normal = at.follow(doc, ap.get("N").ok_or_else(missing)?)?;
    if let Object::Dict(states) = normal {
        let state = entry(doc, widget, "AS")?
            .and_then(Object::as_name)
            .ok_or_else(missing)?;
        at = Address::default();
        normal = at.follow(doc, states.get(state).ok_or_else(missing)?)?;
    }
    let stream = normal.as_stream().ok_or_else(missing)?;
    if !entry(doc, &stream.dict, "Subtype")?.is_some_and(|s| s.is_name("Form")) {
        return Err(missing());
    }
    Ok((
        at.id.ok_or_else(missing)?,
        appearance_matrix(doc, widget, &stream.dict)?,
    ))
}

pub(crate) fn appearance_matrix(doc: &Document, widget: &Dict, form: &Dict) -> Result<[f64; 6]> {
    let [left, bottom, right, top] = coordinates(doc, widget, "Rect")?;
    let [x0, y0, x1, y1] = coordinates(doc, form, "BBox")?;
    let [a, b, c, d, e, f] = match entry(doc, form, "Matrix")? {
        Some(_) => coordinates(doc, form, "Matrix")?,
        None => [1., 0., 0., 1., 0., 0.],
    };
    let det = a * d - b * c;
    if x0 == x1 || y0 == y1 || det == 0. || !det.is_finite() {
        return Err(Error::Invalid("degenerate appearance geometry".into()));
    }
    // Do applies /Matrix itself. Fit the axis-aligned enclosure of all four
    // transformed /BBox corners to /Rect, including reflections and shear.
    let fit = |u: f64, v: f64, offset: f64, start: f64, end: f64| {
        let min = (u * x0).min(u * x1) + (v * y0).min(v * y1) + offset;
        let span = (u * (x1 - x0)).abs() + (v * (y1 - y0)).abs();
        let scale = (end - start).abs() / span;
        (scale, start.min(end) - scale * min)
    };
    let (sx, tx) = fit(a, c, e, left, right);
    let (sy, ty) = fit(b, d, f, bottom, top);
    let matrix = [sx, 0., 0., sy, tx, ty];
    if sx <= 0. || sy <= 0. || !matrix.iter().all(|v| v.is_finite()) {
        return Err(Error::Invalid("invalid widget placement".into()));
    }
    Ok(matrix)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_widgets_remain_editable_and_flatten_the_selected_states() -> Result<()> {
        let mut doc = Document::new();
        doc.add_page(300., 300.)?;
        let text_box = Rect::new(20., 70., 120., 22.);
        let check_box = Rect::new(170., 70., 22., 22.);
        let link = doc.add_link(0, Rect::new(0., 0., 40., 10.), "https://example.org")?;
        let text = doc.add_text_field(0, "nom", text_box, "André")?;
        let check = doc.add_checkbox(0, "accept", check_box, false)?;
        let mut doc = Document::from_bytes(&doc.to_bytes()?)?;
        let fields = doc.form_fields()?;
        assert_eq!(fields[0].value.as_deref(), Some("André"));
        assert_eq!(fields[1].value.as_deref(), Some("Off"));
        assert_eq!(fields[1].options, ["Yes"]);
        let form = acroform(&doc)?.unwrap();
        assert_eq!(
            array(&doc, form.dict, "Fields")?,
            [text.into(), check.into()]
        );
        assert_eq!(form.dict.get("NeedAppearances"), Some(&Object::Bool(false)));
        assert!(form.dict.contains_key("DA") && form.dict.contains_key("DR"));
        assert_eq!(
            array(&doc, doc.page_dict(0)?, "Annots")?,
            [link.into(), text.into(), check.into()]
        );
        let widget = doc.get(check)?.as_dict().unwrap();
        assert_eq!(widget.get("P"), Some(&doc.page_id(0)?.into()));
        let (off, _) = normal_appearance(&doc, widget)?;
        doc.set_field_value("nom", "Zoë")?;
        doc.set_field_value("accept", "Yes")?;
        let (on, _) = normal_appearance(&doc, doc.get(check)?.as_dict().unwrap())?;
        assert_ne!(on, off);
        let marked = |id| -> Result<bool> {
            let ops = parse_content(&doc.get(id)?.as_stream().unwrap().decoded()?)?;
            Ok(ops.iter().any(|op| op.operator == "l"))
        };
        assert!(marked(on)? && !marked(off)?);

        assert_eq!(doc.flatten_forms()?, 2);
        let mut flat = Document::from_bytes(&doc.to_bytes()?)?;
        assert!(!flat.catalog()?.contains_key("AcroForm"));
        assert_eq!(array(&flat, flat.page_dict(0)?, "Annots")?, [link.into()]);
        assert!(flat.get(check).is_err() && flat.get(off).is_err());
        let placements = flat.placements(0)?;
        assert_eq!(placements[0].bounds, text_box);
        assert_eq!(placements[1].bounds, check_box);
        assert_eq!(flat.extract_form_text(0, 0)?.trim(), "Zoë");
        let resources = flat.page_resources(0)?;
        let xobjects = resources.get("XObject").unwrap().as_dict().unwrap();
        assert_eq!(xobjects.get(&placements[1].name), Some(&on.into()));
        assert_eq!(flat.flatten_forms()?, 0);
        Ok(())
    }

    #[test]
    fn flattened_bounds_use_all_corners_and_page_annotation_order() -> Result<()> {
        let mut doc = Document::new();
        doc.add_page(300., 300.)?;
        let mut form = Dict::new();
        form.insert("Subtype", Object::name("Form"));
        form.insert("BBox", Object::parse(b"[2 -1 5 3]")?);
        form.insert("Matrix", doc.add_object(Object::parse(b"[1 1 -1 1 2 1]")?));
        let appearance = doc.add_object(Stream::new(form, b"2 0 1 2 re f".as_slice()));
        doc.set_resource(0, "XObject", b"PWWidget1", appearance.into())?;
        doc.set_page_content(0, b"/PWWidget1 Do 2 0 0 3 20 50 cm")?;
        let mut ap = Dict::new();
        ap.insert("N", appearance);
        let mut widget = Dict::new();
        widget.insert("Subtype", Object::name("Widget"));
        widget.insert("AP", doc.add_object(ap));
        widget.insert("Rect", Object::parse(b"[24 35 10 14]")?);
        let first = doc.add_object(widget.clone());
        widget.insert("Rect", Object::parse(b"[50 60 57 67]")?);
        let second = doc.add_object(widget);
        let annots = doc.add_object(vec![first.into(), second.into()]);
        doc.page_dict_mut(0)?.insert("Annots", annots);
        let mut field = Dict::new();
        field.insert("FT", Object::name("Tx"));
        field.insert("T", Object::text("both"));
        field.insert("Kids", vec![second.into(), first.into()]);
        let mut acro = Dict::new();
        acro.insert("Fields", vec![Object::Ref(doc.add_object(field))]);
        doc.catalog_mut()?.insert("AcroForm", acro);

        let mut doc = Document::from_bytes(&doc.to_bytes()?)?;
        let mut signed = doc.clone();
        signed
            .get_mut(second)?
            .as_dict_mut()
            .unwrap()
            .insert("FT", Object::name("Sig"));
        assert!(matches!(signed.flatten_forms(), Err(Error::Unsupported(_))));
        let mut singular = doc.clone();
        singular
            .get_mut(appearance)?
            .as_dict_mut()
            .unwrap()
            .insert("Matrix", Object::parse(b"[1 1 1 1 0 0]")?);
        assert!(singular.flatten_forms().is_err());
        assert_eq!(doc.flatten_forms()?, 2);
        let flat = Document::from_bytes(&doc.to_bytes()?)?;
        assert!(!flat.page_dict(0)?.contains_key("Annots"));
        let draws = flat.placements(0)?;
        assert_eq!(draws[0].bounds, Rect::new(1., 2., 7., 7.));
        assert_ne!(draws[0].name, draws[1].name);
        assert_eq!(draws[1].ctm, [2., 0., 0., 3., 8., 8.]);
        assert_eq!(draws[1].bounds, Rect::new(10., 14., 14., 21.));
        assert_eq!(draws[2].bounds, Rect::new(50., 60., 7., 7.));
        Ok(())
    }

    #[test]
    fn bad_additions_and_partial_flattening_are_atomic() -> Result<()> {
        let rect = Rect::new(5., 5., 20., 20.);
        let mut doc = Document::new();
        doc.add_page(100., 100.)?;
        doc.add_page(100., 100.)?;
        doc.add_checkbox(0, "first", rect, true)?;
        let last = doc.add_checkbox(1, "last", rect, false)?;
        let saved = doc.to_bytes()?;
        let count = doc.objects().len();
        assert!(doc.add_text_field(0, "bad", rect, "漢").is_err());
        assert!(doc.add_text_field(1, "first", rect, "").is_err());
        assert!(doc.add_checkbox(1, "a.b", rect, true).is_err());
        assert!(doc.add_checkbox(2, "bad", rect, true).is_err());
        assert!(
            doc.add_checkbox(0, "bad", Rect::new(1., 2., 0., 3.), true)
                .is_err()
        );
        assert_eq!(doc.objects().len(), count);
        assert_eq!(doc.to_bytes()?, saved);

        for (key, value) in [
            ("AS", Object::name("Unknown")),
            ("AP", Object::Null),
            ("FT", Object::name("Sig")),
            ("F", Object::Int(2)),
        ] {
            let mut bad = Document::from_bytes(&saved)?;
            bad.get_mut(last)?.as_dict_mut().unwrap().insert(key, value);
            let before = bad.to_incremental_bytes()?;
            assert!(bad.flatten_forms().is_err());
            assert_eq!(bad.to_incremental_bytes()?, before);
        }
        doc.page_dict_mut(1)?.remove("Annots");
        let before = doc.to_bytes()?;
        assert!(doc.flatten_forms().is_err());
        assert_eq!(doc.to_bytes()?, before);
        Ok(())
    }
}
