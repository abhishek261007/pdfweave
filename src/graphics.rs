//! Drawing in unrotated PDF page coordinates, with the origin at the bottom left.

use crate::font::{FontCodec, win_ansi_encode};
use crate::{Dict, Document, Error, ObjId, Object, Operation, Result, Stream, encode_content};
use std::{collections::BTreeSet, io::Write};
use ttf_parser::{Face, Permissions, name_id};

/// A lower-left corner and two positive extents, in page units.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Rect {
    pub const fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    fn bounds(self) -> Result<[f64; 4]> {
        let right = self.x + self.width;
        let top = self.y + self.height;
        let bounds = [self.x, self.y, right, top];
        if !bounds.iter().all(|n| n.is_finite()) || right <= self.x || top <= self.y {
            return Err(Error::Invalid(
                "expected a finite rectangle with positive extents".into(),
            ));
        }
        Ok(bounds)
    }

    fn path(self) -> Operation {
        Operation::new("re", numbers([self.x, self.y, self.width, self.height]))
    }
}

/// DeviceRGB color. Each component ranges from 0.0 to 1.0, inclusive.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Color {
    pub r: f64,
    pub g: f64,
    pub b: f64,
}

impl Color {
    pub const BLACK: Self = Self::rgb(0., 0., 0.);
    pub const WHITE: Self = Self::rgb(1., 1., 1.);
    pub const RED: Self = Self::rgb(1., 0., 0.);
    pub const GREEN: Self = Self::rgb(0., 1., 0.);
    pub const BLUE: Self = Self::rgb(0., 0., 1.);
    pub const YELLOW: Self = Self::rgb(1., 1., 0.);

    pub const fn rgb(r: f64, g: f64, b: f64) -> Self {
        Self { r, g, b }
    }

    pub const fn rgb8(r: u8, g: u8, b: u8) -> Self {
        Self::rgb(r as f64 / 255., g as f64 / 255., b as f64 / 255.)
    }

    pub(crate) fn components(self) -> Result<Vec<Object>> {
        let rgb = [self.r, self.g, self.b];
        if !rgb.iter().all(|c| (0.0..=1.0).contains(c)) {
            return Err(Error::Invalid("RGB components must be in 0..=1".into()));
        }
        Ok(numbers(rgb))
    }
}

/// The 14 standard PDF fonts, or a Type 0 font from [`Document::embed_ttf`].
/// The Latin standard fonts use WinAnsi. Symbol and ZapfDingbats take Unicode
/// symbols (for example, `Ω` and `✓`), not raw character codes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Font {
    #[default]
    Helvetica,
    HelveticaBold,
    HelveticaOblique,
    HelveticaBoldOblique,
    TimesRoman,
    TimesBold,
    TimesItalic,
    TimesBoldItalic,
    Courier,
    CourierBold,
    CourierOblique,
    CourierBoldOblique,
    Symbol,
    ZapfDingbats,
    /// A font object in this document. Reuse the handle on any of its pages.
    Embedded(ObjId),
}

/// A native PDF text style. The default is 12-unit black Helvetica.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TextStyle {
    pub font: Font,
    pub size: f64,
    pub color: Color,
}

impl TextStyle {
    pub const fn new(font: Font, size: f64) -> Self {
        Self {
            font,
            size,
            color: Color::BLACK,
        }
    }

    pub const fn with_color(mut self, color: Color) -> Self {
        self.color = color;
        self
    }
}

impl Default for TextStyle {
    fn default() -> Self {
        Self::new(Font::Helvetica, 12.)
    }
}

fn numbers<const N: usize>(values: [f64; N]) -> Vec<Object> {
    values.into_iter().map(Object::Real).collect()
}

fn stroke_ops(color: Color, width: f64) -> Result<[Operation; 2]> {
    if !width.is_finite() || width < 0. {
        return Err(Error::Invalid(
            "expected a finite, nonnegative stroke width".into(),
        ));
    }
    Ok([
        Operation::new("RG", color.components()?),
        Operation::new("w", numbers([width])),
    ])
}

impl Document {
    /// Draw black Helvetica, positioning the first baseline at `(x, y)`.
    pub fn draw_text(&mut self, page: usize, text: &str, x: f64, y: f64, size: f64) -> Result<()> {
        self.draw_text_styled(page, text, x, y, TextStyle::new(Font::Helvetica, size))
    }

    /// Draw selectable text at `(x, y)`. LF and CRLF move the baseline down by
    /// 1.2 times the font size. Unsupported characters produce an error.
    pub fn draw_text_styled(
        &mut self,
        page: usize,
        text: &str,
        x: f64,
        y: f64,
        style: TextStyle,
    ) -> Result<()> {
        let leading = style.size * 1.2;
        if !x.is_finite() || !y.is_finite() || !leading.is_finite() || style.size <= 0. {
            return Err(Error::Invalid(
                "expected finite text coordinates and a positive font size".into(),
            ));
        }
        let color = style.color.components()?;
        self.page_id(page)?;
        if text.lines().all(str::is_empty) {
            return Ok(());
        }

        // Encode every line before changing the page, including its resources.
        let resource = style.font.resource();
        let lines = style.font.encode_lines(self, &resource, text)?;
        let name = self.drawing_font(page, resource)?;
        let mut ops = vec![
            Operation::new("BT", vec![]),
            Operation::new("rg", color),
            Operation::new("Tf", vec![Object::Name(name), style.size.into()]),
            Operation::new("Tm", numbers([1., 0., 0., 1., x, y])),
        ];
        for (i, bytes) in lines.into_iter().enumerate() {
            if i != 0 {
                ops.push(Operation::new("Td", numbers([0., -leading])));
            }
            if !bytes.is_empty() {
                ops.push(Operation::new("Tj", vec![Object::String(bytes)]));
            }
        }
        ops.push(Operation::new("ET", vec![]));
        self.append_page_content(page, &encode_content(&ops)?)
    }

    /// Embed a standalone TrueType font and draw a single block in black.
    /// For multiple blocks, use [`Self::embed_ttf`] once and reuse its font.
    pub fn draw_text_ttf(
        &mut self,
        page: usize,
        text: &str,
        x: f64,
        y: f64,
        size: f64,
        data: &[u8],
    ) -> Result<()> {
        self.page_id(page)?;
        if text.lines().all(str::is_empty) {
            return self.draw_text(page, text, x, y, size);
        }
        self.transaction(|doc| {
            let font = doc.embed_ttf(data, text)?;
            doc.draw_text_styled(page, text, x, y, TextStyle::new(font, size))
        })
    }

    /// Stroke a line segment. A zero width means a device hairline.
    pub fn draw_line(
        &mut self,
        page: usize,
        from: (f64, f64),
        to: (f64, f64),
        color: Color,
        width: f64,
    ) -> Result<()> {
        let [rgb, width] = stroke_ops(color, width)?;
        let ops = [
            rgb,
            width,
            Operation::new("m", numbers([from.0, from.1])),
            Operation::new("l", numbers([to.0, to.1])),
            Operation::new("S", vec![]),
        ];
        self.append_page_content(page, &encode_content(&ops)?)
    }

    /// Stroke, fill, or simultaneously fill and stroke a rectangle. The stroke
    /// is `(color, width)` and is centered on the rectangle boundary.
    pub fn draw_rect(
        &mut self,
        page: usize,
        rect: Rect,
        stroke: Option<(Color, f64)>,
        fill: Option<Color>,
    ) -> Result<()> {
        rect.bounds()?;
        let paint = match (stroke, fill) {
            (Some(_), Some(_)) => "B",
            (Some(_), None) => "S",
            (None, Some(_)) => "f",
            (None, None) => return Err(Error::Invalid("rectangle needs a stroke or fill".into())),
        };
        let mut ops = Vec::new();
        if let Some((color, width)) = stroke {
            ops.extend(stroke_ops(color, width)?);
        }
        if let Some(color) = fill {
            ops.push(Operation::new("rg", color.components()?));
        }
        ops.push(rect.path());
        ops.push(Operation::new(paint, vec![]));
        self.append_page_content(page, &encode_content(&ops)?)
    }

    /// Add a borderless link. Supply an ASCII URI with any spaces and non-ASCII
    /// bytes percent-encoded. Returns the indirect annotation object.
    pub fn add_link(&mut self, page: usize, rect: Rect, uri: &str) -> Result<ObjId> {
        if uri.is_empty() || !uri.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(Error::Invalid(
                "expected a nonempty, percent-encoded ASCII URI".into(),
            ));
        }
        let mut action = Dict::new();
        action.insert("S", Object::name("URI"));
        action.insert("URI", Object::string(uri));
        let mut link = annotation("Link", rect.bounds()?);
        link.insert("A", action);
        link.insert("Border", vec![0.into(), 0.into(), 0.into()]);
        self.attach_annotation(page, link, None)
    }

    /// Add a closed, yellow sticky note with Unicode contents.
    pub fn add_sticky_note(&mut self, page: usize, rect: Rect, contents: &str) -> Result<ObjId> {
        let mut note = annotation("Text", rect.bounds()?);
        note.insert("F", 4 | 8 | 16); // Print, NoZoom, NoRotate
        note.insert("Name", Object::name("Note"));
        note.insert("C", Color::YELLOW.components()?);
        note.insert("Contents", Object::text(contents));
        note.insert("Open", false);
        self.attach_annotation(page, note, None)
    }

    /// Add an editable highlight over a horizontal span, with a translucent
    /// normal appearance so viewers can display it without synthesizing one.
    pub fn add_highlight(&mut self, page: usize, rect: Rect, color: Color) -> Result<ObjId> {
        let [left, bottom, right, top] = rect.bounds()?;
        self.highlight_quads(
            page,
            rect,
            &[[left, top, right, top, left, bottom, right, bottom]],
            color,
        )
    }

    pub(crate) fn highlight_quads(
        &mut self,
        page: usize,
        rect: Rect,
        quads: &[[f64; 8]],
        color: Color,
    ) -> Result<ObjId> {
        let mut highlight = annotation("Highlight", rect.bounds()?);
        // Acrobat's text markup convention: upper edge, then lower edge.
        highlight.insert(
            "QuadPoints",
            quads.iter().copied().flat_map(numbers).collect::<Vec<_>>(),
        );
        let rgb = color.components()?;
        highlight.insert("C", rgb.clone());
        highlight.insert("CA", 0.4);

        let mut blend = Dict::new();
        blend.insert("BM", Object::name("Multiply"));
        blend.insert("ca", 0.4);
        let mut states = Dict::new();
        states.insert("Highlight", blend);
        let mut resources = Dict::new();
        resources.insert("ExtGState", states);
        let mut form = Dict::new();
        form.insert("Type", Object::name("XObject"));
        form.insert("Subtype", Object::name("Form"));
        form.insert("BBox", numbers([0., 0., rect.width, rect.height]));
        form.insert("Resources", resources);
        let mut ops = vec![
            Operation::new("gs", vec![Object::name("Highlight")]),
            Operation::new("rg", rgb),
        ];
        for q in quads {
            for i in [0, 2, 6, 4] {
                let point = numbers([q[i] - rect.x, q[i + 1] - rect.y]);
                ops.push(Operation::new(if i == 0 { "m" } else { "l" }, point));
            }
            ops.push(Operation::new("h", vec![]));
        }
        ops.push(Operation::new("f", vec![]));
        let appearance = Stream::new(form, encode_content(&ops)?);
        self.attach_annotation(page, highlight, Some(appearance))
    }

    fn attach_annotation(
        &mut self,
        page: usize,
        mut annot: Dict,
        appearance: Option<Stream>,
    ) -> Result<ObjId> {
        // An indirect /Annots array may be shared by several pages.
        let replacement = match self.page_dict(page)?.get("Annots") {
            Some(Object::Array(_)) => None,
            other => match other.map(|a| self.resolve(a)).transpose()? {
                None | Some(Object::Null) => Some(Vec::new()),
                Some(Object::Array(items)) => Some(items.clone()),
                _ => return Err(Error::Invalid("page /Annots is not an array".into())),
            },
        };
        annot.insert("P", self.page_id(page)?);
        if let Some(stream) = appearance {
            let mut ap = Dict::new();
            ap.insert("N", self.add_object(stream));
            annot.insert("AP", ap);
        }
        let id = self.add_object(annot);
        let leaf = self.edit_leaf(page)?;
        if let Some(refs) = replacement {
            leaf.insert("Annots", refs);
        }
        if let Some(Object::Array(refs)) = leaf.get_mut("Annots") {
            refs.push(id.into());
        }
        Ok(id)
    }
}

fn annotation(subtype: &str, bounds: [f64; 4]) -> Dict {
    let mut d = Dict::new();
    d.insert("Type", Object::name("Annot"));
    d.insert("Subtype", Object::name(subtype));
    d.insert("Rect", numbers(bounds));
    d.insert("F", 4); // Print
    d
}

impl Font {
    /// Whether this drawing font can encode the supplied text in `doc`.
    pub fn can_encode(self, doc: &Document, text: &str) -> bool {
        self.encode_lines(doc, &self.resource(), text).is_ok()
    }

    pub(crate) fn resource(self) -> Object {
        let base = match self {
            Font::Helvetica => "Helvetica",
            Font::HelveticaBold => "Helvetica-Bold",
            Font::HelveticaOblique => "Helvetica-Oblique",
            Font::HelveticaBoldOblique => "Helvetica-BoldOblique",
            Font::TimesRoman => "Times-Roman",
            Font::TimesBold => "Times-Bold",
            Font::TimesItalic => "Times-Italic",
            Font::TimesBoldItalic => "Times-BoldItalic",
            Font::Courier => "Courier",
            Font::CourierBold => "Courier-Bold",
            Font::CourierOblique => "Courier-Oblique",
            Font::CourierBoldOblique => "Courier-BoldOblique",
            Font::Symbol => "Symbol",
            Font::ZapfDingbats => "ZapfDingbats",
            Font::Embedded(id) => return Object::Ref(id),
        };

        let mut d = Dict::new();
        d.insert("Type", Object::name("Font"));
        d.insert("Subtype", Object::name("Type1"));
        d.insert("BaseFont", Object::name(base));
        if !matches!(self, Font::Symbol | Font::ZapfDingbats) {
            d.insert("Encoding", Object::name("WinAnsiEncoding"));
        }
        Object::Dict(d)
    }

    pub(crate) fn encode_lines(
        self,
        doc: &Document,
        resource: &Object,
        text: &str,
    ) -> Result<Vec<Vec<u8>>> {
        match self {
            Font::Embedded(id) => {
                if !doc
                    .get(id)?
                    .as_dict()
                    .and_then(|d| d.get("Subtype"))
                    .is_some_and(|s| s.is_name("Type0"))
                {
                    return Err(Error::Invalid(format!("{id} is not a Type 0 font")));
                }
            }
            Font::Symbol | Font::ZapfDingbats => {}
            _ => return text.lines().map(win_ansi_encode).collect(),
        }
        // Share the editor's symbol tables and reverse ToUnicode mapping,
        // even before the first page references this font.
        let mut fonts = Dict::new();
        fonts.insert("F", resource.clone());
        let mut resources = Dict::new();
        resources.insert("Font", fonts);
        let codec = FontCodec::load(doc, &resources, b"F")?;
        text.lines().map(|line| codec.encode(line)).collect()
    }
}

impl Document {
    pub(crate) fn drawing_font(&mut self, page: usize, font: Object) -> Result<Vec<u8>> {
        let resources = self.page_resources(page)?;
        let fonts = resources
            .get("Font")
            .map(|f| self.resolve(f))
            .transpose()?
            .and_then(Object::as_dict);
        // Only reuse an exact match: a matching /BaseFont alone can mask
        // a custom encoding, different glyph widths or a replacement program.
        if let Some(fonts) = fonts {
            for (key, entry) in fonts.iter() {
                let matches = match font {
                    Object::Ref(_) => entry == &font,
                    _ => self.resolve(entry).ok() == Some(&font),
                };
                if matches {
                    return Ok(key.to_vec());
                }
            }
        }
        let id = font.as_ref_id().unwrap_or_else(|| self.add_object(font));
        self.add_resource(page, "Font", "F", id.into())
    }

    /// Embed a standalone, horizontal TrueType font. Pass all characters that
    /// will be used for drawing or replacement, in any order. Only the character
    /// maps and widths are limited to this set; the font program is embedded whole.
    ///
    /// Each Unicode scalar is mapped independently. This does not perform font
    /// fallback, kerning, bidirectional layout or complex-script shaping.
    pub fn embed_ttf(&mut self, data: &[u8], characters: &str) -> Result<Font> {
        if data.starts_with(b"ttcf") {
            return Err(Error::Unsupported(
                "extract a standalone TrueType font from the collection first".into(),
            ));
        }
        let face =
            Face::parse(data, 0).map_err(|e| Error::Invalid(format!("TrueType font: {e}")))?;
        if face.tables().glyf.is_none() {
            return Err(Error::Unsupported("expected TrueType glyf outlines".into()));
        }
        if face.permissions() == Some(Permissions::Restricted)
            || (face.tables().os2.is_some() && !face.is_outline_embedding_allowed())
        {
            return Err(Error::Unsupported(
                "font restricts outline embedding".into(),
            ));
        }

        let chars: BTreeSet<_> = characters.lines().flat_map(str::chars).collect();
        if chars.is_empty() {
            return Err(Error::Invalid(
                "provide at least one character to map".into(),
            ));
        }
        if chars.len() > usize::from(u16::MAX) {
            return Err(Error::Limit(
                "more than 65535 distinct characters in one font",
            ));
        }
        let scale = 1000. / f64::from(face.units_per_em());
        // Distinct scalars may use the same glyph (e.g. space and NBSP).
        // Assigning CIDs separately from GIDs keeps extraction lossless.
        let mut cid_to_gid = vec![0, 0]; // CID 0 is .notdef
        let mut map = Vec::with_capacity(chars.len());
        let mut widths = Vec::with_capacity(chars.len());
        for (cid, ch) in (1u16..=u16::MAX).zip(chars) {
            let glyph = face
                .glyph_index(ch)
                .filter(|g| g.0 != 0 && g.0 < face.number_of_glyphs())
                .ok_or_else(|| {
                    Error::Unsupported(format!(
                        "font has no glyph for U+{:04X} ({ch:?})",
                        ch as u32
                    ))
                })?;
            let advance = face
                .glyph_hor_advance(glyph)
                .ok_or_else(|| Error::Invalid("missing TrueType horizontal metrics".into()))?;
            cid_to_gid.extend_from_slice(&glyph.0.to_be_bytes());
            widths.push(Object::Int((f64::from(advance) * scale).round() as i64));
            map.push((cid, ch));
        }

        let mut file = Dict::new();
        file.insert("Length1", data.len() as i64);
        let program = Stream::compressed(file, data)?;
        let unicode = Stream::compressed(Dict::new(), &to_unicode(&map)?)?;
        let glyphs = Stream::compressed(Dict::new(), &cid_to_gid)?;
        let name = face
            .names()
            .into_iter()
            .filter(|n| n.name_id == name_id::POST_SCRIPT_NAME)
            .filter_map(|n| n.to_string())
            .find(|s| {
                !s.is_empty()
                    && s.bytes()
                        .all(|b| b.is_ascii_graphic() && !b"[](){}<>/%".contains(&b))
            })
            .unwrap_or_else(|| "PdfWeaveTrueType".into());
        let mut descriptor = font_descriptor(&face, &name, scale);
        descriptor.insert("FontFile2", self.add_object(program));

        let mut system = Dict::new();
        system.insert("Registry", Object::string("Adobe"));
        system.insert("Ordering", Object::string("Identity"));
        system.insert("Supplement", 0);
        let mut cid = Dict::new();
        cid.insert("Type", Object::name("Font"));
        cid.insert("Subtype", Object::name("CIDFontType2"));
        cid.insert("BaseFont", Object::name(&name));
        cid.insert("CIDSystemInfo", system);
        cid.insert("FontDescriptor", self.add_object(descriptor));
        cid.insert("CIDToGIDMap", self.add_object(glyphs));
        cid.insert("W", vec![1.into(), Object::Array(widths)]);

        let mut font = Dict::new();
        font.insert("Type", Object::name("Font"));
        font.insert("Subtype", Object::name("Type0"));
        font.insert("BaseFont", Object::name(name));
        font.insert("Encoding", Object::name("Identity-H"));
        font.insert("DescendantFonts", vec![Object::Ref(self.add_object(cid))]);
        font.insert("ToUnicode", self.add_object(unicode));
        Ok(Font::Embedded(self.add_object(font)))
    }
}

fn font_descriptor(face: &Face<'_>, name: &str, scale: f64) -> Dict {
    let scaled = |v: i16| (f64::from(v) * scale).round() as i32;
    let bbox = face.global_bounding_box();
    let mut flags = 4; // Symbolic: the character set is not limited to Latin.
    if face.is_monospaced() {
        flags |= 1;
    }
    if face.is_italic() || face.is_oblique() {
        flags |= 64;
    }
    let mut d = Dict::new();
    d.insert("Type", Object::name("FontDescriptor"));
    d.insert("FontName", Object::name(name));
    d.insert("Flags", flags);
    d.insert(
        "FontBBox",
        vec![
            scaled(bbox.x_min).into(),
            scaled(bbox.y_min).into(),
            scaled(bbox.x_max).into(),
            scaled(bbox.y_max).into(),
        ],
    );
    d.insert("ItalicAngle", f64::from(face.italic_angle()));
    d.insert("Ascent", scaled(face.ascender()));
    d.insert("Descent", scaled(face.descender()));
    d.insert(
        "CapHeight",
        scaled(face.capital_height().unwrap_or_else(|| face.ascender())),
    );
    d.insert("StemV", if face.is_bold() { 120 } else { 80 });
    d
}

fn to_unicode(map: &[(u16, char)]) -> Result<Vec<u8>> {
    let mut out = b"/CIDInit /ProcSet findresource begin\n12 dict begin\nbegincmap\n\
        /CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n\
        /CMapName /Adobe-Identity-UCS def\n/CMapType 2 def\n1 begincodespacerange\n\
        <0000> <FFFF>\nendcodespacerange\n"
        .to_vec();
    for chunk in map.chunks(100) {
        writeln!(out, "{} beginbfchar", chunk.len())?;
        for &(code, ch) in chunk {
            write!(out, "<{code:04X}> <")?;
            for unit in ch.encode_utf16(&mut [0; 2]) {
                write!(out, "{unit:04X}")?;
            }
            out.extend_from_slice(b">\n");
        }
        out.extend_from_slice(b"endbfchar\n");
    }
    out.extend_from_slice(b"endcmap\nCMapName currentdict /CMap defineresource pop\nend\nend\n");
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_text_and_paths_survive_an_existing_transform() -> Result<()> {
        let mut doc = Document::new();
        let page = doc.add_page(300., 300.)?;
        doc.set_page_content(page, b"2 0 0 2 10 10 cm")?;
        let old = Object::parse(
            b"<</Type/Font/Subtype/Type1/BaseFont/Helvetica/Encoding/MacRomanEncoding>>",
        )?;
        doc.set_resource(page, "Font", b"F1", old.clone())?;
        doc.draw_text(page, "Café (€)\\\r\nSecond", 5., 200., 10.)?;
        doc.draw_text(page, "Again", 5., 160., 14.)?;
        let style = TextStyle::new(Font::TimesBoldItalic, 16.).with_color(Color::BLUE);
        doc.draw_text_styled(page, "Blue", 5., 130., style)?;
        doc.draw_line(page, (1., 2.), (15., 20.), Color::RED, 0.5)?;
        doc.draw_rect(
            page,
            Rect::new(5., 6., 7., 8.),
            Some((Color::BLACK, 1.)),
            Some(Color::WHITE),
        )?;
        let doc = Document::from_bytes(&doc.to_bytes()?)?;
        let runs = doc.text_runs(page)?;
        assert_eq!(runs[0].text, "Café (€)\\");
        assert_eq!((runs[0].x, runs[0].y, runs[1].y), (5., 200., 188.));
        assert_eq!(runs[0].font, runs[2].font);
        assert_ne!(runs[0].font, runs[3].font);
        let resources = doc.page_resources(page)?;
        let fonts = resources.get("Font").unwrap().as_dict().unwrap();
        assert_eq!(fonts.get("F1"), Some(&old));
        assert_eq!(fonts.len(), 3);
        let ops = doc.operations(page)?;
        assert!(ops.contains(&Operation::new("rg", numbers([0., 0., 1.]))));
        assert!(ops.contains(&Operation::new("l", numbers([15., 20.]))));
        assert!(
            ops.windows(2)
                .any(|pair| pair[0].operator == "re" && pair[1].operator == "B")
        );
        Ok(())
    }

    #[test]
    fn standard_symbol_fonts_use_builtin_codes_and_extract_as_unicode() -> Result<()> {
        let mut doc = Document::new();
        let page = doc.add_page(200., 200.)?;
        doc.draw_text_styled(page, "Ω≤∞", 10., 120., TextStyle::new(Font::Symbol, 12.))?;
        doc.draw_text_styled(
            page,
            "✓➾",
            10.,
            100.,
            TextStyle::new(Font::ZapfDingbats, 12.),
        )?;
        let ops = doc.operations(page)?;
        let shown: Vec<_> = ops
            .iter()
            .filter(|op| op.operator == "Tj")
            .map(|op| op.operands[0].as_bytes().unwrap())
            .collect();
        assert_eq!(shown, [b"W\xa3\xa5".as_slice(), b"\x33\xfe"]);
        assert_eq!(doc.extract_text(page)?, "Ω≤∞\n✓➾");
        Ok(())
    }

    #[test]
    fn annotations_preserve_shared_arrays_and_unicode_notes() -> Result<()> {
        let mut doc = Document::new();
        doc.add_page(300., 300.)?;
        doc.add_page(300., 300.)?;
        let rect = Rect::new(4., 5., 10., 12.);
        let uri = "https://example.org/(a)?x=1";
        let link = doc.add_link(1, rect, uri)?;
        let shared = doc.add_object(vec![Object::Ref(link)]);
        for page in 0..2 {
            doc.page_dict_mut(page)?.insert("Annots", shared);
        }
        let note = doc.add_sticky_note(0, rect, "確認 ✓")?;
        let mark = doc.add_highlight(0, rect, Color::YELLOW)?;
        let doc = Document::from_bytes(&doc.to_bytes()?)?;
        assert_eq!(doc.page_dict(1)?.get("Annots"), Some(&Object::Ref(shared)));
        assert_eq!(doc.get(shared)?.as_array().unwrap(), &[Object::Ref(link)]);
        assert_eq!(
            doc.page_dict(0)?.get("Annots").unwrap().as_array().unwrap(),
            &[link.into(), note.into(), mark.into()]
        );
        let action = doc
            .get(link)?
            .as_dict()
            .unwrap()
            .get("A")
            .unwrap()
            .as_dict()
            .unwrap();
        assert_eq!(action.get("URI"), Some(&Object::string(uri)));
        let note = doc.get(note)?.as_dict().unwrap();
        assert_eq!(
            note.get("Contents").unwrap().as_text().as_deref(),
            Some("確認 ✓")
        );
        let mark = doc.get(mark)?.as_dict().unwrap();
        assert_eq!(
            mark.get("QuadPoints"),
            Some(&Object::Array(numbers([
                4., 17., 14., 17., 4., 5., 14., 5.
            ])))
        );
        let ap = mark.get("AP").unwrap().as_dict().unwrap();
        let appearance = doc.resolve(ap.get("N").unwrap())?.as_stream().unwrap();
        assert_eq!(
            appearance.dict.get("BBox"),
            Some(&Object::Array(numbers([0., 0., 10., 12.])))
        );
        assert!(doc.page_content(0)?.is_empty());
        Ok(())
    }

    // Minimal sfnt fixture with no ink. Its format 12 cmap maps Latin and
    // Greek A to one glyph, and the supplementary-plane clef to a wider one.
    fn test_font() -> Vec<u8> {
        let cmap = [
            1u32,
            0x3000a,
            12,
            12 << 16,
            52,
            0,
            3,
            0x41,
            0x41,
            1,
            0x391,
            0x391,
            1,
            0x1d11e,
            0x1d11e,
            2,
        ]
        .into_iter()
        .flat_map(u32::to_be_bytes)
        .collect();
        let mut head = vec![0; 54];
        head[18..20].copy_from_slice(&2000u16.to_be_bytes());
        let mut hhea = vec![0; 36];
        hhea[35] = 3;
        let hmtx = [1000u16, 0, 1000, 0, 1500, 0]
            .into_iter()
            .flat_map(u16::to_be_bytes)
            .collect();
        let tables = [
            (b"cmap", cmap),
            (b"glyf", vec![0; 4]),
            (b"head", head),
            (b"hhea", hhea),
            (b"hmtx", hmtx),
            (b"loca", vec![0; 8]),
            (b"maxp", vec![0, 1, 0, 0, 0, 3]),
        ];
        let mut data = vec![0; 12 + 16 * tables.len()];
        data[1] = 1;
        data[5] = tables.len() as u8;
        for (i, (tag, table)) in tables.into_iter().enumerate() {
            let start = 12 + 16 * i;
            let offset = data.len() as u32;
            data[start..start + 4].copy_from_slice(tag);
            data[start + 8..start + 12].copy_from_slice(&offset.to_be_bytes());
            data[start + 12..start + 16].copy_from_slice(&(table.len() as u32).to_be_bytes());
            data.extend(table);
            data.resize(data.len().next_multiple_of(4), 0);
        }
        data
    }

    #[test]
    fn embedded_aliases_and_surrogate_pairs_roundtrip_and_remain_editable() -> Result<()> {
        let mut doc = Document::new();
        doc.add_page(200., 200.)?;
        doc.add_page(200., 200.)?;
        let data = test_font();
        let text = "AΑ𝄞A";
        let font = doc.embed_ttf(&data, text)?;
        let style = TextStyle::new(font, 20.);
        doc.draw_text_styled(0, text, 10., 70., style)?;
        doc.draw_text_styled(1, "𝄞", 20., 80., style)?;
        let mut doc = Document::from_bytes(&doc.to_bytes()?)?;
        assert_eq!(doc.extract_text(0)?, text);
        assert_eq!(doc.text_runs(0)?[0].width, 45.);
        assert_eq!(doc.extract_text(1)?, "𝄞");
        let Font::Embedded(id) = font else {
            panic!("expected an embedded font")
        };
        let type0 = doc.get(id)?.as_dict().unwrap();
        let descendants = type0.get("DescendantFonts").unwrap().as_array().unwrap();
        let cid = doc.resolve(&descendants[0])?.as_dict().unwrap();
        let gids = doc
            .resolve(cid.get("CIDToGIDMap").unwrap())?
            .as_stream()
            .unwrap();
        assert_eq!(gids.decoded()?, [0, 0, 0, 1, 0, 1, 0, 2]);
        let descriptor = doc
            .resolve(cid.get("FontDescriptor").unwrap())?
            .as_dict()
            .unwrap();
        let file = doc
            .resolve(descriptor.get("FontFile2").unwrap())?
            .as_stream()
            .unwrap();
        assert_eq!(file.decoded()?, data);
        assert_eq!(doc.replace_text(0, "Α𝄞", "𝄞")?, 1);
        assert_eq!(doc.extract_text(0)?, "A𝄞A");
        Ok(())
    }

    #[test]
    fn invalid_inputs_do_not_publish_partial_drawings() -> Result<()> {
        let mut doc = Document::new();
        doc.add_page(100., 100.)?;
        let before = doc.to_bytes()?;
        let rect = Rect::new(0., 0., 5., 10.);
        assert!(doc.draw_text(0, "ok\n漢", 0., 0., 10.).is_err());
        assert!(doc.draw_text(0, "a", 0., 0., 0.).is_err());
        assert!(
            doc.draw_line(0, (1., 2.), (f64::NAN, 8.), Color::RED, 1.)
                .is_err()
        );
        assert!(doc.draw_rect(0, rect, None, None).is_err());
        assert!(doc.add_highlight(0, rect, Color::rgb(1.1, 0., 0.)).is_err());
        assert!(doc.add_link(0, rect, "bad uri").is_err());
        assert!(doc.embed_ttf(&test_font(), "AB").is_err());
        assert!(doc.embed_ttf(b"invalid", "A").is_err());
        assert_eq!(doc.to_bytes()?, before);
        Ok(())
    }
}
