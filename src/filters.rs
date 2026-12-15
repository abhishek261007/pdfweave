use crate::{Dict, Document, Error, Object, Result, Stream};
use flate2::{Compression, Decompress, FlushDecompress, Status, read::ZlibEncoder};
use std::{borrow::Cow, io::Read};

const DEFAULT_LIMIT: usize = 256 * 1024 * 1024;
const MAX_FILTERS: usize = 32;

impl Document {
    /// Decode a stream in its owning document, resolving indirect filter names,
    /// arrays, and predictor parameters before applying the output limit.
    pub fn decode_stream(&self, stream: &Stream, max: usize) -> Result<Vec<u8>> {
        let Some(filter) = stream.dict.get("Filter") else {
            return stream.decoded_with_limit(max);
        };
        if filter.as_name().is_some() && !stream.dict.contains_key("DecodeParms") {
            return stream.decoded_with_limit(max);
        }
        let mut dict = Dict::new();
        for key in ["Filter", "DecodeParms"] {
            let Some(value) = stream.dict.get(key) else {
                continue;
            };
            let items = entries(Some(self.resolve(value)?));
            if items.len() > MAX_FILTERS {
                return Err(Error::Limit("stream filter chain"));
            }
            let mut resolved = Vec::new();
            for item in items {
                let item = self.resolve(item)?;
                let value = match (key, item) {
                    ("Filter", Object::Name(name)) if name.len() <= 255 => item.clone(),
                    ("DecodeParms", Object::Dict(params)) => {
                        let mut d = Dict::new();
                        for k in [
                            "Predictor",
                            "BitsPerComponent",
                            "Columns",
                            "Colors",
                            "EarlyChange",
                        ] {
                            if let Some(val) = params.get(k) {
                                match self.resolve(val)? {
                                    Object::Int(n) => {
                                        d.insert(k, *n);
                                    }
                                    Object::Null => (),
                                    _ => {
                                        return Err(Error::Invalid(format!(
                                            "invalid /{k} in /DecodeParms"
                                        )));
                                    }
                                }
                            }
                        }
                        Object::Dict(d)
                    }
                    (_, Object::Null) => Object::Null,
                    _ => return Err(Error::Invalid(format!("invalid /{key}"))),
                };
                resolved.push(value);
            }
            dict.insert(key, resolved);
        }
        Stream::new(dict, stream.data.clone()).decoded_with_limit(max)
    }
}

impl Stream {
    /// Decode the stream with a 256 MiB limit per filter.
    pub fn decoded(&self) -> Result<Vec<u8>> {
        self.decoded_with_limit(DEFAULT_LIMIT)
    }

    /// Limit each filter's output (or the unfiltered data) to `max` bytes.
    /// Chains may have up to 32 filters.
    /// The original encoded bytes are retained even if a filter is unsupported.
    pub fn decoded_with_limit(&self, max: usize) -> Result<Vec<u8>> {
        let filters = entries(self.dict.get("Filter"));
        if filters.len() > MAX_FILTERS {
            return Err(Error::Limit("stream filter chain"));
        }
        let params = entries(self.dict.get("DecodeParms"));
        if !params.is_empty() && params.len() != filters.len() {
            return Err(Error::Invalid("/DecodeParms does not match /Filter".into()));
        }

        let mut data: Cow<'_, [u8]> = Cow::Borrowed(&self.data);
        for (index, filter) in filters.iter().enumerate() {
            let name = match filter {
                Object::Name(name) => name.as_slice(),
                Object::Ref(_) => return Err(Error::Unsupported("indirect /Filter".into())),
                _ => return Err(Error::Invalid("expected a name in /Filter".into())),
            };
            let params = match params.get(index) {
                None | Some(Object::Null) => None,
                Some(Object::Dict(dict)) => Some(dict),
                Some(Object::Ref(_)) => {
                    return Err(Error::Unsupported("indirect /DecodeParms".into()));
                }
                _ => {
                    return Err(Error::Invalid(
                        "expected dictionary or null in /DecodeParms".into(),
                    ));
                }
            };
            data = Cow::Owned(match name {
                b"FlateDecode" | b"Fl" => predicted(params, max, |limit| inflate(&data, limit))?,
                b"LZWDecode" | b"LZW" => {
                    let early = parameter(params, "EarlyChange", 1)?;
                    if early > 1 {
                        return Err(Error::Invalid("LZW /EarlyChange must be 0 or 1".into()));
                    }
                    predicted(params, max, |limit| lzw(&data, early, limit))?
                }
                b"ASCII85Decode" | b"A85" => ascii85(&data, max)?,
                b"ASCIIHexDecode" | b"AHx" => ascii_hex(&data, max)?,
                b"RunLengthDecode" | b"RL" => run_length(&data, max)?,
                _ if name.len() > 255 => {
                    return Err(Error::Unsupported("overlong stream filter name".into()));
                }
                _ => {
                    return Err(Error::Unsupported(format!(
                        "stream filter /{}",
                        String::from_utf8_lossy(name)
                    )));
                }
            });
        }
        check_size(0, data.len(), max)?;
        Ok(data.into_owned())
    }

    /// Encode raw bytes with FlateDecode, replacing any previous filter settings.
    /// Both raw and compressed data are limited to 256 MiB.
    pub fn compressed(mut dict: Dict, raw: &[u8]) -> Result<Self> {
        check_size(0, raw.len(), DEFAULT_LIMIT)?;
        let mut data = Vec::new();
        ZlibEncoder::new(raw, Compression::default())
            .take(DEFAULT_LIMIT as u64 + 1)
            .read_to_end(&mut data)?;
        if data.len() > DEFAULT_LIMIT {
            return Err(Error::Limit("compressed stream bytes"));
        }
        dict.insert("Filter", Object::name("FlateDecode"));
        dict.remove("DecodeParms");
        dict.insert("Length", data.len() as i64);
        if dict.contains_key("DL") {
            dict.insert("DL", raw.len() as i64);
        }
        Ok(Self::new(dict, data))
    }
}

fn entries(value: Option<&Object>) -> &[Object] {
    match value {
        None | Some(Object::Null) => &[],
        Some(Object::Array(items)) => items,
        Some(item) => std::slice::from_ref(item),
    }
}

fn parameter(params: Option<&Dict>, key: &str, default: usize) -> Result<usize> {
    match params.and_then(|d| d.get(key)) {
        None | Some(Object::Null) => Ok(default),
        Some(Object::Ref(_)) => Err(Error::Unsupported(format!(
            "indirect /{key} in /DecodeParms"
        ))),
        Some(value) => value
            .as_i64()
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(|| Error::Invalid(format!("expected nonnegative integer for /{key}"))),
    }
}

fn check_size(current: usize, additional: usize, max: usize) -> Result<()> {
    if current
        .checked_add(additional)
        .is_none_or(|size| size > max)
    {
        return Err(Error::Limit("decoded stream bytes"));
    }
    Ok(())
}

fn append(out: &mut Vec<u8>, bytes: &[u8], max: usize) -> Result<()> {
    check_size(out.len(), bytes.len(), max)?;
    out.extend_from_slice(bytes);
    Ok(())
}

fn inflate(input: &[u8], max: usize) -> Result<Vec<u8>> {
    // Require StreamEnd so a truncated zlib trailer cannot look like clean EOF.
    let mut decoder = Decompress::new(true);
    let mut out = Vec::new();
    let mut buf = [0; 8192];
    loop {
        let start = decoder.total_in() as usize;
        let size = buf.len().min((max - out.len()).saturating_add(1));
        let status = decoder
            .decompress(&input[start..], &mut buf[..size], FlushDecompress::None)
            .map_err(|e| Error::Invalid(format!("FlateDecode: {e}")))?;
        let written = decoder.total_out() as usize - out.len();
        append(&mut out, &buf[..written], max)?;
        if status == Status::StreamEnd {
            return Ok(out);
        }
        if written == 0 && decoder.total_in() as usize == start {
            return Err(Error::Invalid("truncated FlateDecode stream".into()));
        }
    }
}

fn lzw(input: &[u8], early: usize, max: usize) -> Result<Vec<u8>> {
    let mut bytes = input.iter();
    let mut out = Vec::new();
    // Entries are ranges into the decoded bytes, not copies of entire strings.
    let mut table = vec![0..0; 258];
    let mut previous = None;
    let (mut bits, mut available, mut width) = (0u32, 0, 9);
    loop {
        while available < width {
            let byte = bytes
                .next()
                .ok_or_else(|| Error::Invalid("missing LZW end code".into()))?;
            bits = (bits << 8) | u32::from(*byte);
            available += 8;
        }
        available -= width;
        let code = ((bits >> available) & ((1 << width) - 1)) as usize;
        match code {
            256 => {
                table.truncate(258);
                previous = None;
                width = 9;
                continue;
            }
            257 => return Ok(out),
            _ => {}
        }

        let start = out.len();
        if let Some(prev) = previous.replace(start)
            && table.len() < 4096
        {
            // Previous string followed by the first byte of the current string.
            table.push(prev..start + 1);
            if width < 12 && table.len() + early == 1 << width {
                width += 1;
            }
        }
        if code < 256 {
            append(&mut out, &[code as u8], max)?;
        } else {
            let range = table
                .get(code)
                .ok_or_else(|| Error::Invalid(format!("invalid LZW code {code}")))?;
            check_size(start, range.len(), max)?;
            if range.end > start {
                // The code names the entry just added (KwKwK).
                out.extend_from_within(range.start..start);
                out.push(out[range.start]);
            } else {
                out.extend_from_within(range.clone());
            }
        }
    }
}

fn space(byte: u8) -> bool {
    matches!(byte, 0 | 9 | 10 | 12 | 13 | 32)
}

fn ascii_hex(input: &[u8], max: usize) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut high = None;
    for &byte in input {
        if space(byte) {
            continue;
        }
        if byte == b'>' {
            if let Some(n) = high {
                append(&mut out, &[n << 4], max)?;
            }
            return Ok(out);
        }
        let digit = char::from(byte)
            .to_digit(16)
            .ok_or_else(|| Error::Invalid("invalid ASCIIHex digit".into()))?
            as u8;
        if let Some(n) = high.take() {
            append(&mut out, &[(n << 4) | digit], max)?;
        } else {
            high = Some(digit);
        }
    }
    Err(Error::Invalid("missing ASCIIHex end marker".into()))
}

fn ascii85(input: &[u8], max: usize) -> Result<Vec<u8>> {
    let mut bytes = input.iter().copied().filter(|&b| !space(b));
    if bytes.clone().take(2).eq(*b"<~") {
        bytes.nth(1);
    }
    let mut out = Vec::new();
    let (mut value, mut count) = (0u64, 0);
    while let Some(byte) = bytes.next() {
        match byte {
            b'z' if count == 0 => {
                append(&mut out, &[0; 4], max)?;
                continue;
            }
            b'!'..=b'u' => {
                value = value * 85 + u64::from(byte - b'!');
                count += 1;
                if count < 5 {
                    continue;
                }
            }
            b'~' if bytes.next() == Some(b'>') && count != 1 => {
                if count == 0 {
                    return Ok(out);
                }
                for _ in count..5 {
                    value = value * 85 + 84;
                }
            }
            _ => return Err(Error::Invalid("invalid ASCII85 group or end marker".into())),
        }
        let word =
            u32::try_from(value).map_err(|_| Error::Invalid("ASCII85 group overflow".into()))?;
        append(&mut out, &word.to_be_bytes()[..count - 1], max)?;
        if count < 5 {
            return Ok(out);
        }
        (value, count) = (0, 0);
    }
    Err(Error::Invalid("missing ASCII85 end marker".into()))
}

fn run_length(mut input: &[u8], max: usize) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    while let Some((&control, rest)) = input.split_first() {
        match control {
            0..=127 => {
                let n = usize::from(control) + 1;
                let literal = rest
                    .get(..n)
                    .ok_or_else(|| Error::Invalid("truncated RunLength literal".into()))?;
                append(&mut out, literal, max)?;
                input = &rest[n..];
            }
            128 => return Ok(out),
            _ => {
                let (&byte, tail) = rest
                    .split_first()
                    .ok_or_else(|| Error::Invalid("truncated RunLength repeat".into()))?;
                append(&mut out, &[byte; 128][..257 - usize::from(control)], max)?;
                input = tail;
            }
        }
    }
    Err(Error::Invalid("missing RunLength end marker".into()))
}

fn predicted(
    params: Option<&Dict>,
    max: usize,
    decode: impl FnOnce(usize) -> Result<Vec<u8>>,
) -> Result<Vec<u8>> {
    let predictor = parameter(params, "Predictor", 1)?;
    match predictor {
        1 => return decode(max),
        2 | 10..=15 => {}
        _ => return Err(Error::Invalid(format!("unknown /Predictor {predictor}"))),
    }
    let colors = parameter(params, "Colors", 1)?;
    let columns = parameter(params, "Columns", 1)?;
    let bits = parameter(params, "BitsPerComponent", 8)?;
    if colors == 0 || columns == 0 || !matches!(bits, 1 | 2 | 4 | 8 | 16) {
        return Err(Error::Invalid(
            "invalid predictor dimensions or bit depth".into(),
        ));
    }
    let row_bits = colors
        .checked_mul(columns)
        .and_then(|n| n.checked_mul(bits))
        .ok_or(Error::Limit("predictor row size"))?;
    let row_bytes = row_bits.div_ceil(8);
    if predictor == 2 {
        let mut data = decode(max)?;
        if !data.len().is_multiple_of(row_bytes) {
            return Err(Error::Invalid("incomplete TIFF predictor row".into()));
        }
        for row in data.chunks_exact_mut(row_bytes) {
            tiff_row(row, colors, bits, row_bits);
        }
        Ok(data)
    } else {
        // PNG adds exactly one filter byte per complete row. Remove it in place.
        let mut data = decode(max.saturating_add(max / row_bytes))?;
        png_rows(&mut data, row_bytes, (colors * bits).div_ceil(8))?;
        Ok(data)
    }
}

fn tiff_row(row: &mut [u8], colors: usize, bits: usize, row_bits: usize) {
    match bits {
        8 => {
            for i in colors..row.len() {
                row[i] = row[i].wrapping_add(row[i - colors]);
            }
        }
        16 => {
            for i in (colors * 2..row.len()).step_by(2) {
                let sample = |j: usize| u16::from_be_bytes([row[j], row[j + 1]]);
                let value = sample(i).wrapping_add(sample(i - colors * 2));
                row[i..i + 2].copy_from_slice(&value.to_be_bytes());
            }
        }
        _ => {
            // Packed samples are MSB-first. Do not treat row padding as pixels.
            let mask = u8::MAX >> (8 - bits);
            let stride = colors * bits;
            for bit in (stride..row_bits).step_by(bits) {
                let prev = bit - stride;
                let left = row[prev / 8] >> (8 - bits - prev % 8);
                let shift = 8 - bits - bit % 8;
                let byte = &mut row[bit / 8];
                let value = (*byte >> shift).wrapping_add(left) & mask;
                *byte = (*byte & !(mask << shift)) | (value << shift);
            }
        }
    }
}

fn png_rows(data: &mut Vec<u8>, row_bytes: usize, pixel_bytes: usize) -> Result<()> {
    if !data.len().is_multiple_of(row_bytes + 1) {
        return Err(Error::Invalid("incomplete PNG predictor row".into()));
    }
    let mut write = 0;
    for read in (0..data.len()).step_by(row_bytes + 1) {
        let tag = data[read];
        for x in 0..row_bytes {
            let i = write + x;
            let left = if x >= pixel_bytes {
                data[i - pixel_bytes]
            } else {
                0
            };
            let up = if write > 0 { data[i - row_bytes] } else { 0 };
            let upper_left = if x >= pixel_bytes && write > 0 {
                data[i - row_bytes - pixel_bytes]
            } else {
                0
            };
            let base = match tag {
                0 => 0,
                1 => left,
                2 => up,
                3 => ((u16::from(left) + u16::from(up)) / 2) as u8,
                4 => paeth(left, up, upper_left),
                _ => return Err(Error::Invalid(format!("invalid PNG predictor tag {tag}"))),
            };
            data[i] = data[read + 1 + x].wrapping_add(base);
        }
        write += row_bytes;
    }
    data.truncate(write);
    Ok(())
}

fn paeth(left: u8, up: u8, upper_left: u8) -> u8 {
    let p = i16::from(left) + i16::from(up) - i16::from(upper_left);
    let distance = |v| (p - i16::from(v)).abs();
    let (a, b, c) = (distance(left), distance(up), distance(upper_left));
    if a <= b && a <= c {
        left
    } else if b <= c {
        up
    } else {
        upper_left
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn filtered(name: &str, data: &[u8]) -> Stream {
        let mut dict = Dict::new();
        dict.insert("Filter", Object::name(name));
        Stream::new(dict, data)
    }

    fn predictor(kind: i32, colors: i32, bits: i32, columns: i64) -> Dict {
        let mut params = Dict::new();
        params.insert("Predictor", kind);
        params.insert("Colors", colors);
        params.insert("BitsPerComponent", bits);
        params.insert("Columns", columns);
        params
    }

    #[test]
    fn flate_round_trip_limits_and_truncated_trailer() -> Result<()> {
        let raw = vec![42; 32768];
        let mut dict = Dict::new();
        dict.insert("Filter", Object::name("ASCIIHexDecode"));
        dict.insert("DecodeParms", predictor(12, 1, 8, 5));
        dict.insert("Length", -1);
        dict.insert("DL", -1);
        let stream = Stream::compressed(dict, &raw)?;
        assert!(stream.dict.get("Filter").unwrap().is_name("FlateDecode"));
        assert!(!stream.dict.contains_key("DecodeParms"));
        assert_eq!(
            stream.dict.get("Length"),
            Some(&Object::Int(stream.data.len() as i64))
        );
        assert_eq!(stream.dict.get("DL"), Some(&Object::Int(raw.len() as i64)));
        assert_eq!(stream.decoded_with_limit(raw.len())?, raw);
        assert!(matches!(
            stream.decoded_with_limit(raw.len() - 1),
            Err(Error::Limit(_))
        ));
        let short = Stream::new(stream.dict, &stream.data[..stream.data.len() - 1]);
        assert!(matches!(short.decoded(), Err(Error::Invalid(_))));
        assert!(
            Stream::compressed(Dict::new(), b"")?
                .decoded_with_limit(0)?
                .is_empty()
        );
        Ok(())
    }

    #[test]
    fn ascii_and_run_length_edges() -> Result<()> {
        assert_eq!(
            filtered("ASCIIHexDecode", b"6 \t1\x00a\n>").decoded()?,
            [b'a', 0xa0]
        );
        assert_eq!(
            filtered("ASCII85Decode", b" <~z87cU RDZ~>").decoded()?,
            b"\0\0\0\0Hello"
        );
        assert_eq!(
            filtered("A85", b"87cURD_*#TDfTZ)+T~>").decoded()?,
            b"Hello, world!"
        );
        assert_eq!(
            filtered("RunLengthDecode", b"\x02abc\xfe!\x80").decoded()?,
            b"abc!!!"
        );
        assert_eq!(filtered("RL", &[129, 7, 128]).decoded()?, [7; 128]);
        for stream in [
            filtered("AHx", b"0g>"),
            filtered("A85", b"uuuuu~>"),
            filtered("A85", b"!~>"),
            filtered("A85", b"!z~>"),
            filtered("RL", &[2, 0]),
            filtered("RL", &[129]),
            filtered("LZW", &[128, 64, 160, 32]), // clear, undefined 258, EOD
        ] {
            assert!(matches!(stream.decoded(), Err(Error::Invalid(_))));
        }
        Ok(())
    }

    #[test]
    fn chain_pairs_parameters_and_bounds_intermediate_bytes() -> Result<()> {
        let mut dict = Dict::new();
        dict.insert(
            "Filter",
            vec![Object::name("AHx"), Object::name("LZWDecode")],
        );
        dict.insert(
            "DecodeParms",
            vec![Object::Null, predictor(2, 1, 16, 2).into()],
        );
        // LZW clear, FF FF 00 02, EOD. TIFF adds two to FFFF, wrapping at 16 bits.
        let stream = Stream::new(dict, b"803fdfe0001404>".as_slice());
        assert_eq!(stream.decoded_with_limit(7)?, [255, 255, 0, 1]);
        assert!(matches!(stream.decoded_with_limit(4), Err(Error::Limit(_))));
        Ok(())
    }

    #[test]
    fn lzw_self_reference_and_clear() -> Result<()> {
        // 256 A 258 259 B 258 256 X 257
        let stream = filtered("LZW", &[128, 16, 96, 80, 50, 20, 10, 0, 88, 128, 128]);
        assert_eq!(stream.decoded()?, b"AAAAAABAAX");
        assert!(matches!(stream.decoded_with_limit(5), Err(Error::Limit(_))));
        Ok(())
    }

    #[test]
    fn lzw_code_width_transitions_for_both_early_change_values() -> Result<()> {
        for early in [0, 1] {
            // One clear then 255 zero literals, or two clears then 254 zero
            // literals, put the first 10-bit code on the same byte boundary.
            let mut data = vec![0; (256 * 9 + 512 * 10 + 1024 * 11 + 2048 * 12) / 8];
            data[0] = 0x80;
            data[1] = early << 6;
            // 12-bit Z, clear, then 9-bit A, EOD.
            data.extend([0x05, 0xa1, 0x00, 0x20, 0xc0, 0x40]);
            let mut stream = filtered("LZWDecode", &data);
            if early == 0 {
                let mut params = Dict::new();
                params.insert("EarlyChange", 0);
                stream.dict.insert("DecodeParms", params);
            }
            let mut expected = vec![0; 255 - usize::from(early) + 512 + 1024 + 2048];
            expected.extend(b"ZA");
            assert_eq!(stream.decoded()?, expected);
        }
        Ok(())
    }

    #[test]
    fn tiff_packed_samples_wrap_per_channel_and_preserve_padding() -> Result<()> {
        for (colors, bits, columns, encoded, expected) in [
            (1, 1, 5, vec![0xdd, 0x58], vec![0x95, 0x68]),
            (3, 2, 3, vec![0x6f, 0x76, 0xc0], vec![0x6c, 0xe5, 0x40]),
            (1, 4, 3, vec![0xfa, 0xc0], vec![0xf9, 0x50]),
            (2, 8, 2, vec![254, 10, 3, 252], vec![254, 10, 1, 6]),
        ] {
            let mut stream = Stream::compressed(Dict::new(), &encoded)?;
            stream
                .dict
                .insert("DecodeParms", predictor(2, colors, bits, columns));
            assert_eq!(stream.decoded()?, expected);
        }
        Ok(())
    }

    #[test]
    fn png_all_row_tags_and_pixel_strides() -> Result<()> {
        let rows = [0, 10, 20, 1, 30, 5, 2, 5, 15, 3, 3, 5, 4, 236, 1];
        let mut stream = Stream::compressed(Dict::new(), &rows)?;
        stream.dict.insert("DecodeParms", predictor(15, 1, 1, 16));
        assert_eq!(
            stream.decoded_with_limit(10)?,
            [10, 20, 30, 35, 35, 50, 20, 40, 0, 21]
        );
        assert!(matches!(stream.decoded_with_limit(9), Err(Error::Limit(_))));

        let mut rgb = Stream::compressed(Dict::new(), &[1, 1, 2, 3, 2, 4, 6])?;
        rgb.dict.insert("DecodeParms", predictor(11, 3, 8, 2));
        assert_eq!(rgb.decoded()?, [1, 2, 3, 3, 6, 9]);
        Ok(())
    }

    #[test]
    fn reject_bad_predictor_parameters_and_rows() -> Result<()> {
        let mut stream = Stream::compressed(Dict::new(), &[5, 0])?;
        for params in [
            predictor(2, 1, 8, 0),
            predictor(2, 1, 8, 3),
            predictor(12, 1, 8, 1),
            predictor(12, 1, 8, 2),
            predictor(12, 3, 16, i64::MAX),
        ] {
            stream.dict.insert("DecodeParms", params);
            assert!(stream.decoded().is_err());
        }
        Ok(())
    }

    #[test]
    fn raw_and_expanding_filters_respect_limits_and_opaque_data_survives() {
        for stream in [
            Stream::new(Dict::new(), b"abcd".as_slice()),
            filtered("AHx", b"00010203>"),
            filtered("A85", b"z~>"),
            filtered("RL", &[129, 0, 128]),
        ] {
            assert!(matches!(stream.decoded_with_limit(3), Err(Error::Limit(_))));
        }
        let opaque = filtered("DCTDecode", b"\xff\xd8");
        assert!(matches!(opaque.decoded(), Err(Error::Unsupported(s)) if s.contains("/DCTDecode")));
        assert_eq!(opaque.data.as_ref(), b"\xff\xd8");
    }
}
