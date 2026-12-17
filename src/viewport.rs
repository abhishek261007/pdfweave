use crate::{Document, Error, Object, Rect, Result};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Matrix(pub [f64; 6]);

impl Matrix {
    pub const IDENTITY: Self = Self([1., 0., 0., 1., 0., 0.]);

    /// Compose in PDF order: the right-hand transform acts first.
    pub fn concat(self, rhs: Self) -> Self {
        let [a, b, c, d, e, f] = self.0;
        let [x, y, z, w, u, v] = rhs.0;
        Self([
            a * x + c * y,
            b * x + d * y,
            a * z + c * w,
            b * z + d * w,
            a * u + c * v + e,
            b * u + d * v + f,
        ])
    }

    pub fn point(self, x: f64, y: f64) -> (f64, f64) {
        let [a, b, c, d, e, f] = self.0;
        (a * x + c * y + e, b * x + d * y + f)
    }

    pub fn inverse(self) -> Option<Self> {
        let [a, b, c, d, e, f] = self.0;
        let det = a * d - b * c;
        let m = [d, -b, -c, a, c * f - d * e, b * e - a * f].map(|n| n / det);
        m.iter().all(|n| n.is_finite()).then_some(Self(m))
    }

    pub fn bounds(self, r: Rect) -> Rect {
        let (x, y) = self.point(r.x, r.y);
        let [a, b, c, d, ..] = self.0;
        let axis = |u: f64, v: f64| {
            let (p, q) = (u * r.width, v * r.height);
            (p.min(0.) + q.min(0.), p.abs() + q.abs())
        };
        let (dx, w) = axis(a, c);
        let (dy, h) = axis(b, d);
        Rect::new(x + dx, y + dy, w, h)
    }
}

/// Conversion between unrotated PDF user space and top-left preview pixels.
/// Accounts for `/CropBox`, `/MediaBox`, `/UserUnit` and clockwise `/Rotate`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PageViewport {
    pub width: u32,
    pub height: u32,
    pub(crate) transform: Matrix,
    inverse: Matrix,
    pub(crate) page: usize,
}

impl PageViewport {
    pub fn page_to_pixel(&self, x: f64, y: f64) -> (f64, f64) {
        self.transform.point(x, y)
    }

    pub fn pixel_to_page(&self, x: f64, y: f64) -> (f64, f64) {
        self.inverse.point(x, y)
    }

    /// Axis-aligned pixel bounds, with `x` and `y` at the upper left.
    pub fn rect_to_pixels(&self, rect: Rect) -> Rect {
        self.transform.bounds(rect)
    }

    pub fn pixels_to_rect(&self, rect: Rect) -> Rect {
        self.inverse.bounds(rect)
    }
}

impl Document {
    /// Compute a preview mapping without decoding page content or allocating pixels.
    pub fn viewport(&self, page: usize, dpi: f64) -> Result<PageViewport> {
        let media = self.media_box(page)?;
        let crop = self.crop_box(page)?;
        let unit = match self.page_dict(page)?.get("UserUnit") {
            None | Some(Object::Null) => 1.,
            Some(v) => self
                .resolve(v)?
                .as_f64()
                .ok_or_else(|| Error::Invalid("invalid /UserUnit".into()))?,
        };
        if !(unit > 0. && unit <= 75000. && dpi.is_finite() && dpi > 0.) {
            return Err(Error::Invalid(
                "expected positive finite DPI and /UserUnit".into(),
            ));
        }
        let left = media.x.max(crop.x);
        let bottom = media.y.max(crop.y);
        let right = (media.x + media.width).min(crop.x + crop.width);
        let top = (media.y + media.height).min(crop.y + crop.height);
        let (w, h) = (right - left, top - bottom);
        if w <= 0. || h <= 0. {
            return Err(Error::Invalid("empty visible page area".into()));
        }
        let s = dpi * unit / 72.;
        let (matrix, w, h) = match self.rotation(page)? {
            0 => ([s, 0., 0., -s, -s * left, s * top], w, h),
            90 => ([0., s, s, 0., -s * bottom, -s * left], h, w),
            180 => ([-s, 0., 0., s, s * right, -s * bottom], w, h),
            270 => ([0., -s, -s, 0., s * top, s * right], h, w),
            _ => {
                return Err(Error::Unsupported(
                    "page rotation not a multiple of 90 degrees".into(),
                ));
            }
        };
        let (width, height) = ((w * s).ceil(), (h * s).ceil());
        if !(1.0..=16384.).contains(&width)
            || !(1.0..=16384.).contains(&height)
            || width * height > 24_000_000.
        {
            return Err(Error::Limit("preview dimensions; lower the DPI"));
        }
        let transform = Matrix(matrix);
        let inverse = transform
            .inverse()
            .ok_or_else(|| Error::Invalid("invalid viewport transform".into()))?;
        Ok(PageViewport {
            width: width as u32,
            height: height as u32,
            transform,
            inverse,
            page,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn nonzero_crop_with_user_units_in_all_orientations() -> Result<()> {
        let mut doc = Document::new();
        doc.add_page(300., 200.)?;
        doc.set_crop_box(0, Rect::new(20., 35., 100., 50.))?;
        doc.page_dict_mut(0)?.insert("UserUnit", 2);
        for (i, expected) in [(0., 100.), (0., 0.), (200., 0.), (100., 200.)]
            .into_iter()
            .enumerate()
        {
            let v = doc.viewport(0, 72.)?;
            assert_eq!(v.page_to_pixel(20., 35.), expected);
            assert_eq!(
                (v.width, v.height),
                if i % 2 == 0 { (200, 100) } else { (100, 200) }
            );
            let r = Rect::new(25., 40., 10., 12.);
            assert_eq!(v.pixels_to_rect(v.rect_to_pixels(r)), r);
            doc.rotate_page(0, 90)?;
        }
        assert!(doc.viewport(0, f64::NAN).is_err());
        assert!(doc.viewport(0, 1e9).is_err());
        Ok(())
    }
}
