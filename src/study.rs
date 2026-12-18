//! Build a linked reading packet without modifying or rasterizing the source.
use crate::{Bookmark, Color, Document, Error, Font, Rect, Result, TextMatch, TextStyle};

const ROWS: usize = 16;
const INK: Color = Color::rgb8(16, 32, 53);
const TEAL: Color = Color::rgb8(0, 113, 104);
const MUTED: Color = Color::rgb8(75, 97, 119);

// The index uses a fixed-width Latin font. Keep arbitrary Unicode in the
// outline and metadata, and show code points for unsupported index symbols.
fn label(text: &str, width: usize) -> String {
    let mut result = String::new();
    for ch in text.chars().take(width + 1) {
        if ch.is_control() {
            result.push(' ');
        } else if ch.is_ascii() || crate::font::win_ansi_encode(&ch.to_string()).is_ok() {
            result.push(ch);
        } else {
            result.push_str(&format!("U+{:04X}", ch as u32));
        }
    }
    if let Some((i, _)) = result.char_indices().nth(width) {
        result.truncate(i);
        result.pop();
        result.push('…');
    }
    result
}

impl Document {
    /// Build a separate PDF containing each matching page once in source order,
    /// with a linked index, bookmarks and editable highlights. Search is literal
    /// and case-sensitive, like [`Self::search_text`].
    pub fn study_pack(&self, needle: &str) -> Result<Document> {
        self.study_pack_from_matches(needle, &self.search_text(needle)?)
    }

    /// Export an existing ordered result set without re-searching the document.
    /// Use matches from this document and refresh them after any edit.
    pub fn study_pack_from_matches(&self, topic: &str, hits: &[TextMatch]) -> Result<Document> {
        if hits.is_empty() {
            return Err(Error::Invalid("no matching pages for study pack".into()));
        }
        if hits.len() > 100_000 {
            return Err(Error::Limit("use a narrower phrase for the study pack"));
        }
        if hits
            .windows(2)
            .any(|w| (w[0].page, w[0].occurrence) >= (w[1].page, w[1].occurrence))
        {
            return Err(Error::Invalid(
                "expected unique matches in document order".into(),
            ));
        }
        let groups: Vec<_> = hits.chunk_by(|a, b| a.page == b.page).collect();
        let pages: Vec<_> = groups.iter().map(|g| g[0].page).collect();
        let sheets = pages.len().div_ceil(ROWS);
        let mut out = Document::new();
        out.set_metadata("Title", &format!("Study pack: {topic}"))?;
        for _ in 0..sheets {
            out.add_page(612., 792.)?;
        }
        out.import_pages(self, &pages)?;
        let mut outline = Vec::new();
        for (sheet, rows) in groups.chunks(ROWS).enumerate() {
            let mut children = Vec::new();
            let style = |font, size, color| TextStyle::new(font, size).with_color(color);
            out.draw_rect(sheet, Rect::new(0., 672., 612., 120.), None, Some(INK))?;
            out.draw_text_styled(
                sheet,
                "PDFWEAVE   /   STUDY PACK",
                38.,
                755.,
                style(Font::HelveticaBold, 11., Color::rgb8(73, 226, 201)),
            )?;
            out.draw_text_styled(
                sheet,
                &label(topic, 46),
                38.,
                720.,
                style(Font::CourierBold, 19., Color::rgb8(255, 255, 255)),
            )?;
            let summary = format!(
                "{} matches across {} source pages    /    Index {} of {}",
                hits.len(),
                pages.len(),
                sheet + 1,
                sheets
            );
            out.draw_text_styled(
                sheet,
                &summary,
                38.,
                693.,
                style(Font::Helvetica, 11., Color::rgb8(213, 222, 232)),
            )?;
            for (x, title) in [
                (38., "SOURCE"),
                (111., "FIRST MATCH IN CONTEXT"),
                (531., "HITS"),
            ] {
                out.draw_text_styled(sheet, title, x, 645., style(Font::HelveticaBold, 9., MUTED))?;
            }
            for (row, group) in rows.iter().enumerate() {
                let first = &group[0];
                let source = first.page + 1;
                let target = sheets + sheet * ROWS + row;
                let y = 610. - 35. * row as f64;
                let rect = Rect::new(30., y - 11., 552., 32.);
                if row % 2 == 0 {
                    out.draw_rect(sheet, rect, None, Some(Color::rgb8(235, 247, 245)))?;
                }
                out.draw_text_styled(
                    sheet,
                    &format!("p. {source}"),
                    38.,
                    y,
                    style(Font::HelveticaBold, 11., TEAL),
                )?;
                out.draw_text_styled(
                    sheet,
                    &label(&first.excerpt, 65),
                    111.,
                    y,
                    style(Font::Courier, 10., INK),
                )?;
                out.draw_text_styled(
                    sheet,
                    &group.len().to_string(),
                    531.,
                    y,
                    style(Font::HelveticaBold, 11., TEAL),
                )?;
                out.add_page_link(sheet, rect, target)?;
                children.push(Bookmark::new(
                    format!("Page {source} — {}", first.excerpt),
                    target,
                ));
                for hit in *group {
                    out.highlight_quads(target, hit.bounds, &hit.quads, Color::YELLOW)?;
                }
            }
            out.draw_text_styled(
                sheet,
                "Open a row to read the highlighted page. Page numbers refer to the original PDF.",
                38.,
                39.,
                style(Font::Helvetica, 10., MUTED),
            )?;
            outline.push(
                Bookmark::new(format!("Index {} — {topic}", sheet + 1), sheet)
                    .with_children(children),
            );
        }
        out.set_bookmarks(&outline)?;
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linked_index_spans_pages_without_duplicating_source_or_changing_content() -> Result<()> {
        let mut doc = Document::new();
        for i in 0..19 {
            doc.add_page(400., 500.)?;
            if i != 1 && i != 5 {
                doc.draw_text(i, &format!("Café {i} — sampling rate"), 30., 400., 12.)?;
            }
        }
        doc.draw_text(0, "sampling rate", 50., 370., 12.)?;
        doc.rotate_page(18, 90)?;
        let before = doc.to_bytes()?;
        assert!(doc.study_pack("no match").is_err());
        let saved = Document::from_bytes(&doc.study_pack("sampling rate")?.to_bytes()?)?;
        assert_eq!(saved.page_count()?, 19);
        assert_eq!(saved.page_link_target(0, 0)?, Some(2));
        assert_eq!(saved.page_link_target(1, 0)?, Some(18));
        assert_eq!(saved.annotations(2)?.len(), 2);
        assert_eq!(saved.page_link_target(2, 0)?, None);
        assert_eq!(saved.rotation(18)?, 90);
        assert_eq!(saved.page_content(18)?, doc.page_content(18)?);
        assert_eq!(saved.page_content(3)?, doc.page_content(2)?);
        let outline = saved.bookmarks()?;
        assert_eq!(outline[1].children[0].page, Some(18));
        assert!(outline[1].children[0].title.contains("Café 18"));
        assert_eq!(doc.to_bytes()?, before);
        Ok(())
    }
}
