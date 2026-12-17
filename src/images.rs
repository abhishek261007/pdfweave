use crate::content::{Operation, encode_content};
use crate::graphics::Rect;
use crate::{Dict, Document, Error, ObjId, Object, Result, Stream};
use png::{BitDepth, ColorType};
use std::io::Cursor;

const MAX_BYTES: usize = 64 * 1024 * 1024;
const MAX_PIXELS: usize = 16_000_000;

/// A page image resource. Several names can refer to the same image.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageInfo {
    /// Raw PDF resource name without the leading slash.
    pub name: Vec<u8>,
    pub object_id: Option<ObjId>,
    pub width: u32,
    pub height: u32,
    pub bits_per_component: Option<u8>,
    /// Color space name or the first name of a color space array.
    pub color_space: Option<Vec<u8>>,
    pub filters: Vec<Vec<u8>>,
    pub has_soft_mask: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageFormat {
    Jpeg,
    Png,
}

/// A complete image file, suitable for saving or passing to `draw_image`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtractedImage {
    pub format: ImageFormat,
    pub data: Vec<u8>,
}

impl Document {
    /// List image XObjects in the page's effective resources, including unused
    /// entries. Does not traverse Form XObjects or inline images.
    pub fn images(&self, page: usize) -> Result<Vec<ImageInfo>> {
        let resources = self.page_resources(page)?;
        let mut images = Vec::new();
        let Some(objects) = xobjects(self, &resources)? else {
            return Ok(images);
        };
        for (name, obj) in objects.iter() {
            let Some(image) = as_image(self, obj)? else {
                continue;
            };
            if images.len() >= 16_384 || name.len() > 1024 {
                return Err(Error::Limit("page image resources"));
            }
            let dict = &image.dict;
            let (width, height) = dimensions(self, dict)?;
            let space = match entry(self, dict, "ColorSpace")? {
                Some(Object::Array(items)) => items.first(),
                other => other,
            };
            let bits = entry(self, dict, "BitsPerComponent")?
                .map(|value| {
                    value
                        .as_i64()
                        .and_then(|n| u8::try_from(n).ok())
                        .ok_or_else(|| Error::Invalid("image /BitsPerComponent".into()))
                })
                .transpose()?;
            images.push(ImageInfo {
                name: name.to_vec(),
                object_id: obj.as_ref_id(),
                width,
                height,
                bits_per_component: bits,
                color_space: space.map(|obj| image_name(self, obj)).transpose()?,
                filters: filters(self, dict)?,
                has_soft_mask: soft_mask(self, dict)?.is_some(),
            });
        }
        Ok(images)
    }

    /// Extract the original DCT JPEG (without any separate PDF mask), or
    /// decode a DeviceGray/DeviceRGB raster and its optional gray soft mask
    /// into a PNG. Names are the raw bytes returned by `images`.
    pub fn extract_image(&self, page: usize, name: impl AsRef<[u8]>) -> Result<ExtractedImage> {
        let resources = self.page_resources(page)?;
        let image = named_image(self, &resources, name.as_ref())?;
        let size = dimensions(self, &image.dict)?;
        let pixels = pixel_count(size)?;
        let chain = filters(self, &image.dict)?;
        if matches!(chain.last().map(Vec::as_slice), Some(b"DCTDecode" | b"DCT")) {
            // Only decode the wrapping filters, never re-encode a JPEG.
            let data = decode_filters(self, image, &chain[..chain.len() - 1], MAX_BYTES)?;
            if jpeg_info(&data)?.size != size {
                return Err(Error::Invalid("JPEG and XObject dimensions differ".into()));
            }
            return Ok(ExtractedImage {
                format: ImageFormat::Jpeg,
                data,
            });
        }

        let (channels, mut data) = raster(self, image, size, &chain)?;
        let mut color = if channels == 1 {
            ColorType::Grayscale
        } else {
            ColorType::Rgb
        };
        if let Some(obj) = soft_mask(self, &image.dict)? {
            let mask = as_image(self, obj)?.ok_or_else(|| Error::Invalid("image /SMask".into()))?;
            if dimensions(self, &mask.dict)? != size || soft_mask(self, &mask.dict)?.is_some() {
                return Err(Error::Unsupported(
                    "resampled or nested image soft mask".into(),
                ));
            }
            let (n, alpha) = raster(self, mask, size, &filters(self, &mask.dict)?)?;
            if n != 1 {
                return Err(Error::Invalid("image /SMask must be grayscale".into()));
            }
            color = if channels == 1 {
                ColorType::GrayscaleAlpha
            } else {
                ColorType::Rgba
            };
            let mut interleaved = Vec::with_capacity(pixels * (channels + 1));
            for (samples, opacity) in data.chunks_exact(channels).zip(alpha) {
                interleaved.extend_from_slice(samples);
                interleaved.push(opacity);
            }
            data = interleaved;
        }
        Ok(ExtractedImage {
            format: ImageFormat::Png,
            data: encode_png(size, color, &data)?,
        })
    }

    /// Draw a JPEG or PNG scaled to `rect` in PDF page coordinates. Returns
    /// the new resource name. Images are limited to 64 MiB and 16 MP.
    pub fn draw_image(&mut self, page: usize, bytes: &[u8], rect: Rect) -> Result<Vec<u8>> {
        let Rect {
            x,
            y,
            width,
            height,
        } = rect;
        let (right, top) = (x + width, y + height);
        if !right.is_finite() || !top.is_finite() || right <= x || top <= y {
            return Err(Error::Invalid("image rectangle".into()));
        }
        self.page_id(page)?;
        self.transaction(|doc| {
            let id = embed(doc, bytes)?;
            let name = doc.add_resource(page, "XObject", "Im", id.into())?;
            let matrix = [width, 0., 0., height, x, y].map(Object::Real);
            let raw = encode_content(&[
                Operation::new("cm", matrix.to_vec()),
                Operation::new("Do", vec![Object::name(&name)]),
            ])?;
            doc.append_page_content(page, &raw)?;
            Ok(name)
        })
    }

    /// Replace all uses of one image name on this page, preserving placement.
    /// Neither other names for the image nor other pages are modified.
    pub fn replace_image(
        &mut self,
        page: usize,
        name: impl AsRef<[u8]>,
        bytes: &[u8],
    ) -> Result<()> {
        let name = name.as_ref();
        named_image(self, &self.page_resources(page)?, name)?;
        self.transaction(|doc| {
            let id = embed(doc, bytes)?;
            doc.set_resource(page, "XObject", name, id.into())
        })
    }
}

fn entry<'a>(doc: &'a Document, dict: &'a Dict, key: &str) -> Result<Option<&'a Object>> {
    Ok(dict
        .get(key)
        .map(|v| doc.resolve(v))
        .transpose()?
        .filter(|v| !matches!(v, Object::Null)))
}

fn xobjects<'a>(doc: &'a Document, resources: &'a Dict) -> Result<Option<&'a Dict>> {
    match entry(doc, resources, "XObject")? {
        Some(Object::Dict(objects)) => Ok(Some(objects)),
        None => Ok(None),
        _ => Err(Error::Invalid("page /XObject dictionary".into())),
    }
}

fn as_image<'a>(doc: &'a Document, obj: &'a Object) -> Result<Option<&'a Stream>> {
    let Some(stream) = doc.resolve(obj)?.as_stream() else {
        return Ok(None);
    };
    Ok(entry(doc, &stream.dict, "Subtype")?
        .is_some_and(|s| s.is_name("Image"))
        .then_some(stream))
}

fn named_image<'a>(doc: &'a Document, resources: &'a Dict, name: &[u8]) -> Result<&'a Stream> {
    if let Some(obj) = xobjects(doc, resources)?.and_then(|objects| objects.get(name))
        && let Some(image) = as_image(doc, obj)?
    {
        return Ok(image);
    }
    Err(Error::Invalid("no such page image resource".into()))
}

fn soft_mask<'a>(doc: &'a Document, dict: &'a Dict) -> Result<Option<&'a Object>> {
    Ok(entry(doc, dict, "SMask")?.filter(|obj| !obj.is_name("None")))
}

fn dimensions(doc: &Document, dict: &Dict) -> Result<(u32, u32)> {
    let dimension = |key| {
        entry(doc, dict, key)?
            .and_then(Object::as_i64)
            .and_then(|n| u32::try_from(n).ok())
            .filter(|&n| n != 0)
            .ok_or_else(|| Error::Invalid(format!("image /{key}")))
    };
    Ok((dimension("Width")?, dimension("Height")?))
}

fn pixel_count((width, height): (u32, u32)) -> Result<usize> {
    if width == 0 || height == 0 {
        return Err(Error::Invalid("empty image".into()));
    }
    let pixels = u64::from(width) * u64::from(height);
    if width > 65535 || height > 65535 || pixels > MAX_PIXELS as u64 {
        return Err(Error::Limit("image dimensions"));
    }
    Ok(pixels as usize)
}

// Bound copies of indirect metadata shared by many image resources.
fn image_name(doc: &Document, obj: &Object) -> Result<Vec<u8>> {
    let name = doc
        .resolve(obj)?
        .as_name()
        .ok_or_else(|| Error::Invalid("expected image name".into()))?;
    if name.len() > 255 {
        return Err(Error::Limit("image metadata name"));
    }
    Ok(name.to_vec())
}

fn filters(doc: &Document, dict: &Dict) -> Result<Vec<Vec<u8>>> {
    match entry(doc, dict, "Filter")? {
        None => Ok(Vec::new()),
        Some(Object::Array(items)) if items.len() > 16 => Err(Error::Limit("image filter count")),
        Some(Object::Array(items)) => items.iter().map(|obj| image_name(doc, obj)).collect(),
        Some(single) => Ok(vec![image_name(doc, single)?]),
    }
}

fn decode_filters(
    doc: &Document,
    image: &Stream,
    chain: &[Vec<u8>],
    limit: usize,
) -> Result<Vec<u8>> {
    if image.data.len() > MAX_BYTES {
        return Err(Error::Limit("encoded image"));
    }
    if chain.is_empty() {
        if image.data.len() > limit {
            return Err(Error::Limit("decoded image"));
        }
        return Ok(image.data.to_vec());
    }
    let params = match entry(doc, &image.dict, "DecodeParms")? {
        None => &[][..],
        Some(Object::Array(items)) if items.len() >= chain.len() => &items[..chain.len()],
        Some(obj @ Object::Dict(_)) if chain.len() == 1 => std::slice::from_ref(obj),
        _ => return Err(Error::Invalid("image /DecodeParms".into())),
    };
    // Intermediate stages (e.g. ASCII85 over Flate) can be larger than the
    // final raster. Apply the exact sample limit only to the last stage.
    let mut data = image.data.clone();
    for (i, name) in chain.iter().enumerate() {
        let mut dict = Dict::new();
        dict.insert("Filter", Object::name(name));
        if let Some(param) = params.get(i) {
            dict.insert("DecodeParms", doc.resolve(param)?.clone());
        }
        let stream = Stream::new(dict, data);
        if i + 1 == chain.len() {
            return stream.decoded_with_limit(limit);
        }
        data = stream.decoded_with_limit(MAX_BYTES)?.into();
    }
    unreachable!("nonempty image filter chain")
}

/// Return tightly packed 8-bit samples. Row padding belongs to each row, not
/// the end of the stream, for 1/2/4-bit PDF images.
fn raster(
    doc: &Document,
    image: &Stream,
    size: (u32, u32),
    chain: &[Vec<u8>],
) -> Result<(usize, Vec<u8>)> {
    let dict = &image.dict;
    if entry(doc, dict, "Mask")?.is_some()
        || entry(doc, dict, "Matte")?.is_some()
        || matches!(entry(doc, dict, "ImageMask")?, Some(Object::Bool(true)))
    {
        return Err(Error::Unsupported(
            "explicit mask, matte or stencil image".into(),
        ));
    }
    let channels = match entry(doc, dict, "ColorSpace")?.and_then(Object::as_name) {
        Some(b"DeviceGray" | b"G") => 1,
        Some(b"DeviceRGB" | b"RGB") => 3,
        _ => return Err(Error::Unsupported("image color space".into())),
    };
    let bits = match entry(doc, dict, "BitsPerComponent")?.and_then(Object::as_i64) {
        Some(n @ (1 | 2 | 4 | 8 | 16)) => n as usize,
        _ => return Err(Error::Unsupported("image sample depth".into())),
    };
    let samples = size.0 as usize * channels;
    let row = (samples * bits).div_ceil(8);
    let expected = row * size.1 as usize;
    if expected > MAX_BYTES {
        return Err(Error::Limit("decoded image"));
    }
    let raw = decode_filters(doc, image, chain, expected)?;
    if raw.len() != expected {
        return Err(Error::Invalid("wrong image sample count".into()));
    }
    let mut data = match bits {
        8 => raw,
        16 => raw.into_iter().step_by(2).collect(),
        _ => {
            let mut expanded = Vec::with_capacity(samples * size.1 as usize);
            let mask = (1u8 << bits) - 1;
            for line in raw.chunks_exact(row) {
                for i in 0..samples {
                    let shift = 8 - bits - (i * bits % 8);
                    let sample = (line[i * bits / 8] >> shift) & mask;
                    expanded.push(sample * (255 / mask));
                }
            }
            expanded
        }
    };
    if let Some(decode) = entry(doc, dict, "Decode")? {
        let values = decode
            .as_array()
            .filter(|a| a.len() == 2 * channels)
            .ok_or_else(|| Error::Invalid("image /Decode".into()))?;
        for (i, pair) in values.as_chunks::<2>().0.iter().enumerate() {
            match (
                doc.resolve(&pair[0])?.as_f64(),
                doc.resolve(&pair[1])?.as_f64(),
            ) {
                (Some(0.0), Some(1.0)) => {}
                (Some(1.0), Some(0.0)) => {
                    for sample in data.iter_mut().skip(i).step_by(channels) {
                        *sample = 255 - *sample;
                    }
                }
                _ => return Err(Error::Unsupported("image /Decode range".into())),
            }
        }
    }
    Ok((channels, data))
}

pub(crate) fn encode_png(size: (u32, u32), color: ColorType, data: &[u8]) -> Result<Vec<u8>> {
    let err = |e| Error::Invalid(format!("encoding PNG: {e}"));
    let mut output = Vec::new();
    let mut encoder = png::Encoder::new(&mut output, size.0, size.1);
    encoder.set_color(color);
    encoder.set_depth(BitDepth::Eight);
    let mut writer = encoder.write_header().map_err(err)?;
    writer.write_image_data(data).map_err(err)?;
    writer.finish().map_err(err)?;
    Ok(output)
}

fn image_dict((width, height): (u32, u32), space: &str) -> Dict {
    let mut dict = Dict::new();
    dict.insert("Type", Object::name("XObject"));
    dict.insert("Subtype", Object::name("Image"));
    dict.insert("Width", width);
    dict.insert("Height", height);
    dict.insert("ColorSpace", Object::name(space));
    dict.insert("BitsPerComponent", 8);
    dict
}

fn embed(doc: &mut Document, bytes: &[u8]) -> Result<ObjId> {
    if bytes.len() > MAX_BYTES {
        return Err(Error::Limit("encoded image"));
    }
    if bytes.starts_with(b"\xff\xd8") {
        let info = jpeg_info(bytes)?;
        let mut dict = image_dict(info.size, info.space);
        dict.insert("Filter", Object::name("DCTDecode"));
        if info.invert_cmyk {
            dict.insert(
                "Decode",
                [1, 0, 1, 0, 1, 0, 1, 0].map(Object::from).to_vec(),
            );
        }
        return Ok(doc.add_object(Stream::new(dict, bytes)));
    }
    if !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Err(Error::Invalid("expected a JPEG or PNG".into()));
    }

    let err = |e| match e {
        png::DecodingError::LimitsExceeded => Error::Limit("PNG decoder"),
        _ => Error::Invalid(format!("PNG: {e}")),
    };
    let mut decoder =
        png::Decoder::new_with_limits(Cursor::new(bytes), png::Limits { bytes: MAX_BYTES });
    decoder.ignore_checksums(false);
    decoder.set_ignore_text_chunk(true);
    decoder.set_ignore_iccp_chunk(true);
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let header = decoder.read_header_info().map_err(err)?;
    let size = (header.width, header.height);
    let pixels = pixel_count(size)?;
    let mut reader = decoder.read_info().map_err(err)?;
    if reader.info().animation_control.is_some() {
        return Err(Error::Unsupported("animated PNG".into()));
    }
    let len = reader
        .output_buffer_size()
        .filter(|&n| n <= MAX_BYTES)
        .ok_or(Error::Limit("PNG output"))?;
    let mut data = vec![0; len];
    let frame = reader.next_frame(&mut data).map_err(err)?;
    reader.finish().map_err(err)?;
    let (channels, space) = match frame.color_type {
        ColorType::Grayscale | ColorType::GrayscaleAlpha => (1, "DeviceGray"),
        ColorType::Rgb | ColorType::Rgba => (3, "DeviceRGB"),
        ColorType::Indexed => return Err(Error::Invalid("unexpanded PNG palette".into())),
    };
    let stride = frame.color_type.samples();
    if frame.bit_depth != BitDepth::Eight
        || (frame.width, frame.height) != size
        || len != pixels * stride
    {
        return Err(Error::Invalid("unexpected PNG frame".into()));
    }
    let mut dict = image_dict(size, space);
    if stride > channels {
        // Compact color samples in place; PDF stores unassociated alpha in a
        // separate grayscale XObject, never as a fourth RGB component.
        let mut alpha = Vec::with_capacity(pixels);
        for i in 0..pixels {
            let start = i * stride;
            alpha.push(data[start + channels]);
            data.copy_within(start..start + channels, i * channels);
        }
        data.truncate(pixels * channels);
        let mask = Stream::compressed(image_dict(size, "DeviceGray"), &alpha)?;
        dict.insert("SMask", doc.add_object(mask));
    }
    Ok(doc.add_object(Stream::compressed(dict, &data)?))
}

struct JpegInfo {
    size: (u32, u32),
    space: &'static str,
    invert_cmyk: bool,
}

// JPEG is passed through to the PDF viewer. Check the marker structure,
// tables, frame and scans through EOI, without decompressing DCT coefficients.
fn jpeg_info(bytes: &[u8]) -> Result<JpegInfo> {
    let invalid = || Error::Invalid("malformed or truncated JPEG".into());
    let mut rest = bytes.strip_prefix(b"\xff\xd8").ok_or_else(invalid)?;
    let mut size = (0, 0);
    let mut components: &[u8] = &[];
    let mut progressive = false;
    let mut adobe = false;
    let mut quant = 0u8;
    let mut huffman = [0u8; 2];
    let mut scanned = 0u8;
    loop {
        if rest.first() != Some(&0xff) {
            return Err(invalid());
        }
        while rest.first() == Some(&0xff) {
            rest = &rest[1..];
        }
        let (&marker, tail) = rest.split_first().ok_or_else(invalid)?;
        if marker == 0xd9 {
            let count = components.len() / 3;
            if scanned == 0 || scanned.count_ones() as usize != count {
                return Err(invalid());
            }
            let space = match count {
                1 => "DeviceGray",
                3 => "DeviceRGB",
                4 => "DeviceCMYK",
                _ => return Err(invalid()),
            };
            return Ok(JpegInfo {
                size,
                space,
                invert_cmyk: count == 4 && adobe,
            });
        }
        let [hi, lo, ..] = tail else {
            return Err(invalid());
        };
        let length = u16::from_be_bytes([*hi, *lo]) as usize;
        let mut segment = tail.get(2..length).ok_or_else(invalid)?;
        rest = &tail[length..];
        match marker {
            0xc0..=0xc2 => {
                let [depth, yh, yl, xh, xl, n, parts @ ..] = segment else {
                    return Err(invalid());
                };
                if !components.is_empty() || parts.len() != 3 * usize::from(*n) {
                    return Err(invalid());
                }
                if *depth != 8 || !matches!(*n, 1 | 3 | 4) {
                    return Err(Error::Unsupported("JPEG sample depth or components".into()));
                }
                size = (
                    u16::from_be_bytes([*xh, *xl]).into(),
                    u16::from_be_bytes([*yh, *yl]).into(),
                );
                pixel_count(size)?;
                progressive = marker == 0xc2;
                components = parts;
                let triples = parts.as_chunks::<3>().0;
                for (i, part) in triples.iter().enumerate() {
                    if triples[..i].iter().any(|prev| prev[0] == part[0])
                        || !(1..=4).contains(&(part[1] >> 4))
                        || !(1..=4).contains(&(part[1] & 15))
                        || part[2] > 3
                    {
                        return Err(invalid());
                    }
                }
            }
            0xdb | 0xc4 => {
                if segment.is_empty() {
                    return Err(invalid());
                }
                while let Some((&id, body)) = segment.split_first() {
                    let class = (id >> 4) as usize;
                    if class > 1 || id & 15 > 3 {
                        return Err(invalid());
                    }
                    let bit = 1 << (id & 15);
                    let len = if marker == 0xdb {
                        let len = 64 << class;
                        let values = body.get(..len).ok_or_else(invalid)?;
                        if values
                            .chunks_exact(1 << class)
                            .any(|v| v.iter().all(|&b| b == 0))
                        {
                            return Err(invalid());
                        }
                        quant |= bit;
                        len
                    } else {
                        let counts = body.get(..16).ok_or_else(invalid)?;
                        // No code may be all ones, even in a complete tree.
                        let mut slots = 1i32;
                        for &count in counts {
                            slots = 2 * slots - i32::from(count);
                            if slots <= 0 {
                                return Err(invalid());
                            }
                        }
                        let symbols: usize = counts.iter().map(|&n| n as usize).sum();
                        if !(1..=256).contains(&symbols) {
                            return Err(invalid());
                        }
                        huffman[class] |= bit;
                        16 + symbols
                    };
                    segment = body.get(len..).ok_or_else(invalid)?;
                }
            }
            0xda => {
                let [n, selectors @ .., start, end, approx] = segment else {
                    return Err(invalid());
                };
                if *n == 0
                    || selectors.len() != 2 * usize::from(*n)
                    || start > end
                    || *end > 63
                    || (*approx & 15) > 13
                    || (*approx >> 4) > 13
                    || (*approx >= 16 && (*approx >> 4) != (*approx & 15) + 1)
                    || (!progressive && (*start, *end, *approx) != (0, 63, 0))
                    || (progressive && ((*start == 0 && *end != 0) || (*start > 0 && *n != 1)))
                {
                    return Err(invalid());
                }
                let mut selected = 0u8;
                for pair in selectors.as_chunks::<2>().0 {
                    let i = components
                        .as_chunks::<3>()
                        .0
                        .iter()
                        .position(|part| part[0] == pair[0])
                        .ok_or_else(invalid)?;
                    let (dc, ac) = (pair[1] >> 4, pair[1] & 15);
                    if selected & (1 << i) != 0
                        || quant & (1 << components[3 * i + 2]) == 0
                        || dc > 3
                        || ac > 3
                        || (*start == 0 && *approx < 16 && huffman[0] & (1 << dc) == 0)
                        || (*end != 0 && huffman[1] & (1 << ac) == 0)
                    {
                        return Err(invalid());
                    }
                    selected |= 1 << i;
                }
                if *start == 0 && *approx < 16 {
                    scanned |= selected;
                }
                // Skip byte-stuffed FF samples and restart markers within a scan.
                let mut pos = 0;
                loop {
                    pos += rest[pos..]
                        .iter()
                        .position(|&b| b == 0xff)
                        .ok_or_else(invalid)?;
                    if !matches!(rest.get(pos + 1), Some(0 | 0xd0..=0xd7)) {
                        break;
                    }
                    pos += 2;
                }
                if pos == 0 {
                    return Err(invalid());
                }
                rest = &rest[pos..];
            }
            0xee if segment.starts_with(b"Adobe") => adobe = true,
            0xe0..=0xef | 0xfe => {}
            0xdd if segment.len() == 2 => {}
            _ => return Err(Error::Unsupported("JPEG marker or coding mode".into())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // A one-block gray JPEG with a unit quantizer, zero DC and end-of-block.
    fn jpeg() -> Vec<u8> {
        let mut bytes = vec![0xff, 0xd8, 0xff, 0xdb, 0, 67, 0];
        bytes.extend([1; 64]);
        bytes.extend([0xff, 0xc0, 0, 11, 8, 0, 1, 0, 1, 1, 1, 0x11, 0]);
        bytes.extend([0xff, 0xc4, 0, 38]);
        for id in [0, 0x10] {
            bytes.extend([id, 1]);
            bytes.extend([0; 16]);
        }
        bytes.extend([0xff, 0xda, 0, 8, 1, 1, 0, 0, 63, 0, 0x3f, 0xff, 0xd9]);
        bytes
    }

    fn png_pixels(image: ExtractedImage, color: ColorType) -> Vec<u8> {
        assert_eq!(image.format, ImageFormat::Png);
        let mut reader = png::Decoder::new(Cursor::new(image.data))
            .read_info()
            .unwrap();
        let mut samples = vec![0; reader.output_buffer_size().unwrap()];
        let frame = reader.next_frame(&mut samples).unwrap();
        assert_eq!(frame.color_type, color);
        assert_eq!(frame.bit_depth, BitDepth::Eight);
        samples
    }

    #[test]
    fn png_draw_and_soft_mask_survive_pdf_round_trip() -> Result<()> {
        let mut doc = Document::new();
        doc.add_page(200., 150.)?;
        let rgba = [10, 20, 30, 0, 55, 77, 99, 130, 2, 3, 4, 255, 5, 6, 7, 8];
        let bytes = encode_png((2, 2), ColorType::Rgba, &rgba)?;
        let rect = Rect::new(12.5, 14., 32., 28.);
        let name = doc.draw_image(0, &bytes, rect)?;
        let doc = Document::from_bytes(&doc.to_bytes()?)?;
        let images = doc.images(0)?;
        assert_eq!(images.len(), 1);
        let info = &images[0];
        assert_eq!(info.name, name);
        assert_eq!((info.width, info.height), (2, 2));
        assert_eq!(info.color_space.as_deref(), Some(b"DeviceRGB".as_slice()));
        assert!(info.has_soft_mask);
        let image = doc.get(info.object_id.unwrap())?.as_stream().unwrap();
        assert_eq!(image.decoded()?, [10, 20, 30, 55, 77, 99, 2, 3, 4, 5, 6, 7]);
        let mask = doc
            .resolve(image.dict.get("SMask").unwrap())?
            .as_stream()
            .unwrap();
        assert_eq!(mask.decoded()?, [0, 130, 255, 8]);
        let placements = doc.placements(0)?;
        assert_eq!(placements[0].name, name);
        assert_eq!(placements[0].bounds, rect);
        assert_eq!(
            png_pixels(doc.extract_image(0, name)?, ColorType::Rgba),
            rgba
        );
        Ok(())
    }

    #[test]
    fn expands_transparent_palette_png_to_rgb_and_alpha() -> Result<()> {
        let mut indexed = Vec::new();
        let mut encoder = png::Encoder::new(&mut indexed, 2, 1);
        encoder.set_color(ColorType::Indexed);
        encoder.set_depth(BitDepth::One);
        encoder.set_palette(vec![20, 30, 40, 100, 110, 120]);
        encoder.set_trns(vec![10, 240]);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(&[0b1000_0000]).unwrap();
        writer.finish().unwrap();
        let mut doc = Document::new();
        doc.add_page(100., 100.)?;
        let name = doc.draw_image(0, &indexed, Rect::new(1., 2., 30., 20.))?;
        assert_eq!(
            png_pixels(doc.extract_image(0, name)?, ColorType::Rgba),
            [100, 110, 120, 240, 20, 30, 40, 10]
        );
        Ok(())
    }

    #[test]
    fn replacing_one_inherited_name_preserves_aliases_other_pages_and_content() -> Result<()> {
        let mut doc = Document::new();
        doc.add_page(100., 100.)?;
        doc.add_page(100., 100.)?;
        let original = jpeg();
        let name = doc.draw_image(0, &original, Rect::new(5., 8., 20., 14.))?;
        let content = doc.page_content(0)?;
        let image = doc.images(0)?[0].object_id.unwrap();
        let mut group = Dict::new();
        group.insert(&name, image);
        group.insert(b"alias\xff", image);
        let mut form = Dict::new();
        form.insert("Subtype", Object::name("Form"));
        group.insert("form", doc.add_object(Stream::new(form, Vec::new())));
        let mut resources = Dict::new();
        resources.insert("XObject", doc.add_object(group));
        let shared = doc.add_object(resources);
        let parent = doc
            .page_dict(0)?
            .get("Parent")
            .unwrap()
            .as_ref_id()
            .unwrap();
        doc.get_mut(parent)?
            .as_dict_mut()
            .unwrap()
            .insert("Resources", shared);
        for page in [0, 1] {
            doc.page_dict_mut(page)?.remove("Resources");
        }
        assert_eq!(doc.images(0)?.len(), 2);
        assert!(doc.replace_image(0, b"form", &original).is_err());
        assert!(doc.replace_image(0, b"missing", &original).is_err());
        let ga = [100, 255, 50, 2];
        let png = encode_png((2, 1), ColorType::GrayscaleAlpha, &ga)?;
        doc.replace_image(0, &name, &png)?;
        let mut doc = Document::from_bytes(&doc.to_bytes()?)?;
        assert_eq!(doc.page_content(0)?, content);
        assert_eq!(
            png_pixels(doc.extract_image(0, &name)?, ColorType::GrayscaleAlpha),
            ga
        );
        assert_eq!(doc.extract_image(0, b"alias\xff")?.data, original);
        let other = doc.extract_image(1, &name)?;
        assert_eq!(other.format, ImageFormat::Jpeg);
        assert_eq!(other.data, original);
        doc.replace_image(0, &name, &original)?;
        assert_eq!(doc.extract_image(0, name)?, other);
        Ok(())
    }

    #[test]
    fn extracts_wrapped_jpeg_and_packed_inverted_grayscale() -> Result<()> {
        let mut doc = Document::new();
        doc.add_page(100., 100.)?;
        let mut wrapped = Stream::compressed(image_dict((1, 1), "DeviceGray"), &jpeg())?;
        wrapped.dict.insert(
            "Filter",
            vec![Object::name("FlateDecode"), Object::name("DCTDecode")],
        );
        wrapped
            .dict
            .insert("DecodeParms", vec![Object::Null, Dict::new().into()]);
        let id = doc.add_object(wrapped);
        doc.set_resource(0, "XObject", b"jpeg", id.into())?;
        assert_eq!(doc.extract_image(0, "jpeg")?.data, jpeg());

        let mut gray = image_dict((3, 2), "DeviceGray");
        gray.insert("BitsPerComponent", 1);
        gray.insert("Decode", vec![1.into(), 0.into()]);
        let id = doc.add_object(Stream::new(gray, vec![0b10111111, 0b01000000]));
        doc.set_resource(0, "XObject", b"gray", id.into())?;
        let bytes = png_pixels(doc.extract_image(0, "gray")?, ColorType::Grayscale);
        assert_eq!(bytes, [0, 255, 0, 255, 0, 255]);
        Ok(())
    }

    #[test]
    fn bounded_filter_chain_allows_intermediate_compression_overhead() -> Result<()> {
        let mut doc = Document::new();
        doc.add_page(100., 100.)?;
        let mut params = Dict::new();
        params.insert("Predictor", 15);
        params.insert("Columns", 2);
        let predictor = doc.add_object(params);
        let inner = Stream::compressed(Dict::new(), &[1, 23, 4])?;
        let mut outer = Stream::compressed(image_dict((2, 1), "DeviceGray"), &inner.data)?;
        outer
            .dict
            .insert("Filter", vec![Object::name("FlateDecode"); 2]);
        outer
            .dict
            .insert("DecodeParms", vec![Object::Null, predictor.into()]);
        let id = doc.add_object(outer);
        doc.set_resource(0, "XObject", b"test", id.into())?;
        let image = doc.extract_image(0, "test")?;
        assert_eq!(png_pixels(image, ColorType::Grayscale), [23, 27]);
        Ok(())
    }

    #[test]
    fn invalid_inputs_do_not_edit_the_page() -> Result<()> {
        let mut doc = Document::new();
        doc.add_page(100., 100.)?;
        let rect = Rect::new(0., 0., 10., 10.);
        let jpg = jpeg();
        for end in 0..jpg.len() {
            assert!(jpeg_info(&jpg[..end]).is_err());
        }
        let mut png = encode_png((1, 1), ColorType::Rgb, &[0, 1, 2])?;
        let before = doc.to_bytes()?;
        assert!(doc.draw_image(0, &png[..png.len() - 4], rect).is_err());
        png[29] ^= 1; // IHDR CRC
        assert!(doc.draw_image(0, &png, rect).is_err());
        assert!(
            doc.draw_image(0, &jpg, Rect::new(0., 0., f64::NAN, 1.))
                .is_err()
        );
        let mut corrupt = jpg.clone();
        corrupt[4..6].copy_from_slice(&[0, 1]); // invalid DQT length
        assert!(doc.draw_image(0, &corrupt, rect).is_err());
        assert_eq!(doc.to_bytes()?, before);
        let name = doc.draw_image(0, &jpg, rect)?;
        assert!(doc.replace_image(0, &name, b"not a picture").is_err());
        assert_eq!(doc.extract_image(0, &name)?.data, jpg);
        Ok(())
    }

    #[test]
    fn rejects_large_dimensions_and_inconsistent_raster_sizes() -> Result<()> {
        let mut doc = Document::new();
        doc.add_page(100., 100.)?;
        let huge = image_dict((u32::MAX, u32::MAX), "DeviceRGB");
        let id = doc.add_object(Stream::new(huge, Vec::new()));
        doc.set_resource(0, "XObject", b"huge", id.into())?;
        assert!(matches!(doc.extract_image(0, "huge"), Err(Error::Limit(_))));
        for data in [&[1, 2][..], &[0; 4096][..]] {
            let id = doc.add_object(Stream::compressed(image_dict((1, 1), "DeviceRGB"), data)?);
            doc.set_resource(0, "XObject", b"bad", id.into())?;
            assert!(doc.extract_image(0, "bad").is_err());
        }
        Ok(())
    }
}
