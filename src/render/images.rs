//! Image XObjects and inline images share the same top-down sample decoder.

use super::ink::Plates;
use crate::{Color, Dict, Document, Error, Object, Result, Stream, syntax::Parser};
use std::borrow::Cow;
use tiny_skia::{ColorU8, Pixmap};
use zune_jpeg::{
    JpegDecoder,
    errors::DecodeErrors,
    zune_core::{bytestream::ZCursor, colorspace::ColorSpace, options::DecoderOptions},
};

const MAX_PIXELS: usize = 16_000_000;
const MAX_BYTES: usize = 64 * 1024 * 1024;
const MAX_HEADER: usize = 64 * 1024;

fn entry<'a>(doc: &'a Document, dict: &'a Dict, key: &str) -> Result<Option<&'a Object>> {
    Ok(dict
        .get(key)
        .map(|v| doc.resolve(v))
        .transpose()?
        .filter(|v| !matches!(v, Object::Null)))
}

fn numbers(doc: &Document, object: &Object, count: usize, key: &str) -> Result<[f64; 8]> {
    let invalid = || Error::Invalid(format!("image /{key}"));
    let items = object
        .as_array()
        .filter(|v| v.len() == count)
        .ok_or_else(invalid)?;
    let mut values = [0.; 8];
    for (out, item) in values.iter_mut().zip(items) {
        *out = doc
            .resolve(item)?
            .as_f64()
            .filter(|n| n.is_finite())
            .ok_or_else(invalid)?;
    }
    Ok(values)
}

enum Space {
    Gray,
    Rgb,
    Process(Plates),
    Indexed(Vec<[u8; 3]>),
    Stencil,
}

impl Space {
    fn read(doc: &Document, resources: &Dict, object: &Object, depth: usize) -> Result<Self> {
        if depth >= 16 {
            return Err(Error::Limit("image color space nesting or cycle"));
        }
        let invalid = || Error::Invalid("image /ColorSpace".into());
        let (name, args) = match doc.resolve(object)? {
            Object::Array(items) => {
                let (head, args) = items.split_first().ok_or_else(invalid)?;
                (doc.resolve(head)?.as_name().ok_or_else(invalid)?, args)
            }
            Object::Name(name) => (name.as_slice(), &[][..]),
            _ => return Err(invalid()),
        };
        if name.len() > 255 {
            return Err(Error::Limit("image color space name"));
        }
        let nested = |v| Self::read(doc, resources, v, depth + 1);
        match (name, args) {
            (b"DeviceGray" | b"G" | b"CalGray", _) => Ok(Self::Gray),
            (b"DeviceRGB" | b"RGB" | b"CalRGB", _) => Ok(Self::Rgb),
            (b"DeviceCMYK" | b"CMYK", _) => Ok(Self::Process(Plates::CMYK)),
            (b"DeviceN" | b"Separation", [names, _, _, ..]) => {
                Ok(Self::Process(Plates::read(doc, name, names)?))
            }
            (b"ICCBased", [profile]) => {
                // Use the declared alternate, or the PDF default for /N.
                let profile = doc.resolve(profile)?.as_dict().ok_or_else(invalid)?;
                let n = entry(doc, profile, "N")?.and_then(Object::as_i64);
                if let Some(alt) = entry(doc, profile, "Alternate")? {
                    let space = nested(alt)?;
                    if matches!(space, Self::Indexed(_)) || n != Some(space.channels() as i64) {
                        return Err(invalid());
                    }
                    return Ok(space);
                }
                match n {
                    Some(1) => Ok(Self::Gray),
                    Some(3) => Ok(Self::Rgb),
                    Some(4) => Ok(Self::Process(Plates::CMYK)),
                    _ => Err(Error::Unsupported("ICC image component count".into())),
                }
            }
            (b"Indexed" | b"I", [base, high, lookup]) => {
                let base = nested(base)?;
                if matches!(base, Self::Indexed(_)) {
                    return Err(invalid());
                }
                let high = doc
                    .resolve(high)?
                    .as_i64()
                    .filter(|n| (0..=255).contains(n))
                    .ok_or_else(invalid)?;
                let size = (high as usize + 1) * base.channels();
                let bytes = match doc.resolve(lookup)? {
                    Object::String(s) => Cow::Borrowed(s.as_slice()),
                    Object::Stream(s) if s.data.len() <= MAX_HEADER => {
                        Cow::Owned(doc.decode_stream(s, MAX_HEADER)?)
                    }
                    Object::Stream(_) => return Err(Error::Limit("image palette")),
                    _ => return Err(invalid()),
                };
                let table = bytes
                    .get(..size)
                    .ok_or_else(|| Error::Invalid("short image palette".into()))?;
                Ok(Self::Indexed(
                    table
                        .chunks_exact(base.channels())
                        .map(|p| base.rgb(p))
                        .collect(),
                ))
            }
            (_, [])
                if let Some(value) = entry(doc, resources, "ColorSpace")?
                    .and_then(Object::as_dict)
                    .and_then(|spaces| spaces.get(name)) =>
            {
                nested(value)
            }
            _ => Err(Error::Unsupported(format!(
                "image color space /{}",
                String::from_utf8_lossy(name)
            ))),
        }
    }

    fn channels(&self) -> usize {
        match self {
            Self::Gray | Self::Indexed(_) | Self::Stencil => 1,
            Self::Rgb => 3,
            Self::Process(plates) => plates.channels,
        }
    }

    fn rgb(&self, c: &[u8]) -> [u8; 3] {
        match self {
            Self::Gray => [c[0]; 3],
            Self::Rgb => [c[0], c[1], c[2]],
            Self::Process(plates) => {
                let rgb = plates.color(|i| f64::from(c[i]) / 255.);
                [rgb.r, rgb.g, rgb.b].map(|v| (v * 255.).round() as u8)
            }
            Self::Indexed(table) => table[usize::from(c[0]).min(table.len() - 1)],
            Self::Stencil => unreachable!("stencils use the current fill"),
        }
    }
}

fn list(value: Option<&Object>) -> &[Object] {
    match value {
        None => &[],
        Some(Object::Array(items)) => items,
        Some(v) => std::slice::from_ref(v),
    }
}

enum Data<'a> {
    Samples(Cow<'a, [u8]>),
    Jpeg(Cow<'a, [u8]>, Option<i64>),
}

fn filtered<'a>(doc: &Document, stream: &'a Stream, expected: usize) -> Result<Data<'a>> {
    if stream.data.len() > MAX_BYTES {
        return Err(Error::Limit("encoded image"));
    }
    let names = list(entry(doc, &stream.dict, "Filter")?);
    let params = list(entry(doc, &stream.dict, "DecodeParms")?);
    if names.len() > 16 {
        return Err(Error::Limit("image filter count"));
    }
    if !params.is_empty() && params.len() != names.len() {
        return Err(Error::Invalid(
            "image /DecodeParms does not match /Filter".into(),
        ));
    }
    let mut bytes = Cow::Borrowed(stream.data.as_ref());
    for (i, filter) in names.iter().enumerate() {
        let last = i + 1 == names.len();
        let name = doc
            .resolve(filter)?
            .as_name()
            .filter(|s| s.len() <= 255)
            .ok_or_else(|| Error::Invalid("image /Filter".into()))?;
        let param = match params.get(i).map(|v| doc.resolve(v)).transpose()? {
            None | Some(Object::Null) => None,
            Some(Object::Dict(d)) => Some(d),
            _ => return Err(Error::Invalid("image /DecodeParms".into())),
        };
        if last && matches!(name, b"DCTDecode" | b"DCT") {
            let transform = match param {
                Some(p) => entry(doc, p, "ColorTransform")?.and_then(Object::as_i64),
                None => None,
            };
            return Ok(Data::Jpeg(bytes, transform));
        }
        // Only copy the numeric parameters needed by the filter, never an
        // arbitrary indirect object graph. Wrappers may exceed the raster size.
        let mut dict = Dict::new();
        dict.insert("Filter", Object::name(name));
        if let Some(p) = param {
            let mut d = Dict::new();
            for key in [
                "Predictor",
                "Colors",
                "Columns",
                "BitsPerComponent",
                "EarlyChange",
            ] {
                let mut value = entry(doc, p, key)?;
                if key == "BitsPerComponent" && value.is_none() {
                    value = entry(doc, p, "BPC")?;
                }
                if let Some(value) = value {
                    d.insert(
                        key,
                        value
                            .as_i64()
                            .ok_or_else(|| Error::Invalid(format!("image predictor /{key}")))?,
                    );
                }
            }
            dict.insert("DecodeParms", d);
        }
        let data = match bytes {
            Cow::Borrowed(_) => stream.data.clone(),
            Cow::Owned(data) => data.into(),
        };
        let limit = if last { expected } else { MAX_BYTES };
        bytes = Cow::Owned(Stream::new(dict, data).decoded_with_limit(limit)?);
    }
    Ok(Data::Samples(bytes))
}

fn jpeg(
    data: &[u8],
    width: usize,
    height: usize,
    channels: usize,
    transform: Option<i64>,
) -> Result<Vec<u8>> {
    let error = |e| match e {
        DecodeErrors::LargeDimensions(_) => Error::Limit("JPEG decoder"),
        DecodeErrors::Unsupported(_) => Error::Unsupported(format!("JPEG: {e}")),
        _ => Error::Invalid(format!("JPEG: {e}")),
    };
    // Express non-default PDF ColorTransform as an Adobe marker. An actual
    // APP14 later in the JPEG still takes precedence over /DecodeParms.
    let mut source = Cow::Borrowed(data);
    if matches!((channels, transform), (3, Some(0)) | (4, Some(1))) {
        let body = data
            .strip_prefix(b"\xff\xd8")
            .ok_or_else(|| Error::Invalid("JPEG header".into()))?;
        let mut bytes = b"\xff\xd8\xff\xee\x00\x0eAdobe\x00\x64\x00\x00\x00\x00".to_vec();
        bytes.push(if channels == 4 { 2 } else { 0 });
        bytes.extend_from_slice(body);
        source = Cow::Owned(bytes);
    }
    // Keep all four components until PDF /Decode and color-key masks have
    // been applied. Eager JPEG-to-RGB conversion assumes inverted Adobe inks
    // and turns ordinary non-inverted PDF CMYK images into black rectangles.
    let output = match channels {
        1 => ColorSpace::Luma,
        3 => ColorSpace::RGB,
        4 => ColorSpace::CMYK,
        _ => return Err(Error::Unsupported("JPEG component count".into())),
    };
    let options = DecoderOptions::default()
        .set_max_width(width)
        .set_max_height(height)
        .set_strict_mode(false)
        .jpeg_set_out_colorspace(output);
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(source.as_ref()), options);
    decoder.decode_headers().map_err(error)?;
    if decoder.dimensions() != Some((width, height)) {
        return Err(Error::Invalid(
            "JPEG and PDF image dimensions differ".into(),
        ));
    }
    let size = width * height * channels;
    if decoder.input_colorspace().map(|cs| cs.num_components()) != Some(channels)
        || decoder.output_buffer_size() != Some(size)
    {
        return Err(Error::Invalid(
            "JPEG and PDF image components differ".into(),
        ));
    }
    let mut bytes = vec![0; size];
    decoder.decode_into(&mut bytes).map_err(error)?;
    Ok(bytes)
}

struct Raster<'a> {
    width: usize,
    height: usize,
    bits: usize,
    stride: usize,
    space: Space,
    // Per-component offset and scale from the raw integer to an 8-bit value.
    map: [[f64; 2]; 4],
    bytes: Cow<'a, [u8]>,
}

impl<'a> Raster<'a> {
    fn read(doc: &Document, resources: &Dict, stream: &'a Stream) -> Result<Self> {
        let dict = &stream.dict;
        let dimension = |key| {
            entry(doc, dict, key)?
                .and_then(Object::as_i64)
                .and_then(|n| usize::try_from(n).ok())
                .filter(|&n| n > 0)
                .ok_or_else(|| Error::Invalid(format!("image /{key}")))
        };
        let (width, height) = (dimension("Width")?, dimension("Height")?);
        if width > 65535 || height > 65535 || width * height > MAX_PIXELS {
            return Err(Error::Limit("image dimensions"));
        }
        let stencil = matches!(entry(doc, dict, "ImageMask")?, Some(Object::Bool(true)));
        let space = if stencil {
            Space::Stencil
        } else {
            let object = entry(doc, dict, "ColorSpace")?
                .ok_or_else(|| Error::Invalid("missing image /ColorSpace".into()))?;
            Space::read(doc, resources, object, 0)?
        };
        let bits = match entry(doc, dict, "BitsPerComponent")? {
            None if stencil => 1,
            None => 8,
            Some(Object::Int(n @ (1 | 2 | 4 | 8 | 16))) if !stencil || *n == 1 => *n as usize,
            _ => return Err(Error::Unsupported("image sample depth".into())),
        };
        let channels = space.channels();
        // Palettes may contain up to 32 plates. Direct samples, /Mask and
        // /Matte use four slots; reject larger rasters before addressing them.
        if channels > 4 {
            return Err(Error::Unsupported(
                "more than four direct image components".into(),
            ));
        }
        let stride = (width * channels * bits).div_ceil(8);
        let expected = stride * height;
        if expected > MAX_BYTES {
            return Err(Error::Limit("decoded image"));
        }
        let ranges = entry(doc, dict, "Decode")?
            .map(|v| numbers(doc, v, 2 * channels, "Decode"))
            .transpose()?;
        let bytes = match filtered(doc, stream, expected)? {
            Data::Samples(data) => data,
            Data::Jpeg(data, transform) => {
                if bits != 8 {
                    return Err(Error::Unsupported("JPEG sample depth".into()));
                }
                Cow::Owned(jpeg(&data, width, height, channels, transform)?)
            }
        };
        // Tolerate trailing line breaks without ever trimming actual samples.
        if bytes.len() != expected
            && !matches!(&bytes, Cow::Borrowed(b)
            if b.len() > expected && b[expected..].iter().all(u8::is_ascii_whitespace))
        {
            return Err(Error::Invalid("wrong image sample count".into()));
        }
        let max = ((1u32 << bits) - 1) as f64;
        let indexed = matches!(space, Space::Indexed(_));
        let mut map = [[0., if indexed { 1. } else { 255. / max }]; 4];
        if let Some(ranges) = ranges {
            if stencil && !matches!(&ranges[..2], [0., 1.] | [1., 0.]) {
                return Err(Error::Invalid("stencil /Decode".into()));
            }
            let unit = if indexed { 1. } else { 255. };
            for (pair, [low, high]) in map.iter_mut().zip(ranges.as_chunks::<2>().0) {
                *pair = [low * unit, (high - low) * unit / max];
            }
        }
        Ok(Self {
            width,
            height,
            bits,
            stride,
            space,
            map,
            bytes,
        })
    }

    // PDF rows are individually byte-aligned, samples MSB first. Retain raw
    // values for color-key masking, which precedes /Decode and palette lookup.
    fn pixel(&self, x: usize, y: usize) -> ([u16; 4], [u8; 4]) {
        let mut samples = [0; 4];
        let mut color = [0; 4];
        let channels = self.space.channels();
        for i in 0..channels {
            let bit = (x * channels + i) * self.bits;
            let pos = y * self.stride + bit / 8;
            samples[i] = match self.bits {
                8 => self.bytes[pos].into(),
                16 => u16::from_be_bytes([self.bytes[pos], self.bytes[pos + 1]]),
                n => ((self.bytes[pos] >> (8 - n - bit % 8)) & ((1 << n) - 1)).into(),
            };
            let [offset, scale] = self.map[i];
            color[i] = (offset + f64::from(samples[i]) * scale + 0.5) as u8;
        }
        (samples, color)
    }
}

enum Mask<'a> {
    None,
    Key([[u16; 2]; 4]),
    Image(Raster<'a>, Option<[u8; 4]>),
}

fn mask<'a>(
    doc: &'a Document,
    resources: &Dict,
    dict: &'a Dict,
    space: &Space,
) -> Result<Mask<'a>> {
    let soft = entry(doc, dict, "SMask")?.filter(|v| !v.is_name("None"));
    let object = match soft {
        Some(s) => s,
        None => match entry(doc, dict, "Mask")? {
            Some(m) if !m.is_name("None") => m,
            _ => return Ok(Mask::None),
        },
    };
    if matches!(space, Space::Stencil) {
        return Err(Error::Invalid("masked stencil".into()));
    }
    if soft.is_none() && matches!(object, Object::Array(_)) {
        let values = numbers(doc, object, space.channels() * 2, "Mask")?;
        let mut key = [[0; 2]; 4];
        for (range, &[lo, hi]) in key.iter_mut().zip(values.as_chunks::<2>().0) {
            if lo < 0. || hi > 65535. || hi < lo || lo.fract() != 0. || hi.fract() != 0. {
                return Err(Error::Invalid("image color key".into()));
            }
            *range = [lo as u16, hi as u16];
        }
        return Ok(Mask::Key(key));
    }
    let stream = object
        .as_stream()
        .ok_or_else(|| Error::Invalid("image mask".into()))?;
    for name in ["Mask", "SMask"] {
        if entry(doc, &stream.dict, name)?.is_some_and(|v| !v.is_name("None")) {
            return Err(Error::Unsupported("nested image mask".into()));
        }
    }
    let image = Raster::read(doc, resources, stream)?;
    if !matches!(
        (soft.is_some(), &image.space),
        (true, Space::Gray) | (false, Space::Stencil)
    ) {
        return Err(Error::Invalid("image mask color space".into()));
    }
    let matte = if let Some(m) = entry(doc, &stream.dict, "Matte")? {
        if soft.is_none() || matches!(space, Space::Indexed(_)) {
            return Err(Error::Unsupported("image mask /Matte".into()));
        }
        let values = numbers(doc, m, space.channels(), "Matte")?;
        Some(std::array::from_fn(|i| (values[i] * 255. + 0.5) as u8))
    } else {
        None
    };
    Ok(Mask::Image(image, matte))
}

pub(super) fn decode(
    doc: &Document,
    resources: &Dict,
    stream: &Stream,
    stencil: Color,
) -> Result<Pixmap> {
    let image = Raster::read(doc, resources, stream)?;
    let mask = mask(doc, resources, &stream.dict, &image.space)?;
    let fill = [stencil.r, stencil.g, stencil.b].map(|v| (v * 255. + 0.5) as u8);
    let mut pixmap =
        Pixmap::new(image.width as u32, image.height as u32).ok_or(Error::Limit("image pixmap"))?;
    for (y, row) in pixmap
        .pixels_mut()
        .chunks_exact_mut(image.width)
        .enumerate()
    {
        for (x, pixel) in row.iter_mut().enumerate() {
            let (raw, mut c) = image.pixel(x, y);
            let mut alpha = 255;
            match &mask {
                Mask::None => {}
                Mask::Key(key) => {
                    if raw.iter().zip(key).all(|(v, [lo, hi])| lo <= v && v <= hi) {
                        continue;
                    }
                }
                Mask::Image(m, matte) => {
                    // Both images cover the same unit square. Sample the mask
                    // at each source pixel center, even if resolutions differ.
                    let mx = (x * m.width + m.width / 2) / image.width;
                    let my = (y * m.height + m.height / 2) / image.height;
                    alpha = m.pixel(mx, my).1[0];
                    if matches!(m.space, Space::Stencil) {
                        alpha = 255 - alpha;
                    }
                    if alpha == 0 {
                        continue;
                    }
                    if let Some(matte) = matte {
                        // Undo preblending in the original color space.
                        for (v, &background) in c.iter_mut().zip(matte) {
                            let pre = i32::from(*v) * 255
                                - i32::from(background) * i32::from(255 - alpha);
                            *v = ((pre + i32::from(alpha) / 2) / i32::from(alpha)).clamp(0, 255)
                                as u8;
                        }
                    }
                }
            }
            let [r, g, b] = if matches!(image.space, Space::Stencil) {
                alpha = 255 - c[0];
                fill
            } else {
                image.space.rgb(&c)
            };
            *pixel = ColorU8::from_rgba(r, g, b, alpha).premultiply();
        }
    }
    Ok(pixmap)
}

fn whitespace(b: u8) -> bool {
    matches!(b, 0 | 9 | 10 | 12 | 13 | 32)
}

pub(super) fn inline(
    doc: &Document,
    resources: &Dict,
    raw: &[u8],
    stencil: Color,
) -> Result<Pixmap> {
    if raw.len() > MAX_BYTES + MAX_HEADER {
        return Err(Error::Limit("inline image"));
    }
    let invalid = || Error::Invalid("inline image delimiters".into());
    let raw = raw.strip_suffix(b"EI").ok_or_else(invalid)?;
    let mut parser = Parser::new(&raw[..raw.len().min(MAX_HEADER)], 0);
    if parser.token()? != b"BI" {
        return Err(invalid());
    }
    let mut dict = Dict::new();
    loop {
        parser.skip_ws();
        if raw.get(parser.position()) != Some(&b'/') {
            if parser.token()? != b"ID" {
                return Err(invalid());
            }
            break;
        }
        let key = parser.object()?;
        let name: &[u8] = match key.as_name().ok_or_else(invalid)? {
            b"W" => b"Width",
            b"H" => b"Height",
            b"BPC" => b"BitsPerComponent",
            b"CS" => b"ColorSpace",
            b"D" => b"Decode",
            b"DP" => b"DecodeParms",
            b"F" => b"Filter",
            b"IM" => b"ImageMask",
            b"I" => b"Interpolate",
            b"L" => b"Length",
            name => name,
        };
        dict.insert(name, parser.object()?);
    }
    // Consume only the ID separator: the very first sample can be whitespace,
    // '%' or even part of a literal " EI " inside the binary data.
    let data = &raw[parser.position()..];
    if !data.first().is_some_and(|&b| whitespace(b)) {
        return Err(invalid());
    }
    let data = data.strip_prefix(b"\r\n").unwrap_or(&data[1..]);
    let (_, mut data) = data
        .split_last()
        .filter(|(b, _)| whitespace(**b))
        .ok_or_else(invalid)?;
    if let Some(len) = dict.get("Length").and_then(Object::as_i64) {
        let len = usize::try_from(len).map_err(|_| invalid())?;
        if len > data.len() || !data[len..].iter().all(|&v| whitespace(v)) {
            return Err(invalid());
        }
        data = &data[..len];
    }
    if data.len() > MAX_BYTES {
        return Err(Error::Limit("encoded inline image"));
    }
    decode(doc, resources, &Stream::new(dict, data), stencil)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dict(raw: &[u8]) -> Dict {
        let Object::Dict(d) = Object::parse(raw).unwrap() else {
            panic!()
        };
        d
    }

    #[test]
    fn inline_binary_keeps_whitespace_and_embedded_ei() -> Result<()> {
        let raw = b"BI /W 6 /H 1 /CS /G /BPC 8 ID\r\n EI Q\r\r\nEI";
        let image = inline(&Document::new(), &Dict::new(), raw, Color::BLACK)?;
        let expected: Vec<_> = b" EI Q\r".iter().flat_map(|&v| [v, v, v, 255]).collect();
        assert_eq!(image.data(), expected);
        Ok(())
    }

    #[test]
    fn packed_stencil_restarts_each_row_and_honors_decode() -> Result<()> {
        let raw = b"BI/W 3/H 2/IM true/D[1 0]/F/AHx ID af 5f>\nEI";
        let image = inline(
            &Document::new(),
            &Dict::new(),
            raw,
            Color::rgb8(34, 90, 155),
        )?;
        let ink = [34, 90, 155, 255];
        let clear = [0; 4];
        assert_eq!(image.data(), [ink, clear, ink, clear, ink, clear].concat());
        Ok(())
    }

    #[test]
    fn inline_indexed_and_wrapped_filters() -> Result<()> {
        let raw = b"BI/W 2/H 1/CS[/I /RGB 1 <ff0000 00ff00>]/BPC 8/F[/AHx/RL]/DP[null null] ID 01010080> EI";
        let image = inline(&Document::new(), &Dict::new(), raw, Color::BLACK)?;
        assert_eq!(image.data(), [0, 255, 0, 255, 255, 0, 0, 255]);
        Ok(())
    }

    #[test]
    fn named_palette_uses_icc_alternate_and_masks_before_decode() -> Result<()> {
        let mut doc = Document::new();
        let profile = doc.add_object(Stream::new(
            dict(b"<</N 4/Alternate/DeviceCMYK>>"),
            Vec::new(),
        ));
        let base = doc.add_object(vec![Object::name("ICCBased"), profile.into()]);
        let lookup = doc.add_object(Stream::compressed(
            Dict::new(),
            &[255, 0, 0, 0, 0, 255, 255, 0, 0, 0, 0, 128],
        )?);
        let mut names = Dict::new();
        names.insert(
            "P",
            vec![
                Object::name("Indexed"),
                base.into(),
                2.into(),
                lookup.into(),
            ],
        );
        let mut resources = Dict::new();
        resources.insert("ColorSpace", doc.add_object(names));
        let d =
            dict(b"<</Width 4/Height 1/BitsPerComponent 2/ColorSpace/P/Decode[3 0]/Mask[1 1]>>");
        let stream = Stream::new(d, vec![0b00011011]);
        let image = decode(&doc, &resources, &stream, Color::BLACK)?;
        assert_eq!(
            image.data(),
            [
                127, 127, 127, 255, 0, 0, 0, 0, 237, 28, 36, 255, 0, 174, 239, 255
            ]
        );
        Ok(())
    }

    #[test]
    fn flate_predictor_and_soft_mask_premultiply_and_remove_matte() -> Result<()> {
        let mut doc = Document::new();
        let mut d = dict(b"<</Width 2/Height 1/BitsPerComponent 8/ColorSpace/DeviceRGB>>");
        let mask =
            dict(b"<</Width 1/Height 1/BitsPerComponent 16/ColorSpace/DeviceGray/Decode[1 0]>>");
        let mut mask = Stream::compressed(mask, &[0x7f, 0xff])?;
        d.insert("SMask", doc.add_object(mask.clone()));
        let mut stream = Stream::compressed(d, &[1, 191, 127, 127, 9, 229, 179])?;
        stream.dict.insert(
            "DecodeParms",
            doc.add_object(dict(b"<</Columns 2/Colors 3/Predictor 15>>")),
        );
        let image = decode(&doc, &Dict::new(), &stream, Color::BLACK)?;
        assert_eq!(image.data(), [96, 64, 64, 128, 100, 50, 25, 128]);
        mask.dict
            .insert("Matte", vec![1.into(), 1.into(), 1.into()]);
        stream.dict.insert("SMask", doc.add_object(mask));
        let image = decode(&doc, &Dict::new(), &stream, Color::BLACK)?;
        assert_eq!(image.data(), [64, 0, 0, 128, 73, 0, 0, 128]);
        Ok(())
    }

    #[test]
    fn jpeg_after_wrapper_checks_dimensions_before_decoding() -> Result<()> {
        let mut doc = Document::new();
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 100)
            .encode(&[255, 0, 0], 1, 1, image::ExtendedColorType::Rgb8)
            .unwrap();
        let d = dict(b"<</Width 1/Height 1/ColorSpace/DeviceRGB/BitsPerComponent 8>>");
        let mut stream = Stream::compressed(d, &jpeg)?;
        let filters = doc.add_object(vec![Object::name("Fl"), Object::name("DCT")]);
        stream.dict.insert("Filter", filters);
        let image = decode(&doc, &Dict::new(), &stream, Color::BLACK)?;
        let p = image.data();
        assert!(p[0] >= 250 && p[1] < 5 && p[2] < 5 && p[3] == 255);
        stream.dict.insert("Width", 2);
        assert!(decode(&doc, &Dict::new(), &stream, Color::BLACK).is_err());
        Ok(())
    }

    #[test]
    fn ycck_retains_inks_until_pdf_decode_and_mask() -> Result<()> {
        // One Adobe YCCK pixel, cyan when inverted via the PDF Decode array.
        let jpeg = Object::parse(b"<FFD8FFEE000E41646F626500640000000002
            FFDB0043000101010101010101010101010101010101010101010101010101010101010101
            0101010101010101010101010101010101010101010101010101010101010101
            FFDB0043010101010101010101010101010101010101010101010101010101010101010101
            0101010101010101010101010101010101010101010101010101010101010101
            FFC00014080001000104011100021101031101041100FFC400150001010000000000000000000000000000090A
            FFC40014100100000000000000000000000000000000FFC400150101010000000000000000000000000000090A
            FFC40014110100000000000000000000000000000000FFDA000E040100021103110400003F0017C53AFE17F0FFD9>")?;
        let d = dict(b"<</Width 1 /Height 1 /Filter /DCTDecode /ColorSpace /DeviceCMYK /Decode [1 0 1 0 1 0 1 0]>>");
        let mut stream = Stream::new(d, jpeg.as_bytes().unwrap());
        let doc = Document::new();
        let res = Dict::new();
        let preview = decode(&doc, &res, &stream, Color::BLACK)?;
        let rgba = preview.data();
        assert!(
            rgba[0] <= 3 && rgba[1] > 165 && rgba[2] > 230 && rgba[3] == 255,
            "{rgba:?}"
        );
        stream.dict.remove("Decode");
        assert!(
            decode(&doc, &res, &stream, Color::BLACK)?.data()[..3]
                .iter()
                .all(|&v| v <= 3)
        );
        stream
            .dict
            .insert("Mask", Object::parse(b"[0 3 250 255 250 255 250 255]")?);
        assert_eq!(decode(&doc, &res, &stream, Color::BLACK)?.data(), [0; 4]);
        Ok(())
    }

    #[test]
    fn rejects_oversize_truncated_and_cyclic_images() -> Result<()> {
        let doc = Document::new();
        let resources = dict(b"<</ColorSpace<</A/B/B/A>>>>");
        for raw in [
            b"BI/W 65535/H 65535/BPC 1/CS/G ID x EI".as_slice(),
            b"BI/W 1/H 1/BPC 8/CS/RGB ID ab EI",
            b"BI/W 1/H 1/BPC 8/CS/A ID x EI",
            b"BI/W 1/H 1/BPC 8/CS[/I/RGB 1 <00>] ID x EI",
            b"BI/W 1/H 1/CS[/DeviceN [/Cyan /None /None /None /None] /DeviceCMYK null] ID hello EI",
            b"BI/W 1/H 1/IM true ID x",
        ] {
            assert!(inline(&doc, &resources, raw, Color::BLACK).is_err());
        }
        let d = dict(b"<</Width 1/Height 1/ColorSpace/DeviceGray/BitsPerComponent 8>>");
        let stream = Stream::compressed(d, &[0; 4096])?;
        assert!(matches!(
            decode(&doc, &resources, &stream, Color::BLACK),
            Err(Error::Limit(_))
        ));
        Ok(())
    }
}
