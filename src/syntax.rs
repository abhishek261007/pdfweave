use crate::{Dict, Error, ObjId, Object, Result, Stream};
use std::str::FromStr;

const MAX_DEPTH: usize = 128;
const MAX_VALUES: usize = 1_000_000;
const MAX_STRING_BYTES: usize = 64 * 1024 * 1024;
const MAX_STREAM_BYTES: usize = 256 * 1024 * 1024;
const MAX_NUMBER_BYTES: usize = 512;

fn parse_error(offset: usize, message: &str) -> Error {
    Error::Parse {
        offset,
        message: message.into(),
    }
}

fn whitespace(b: u8) -> bool {
    matches!(b, 0 | b'\t' | b'\n' | 12 | b'\r' | b' ')
}

fn regular(b: u8) -> bool {
    !whitespace(b) && !b"()<>[]{}/%".contains(&b)
}

fn number<T: FromStr>(token: &[u8], offset: usize) -> Result<T> {
    if token.len() > MAX_NUMBER_BYTES {
        return Err(Error::Limit("number length"));
    }
    // Rust also accepts exponents and special floating-point values; PDF doesn't.
    if !token
        .iter()
        .all(|b| matches!(b, b'0'..=b'9' | b'+' | b'-' | b'.'))
    {
        return Err(parse_error(offset, "invalid number"));
    }
    std::str::from_utf8(token)
        .ok()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| parse_error(offset, "invalid or out-of-range number"))
}

// Shared by all descendants of one direct object, including dictionary keys.
struct Budget {
    values: usize,
    bytes: usize,
}

impl Budget {
    fn push(&mut self, out: &mut Vec<u8>, byte: u8) -> Result<()> {
        if self.bytes == 0 {
            return Err(Error::Limit("string and name bytes per object"));
        }
        self.bytes -= 1;
        out.push(byte);
        Ok(())
    }
}

pub(crate) struct Parser<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    pub(crate) fn new(data: &'a [u8], offset: usize) -> Self {
        Self { data, pos: offset }
    }

    pub(crate) fn position(&self) -> usize {
        self.pos
    }

    fn peek(&self) -> Option<u8> {
        self.data.get(self.pos).copied()
    }

    fn byte(&mut self) -> Result<u8> {
        let b = self
            .peek()
            .ok_or_else(|| parse_error(self.pos, "unexpected end of input"))?;
        self.pos += 1;
        Ok(b)
    }

    fn take(&mut self, b: u8) -> bool {
        if self.peek() != Some(b) {
            return false;
        }
        self.pos += 1;
        true
    }

    fn eol(&mut self) -> bool {
        if self.take(b'\r') {
            self.take(b'\n');
            true
        } else {
            self.take(b'\n')
        }
    }

    pub(crate) fn skip_ws(&mut self) {
        loop {
            while self.peek().is_some_and(whitespace) {
                self.pos += 1;
            }
            if !self.take(b'%') {
                break;
            }
            while self.peek().is_some_and(|b| !matches!(b, b'\r' | b'\n')) {
                self.pos += 1;
            }
        }
    }

    pub(crate) fn token(&mut self) -> Result<&'a [u8]> {
        self.skip_ws();
        let start = self.pos;
        let first = self.byte()?;
        if regular(first) {
            while self.peek().is_some_and(regular) {
                self.pos += 1;
            }
        } else if matches!(first, b'<' | b'>') {
            self.take(first);
        }
        Ok(&self.data[start..self.pos])
    }

    // Exact match at the cursor, without skipping possible stream bytes.
    fn keyword(&mut self, word: &[u8]) -> bool {
        let Some(rest) = self.data[self.pos..].strip_prefix(word) else {
            return false;
        };
        if rest.first().is_some_and(|&b| regular(b)) {
            return false;
        }
        self.pos += word.len();
        true
    }

    pub(crate) fn object(&mut self) -> Result<Object> {
        self.value(
            0,
            &mut Budget {
                values: MAX_VALUES,
                bytes: MAX_STRING_BYTES,
            },
        )
    }

    fn value(&mut self, depth: usize, budget: &mut Budget) -> Result<Object> {
        if budget.values == 0 {
            return Err(Error::Limit("values per object"));
        }
        budget.values -= 1;
        let token = self.token()?;
        let start = self.pos - token.len();
        match token {
            b"null" => Ok(Object::Null),
            b"true" => Ok(Object::Bool(true)),
            b"false" => Ok(Object::Bool(false)),
            b"/" => self.name(budget).map(Object::Name),
            b"(" => self.literal(budget).map(Object::String),
            b"<" => self.hex_string(budget).map(Object::String),
            b"[" | b"<<" if depth >= MAX_DEPTH => Err(Error::Limit("object nesting")),
            b"[" => {
                let mut items = Vec::new();
                loop {
                    self.skip_ws();
                    if self.take(b']') {
                        return Ok(Object::Array(items));
                    }
                    items.push(self.value(depth + 1, budget)?);
                }
            }
            b"<<" => {
                let mut dict = Dict::new();
                loop {
                    let key = self.token()?;
                    if key == b">>" {
                        return Ok(Object::Dict(dict));
                    }
                    if key != b"/" {
                        return Err(parse_error(
                            self.pos - key.len(),
                            "expected dictionary key or >>",
                        ));
                    }
                    let key = self.name(budget)?;
                    dict.insert(key, self.value(depth + 1, budget)?);
                }
            }
            [b'0'..=b'9' | b'+' | b'-' | b'.', ..] => self.numeric_object(token, start),
            _ => Err(parse_error(start, "expected PDF object")),
        }
    }

    fn numeric_object(&mut self, token: &[u8], start: usize) -> Result<Object> {
        if token.contains(&b'.') {
            let real: f64 = number(token, start)?;
            if !real.is_finite() {
                return Err(parse_error(start, "real number out of range"));
            }
            return Ok(Object::Real(real));
        }
        let n: i64 = number(token, start)?;
        // Commit the lookahead only after a standalone R, never for e.g. RG.
        let mut look = Self::new(self.data, self.pos);
        look.skip_ws();
        if matches!(look.peek(), Some(b'0'..=b'9' | b'+' | b'-')) {
            let gen_start = look.pos;
            let generation = look.token()?;
            look.skip_ws();
            if look.keyword(b"R") {
                let id =
                    u32::try_from(n).map_err(|_| parse_error(start, "invalid object number"))?;
                let generation = number(generation, gen_start)?;
                self.pos = look.pos;
                return Ok(Object::Ref(ObjId(id, generation)));
            }
        }
        Ok(Object::Int(n))
    }

    fn hex_digit(&mut self) -> Result<u8> {
        match self.byte()? {
            b @ b'0'..=b'9' => Ok(b - b'0'),
            b @ b'a'..=b'f' => Ok(b - b'a' + 10),
            b @ b'A'..=b'F' => Ok(b - b'A' + 10),
            _ => Err(parse_error(self.pos - 1, "invalid hexadecimal digit")),
        }
    }

    fn name(&mut self, budget: &mut Budget) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        while let Some(b) = self.peek().filter(|&b| regular(b)) {
            self.pos += 1;
            let byte = if b == b'#' {
                self.hex_digit()? << 4 | self.hex_digit()?
            } else {
                b
            };
            budget.push(&mut out, byte)?;
        }
        Ok(out)
    }

    fn hex_string(&mut self, budget: &mut Budget) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        let mut high = None;
        loop {
            while self.peek().is_some_and(whitespace) {
                self.pos += 1;
            }
            if self.take(b'>') {
                if let Some(h) = high {
                    budget.push(&mut out, h)?;
                }
                return Ok(out);
            }
            let digit = self.hex_digit()?;
            if let Some(h) = high.take() {
                budget.push(&mut out, h | digit)?;
            } else {
                high = Some(digit << 4);
            }
        }
    }

    fn literal(&mut self, budget: &mut Budget) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        let mut depth = 1;
        loop {
            let byte = match self.byte()? {
                b'(' => {
                    depth += 1;
                    b'('
                }
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        return Ok(out);
                    }
                    b')'
                }
                b'\r' => {
                    self.take(b'\n');
                    b'\n'
                }
                b'\\' => {
                    if self.eol() {
                        continue;
                    }
                    match self.byte()? {
                        b'n' => b'\n',
                        b'r' => b'\r',
                        b't' => b'\t',
                        b'b' => 8,
                        b'f' => 12,
                        b @ b'0'..=b'7' => {
                            let mut n = b - b'0';
                            for _ in 0..2 {
                                let Some(d @ b'0'..=b'7') = self.peek() else {
                                    break;
                                };
                                self.pos += 1;
                                n = (n << 3) | (d - b'0');
                            }
                            n
                        }
                        b => b,
                    }
                }
                b => b,
            };
            budget.push(&mut out, byte)?;
        }
    }

    pub(crate) fn indirect(
        &mut self,
        mut length: impl FnMut(ObjId) -> Result<usize>,
    ) -> Result<(ObjId, Object)> {
        let token = self.token()?;
        let start = self.pos - token.len();
        let object_number = number(token, start)?;
        if object_number == 0 {
            return Err(parse_error(start, "object number zero is reserved"));
        }
        let generation = self.token()?;
        let id = ObjId(
            object_number,
            number(generation, self.pos - generation.len())?,
        );
        self.skip_ws();
        if !self.keyword(b"obj") {
            return Err(parse_error(self.pos, "expected obj"));
        }
        let value = self.object()?;
        self.skip_ws();
        if self.keyword(b"endobj") {
            return Ok((id, value));
        }
        let Object::Dict(dict) = value else {
            return Err(parse_error(self.pos, "expected endobj"));
        };
        if !self.keyword(b"stream") || !self.eol() {
            return Err(parse_error(
                self.pos,
                "expected endobj or stream followed by EOL",
            ));
        }
        let size = match dict.get("Length") {
            Some(Object::Int(n)) => {
                usize::try_from(*n).map_err(|_| parse_error(self.pos, "invalid stream length"))?
            }
            Some(Object::Ref(id)) => length(*id)?,
            _ => return Err(parse_error(self.pos, "missing or invalid stream length")),
        };
        if size > MAX_STREAM_BYTES {
            return Err(Error::Limit("encoded stream length"));
        }
        // Slice by length, never by searching the binary payload for endstream.
        let data = self.data[self.pos..]
            .get(..size)
            .ok_or_else(|| parse_error(self.pos, "truncated stream"))?;
        self.pos += size;
        self.eol();
        if !self.keyword(b"endstream") {
            return Err(parse_error(
                self.pos,
                "expected endstream at declared length",
            ));
        }
        self.skip_ws();
        if !self.keyword(b"endobj") {
            return Err(parse_error(self.pos, "expected endobj"));
        }
        Ok((id, Object::Stream(Stream::new(dict, data))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_objects_preserve_binary_names_and_hex_strings() {
        let data = b"\0\x0c% comment\xff\r<</A#20B[/#FF#00#23#2f / <0a 0\0F f> <>]\
                     /N[null true false +17 -4 .25 -.5 2.]/D<</K/V>>>>stream";
        let mut p = Parser::new(data, 0);
        let Object::Dict(d) = p.object().unwrap() else {
            panic!()
        };
        assert_eq!(
            d.get("A B").unwrap().as_array().unwrap(),
            &[
                Object::name(b"\xff\0#/"),
                Object::name(b""),
                Object::string(b"\x0a\x0f\xf0"),
                Object::string(b""),
            ]
        );
        assert_eq!(
            d.get("N").unwrap().as_array().unwrap(),
            &[
                Object::Null,
                Object::Bool(true),
                Object::Bool(false),
                Object::Int(17),
                Object::Int(-4),
                Object::Real(0.25),
                Object::Real(-0.5),
                Object::Real(2.0),
            ]
        );
        assert_eq!(
            d.get("D").unwrap().as_dict().unwrap().get("K"),
            Some(&Object::name("V"))
        );
        assert_eq!(p.token().unwrap(), b"stream");
    }

    #[test]
    fn literal_nesting_escapes_and_line_endings() {
        let mut p = Parser::new(
            b"(a(b(c)\\)d)\\(\\\\\\q\\n\\r\\t\\b\\f\\1012\\18\\77\\777\\000%\
              \r\nx\ry\nz\\\r\nX\\\rY\\\nZ\xff)[]",
            0,
        );
        assert_eq!(
            p.object().unwrap(),
            Object::string(b"a(b(c))d)(\\q\n\r\t\x08\x0cA2\x018?\xff\0%\nx\ny\nzXYZ\xff")
        );
        assert_eq!(p.token().unwrap(), b"[");
        assert_eq!(p.token().unwrap(), b"]");
    }

    #[test]
    fn reference_lookahead_commits_only_for_a_complete_reference() {
        let mut p = Parser::new(b"1%foo\n2 RG 3 4%bar\r\n5 R/Next%tail", 0);
        assert_eq!(p.object().unwrap(), Object::Int(1));
        assert_eq!(p.position(), 1);
        assert_eq!(p.object().unwrap(), Object::Int(2));
        assert_eq!(p.token().unwrap(), b"RG");
        assert_eq!(p.object().unwrap(), Object::Int(3));
        assert_eq!(p.object().unwrap(), Object::Ref(ObjId(4, 5)));
        assert_eq!(p.object().unwrap(), Object::name("Next"));
        p.skip_ws();
        assert_eq!(p.position(), p.data.len());
        assert!(p.token().is_err());
    }

    #[test]
    fn indirect_stream_uses_exact_bytes_and_stops_at_endobj() {
        let data = b"junk3 2 obj<</Length 15>>stream\r\n \0%\r\nendstream\xff\r\nendstream\
                     %ignored\nendobj 4 0 obj -3 endobj";
        let mut p = Parser::new(data, 4);
        let (id, object) = p.indirect(|_| panic!()).unwrap();
        assert_eq!(id, ObjId(3, 2));
        let stream = object.as_stream().unwrap();
        assert_eq!(&*stream.data, b" \0%\r\nendstream\xff");
        assert_eq!(stream.dict.get("Length"), Some(&Object::Int(15)));
        assert_eq!(
            p.indirect(|_| panic!()).unwrap(),
            (ObjId(4, 0), Object::Int(-3))
        );
        assert_eq!(p.position(), data.len());
    }

    #[test]
    fn referenced_length_is_resolved_once_and_errors_propagate() {
        let data = b"2 0 obj<</Length 9 4 R>>stream\n%a\nendstream\nendobj";
        let mut calls = Vec::new();
        let (_, object) = Parser::new(data, 0)
            .indirect(|id| {
                calls.push(id);
                Ok(3)
            })
            .unwrap();
        assert_eq!(calls, [ObjId(9, 4)]);
        assert_eq!(&*object.as_stream().unwrap().data, b"%a\n");
        assert!(matches!(
            Parser::new(data, 0).indirect(|id| Err(Error::Missing(id))),
            Err(Error::Missing(ObjId(9, 4)))
        ));
        assert!(matches!(
            Parser::new(data, 0).indirect(|_| Ok(usize::MAX)),
            Err(Error::Limit(_))
        ));
    }

    #[test]
    fn malformed_input_and_nesting_are_bounded() {
        for input in [
            ".",
            "1e6",
            "1.0e2",
            "--1",
            "9223372036854775808",
            "1 65536 R",
            "4294967296 0 R",
            "(abc\\",
            "(a(b)",
            "/Bad#f",
            "<ff",
            "<0z>",
            "[1",
            "<<1 2>>",
        ] {
            assert!(
                Parser::new(input.as_bytes(), 0).object().is_err(),
                "{input}"
            );
        }
        assert!(Parser::new(b"", usize::MAX).object().is_err());
        let mut nested = vec![b'['; MAX_DEPTH];
        nested.extend_from_slice(b"null");
        nested.extend([b']'; MAX_DEPTH]);
        assert!(Parser::new(&nested, 0).object().is_ok());
        nested.insert(0, b'[');
        nested.push(b']');
        assert!(matches!(
            Parser::new(&nested, 0).object(),
            Err(Error::Limit(_))
        ));
    }

    #[test]
    fn malformed_indirect_objects_and_incorrect_stream_boundaries_fail() {
        for input in [
            "0 0 obj null endobj",
            "2 65536 obj null endobj",
            "2 0 object null endobj",
            "2 0 obj null endobject",
            "1 0 obj true stream\nendstream endobj",
            "1 0 obj <<>>stream\nendstream endobj",
            "1 0 obj <</Length -1>>stream\nendstream endobj",
            "1 0 obj <</Length 0>>stream endstream endobj",
            "1 0 obj <</Length 1>>stream\nab\nendstream endobj",
            "1 0 obj <</Length 0>>stream\n%binary\nendstream endobj",
            "1 0 obj <</Length 100>>stream\nshort",
            "1 0 obj <</Length 0>>stream\nendstreamX endobj",
            "1 0 obj <</Length 0>>stream\nendstream",
        ] {
            assert!(
                Parser::new(input.as_bytes(), 0)
                    .indirect(|_| panic!())
                    .is_err(),
                "{input}"
            );
        }
    }
}
