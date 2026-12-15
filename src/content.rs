use crate::{Dict, Document, Error, Object, Result, syntax::Parser, writer};

/// One PDF graphics/content instruction. For `BI`, `inline_image` holds the
/// complete original instruction, including the binary data and `EI` marker.
#[derive(Clone, Debug, PartialEq)]
pub struct Operation {
    pub operator: String,
    pub operands: Vec<Object>,
    pub inline_image: Option<Vec<u8>>,
}

impl Operation {
    pub fn new(operator: impl Into<String>, operands: Vec<Object>) -> Self {
        Self {
            operator: operator.into(),
            operands,
            inline_image: None,
        }
    }
}

fn whitespace(b: u8) -> bool {
    matches!(b, 0 | 9 | 10 | 12 | 13 | 32)
}

fn boundary(b: u8) -> bool {
    whitespace(b) || b"()<>[]{}/%".contains(&b)
}

fn valid_op(bytes: &[u8]) -> bool {
    !bytes.is_empty()
        && bytes.iter().all(|&b| b.is_ascii_graphic() && !boundary(b))
        && !matches!(bytes, b"true" | b"false" | b"null")
        && !matches!(bytes[0], b'+' | b'-' | b'.' | b'0'..=b'9')
}

fn starts_value(data: &[u8]) -> bool {
    if matches!(
        data.first(),
        Some(b'/' | b'[' | b'<' | b'(' | b'+' | b'-' | b'.' | b'0'..=b'9')
    ) {
        return true;
    }
    [b"true".as_slice(), b"false", b"null"]
        .iter()
        .any(|keyword| {
            data.starts_with(keyword) && data.get(keyword.len()).is_none_or(|&b| boundary(b))
        })
}

fn image_length(dict: &Dict) -> Option<usize> {
    let get = |short: &str, long: &str| dict.get(short).or_else(|| dict.get(long));
    let number = |short, long| usize::try_from(get(short, long)?.as_i64()?).ok();
    if let Some(length) = number("L", "Length") {
        return Some(length);
    }
    if get("F", "Filter").is_some() {
        return None;
    }
    let (channels, bits) = if matches!(get("IM", "ImageMask"), Some(Object::Bool(true))) {
        (1, 1)
    } else {
        let channels = match get("CS", "ColorSpace")?.as_name()? {
            b"G" | b"DeviceGray" | b"I" | b"Indexed" => 1,
            b"RGB" | b"DeviceRGB" => 3,
            b"CMYK" | b"DeviceCMYK" => 4,
            _ => return None,
        };
        (channels, number("BPC", "BitsPerComponent")?)
    };
    let row = number("W", "Width")?
        .checked_mul(channels)?
        .checked_mul(bits)?
        .div_ceil(8);
    row.checked_mul(number("H", "Height")?)
}

fn inline_end(raw: &[u8], p: &mut Parser<'_>) -> Result<usize> {
    let mut d = Dict::new();
    loop {
        p.skip_ws();
        if raw.get(p.position()) != Some(&b'/') {
            if p.token()? != b"ID" {
                return Err(Error::Invalid("inline image without ID".into()));
            }
            break;
        }
        let key = p.object()?;
        d.insert(
            key.as_name()
                .ok_or_else(|| Error::Invalid("invalid image key".into()))?,
            p.object()?,
        );
    }
    let pos = p.position();
    if !raw.get(pos).is_some_and(|&b| whitespace(b)) {
        return Err(Error::Invalid(
            "missing delimiter after inline image ID".into(),
        ));
    }
    let start = pos
        + if raw[pos..].starts_with(b"\r\n") {
            2
        } else {
            1
        };
    let mut search = start;
    if let Some(length) = image_length(&d) {
        search = start
            .checked_add(length)
            .filter(|&end| end <= raw.len())
            .ok_or_else(|| Error::Invalid("truncated inline image".into()))?;
    } else if let Some(filter) = d
        .get("F")
        .or_else(|| d.get("Filter"))
        .and_then(Object::as_name)
    {
        let marker: &[u8] = match filter {
            b"DCT" | b"DCTDecode" => b"\xff\xd9",
            b"A85" | b"ASCII85Decode" => b"~>",
            b"AHx" | b"ASCIIHexDecode" => b">",
            _ => b"",
        };
        if !marker.is_empty()
            && let Some(i) = raw[start..].windows(marker.len()).position(|w| w == marker)
        {
            search += i + marker.len();
        }
    }
    // Compressed inline images may not have a length. Require a separated EI
    // followed by plausible PDF syntax rather than scanning the payload as text.
    for i in search..raw.len().saturating_sub(1) {
        if raw[i..].starts_with(b"EI")
            && whitespace(raw[i - 1])
            && raw.get(i + 2).is_none_or(|&b| boundary(b))
        {
            let rest = &raw[i + 2..];
            if rest
                .iter()
                .find(|&&b| !whitespace(b))
                .is_none_or(u8::is_ascii_graphic)
            {
                return Ok(i + 2);
            }
        }
    }
    Err(Error::Invalid("unterminated inline image".into()))
}

/// Parse page instructions without decoding glyph strings or rasterizing anything.
pub fn parse_content(raw: &[u8]) -> Result<Vec<Operation>> {
    let mut p = Parser::new(raw, 0);
    let mut ops = Vec::new();
    let mut operands = Vec::new();
    loop {
        p.skip_ws();
        let at = p.position();
        if at == raw.len() {
            break;
        }
        if ops.len() >= 2_000_000 || operands.len() >= 1_000_000 {
            return Err(Error::Limit("content instructions or operands"));
        }
        if starts_value(&raw[at..]) {
            operands.push(p.object()?);
            continue;
        }
        let keyword = p.token()?;
        if !valid_op(keyword) {
            return Err(Error::Parse {
                offset: at,
                message: "invalid content operator".into(),
            });
        }
        let op = std::str::from_utf8(keyword)
            .map_err(|_| Error::Invalid("non-ASCII operator".into()))?;
        let mut operation = Operation::new(op, std::mem::take(&mut operands));
        if op == "BI" {
            let end = inline_end(raw, &mut p)?;
            operation.inline_image = Some(raw[at..end].to_vec());
            p = Parser::new(raw, end);
        }
        ops.push(operation);
    }
    if !operands.is_empty() {
        return Err(Error::Invalid(
            "content ends with operands but no operator".into(),
        ));
    }
    Ok(ops)
}

pub fn encode_content(ops: &[Operation]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    for op in ops {
        for operand in &op.operands {
            writer::append(&mut out, operand, 1)?;
            out.push(b' ');
        }
        match (&*op.operator, &op.inline_image) {
            ("BI", Some(image)) if image.starts_with(b"BI") && image.ends_with(b"EI") => {
                out.extend_from_slice(image);
            }
            ("BI", _) | (_, Some(_)) => return Err(Error::Invalid("invalid inline image".into())),
            (name, _) if valid_op(name.as_bytes()) => out.extend_from_slice(name.as_bytes()),
            _ => return Err(Error::Invalid("invalid content operator".into())),
        }
        out.push(b'\n');
    }
    Ok(out)
}

impl Document {
    pub fn operations(&self, page: usize) -> Result<Vec<Operation>> {
        parse_content(&self.page_content(page)?)
    }

    pub fn set_operations(&mut self, page: usize, ops: &[Operation]) -> Result<()> {
        self.set_page_content(page, &encode_content(ops)?)
    }
}

impl Object {
    /// Read one direct object. For indirect objects and streams, load the document.
    pub fn parse(data: &[u8]) -> Result<Self> {
        let mut p = Parser::new(data, 0);
        let value = p.object()?;
        p.skip_ws();
        if p.position() != data.len() {
            return Err(Error::Parse {
                offset: p.position(),
                message: "trailing object data".into(),
            });
        }
        Ok(value)
    }

    pub fn to_pdf_bytes(&self) -> Result<Vec<u8>> {
        writer::serialize(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_pixels_can_contain_an_ei_marker() -> Result<()> {
        let bytes = b"q BI /W 5 /H 1 /CS /G /BPC 8 ID  EI Q EI Q";
        let ops = parse_content(bytes)?;
        assert_eq!(ops.len(), 3);
        assert_eq!(parse_content(&encode_content(&ops)?)?, ops);
        Ok(())
    }

    #[test]
    fn handles_dense_syntax_and_unknown_operators() -> Result<()> {
        let ops = parse_content(b"BT/F1 12 Tf[(a\\)) -4<62>]TJ ET %ok\nBX <</K true>> TEST EX")?;
        assert_eq!(ops[2].operator, "TJ");
        assert_eq!(ops[5].operator, "TEST");
        assert_eq!(parse_content(&encode_content(&ops)?)?, ops);
        Ok(())
    }
}
