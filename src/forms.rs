use crate::font::FontCodec;
use crate::{
    Dict, Document, Error, ObjId, Object, Operation, Result, Stream, encode_content, parse_content,
};
use std::collections::HashSet;

mod widgets;
pub(crate) use widgets::appearance_matrix;

/// The effective field type, including button subtypes selected by `/Ff`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldKind {
    Text,
    Checkbox,
    Radio,
    PushButton,
    Choice,
    Signature,
    Unknown,
}

/// A terminal AcroForm field. Multiple widgets for the same field share one value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FormField {
    /// Fully qualified name, with partial names separated by dots.
    pub name: String,
    pub kind: FieldKind,
    /// Effective PDF field flags. Bit 0 denotes a read-only field.
    pub flags: u32,
    /// Export value, or newline-separated exports for a multi-selection.
    pub value: Option<String>,
    /// Choice or button exports, using appearance names if no button exports are defined.
    pub options: Vec<String>,
}

const READ_ONLY: u32 = 1;
const MULTILINE: u32 = 1 << 12;
const PASSWORD: u32 = 1 << 13;
const NO_TOGGLE_OFF: u32 = 1 << 14;
const RADIO: u32 = 1 << 15;
const PUSH_BUTTON: u32 = 1 << 16;
const COMBO: u32 = 1 << 17;
const EDIT: u32 = 1 << 18;
const COMB: u32 = 1 << 24;
const IN_UNISON: u32 = 1 << 25;

impl Document {
    /// List terminal fields in AcroForm tree order. A document without a form returns an empty list.
    pub fn form_fields(&self) -> Result<Vec<FormField>> {
        let Some(form) = acroform(self)? else {
            return Ok(Vec::new());
        };
        fields(self, &form)?
            .into_iter()
            .map(|field| field.info(self))
            .collect()
    }

    /// Set a named AcroForm field without flattening its widgets.
    ///
    /// For buttons use an export from [`FormField::options`] or `Off`. For a
    /// choice use an export value or display label; this replaces any prior
    /// selection with a single value. Text appearances require glyphs in the
    /// default appearance font or WinAnsi Helvetica. Failed edits are atomic.
    pub fn set_field_value(&mut self, name: &str, value: &str) -> Result<()> {
        let missing = || Error::Invalid(format!("no AcroForm field named {name:?}"));
        let form = acroform(self)?.ok_or_else(missing)?;
        let mut matches = fields(self, &form)?.into_iter().filter(|f| f.name == name);
        let field = matches.next().ok_or_else(missing)?;
        if matches.next().is_some() {
            return Err(Error::Invalid(format!("ambiguous field name {name:?}")));
        }
        let (kind, flags) = field.kind(self)?;
        if flags & READ_ONLY != 0 {
            return Err(Error::Invalid(format!("field {name:?} is read-only")));
        }

        // Keep the source graph available while writing through a copy-on-write
        // snapshot. A bad font or malformed last widget must not commit half an edit.
        let mut edited = self.clone();
        match kind {
            FieldKind::Checkbox | FieldKind::Radio => {
                field.set_button(self, &mut edited, flags, value)?;
            }
            FieldKind::Text | FieldKind::Choice => {
                let display = if kind == FieldKind::Choice {
                    field.set_choice(self, &mut edited, flags, value)?
                } else {
                    field.set_text(self, &mut edited, flags, value)?
                };
                if !field.widgets.is_empty() {
                    field.appearances(self, &mut edited, &form, flags, &display)?;
                }
            }
            _ => return Err(Error::Unsupported(format!("editing {kind:?} fields"))),
        }
        form.at
            .dict_mut(&mut edited)?
            .insert("NeedAppearances", false);
        *self = edited;
        Ok(())
    }
}

pub(crate) fn entry<'a>(
    doc: &'a Document,
    dict: &'a Dict,
    key: &str,
) -> Result<Option<&'a Object>> {
    Ok(dict
        .get(key)
        .map(|o| doc.resolve(o))
        .transpose()?
        .filter(|o| !matches!(o, Object::Null)))
}

// Most fields are indirect. A direct child must be edited inside the last
// indirect container, which may itself be a /Fields or /Kids array.
#[derive(Clone, Default, Hash, PartialEq, Eq)]
struct Address {
    id: Option<ObjId>,
    steps: Vec<Step>,
}

#[derive(Clone, Hash, PartialEq, Eq)]
enum Step {
    Key(&'static str),
    Index(usize),
}

impl Address {
    fn follow<'a>(&mut self, doc: &'a Document, mut obj: &'a Object) -> Result<&'a Object> {
        for _ in 0..64 {
            let Object::Ref(id) = obj else { return Ok(obj) };
            self.id = Some(*id);
            self.steps.clear();
            obj = doc.get(*id)?;
        }
        Err(Error::Limit("AcroForm reference chain or cycle"))
    }

    fn dict_mut<'a>(&self, doc: &'a mut Document) -> Result<&'a mut Dict> {
        let bad_path = || Error::Invalid("invalid AcroForm path".into());
        let mut obj = match self.id {
            Some(id) => doc.get_mut(id)?,
            None => doc
                .catalog_mut()?
                .get_mut("AcroForm")
                .ok_or_else(bad_path)?,
        };
        for step in &self.steps {
            obj = match (step, obj) {
                (Step::Key(k), Object::Dict(d)) => d.get_mut(k),
                (Step::Index(i), Object::Array(a)) => a.get_mut(*i),
                _ => None,
            }
            .ok_or_else(bad_path)?;
        }
        obj.as_dict_mut().ok_or_else(bad_path)
    }
}

#[derive(Clone)]
struct Node<'a> {
    at: Address,
    dict: &'a Dict,
}

fn acroform(doc: &Document) -> Result<Option<Node<'_>>> {
    let Some(obj) = doc.catalog()?.get("AcroForm") else {
        return Ok(None);
    };
    let mut at = Address::default();
    match at.follow(doc, obj)? {
        Object::Null => Ok(None),
        Object::Dict(dict) => Ok(Some(Node { at, dict })),
        _ => Err(Error::Invalid("expected /AcroForm dictionary".into())),
    }
}

impl<'a> Node<'a> {
    fn children(
        &self,
        doc: &'a Document,
        key: &'static str,
        seen: &mut HashSet<Address>,
    ) -> Result<Vec<Self>> {
        let Some(obj) = self.dict.get(key) else {
            return Ok(Vec::new());
        };
        let mut array = self.at.clone();
        array.steps.push(Step::Key(key));
        let items = match array.follow(doc, obj)? {
            Object::Null => return Ok(Vec::new()),
            Object::Array(items) => items,
            _ => return Err(Error::Invalid(format!("expected /{key} array"))),
        };
        if items.len() > 100_000 - seen.len() {
            return Err(Error::Limit("AcroForm nodes"));
        }
        let mut result = Vec::new();
        for (i, obj) in items.iter().enumerate() {
            let mut at = array.clone();
            at.steps.push(Step::Index(i));
            match at.follow(doc, obj)? {
                Object::Dict(dict) => {
                    if !seen.insert(at.clone()) {
                        return Err(Error::Invalid("cycle or repeated AcroForm node".into()));
                    }
                    result.push(Node { at, dict });
                }
                Object::Null => (),
                _ => return Err(Error::Invalid(format!("invalid /{key} entry"))),
            }
        }
        Ok(result)
    }

    fn is_widget(&self) -> bool {
        self.dict
            .get("Subtype")
            .is_some_and(|s| s.is_name("Widget"))
            || self.dict.contains_key("Rect")
            || self.dict.contains_key("AP")
    }
}

struct Field<'a> {
    name: String,
    at: Address,
    ancestors: Vec<&'a Dict>,
    widgets: Vec<Node<'a>>,
}

fn fields<'a>(doc: &'a Document, form: &Node<'a>) -> Result<Vec<Field<'a>>> {
    // Follow only the downward tree. /Parent normally points back to an
    // ancestor and need not be trusted to compute inheritance.
    let mut seen = HashSet::new();
    let mut pending: Vec<_> = form
        .children(doc, "Fields", &mut seen)?
        .into_iter()
        .rev()
        .map(|node| (node, String::new(), Vec::new()))
        .collect();
    let mut result = Vec::new();
    while let Some((node, mut name, mut ancestors)) = pending.pop() {
        if ancestors.len() >= 64 {
            return Err(Error::Limit("AcroForm field depth"));
        }
        if let Some(part) = entry(doc, node.dict, "T")?
            .and_then(Object::as_text)
            .filter(|s| !s.is_empty())
        {
            if !name.is_empty() {
                name.push('.');
            }
            name.push_str(&part);
        }
        ancestors.push(node.dict);
        let mut widgets = Vec::new();
        let mut branch = false;
        for kid in node.children(doc, "Kids", &mut seen)?.into_iter().rev() {
            if kid.is_widget() && !kid.dict.contains_key("T") && !kid.dict.contains_key("Kids") {
                widgets.push(kid);
            } else {
                branch = true;
                pending.push((kid, name.clone(), ancestors.clone()));
            }
        }
        if branch && !widgets.is_empty() {
            // Continuing down just the field branches would lose these widgets.
            return Err(Error::Invalid("mixed field and widget /Kids".into()));
        }
        if !branch {
            if widgets.is_empty() && node.is_widget() {
                widgets.push(node.clone());
            }
            widgets.reverse();
            result.push(Field {
                name,
                at: node.at,
                ancestors,
                widgets,
            });
        }
    }
    Ok(result)
}

impl<'a> Field<'a> {
    fn attr(&self, doc: &'a Document, key: &str) -> Result<Option<&'a Object>> {
        for dict in self.ancestors.iter().rev() {
            if let Some(value) = entry(doc, dict, key)? {
                return Ok(Some(value));
            }
        }
        Ok(None)
    }

    fn kind(&self, doc: &Document) -> Result<(FieldKind, u32)> {
        let flags = self.attr(doc, "Ff")?.and_then(Object::as_i64).unwrap_or(0) as u32;
        let kind = match self.attr(doc, "FT")?.and_then(Object::as_name) {
            Some(b"Tx") => FieldKind::Text,
            Some(b"Ch") => FieldKind::Choice,
            Some(b"Btn") if flags & PUSH_BUTTON != 0 => FieldKind::PushButton,
            Some(b"Btn") if flags & RADIO != 0 => FieldKind::Radio,
            Some(b"Btn") => FieldKind::Checkbox,
            Some(b"Sig") => FieldKind::Signature,
            _ => FieldKind::Unknown,
        };
        Ok((kind, flags))
    }

    fn info(self, doc: &Document) -> Result<FormField> {
        let (kind, flags) = self.kind(doc)?;
        let raw = self.attr(doc, "V")?;
        let mut value = match raw {
            Some(Object::Name(bytes)) => Some(String::from_utf8_lossy(bytes).into_owned()),
            Some(Object::Array(items)) => {
                let mut values = Vec::new();
                for item in items {
                    if let Some(s) = doc.resolve(item)?.as_text() {
                        values.push(s);
                    }
                }
                Some(values.join("\n"))
            }
            _ => raw.and_then(Object::as_text),
        };
        let mut options = Vec::new();
        match kind {
            FieldKind::Choice => {
                options = self
                    .choices(doc)?
                    .into_iter()
                    .map(|(export, _)| export)
                    .collect();
            }
            FieldKind::Checkbox | FieldKind::Radio => {
                let mut seen = HashSet::new();
                let mut selected = None;
                for button in self.buttons(doc)? {
                    let active = entry(doc, self.widgets[button.widget].dict, "AS")?
                        .is_some_and(|s| s.is_name(&button.state));
                    if raw.map_or(active, |v| v.is_name(&button.state))
                        && (active || selected.is_none())
                    {
                        selected = Some(button.export.clone());
                    }
                    if seen.insert(button.export.clone()) {
                        options.push(button.export);
                    }
                }
                value = selected.or(value);
            }
            _ => (),
        }
        Ok(FormField {
            name: self.name,
            kind,
            flags,
            value,
            options,
        })
    }

    fn choices(&self, doc: &Document) -> Result<Vec<(String, String)>> {
        let items = self
            .attr(doc, "Opt")?
            .and_then(Object::as_array)
            .unwrap_or_default();
        let text = |o: &Object| {
            doc.resolve(o)?
                .as_text()
                .ok_or_else(|| Error::Invalid("invalid choice option".into()))
        };
        items
            .iter()
            .map(|item| match doc.resolve(item)? {
                Object::Array(pair) if pair.len() == 2 => Ok((text(&pair[0])?, text(&pair[1])?)),
                other => {
                    let label = text(other)?;
                    Ok((label.clone(), label))
                }
            })
            .collect()
    }

    fn set_choice(
        &self,
        doc: &Document,
        edited: &mut Document,
        flags: u32,
        value: &str,
    ) -> Result<String> {
        let choices = self.choices(doc)?;
        let selected = choices
            .iter()
            .position(|(export, _)| export == value)
            .or_else(|| choices.iter().position(|(_, label)| label == value));
        let field = self.at.dict_mut(edited)?;
        if let Some(i) = selected {
            let (export, label) = &choices[i];
            field.insert("V", Object::text(export));
            field.insert("I", vec![Object::Int(i as i64)]);
            if flags & COMBO == 0 {
                field.insert("TI", i as i64);
            }
            Ok(label.clone())
        } else if flags & (COMBO | EDIT) == (COMBO | EDIT) {
            field.insert("V", Object::text(value));
            field.remove("I");
            Ok(value.into())
        } else {
            Err(Error::Invalid(format!(
                "no choice {value:?} for {:?}",
                self.name
            )))
        }
    }

    fn set_text(
        &self,
        doc: &Document,
        edited: &mut Document,
        flags: u32,
        value: &str,
    ) -> Result<String> {
        let length = value.chars().count();
        if self
            .attr(doc, "MaxLen")?
            .and_then(Object::as_i64)
            .is_some_and(|n| n > 0 && length as i64 > n)
        {
            return Err(Error::Invalid(format!(
                "field {:?} exceeds /MaxLen",
                self.name
            )));
        }
        let field = self.at.dict_mut(edited)?;
        field.insert("V", Object::text(value));
        field.remove("RV");
        if flags & PASSWORD != 0 {
            Ok("*".repeat(length))
        } else {
            let text = value
                .replace("\r\n", "\n")
                .replace('\r', "\n")
                .replace('\t', " ");
            Ok(if flags & MULTILINE != 0 {
                text
            } else {
                text.replace('\n', " ")
            })
        }
    }
}

struct Button {
    widget: usize,
    state: Vec<u8>,
    export: String,
}

impl Field<'_> {
    fn buttons(&self, doc: &Document) -> Result<Vec<Button>> {
        let exports = self
            .attr(doc, "Opt")?
            .and_then(Object::as_array)
            .unwrap_or_default();
        let mut buttons = Vec::new();
        for (widget, node) in self.widgets.iter().enumerate() {
            let Some(Object::Dict(ap)) = entry(doc, node.dict, "AP")? else {
                continue;
            };
            let Some(Object::Dict(states)) = entry(doc, ap, "N")? else {
                continue;
            };
            let label = exports
                .get(widget)
                .map(|o| doc.resolve(o))
                .transpose()?
                .and_then(Object::as_text);
            for (state, _) in states.iter().filter(|(k, _)| *k != b"Off") {
                buttons.push(Button {
                    widget,
                    state: state.to_vec(),
                    export: label
                        .clone()
                        .unwrap_or_else(|| String::from_utf8_lossy(state).into_owned()),
                });
            }
        }
        Ok(buttons)
    }

    fn set_button(
        &self,
        doc: &Document,
        edited: &mut Document,
        flags: u32,
        value: &str,
    ) -> Result<()> {
        let buttons = self.buttons(doc)?;
        let radio = flags & RADIO != 0;
        let selected = if value == "Off" {
            None
        } else if let Some(button) = buttons
            .iter()
            .find(|b| b.export == value)
            .or_else(|| buttons.iter().find(|b| b.state == value.as_bytes()))
        {
            Some(button)
        } else if !radio
            && matches!(
                value.to_ascii_lowercase().as_str(),
                "no" | "false" | "off" | "0"
            )
        {
            None
        } else if !radio
            && matches!(
                value.to_ascii_lowercase().as_str(),
                "yes" | "true" | "on" | "1"
            )
            && !buttons.is_empty()
            && buttons.iter().all(|b| b.state == buttons[0].state)
        {
            buttons.first()
        } else {
            return Err(Error::Invalid(format!(
                "unknown button state {value:?} for {:?}",
                self.name
            )));
        };
        if radio && flags & NO_TOGGLE_OFF != 0 && selected.is_none() {
            return Err(Error::Invalid("radio group cannot be cleared".into()));
        }
        let state = selected.map_or(b"Off".as_slice(), |b| &b.state);
        self.at.dict_mut(edited)?.insert("V", Object::name(state));
        // /V is a PDF name, not the optional /Opt export string. /AS lives
        // on each annotation and must match one of its own appearance keys.
        let mut states = vec![b"Off".as_slice(); self.widgets.len()];
        if let Some(selected) = selected {
            for button in &buttons {
                if (!radio || button.widget == selected.widget) && button.state == selected.state
                    || radio && flags & IN_UNISON != 0 && button.export == selected.export
                {
                    states[button.widget] = &button.state;
                }
            }
        }
        for (node, state) in self.widgets.iter().zip(states) {
            node.at.dict_mut(edited)?.insert("AS", Object::name(state));
        }
        Ok(())
    }
}

fn numbers(operator: &str, args: &[f64]) -> Operation {
    Operation::new(operator, args.iter().copied().map(Object::Real).collect())
}

struct TextStyle {
    codec: FontCodec,
    name: Vec<u8>,
    size: f64,
    color: Operation,
    align: i64,
    multiline: bool,
    cells: Option<usize>,
}

impl Field<'_> {
    fn appearances(
        &self,
        doc: &Document,
        edited: &mut Document,
        form: &Node<'_>,
        flags: u32,
        display: &str,
    ) -> Result<()> {
        let inherited = |key: &str| -> Result<_> {
            match self.attr(doc, key)? {
                Some(obj) => Ok(Some(obj)),
                None => entry(doc, form.dict, key),
            }
        };
        let align = inherited("Q")?.and_then(Object::as_i64).unwrap_or(0);
        let da = inherited("DA")?
            .and_then(Object::as_bytes)
            .unwrap_or_default();
        let mut name = Vec::new();
        let mut size = 0.;
        let mut color = numbers("g", &[0.]);
        for op in parse_content(da).unwrap_or_default() {
            match (op.operator.as_str(), op.operands.as_slice()) {
                ("Tf", [Object::Name(font), n]) => {
                    name.clone_from(font);
                    size = n.as_f64().unwrap_or(0.).max(0.);
                }
                ("g", [_]) | ("rg", [_, _, _]) | ("k", [_, _, _, _])
                    if op.operands.iter().all(|o| o.as_f64().is_some()) =>
                {
                    color = op
                }
                _ => (),
            }
        }

        let dr = entry(doc, form.dict, "DR")?.and_then(Object::as_dict);
        let fonts = match dr {
            Some(dr) => entry(doc, dr, "Font")?.and_then(Object::as_dict),
            None => None,
        };
        let existing = dr
            .zip(fonts.and_then(|f| f.get(&name)))
            .and_then(|(dr, font)| {
                let codec = FontCodec::load(doc, dr, &name).ok()?;
                for line in display.split('\n') {
                    codec.encode(line).ok()?;
                }
                Some((codec, font.clone()))
            });
        let (codec, font) = if let Some(existing) = existing {
            existing
        } else {
            // Keep the fallback available to future edits in other viewers,
            // as well as to the self-contained appearance streams below.
            let mut dr = dr.cloned().unwrap_or_default();
            let mut fonts = fonts.cloned().unwrap_or_default();
            name = b"Helv".to_vec();
            let mut suffix = 0;
            while fonts.contains_key(&name) {
                suffix += 1;
                name = format!("Helv{suffix}").into_bytes();
            }
            let mut font = Dict::new();
            font.insert("Type", Object::name("Font"));
            font.insert("Subtype", Object::name("Type1"));
            font.insert("BaseFont", Object::name("Helvetica"));
            font.insert("Encoding", Object::name("WinAnsiEncoding"));
            let font = edited.add_object(font);
            fonts.insert(&name, font);
            dr.insert("Font", fonts);
            let codec = FontCodec::load(edited, &dr, &name)?;
            form.at.dict_mut(edited)?.insert("DR", dr);
            let tf = Operation::new("Tf", vec![Object::name(&name), size.into()]);
            let appearance = Object::String(encode_content(&[tf, color.clone()])?);
            if !form.dict.contains_key("DA") && self.attr(doc, "DA")?.is_none() {
                form.at.dict_mut(edited)?.insert("DA", appearance);
            } else {
                self.at.dict_mut(edited)?.insert("DA", appearance);
            }
            (codec, Object::Ref(font))
        };
        let mut fonts = Dict::new();
        fonts.insert(&name, font);
        let mut resources = Dict::new();
        resources.insert("Font", fonts);
        let cells = if flags & (COMB | MULTILINE | PASSWORD) == COMB {
            self.attr(doc, "MaxLen")?
                .and_then(Object::as_i64)
                .and_then(|n| usize::try_from(n).ok())
                .filter(|&n| n > 0)
        } else {
            None
        };
        let style = TextStyle {
            codec,
            name,
            size,
            color,
            align,
            multiline: flags & MULTILINE != 0,
            cells,
        };
        for widget in &self.widgets {
            let stream = doc.widget_appearance(widget.dict, resources.clone(), |ops, w, h| {
                style.draw_text(ops, display, w, h)
            })?;
            let mut ap = entry(doc, widget.dict, "AP")?
                .and_then(Object::as_dict)
                .cloned()
                .unwrap_or_default();
            ap.insert("N", edited.add_object(stream));
            let dict = widget.at.dict_mut(edited)?;
            dict.insert("AP", ap);
            dict.remove("AS");
        }
        Ok(())
    }
}

impl TextStyle {
    fn runs(&self, text: &str, width: f64, size: f64) -> Result<Vec<Vec<u8>>> {
        if self.cells.is_some() {
            return text
                .chars()
                .map(|c| self.codec.encode(c.encode_utf8(&mut [0; 4])))
                .collect();
        }
        if !self.multiline {
            return Ok(vec![self.codec.encode(text)?]);
        }
        let mut lines = Vec::new();
        for paragraph in text.split('\n') {
            let mut line = Vec::new();
            let mut advance = 0.;
            for word in paragraph.split_inclusive(' ') {
                let bytes = self.codec.encode(word)?;
                let length = self.codec.width(&bytes) * size;
                if !line.is_empty() && advance + length > width {
                    lines.push(std::mem::take(&mut line));
                    advance = 0.;
                }
                line.extend(bytes);
                advance += length;
            }
            lines.push(line);
        }
        Ok(lines)
    }
}

impl Document {
    // Text and button appearances share the widget's local coordinate system,
    // background and border. Each stream carries its own resources.
    fn widget_appearance(
        &self,
        widget: &Dict,
        resources: Dict,
        paint: impl FnOnce(&mut Vec<Operation>, f64, f64) -> Result<()>,
    ) -> Result<Stream> {
        let [x0, y0, x1, y1] = coordinates(self, widget, "Rect")?;
        let mut w = (x1 - x0).abs();
        let mut h = (y1 - y0).abs();
        if !w.is_finite() || !h.is_finite() || w <= 0. || h <= 0. {
            return Err(Error::Invalid("invalid widget /Rect".into()));
        }
        let mut form = Dict::new();
        form.insert("Type", Object::name("XObject"));
        form.insert("Subtype", Object::name("Form"));
        form.insert("FormType", 1);
        form.insert("Resources", resources);
        let mk = entry(self, widget, "MK")?.and_then(Object::as_dict);
        let rotation = mk
            .and_then(|d| d.get("R"))
            .and_then(Object::as_i64)
            .unwrap_or(0)
            .rem_euclid(360);
        let matrix = match rotation {
            90 => Some([0., 1., -1., 0., w, 0.]),
            180 => Some([-1., 0., 0., -1., w, h]),
            270 => Some([0., -1., 1., 0., 0., h]),
            _ => None,
        };
        if let Some(matrix) = matrix {
            form.insert("Matrix", matrix.map(Object::Real).to_vec());
            if rotation != 180 {
                std::mem::swap(&mut w, &mut h);
            }
        }
        form.insert("BBox", [0., 0., w, h].map(Object::Real).to_vec());
        let mut ops = vec![numbers("q", &[])];
        if let Some(mk) = mk {
            for (key, fill) in [("BG", true), ("BC", false)] {
                let Some(color) = entry(self, mk, key)?.and_then(Object::as_array) else {
                    continue;
                };
                if !color.iter().all(|v| v.as_f64().is_some()) {
                    continue;
                }
                let operator = match color.len() {
                    1 => "g",
                    3 => "rg",
                    4 => "k",
                    _ => continue,
                };
                if fill {
                    ops.push(Operation::new(operator, color.to_vec()));
                    ops.push(numbers("re", &[0., 0., w, h]));
                    ops.push(numbers("f", &[]));
                } else {
                    let bw = entry(self, widget, "BS")?
                        .and_then(Object::as_dict)
                        .and_then(|d| d.get("W"))
                        .and_then(Object::as_f64)
                        .unwrap_or(1.);
                    if bw > 0. && bw < w.min(h) {
                        ops.push(Operation::new(operator.to_uppercase(), color.to_vec()));
                        ops.push(numbers("w", &[bw]));
                        ops.push(numbers("re", &[bw / 2., bw / 2., w - bw, h - bw]));
                        ops.push(numbers("S", &[]));
                    }
                }
            }
        }
        paint(&mut ops, w, h)?;
        ops.push(numbers("Q", &[]));
        Ok(Stream::new(form, encode_content(&ops)?))
    }
}

pub(crate) fn coordinates<const N: usize>(
    doc: &Document,
    dict: &Dict,
    key: &str,
) -> Result<[f64; N]> {
    let invalid = || Error::Invalid(format!("invalid appearance /{key}"));
    let values = entry(doc, dict, key)?
        .and_then(Object::as_array)
        .filter(|a| a.len() == N)
        .ok_or_else(invalid)?;
    let mut result = [0.; N];
    for (n, value) in result.iter_mut().zip(values) {
        *n = doc
            .resolve(value)?
            .as_f64()
            .filter(|n| n.is_finite())
            .ok_or_else(invalid)?;
    }
    Ok(result)
}

impl TextStyle {
    fn draw_text(&self, ops: &mut Vec<Operation>, text: &str, w: f64, h: f64) -> Result<()> {
        let pad = 2_f64.min(w.min(h) / 8.);
        let width = w - 2. * pad;
        let height = h - 2. * pad;
        let mut size = if self.size > 0. {
            self.size
        } else {
            (height / 1.2).min(12.)
        };
        let runs = self.runs(text, width, size)?;
        let cell_width = self.cells.map(|n| w / n as f64);
        if self.size == 0. {
            let longest = runs.iter().map(|b| self.codec.width(b)).fold(0., f64::max);
            if longest > 0. {
                size = size.min(cell_width.unwrap_or(width) / longest);
            }
            if self.multiline {
                size = size.min(height / (1.2 * runs.len() as f64));
            }
        }
        ops.extend([
            Operation::new("BMC", vec![Object::name("Tx")]),
            numbers("re", &[pad, pad, width, height]),
            numbers("W", &[]),
            numbers("n", &[]),
            numbers("BT", &[]),
            Operation::new("Tf", vec![Object::name(&self.name), size.into()]),
            self.color.clone(),
        ]);
        let mut y = if self.multiline {
            h - pad - size
        } else {
            h / 2. - size * 0.35
        };
        let align = match self.align {
            1 => 0.5,
            2 => 1.,
            _ => 0.,
        };
        let first_cell =
            (self.cells.unwrap_or(0).saturating_sub(runs.len()) as f64 * align).floor();
        for (i, bytes) in runs.into_iter().enumerate() {
            let advance = size * self.codec.width(&bytes);
            let x = match cell_width {
                Some(cell) => (first_cell + i as f64 + 0.5) * cell - advance / 2.,
                None => pad + (width - advance).max(0.) * align,
            };
            ops.push(numbers("Tm", &[1., 0., 0., 1., x, y]));
            ops.push(Operation::new("Tj", vec![Object::String(bytes)]));
            if self.multiline {
                y -= 1.2 * size;
            }
        }
        ops.extend([numbers("ET", &[]), numbers("EMC", &[])]);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dict(bytes: &[u8]) -> Dict {
        Object::parse(bytes).unwrap().as_dict().unwrap().clone()
    }

    fn normal<'a>(doc: &'a Document, widget: &'a Dict) -> Result<&'a Stream> {
        let ap = doc.resolve(widget.get("AP").unwrap())?.as_dict().unwrap();
        let id = ap.get("N").unwrap().as_ref_id().unwrap();
        Ok(doc.get(id)?.as_stream().unwrap())
    }

    #[test]
    fn inherited_text_round_trips_with_an_appearance_per_widget() -> Result<()> {
        let mut doc = Document::new();
        let page = doc.add_page(300., 300.)?;
        let parent = doc.add_object(dict(
            b"<< /T (order) /FT /Tx /Ff 4096 /MaxLen 32 /V (old) /Q 2 /DA (/F1 9 Tf 0 0 1 rg) >>",
        ));
        let mut field = dict(b"<< /T (note) >>");
        field.insert("Parent", parent);
        let child = doc.add_object(field);
        let mut widget = dict(b"<< /Subtype /Widget /Rect [20 30 170 90] >>");
        widget.insert("Parent", child);
        let left = doc.add_object(widget.clone());
        widget.insert("Rect", Object::parse(b"[220 60 280 210]")?);
        widget.insert("MK", dict(b"<< /R 90 >>"));
        let right = doc.add_object(widget);
        let annots = vec![Object::Ref(left), Object::Ref(right)];
        doc.page_dict_mut(page)?.insert("Annots", annots.clone());
        doc.get_mut(child)?
            .as_dict_mut()
            .unwrap()
            .insert("Kids", annots);
        doc.get_mut(parent)?
            .as_dict_mut()
            .unwrap()
            .insert("Kids", vec![Object::Ref(child)]);
        let mut form = dict(
            b"<< /NeedAppearances true /DA (/Other 0 Tf) /DR << /Font << /F1
            << /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>
            >> >> >>",
        );
        form.insert("Fields", vec![Object::Ref(parent)]);
        let form = doc.add_object(form);
        doc.catalog_mut()?.insert("AcroForm", form);

        let fields = doc.form_fields()?;
        assert_eq!(fields.len(), 1);
        assert_eq!(fields[0].name, "order.note");
        assert_eq!(fields[0].kind, FieldKind::Text);
        assert_eq!(fields[0].flags, MULTILINE);
        assert_eq!(fields[0].value.as_deref(), Some("old"));
        assert!(doc.set_field_value("order.note", &"a".repeat(33)).is_err());
        let text = "Café (A)\\B\nline 2";
        doc.set_field_value("order.note", text)?;
        let doc = Document::from_bytes(&doc.to_bytes()?)?;
        assert_eq!(doc.form_fields()?[0].value.as_deref(), Some(text));
        assert_eq!(
            doc.get(form)?.as_dict().unwrap().get("NeedAppearances"),
            Some(&Object::Bool(false))
        );
        assert_eq!(
            doc.get(parent)?.as_dict().unwrap().get("V"),
            Some(&Object::text("old"))
        );
        for id in [left, right] {
            let ap = normal(&doc, doc.get(id)?.as_dict().unwrap())?;
            assert!(ap.dict.get("Subtype").unwrap().is_name("Form"));
            assert_eq!(ap.dict.contains_key("Matrix"), id == right);
            let resources = ap.dict.get("Resources").unwrap().as_dict().unwrap();
            let codec = FontCodec::load(&doc, resources, b"F1")?;
            let ops = parse_content(&ap.decoded()?)?;
            let tf = ops.iter().find(|op| op.operator == "Tf").unwrap();
            assert!(tf.operands[0].is_name("F1"));
            assert_eq!(tf.operands[1].as_f64(), Some(9.));
            assert!(ops.iter().any(|op| op.operator == "rg"));
            let lines: Vec<_> = ops
                .iter()
                .filter(|op| op.operator == "Tj")
                .map(|op| codec.decode(op.operands[0].as_bytes().unwrap()))
                .collect();
            assert_eq!(lines.join("\n"), text);
        }
        Ok(())
    }

    #[test]
    fn choice_uses_export_for_value_and_display_label_for_appearance() -> Result<()> {
        let mut doc = Document::new();
        let mut form = Dict::new();
        let fields = doc.add_object(Object::parse(
            b"[
            << /FT /Ch /T (city) /Rect [0 0 90 24] /Subtype /Widget
               /Opt [(Oslo) [(LON) (London)]] /V (Oslo) /I [0] >>
            << /FT /Ch /T (custom) /Ff 393216 /Opt [(a)] /I [0] >>
        ]",
        )?);
        form.insert("Fields", fields);
        doc.catalog_mut()?.insert("AcroForm", form);
        assert_eq!(doc.form_fields()?[0].options, ["Oslo", "LON"]);
        assert!(doc.set_field_value("city", "Rome").is_err());
        doc.set_field_value("city", "London")?;
        doc.set_field_value("custom", "typed")?;
        let fields = doc.get(fields)?.as_array().unwrap();
        let city = fields[0].as_dict().unwrap();
        assert_eq!(city.get("V"), Some(&Object::text("LON")));
        assert_eq!(city.get("I"), Some(&Object::parse(b"[1]")?));
        let ap = normal(&doc, city)?;
        let ops = parse_content(&ap.decoded()?)?;
        assert!(
            ops.iter()
                .any(|op| op.operator == "Tj" && op.operands == [Object::string("London")])
        );
        let custom = fields[1].as_dict().unwrap();
        assert_eq!(custom.get("V"), Some(&Object::text("typed")));
        assert!(!custom.contains_key("I"));
        Ok(())
    }

    #[test]
    fn buttons_use_their_own_on_states_and_synchronize_siblings() -> Result<()> {
        let mut doc = Document::new();
        let mut form = Dict::new();
        let blank = doc.add_object(Stream::new(Dict::new(), Vec::new()));
        let mut button = |state: &str| {
            let mut states = Dict::new();
            states.insert("Off", blank);
            states.insert(state, blank);
            let mut ap = Dict::new();
            ap.insert("N", doc.add_object(states));
            let mut widget = dict(b"<< /Subtype /Widget /AS /Off >>");
            widget.insert("AP", doc.add_object(ap));
            doc.add_object(widget)
        };
        let checkbox = button("Agreed");
        let a = button("0");
        let b = button("1");
        let check = doc.get_mut(checkbox)?.as_dict_mut().unwrap();
        check.insert("FT", Object::name("Btn"));
        check.insert("T", Object::text("agree"));
        let mut radio = dict(b"<< /T (delivery) /FT /Btn /Ff 49152 /Opt [(pickup) (post)] >>");
        radio.insert("Kids", vec![Object::Ref(a), Object::Ref(b)]);
        let group = doc.add_object(radio);
        form.insert("Fields", vec![Object::Ref(checkbox), Object::Ref(group)]);
        doc.catalog_mut()?.insert("AcroForm", form);
        let fields = doc.form_fields()?;
        assert_eq!(fields[0].kind, FieldKind::Checkbox);
        assert_eq!(fields[1].kind, FieldKind::Radio);
        assert_eq!(fields[1].options, ["pickup", "post"]);
        doc.set_field_value("agree", "true")?;
        doc.set_field_value("delivery", "pickup")?;
        doc.set_field_value("delivery", "post")?;
        assert!(doc.set_field_value("delivery", "Off").is_err());
        assert!(doc.set_field_value("delivery", "invalid").is_err());
        assert_eq!(doc.form_fields()?[1].value.as_deref(), Some("post"));
        for (id, key, expected) in [
            (checkbox, "V", "Agreed"),
            (checkbox, "AS", "Agreed"),
            (group, "V", "1"),
            (a, "AS", "Off"),
            (b, "AS", "1"),
        ] {
            assert_eq!(
                doc.get(id)?.as_dict().unwrap().get(key),
                Some(&Object::name(expected))
            );
        }
        doc.set_field_value("agree", "Off")?;
        assert_eq!(doc.form_fields()?[0].value.as_deref(), Some("Off"));
        Ok(())
    }

    #[test]
    fn failed_widget_edit_is_atomic_and_inherited_read_only_is_enforced() -> Result<()> {
        let mut doc = Document::new();
        assert!(doc.form_fields()?.is_empty());
        doc.catalog_mut()?.insert(
            "AcroForm",
            dict(
                b"<< /Fields [
            << /T (group) /FT /Tx /Ff 1 /Kids [<< /T (locked) >>] >>
            << /T (bad) /FT /Tx /V (original) /Kids [
                << /Subtype /Widget /Rect [0 0 100 30] >> << /Subtype /Widget /Rect [0] >>
            ] >>
        ] >>",
            ),
        );
        let original = doc.catalog()?.clone();
        let count = doc.objects().len();
        assert!(doc.set_field_value("group.locked", "changed").is_err());
        assert!(doc.set_field_value("bad", "changed").is_err());
        assert_eq!(doc.catalog()?, &original);
        assert_eq!(doc.objects().len(), count);
        Ok(())
    }

    #[test]
    fn cyclic_kids_and_reference_chains_are_bounded() -> Result<()> {
        let mut doc = Document::new();
        let node = doc.add_object(dict(b"<< /T (loop) /FT /Tx >>"));
        doc.get_mut(node)?
            .as_dict_mut()
            .unwrap()
            .insert("Kids", vec![Object::Ref(node)]);
        let mut form = Dict::new();
        form.insert("Fields", vec![Object::Ref(node)]);
        doc.catalog_mut()?.insert("AcroForm", form);
        assert!(doc.form_fields().is_err());
        assert!(doc.set_field_value("loop", "x").is_err());
        *doc.get_mut(node)? = Object::Ref(node);
        assert!(doc.form_fields().is_err());
        Ok(())
    }
}
