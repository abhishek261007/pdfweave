//! Preview process plates consistently for paths, glyphs and raster samples.
use crate::{Color, Document, Error, Object, Result};

/// Source component for each of C, M, Y and K. `/None` still occupies a
/// sample in a DeviceN palette, but never deposits ink.
#[derive(Clone, Copy)]
pub(super) struct Plates {
    pub channels: usize,
    source: [Option<usize>; 4],
    named: bool,
}

impl Plates {
    pub const CMYK: Self = Self {
        channels: 4,
        source: [Some(0), Some(1), Some(2), Some(3)],
        named: false,
    };

    pub fn read(doc: &Document, kind: &[u8], names: &Object) -> Result<Self> {
        let invalid = || Error::Invalid("process colorants".into());
        let names = doc.resolve(names)?;
        let names = match kind {
            b"Separation" => std::slice::from_ref(names),
            b"DeviceN" => names.as_array().ok_or_else(invalid)?,
            _ => return Err(invalid()),
        };
        if !(1..=32).contains(&names.len()) {
            return Err(invalid());
        }
        let mut source = [None; 4];
        for (i, name) in names.iter().enumerate() {
            let plate = match doc.resolve(name)?.as_name().ok_or_else(invalid)? {
                b"Cyan" => 0,
                b"Magenta" => 1,
                b"Yellow" => 2,
                b"Black" => 3,
                b"All" if kind == b"Separation" => {
                    source.fill(Some(i));
                    continue;
                }
                b"None" => continue,
                _ => return Err(Error::Unsupported("spot ink tint transform".into())),
            };
            if source[plate].replace(i).is_some() {
                return Err(invalid());
            }
        }
        if source == [None; 4] {
            return Err(Error::Unsupported("non-marking color space".into()));
        }
        Ok(Self {
            channels: names.len(),
            source,
            named: true,
        })
    }

    pub fn initial(self) -> Color {
        // Separation and DeviceN start at full tint. DeviceCMYK starts at black.
        if self.named {
            self.color(|_| 1.)
        } else {
            Color::BLACK
        }
    }

    pub fn color(self, sample: impl Fn(usize) -> f64) -> Color {
        let [c, m, y, k] = self.source.map(|index| index.map_or(0., &sample));
        // Interpolate paper, process inks and their overprints in display RGB.
        // This avoids neon primaries from treating ink as an RGB complement.
        // A print profile, dot gain and paper stock can change these swatches.
        let mix = |a: f64, b: f64, t: f64| a + (b - a) * t;
        let channel = |[cyan, magenta, blue, yellow, green, red, dark]: [f64; 7]| {
            let cm = mix(mix(255., cyan, c), mix(magenta, blue, c), m);
            let cmy = mix(mix(yellow, green, c), mix(red, dark, c), m);
            mix(cm, cmy, y) * (1. - k) / 255.
        };
        Color::rgb(
            channel([0., 236., 46., 255., 0., 237., 30.]),
            channel([174., 0., 49., 242., 166., 28., 30.]),
            channel([239., 140., 146., 0., 81., 36., 30.]),
        )
    }
}
