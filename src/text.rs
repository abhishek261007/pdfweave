use crate::{
    Document, Error, Font, Object, Result, TextStyle, content::Operation, font::FontCodec,
    viewport::Matrix,
};
use std::collections::{BTreeMap, HashMap};

mod geometry;
mod reflow;
mod search;
pub use geometry::*;
pub use reflow::*;
pub use search::TextMatch;

/// One nonempty text-showing instruction in the page's own content stream.
/// Positions are in unrotated page coordinates, including text rise and the CTM.
#[derive(Clone, Debug, PartialEq)]
pub struct TextRun {
    /// Decoded text, including inferred spaces at word-sized `TJ` gaps.
    pub text: String,
    /// Resource key without the leading slash, not the font's PostScript name.
    pub font: Vec<u8>,
    /// Size specified by `Tf`, before matrix transformations.
    pub font_size: f64,
    pub render_mode: u8,
    /// Origin of the first glyph, after any leading `TJ` adjustments.
    pub x: f64,
    pub y: f64,
    /// Baseline endpoint after the last glyph, excluding trailing adjustments.
    pub end_x: f64,
    pub end_y: f64,
    /// Baseline advance in page units, not an ink bounding box.
    pub width: f64,
    /// Index in [`Document::operations`], distinct from the run index.
    pub operation_index: usize,
}

impl Matrix {
    fn translate(&mut self, x: f64, y: f64) {
        (self.0[4], self.0[5]) = self.point(x, y);
    }

    fn local_delta(self, dx: f64, dy: f64) -> Option<(f64, f64)> {
        let [a, b, c, d, ..] = self.0;
        let det = a * d - b * c;
        let x = (d * dx - c * dy) / det;
        let y = (a * dy - b * dx) / det;
        (x.is_finite() && y.is_finite()).then_some((x, y))
    }
}

#[derive(Clone, Copy, Default)]
struct Params {
    size: f64,
    scale: f64,
    char_space: f64,
    word_space: f64,
    rise: f64,
    leading: f64,
    mode: u8,
}

impl Params {
    fn advance(self, font: &FontCodec, bytes: &[u8]) -> f64 {
        let width = font.width(bytes) * self.size;
        if self.char_space == 0. && self.word_space == 0. {
            return width * self.scale;
        }
        let count = font.glyph_count(bytes);
        // Tw applies only to a single-byte character code 32.
        let spaces = if self.word_space == 0. || !bytes.contains(&b' ') {
            0
        } else if count == bytes.len() {
            bytes.iter().filter(|&&b| b == b' ').count()
        } else {
            font.glyphs(bytes).filter(|&(code, _)| code == b" ").count()
        };
        (width + count as f64 * self.char_space + spaces as f64 * self.word_space) * self.scale
    }

    fn unit(self) -> f64 {
        self.size * self.scale / 1000.
    }

    // Positive TJ numbers move the pen backwards.
    fn adjustment(self, dx: f64) -> Result<Option<Object>> {
        if dx.abs() < 1e-10 {
            return Ok(None);
        }
        let n = -dx / self.unit();
        if !n.is_finite() {
            return Err(Error::Unsupported(
                "cannot shift text at zero scale or size".into(),
            ));
        }
        Ok(Some(Object::Real(n)))
    }
}

fn parts(op: &Operation) -> Result<&[Object]> {
    match (op.operator.as_str(), op.operands.as_slice()) {
        ("TJ", [Object::Array(items)]) => Ok(items),
        ("Tj" | "'", [s @ Object::String(_)]) | ("\"", [_, _, s @ Object::String(_)]) => {
            Ok(std::slice::from_ref(s))
        }
        _ => Err(Error::Invalid(format!("invalid {} operands", op.operator))),
    }
}

// A typesetter can position the next word instead of encoding a space.
// Record the UTF-8 offset in TextRun::text, never a fictitious glyph code.
struct WordGap {
    offset: usize,
    shift: f64, // PDF TJ units (negative moves the pen forward)
}

struct Span {
    run: TextRun,
    gaps: Vec<WordGap>,
    start: usize, // UTF-8 byte offset in the extracted page text
    params: Params,
    matrix: Matrix,
    pen: (f64, f64),
    // Signed text-space distances, before the text matrix and CTM.
    before_glyphs: f64,
    glyph_advance: f64,
    after_glyphs: f64,
}

impl Span {
    fn end(&self) -> usize {
        self.start + self.run.text.len()
    }

    fn gap_at(&self, offset: usize) -> bool {
        self.gaps
            .binary_search_by_key(&offset, |g| g.offset)
            .is_ok()
    }

    // Keep the original codes and kerning of unchanged words. If the number
    // of words changed, narrow the rewrite to the changed part of the line.
    fn word_edits<'a>(&self, replacement: &'a str) -> Option<Vec<Edit<'a>>> {
        if self.gaps.is_empty() {
            return None;
        }
        let text = &self.run.text;
        let mut gaps = self.gaps.as_slice();
        let mut start = 0;
        let mut end = text.len();
        let mut rest = replacement;
        while let Some((gap, tail)) = gaps.split_first()
            && let Some(after) = rest.strip_prefix(&text[start..=gap.offset])
            && !after.is_empty()
        {
            start = gap.offset + 1;
            rest = after;
            gaps = tail;
        }
        while let Some((gap, head)) = gaps.split_last()
            && let Some(before) = rest.strip_suffix(&text[gap.offset..end])
            && !before.is_empty()
        {
            end = gap.offset;
            rest = before;
            gaps = head;
        }
        if gaps.is_empty()
            || rest.matches(' ').count() != gaps.len()
            || text[start..end].matches(' ').count() != gaps.len()
            || rest.split(' ').any(str::is_empty)
        {
            return Some(vec![Edit {
                start,
                end,
                replacement: rest,
            }]);
        }
        let mut edits = Vec::new();
        let ends = gaps.iter().map(|g| g.offset).chain([end]);
        for (end, replacement) in ends.zip(rest.split(' ')) {
            if text[start..end] != *replacement {
                edits.push(Edit {
                    start,
                    end,
                    replacement,
                });
            }
            start = end + 1;
        }
        Some(edits)
    }

    // Compare pen positions in text space, so rotated lines work just like
    // horizontal ones. Kerning and rise within an instruction aren't separators.
    fn separator(&self, next: Matrix, text: &str) -> &'static str {
        let (x, y) = next.point(0., 0.);
        let Some((dx, dy)) = self.matrix.local_delta(x - self.pen.0, y - self.pen.1) else {
            return "";
        };
        let em = self.params.size.abs();
        let forward = dx * self.params.scale.signum() * self.params.size.signum();
        let step = em * self.params.scale.abs();
        if dy.abs() > 0.4 * em || forward < -0.6 * step {
            "\n"
        } else if forward > 0.2 * step
            && !self.run.text.ends_with(char::is_whitespace)
            && !text.starts_with(char::is_whitespace)
        {
            " "
        } else {
            ""
        }
    }
}

// Edits own the instructions; the renderer can borrow them, including inline images.
struct PageText<Ops = Vec<Operation>> {
    ops: Ops,
    fonts: HashMap<Vec<u8>, FontCodec>,
    text: String,
    spans: Vec<Span>,
}

impl<Ops: AsRef<[Operation]>> PageText<Ops> {
    fn from_ops(doc: &Document, resources: &crate::Dict, ops: Ops) -> Result<Self> {
        let mut fonts = HashMap::new();
        let mut spans: Vec<Span> = Vec::new();
        let mut text = String::new();
        let mut ctm = Matrix::IDENTITY;
        let mut name: &[u8] = b"";
        let mut p = Params {
            scale: 1.,
            ..Params::default()
        };
        let mut stack = Vec::new();
        // The text and text line matrices are NOT part of q/Q graphics state.
        let mut tm = Matrix::IDENTITY;
        let mut line = tm;
        let mut newline = false;
        for (index, op) in ops.as_ref().iter().enumerate() {
            let args = &op.operands;
            let num = |i: usize| {
                args.get(i)
                    .and_then(Object::as_f64)
                    .ok_or_else(|| Error::Invalid(format!("invalid {} operand", op.operator)))
            };
            let matrix = || -> Result<Matrix> {
                Ok(Matrix([
                    num(0)?,
                    num(1)?,
                    num(2)?,
                    num(3)?,
                    num(4)?,
                    num(5)?,
                ]))
            };
            match op.operator.as_str() {
                "q" => {
                    if stack.len() >= 4096 {
                        return Err(Error::Limit("graphics state stack"));
                    }
                    stack.push((ctm, name, p));
                }
                "Q" => {
                    if let Some(saved) = stack.pop() {
                        (ctm, name, p) = saved;
                    }
                }
                "cm" => ctm = ctm.concat(matrix()?),
                "BT" => {
                    tm = Matrix::IDENTITY;
                    line = tm;
                }
                "Tf" => {
                    name = args
                        .first()
                        .and_then(Object::as_name)
                        .ok_or_else(|| Error::Invalid("missing font name in Tf".into()))?;
                    p.size = num(1)?;
                }
                "Tz" => p.scale = num(0)? / 100.,
                "Tc" => p.char_space = num(0)?,
                "Tw" => p.word_space = num(0)?,
                "TL" => p.leading = num(0)?,
                "Ts" => p.rise = num(0)?,
                "Tr" => p.mode = num(0)? as u8,
                "Tm" => {
                    tm = matrix()?;
                    line = tm;
                }
                "Td" | "TD" => {
                    let dy = num(1)?;
                    if op.operator == "TD" {
                        p.leading = -dy;
                    }
                    line.translate(num(0)?, dy);
                    tm = line;
                }
                "T*" | "'" | "\"" => {
                    if op.operator == "\"" {
                        p.word_space = num(0)?;
                        p.char_space = num(1)?;
                    }
                    line.translate(0., -p.leading);
                    tm = line;
                    newline = true;
                }
                _ => {}
            }
            if !matches!(op.operator.as_str(), "Tj" | "TJ" | "'" | "\"") {
                continue;
            }
            if !fonts.contains_key(name) {
                let font = if name.is_empty() {
                    FontCodec::default()
                } else {
                    FontCodec::load(doc, resources, name)?
                };
                fonts.insert(name.to_vec(), font);
            }
            let font = &fonts[name];
            let matrix = ctm.concat(tm);
            let mut decoded = String::new();
            let mut gaps = Vec::new();
            // TJ numbers are thousandths of an em, independent of Tf, Tz
            // and the page transform. Ignore small tracking/kerning changes.
            let threshold = (500. * font.space_width().unwrap_or(0.3)).clamp(150., 250.);
            let mut shift = 0.;
            let mut first = None;
            let mut last = 0.;
            let mut advance = 0.;
            let items = parts(op)?;
            for (i, part) in items.iter().enumerate() {
                if let Some(bytes) = part.as_bytes() {
                    if !bytes.is_empty() {
                        first.get_or_insert(advance);
                        let piece = font.decode(bytes);
                        if -shift >= threshold
                            && !decoded.is_empty()
                            && !piece.is_empty()
                            && !decoded.ends_with(char::is_whitespace)
                            && !piece.starts_with(char::is_whitespace)
                        {
                            gaps.push(WordGap {
                                offset: decoded.len(),
                                shift,
                            });
                            decoded.push(' ');
                        }
                        if text.len() + decoded.len() + piece.len() >= 64 << 20 {
                            return Err(Error::Limit("decoded page text"));
                        }
                        decoded.push_str(&piece);
                        advance += p.advance(font, bytes);
                        last = advance;
                        shift = 0.;
                    }
                } else {
                    let value = part
                        .as_f64()
                        .ok_or_else(|| Error::Invalid("invalid TJ item".into()))?;
                    advance -= value * p.unit();
                    // Only ignore the marked move in [() 0 move ()]. Empty
                    // strings alone may also flank a real typesetter's gap.
                    let compensation = i >= 2
                        && items[i - 2].as_bytes() == Some(b"")
                        && items[i - 1].as_f64() == Some(0.)
                        && items.get(i + 1).and_then(Object::as_bytes) == Some(b"");
                    if !compensation {
                        shift += value;
                    }
                }
            }
            tm.translate(advance, 0.);
            let pen = ctm.point(tm.0[4], tm.0[5]);
            if decoded.is_empty() {
                // An entirely deleted run may now be a pure pen adjustment.
                if let Some(prev) = spans.last_mut()
                    && prev.pen == matrix.point(0., 0.)
                {
                    prev.pen = pen;
                }
                continue;
            }
            if let Some(prev) = spans.last() {
                text.push_str(if newline {
                    "\n"
                } else {
                    prev.separator(matrix, &decoded)
                });
            }
            newline = false;
            let start = text.len();
            text.push_str(&decoded);
            let first = first.unwrap_or_default();
            let (x, y) = matrix.point(first, p.rise);
            let (end_x, end_y) = matrix.point(last, p.rise);
            let run = TextRun {
                text: decoded,
                font: name.to_vec(),
                font_size: p.size,
                render_mode: p.mode,
                x,
                y,
                end_x,
                end_y,
                width: (end_x - x).hypot(end_y - y),
                operation_index: index,
            };
            spans.push(Span {
                run,
                gaps,
                start,
                params: p,
                matrix,
                pen,
                before_glyphs: first,
                glyph_advance: last - first,
                after_glyphs: advance - last,
            });
        }
        Ok(Self {
            ops,
            fonts,
            text,
            spans,
        })
    }
}

impl PageText {
    fn read(doc: &Document, page: usize) -> Result<Self> {
        let ops = doc.operations(page)?;
        Self::from_ops(doc, &doc.page_resources(page)?, ops)
    }

    fn span(&self, index: usize) -> Result<&Span> {
        self.spans
            .get(index)
            .ok_or_else(|| Error::Invalid(format!("text run {index} out of range")))
    }

    fn replace(&mut self, index: usize, edits: &[Edit<'_>]) -> Result<()> {
        let span = self.span(index)?;
        let op_index = span.run.operation_index;
        let font = &self.fonts[&span.run.font];
        let items = rewrite(parts(&self.ops[op_index])?, span, font, edits)?;
        set_show(&mut self.ops, op_index, items, None);
        Ok(())
    }
}

struct Edit<'a> {
    start: usize,
    end: usize,
    replacement: &'a str,
}

impl Edit<'_> {
    // Return the actual advance, including word positions in fonts that
    // have no code for U+0020. Never put an unverified byte in a subset.
    fn emit(&self, out: &mut Vec<Object>, span: &Span, font: &FontCodec) -> Result<f64> {
        let mut advance = 0.;
        let mut append = |out: &mut Vec<Object>, text: &str| -> Result<()> {
            if !text.is_empty() {
                let bytes = font.encode(text)?;
                advance += span.params.advance(font, &bytes);
                out.push(Object::String(bytes));
            }
            Ok(())
        };
        let start = span.gaps.partition_point(|g| g.offset < self.start);
        let end = span.gaps.partition_point(|g| g.offset < self.end);
        let gaps = &span.gaps[start..end];
        if !self.replacement.contains(' ')
            || (font.space_width().is_some()
                && (gaps.is_empty()
                    || span.run.text[self.start..self.end].matches(' ').count() != gaps.len()))
        {
            append(out, self.replacement)?;
            return Ok(advance);
        }

        // Prefer a neighboring word gap for new spaces. Large jumps (e.g.
        // from a heading to a page number) aren't typical space widths.
        let typical = span
            .gaps
            .get(start)
            .or_else(|| span.gaps.last())
            .filter(|g| g.shift >= -600.)
            .map_or(-300., |g| g.shift);
        let mut shift = 0.;
        for (i, word) in self.replacement.split(' ').enumerate() {
            if i != 0 {
                let n = gaps.get(i - 1).map_or(typical, |g| g.shift);
                out.push(Object::Real(n));
                shift += n;
            }
            append(out, word)?;
        }
        Ok(advance - shift * span.params.unit())
    }
}

// Find an interior cut in the *original* glyph codes. Encoding the untouched
// Unicode prefix instead would lose aliases and unrepresentable characters.
fn split_codes<'a>(
    font: &FontCodec,
    bytes: &'a [u8],
    mut prefix: &str,
) -> Result<(&'a [u8], &'a [u8])> {
    let mut n = 0;
    for (code, decoded) in font.glyphs(bytes) {
        let Some(rest) = prefix.strip_prefix(decoded) else {
            break;
        };
        n += code.len();
        if rest.is_empty() {
            return Ok(bytes.split_at(n));
        }
        prefix = rest;
    }
    Err(Error::Unsupported(
        "edit would split a glyph or ambiguous character code".into(),
    ))
}

// Walk the original TJ array once. Absorb only the numbers strictly inside
// each match, then compensate for its changed advance before the next glyph.
fn rewrite(
    parts: &[Object],
    span: &Span,
    font: &FontCodec,
    edits: &[Edit<'_>],
) -> Result<Vec<Object>> {
    let params = span.params;
    let whole = matches!(edits, [e] if e.start == 0 && e.end == span.run.text.len());
    let words = if whole {
        span.word_edits(edits[0].replacement)
    } else {
        None
    };
    let mut edits = words.as_deref().unwrap_or(edits);
    let mut out = Vec::new();
    let mut offset = 0;
    let mut removed = 0.;
    let mut trailing = 0.;
    for part in parts {
        if edits.is_empty() {
            out.push(part.clone());
            continue;
        }
        let Some(mut bytes) = part.as_bytes().filter(|s| !s.is_empty()) else {
            if edits[0].start < offset {
                removed -= part.as_f64().unwrap_or_default() * params.unit();
            } else {
                out.push(part.clone());
            }
            continue;
        };
        if span.gap_at(offset) {
            offset += 1;
        }
        let text = font.decode(bytes);
        let start = offset;
        let end = start + text.len();
        let direct = bytes == text.as_bytes() && font.glyph_count(bytes) == bytes.len();
        while offset < end {
            let Some(edit) = edits.first().filter(|e| e.start < end) else {
                out.push(Object::string(bytes));
                offset = end;
                break;
            };
            let inside = offset >= edit.start;
            let cut = if inside {
                edit.end.min(end)
            } else {
                edit.start
            };
            let (piece, tail) = if cut == end {
                (bytes, &[][..])
            } else if direct {
                bytes.split_at(cut - offset)
            } else {
                split_codes(font, bytes, &text[offset - start..cut - start])?
            };
            if inside {
                removed += params.advance(font, piece);
                if cut == edit.end {
                    let delta = removed - edit.emit(&mut out, span, font)?;
                    if whole {
                        // Words in a whole-run edit flow together. Restore the
                        // pen only after the last word, before the next show.
                        trailing += delta;
                    } else if let Some(n) = params.adjustment(delta)? {
                        if cut < span.run.text.len() {
                            // Empty strings are valid no-ops in TJ. Mark the
                            // compensation so a shorter edit inside a word
                            // doesn't turn it into two words after saving.
                            out.extend([
                                Object::String(Vec::new()),
                                0.into(),
                                n,
                                Object::String(Vec::new()),
                            ]);
                        } else {
                            out.push(n);
                        }
                    }
                    removed = 0.;
                    edits = &edits[1..];
                }
            } else {
                out.push(Object::string(piece));
            }
            offset = cut;
            bytes = tail;
        }
    }
    out.extend(params.adjustment(trailing)?);
    Ok(out)
}

// Expand quotes into their state changes before substituting a TJ array.
fn quote_prefix(original: &Operation) -> Vec<Operation> {
    let mut changed = Vec::new();
    if original.operator == "\"" {
        changed.push(Operation::new("Tw", vec![original.operands[0].clone()]));
        changed.push(Operation::new("Tc", vec![original.operands[1].clone()]));
    }
    if matches!(original.operator.as_str(), "'" | "\"") {
        changed.push(Operation::new("T*", vec![]));
    }
    changed
}

fn set_show(ops: &mut Vec<Operation>, index: usize, items: Vec<Object>, rise: Option<(f64, f64)>) {
    let mut changed = quote_prefix(&ops[index]);
    if let Some((_, new)) = rise {
        changed.push(Operation::new("Ts", vec![new.into()]));
    }
    changed.push(Operation::new("TJ", vec![Object::Array(items)]));
    if let Some((old, _)) = rise {
        changed.push(Operation::new("Ts", vec![old.into()]));
    }
    ops.splice(index..=index, changed);
}

// Restore colors explicitly: q/Q aren't portable inside BT/ET. A color can
// require both a space selector and a subsequent component or pattern value.
fn restore_colors(before: &[Operation], out: &mut Vec<Operation>) {
    let mut fill = (None, None);
    let mut stroke = (None, None);
    let mut stack = Vec::new();
    for op in before {
        match op.operator.as_str() {
            "q" => stack.push((fill, stroke)),
            "Q" => {
                if let Some(saved) = stack.pop() {
                    (fill, stroke) = saved;
                }
            }
            "cs" | "g" | "rg" | "k" => fill = (Some(op), None),
            "CS" | "G" | "RG" | "K" => stroke = (Some(op), None),
            "sc" | "scn" => fill.1 = Some(op),
            "SC" | "SCN" => stroke.1 = Some(op),
            _ => {}
        }
    }
    for ((space, value), gray) in [(fill, "g"), (stroke, "G")] {
        out.push(
            space
                .cloned()
                .unwrap_or_else(|| Operation::new(gray, vec![0.into()])),
        );
        out.extend(value.cloned());
    }
}

impl Document {
    /// Decode direct page text in content order. Infer line breaks and spaces
    /// between positioned runs and spaces at word-sized gaps within `TJ` arrays.
    /// Does not descend into Form XObjects or annotation appearances.
    pub fn extract_text(&self, page: usize) -> Result<String> {
        Ok(PageText::read(self, page)?.text)
    }

    /// Return runs in content order, including invisible text. Advances assume
    /// horizontal writing, with the font's available widths or fallback metrics.
    pub fn text_runs(&self, page: usize) -> Result<Vec<TextRun>> {
        Ok(PageText::read(self, page)?
            .spans
            .into_iter()
            .map(|s| s.run)
            .collect())
    }

    /// Replace all nonoverlapping, case-sensitive matches on one page.
    /// Matches can span strings and adjacent runs on a line. The first run's
    /// font must encode the replacement; subset fonts can lack needed glyphs.
    /// Preserves subsequent pen positions using font metrics, without reflow:
    /// longer replacements may overlap nearby content. A match that splits a
    /// multi-character glyph fails without committing any of the page edits.
    pub fn replace_text(&mut self, page: usize, find: &str, replacement: &str) -> Result<usize> {
        self.replace_matches(page, find, replacement, None)
    }

    /// Replace just the zero-based occurrence in content order, returning false if absent.
    pub fn replace_text_occurrence(
        &mut self,
        page: usize,
        find: &str,
        replacement: &str,
        occurrence: usize,
    ) -> Result<bool> {
        Ok(self.replace_matches(page, find, replacement, Some(occurrence))? != 0)
    }

    fn replace_matches(
        &mut self,
        page: usize,
        find: &str,
        replacement: &str,
        occurrence: Option<usize>,
    ) -> Result<usize> {
        search::validate(find)?;
        let mut layout = PageText::read(self, page)?;
        let mut edits: BTreeMap<usize, Vec<Edit<'_>>> = BTreeMap::new();
        let mut count = 0;
        for (found, hit) in layout.matches(find).enumerate() {
            if occurrence.is_some_and(|n| n != found) {
                continue;
            }
            for i in hit.runs.clone() {
                let span = &layout.spans[i];
                edits.entry(i).or_default().push(Edit {
                    start: hit.start.saturating_sub(span.start),
                    end: hit.end.min(span.end()) - span.start,
                    replacement: if i == hit.runs.start { replacement } else { "" },
                });
            }
            count += 1;
            if occurrence.is_some() {
                break;
            }
        }
        if count != 0 && find != replacement {
            // Work from the back: expanding a quote changes later instruction indices.
            for (i, changes) in edits.into_iter().rev() {
                layout.replace(i, &changes)?;
            }
            self.set_operations(page, &layout.ops)?;
        }
        Ok(count)
    }

    /// Replace a complete run by its zero-based index in [`Self::text_runs`].
    /// Re-query indices after edits that remove runs.
    pub fn replace_text_run(&mut self, page: usize, index: usize, replacement: &str) -> Result<()> {
        let mut layout = PageText::read(self, page)?;
        let text = &layout.span(index)?.run.text;
        if text == replacement {
            return Ok(());
        }
        let edit = Edit {
            start: 0,
            end: text.len(),
            replacement,
        };
        layout.replace(index, &[edit])?;
        self.set_operations(page, &layout.ops)
    }

    /// Change just the font for a replacement, for example when an embedded
    /// subset lacks a glyph. Keep the original size, fill and stroke colors,
    /// baseline, text transform and subsequent pen position.
    pub fn replace_text_run_with_font(
        &mut self,
        page: usize,
        index: usize,
        text: &str,
        font: Font,
    ) -> Result<()> {
        self.replace_styled(page, index, text, font, None, false)
    }

    /// Rewrite one horizontal run in [`Self::text_runs`] with a new font, size
    /// and color. Only the new font needs to encode `text`. Its first glyph
    /// stays at the original origin; spacing, rise and rendering mode carry over.
    /// Later text stays in place, so a wider replacement may overlap it.
    /// An empty string deletes the run. Line breaks are not supported.
    pub fn replace_text_run_styled(
        &mut self,
        page: usize,
        index: usize,
        text: &str,
        style: TextStyle,
    ) -> Result<()> {
        self.replace_styled(page, index, text, style.font, Some(style), false)
    }

    /// Like [`Self::replace_text_run_styled`], but temporarily adjust horizontal
    /// scaling (`Tz`) to match the original baseline advance, excluding leading
    /// and trailing `TJ` adjustments. Nonempty runs need nonzero advances.
    pub fn replace_text_run_fitted(
        &mut self,
        page: usize,
        index: usize,
        text: &str,
        style: TextStyle,
    ) -> Result<()> {
        self.replace_styled(page, index, text, style.font, Some(style), true)
    }

    fn replace_styled(
        &mut self,
        page: usize,
        index: usize,
        text: &str,
        font: Font,
        style: Option<TextStyle>,
        fit: bool,
    ) -> Result<()> {
        if text.contains(['\n', '\r']) || style.is_some_and(|s| !s.size.is_finite() || s.size <= 0.)
        {
            return Err(Error::Invalid(
                "expected single-line text and a finite, positive font size".into(),
            ));
        }
        let color = style.map(|s| s.color.components()).transpose()?;
        let resource = font.resource();
        let Some(bytes) = font.encode_lines(self, &resource, text)?.pop() else {
            return self.replace_text_run(page, index, "");
        };
        self.transaction(|doc| {
            let mut layout = PageText::read(doc, page)?;
            let span = layout.span(index)?;
            if span.run.font.is_empty() {
                return Err(Error::Unsupported("no active Tf to restore".into()));
            }
            let at = span.run.operation_index;
            let name = doc.drawing_font(page, resource)?;
            let font = FontCodec::load(doc, &doc.page_resources(page)?, &name)?;
            let mut p = Params {
                size: style.map_or(span.params.size, |s| s.size),
                scale: 1.,
                ..span.params
            };
            let natural = p.advance(&font, &bytes);
            p.scale = span.params.scale;
            let mut changed = quote_prefix(&layout.ops[at]);
            if fit {
                p.scale = span.glyph_advance / natural;
                if !p.scale.is_finite() || p.scale == 0. {
                    return Err(Error::Unsupported(
                        "cannot fit a zero or nonfinite text advance".into(),
                    ));
                }
                changed.push(Operation::new("Tz", vec![(100. * p.scale).into()]));
            }
            changed.push(Operation::new(
                "Tf",
                vec![Object::Name(name), p.size.into()],
            ));
            if let Some(color) = color {
                changed.push(Operation::new("rg", color.clone()));
                changed.push(Operation::new("RG", color));
            }

            // TJ numbers now use the replacement's size and scale. Keep the
            // outer shifts and compensate for the changed glyph advance in
            // text space, without touching either matrix.
            let mut items = Vec::new();
            items.extend(p.adjustment(span.before_glyphs)?);
            items.push(Object::String(bytes));
            items.extend(p.adjustment(span.glyph_advance - natural * p.scale)?);
            items.extend(p.adjustment(span.after_glyphs)?);
            changed.push(Operation::new("TJ", vec![Object::Array(items)]));

            changed.push(Operation::new(
                "Tf",
                vec![Object::name(&span.run.font), span.params.size.into()],
            ));
            if fit {
                changed.push(Operation::new(
                    "Tz",
                    vec![(100. * span.params.scale).into()],
                ));
            }
            if style.is_some() {
                restore_colors(&layout.ops[..at], &mut changed);
            }
            layout.ops.splice(at..=at, changed);
            doc.set_operations(page, &layout.ops)
        })
    }

    /// Move a single run by a page-coordinate delta. Paired TJ adjustments and
    /// temporary text rise leave the pen and the text line matrix intact.
    pub fn move_text_run(&mut self, page: usize, index: usize, dx: f64, dy: f64) -> Result<()> {
        let mut layout = PageText::read(self, page)?;
        let span = layout.span(index)?;
        if dx == 0. && dy == 0. {
            return Ok(());
        }
        let (x, y) = span
            .matrix
            .local_delta(dx, dy)
            .ok_or_else(|| Error::Invalid("nonfinite movement or singular text matrix".into()))?;
        let p = span.params;
        let op_index = span.run.operation_index;
        let mut items = Vec::new();
        items.extend(p.adjustment(x)?);
        items.extend_from_slice(parts(&layout.ops[op_index])?);
        items.extend(p.adjustment(-x)?);
        let rise = (y != 0.).then_some((p.rise, p.rise + y));
        set_show(&mut layout.ops, op_index, items, rise);
        self.set_operations(page, &layout.ops)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Color, Dict, Font, Stream};

    fn page(content: &[u8]) -> Result<Document> {
        let mut doc = Document::new();
        doc.add_page(400., 600.)?;
        let mut font = Dict::new();
        font.insert("Type", Object::name("Font"));
        font.insert("Subtype", Object::name("Type1"));
        font.insert("BaseFont", Object::name("Helvetica"));
        font.insert("Encoding", Object::name("WinAnsiEncoding"));
        font.insert("FirstChar", 32);
        font.insert("LastChar", 126);
        font.insert("Widths", vec![Object::Int(500); 95]);
        doc.set_resource(0, "Font", b"F", font.into())?;
        doc.set_page_content(0, content)?;
        Ok(doc)
    }

    fn near(a: f64, b: f64) {
        assert!((a - b).abs() < 1e-7, "{a} != {b}");
    }

    #[test]
    fn transformed_advances_quotes_and_graphics_state() -> Result<()> {
        let doc = page(
            br#"q 0 2 -3 0 50 100 cm
            BT /F 10 Tf 1 Tc 2 Tw 80 Tz 13 TL 3 Ts 1 Tr 1 0 0 1 5 7 Tm
            [100 (A ) -50 (B)] TJ (C) Tj (D) ' 4 2 (E ) " (F) Tj ET Q
            BT /F 12 Tf 20 30 Td (G) Tj ET"#,
        )?;
        assert_eq!(doc.extract_text(0)?, "A BC\nD\nE F\nG");
        let runs = doc.text_runs(0)?;
        assert_eq!(runs[0].font, b"F");
        assert_eq!(runs[0].render_mode, 1);
        near(runs[0].x, 20.);
        near(runs[0].y, 108.4);
        near(runs[0].width, 32.8);
        near(runs[1].y, 141.2);
        near(runs[2].x, 59.);
        near(runs[2].y, 110.);
        near(runs[3].x, 98.);
        near(runs[4].y, 138.8);
        assert_eq!(runs[5].render_mode, 0);
        near(runs[5].x, 20.);
        near(runs[5].y, 30.);
        near(runs[5].width, 6.);
        Ok(())
    }

    #[test]
    fn replaces_inside_kerned_array_without_shifting_suffix() -> Result<()> {
        let mut doc = page(
            b"BT /F 10 Tf 65 Tz 1 Tc 2 Tw
            [(Pre) 20 (he) -50 (llo!) -30 (Z)] TJ (Tail) Tj ET",
        )?;
        let before = doc.text_runs(0)?;
        assert_eq!(doc.replace_text(0, "hello", "a b")?, 1);
        assert_eq!(doc.extract_text(0)?, "Prea b!ZTail");
        let after = doc.text_runs(0)?;
        near(after[1].x, before[1].x);
        let ops = doc.operations(0)?;
        let items = parts(&ops[after[0].operation_index])?;
        assert_eq!(&items[..2], &[Object::string("Pre"), Object::Int(20)]);
        assert_eq!(
            &items[items.len() - 3..],
            &[Object::string("!"), Object::Int(-30), Object::string("Z"),]
        );
        Ok(())
    }

    #[test]
    fn targets_occurrences_across_instructions_but_not_lines() -> Result<()> {
        let mut doc = page(
            b"BT /F 10 Tf 12 TL (he) Tj [(l) -70 (lo)] TJ (!) Tj
            ( hello hello) Tj (he) ' (llo) ' ET",
        )?;
        let exclamation_x = doc.text_runs(0)?[2].x;
        assert!(doc.replace_text_occurrence(0, "hello", "X", 0)?);
        assert_eq!(doc.extract_text(0)?, "X! hello hello\nhe\nllo");
        near(doc.text_runs(0)?[1].x, exclamation_x);
        assert!(doc.replace_text_occurrence(0, "hello", "end", 1)?);
        assert!(!doc.replace_text_occurrence(0, "hello", "absent", 1)?);
        assert_eq!(doc.replace_text(0, "hello", "end")?, 1);
        assert_eq!(doc.replace_text(0, "end", "Z")?, 2);
        assert_eq!(doc.extract_text(0)?, "X! Z Z\nhe\nllo");
        Ok(())
    }

    #[test]
    fn moving_and_replacing_a_quote_preserves_both_matrices() -> Result<()> {
        let mut doc = page(
            br#"q 2 0 0 3 40 50 cm BT /F 10 Tf 80 Tz 3 Ts
            0 1 -1 0 10 20 Tm 5 -12 TD (before) Tj 4 2 (A B) " (after) Tj
            T* (next) Tj ET Q"#,
        )?;
        let old = doc.text_runs(0)?;
        doc.move_text_run(0, 1, 7., -9.)?;
        doc.replace_text_run(0, 1, "C")?;
        let runs = doc.text_runs(0)?;
        assert_eq!(runs[1].text, "C");
        near(runs[1].x, old[1].x + 7.);
        near(runs[1].y, old[1].y - 9.);
        for i in [0, 2, 3] {
            near(runs[i].x, old[i].x);
            near(runs[i].y, old[i].y);
            near(runs[i].width, old[i].width);
        }
        Ok(())
    }

    fn add_cmap(doc: &mut Document, cmap: &[u8], encoding: &str) -> Result<()> {
        let mut font = Dict::new();
        font.insert("Subtype", Object::name("Type0"));
        font.insert("Encoding", Object::name(encoding));
        font.insert(
            "ToUnicode",
            doc.add_object(Stream::new(Dict::new(), cmap.to_vec())),
        );
        doc.set_resource(0, "Font", b"T", font.into())
    }

    #[test]
    fn styled_subset_replacement_preserves_transforms_pen_and_paint() -> Result<()> {
        let mut doc = page(
            b"q 2 0 0 3 40 50 cm /DeviceRGB cs .25 .5 .75 scn 1 0 1 0 K
            q 1 g 0 G Q BT /T 10 Tf 80 Tz 1 Tc 2 Tw 3 Ts 2 Tr
            0 1 -1 0 10 20 Tm 5 -12 TD <0002> Tj
            [125 <> -25 <0001> -50 <0002> 80 () -30] TJ <0001> Tj T* <0002> Tj ET Q",
        )?;
        add_cmap(
            &mut doc,
            b"2 beginbfchar <0001> <0041> <0002> <0042> endbfchar",
            "Identity-H",
        )?;
        let old = doc.text_runs(0)?;
        assert!(doc.replace_text_run(0, 1, "L €").is_err());
        let style = TextStyle::new(Font::CourierBold, 16.).with_color(Color::BLUE);
        doc.replace_text_run_styled(0, 1, "L €", style)?;
        let doc = Document::from_bytes(&doc.to_bytes()?)?;
        assert_eq!(doc.extract_text(0)?, "BL €A\nB");
        let runs = doc.text_runs(0)?;
        assert_eq!(runs.len(), old.len());
        for (i, run) in runs.iter().enumerate() {
            near(run.x, old[i].x);
            near(run.y, old[i].y);
            assert_eq!(run.render_mode, 2);
            if i != 1 {
                assert_eq!(run.font, b"T");
                near(run.font_size, 10.);
                near(run.width, old[i].width);
            }
        }
        assert_ne!(runs[1].font, b"T");
        near(runs[1].font_size, 16.);
        near(runs[1].width, (3. * 0.6 * 16. + 3. + 2.) * 0.8 * 3.);
        let ops = doc.operations(0)?;
        let at = runs[1].operation_index;
        assert_eq!(ops[at].operator, "TJ");
        assert_eq!(ops.iter().filter(|op| op.operator == "BT").count(), 1);
        assert!(!ops.iter().any(|op| op.operator == "re"));
        for op in crate::parse_content(b"0.0 0.0 1.0 rg 0.0 0.0 1.0 RG")? {
            assert!(ops[runs[0].operation_index + 1..at].contains(&op));
        }
        let restored = &ops[at + 1..runs[2].operation_index];
        assert!(restored.ends_with(&crate::parse_content(
            b"/DeviceRGB cs .25 .5 .75 scn 1 0 1 0 K"
        )?));
        Ok(())
    }

    #[test]
    fn styled_embedded_font_handles_both_quotes_and_word_spacing() -> Result<()> {
        let mut doc = page(
            br#"BT /F 10 Tf 75 Tz 13 TL 10 200 Td (before) Tj (first) ' (old) Tj
            4 2 (second) " (after ) Tj T* (line) Tj ET"#,
        )?;
        let old = doc.text_runs(0)?;
        let mut font = Object::parse(
            b"<< /Subtype /Type0 /Encoding /Identity-H /DescendantFonts [<< /DW 500 /W [1 [750]] >>] >>",
        )?;
        let map = b"2 beginbfchar <0001> <03A9> <0020> <0020> endbfchar";
        let unicode = doc.add_object(Stream::new(Dict::new(), map.to_vec()));
        font.as_dict_mut().unwrap().insert("ToUnicode", unicode);
        let id = doc.add_object(font);
        let style = TextStyle::new(Font::Embedded(id), 16.);
        doc.replace_text_run_styled(0, 1, "Ω", style)?;
        doc.replace_text_run_styled(0, 2, "Ω", style)?;
        doc.replace_text_run_styled(0, 3, "Ω Ω", style)?;
        let doc = Document::from_bytes(&doc.to_bytes()?)?;
        assert_eq!(doc.extract_text(0)?, "before\nΩΩ\nΩ Ωafter \nline");
        let runs = doc.text_runs(0)?;
        let resources = doc.page_resources(0)?;
        let fonts = resources.get("Font").unwrap().as_dict().unwrap();
        assert_eq!(fonts.len(), 2);
        assert_eq!(fonts.get(&runs[3].font), Some(&Object::Ref(id)));
        // Tw doesn't apply to the two-byte <0020>, but Tc still does.
        near(runs[3].width, (2. * 16. + 3. * 2.) * 0.75);
        for (i, run) in runs.iter().enumerate() {
            near(run.x, old[i].x);
            near(run.y, old[i].y);
            if i >= 4 {
                near(run.width, old[i].width);
                assert_eq!(run.font, b"F");
            }
        }
        Ok(())
    }

    #[test]
    fn fitted_run_excludes_outer_adjustments_and_restores_scale() -> Result<()> {
        let mut doc = page(
            b"BT /F 10 Tf 1 Tc 2 Tw 60 Tz .5 1 -1 .5 10 20 Tm
            [200 (a) -80 (b) -75] TJ (tail) Tj ET",
        )?;
        let old = doc.text_runs(0)?;
        doc.replace_text_run_fitted(0, 0, "long word", TextStyle::new(Font::TimesBold, 20.))?;
        assert_eq!(doc.extract_text(0)?, "long wordtail");
        for (run, before) in doc.text_runs(0)?.iter().zip(&old) {
            near(run.x, before.x);
            near(run.y, before.y);
            near(run.end_x, before.end_x);
            near(run.end_y, before.end_y);
        }
        Ok(())
    }

    #[test]
    fn invalid_styled_edits_roll_back_resources_and_content() -> Result<()> {
        let mut doc = page(b"BT /F 10 Tf -5 Tc (A) Tj 0 Tc (tail) Tj ET")?;
        let original = doc.to_bytes()?;
        let count = doc.objects().len();
        let style = TextStyle::new(Font::TimesRoman, 16.);
        for invalid in ["a\nb", "a\r", "漢"] {
            assert!(doc.replace_text_run_styled(0, 0, invalid, style).is_err());
        }
        for invalid in [
            TextStyle::new(Font::Courier, f64::NAN),
            TextStyle::new(Font::Embedded(doc.page_id(0)?), 12.),
            style.with_color(Color::rgb(0., 1.1, 0.)),
        ] {
            assert!(doc.replace_text_run_styled(0, 0, "B", invalid).is_err());
        }
        // A zero target advance fails after staging the replacement font.
        assert!(doc.replace_text_run_fitted(0, 0, "B", style).is_err());
        assert_eq!(doc.objects().len(), count);
        assert_eq!(doc.to_bytes()?, original);
        Ok(())
    }

    #[test]
    fn mixed_width_codes_count_only_standalone_spaces() -> Result<()> {
        let mut doc = page(b"BT /T 10 Tf 3 Tw 1 Tc <4181202042> Tj (B) Tj ET")?;
        let cmap = b"2 begincodespacerange <00> <7F> <8100> <81FF> endcodespacerange
            4 beginbfchar <20> <0020> <41> <0041> <42> <0042> <8120> <00E9> endbfchar";
        add_cmap(&mut doc, cmap, "Custom-H")?;
        assert_eq!(doc.extract_text(0)?, "Aé BB");
        near(doc.text_runs(0)?[1].x, 47.);
        assert_eq!(doc.replace_text(0, "é ", "A")?, 1);
        assert_eq!(doc.extract_text(0)?, "AABB");
        near(doc.text_runs(0)?[1].x, 47.);
        Ok(())
    }

    #[test]
    fn preserves_cmap_aliases_and_refuses_partial_ligatures_atomically() -> Result<()> {
        let mut doc = page(b"BT /T 10 Tf <0003000400020003> Tj /F 10 Tf (fi) Tj ET")?;
        let cmap = b"1 begincodespacerange <0000> <FFFF> endcodespacerange
            4 beginbfchar <0001> <0041> <0002> <0042> <0003> <0041>
            <0004> <00660069> endbfchar";
        add_cmap(&mut doc, cmap, "Identity-H")?;
        assert_eq!(doc.extract_text(0)?, "AfiBAfi");
        let original = doc.page_content(0)?;
        assert!(doc.replace_text(0, "f", "B").is_err());
        assert!(doc.replace_text(0, "fi", "X").is_err());
        assert_eq!(doc.page_content(0)?, original);
        assert_eq!(doc.replace_text(0, "fi", "B")?, 2);
        assert_eq!(doc.extract_text(0)?, "ABBAB");
        let ops = doc.operations(0)?;
        let items = parts(&ops[2])?;
        assert_eq!(items[0], Object::string([0, 3]));
        assert_eq!(items.last(), Some(&Object::string([0, 2, 0, 3])));
        Ok(())
    }
}
