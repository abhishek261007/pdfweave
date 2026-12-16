//! Measured, top-down paragraphs in unrotated page coordinates.

use crate::{
    Dict, Document, Error, Font, Object, Operation, Rect, Result, TextStyle, encode_content,
    font::FontCodec,
};

const MAX_TEXT_BYTES: usize = 1 << 20;
const MAX_LINES: usize = 1024;

/// Horizontal alignment of each line within a text box.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TextAlign {
    #[default]
    Left,
    Center,
    Right,
}

/// Paragraph settings for [`Document::layout_text_box`] and [`Document::draw_text_box`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TextBoxStyle {
    pub style: TextStyle,
    pub alignment: TextAlign,
    /// Baseline spacing as a multiple of the chosen font size (at least 1).
    pub line_height: f64,
    /// Smallest permitted font size, or `None` to require the requested size.
    pub min_size: Option<f64>,
}

impl TextBoxStyle {
    /// Left-aligned, with 1.2× line height and no automatic shrinking.
    pub const fn new(style: TextStyle) -> Self {
        Self {
            style,
            alignment: TextAlign::Left,
            line_height: 1.2,
            min_size: None,
        }
    }

    pub const fn with_alignment(mut self, alignment: TextAlign) -> Self {
        self.alignment = alignment;
        self
    }

    pub const fn with_line_height(mut self, multiplier: f64) -> Self {
        self.line_height = multiplier;
        self
    }

    /// Rewrap at smaller sizes if necessary. The minimum is inclusive.
    pub const fn shrink_to_fit(mut self, min_size: f64) -> Self {
        self.min_size = Some(min_size);
        self
    }

    fn validate(self, rect: Rect) -> Result<()> {
        let right = rect.x + rect.width;
        let top = rect.y + rect.height;
        if ![rect.x, rect.y, right, top].into_iter().all(f64::is_finite)
            || right <= rect.x
            || top <= rect.y
        {
            return Err(Error::Invalid(
                "expected a finite text box with positive extents".into(),
            ));
        }
        let TextStyle { size, color, .. } = self.style;
        if size <= 0.
            || self.line_height < 1.
            || !(size * self.line_height).is_finite()
            || !(size * 1.2).is_finite()
        {
            return Err(Error::Invalid(
                "expected a positive font size and line height of at least 1".into(),
            ));
        }
        if let Some(min) = self.min_size
            && !(min > 0. && min <= size)
        {
            return Err(Error::Invalid(
                "minimum font size must be positive and no larger than the requested size".into(),
            ));
        }
        color.components()?;
        Ok(())
    }
}

impl Default for TextBoxStyle {
    fn default() -> Self {
        Self::new(TextStyle::default())
    }
}

/// One line, including its baseline origin and horizontal advance in page units.
#[derive(Clone, Debug, PartialEq)]
pub struct TextLine {
    pub text: String,
    pub x: f64,
    pub y: f64,
    pub width: f64,
}

/// Measured line boxes, not glyph ink bounds. All lengths are in page units.
#[derive(Clone, Debug, PartialEq)]
pub struct TextLayout {
    pub lines: Vec<TextLine>,
    pub font_size: f64,
    /// Actual baseline spacing after any shrinking.
    pub line_height: f64,
    /// Advance of the longest line.
    pub width: f64,
    /// Total height including a full line box for each explicit blank line.
    pub height: f64,
}

struct Glyph {
    ch: char,
    em: f64,
}

fn breakable(ch: char) -> bool {
    ch.is_whitespace() && !matches!(ch, '\u{a0}' | '\u{2007}' | '\u{202f}')
}

// Measure once in ems. Shrinking only needs to recompute the break positions.
fn measure(doc: &Document, text: &str, font: Font) -> Result<Vec<Vec<Glyph>>> {
    if text.len() > MAX_TEXT_BYTES {
        return Err(Error::Limit("text box input exceeds 1 MiB"));
    }
    if text.is_empty() {
        return Ok(Vec::new());
    }
    // The standard fonts use one byte per scalar; embed_ttf assigns one
    // two-byte Identity-H CID per scalar, including supplementary characters.
    let step = if let Font::Embedded(id) = font {
        let dict = doc
            .get(id)?
            .as_dict()
            .ok_or_else(|| Error::Invalid(format!("{id} is not a font")))?;
        if !dict.get("Subtype").is_some_and(|s| s.is_name("Type0"))
            || !dict
                .get("Encoding")
                .is_some_and(|s| s.is_name("Identity-H"))
        {
            return Err(Error::Unsupported(
                "text boxes require a horizontal Identity-H embedded font".into(),
            ));
        }
        2
    } else {
        1
    };
    let mut fonts = Dict::new();
    fonts.insert("F", font.resource());
    let mut resources = Dict::new();
    resources.insert("Font", fonts);
    let codec = FontCodec::load(doc, &resources, b"F")?;
    let mut paragraphs = Vec::new();
    let normalized = text.replace("\r\n", "\n").replace('\t', " ");
    for paragraph in normalized.split(['\r', '\n', '\u{85}', '\u{2028}', '\u{2029}']) {
        if paragraphs.len() == MAX_LINES {
            return Err(Error::Limit("text box exceeds 1024 lines"));
        }
        let line = paragraph.trim_matches(breakable);
        let bytes = codec.encode(line)?;
        let count = line.chars().count();
        if bytes.len() != count * step || codec.glyph_count(&bytes) != count {
            return Err(Error::Unsupported(
                "text boxes require one font code per character".into(),
            ));
        }
        let mut glyphs = Vec::with_capacity(count);
        for (ch, code) in line.chars().zip(bytes.chunks_exact(step)) {
            let em = codec.width(code);
            if em < 0. || !em.is_finite() {
                return Err(Error::Invalid("invalid text box glyph advance".into()));
            }
            glyphs.push(Glyph { ch, em });
        }
        paragraphs.push(glyphs);
    }
    Ok(paragraphs)
}

// Allow for roundoff when many fractional advances exactly fill a line.
fn fits(length: f64, available: f64) -> bool {
    length <= available || length - available <= available * 1e-11
}

// Prefer the last whole word. Only split a word that cannot fit on its own.
fn next_line(rest: &[Glyph], size: f64, width: f64) -> Result<(usize, f64)> {
    let mut boundary = None;
    let mut em = 0.;
    for (i, glyph) in rest.iter().enumerate() {
        if i > 0 && breakable(glyph.ch) && !breakable(rest[i - 1].ch) {
            boundary = Some((i, em * size));
        }
        if !fits((em + glyph.em) * size, width) {
            if i == 0 {
                return Err(Error::Invalid(format!(
                    "text box too narrow for {:?} at size {size}",
                    glyph.ch
                )));
            }
            return Ok(boundary.unwrap_or((i, em * size)));
        }
        em += glyph.em;
    }
    Ok((rest.len(), em * size))
}

fn wrap(
    paragraphs: &[Vec<Glyph>],
    rect: Rect,
    size: f64,
    line_height: f64,
    mut emit: impl FnMut(&[Glyph], f64),
) -> Result<()> {
    let mut lines = 0;
    for paragraph in paragraphs {
        let mut rest = paragraph.as_slice();
        loop {
            lines += 1;
            if lines > MAX_LINES {
                return Err(Error::Limit("text box exceeds 1024 lines"));
            }
            if !fits(lines as f64 * line_height, rect.height) {
                return Err(Error::Invalid(format!(
                    "text exceeds text box height at size {size}"
                )));
            }
            let (end, width) = next_line(rest, size, rect.width)?;
            emit(&rest[..end], width.min(rect.width));
            rest = &rest[end..];
            while rest.first().is_some_and(|g| breakable(g.ch)) {
                rest = &rest[1..];
            }
            if rest.is_empty() {
                break;
            }
        }
    }
    Ok(())
}

fn fitted_size(paragraphs: &[Vec<Glyph>], rect: Rect, options: TextBoxStyle) -> Result<f64> {
    let mut high = options.style.size;
    let Some(mut low) = options.min_size.filter(|&min| min < high) else {
        return Ok(high);
    };
    // Only materialize line strings once, at the final size.
    let trial = |size| {
        wrap(
            paragraphs,
            rect,
            size,
            size * options.line_height,
            |_, _| {},
        )
    };
    if trial(high).is_ok() {
        return Ok(high);
    }
    trial(low)?;
    for _ in 0..48 {
        if high - low <= low * 1e-10 {
            break;
        }
        // Bisect the ratio first so even extreme size ranges converge.
        let mid = if high > 2. * low {
            low.sqrt() * high.sqrt()
        } else {
            low + (high - low) / 2.
        };
        if trial(mid).is_ok() {
            low = mid;
        } else {
            high = mid;
        }
    }
    Ok(low)
}

impl Document {
    /// Preview a top-aligned paragraph without allocating any PDF objects.
    ///
    /// Preserves explicit line breaks (including blank and trailing lines) and
    /// internal spaces. Tabs become single spaces. Wrapping discards breakable
    /// whitespace at line edges and splits overlong words at Unicode scalars.
    /// Uses the same font repertoire as [`Self::draw_text_styled`], without
    /// shaping or bidi reordering. Input is limited to 1 MiB and 1024 lines.
    /// Returns an error if the complete paragraph cannot fit.
    pub fn layout_text_box(
        &self,
        text: &str,
        rect: Rect,
        options: TextBoxStyle,
    ) -> Result<TextLayout> {
        options.validate(rect)?;
        let paragraphs = measure(self, text, options.style.font)?;
        let font_size = fitted_size(&paragraphs, rect, options)?;
        let line_height = font_size * options.line_height;
        // Center a nominal em (0.8 ascent, 0.2 descent) in each line box.
        let first_y = rect.y + rect.height - (0.5 * line_height + 0.3 * font_size);
        let alignment = match options.alignment {
            TextAlign::Left => 0.,
            TextAlign::Center => 0.5,
            TextAlign::Right => 1.,
        };
        let mut layout = TextLayout {
            lines: Vec::new(),
            font_size,
            line_height,
            width: 0.,
            height: 0.,
        };
        wrap(
            &paragraphs,
            rect,
            font_size,
            line_height,
            |glyphs, width| {
                layout.lines.push(TextLine {
                    text: glyphs.iter().map(|g| g.ch).collect(),
                    x: rect.x + (rect.width - width) * alignment,
                    y: first_y - layout.lines.len() as f64 * line_height,
                    width,
                });
                layout.width = layout.width.max(width);
            },
        )?;
        layout.height = (layout.lines.len() as f64 * line_height).min(rect.height);
        Ok(layout)
    }

    /// Draw selectable text using [`Self::layout_text_box`]. No changes to the
    /// page, its resources or the document are published on failure.
    pub fn draw_text_box(
        &mut self,
        page: usize,
        text: &str,
        rect: Rect,
        options: TextBoxStyle,
    ) -> Result<TextLayout> {
        self.page_id(page)?;
        let layout = self.layout_text_box(text, rect, options)?;
        if layout.lines.iter().all(|line| line.text.is_empty()) {
            return Ok(layout);
        }
        let style = TextStyle {
            size: layout.font_size,
            ..options.style
        };
        if let [line] = layout.lines.as_slice() {
            self.transaction(|doc| doc.draw_text_styled(page, &line.text, line.x, line.y, style))?;
            return Ok(layout);
        }

        // Encode the whole paragraph together. Use absolute text matrices so
        // alignment and custom leading cost just one font and one page stream.
        let visible = layout.lines.iter().filter(|line| !line.text.is_empty());
        let block = visible
            .clone()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let resource = style.font.resource();
        let encoded = style.font.encode_lines(self, &resource, &block)?;
        self.transaction(|doc| {
            let name = doc.drawing_font(page, resource)?;
            let mut ops = vec![
                Operation::new("BT", vec![]),
                Operation::new("rg", style.color.components()?),
                Operation::new("Tf", vec![Object::Name(name), style.size.into()]),
            ];
            for (line, bytes) in visible.zip(encoded) {
                let matrix = [1., 0., 0., 1., line.x, line.y];
                ops.push(Operation::new("Tm", matrix.map(Object::Real).to_vec()));
                ops.push(Operation::new("Tj", vec![Object::String(bytes)]));
            }
            ops.push(Operation::new("ET", vec![]));
            doc.append_page_content(page, &encode_content(&ops)?)
        })?;
        Ok(layout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Color, Stream};

    fn close(a: f64, b: f64) {
        assert!((a - b).abs() < 1e-7, "{a} != {b}");
    }

    #[test]
    fn preview_matches_proportional_text_after_save() -> Result<()> {
        let mut doc = Document::new();
        let page = doc.add_page(200., 200.)?;
        doc.set_page_content(page, b"2 0 0 2 10 10 cm")?;
        let before = doc.to_bytes()?;
        let rect = Rect::new(10., 25., 19., 75.);
        let style = TextStyle::new(Font::Helvetica, 10.).with_color(Color::BLUE);
        let options = TextBoxStyle::new(style)
            .with_alignment(TextAlign::Center)
            .with_line_height(1.5);
        let text = "WW ii iiii\r\n\r\n  é\t€  \n";
        let preview = doc.layout_text_box(text, rect, options)?;
        assert_eq!(doc.to_bytes()?, before);
        let lines: Vec<_> = preview.lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(lines, ["WW", "ii iiii", "", "é €", ""]);
        close(preview.width, 18.88);
        close(preview.lines[1].width, 16.1);
        close(preview.lines[1].x, 11.45);
        close(preview.lines[1].y - preview.lines[3].y, 30.);
        assert_eq!(preview.height, 75.);
        assert_eq!(doc.draw_text_box(page, text, rect, options)?, preview);

        let saved = Document::from_bytes(&doc.to_bytes()?)?;
        let runs = saved.text_runs(page)?;
        assert_eq!(runs.len(), 3);
        for (run, line) in runs
            .iter()
            .zip(preview.lines.iter().filter(|l| !l.text.is_empty()))
        {
            assert_eq!(run.text, line.text);
            close(run.x, line.x);
            close(run.y, line.y);
            close(run.width, line.width);
        }
        let ops = saved.operations(page)?;
        assert_eq!(ops.iter().filter(|op| op.operator == "BT").count(), 1);
        assert!(ops.contains(&Operation::new("rg", Color::BLUE.components()?)));
        Ok(())
    }

    #[test]
    fn long_words_split_at_scalars_and_internal_spaces_survive() -> Result<()> {
        let doc = Document::new();
        let options =
            TextBoxStyle::new(TextStyle::new(Font::Courier, 10.)).with_alignment(TextAlign::Right);
        let rect = Rect::new(6., 0., 24., 60.);
        let layout = doc.layout_text_box("é€é€é€\ra  b\nx a\u{a0}b", rect, options)?;
        let lines: Vec<_> = layout.lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(lines, ["é€é€", "é€", "a  b", "x", "a\u{a0}b"]);
        close(layout.lines[1].x, 18.);
        close(layout.lines[3].x, 24.);
        Ok(())
    }

    #[test]
    fn shrink_rewraps_at_the_largest_fitting_size() -> Result<()> {
        let mut doc = Document::new();
        doc.add_page(100., 100.)?;
        let options = TextBoxStyle::new(TextStyle::new(Font::Courier, 20.));
        let rect = Rect::new(0., 0., 30., 24.);
        let text = "ab cd ef gh";
        let before = doc.to_bytes()?;
        assert!(doc.draw_text_box(0, text, rect, options).is_err());
        assert!(
            doc.draw_text_box(0, text, rect, options.shrink_to_fit(10.1))
                .is_err()
        );
        assert_eq!(doc.to_bytes()?, before);
        let preview = doc.layout_text_box(text, rect, options.shrink_to_fit(8.))?;
        close(preview.font_size, 10.);
        let large = TextBoxStyle::new(TextStyle::new(Font::Courier, 1e30)).shrink_to_fit(8.);
        close(doc.layout_text_box(text, rect, large)?.font_size, 10.);
        let layout = doc.draw_text_box(0, text, rect, options.shrink_to_fit(10.))?;
        assert_eq!(layout.font_size, 10.);
        assert_eq!(doc.extract_text(0)?, "ab cd\nef gh");
        assert_eq!(doc.text_runs(0)?[0].font_size, layout.font_size);
        let single = doc.draw_text_box(0, "ok", rect, options.shrink_to_fit(8.))?;
        assert_eq!(single.font_size, 20.);
        Ok(())
    }

    #[test]
    fn identity_h_uses_cid_advances_including_zero_width_marks() -> Result<()> {
        let mut doc = Document::new();
        doc.add_page(100., 100.)?;
        let cmap = b"3 beginbfchar <0001><0391> <0002><D834DD1E> <0003><0301> endbfchar";
        let unicode = doc.add_object(Stream::new(Dict::new(), cmap.as_slice()));
        let mut font = Object::parse(
            b"<</Type/Font/Subtype/Type0/Encoding/Identity-H
            /DescendantFonts [<</Type/Font/Subtype/CIDFontType2/W [1 [500 750 0]]>>]>>",
        )?;
        font.as_dict_mut().unwrap().insert("ToUnicode", unicode);
        let font = Font::Embedded(doc.add_object(font));
        let options = TextBoxStyle::new(TextStyle::new(font, 10.));
        let rect = Rect::new(0., 0., 12.5, 24.);
        let layout = doc.draw_text_box(0, "Α𝄞\u{301}Α", rect, options)?;
        assert_eq!(layout.lines[0].width, 12.5);
        assert_eq!(layout.lines[1].width, 5.);
        let saved = Document::from_bytes(&doc.to_bytes()?)?;
        assert_eq!(saved.extract_text(0)?, "Α𝄞\u{301}\nΑ");
        Ok(())
    }

    #[test]
    fn invalid_or_unrepresentable_text_and_late_failures_are_atomic() -> Result<()> {
        let mut doc = Document::new();
        doc.add_page(100., 100.)?;
        let options = TextBoxStyle::default();
        let rect = Rect::new(0., 0., 50., 50.);
        let before = doc.to_bytes()?;
        let count = doc.objects().len();
        assert!(doc.draw_text_box(0, "", rect, options)?.lines.is_empty());
        assert!(doc.draw_text_box(0, "ok\n漢", rect, options).is_err());
        assert!(
            doc.draw_text_box(0, "W", Rect::new(0., 0., 1., 20.), options)
                .is_err()
        );
        assert!(
            doc.layout_text_box("x", rect, options.with_line_height(f64::NAN))
                .is_err()
        );
        assert!(
            doc.layout_text_box("x", rect, options.shrink_to_fit(13.))
                .is_err()
        );
        assert!(matches!(
            doc.layout_text_box(&"\n".repeat(MAX_LINES), rect, options),
            Err(Error::Limit(_))
        ));
        assert!(matches!(
            doc.layout_text_box(&"a".repeat(MAX_TEXT_BYTES + 1), rect, options),
            Err(Error::Limit(_))
        ));
        assert_eq!(doc.to_bytes()?, before);

        // Fail after font registration, while appending the content stream.
        doc.page_dict_mut(0)?.insert("Contents", 42);
        let before = doc.to_bytes()?;
        assert!(doc.draw_text_box(0, "a\nb", rect, options).is_err());
        assert_eq!(doc.objects().len(), count);
        assert_eq!(doc.to_bytes()?, before);
        Ok(())
    }
}
