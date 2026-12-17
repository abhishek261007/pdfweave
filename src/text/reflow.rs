use super::{PageText, Span, quote_prefix};
use crate::{Dict, Document, Error, Object, Operation, Rect, Result, TextBoxStyle, TextLayout};
use std::ops::Range;

const MAX_RUNS: usize = 100_000;

/// A contiguous range of horizontal [`Document::text_runs`] in content order.
#[derive(Clone, Debug, PartialEq)]
pub struct TextBlock {
    pub runs: Range<usize>,
    /// Includes the inferred spaces and line breaks from [`Document::extract_text`].
    pub text: String,
    /// Union of nominal line boxes (1.2 em high), in unrotated page units.
    pub bounds: Rect,
}

// A vertical CMap can have an ordinary, axis-aligned text matrix. Its advances
// and TJ adjustments are vertical, unlike the horizontal ones in PageText.
fn vertical(doc: &Document, resources: &Dict, name: &[u8]) -> Result<bool> {
    let Some(fonts) = resources.get("Font") else {
        return Ok(false);
    };
    let Some(font) = doc.resolve(fonts)?.as_dict().and_then(|d| d.get(name)) else {
        return Ok(false);
    };
    let Some(encoding) = doc.resolve(font)?.as_dict().and_then(|d| d.get("Encoding")) else {
        return Ok(false);
    };
    let encoding = doc.resolve(encoding)?;
    if let Some(mode) = encoding.as_dict().and_then(|d| d.get("WMode")) {
        return Ok(doc.resolve(mode)?.as_f64() != Some(0.));
    }
    Ok(encoding
        .as_name()
        .is_some_and(|n| n == b"V" || n.ends_with(b"-V")))
}

// Measure in page units, including both the text matrix and CTM. Deleting a
// clipping show would also change how unrelated page content is painted.
fn horizontal_em(doc: &Document, resources: &Dict, span: &Span) -> Result<Option<(f64, f64)>> {
    let [a, b, c, d, ..] = span.matrix.0;
    let run = &span.run;
    let step = a * span.params.size * span.params.scale;
    let em = d * span.params.size;
    if ![step, em, run.x, run.y, run.end_x, run.end_y, run.width]
        .into_iter()
        .all(f64::is_finite)
    {
        return Err(Error::Invalid("nonfinite text block geometry".into()));
    }
    if step <= 0.
        || em <= 0.
        || b.abs() > 1e-6 * a.abs()
        || c.abs() > 1e-6 * d.abs()
        || run.end_x <= run.x
        || run.render_mode >= 4
        || run.font.is_empty()
        || vertical(doc, resources, &run.font)?
    {
        return Ok(None);
    }
    Ok(Some((step, em)))
}

#[derive(Clone)]
struct Line {
    runs: Range<usize>,
    left: f64,
    right: f64,
    bottom: f64,
    top: f64,
    baseline: f64,
    em: f64,
    step: f64,
    invisible: bool,
}

impl Line {
    fn adjacent(&self, next: &Self) -> bool {
        self.runs.end == next.runs.start
            && self.invisible == next.invisible
            && self.em.max(next.em) <= 1.3 * self.em.min(next.em)
    }

    fn same_line(&self, next: &Self) -> bool {
        let gap = (next.left - self.right) / self.step.min(next.step);
        self.adjacent(next)
            && (self.baseline - next.baseline).abs() <= 0.3 * self.em
            && (-0.3..=1.5).contains(&gap)
    }

    fn same_block(&self, next: &Self) -> bool {
        let em = self.em.max(next.em);
        let leading = (self.baseline - next.baseline) / em;
        let left = self.left - next.left;
        let right = self.right - next.right;
        // Require vertical progression and horizontal overlap. Allow a modest
        // first-line indent, or lines aligned on their right edge or center.
        self.adjacent(next)
            && (0.7..=1.85).contains(&leading)
            && self.left.max(next.left) < self.right.min(next.right)
            && (left.abs() <= 2. * em || right.abs() <= 0.5 * em || (left + right).abs() <= em)
    }

    fn extend(&mut self, next: &Self) {
        self.runs.end = next.runs.end;
        self.left = self.left.min(next.left);
        self.right = self.right.max(next.right);
        self.bottom = self.bottom.min(next.bottom);
        self.top = self.top.max(next.top);
    }
}

impl Document {
    /// Detect nearby horizontal lines of similar size on the page. Never
    /// reorder runs to join columns. Unsupported runs break a block and are
    /// omitted, so the returned ranges still index [`Self::text_runs`].
    /// Limited to 100,000 runs per page.
    pub fn text_blocks(&self, page: usize) -> Result<Vec<TextBlock>> {
        let resources = self.page_resources(page)?;
        let layout = PageText::from_ops(self, &resources, self.operations(page)?)?;
        if layout.spans.len() > MAX_RUNS {
            return Err(Error::Limit("text runs for block detection"));
        }
        let mut lines: Vec<Line> = Vec::new();
        for (index, span) in layout.spans.iter().enumerate() {
            let Some((step, em)) = horizontal_em(self, &resources, span)? else {
                continue;
            };
            let run = &span.run;
            // Match the default text box leading so a single-line block can
            // be reused as a box without moving its baseline.
            let line = Line {
                runs: index..index + 1,
                left: run.x,
                right: run.end_x,
                bottom: run.y.min(run.end_y) - 0.3 * em,
                top: run.y.max(run.end_y) + 0.9 * em,
                baseline: run.y,
                em,
                step,
                invisible: run.render_mode == 3,
            };
            if let Some(last) = lines.last_mut().filter(|last| last.same_line(&line)) {
                last.extend(&line);
            } else {
                lines.push(line);
            }
        }

        // Compare complete lines, not the last word of one to the first word
        // of the next. Each run belongs to at most one disjoint range.
        let mut blocks = Vec::new();
        for group in lines.chunk_by(Line::same_block) {
            let mut line = group[0].clone();
            for next in &group[1..] {
                line.extend(next);
            }
            let width = line.right - line.left;
            let height = line.top - line.bottom;
            if !width.is_finite() || !height.is_finite() || height <= 0. {
                return Err(Error::Invalid("invalid text block bounds".into()));
            }
            let start = layout.spans[line.runs.start].start;
            let end = layout.spans[line.runs.end - 1].end();
            blocks.push(TextBlock {
                runs: line.runs,
                text: layout.text[start..end].to_owned(),
                bounds: Rect::new(line.left, line.bottom, width, height),
            });
        }
        Ok(blocks)
    }

    /// Replace a nonempty range of up to 100,000 whole [`Self::text_runs`].
    /// Requires upright horizontal text with positive advances and no clipping.
    /// The new paragraph is appended in content order using [`Self::draw_text_box`].
    /// An empty replacement deletes the selection. On overflow or any other
    /// error neither the removal nor the drawing is committed.
    pub fn reflow_text(
        &mut self,
        page: usize,
        runs: Range<usize>,
        text: &str,
        rect: Rect,
        options: TextBoxStyle,
    ) -> Result<TextLayout> {
        let resources = self.page_resources(page)?;
        let layout = PageText::from_ops(self, &resources, self.operations(page)?)?;
        let selected = layout
            .spans
            .get(runs)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| Error::Invalid("expected a nonempty range of page text runs".into()))?;
        if selected.len() > MAX_RUNS {
            return Err(Error::Limit("text runs for reflow"));
        }
        let mut selected = selected.iter().peekable();
        let mut ops = Vec::with_capacity(layout.ops.len());
        // Rebuild once: repeatedly splicing expanded quotes would be quadratic.
        for (index, op) in layout.ops.into_iter().enumerate() {
            let Some(span) = selected.next_if(|s| s.run.operation_index == index) else {
                ops.push(op);
                continue;
            };
            if horizontal_em(self, &resources, span)?.is_none() {
                return Err(Error::Unsupported(
                    "reflow requires upright, non-clipping horizontal text".into(),
                ));
            }
            ops.extend(quote_prefix(&op));
            // Include both outer TJ shifts as well as kerning and spacing.
            // A number-only TJ moves the pen without disturbing the line matrix.
            let advance = span.before_glyphs + span.glyph_advance + span.after_glyphs;
            let items = span.params.adjustment(advance)?.into_iter().collect();
            ops.push(Operation::new("TJ", vec![Object::Array(items)]));
        }
        self.transaction(|doc| {
            doc.set_operations(page, &ops)?;
            doc.draw_text_box(page, text, rect, options)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Font, TextAlign, TextStyle};

    fn page(content: &[u8]) -> Result<Document> {
        let mut doc = Document::new();
        doc.add_page(400., 600.)?;
        doc.set_resource(0, "Font", b"F", Font::Courier.resource())?;
        doc.set_page_content(0, content)?;
        Ok(doc)
    }

    fn near(a: f64, b: f64) {
        assert!((a - b).abs() < 1e-7, "{a} != {b}");
    }

    #[test]
    fn groups_split_words_and_lines_but_not_columns_or_intervening_rotation() -> Result<()> {
        let doc = page(
            b"q 2 0 0 2 4 6 cm BT /F 10 Tf 12 TL 10 120 Td (Hel) Tj (lo) Tj
            1 0 0 1 43 120 Tm (world) Tj 1 0 0 1 10 108 Tm (Next) Tj ( line) Tj
            1 0 0 1 120 108 Tm (Right) Tj (column) '
            1 0 0 1 120 65 Tm (Below) Tj 0 1 -1 0 120 55 Tm (sideways) Tj
            1 0 0 1 120 53 Tm (Last) Tj ET Q",
        )?;
        let blocks = doc.text_blocks(0)?;
        assert_eq!(blocks.len(), 4);
        assert_eq!(blocks[0].runs, 0..5);
        assert_eq!(blocks[0].text, "Hello world\nNext line");
        assert_eq!(blocks[0].bounds, Rect::new(24., 216., 126., 48.));
        assert_eq!(blocks[1].runs, 5..7);
        assert_eq!(blocks[1].text, "Right\ncolumn");
        assert_eq!(blocks[2].runs, 7..8);
        assert_eq!(blocks[3].runs, 9..10);
        Ok(())
    }

    #[test]
    fn reflows_quotes_and_kerned_text_without_moving_later_glyphs() -> Result<()> {
        let mut doc = page(
            br#"2 0 0 1.5 30 50 cm BT /F 10 Tf 12 TL 80 Tz 3 Ts 2 Tr
            10 100 Td (keep) Tj (old) ' 2 1 (gone ) "
            [100 (old) -40 ( text) -75] TJ (tail ) Tj (end) Tj T* (next) Tj ET"#,
        )?;
        doc.duplicate_page(0)?;
        let before = doc.text_runs(0)?;
        let rect = Rect::new(36., 60., 36., 24.);
        let options = TextBoxStyle::new(TextStyle::new(Font::CourierBold, 10.))
            .with_alignment(TextAlign::Right);
        let layout = doc.reflow_text(0, 1..4, "fresh text", rect, options)?;
        assert_eq!(layout.lines.len(), 2);
        let saved = Document::from_bytes(&doc.to_bytes()?)?;
        assert_eq!(saved.text_runs(1)?, before);
        assert!(saved.find_text(0, "old")?.is_empty());
        assert!(saved.find_text(0, "gone")?.is_empty());
        assert_eq!(saved.find_text(0, "tail end")?.len(), 1);
        assert!(!saved.operations(0)?.iter().any(|op| op.operator == "re"));
        let after = saved.text_runs(0)?;
        assert_eq!(after.len(), 6);
        for (run, i) in after.iter().zip([0, 4, 5, 6]) {
            assert_eq!(run.text, before[i].text);
            near(run.x, before[i].x);
            near(run.y, before[i].y);
            near(run.width, before[i].width);
        }
        for (run, line) in after[4..].iter().zip(layout.lines) {
            assert_eq!(run.text, line.text);
            assert_eq!(run.render_mode, 0);
            near(run.x, line.x);
            near(run.y, line.y);
            near(run.width, line.width);
        }
        Ok(())
    }

    #[test]
    fn overflow_bad_ranges_and_unsupported_runs_leave_page_intact() -> Result<()> {
        let mut doc = page(
            b"BT /F 10 Tf 10 100 Td (keep) Tj 0 1 -1 0 20 80 Tm (rotate) Tj
            -1 0 0 1 90 40 Tm (mirror) Tj 1 0 0 1 25 30 Tm /V 10 Tf <0001> Tj
            /F 10 Tf 7 Tr (clip) Tj ET",
        )?;
        let vertical = Object::parse(b"<</Subtype /Type0 /Encoding /Identity-V>>")?;
        doc.set_resource(0, "Font", b"V", vertical)?;
        let before = doc.to_bytes()?;
        let count = doc.objects().len();
        let options = TextBoxStyle::new(TextStyle::new(Font::Courier, 10.));
        let blocks = doc.text_blocks(0)?;
        assert_eq!(blocks.len(), 1);
        let rect = blocks[0].bounds;
        assert!(
            doc.reflow_text(0, 0..1, "two lines", rect, options)
                .is_err()
        );
        assert!(doc.reflow_text(0, 0..1, "漢", rect, options).is_err());
        for runs in [0..0, 0..usize::MAX] {
            assert!(doc.reflow_text(0, runs, "ok", rect, options).is_err());
        }
        for runs in [0..2, 2..3, 3..4, 4..5] {
            assert!(matches!(
                doc.reflow_text(0, runs, "ok", rect, options),
                Err(Error::Unsupported(_))
            ));
        }
        assert_eq!(doc.objects().len(), count);
        assert_eq!(doc.to_bytes()?, before);
        Ok(())
    }

    #[test]
    fn detected_box_can_be_reused_or_emptied() -> Result<()> {
        let mut doc = page(b"BT /F 10 Tf 10 100 Td (Old) Tj ET")?;
        let options = TextBoxStyle::new(TextStyle::new(Font::Courier, 10.));
        let block = doc.text_blocks(0)?.remove(0);
        let layout = doc.reflow_text(0, block.runs, "New", block.bounds, options)?;
        near(layout.lines[0].y, 100.);
        assert_eq!(doc.extract_text(0)?, "New");
        let deleted = doc.reflow_text(0, 0..1, "", block.bounds, options)?;
        assert!(deleted.lines.is_empty());
        assert!(doc.text_blocks(0)?.is_empty());
        Ok(())
    }
}
