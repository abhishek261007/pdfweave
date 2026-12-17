//! Per-content font resources. Only the font's own units-to-em transform belongs
//! here; the text matrix and the page's Y flip are applied by the painter.
use crate::{Dict, Document, Error, ObjId, Object, Result};
use std::{
    collections::{BTreeSet, HashMap},
    fs::File,
    io::Read,
    path::PathBuf,
    sync::Arc,
};
use tiny_skia::{Path, PathBuilder, Transform};
use ttf_parser::{Face, GlyphId, OutlineBuilder, PlatformId, cff, fonts_in_collection};

const MAX_FONTS: usize = 128;
const MAX_PROGRAM: usize = 32 << 20;
const MAX_PROGRAM_BYTES: usize = 64 << 20;
const MAX_GLYPHS: usize = 16_384;
const MAX_SEGMENTS: usize = 1 << 19;
const MAX_GLYPH_SEGMENTS: usize = 16_384;

#[derive(Default)]
pub(super) struct FontStore {
    fonts: HashMap<Vec<u8>, Font>,
    programs: Programs,
    glyphs: usize,
    segments: usize,
    warnings: BTreeSet<String>,
}

struct Font {
    base: String,
    style: Style,
    embedded: Option<Embedded>,
    // Within one resource the original code determines its Unicode expansion.
    // Keep the bytes (including leading zeros), and cache missing glyphs too.
    paths: HashMap<Vec<u8>, Option<Arc<Path>>>,
}

impl FontStore {
    pub(super) fn outline(
        &mut self,
        doc: &Document,
        resources: &Dict,
        name: &[u8],
        code: &[u8],
        text: &str,
    ) -> Result<Option<Arc<Path>>> {
        if !text.is_empty() && text.chars().all(char::is_whitespace) {
            return Ok(None);
        }
        if name.len() > 255 || !(1..=4).contains(&code.len()) {
            return Err(Error::Unsupported("font name or glyph code length".into()));
        }
        if !self.fonts.contains_key(name) {
            if self.fonts.len() >= MAX_FONTS {
                return Err(Error::Limit("renderer font resources"));
            }
            let font = Font::load(doc, resources, name, &mut self.programs);
            self.fonts.insert(name.to_vec(), font);
        }
        let font = self.fonts.get_mut(name).unwrap();
        let path = if let Some(cached) = font.paths.get(code) {
            cached.clone()
        } else {
            let ch = character(text);
            let path = font
                .embedded
                .as_ref()
                .and_then(|program| program.outline(code, ch))
                .or_else(|| {
                    let (path, file) = self.programs.substitute(font.style, ch?)?;
                    self.warnings
                        .insert(format!("substituted font /{} with {file}", font.base));
                    Some(path)
                })
                .map(Arc::new);
            // Each segment adds at most three points. Keep rendering uncached
            // once either the entry or the geometry budget has been used up.
            let segments = path.as_ref().map_or(0, |p| p.len());
            if self.glyphs < MAX_GLYPHS && self.segments + segments <= MAX_SEGMENTS {
                font.paths.insert(code.to_vec(), path.clone());
                self.glyphs += 1;
                self.segments += segments;
            }
            path
        };
        path.map(Some)
            .ok_or_else(|| Error::Unsupported(format!("glyph {code:02X?} in font /{}", font.base)))
    }

    pub(super) fn substitutions(&self) -> Vec<String> {
        self.warnings.iter().cloned().collect()
    }
}

// A ToUnicode expansion still represents a single glyph. Never silently draw
// just the first letter, or the text decoder's missing-mapping marker.
fn character(text: &str) -> Option<char> {
    Some(match text {
        "ff" => 'ﬀ',
        "fi" => 'ﬁ',
        "fl" => 'ﬂ',
        "ffi" => 'ﬃ',
        "ffl" => 'ﬄ',
        _ => {
            let mut chars = text.chars();
            let ch = chars.next()?;
            if chars.next().is_some() || ch.is_control() || ch == char::REPLACEMENT_CHARACTER {
                return None;
            }
            ch
        }
    })
}

fn field<'a>(doc: &'a Document, dict: &'a Dict, key: impl AsRef<[u8]>) -> Option<&'a Object> {
    doc.resolve(dict.get(key)?)
        .ok()
        .filter(|o| !matches!(o, Object::Null))
}

impl Font {
    fn load(doc: &Document, resources: &Dict, name: &[u8], programs: &mut Programs) -> Self {
        let empty = Dict::new();
        let font = field(doc, resources, "Font")
            .and_then(Object::as_dict)
            .and_then(|fonts| field(doc, fonts, name))
            .and_then(Object::as_dict)
            .unwrap_or(&empty);
        let descendant = field(doc, font, "DescendantFonts")
            .and_then(Object::as_array)
            .and_then(|a| a.first())
            .and_then(|o| doc.resolve(o).ok())
            .and_then(Object::as_dict)
            .unwrap_or(font);
        let descriptor = field(doc, descendant, "FontDescriptor")
            .and_then(Object::as_dict)
            .unwrap_or(&empty);
        let base = field(doc, descendant, "BaseFont")
            .or_else(|| field(doc, font, "BaseFont"))
            .or_else(|| field(doc, descriptor, "FontName"))
            .and_then(Object::as_name)
            .unwrap_or(if name.is_empty() { b"Helvetica" } else { name });
        let base = String::from_utf8_lossy(&base[..base.len().min(255)]).into_owned();
        let metric = |key| {
            field(doc, descriptor, key)
                .and_then(Object::as_f64)
                .unwrap_or(0.)
        };
        let style = Style::new(
            &base,
            metric("Flags") as i64,
            metric("FontWeight"),
            metric("ItalicAngle"),
        );
        let embedded = descriptor
            .get("FontFile2")
            .or_else(|| descriptor.get("FontFile3"))
            .and_then(|file| programs.stream(doc, file, MAX_PROGRAM))
            .map(|data| Embedded {
                data,
                mapping: Mapping::load(doc, font, descendant, programs),
            });
        Self {
            base,
            style,
            embedded,
            paths: HashMap::new(),
        }
    }
}

#[derive(Default)]
struct Programs {
    bytes: usize,
    streams: HashMap<ObjId, Option<Arc<[u8]>>>,
    files: HashMap<PathBuf, Option<Box<[u8]>>>,
    candidates: HashMap<Style, Vec<PathBuf>>,
}

impl Programs {
    fn stream(&mut self, doc: &Document, object: &Object, max: usize) -> Option<Arc<[u8]>> {
        let id = object.as_ref_id();
        if let Some(cached) = id.and_then(|id| self.streams.get(&id)) {
            return cached.as_ref().filter(|data| data.len() <= max).cloned();
        }
        let limit = max.min(MAX_PROGRAM_BYTES - self.bytes);
        let stream = doc.resolve(object).ok()?.as_stream()?;
        let data = if stream.dict.contains_key("Filter") {
            doc.decode_stream(stream, limit).ok().map(Arc::<[u8]>::from)
        } else {
            (stream.data.len() <= limit).then(|| stream.data.clone())
        };
        self.bytes += data.as_ref().map_or(0, |b| b.len());
        if let Some(id) = id {
            self.streams.insert(id, data.clone());
        }
        data
    }

    fn substitute(&mut self, style: Style, ch: char) -> Option<(Path, &str)> {
        let paths = self
            .candidates
            .entry(style)
            .or_insert_with(|| style.paths(std::env::consts::OS));
        for path in paths.iter() {
            if !self.files.contains_key(path) {
                let data = (|| {
                    let mut file = File::open(path).ok()?;
                    let len = usize::try_from(file.metadata().ok()?.len()).ok()?;
                    if len > MAX_PROGRAM.min(MAX_PROGRAM_BYTES - self.bytes) {
                        return None;
                    }
                    let mut data = vec![0; len].into_boxed_slice();
                    file.read_exact(&mut data).ok()?;
                    self.bytes += len;
                    Some(data)
                })();
                self.files.insert(path.clone(), data);
            }
            let Some(data) = &self.files[path] else {
                continue;
            };
            // Collections such as Helvetica.ttc contain several styles.
            let count = fonts_in_collection(data).unwrap_or(1).min(32);
            let face = (0..count)
                .filter_map(|i| Face::parse(data, i).ok())
                .filter_map(|f| Some((f.glyph_index(ch)?, f)))
                .min_by_key(|(_, f)| {
                    let italic = f.is_italic() || f.is_oblique();
                    u8::from(style.bold != f.is_bold()) + u8::from(style.italic != italic)
                });
            if let Some((gid, face)) = face
                && let Some(outline) = face_outline(&face, gid)
            {
                return Some((outline, path.file_name()?.to_str()?));
            }
        }
        None
    }
}

struct Embedded {
    data: Arc<[u8]>,
    mapping: Mapping,
}

enum Mapping {
    Simple(HashMap<u8, String>),
    Identity,
    CidToGid(Arc<[u8]>),
    Unicode,
}

impl Mapping {
    fn load(doc: &Document, font: &Dict, descendant: &Dict, programs: &mut Programs) -> Self {
        let encoding = field(doc, font, "Encoding");
        if field(doc, font, "Subtype").is_some_and(|s| s.is_name("Type0")) {
            // Only the Identity CMaps allow the original character code to
            // be used as a CID. An absent CIDToGIDMap defaults to Identity.
            if !encoding.is_some_and(|e| e.is_name("Identity-H") || e.is_name("Identity-V")) {
                return Self::Unicode;
            }
            return match descendant.get("CIDToGIDMap") {
                None => Self::Identity,
                Some(o) if doc.resolve(o).is_ok_and(|o| o.is_name("Identity")) => Self::Identity,
                Some(o) => programs
                    .stream(doc, o, 2 * 65_536)
                    .map_or(Self::Unicode, Self::CidToGid),
            };
        }

        // A subset may have custom names for which there is no Unicode text.
        let mut names = HashMap::new();
        if let Some(diff) = encoding
            .and_then(Object::as_dict)
            .and_then(|d| field(doc, d, "Differences"))
            .and_then(Object::as_array)
        {
            let mut code = None;
            for item in diff.iter().take(1024) {
                let Ok(item) = doc.resolve(item) else { break };
                if let Some(n) = item.as_i64() {
                    code = u8::try_from(n).ok();
                } else if let Some(b) = code {
                    if let Some(name) = item.as_name().filter(|s| s.len() <= 255)
                        && let Ok(name) = std::str::from_utf8(name)
                    {
                        names.insert(b, name.to_owned());
                    }
                    code = b.checked_add(1);
                }
            }
        }
        Self::Simple(names)
    }

    fn glyph(
        &self,
        face: Option<&Face<'_>>,
        table: Option<cff::Table<'_>>,
        code: &[u8],
        ch: Option<char>,
    ) -> Option<GlyphId> {
        let unicode = || face?.glyph_index(ch?);
        match self {
            Self::Unicode => unicode(),
            Self::CidToGid(map) => {
                let index = usize::from(u16::from_be_bytes(code.try_into().ok()?)) * 2;
                Some(GlyphId(u16::from_be_bytes(
                    map.get(index..index + 2)?.try_into().ok()?,
                )))
            }
            Self::Identity => {
                let cid = u16::from_be_bytes(code.try_into().ok()?);
                if let Some(table) = table
                    && table.glyph_cid(GlyphId(0)).is_some()
                    && table.glyph_cid(GlyphId(cid)) != Some(cid)
                {
                    // In CID-keyed CFF the charset maps in the other direction.
                    return (1..table.number_of_glyphs().min(4096))
                        .map(GlyphId)
                        .find(|&g| table.glyph_cid(g) == Some(cid));
                }
                Some(GlyphId(cid))
            }
            Self::Simple(names) => {
                let &[b] = code else { return unicode() };
                names
                    .get(&b)
                    .and_then(|name| {
                        face.and_then(|f| f.glyph_index_by_name(name))
                            .or_else(|| table?.glyph_index_by_name(name))
                    })
                    .or_else(unicode)
                    .or_else(|| legacy_glyph(face?, b))
                    .or_else(|| table?.glyph_index(b))
            }
        }
    }
}

fn legacy_glyph(face: &Face<'_>, byte: u8) -> Option<GlyphId> {
    let code = u32::from(byte);
    for sub in face.tables().cmap?.subtables {
        let id = match (sub.platform_id, sub.encoding_id) {
            (PlatformId::Windows, 0) => [0, 0xf000, 0xf100, 0xf200]
                .into_iter()
                .find_map(|base| sub.glyph_index(base + code)),
            (PlatformId::Macintosh, 0) => sub.glyph_index(code),
            _ => None,
        };
        if id.is_some() {
            return id;
        }
    }
    None
}

impl Embedded {
    fn outline(&self, code: &[u8], ch: Option<char>) -> Option<Path> {
        // A Type1C FontFile3 is a bare CFF1 table, without an sfnt wrapper.
        if self.data.first() == Some(&1) {
            let table = cff::Table::parse(&self.data)?;
            let gid = self.mapping.glyph(None, Some(table), code, ch)?;
            if gid.0 == 0 || gid.0 >= table.number_of_glyphs() {
                return None;
            }
            let mut builder = Outline(PathBuilder::new());
            table.outline(gid, &mut builder).ok()?;
            let m = table.matrix();
            builder.finish(Transform::from_row(m.sx, m.ky, m.kx, m.sy, m.tx, m.ty))
        } else {
            let face = Face::parse(&self.data, 0).ok()?;
            let gid = self
                .mapping
                .glyph(Some(&face), face.tables().cff, code, ch)?;
            face_outline(&face, gid)
        }
    }
}

fn face_outline(face: &Face<'_>, gid: GlyphId) -> Option<Path> {
    if gid.0 == 0 || gid.0 >= face.number_of_glyphs() {
        return None;
    }
    let mut builder = Outline(PathBuilder::new());
    face.outline_glyph(gid, &mut builder)?;
    let scale = 1. / f32::from(face.units_per_em());
    builder.finish(Transform::from_scale(scale, scale))
}

// A composite outline can expand far beyond the size of its program. The
// callbacks can't abort parsing, so stop accumulating and reject partial ink.
struct Outline(PathBuilder);

impl Outline {
    fn finish(self, transform: Transform) -> Option<Path> {
        if self.0.len() >= MAX_GLYPH_SEGMENTS || !transform.is_valid() {
            return None;
        }
        self.0.finish()?.transform(transform)
    }
}

impl OutlineBuilder for Outline {
    fn move_to(&mut self, x: f32, y: f32) {
        if self.0.len() < MAX_GLYPH_SEGMENTS {
            self.0.move_to(x, y);
        }
    }
    fn line_to(&mut self, x: f32, y: f32) {
        if self.0.len() < MAX_GLYPH_SEGMENTS {
            self.0.line_to(x, y);
        }
    }
    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        if self.0.len() < MAX_GLYPH_SEGMENTS {
            self.0.quad_to(x1, y1, x, y);
        }
    }
    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        if self.0.len() < MAX_GLYPH_SEGMENTS {
            self.0.cubic_to(x1, y1, x2, y2, x, y);
        }
    }
    fn close(&mut self) {
        if self.0.len() < MAX_GLYPH_SEGMENTS {
            self.0.close();
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Family {
    Sans,
    Serif,
    Mono,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Style {
    family: Family,
    bold: bool,
    italic: bool,
}

impl Style {
    fn new(base: &str, flags: i64, weight: f64, angle: f64) -> Self {
        let name = base.rsplit('+').next().unwrap_or(base).to_ascii_lowercase();
        let has = |parts: &[&str]| parts.iter().any(|p| name.contains(p));
        let family = if flags & 1 != 0 || has(&["courier", "mono", "consolas", "menlo"]) {
            Family::Mono
        } else if flags & 2 != 0
            || !name.contains("sans")
                && has(&[
                    "times", "serif", "roman", "georgia", "cambria", "garamond", "palatino",
                    "minion",
                ])
        {
            Family::Serif
        } else {
            Family::Sans
        };
        Self {
            family,
            bold: flags & (1 << 18) != 0
                || weight >= 600.
                || has(&["bold", "black", "heavy", "demi"]),
            italic: flags & 64 != 0 || angle != 0. || has(&["italic", "oblique", "slanted"]),
        }
    }

    // All paths are selected from known local files; never use a PDF name as
    // a path. Prefer the metrically close Core 14 substitutes in the right style.
    fn paths(self, os: &str) -> Vec<PathBuf> {
        let (win, mac, native, liberation, dejavu) = match self.family {
            Family::Sans => ("arial", "Arial", "Helvetica", "Sans", "Sans"),
            Family::Serif => ("times", "Times New Roman", "Times", "Serif", "Serif"),
            Family::Mono => ("cour", "Courier New", "Courier", "Mono", "SansMono"),
        };
        let style = usize::from(self.bold) + 2 * usize::from(self.italic);
        let mut paths = Vec::new();
        match os {
            "windows" => {
                let dir = PathBuf::from(
                    std::env::var_os("WINDIR").unwrap_or_else(|| r"C:\Windows".into()),
                )
                .join("Fonts");
                let suffix = ["", "bd", "i", "bi"][style];
                paths.push(dir.join(format!("{win}{suffix}.ttf")));
                if style != 0 {
                    paths.push(dir.join(format!("{win}.ttf")));
                }
                for file in [
                    "segoeui.ttf",
                    "seguisym.ttf",
                    "msyh.ttc",
                    "msgothic.ttc",
                    "malgun.ttf",
                ] {
                    paths.push(dir.join(file));
                }
            }
            "macos" => {
                let suffix = ["", " Bold", " Italic", " Bold Italic"][style];
                for dir in ["/System/Library/Fonts/Supplemental", "/Library/Fonts"] {
                    paths.push(PathBuf::from(dir).join(format!("{mac}{suffix}.ttf")));
                }
                let dir = PathBuf::from("/System/Library/Fonts");
                paths.push(dir.join(format!("{native}.ttc")));
                for file in ["Apple Symbols.ttf", "ZapfDingbats.ttf", "PingFang.ttc"] {
                    paths.push(dir.join(file));
                }
            }
            _ => {
                let variant = ["Regular", "Bold", "Italic", "BoldItalic"][style];
                let suffix = if self.family == Family::Serif {
                    ["", "-Bold", "-Italic", "-BoldItalic"][style]
                } else {
                    ["", "-Bold", "-Oblique", "-BoldOblique"][style]
                };
                for dir in [
                    "truetype/liberation2",
                    "truetype/liberation",
                    "liberation",
                    "TTF",
                ] {
                    paths.push(
                        format!("/usr/share/fonts/{dir}/Liberation{liberation}-{variant}.ttf")
                            .into(),
                    );
                }
                for dir in ["truetype/dejavu", "dejavu", "TTF"] {
                    paths.push(format!("/usr/share/fonts/{dir}/DejaVu{dejavu}{suffix}.ttf").into());
                }
                for file in [
                    "truetype/dejavu/DejaVuSans.ttf",
                    "truetype/noto/NotoSans-Regular.ttf",
                    "noto/NotoSans-Regular.ttf",
                    "truetype/noto/NotoSansSymbols2-Regular.ttf",
                    "opentype/noto/NotoSansCJK-Regular.ttc",
                ] {
                    paths.push(PathBuf::from("/usr/share/fonts").join(file));
                }
            }
        }
        paths
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Stream;

    // Minimal sfnt. Only U+03A9 has a cmap entry; GID 1 is a triangle
    // crossing the baseline, with 1024 units per em.
    fn triangle() -> Vec<u8> {
        let cmap = [1u32, 0x3000a, 12, 12 << 16, 28, 0, 1, 0x3a9, 0x3a9, 1]
            .into_iter()
            .flat_map(u32::to_be_bytes)
            .collect();
        let mut head = vec![0; 54];
        head[18] = 4;
        let mut glyf: Vec<_> = [1i16, 0, -128, 512, 768, 2, 0]
            .into_iter()
            .flat_map(i16::to_be_bytes)
            .collect();
        glyf.extend([1, 1, 1]);
        glyf.extend(
            [0i16, 512, -256, -128, 0, 896]
                .into_iter()
                .flat_map(i16::to_be_bytes),
        );
        glyf.push(0);
        let tables = [
            (b"cmap", cmap),
            (b"glyf", glyf),
            (b"head", head),
            (b"hhea", vec![0; 36]),
            (b"loca", vec![0, 0, 0, 0, 0, 15]),
            (b"maxp", vec![0, 1, 0, 0, 0, 2]),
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
    fn simple_unicode_and_identity_cids_share_program_but_not_code_mappings() -> Result<()> {
        let mut doc = Document::new();
        let data = triangle();
        let file = doc.add_object(Stream::compressed(Dict::new(), &data)?);
        let desc = doc.add_object(Object::parse(format!("<</FontFile2 {file}>>").as_bytes())?);
        let mut map = vec![0; 516];
        map[515] = 1; // CID 257 -> GID 1
        let map_id = doc.add_object(Stream::compressed(Dict::new(), &map)?);
        let res = Object::parse(
            format!(
                "<</Font <<
             /Simple <</Subtype/TrueType/FontDescriptor {desc}>>
             /Mapped <</Subtype/Type0/Encoding/Identity-H/DescendantFonts
                [<</Subtype/CIDFontType2/FontDescriptor {desc}/CIDToGIDMap {map_id}>>]>>
             /Direct <</Subtype/Type0/Encoding/Identity-H/DescendantFonts
                [<</Subtype/CIDFontType2/FontDescriptor {desc}>>]>>
             >>>>"
            )
            .as_bytes(),
        )?;
        let res = res.as_dict().unwrap();
        let mut store = FontStore::default();
        let path = store.outline(&doc, res, b"Simple", b"X", "Ω")?.unwrap();
        let bounds = path.bounds();
        assert_eq!(
            (bounds.right(), bounds.top(), bounds.bottom()),
            (0.5, -0.125, 0.75)
        );
        let cached = store.outline(&doc, res, b"Simple", b"X", "Ω")?.unwrap();
        assert!(Arc::ptr_eq(&cached, &path));
        let mapped = store.outline(&doc, res, b"Mapped", &[1, 1], "�")?.unwrap();
        let direct = store.outline(&doc, res, b"Direct", &[0, 1], "�")?.unwrap();
        assert!(mapped == path && direct == path);
        for code in [[0, 1], [1, 2]] {
            assert!(matches!(
                store.outline(&doc, res, b"Mapped", &code, "�"),
                Err(Error::Unsupported(_))
            ));
        }
        assert_eq!(store.programs.bytes, data.len() + map.len());
        assert!(store.substitutions().is_empty());
        Ok(())
    }

    #[test]
    fn bare_type1c_custom_encoding_and_cubic_outline() -> Result<()> {
        let mut doc = Document::new();
        let data = vec![
            1, 0, 4, 1, 0, 1, 1, 1, 2, b'F', // Header and Name INDEX.
            0, 1, 1, 1, 5, 162, 15, 165, 17, // charset at 23, CharStrings at 26.
            0, 0, 0, 0, 0, 0, 34, // Empty strings and subrs; SID 34 = A.
            0, 2, 1, 1, 2, 13, 14, // .notdef
            139, 139, 21, 139, 239, 239, 139, 139, 39, 8, 14, // rmoveto, rrcurveto, endchar
        ];
        let mut dict = Dict::new();
        dict.insert("Subtype", Object::name("Type1C"));
        let file = doc.add_object(Stream::new(dict, data));
        let res = Object::parse(
            format!(
                "<</Font<</F<</Subtype/Type1/Encoding<</Differences[42 /A]>>
             /FontDescriptor<</FontFile3 {file}>>>>>>>>"
            )
            .as_bytes(),
        )?;
        let mut store = FontStore::default();
        let res = res.as_dict().unwrap();
        let path = store.outline(&doc, res, b"F", b"*", "�")?.unwrap();
        assert_eq!(path.points().len(), 4);
        assert!((path.points()[1].y - 0.1).abs() < 1e-6);
        assert!(store.outline(&doc, res, b"F", b"A", "A")?.unwrap() == path);
        assert!(store.substitutions().is_empty());
        Ok(())
    }

    #[test]
    fn local_variants_and_substitution_warnings() -> Result<()> {
        let style = Style::new("ABCDEF+Courier-BoldOblique", 0, 0., 0.);
        for (os, file) in [
            ("windows", "courbi.ttf"),
            ("macos", "Courier New Bold Italic.ttf"),
            ("linux", "LiberationMono-BoldItalic.ttf"),
            ("linux", "DejaVuSansMono-BoldOblique.ttf"),
        ] {
            assert!(style.paths(os).iter().any(|p| p.ends_with(file)));
        }
        let serif = Style::new("Unknown", 2, 700., -12.);
        assert!(
            serif
                .paths("linux")
                .iter()
                .any(|p| p.ends_with("DejaVuSerif-BoldItalic.ttf"))
        );
        let doc = Document::new();
        let res = Object::parse(
            b"<</Font<</F<</Subtype/Type1/BaseFont/ABCDEF+Courier-BoldOblique>>>>>>",
        )?;
        let res = res.as_dict().unwrap();
        let mut store = FontStore::default();
        // Keep the test independent of what fonts happen to be installed.
        let file = style.paths(std::env::consts::OS).remove(0);
        store
            .programs
            .files
            .insert(file, Some(triangle().into_boxed_slice()));
        assert!(store.outline(&doc, res, b"F", b" ", "\u{a0}")?.is_none());
        assert!(store.substitutions().is_empty());
        for code in [b"x", b"y"] {
            assert!(store.outline(&doc, res, b"F", code, "Ω")?.is_some());
        }
        let warnings = store.substitutions();
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("Courier-BoldOblique"));
        Ok(())
    }

    #[test]
    fn oversized_outlines_never_return_partial_ink() {
        let mut outline = Outline(PathBuilder::new());
        outline.move_to(0., 0.);
        for i in 0..2 * MAX_GLYPH_SEGMENTS {
            outline.line_to(i as f32, 1.);
        }
        assert!(outline.0.len() <= MAX_GLYPH_SEGMENTS);
        assert!(outline.finish(Transform::identity()).is_none());
    }
}
