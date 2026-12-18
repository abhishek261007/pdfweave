//! Character codes in page content are font-specific, not PDF text strings.
//! Always split the bytes the same way for extraction, advances and editing.
use crate::{Dict, Document, Error, Object, Result, syntax::Parser};
use std::collections::{BTreeMap, HashMap};

const MAX_CMAP_BYTES: usize = 8 << 20;
const MAX_CODES: usize = 65_536;
const MAX_TEXT_BYTES: usize = 64 << 20;

fn field<'a>(
    doc: &'a Document,
    dict: &'a Dict,
    key: impl AsRef<[u8]>,
) -> Result<Option<&'a Object>> {
    Ok(dict
        .get(key)
        .map(|o| doc.resolve(o))
        .transpose()?
        .filter(|o| !matches!(o, Object::Null)))
}

// Keep the length: <01> and <0001> are distinct character codes.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct Code {
    len: u8,
    value: u32,
}

impl Code {
    fn byte(b: u8) -> Self {
        Self {
            len: 1,
            value: b.into(),
        }
    }

    fn read(bytes: &[u8]) -> Self {
        Self {
            len: bytes.len() as u8,
            value: bytes.iter().fold(0, |v, &b| (v << 8) | u32::from(b)),
        }
    }

    fn append(self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.value.to_be_bytes()[4 - usize::from(self.len)..]);
    }
}

#[derive(Clone, Debug, Default)]
struct CMap {
    text: BTreeMap<Code, String>,
    spaces: Vec<(Code, u32)>,
}

impl CMap {
    fn parse(data: &[u8]) -> Result<Self> {
        let mut p = Parser::new(data, 0);
        let mut map = Self::default();
        let mut previous = &b""[..];
        let mut budget = MAX_CODES;
        let mut byte_budget = MAX_CMAP_BYTES;
        loop {
            p.skip_ws();
            let rest = &data[p.position()..];
            if rest.is_empty() {
                break;
            }
            // Ignore the PostScript prolog. Don't treat operators inside names,
            // comments or literal strings as mapping instructions.
            if matches!(rest[0], b'/' | b'(') || (rest[0] == b'<' && !rest.starts_with(b"<<")) {
                p.object()?;
                previous = b"";
                continue;
            }
            let op = p.token()?;
            let end = match op {
                b"begincodespacerange" => &b"endcodespacerange"[..],
                b"beginbfchar" => b"endbfchar",
                b"beginbfrange" => b"endbfrange",
                _ => {
                    previous = op;
                    continue;
                }
            };
            let count = std::str::from_utf8(previous)
                .ok()
                .and_then(|s| s.parse::<usize>().ok())
                .ok_or_else(|| Error::Invalid("ToUnicode block count".into()))?;
            if count > MAX_CODES {
                return Err(Error::Limit("ToUnicode block count"));
            }
            for _ in 0..count {
                let start = cmap_code(&mut p, data)?;
                let last = if op == b"beginbfchar" {
                    start
                } else {
                    cmap_code(&mut p, data)?
                };
                if last.len != start.len || last.value < start.value {
                    return Err(Error::Invalid("bad ToUnicode code range".into()));
                }
                if op == b"begincodespacerange" {
                    if map.spaces.len() >= 256 {
                        return Err(Error::Limit("ToUnicode codespaces"));
                    }
                    map.spaces.push((start, last.value));
                    continue;
                }
                // Charge ranges before expansion, even when overwriting earlier
                // mappings. Compute the difference before adding one (u32::MAX).
                let delta = (last.value - start.value) as usize;
                if delta >= budget {
                    return Err(Error::Limit("ToUnicode mappings"));
                }
                budget -= delta + 1;
                p.skip_ws();
                let array = op == b"beginbfrange" && data.get(p.position()) == Some(&b'[');
                if array {
                    p.token()?;
                }
                let mut dst = Vec::new();
                for value in start.value..=last.value {
                    if array || value == start.value {
                        dst = cmap_string(&mut p, data)?;
                        if dst.len() > 512 {
                            return Err(Error::Limit("ToUnicode destination length"));
                        }
                        if dst.is_empty() || dst.len() % 2 != 0 {
                            return Err(Error::Invalid("expected UTF-16BE in ToUnicode".into()));
                        }
                    } else {
                        // bfrange increments the big-endian string, not a Unicode scalar.
                        for byte in dst.iter_mut().rev() {
                            *byte = byte.wrapping_add(1);
                            if *byte != 0 {
                                break;
                            }
                        }
                    }
                    byte_budget = byte_budget
                        .checked_sub(dst.len())
                        .ok_or(Error::Limit("expanded ToUnicode"))?;
                    let units = dst
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .copied()
                        .map(u16::from_be_bytes);
                    let text = char::decode_utf16(units)
                        .map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER))
                        .collect();
                    map.text.insert(Code { value, ..start }, text);
                }
                if array && p.token()? != b"]" {
                    return Err(Error::Invalid("ToUnicode bfrange array length".into()));
                }
            }
            if p.token()? != end {
                return Err(Error::Invalid("unterminated ToUnicode block".into()));
            }
            previous = b"";
        }
        map.spaces.sort_unstable();
        Ok(map)
    }

    fn fixed_len(&self, fallback: u8) -> u8 {
        let mut lens = self
            .spaces
            .iter()
            .map(|(first, _)| first.len)
            .chain(self.text.keys().map(|code| code.len));
        let first = lens.next().unwrap_or(fallback);
        if lens.all(|len| len == first) {
            first
        } else {
            0
        }
    }
}

fn cmap_string(p: &mut Parser<'_>, data: &[u8]) -> Result<Vec<u8>> {
    p.skip_ws();
    let rest = &data[p.position()..];
    if (rest.starts_with(b"(") || (rest.starts_with(b"<") && !rest.starts_with(b"<<")))
        && let Object::String(s) = p.object()?
    {
        return Ok(s);
    }
    Err(Error::Invalid("expected string in ToUnicode".into()))
}

fn cmap_code(p: &mut Parser<'_>, data: &[u8]) -> Result<Code> {
    let code = cmap_string(p, data)?;
    if !(1..=4).contains(&code.len()) {
        return Err(Error::Invalid("ToUnicode code must have 1-4 bytes".into()));
    }
    Ok(Code::read(&code))
}

#[derive(Clone, Debug)]
struct Widths {
    values: Vec<f64>,
    default: f64,
}

fn number(obj: &Object) -> Result<f64> {
    obj.as_f64()
        .filter(|v| v.is_finite() && v.abs() <= 1e9)
        .ok_or_else(|| Error::Invalid("invalid font metric".into()))
}

fn cid(obj: &Object) -> Result<usize> {
    obj.as_i64()
        .and_then(|v| u16::try_from(v).ok())
        .map(usize::from)
        .ok_or_else(|| Error::Invalid("invalid CID in W".into()))
}

impl Widths {
    fn cid(doc: &Document, font: &Dict, identity: bool) -> Result<Self> {
        let mut widths = Self {
            values: Vec::new(),
            default: 1.0,
        };
        let Some(descendants) = field(doc, font, "DescendantFonts")? else {
            return Ok(widths);
        };
        let first = descendants
            .as_array()
            .and_then(|a| a.first())
            .ok_or_else(|| Error::Invalid("empty DescendantFonts".into()))?;
        let descendant = doc
            .resolve(first)?
            .as_dict()
            .ok_or_else(|| Error::Invalid("expected descendant CIDFont".into()))?;
        if let Some(dw) = field(doc, descendant, "DW")? {
            widths.default = number(dw)? / 1000.0;
        }
        // Only Identity-H makes a character code interchangeable with a CID.
        if !identity {
            return Ok(widths);
        }
        let Some(w) = field(doc, descendant, "W")? else {
            return Ok(widths);
        };
        let mut items = w
            .as_array()
            .ok_or_else(|| Error::Invalid("expected W array".into()))?
            .iter();
        let mut budget = MAX_CODES;
        let missing = || Error::Invalid("incomplete CID widths".into());
        while let Some(start) = items.next() {
            let start = cid(doc.resolve(start)?)?;
            let next = doc.resolve(items.next().ok_or_else(missing)?)?;
            let count = if let Some(array) = next.as_array() {
                array.len()
            } else {
                cid(next)?.checked_sub(start).ok_or_else(missing)? + 1
            };
            if count == 0 || count > budget || count > MAX_CODES - start {
                return Err(Error::Limit("CID widths"));
            }
            budget -= count;
            let end = start + count;
            if widths.values.len() < end {
                widths.values.resize(end, widths.default);
            }
            let span = &mut widths.values[start..end];
            if let Some(array) = next.as_array() {
                for (slot, obj) in span.iter_mut().zip(array) {
                    *slot = number(doc.resolve(obj)?)? / 1000.0;
                }
            } else {
                span.fill(number(doc.resolve(items.next().ok_or_else(missing)?)?)? / 1000.0);
            }
        }
        Ok(widths)
    }
}

/// An owned font resource. Widths are horizontal advances in ems.
#[derive(Clone, Debug)]
pub struct FontCodec {
    cmap: CMap,
    fixed_len: u8,
    inverse: HashMap<String, Code>,
    sequence_lengths: Vec<usize>,
    widths: Widths,
}

impl FontCodec {
    pub fn load(doc: &Document, resources: &Dict, font_name: &[u8]) -> Result<Self> {
        let fonts = field(doc, resources, "Font")?
            .and_then(Object::as_dict)
            .ok_or_else(|| Error::Invalid("missing Font resources".into()))?;
        let font = field(doc, fonts, font_name)?
            .and_then(Object::as_dict)
            .ok_or_else(|| {
                Error::Invalid(format!(
                    "missing font /{}",
                    String::from_utf8_lossy(font_name)
                ))
            })?;
        let to_unicode = field(doc, font, "ToUnicode")?
            .map(|o| {
                let stream = o
                    .as_stream()
                    .ok_or_else(|| Error::Invalid("expected ToUnicode stream".into()))?;
                CMap::parse(&doc.decode_stream(stream, MAX_CMAP_BYTES)?)
            })
            .transpose()?;
        let subtype = field(doc, font, "Subtype")?.and_then(Object::as_name);
        if subtype == Some(b"Type0") {
            let identity =
                field(doc, font, "Encoding")?.is_some_and(|enc| enc.is_name("Identity-H"));
            let widths = Widths::cid(doc, font, identity)?;
            // Identity maps to CIDs, not Unicode. Never synthesize a Unicode
            // inverse just because the character codes happen to fit in u16.
            return Ok(Self::new(to_unicode.unwrap_or_default(), widths, 2, |_| {
                true
            }));
        }
        Self::simple(doc, font, to_unicode)
    }

    fn new(cmap: CMap, widths: Widths, default_len: u8, usable: impl Fn(Code) -> bool) -> Self {
        let fixed_len = cmap.fixed_len(default_len);
        let mut inverse = HashMap::new();
        let mut sequence_lengths = Vec::new();
        // Sorted by length then code, so duplicate mappings are deterministic.
        for (&code, s) in &cmap.text {
            if !usable(code)
                || s.is_empty()
                || s.contains(['\0', '\u{fffd}', '\u{fffe}', '\u{ffff}'])
            {
                continue;
            }
            if s.chars().nth(1).is_some() {
                sequence_lengths.push(s.len());
            }
            inverse.entry(s.clone()).or_insert(code);
        }
        sequence_lengths.sort_unstable_by(|a, b| b.cmp(a));
        sequence_lengths.dedup();
        Self {
            cmap,
            fixed_len,
            inverse,
            sequence_lengths,
            widths,
        }
    }

    fn next_code(&self, bytes: &[u8]) -> Code {
        if self.fixed_len != 0 {
            return Code::read(&bytes[..bytes.len().min(usize::from(self.fixed_len))]);
        }
        let mut found = None;
        for len in 1..=bytes.len().min(4) {
            let code = Code::read(&bytes[..len]);
            if self.cmap.spaces.is_empty() {
                // Some producers omit the codespace. Prefer a complete long
                // mapping over two shorter ones when the prefixes overlap.
                if self.cmap.text.contains_key(&code) {
                    found = Some(code);
                }
            } else if self.cmap.spaces.iter().any(|&(first, last)| {
                first.len == code.len && (first.value..=last).contains(&code.value)
            }) {
                return code;
            }
        }
        found.unwrap_or_else(|| Code::byte(bytes[0]))
    }

    fn codes<'a>(&'a self, mut bytes: &'a [u8]) -> impl Iterator<Item = Code> + 'a {
        std::iter::from_fn(move || {
            if bytes.is_empty() {
                return None;
            }
            let code = self.next_code(bytes);
            bytes = &bytes[usize::from(code.len)..];
            Some(code)
        })
    }

    /// Return original glyph codes alongside their Unicode expansion. A code
    /// may map to multiple scalars and must remain intact at edit boundaries.
    pub(crate) fn glyphs<'a>(
        &'a self,
        mut bytes: &'a [u8],
    ) -> impl Iterator<Item = (&'a [u8], &'a str)> {
        std::iter::from_fn(move || {
            if bytes.is_empty() {
                return None;
            }
            let code = self.next_code(bytes);
            let (glyph, rest) = bytes.split_at(usize::from(code.len));
            bytes = rest;
            Some((glyph, self.cmap.text.get(&code).map_or("�", String::as_str)))
        })
    }

    pub fn decode(&self, bytes: &[u8]) -> String {
        let mut text = String::with_capacity(bytes.len().min(MAX_TEXT_BYTES));
        for (_, s) in self.glyphs(bytes) {
            if text.len() + s.len() > MAX_TEXT_BYTES {
                text.push(char::REPLACEMENT_CHARACTER);
                break;
            }
            text.push_str(s);
        }
        text
    }

    fn encoding(&self, rest: &str, ch: char) -> Option<(usize, Code)> {
        self.sequence_lengths
            .iter()
            .copied()
            .chain(std::iter::once(ch.len_utf8()))
            .find_map(|n| self.inverse.get(rest.get(..n)?).map(|&code| (n, code)))
    }

    pub fn encode(&self, text: &str) -> Result<Vec<u8>> {
        if text.len() > MAX_TEXT_BYTES {
            return Err(Error::Limit("font text length"));
        }
        let mut bytes = Vec::with_capacity(text.len());
        let mut rest = text;
        while let Some(ch) = rest.chars().next() {
            let (len, code) = self.encoding(rest, ch).ok_or_else(|| missing_glyph(ch))?;
            code.append(&mut bytes);
            rest = &rest[len..];
        }
        if self.fixed_len == 0 && self.decode(&bytes) != text {
            return Err(Error::Unsupported("ambiguous font character codes".into()));
        }
        Ok(bytes)
    }

    fn code_width(&self, code: Code) -> f64 {
        self.widths
            .values
            .get(code.value as usize)
            .copied()
            .unwrap_or(self.widths.default)
    }

    pub fn width(&self, bytes: &[u8]) -> f64 {
        self.codes(bytes).map(|code| self.code_width(code)).sum()
    }

    /// Advance of a writable space, in ems. A subset can have no space code
    /// at all even when the document contains long stretches of prose.
    pub(crate) fn space_width(&self) -> Option<f64> {
        let width = self.code_width(*self.inverse.get(" ")?);
        (width > 0.).then_some(width)
    }

    pub fn glyph_count(&self, bytes: &[u8]) -> usize {
        self.codes(bytes).count()
    }
}

impl Document {
    /// First character missing from a page font for a single-line edit.
    /// Pass the resource name from [`crate::TextRun::font`]. This checks the
    /// same ligatures as replacement and allows positioned spaces.
    pub fn missing_text_glyph(&self, page: usize, font: &[u8], text: &str) -> Result<Option<char>> {
        let codec = if font.is_empty() {
            FontCodec::default()
        } else {
            FontCodec::load(self, &self.page_resources(page)?, font)?
        };
        let mut rest = text;
        while let Some(ch) = rest.chars().next() {
            if let Some((n, _)) = codec.encoding(rest, ch) {
                rest = &rest[n..];
            } else if ch == ' ' {
                rest = &rest[1..];
            } else {
                return Ok(Some(ch));
            }
        }
        Ok(None)
    }
}

fn missing_glyph(ch: char) -> Error {
    Error::Unsupported(format!(
        "font has no usable glyph for {ch:?} (U+{:04X})",
        ch as u32
    ))
}

impl Default for FontCodec {
    fn default() -> Self {
        let cmap = base_map(b"WinAnsiEncoding");
        let widths = base_widths(b"Helvetica", &cmap);
        Self::new(cmap, widths, 1, |_| true)
    }
}

impl FontCodec {
    fn simple(doc: &Document, font: &Dict, to_unicode: Option<CMap>) -> Result<Self> {
        let name = field(doc, font, "BaseFont")?
            .and_then(Object::as_name)
            .unwrap_or_default();
        let subset = name.get(6) == Some(&b'+') && name[..6].iter().all(u8::is_ascii_uppercase);
        let face = if subset { &name[7..] } else { name };
        let subtype = field(doc, font, "Subtype")?.and_then(Object::as_name);
        let descriptor = field(doc, font, "FontDescriptor")?.and_then(Object::as_dict);
        let embedded = descriptor.is_some_and(|d| {
            ["FontFile", "FontFile2", "FontFile3"]
                .iter()
                .any(|k| d.contains_key(k))
        });
        let encoding = field(doc, font, "Encoding")?;
        let enc_dict = encoding.and_then(Object::as_dict);
        let explicit = match enc_dict {
            Some(dict) => field(doc, dict, "BaseEncoding")?.and_then(Object::as_name),
            None => encoding.and_then(Object::as_name),
        };
        let base = explicit.unwrap_or(match face {
            b"Symbol" => b"Symbol",
            b"ZapfDingbats" => b"ZapfDingbats",
            _ if subtype == Some(b"Type1") || subtype == Some(b"MMType1") => b"StandardEncoding",
            _ => b"WinAnsiEncoding",
        });
        let mut fallback = base_map(base);
        let mut named = [false; 256];
        if let Some(dict) = enc_dict
            && let Some(diff) = field(doc, dict, "Differences")?
        {
            let items = diff
                .as_array()
                .ok_or_else(|| Error::Invalid("expected Differences array".into()))?;
            if items.len() > 1024 {
                return Err(Error::Limit("font Differences"));
            }
            let mut index = None;
            for item in items {
                let item = doc.resolve(item)?;
                if let Some(n) = item.as_i64() {
                    index = Some(
                        u8::try_from(n).map_err(|_| Error::Invalid("Differences code".into()))?,
                    );
                    continue;
                }
                let code =
                    index.ok_or_else(|| Error::Invalid("Differences code out of range".into()))?;
                let name = item
                    .as_name()
                    .ok_or_else(|| Error::Invalid("expected glyph name".into()))?;
                let key = Code::byte(code);
                // Unknown names and .notdef also override the base encoding.
                fallback.text.remove(&key);
                if let Some(text) = glyph_text(name) {
                    fallback.text.insert(key, text);
                }
                named[usize::from(code)] = true;
                index = code.checked_add(1);
            }
        }

        let raw_widths = field(doc, font, "Widths")?;
        let mut covered = [true; 256];
        let mut widths = base_widths(face, &fallback);
        let mut scale = 0.001;
        if subtype == Some(b"Type3")
            && let Some(matrix) = field(doc, font, "FontMatrix")?.and_then(Object::as_array)
            && let Some(xx) = matrix.first()
        {
            scale = number(doc.resolve(xx)?)?;
        }
        if let Some(desc) = descriptor
            && let Some(missing) = field(doc, desc, "MissingWidth")?
        {
            widths.default = number(missing)? * scale;
        }
        if let Some(raw) = raw_widths {
            let items = raw
                .as_array()
                .ok_or_else(|| Error::Invalid("expected Widths array".into()))?;
            let first = simple_code(doc, font, "FirstChar", 0)?;
            let last = simple_code(doc, font, "LastChar", 255)?;
            if last < first || items.len() > 256 - first {
                return Err(Error::Invalid("simple font width range".into()));
            }
            widths.values.fill(widths.default);
            covered.fill(false);
            for (i, item) in items.iter().take(last - first + 1).enumerate() {
                let w = number(doc.resolve(item)?)? * scale;
                widths.values[first + i] = w;
                // A zero in a sparse Widths array is usually a hole. A mapped
                // combining mark, however, can deliberately have no advance.
                covered[first + i] = w != 0.0 || to_unicode.is_some();
            }
        }

        if let Some(map) = to_unicode {
            // ToUnicode can repurpose any byte, including ASCII. Map gaps may
            // be readable via Encoding, but don't infer writable subset glyphs.
            let mut codec = Self::new(map, widths, 1, |c| c.len != 1 || covered[c.value as usize]);
            if codec.fixed_len == 1 && (explicit.is_some() || !(subset || embedded)) {
                for (key, text) in fallback.text {
                    codec.cmap.text.entry(key).or_insert(text);
                }
            }
            return Ok(codec);
        }
        let custom = subset || embedded || subtype == Some(b"Type3");
        let trust_base = !custom || (explicit.is_some() && raw_widths.is_some());
        Ok(Self::new(fallback, widths, 1, |c| {
            let i = c.value as usize;
            covered[i] && (trust_base || named[i])
        }))
    }
}

fn simple_code(doc: &Document, font: &Dict, key: &str, default: usize) -> Result<usize> {
    match field(doc, font, key)? {
        None => Ok(default),
        Some(o) => o
            .as_i64()
            .and_then(|v| u8::try_from(v).ok())
            .map(usize::from)
            .ok_or_else(|| Error::Invalid(format!("invalid font {key}"))),
    }
}

// Undefined positions are deliberately absent from the inverse.
const WIN_SPECIAL: &str = "€\0‚ƒ„…†‡ˆ‰Š‹Œ\0Ž\0\0‘’“”•–—˜™š›œ\0žŸ";

pub fn win_ansi_encode(text: &str) -> Result<Vec<u8>> {
    text.chars()
        .map(|c| match c {
            ' '..='~' | '\u{a0}'..='ÿ' => Ok(c as u8),
            '\0' => Err(missing_glyph(c)),
            _ => WIN_SPECIAL
                .chars()
                .position(|v| v == c)
                .map(|i| 0x80 + i as u8)
                .ok_or_else(|| missing_glyph(c)),
        })
        .collect()
}

fn base_map(name: &[u8]) -> CMap {
    let mut map = CMap::default();
    let mut add = |first: u8, chars: &str| {
        for (code, ch) in (first..=255).zip(chars.chars()) {
            if ch != '\0' {
                map.text.insert(Code::byte(code), ch.to_string());
            }
        }
    };
    match name {
        b"Symbol" => add(32, SYMBOL),
        b"ZapfDingbats" => add(32, DINGBATS),
        b"WinAnsiEncoding" | b"StandardEncoding" | b"MacRomanEncoding" => {
            add(
                32,
                " !\"#$%&'()*+,-./0123456789:;<=>?@ABCDEFGHIJKLMNOPQRSTUVWXYZ[\\]^_`abcdefghijklmnopqrstuvwxyz{|}~",
            );
            match name {
                b"StandardEncoding" => {
                    add(39, "’");
                    add(96, "‘");
                    add(161, "¡¢£⁄¥ƒ§¤'“«‹›ﬁﬂ");
                    add(177, "–†‡·\0¶•‚„”»…‰\0¿");
                    add(193, "`´ˆ˜¯˘˙¨\0˚¸\0˝˛ˇ—");
                    add(225, "Æ\0ª");
                    add(232, "ŁØŒº");
                    add(241, "æ\0\0\0ı");
                    add(248, "łøœß");
                }
                b"MacRomanEncoding" => {
                    add(128, "ÄÅÇÉÑÖÜáàâäãåçéèêëíìîïñóòôöõúùûü");
                    add(160, "†°¢£§•¶ß®©™´¨≠ÆØ∞±≤≥¥µ∂∑∏π∫ªºΩæø");
                    add(192, "¿¡¬√ƒ≈∆«»…\u{a0}ÀÃÕŒœ–—“”‘’÷◊ÿŸ⁄€‹›ﬁﬂ");
                    add(224, "‡·‚„‰ÂÊÁËÈÍÎÏÌÓÔ\0ÒÚÛÙıˆ˜¯˘˙˚¸˝˛ˇ");
                }
                _ => {
                    add(128, WIN_SPECIAL);
                    add(160, "\u{a0}¡¢£¤¥¦§¨©ª«¬\u{ad}®¯°±²³´µ¶·¸¹º»¼½¾¿");
                    add(192, "ÀÁÂÃÄÅÆÇÈÉÊËÌÍÎÏÐÑÒÓÔÕÖ×ØÙÚÛÜÝÞß");
                    add(224, "àáâãäåæçèéêëìíîïðñòóôõö÷øùúûüýþÿ");
                }
            }
        }
        _ => {}
    }
    map
}

fn glyph_text(name: &[u8]) -> Option<String> {
    if name.len() > 255 {
        return None;
    }
    let name = std::str::from_utf8(name).ok()?.split('.').next()?;
    let mut text = String::new();
    for part in name.split('_') {
        if part.len() == 1 && part.is_ascii() {
            text.push_str(part);
        } else if let Some(hex) = part
            .strip_prefix("uni")
            .filter(|h| !h.is_empty() && h.len() % 4 == 0 && h.is_ascii())
        {
            let units = (0..hex.len())
                .step_by(4)
                .map(|i| u16::from_str_radix(&hex[i..i + 4], 16).ok())
                .collect::<Option<Vec<_>>>()?;
            text.push_str(&String::from_utf16(&units).ok()?);
        } else if let Some(hex) = part
            .strip_prefix('u')
            .filter(|h| (4..=6).contains(&h.len()) && h.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            text.push(char::from_u32(u32::from_str_radix(hex, 16).ok()?)?);
        } else {
            let ch = GLYPH_NAMES.iter().find_map(|&(chars, names)| {
                let i = names.split_ascii_whitespace().position(|n| n == part)?;
                chars.chars().nth(i)
            })?;
            text.push(ch);
        }
    }
    Some(text)
}

// Glyph names grouped by character repertoire, in the order of each row.
const GLYPH_NAMES: &[(&str, &str)] = &[
    (
        " !\"#$%&'",
        "space exclam quotedbl numbersign dollar percent ampersand quotesingle",
    ),
    (
        "()*+,-./",
        "parenleft parenright asterisk plus comma hyphen period slash",
    ),
    (
        "0123456789",
        "zero one two three four five six seven eight nine",
    ),
    (":;<=>?@", "colon semicolon less equal greater question at"),
    (
        "[\\]^_`",
        "bracketleft backslash bracketright asciicircum underscore grave",
    ),
    ("{|}~", "braceleft bar braceright asciitilde"),
    (
        "\u{a0}\u{a0}\u{ad}\u{ad}",
        "nonbreakingspace nbspace sfthyphen softhyphen",
    ),
    (
        "¡¢£¤¥¦§¨",
        "exclamdown cent sterling currency yen brokenbar section dieresis",
    ),
    (
        "©ª«¬®¯°±",
        "copyright ordfeminine guillemotleft logicalnot registered macron degree plusminus",
    ),
    (
        "²³´µ¶·¸¹",
        "twosuperior threesuperior acute mu paragraph periodcentered cedilla onesuperior",
    ),
    (
        "º»¼½¾¿",
        "ordmasculine guillemotright onequarter onehalf threequarters questiondown",
    ),
    (
        "ÀÁÂÃÄÅÆÇ",
        "Agrave Aacute Acircumflex Atilde Adieresis Aring AE Ccedilla",
    ),
    (
        "ÈÉÊËÌÍÎÏ",
        "Egrave Eacute Ecircumflex Edieresis Igrave Iacute Icircumflex Idieresis",
    ),
    (
        "ÐÑÒÓÔÕÖ×Ø",
        "Eth Ntilde Ograve Oacute Ocircumflex Otilde Odieresis multiply Oslash",
    ),
    (
        "ÙÚÛÜÝÞß",
        "Ugrave Uacute Ucircumflex Udieresis Yacute Thorn germandbls",
    ),
    (
        "àáâãäåæç",
        "agrave aacute acircumflex atilde adieresis aring ae ccedilla",
    ),
    (
        "èéêëìíîï",
        "egrave eacute ecircumflex edieresis igrave iacute icircumflex idieresis",
    ),
    (
        "ðñòóôõö÷ø",
        "eth ntilde ograve oacute ocircumflex otilde odieresis divide oslash",
    ),
    (
        "ùúûüýþÿ",
        "ugrave uacute ucircumflex udieresis yacute thorn ydieresis",
    ),
    (
        "€€‚ƒ„…†‡",
        "Euro euro quotesinglbase florin quotedblbase ellipsis dagger daggerdbl",
    ),
    (
        "ˆ‰Š‹ŒŽ",
        "circumflex perthousand Scaron guilsinglleft OE Zcaron",
    ),
    (
        "‘’“”•–—",
        "quoteleft quoteright quotedblleft quotedblright bullet endash emdash",
    ),
    (
        "˜™š›œžŸ",
        "tilde trademark scaron guilsinglright oe zcaron Ydieresis",
    ),
    ("ﬀﬁﬂﬃﬄ", "ff fi fl ffi ffl"),
    (
        "⁄˘˙˚˝˛ˇŁłı",
        "fraction breve dotaccent ring hungarumlaut ogonek caron Lslash lslash dotlessi",
    ),
    (
        "−≤≥≠√∂∑∆◊",
        "minus lessequal greaterequal notequal radical partialdiff summation Delta lozenge",
    ),
    ("∞≈∏∫πΩ", "infinity approxequal product integral pi Omega"),
    (
        "ΑΒΓΕΖΗΘΙΚΛΜΝΞ",
        "Alpha Beta Gamma Epsilon Zeta Eta Theta Iota Kappa Lambda Mu Nu Xi",
    ),
    ("ΟΠΡΣΤΥΦΧΨ", "Omicron Pi Rho Sigma Tau Upsilon Phi Chi Psi"),
    (
        "αβγδεζηθικλνξ",
        "alpha beta gamma delta epsilon zeta eta theta iota kappa lambda nu xi",
    ),
    (
        "ορςστυφχψω",
        "omicron rho sigma1 sigma tau upsilon phi chi psi omega",
    ),
    ("←↑→↓↔", "arrowleft arrowup arrowright arrowdown arrowboth"),
    (
        "ĀāĂăĄąĆć",
        "Amacron amacron Abreve abreve Aogonek aogonek Cacute cacute",
    ),
    (
        "ČčĎďĐđĒē",
        "Ccaron ccaron Dcaron dcaron Dcroat dcroat Emacron emacron",
    ),
    (
        "ĖėĘęĚěĞğ",
        "Edotaccent edotaccent Eogonek eogonek Ecaron ecaron Gbreve gbreve",
    ),
    (
        "ĪīĮįİĹĺĽľ",
        "Imacron imacron Iogonek iogonek Idotaccent Lacute lacute Lcaron lcaron",
    ),
    (
        "ŃńŇňŌōŐő",
        "Nacute nacute Ncaron ncaron Omacron omacron Ohungarumlaut ohungarumlaut",
    ),
    (
        "ŔŕŘřŚśŞş",
        "Racute racute Rcaron rcaron Sacute sacute Scedilla scedilla",
    ),
    (
        "ŤťŪūŮůŰű",
        "Tcaron tcaron Umacron umacron Uring uring Uhungarumlaut uhungarumlaut",
    ),
    (
        "ŲųŹźŻż",
        "Uogonek uogonek Zacute zacute Zdotaccent zdotaccent",
    ),
];

// Built-in Symbol and ZapfDingbats encodings, starting at 0x20. A NUL is
// an unassigned position or an ornamental fragment with no text equivalent.
const SYMBOL: &str = concat!(
    " !∀#∃%&∋()∗+,−./0123456789:;<=>?",
    "≅ΑΒΧΔΕΦΓΗΙϑΚΛΜΝΟΠΘΡΣΤΥςΩΞΨΖ[∴]⊥_",
    "\0αβχδεφγηιϕκλμνοπθρστυϖωξψζ{|}∼\0",
    "\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0",
    "\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0",
    "€ϒ′≤⁄∞ƒ♣♦♥♠↔←↑→↓°±″≥×∝∂•÷≠≡≈…\0\0↵",
    "ℵℑℜ℘⊗⊕∅∩∪⊃⊇⊄⊂⊆∈∉∠∇®©™∏√⋅¬∧∨⇔⇐⇑⇒⇓",
    "◊〈®©™∑⎛⎜⎝⎡⎢⎣⎧⎨⎩⎪\0〉∫⌠⎮⌡⎞⎟⎠⎤⎥⎦⎫⎬⎭\0",
);
const DINGBATS: &str = concat!(
    " ✁✂✃✄☎✆✇✈✉☛☞✌✍✎✏✐✑✒✓✔✕✖✗✘✙✚✛✜✝✞✟",
    "✠✡✢✣✤✥✦✧★✩✪✫✬✭✮✯✰✱✲✳✴✵✶✷✸✹✺✻✼✽✾✿",
    "❀❁❂❃❄❅❆❇❈❉❊❋●❍■❏❐❑❒▲▼◆❖◗❘❙❚❛❜❝❞\0",
    "❨❩❪❫❬❭❮❯❰❱❲❳❴❵\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0",
    "\0❡❢❣❤❥❦❧♣♦♥♠①②③④⑤⑥⑦⑧⑨⑩❶❷❸❹❺❻❼❽❾❿",
    "➀➁➂➃➄➅➆➇➈➉➊➋➌➍➎➏➐➑➒➓➔→↔↕➘➙➚➛➜➝➞➟",
    "➠➡➢➣➤➥➦➧➨➩➪➫➬➭➮➯\0➱➲➳➴➵➶➷➸➹➺➻➼➽➾\0",
);

fn base_widths(face: &[u8], map: &CMap) -> Widths {
    let mut widths = Widths {
        values: vec![0.5; 256],
        default: 0.5,
    };
    let row = match face {
        b"Helvetica" | b"Helvetica-Oblique" => 0,
        b"Helvetica-Bold" | b"Helvetica-BoldOblique" => 1,
        b"Times-Roman" => 2,
        b"Times-Bold" => 3,
        b"Times-Italic" => 4,
        b"Times-BoldItalic" => 5,
        b"Courier" | b"Courier-Bold" | b"Courier-Oblique" | b"Courier-BoldOblique" => {
            widths.values.fill(0.6);
            widths.default = 0.6;
            return widths;
        }
        b"Symbol" | b"ZapfDingbats" => {
            let data = if face == b"Symbol" {
                &SYMBOL_WIDTHS
            } else {
                &DINGBATS_WIDTHS
            };
            for (w, &units) in widths.values[32..].iter_mut().zip(data) {
                *w = f64::from(units) / 1000.0;
            }
            return widths;
        }
        _ => return widths,
    };
    for (code, text) in &map.text {
        if let Some(i) = text.chars().next().and_then(latin_index) {
            widths.values[code.value as usize] = f64::from(LATIN_WIDTHS[row][i]) / 1000.0;
        }
    }
    widths
}

fn latin_index(ch: char) -> Option<usize> {
    let base = match ch {
        '\u{a0}' => ' ',
        '\u{ad}' => '-',
        'À'..='Å' | 'Ā' | 'Ă' | 'Ą' => 'A',
        'à'..='å' | 'ā' | 'ă' | 'ą' => 'a',
        'Ç' | 'Ć' | 'Č' => 'C',
        'ç' | 'ć' | 'č' => 'c',
        'È'..='Ë' | 'Ē' | 'Ė' | 'Ę' | 'Ě' => 'E',
        'è'..='ë' | 'ē' | 'ė' | 'ę' | 'ě' => 'e',
        'Ì'..='Ï' | 'Ī' | 'Į' | 'İ' => 'I',
        'ì'..='ï' | 'ī' => 'ı',
        'Ñ' | 'Ń' | 'Ň' => 'N',
        'ñ' | 'ń' | 'ň' => 'n',
        'Ò'..='Ö' | 'Ō' | 'Ő' => 'O',
        'ò'..='ö' | 'ō' | 'ő' => 'o',
        'Ù'..='Ü' | 'Ū' | 'Ů' | 'Ű' | 'Ų' => 'U',
        'ù'..='ü' | 'ū' | 'ů' | 'ű' | 'ų' => 'u',
        'Ý' => 'Y',
        'ý' | 'ÿ' => 'y',
        _ => ch,
    };
    match base {
        ' '..='~' => Some(base as usize - 32),
        _ => LATIN_EXTRA.chars().position(|v| v == base).map(|i| i + 95),
    }
}

// Adobe Core 14 AFM horizontal advances (1/1000 em). The Latin columns
// correspond to U+0020..U+007E followed by LATIN_EXTRA, independent of the
// font's PDF character codes. The two symbolic tables are indexed from 0x20.
const LATIN_EXTRA: &str =
    "€‚ƒ„…†‡ˆ‰Š‹ŒŽ‘’“”•–—˜™š›œžŸ¡¢£¤¥¦§¨©ª«¬®¯°±²³´µ¶·¸¹º»¼½¾¿ÆÐ×ØÞßæð÷øþ⁄ﬁﬂ˘˙˚˝˛ˇŁłı−≤≥≠√∂∑∆◊";
const LATIN_WIDTHS: [[u16; 184]; 6] = [
    [
        // Helvetica and Helvetica-Oblique
        278, 278, 355, 556, 556, 889, 667, 191, 333, 333, 389, 584, 278, 333, 278, 278, 556, 556,
        556, 556, 556, 556, 556, 556, 556, 556, 278, 278, 584, 584, 584, 556, 1015, 667, 667, 722,
        722, 667, 611, 778, 722, 278, 500, 667, 556, 833, 722, 778, 667, 778, 722, 667, 611, 722,
        667, 944, 667, 667, 611, 278, 278, 278, 469, 556, 333, 556, 556, 500, 556, 556, 278, 556,
        556, 222, 222, 500, 222, 833, 556, 556, 556, 556, 333, 500, 278, 556, 500, 722, 500, 500,
        500, 334, 260, 334, 584, 556, 222, 556, 333, 1000, 556, 556, 333, 1000, 667, 333, 1000,
        611, 222, 222, 333, 333, 350, 556, 1000, 333, 1000, 500, 333, 944, 500, 667, 333, 556, 556,
        556, 556, 260, 556, 333, 737, 370, 556, 584, 737, 333, 400, 584, 333, 333, 333, 556, 537,
        278, 333, 333, 365, 556, 834, 834, 834, 611, 1000, 722, 584, 778, 667, 611, 889, 556, 584,
        611, 556, 167, 500, 500, 333, 333, 333, 333, 333, 333, 556, 222, 278, 584, 549, 549, 549,
        453, 476, 600, 612, 471,
    ],
    [
        // Helvetica-Bold and Helvetica-BoldOblique
        278, 333, 474, 556, 556, 889, 722, 238, 333, 333, 389, 584, 278, 333, 278, 278, 556, 556,
        556, 556, 556, 556, 556, 556, 556, 556, 333, 333, 584, 584, 584, 611, 975, 722, 722, 722,
        722, 667, 611, 778, 722, 278, 556, 722, 611, 833, 722, 778, 667, 778, 722, 667, 611, 722,
        667, 944, 667, 667, 611, 333, 278, 333, 584, 556, 333, 556, 611, 556, 611, 556, 333, 611,
        611, 278, 278, 556, 278, 889, 611, 611, 611, 611, 389, 556, 333, 611, 556, 778, 556, 556,
        500, 389, 280, 389, 584, 556, 278, 556, 500, 1000, 556, 556, 333, 1000, 667, 333, 1000,
        611, 278, 278, 500, 500, 350, 556, 1000, 333, 1000, 556, 333, 944, 500, 667, 333, 556, 556,
        556, 556, 280, 556, 333, 737, 370, 556, 584, 737, 333, 400, 584, 333, 333, 333, 611, 556,
        278, 333, 333, 365, 556, 834, 834, 834, 611, 1000, 722, 584, 778, 667, 611, 889, 611, 584,
        611, 611, 167, 611, 611, 333, 333, 333, 333, 333, 333, 611, 278, 278, 584, 549, 549, 549,
        549, 494, 600, 612, 494,
    ],
    [
        // Times-Roman
        250, 333, 408, 500, 500, 833, 778, 180, 333, 333, 500, 564, 250, 333, 250, 278, 500, 500,
        500, 500, 500, 500, 500, 500, 500, 500, 278, 278, 564, 564, 564, 444, 921, 722, 667, 667,
        722, 611, 556, 722, 722, 333, 389, 722, 611, 889, 722, 722, 556, 722, 667, 556, 611, 722,
        722, 944, 722, 722, 611, 333, 278, 333, 469, 500, 333, 444, 500, 444, 500, 444, 333, 500,
        500, 278, 278, 500, 278, 778, 500, 500, 500, 500, 333, 389, 278, 500, 500, 722, 500, 500,
        444, 480, 200, 480, 541, 500, 333, 500, 444, 1000, 500, 500, 333, 1000, 556, 333, 889, 611,
        333, 333, 444, 444, 350, 500, 1000, 333, 980, 389, 333, 722, 444, 722, 333, 500, 500, 500,
        500, 200, 500, 333, 760, 276, 500, 564, 760, 333, 400, 564, 300, 300, 333, 500, 453, 250,
        333, 300, 310, 500, 750, 750, 750, 444, 889, 722, 564, 722, 556, 500, 667, 500, 564, 500,
        500, 167, 556, 556, 333, 333, 333, 333, 333, 333, 611, 278, 278, 564, 549, 549, 549, 453,
        476, 600, 612, 471,
    ],
    [
        // Times-Bold
        250, 333, 555, 500, 500, 1000, 833, 278, 333, 333, 500, 570, 250, 333, 250, 278, 500, 500,
        500, 500, 500, 500, 500, 500, 500, 500, 333, 333, 570, 570, 570, 500, 930, 722, 667, 722,
        722, 667, 611, 778, 778, 389, 500, 778, 667, 944, 722, 778, 611, 778, 722, 556, 667, 722,
        722, 1000, 722, 722, 667, 333, 278, 333, 581, 500, 333, 500, 556, 444, 556, 444, 333, 500,
        556, 278, 333, 556, 278, 833, 556, 500, 556, 556, 444, 389, 333, 556, 500, 722, 500, 500,
        444, 394, 220, 394, 520, 500, 333, 500, 500, 1000, 500, 500, 333, 1000, 556, 333, 1000,
        667, 333, 333, 500, 500, 350, 500, 1000, 333, 1000, 389, 333, 722, 444, 722, 333, 500, 500,
        500, 500, 220, 500, 333, 747, 300, 500, 570, 747, 333, 400, 570, 300, 300, 333, 556, 540,
        250, 333, 300, 330, 500, 750, 750, 750, 500, 1000, 722, 570, 778, 611, 556, 722, 500, 570,
        500, 556, 167, 556, 556, 333, 333, 333, 333, 333, 333, 667, 278, 278, 570, 549, 549, 549,
        549, 494, 600, 612, 494,
    ],
    [
        // Times-Italic
        250, 333, 420, 500, 500, 833, 778, 214, 333, 333, 500, 675, 250, 333, 250, 278, 500, 500,
        500, 500, 500, 500, 500, 500, 500, 500, 333, 333, 675, 675, 675, 500, 920, 611, 611, 667,
        722, 611, 611, 722, 722, 333, 444, 667, 556, 833, 667, 722, 611, 722, 611, 500, 556, 722,
        611, 833, 611, 556, 556, 389, 278, 389, 422, 500, 333, 500, 500, 444, 500, 444, 278, 500,
        500, 278, 278, 444, 278, 722, 500, 500, 500, 500, 389, 389, 278, 500, 444, 667, 444, 444,
        389, 400, 275, 400, 541, 500, 333, 500, 556, 889, 500, 500, 333, 1000, 500, 333, 944, 556,
        333, 333, 556, 556, 350, 500, 889, 333, 980, 389, 333, 667, 389, 556, 389, 500, 500, 500,
        500, 275, 500, 333, 760, 276, 500, 675, 760, 333, 400, 675, 300, 300, 333, 500, 523, 250,
        333, 300, 310, 500, 750, 750, 750, 500, 889, 722, 675, 722, 611, 500, 667, 500, 675, 500,
        500, 167, 500, 500, 333, 333, 333, 333, 333, 333, 556, 278, 278, 675, 549, 549, 549, 453,
        476, 600, 612, 471,
    ],
    [
        // Times-BoldItalic
        250, 389, 555, 500, 500, 833, 778, 278, 333, 333, 500, 570, 250, 333, 250, 278, 500, 500,
        500, 500, 500, 500, 500, 500, 500, 500, 333, 333, 570, 570, 570, 500, 832, 667, 667, 667,
        722, 667, 667, 722, 778, 389, 500, 667, 611, 889, 722, 722, 611, 722, 667, 556, 611, 722,
        667, 889, 667, 611, 611, 333, 278, 333, 570, 500, 333, 500, 500, 444, 500, 444, 333, 500,
        556, 278, 278, 500, 278, 778, 556, 500, 500, 500, 389, 389, 278, 556, 444, 667, 500, 444,
        389, 348, 220, 348, 570, 500, 333, 500, 500, 1000, 500, 500, 333, 1000, 556, 333, 944, 611,
        333, 333, 500, 500, 350, 500, 1000, 333, 1000, 389, 333, 722, 389, 611, 389, 500, 500, 500,
        500, 220, 500, 333, 747, 266, 500, 606, 747, 333, 400, 570, 300, 300, 333, 576, 500, 250,
        333, 300, 300, 500, 750, 750, 750, 500, 944, 722, 570, 722, 611, 500, 722, 500, 570, 500,
        500, 167, 556, 556, 333, 333, 333, 333, 333, 333, 611, 278, 278, 606, 549, 549, 549, 549,
        494, 600, 612, 494,
    ],
];
const SYMBOL_WIDTHS: [u16; 224] = [
    250, 333, 713, 500, 549, 833, 778, 439, 333, 333, 500, 549, 250, 549, 250, 278, 500, 500, 500,
    500, 500, 500, 500, 500, 500, 500, 278, 278, 549, 549, 549, 444, 549, 722, 667, 722, 612, 611,
    763, 603, 722, 333, 631, 722, 686, 889, 722, 722, 768, 741, 556, 592, 611, 690, 439, 768, 645,
    795, 611, 333, 863, 333, 658, 500, 500, 631, 549, 549, 494, 439, 521, 411, 603, 329, 603, 549,
    549, 576, 521, 549, 549, 521, 549, 603, 439, 576, 713, 686, 493, 686, 494, 480, 200, 480, 549,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 750, 620, 247, 549, 167, 713, 500, 753, 753, 753, 753, 1042, 987, 603, 987, 603, 400, 549,
    411, 549, 549, 713, 494, 460, 549, 549, 549, 549, 1000, 603, 1000, 658, 823, 686, 795, 987,
    768, 768, 823, 768, 768, 713, 713, 713, 713, 713, 713, 713, 768, 713, 790, 790, 890, 823, 549,
    250, 713, 603, 603, 1042, 987, 603, 987, 603, 494, 329, 790, 790, 786, 713, 384, 384, 384, 384,
    384, 384, 494, 494, 494, 494, 0, 329, 274, 686, 686, 686, 384, 384, 384, 384, 384, 384, 494,
    494, 494, 0,
];
const DINGBATS_WIDTHS: [u16; 224] = [
    278, 974, 961, 974, 980, 719, 789, 790, 791, 690, 960, 939, 549, 855, 911, 933, 911, 945, 974,
    755, 846, 762, 761, 571, 677, 763, 760, 759, 754, 494, 552, 537, 577, 692, 786, 788, 788, 790,
    793, 794, 816, 823, 789, 841, 823, 833, 816, 831, 923, 744, 723, 749, 790, 792, 695, 776, 768,
    792, 759, 707, 708, 682, 701, 826, 815, 789, 789, 707, 687, 696, 689, 786, 787, 713, 791, 785,
    791, 873, 761, 762, 762, 759, 759, 892, 892, 788, 784, 438, 138, 277, 415, 392, 392, 668, 668,
    0, 390, 390, 317, 317, 276, 276, 509, 509, 410, 410, 234, 234, 334, 334, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 732, 544, 544, 910, 667, 760, 760, 776, 595, 694, 626, 788,
    788, 788, 788, 788, 788, 788, 788, 788, 788, 788, 788, 788, 788, 788, 788, 788, 788, 788, 788,
    788, 788, 788, 788, 788, 788, 788, 788, 788, 788, 788, 788, 788, 788, 788, 788, 788, 788, 788,
    788, 894, 838, 1016, 458, 748, 924, 748, 918, 927, 928, 928, 834, 873, 828, 924, 924, 917, 930,
    931, 463, 883, 836, 836, 867, 867, 696, 696, 874, 0, 874, 760, 946, 771, 865, 771, 888, 967,
    888, 831, 873, 927, 970, 918, 0,
];
