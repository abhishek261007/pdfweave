use crate::{
    Document, Error, Object, PageViewport, PlacementKind, Rect, Result, text::glyph_runs_for,
};

/// Type of a selectable page object, in its own native index space.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HitKind {
    Text,
    Image,
    Form,
    Annotation,
    Path,
}

/// Snapshot of a selectable object. Refresh after edits that change object order.
#[derive(Clone, Debug, PartialEq)]
pub struct Hit {
    pub kind: HitKind,
    /// Zero-based run, placement, annotation or vector path index.
    pub index: usize,
    pub bounds: Rect,
    pub text: Option<String>,
}

fn inside(rect: Rect, x: f64, y: f64) -> bool {
    x >= rect.x && y >= rect.y && x <= rect.x + rect.width && y <= rect.y + rect.height
}

// PDF text markup quads store top-left, top-right, bottom-left, bottom-right.
fn inside_quad(q: [f64; 8], x: f64, y: f64) -> bool {
    let mut side = 0.;
    for (a, b) in [(0, 2), (2, 6), (6, 4), (4, 0)] {
        let cross = (q[b] - q[a]) * (y - q[a + 1]) - (q[b + 1] - q[a + 1]) * (x - q[a]);
        if cross.abs() <= 1e-9 {
            continue;
        }
        if side * cross < 0. {
            return false;
        }
        side = cross;
    }
    side != 0.
}

impl Document {
    /// Pick in page coordinates. Annotations are above page content; content
    /// is selected in reverse painting order. Transparent pixels and arbitrary
    /// clipping paths are not tested. A Form is selected as one placement.
    pub fn hit_test(&self, page: usize, x: f64, y: f64) -> Result<Option<Hit>> {
        if !x.is_finite() || !y.is_finite() {
            return Err(Error::Invalid("invalid hit point".into()));
        }
        if !inside(self.crop_box(page)?, x, y) || !inside(self.media_box(page)?, x, y) {
            return Ok(None);
        }
        for annotation in self.annotations(page)?.into_iter().rev() {
            if !inside(annotation.bounds, x, y) {
                continue;
            }
            if let Some(entry) = self.annotation_entries(page)?.get(annotation.index)
                && let Some(dict) = self.resolve(entry)?.as_dict()
            {
                if crate::forms::entry(self, dict, "F")?
                    .and_then(Object::as_i64)
                    .unwrap_or(0)
                    & (1 | 2 | 32)
                    != 0
                {
                    continue;
                }
                if let Some(points) = dict.get("QuadPoints")
                    && let Some(points) = self.resolve(points)?.as_array()
                    && !points.is_empty()
                    && points.len().is_multiple_of(8)
                    && !points.as_chunks::<8>().0.iter().any(|q| {
                        let coords = std::array::from_fn(|i| {
                            self.resolve(&q[i])
                                .ok()
                                .and_then(Object::as_f64)
                                .unwrap_or(f64::NAN)
                        });
                        inside_quad(coords, x, y)
                    })
                {
                    continue;
                }
            }
            return Ok(Some(Hit {
                kind: HitKind::Annotation,
                index: annotation.index,
                bounds: annotation.bounds,
                text: annotation.contents,
            }));
        }
        let mut best = None;
        let mut record = |order: usize, hit: Hit| {
            if best.as_ref().is_none_or(|(prev, _)| *prev < order) {
                best = Some((order, hit));
            }
        };
        let ops = self.operations(page)?;
        for (index, g) in glyph_runs_for(self, &self.page_resources(page)?, &ops)?
            .into_iter()
            .enumerate()
            .rev()
        {
            if !matches!(g.run.render_mode, 3 | 7)
                && inside(g.bounds, x, y)
                && g.glyphs.iter().any(|glyph| inside_quad(glyph.quad, x, y))
            {
                record(
                    g.run.operation_index,
                    Hit {
                        kind: HitKind::Text,
                        index,
                        bounds: g.bounds,
                        text: Some(g.run.text),
                    },
                );
                break;
            }
        }
        for item in self.placements_in(page, &ops)?.into_iter().rev() {
            if !inside(item.bounds, x, y) || !item.contains(x, y) {
                continue;
            }
            let kind = match item.kind {
                PlacementKind::Image => HitKind::Image,
                PlacementKind::Form => HitKind::Form,
            };
            record(
                item.operation_index,
                Hit {
                    kind,
                    index: item.occurrence,
                    bounds: item.bounds,
                    text: None,
                },
            );
            break;
        }
        for path in self.vector_paths(page)?.into_iter().rev() {
            if path.contains(x, y) {
                record(
                    path.operation_index,
                    Hit {
                        kind: HitKind::Path,
                        index: path.index,
                        bounds: path.bounds,
                        text: None,
                    },
                );
                break;
            }
        }
        Ok(best.map(|(_, hit)| hit))
    }

    /// Pick using pixels in a page preview, measured from its upper-left corner.
    pub fn hit_test_pixel(
        &self,
        page: usize,
        viewport: &PageViewport,
        x: f64,
        y: f64,
    ) -> Result<Option<Hit>> {
        if page != viewport.page {
            return Err(Error::Invalid("viewport belongs to another page".into()));
        }
        if x < 0. || y < 0. || x >= viewport.width as f64 || y >= viewport.height as f64 {
            return Ok(None);
        }
        let (x, y) = viewport.pixel_to_page(x, y);
        self.hit_test(page, x, y)
    }
}
