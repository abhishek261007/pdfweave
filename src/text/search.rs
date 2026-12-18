use super::{PageText, parts};
use crate::{Color, Document, Error, Rect, Result};
use std::ops::Range;

/// One non-overlapping direct-page match, in content order. `occurrence` can
/// be passed straight to [`Document::replace_text_occurrence`]. Coordinates are
/// unrotated page units. The vertical extents estimate the font's em box.
#[derive(Clone, Debug, PartialEq)]
pub struct TextMatch {
    pub page: usize,
    pub occurrence: usize,
    /// Short, single-line context for a result list, in reading order.
    pub excerpt: String,
    pub runs: Range<usize>,
    pub bounds: Rect,
    /// One quadrilateral per covered run, in PDF text markup order
    /// (top-left, top-right, bottom-left, bottom-right).
    pub quads: Vec<[f64; 8]>,
}

pub(super) struct MatchRange {
    pub(super) start: usize,
    pub(super) end: usize,
    pub(super) runs: Range<usize>,
}

// Bound both scans even on a page with no line breaks and thousands of
// occurrences. Prefer whole words on either side of the matched phrase.
fn excerpt(text: &str, hit: &MatchRange) -> String {
    let prefix = &text[..hit.start];
    let mut left = prefix
        .char_indices()
        .rev()
        .take(22)
        .take_while(|&(_, c)| !matches!(c, '\n' | '\r'))
        .last()
        .map_or(hit.start, |(i, _)| i);
    let clipped = left > 0 && !prefix[..left].ends_with(['\n', '\r']);
    if clipped && !prefix[..left].ends_with(char::is_whitespace) {
        left += prefix[left..]
            .find(char::is_whitespace)
            .unwrap_or(hit.start - left);
    }
    let mut result = String::with_capacity(72);
    if clipped {
        result.push('…');
    }
    let tail = &text[left..];
    let end = tail
        .char_indices()
        .take(64)
        .enumerate()
        .find(|(i, (_, c))| *i == 63 || matches!(c, '\n' | '\r'));
    if let Some((_, (at, next))) = end {
        let mut piece = &tail[..at];
        if !next.is_whitespace()
            && let Some(space) = piece.rfind(char::is_whitespace)
            && left + space >= hit.end
        {
            piece = &piece[..space];
        }
        result.push_str(piece.trim());
        if !matches!(next, '\n' | '\r') {
            result.push('…');
        }
    } else {
        result.push_str(tail.trim());
    }
    result
}

impl PageText {
    pub(super) fn matches<'a>(&'a self, needle: &'a str) -> impl Iterator<Item = MatchRange> + 'a {
        self.text.match_indices(needle).filter_map(|(start, _)| {
            let end = start + needle.len();
            let first = self.spans.partition_point(|s| s.end() <= start);
            let past = self.spans.partition_point(|s| s.start < end);
            // Synthesized separators between runs or inside TJ have no
            // glyphs of their own. Matches may cross them but need glyphs
            // at both ends.
            if first >= past
                || self.spans[first].start > start
                || self.spans[past - 1].end() < end
                || self.spans[first].gap_at(start - self.spans[first].start)
                || self.spans[past - 1].gap_at(end - 1 - self.spans[past - 1].start)
            {
                return None;
            }
            Some(MatchRange {
                start,
                end,
                runs: first..past,
            })
        })
    }

    fn locate(&self, page: usize, needle: &str) -> Result<Vec<TextMatch>> {
        let mut matches = Vec::new();
        let mut ranges = Vec::new();
        for (occurrence, m) in self.matches(needle).enumerate() {
            if occurrence >= 100_000 {
                return Err(Error::Limit("text matches on one page"));
            }
            matches.push(TextMatch {
                page,
                occurrence,
                excerpt: excerpt(&self.text, &m),
                runs: m.runs.clone(),
                bounds: Rect::new(0., 0., 0., 0.),
                quads: Vec::new(),
            });
            ranges.push(m);
        }
        // Each matched run is measured once, even if it contains thousands
        // of hits. Keep original TJ adjustments, rise, spacing, and scaling.
        let mut first = 0;
        for (index, span) in self.spans.iter().enumerate() {
            while first < ranges.len() && ranges[first].runs.end <= index {
                first += 1;
            }
            if first == ranges.len() {
                break;
            }
            if !ranges[first].runs.contains(&index) {
                continue;
            }
            let params = span.params;
            let font = &self.fonts[&span.run.font];
            let mut offset = span.start;
            let mut x = 0.;
            let mut at = first;
            let mut start_x = None;
            let em = params.size.abs();
            let top = params.rise + 0.8 * em;
            let bottom = params.rise - 0.2 * em;
            for part in parts(&self.ops[span.run.operation_index])? {
                if let Some(n) = part.as_f64() {
                    x -= n * params.unit();
                    continue;
                }
                let bytes = part
                    .as_bytes()
                    .ok_or_else(|| Error::Invalid("bad text array".into()))?;
                if !bytes.is_empty() && span.gap_at(offset - span.start) {
                    offset += 1;
                }
                for (code, text) in font.glyphs(bytes) {
                    let next = offset + text.len();
                    let end_x = x + params.advance(font, code);
                    while let Some(hit) = ranges.get(at).filter(|m| m.start < next) {
                        let left = *start_x.get_or_insert(x);
                        if hit.end.min(span.end()) > next {
                            break;
                        }
                        let (a, b) = span.matrix.point(left, top);
                        let (c, d) = span.matrix.point(end_x, top);
                        let (e, f) = span.matrix.point(left, bottom);
                        let (g, h) = span.matrix.point(end_x, bottom);
                        let quad = [a, b, c, d, e, f, g, h];
                        if !quad.iter().all(|v| v.is_finite()) {
                            return Err(Error::Invalid("nonfinite match geometry".into()));
                        }
                        matches[at].quads.push(quad);
                        at += 1;
                        start_x = None;
                    }
                    offset = next;
                    x = end_x;
                }
            }
        }
        for m in &mut matches {
            let (mut x, mut y) = (f64::INFINITY, f64::INFINITY);
            let (mut right, mut top) = (f64::NEG_INFINITY, f64::NEG_INFINITY);
            for q in &m.quads {
                for &[px, py] in q.as_chunks::<2>().0 {
                    x = x.min(px);
                    y = y.min(py);
                    right = right.max(px);
                    top = top.max(py);
                }
            }
            if m.quads.is_empty() {
                return Err(Error::Invalid("no glyphs for match".into()));
            }
            m.bounds = Rect::new(x, y, right - x, top - y);
        }
        Ok(matches)
    }
}

pub(super) fn validate(needle: &str) -> Result<()> {
    if needle.is_empty() || needle.contains(['\n', '\r']) {
        return Err(Error::Invalid(
            "search text must be nonempty and single-line".into(),
        ));
    }
    Ok(())
}

impl Document {
    /// Find literal, case-sensitive text, including across kerned strings and
    /// adjacent runs. A hit inside a ligature covers the entire glyph.
    pub fn find_text(&self, page: usize, needle: &str) -> Result<Vec<TextMatch>> {
        validate(needle)?;
        PageText::read(self, page)?.locate(page, needle)
    }

    /// Search direct page text across the document in page order.
    pub fn search_text(&self, needle: &str) -> Result<Vec<TextMatch>> {
        validate(needle)?;
        let mut matches = Vec::new();
        for page in 0..self.page_count()? {
            let hits = self.find_text(page, needle)?;
            if matches.len() + hits.len() > 1_000_000 {
                return Err(Error::Limit("document text matches"));
            }
            matches.extend(hits);
        }
        Ok(matches)
    }

    /// Replace on every page or none. Missing glyphs and decoding failures on
    /// a later page roll back earlier edits.
    pub fn replace_text_all(&mut self, find: &str, replacement: &str) -> Result<usize> {
        validate(find)?;
        self.transaction(|doc| {
            let mut count = 0;
            for page in 0..doc.page_count()? {
                count += doc.replace_text(page, find, replacement)?;
            }
            Ok(count)
        })
    }

    /// Add an editable highlight annotation to each match on one page.
    pub fn highlight_text(&mut self, page: usize, needle: &str, color: Color) -> Result<usize> {
        let hits = self.find_text(page, needle)?;
        if hits.is_empty() {
            return Ok(0);
        }
        self.transaction(|doc| {
            for hit in &hits {
                doc.highlight_quads(page, hit.bounds, &hit.quads, color)?;
            }
            Ok(hits.len())
        })
    }
}
