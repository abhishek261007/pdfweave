use super::{Edit, Matrix, PageText, Span, TextRun, parts};
use crate::{Color, Dict, Document, Error, Object, Operation, Rect, Result, font::FontCodec};

// Each code owns two buffers in addition to its geometry. Limit the whole
// content stream, even when it consists of many short shows.
const MAX_GLYPHS: usize = 250_000;

/// A nonempty text show, in the same order as [`Document::text_runs`].
#[derive(Clone, Debug, PartialEq)]
pub struct GlyphRun {
    pub run: TextRun,
    pub glyphs: Vec<Glyph>,
    /// Axis-aligned union of all the glyph quads, in unrotated user units.
    pub bounds: Rect,
}

/// One original PDF character code, which can represent several Unicode scalars.
#[derive(Clone, Debug, PartialEq)]
pub struct Glyph {
    pub code: Vec<u8>,
    pub text: String,
    /// Maps a normalized one-em, Y-up outline to user coordinates, including
    /// the text state, glyph origin, text matrix and current transformation.
    pub matrix: [f64; 6],
    /// Estimated advance box in markup order: top left, top right, bottom
    /// left, bottom right. Like search, this uses an 80/20 em ascent/descent.
    pub quad: [f64; 8],
    /// Signed text-space advance including spacing and horizontal scaling.
    /// Numeric `TJ` adjustments position glyphs separately.
    pub advance: f64,
}

impl Span {
    fn geometry(
        &self,
        ops: &[Operation],
        font: &FontCodec,
        remaining: &mut usize,
    ) -> Result<(Vec<Glyph>, Rect)> {
        let items = parts(&ops[self.run.operation_index])?;
        let count = items
            .iter()
            .filter_map(Object::as_bytes)
            .map(|bytes| font.glyph_count(bytes))
            .sum();
        *remaining = remaining
            .checked_sub(count)
            .ok_or(Error::Limit("glyphs in text geometry"))?;
        let mut glyphs = Vec::with_capacity(count);
        let p = self.params;
        let top = p.rise + 0.8 * p.size.abs();
        let bottom = p.rise - 0.2 * p.size.abs();
        let (mut left, mut low) = (f64::INFINITY, f64::INFINITY);
        let (mut right, mut high) = (f64::NEG_INFINITY, f64::NEG_INFINITY);
        let mut x = 0.;
        for item in items {
            if let Some(n) = item.as_f64() {
                x -= n * p.unit();
                continue;
            }
            let bytes = item
                .as_bytes()
                .ok_or_else(|| Error::Invalid("invalid TJ item".into()))?;
            for (code, text) in font.glyphs(bytes) {
                let advance = p.advance(font, code);
                let next = x + advance;
                let matrix = self
                    .matrix
                    .concat(Matrix([p.size * p.scale, 0., 0., p.size, x, p.rise]))
                    .0;
                let (a, b) = self.matrix.point(x, top);
                let (c, d) = self.matrix.point(next, top);
                let (e, f) = self.matrix.point(x, bottom);
                let (g, h) = self.matrix.point(next, bottom);
                let quad = [a, b, c, d, e, f, g, h];
                if !matrix.iter().chain(&quad).all(|n| n.is_finite()) {
                    return Err(Error::Invalid("nonfinite glyph geometry".into()));
                }
                for &[px, py] in quad.as_chunks::<2>().0 {
                    left = left.min(px);
                    low = low.min(py);
                    right = right.max(px);
                    high = high.max(py);
                }
                glyphs.push(Glyph {
                    code: code.to_vec(),
                    text: text.to_owned(),
                    matrix,
                    quad,
                    advance,
                });
                x = next;
            }
        }
        let bounds = Rect::new(left, low, right - left, high - low);
        if !bounds.width.is_finite() || !bounds.height.is_finite() || !self.run.width.is_finite() {
            return Err(Error::Invalid("nonfinite glyph run bounds".into()));
        }
        Ok((glyphs, bounds))
    }
}

/// Geometry is local to the supplied stream, including its own `cm` operators.
pub(crate) fn glyph_runs_for(
    doc: &Document,
    resources: &Dict,
    ops: &[Operation],
) -> Result<Vec<GlyphRun>> {
    let layout = PageText::from_ops(doc, resources, ops)?;
    let mut remaining = MAX_GLYPHS;
    layout
        .spans
        .into_iter()
        .map(|span| {
            let font = &layout.fonts[&span.run.font];
            let (glyphs, bounds) = span.geometry(ops, font, &mut remaining)?;
            Ok(GlyphRun {
                run: span.run,
                glyphs,
                bounds,
            })
        })
        .collect()
}

/// A nonempty box selection, in content order. Refresh it after an edit.
#[derive(Clone, Debug, PartialEq)]
pub struct TextSelection {
    pub text: String,
    /// One markup-order quad per selected PDF character code. Encoded spaces
    /// have quads, but spaces inferred from positioning have no code or quad.
    pub quads: Vec<[f64; 8]>,
    /// Enclosing run range. A box can omit glyphs or entire runs within it.
    pub runs: std::ops::Range<usize>,
    /// UTF-8 byte range in the original [`TextRun::text`] if the selection
    /// is one contiguous part of one run. Includes internal inferred spaces.
    pub run_bytes: Option<std::ops::Range<usize>>,
    /// Whether the selection is contiguous, single-line and visible. The
    /// original font must also be able to encode the proposed replacement.
    pub replaceable: bool,
}

struct Fragment {
    run: usize,
    start: usize,
    end: usize,
}

#[derive(Default)]
struct Selection {
    text: String,
    fragments: Vec<Fragment>,
    quads: Vec<[f64; 8]>,
}

impl PageText {
    fn check_replacement(&self, selected: &Selection) -> Result<()> {
        if selected.text.contains(['\r', '\n'])
            || selected.fragments.windows(2).any(|pair| {
                let (a, b) = (&pair[0], &pair[1]);
                b.run != a.run + 1 || a.end != self.spans[a.run].run.text.len() || b.start != 0
            })
        {
            return Err(Error::Unsupported(
                "select a single contiguous line or reflow whole runs".into(),
            ));
        }
        if selected
            .fragments
            .iter()
            .any(|s| self.spans[s.run].run.render_mode >= 3 || s.start == s.end)
        {
            return Err(Error::Unsupported(
                "invisible, clipping or unmapped text selection".into(),
            ));
        }
        Ok(())
    }

    fn selection(&self, rect: Rect) -> Result<Selection> {
        let right = rect.x + rect.width;
        let top = rect.y + rect.height;
        if ![rect.x, rect.y, right, top].into_iter().all(f64::is_finite)
            || right <= rect.x
            || top <= rect.y
        {
            return Err(Error::Invalid("invalid text selection rectangle".into()));
        }
        let mut remaining = MAX_GLYPHS;
        let mut selected = Selection::default();
        let mut end = 0;
        let mut separator = "";
        for (index, span) in self.spans.iter().enumerate() {
            // A skipped run can still start a new line of selected text.
            match &self.text[end..span.start] {
                "\n" => separator = "\n",
                " " if separator.is_empty() => separator = " ",
                _ => {}
            }
            end = span.end();
            let font = &self.fonts[&span.run.font];
            let (glyphs, _) = span.geometry(&self.ops, font, &mut remaining)?;
            let mut offset = 0;
            for glyph in glyphs {
                let previous = offset;
                if span.gap_at(offset) {
                    offset += 1;
                    if separator.is_empty() {
                        separator = " ";
                    }
                }
                let next = offset + glyph.text.len();
                let q = glyph.quad;
                let x = q[0].midpoint(q[6]);
                let y = q[1].midpoint(q[7]);
                if (rect.x..=right).contains(&x) && (rect.y..=top).contains(&y) {
                    if !selected.text.is_empty() {
                        selected.text.push_str(separator);
                    }
                    selected.text.push_str(&glyph.text);
                    selected.quads.push(q);
                    if let Some(last) = selected
                        .fragments
                        .last_mut()
                        .filter(|f| f.run == index && f.end == previous)
                    {
                        last.end = next;
                    } else {
                        selected.fragments.push(Fragment {
                            run: index,
                            start: offset,
                            end: next,
                        });
                    }
                    separator = "";
                } else if separator.is_empty() {
                    separator = " ";
                }
                offset = next;
            }
        }
        Ok(selected)
    }
}

impl Document {
    /// Position direct page text, including invisible text, in content order.
    /// Uses horizontal font metrics, as in [`Self::text_runs`].
    pub fn glyph_runs(&self, page: usize) -> Result<Vec<GlyphRun>> {
        glyph_runs_for(self, &self.page_resources(page)?, &self.operations(page)?)
    }

    /// Select direct page text whose glyph centers lie inside `rect`, in
    /// unrotated page units. Keeps ligatures intact and follows content order,
    /// preserving inferred spaces and line breaks between selected fragments.
    pub fn select_text(&self, page: usize, rect: Rect) -> Result<String> {
        Ok(PageText::read(self, page)?.selection(rect)?.text)
    }

    /// Like [`Self::select_text`], with the exact glyphs for drawing an overlay.
    /// Returns `None` when the rectangle contains no glyph centers.
    pub fn text_selection(&self, page: usize, rect: Rect) -> Result<Option<TextSelection>> {
        let layout = PageText::read(self, page)?;
        let selected = layout.selection(rect)?;
        let Some(first) = selected.fragments.first() else {
            return Ok(None);
        };
        Ok(Some(TextSelection {
            runs: first.run..selected.fragments.last().unwrap().run + 1,
            run_bytes: (selected.fragments.len() == 1).then_some(first.start..first.end),
            replaceable: layout.check_replacement(&selected).is_ok(),
            text: selected.text,
            quads: selected.quads,
        }))
    }

    /// Replace one contiguous, single-line selection in its first run's font.
    /// Identical text elsewhere is untouched. Returns false for an empty selection.
    /// As in [`Self::replace_text`], following glyphs keep their original positions.
    pub fn replace_selected_text(&mut self, page: usize, rect: Rect, text: &str) -> Result<bool> {
        let mut layout = PageText::read(self, page)?;
        let selected = layout.selection(rect)?;
        let Some(first) = selected.fragments.first() else {
            return Ok(false);
        };
        layout.check_replacement(&selected)?;
        if text.contains(['\r', '\n']) {
            return Err(Error::Unsupported(
                "select a single contiguous line or reflow whole runs".into(),
            ));
        }
        if selected.text != text {
            for f in selected.fragments.iter().rev() {
                let replacement = if f.run == first.run { text } else { "" };
                layout.replace(
                    f.run,
                    &[Edit {
                        start: f.start,
                        end: f.end,
                        replacement,
                    }],
                )?;
            }
            self.set_operations(page, &layout.ops)?;
        }
        Ok(true)
    }

    /// Highlight the selected glyphs as a single editable annotation, without
    /// also highlighting other occurrences of the same words.
    pub fn highlight_selection(&mut self, page: usize, rect: Rect, color: Color) -> Result<bool> {
        let selected = PageText::read(self, page)?.selection(rect)?;
        if selected.quads.is_empty() {
            return Ok(false);
        }
        let (mut left, mut bottom) = (f64::INFINITY, f64::INFINITY);
        let (mut right, mut top) = (f64::NEG_INFINITY, f64::NEG_INFINITY);
        for quad in &selected.quads {
            for &[x, y] in quad.as_chunks::<2>().0 {
                left = left.min(x);
                right = right.max(x);
                bottom = bottom.min(y);
                top = top.max(y);
            }
        }
        self.highlight_quads(
            page,
            Rect::new(left, bottom, right - left, top - bottom),
            &selected.quads,
            color,
        )?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Stream, parse_content};

    fn page(content: &[u8]) -> Result<Document> {
        let mut doc = Document::new();
        doc.add_page(400., 600.)?;
        let font = Object::parse(b"<< /Subtype /Type1 /BaseFont /Courier >>")?;
        doc.set_resource(0, "Font", b"F", font)?;
        doc.set_page_content(0, content)?;
        Ok(doc)
    }

    #[test]
    fn rotated_kerned_shows_quotes_and_restored_state() -> Result<()> {
        let doc = page(
            br#"q 2 0 0 3 40 50 cm BT /F 10 Tf 50 Tz 3 Ts 2 Tc 4 Tw 3 Tr 12 TL
            0 1 -1 0 20 30 Tm [100 (A ) -200 (B) 50] TJ () Tj [100 <>] TJ
            (C) Tj (D) ' 2 1 (E ) " ET Q BT /F 10 Tf 10 200 Td (F) Tj ET"#,
        )?;
        let runs = doc.glyph_runs(0)?;
        assert_eq!(runs.len(), 5);
        assert!(runs.iter().map(|r| &r.run).eq(doc.text_runs(0)?.iter()));
        let first = &runs[0];
        let a = &first.glyphs[0];
        assert_eq!(a.matrix, [0., 15., -20., 0., 74., 138.5]);
        assert_eq!(a.quad, [58., 138.5, 58., 150.5, 78., 138.5, 78., 150.5]);
        assert_eq!(first.glyphs[1].advance, 6.);
        assert_eq!(first.glyphs[2].matrix[5], 171.5);
        assert_eq!(first.bounds, Rect::new(58., 138.5, 20., 45.));
        assert_eq!(runs[1].glyphs[0].matrix[5], 181.25);
        assert_eq!(runs[2].glyphs[0].matrix[4], 98.);
        assert_eq!(runs[3].glyphs[1].matrix[4..], [122., 150.5]);
        assert_eq!(runs[3].glyphs[1].advance, 4.5);
        assert_eq!(runs[4].glyphs[0].matrix, [10., 0., 0., 10., 10., 200.]);
        assert_eq!(doc.select_text(0, Rect::new(66., 143., 4., 3.))?, "A");
        Ok(())
    }

    #[test]
    fn local_stream_bounds_include_backtracking_and_shear() -> Result<()> {
        let doc = page(b"")?;
        let ops = parse_content(b"BT /F 10 Tf -100 Tz 1 .5 .25 1 20 30 Tm [(A) 2000 (B)] TJ ET")?;
        let runs = crate::text::glyph_runs_for(&doc, &doc.page_resources(0)?, &ops)?;
        let run = &runs[0];
        assert_eq!(run.glyphs[0].advance, -6.);
        assert_eq!(run.glyphs[0].matrix, [-10., -5., 2.5, 10., 20., 30.]);
        assert_eq!(run.glyphs[1].matrix[4..], [34., 37.]);
        assert_eq!(run.bounds, Rect::new(13.5, 25., 22.5, 20.));
        Ok(())
    }

    #[test]
    fn multibyte_ligature_is_one_selectable_glyph() -> Result<()> {
        let mut doc = page(b"BT /T 10 Tf 1 Tc 4 Tw 10 100 Td <4181202042> Tj ET")?;
        let cmap = b"2 begincodespacerange <00> <7F> <8100> <81FF> endcodespacerange
            4 beginbfchar <41> <0041> <8120> <00660069> <20> <0020> <42> <0042> endbfchar";
        let mut font = Dict::new();
        font.insert("Subtype", Object::name("Type0"));
        font.insert("Encoding", Object::name("Custom-H"));
        font.insert(
            "ToUnicode",
            doc.add_object(Stream::new(Dict::new(), cmap.to_vec())),
        );
        doc.set_resource(0, "Font", b"T", font.into())?;

        let glyphs = &doc.glyph_runs(0)?[0].glyphs;
        assert_eq!(glyphs.len(), 4);
        assert_eq!(glyphs[1].code, [0x81, 0x20]);
        assert_eq!(glyphs[1].text, "fi");
        assert_eq!(glyphs[1].advance, 11.);
        assert_eq!(glyphs[2].advance, 15.);
        let hit = &doc.find_text(0, "i")?[0];
        assert_eq!(glyphs[1].quad, hit.quads[0]);
        assert_eq!(doc.select_text(0, hit.bounds)?, "fi");
        Ok(())
    }

    #[test]
    fn visual_edit_matches_only_selected_codes_across_shows() -> Result<()> {
        let mut doc = page(b"BT /F 10 Tf 10 100 Td (abc def a) Tj [(b) -20 (c!)] TJ ET")?;
        let rect = Rect::new(58., 98., 18., 10.);
        assert_eq!(doc.select_text(0, rect)?, "abc");
        let selected = doc.text_selection(0, rect)?.unwrap();
        assert!(selected.replaceable);
        assert_eq!(selected.runs, 0..2);
        assert_eq!(selected.quads.len(), 3);
        assert_eq!(selected.text, "abc");
        let bang = doc.glyph_runs(0)?[1].glyphs[2].matrix;
        assert!(doc.replace_selected_text(0, rect, "X")?);
        let mut doc = Document::from_bytes(&doc.to_bytes()?)?;
        assert_eq!(doc.extract_text(0)?, "abc def X!");
        let moved = doc.glyph_runs(0)?[1].glyphs[0].matrix;
        assert!(moved.iter().zip(bang).all(|(a, b)| (a - b).abs() < 1e-9));
        assert!(doc.highlight_selection(0, rect, Color::YELLOW)?);
        let note = &doc.annotations(0)?[0];
        assert_eq!(note.bounds, Rect::new(58., 98., 6., 10.));
        assert!(!doc.replace_selected_text(0, Rect::new(10., 25., 20., 10.), "none")?);
        Ok(())
    }

    #[test]
    fn rectangle_cannot_silently_replace_disjoint_runs_or_lines() -> Result<()> {
        let mut doc =
            page(b"BT /F 10 Tf 10 100 Td (AB) Tj 100 0 Td (Keep) Tj -88 0 Td (CD) Tj ET")?;
        let before = doc.to_bytes()?;
        let selected = doc
            .text_selection(0, Rect::new(10., 98., 24., 10.))?
            .unwrap();
        assert!(!selected.replaceable);
        assert_eq!(selected.quads.len(), 4);
        assert!(
            doc.replace_selected_text(0, Rect::new(10., 98., 24., 10.), "bad")
                .is_err()
        );
        assert_eq!(doc.to_bytes()?, before);
        Ok(())
    }

    #[test]
    fn selection_keeps_line_and_word_boundaries_across_skipped_text() -> Result<()> {
        let doc = page(
            b"BT /F 10 Tf 12 TL 10 100 Td (ABCD) Tj 28 0 Td (EF) Tj
            1 0 0 1 10 88 Tm (GHIJ) Tj (KLMN) ' ET",
        )?;
        assert_eq!(
            doc.select_text(0, Rect::new(16., 70., 12., 38.))?,
            "BC\nHI\nLM"
        );
        assert_eq!(doc.select_text(0, Rect::new(28., 97., 16., 12.))?, "D E");
        assert_eq!(
            doc.select_text(0, Rect::new(0., 0., 400., 600.))?,
            doc.extract_text(0)?
        );
        assert_eq!(doc.select_text(0, Rect::new(0., 0., 4., 4.))?, "");
        assert!(doc.select_text(0, Rect::new(0., 0., 0., 3.)).is_err());
        assert!(doc.select_text(0, Rect::new(0., f64::NAN, 3., 3.)).is_err());
        Ok(())
    }

    #[test]
    fn rejects_nonfinite_geometry_and_cumulative_glyph_overflow() -> Result<()> {
        let doc = page(b"")?;
        let resources = doc.page_resources(0)?;
        let mut ops = parse_content(b"1 0 0 1 0 0 cm BT /F 10 Tf (A) Tj")?;
        ops[0].operands[0] = f64::MAX.into();
        assert!(matches!(
            glyph_runs_for(&doc, &resources, &ops),
            Err(Error::Invalid(_))
        ));
        ops.push(Operation::new(
            "Tj",
            vec![Object::String(vec![b'B'; MAX_GLYPHS])],
        ));
        assert!(matches!(
            glyph_runs_for(&doc, &resources, &ops[1..]),
            Err(Error::Limit(_))
        ));
        Ok(())
    }
}
