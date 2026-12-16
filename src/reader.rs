//! Read the revision chain first. Only the resulting live objects may participate
//! in resolving indirect stream lengths or expanding object streams.

use crate::{Dict, Error, ObjId, Object, Result, Stream, syntax::Parser};
use std::collections::{BTreeMap, BTreeSet};

const MAX_REVISIONS: usize = 1024;
const MAX_ENTRIES: usize = 2_000_000;
const MAX_DEPTH: usize = 32;
const MAX_STREAM: usize = 64 << 20;
const MAX_DECODED: usize = 256 << 20;

#[derive(Debug)]
pub(crate) struct Parsed {
    pub(crate) version: String,
    pub(crate) objects: BTreeMap<ObjId, Object>,
    pub(crate) trailer: Dict,
    pub(crate) startxref: usize,
}

#[derive(Clone, Copy)]
enum Entry {
    Free,
    Direct { offset: usize, generation: u16 },
    Compressed { stream: u32, index: usize },
}

impl Entry {
    fn id(self, number: u32) -> Option<ObjId> {
        match self {
            Self::Free => None,
            Self::Direct { generation, .. } => Some(ObjId(number, generation)),
            Self::Compressed { .. } => Some(ObjId(number, 0)),
        }
    }
}

// Indexed by object number, not (number, generation): reusing a number
// invalidates every older generation, just as a free entry does.
type Xref = BTreeMap<u32, Entry>;

struct Budget {
    entries: usize,
    decoded: usize,
}

impl Budget {
    fn subsection(&mut self, start: usize, count: usize) -> Result<std::ops::Range<u32>> {
        self.entries = self
            .entries
            .checked_sub(count)
            .ok_or(Error::Limit("xref entries"))?;
        let end = start
            .checked_add(count)
            .filter(|&v| v <= i32::MAX as usize)
            .ok_or(Error::Limit("object number"))?;
        Ok(start as u32..end as u32)
    }

    fn decode(&mut self, stream: &Stream) -> Result<Vec<u8>> {
        let bytes = stream.decoded_with_limit(self.decoded.min(MAX_STREAM))?;
        self.decoded = self
            .decoded
            .checked_sub(bytes.len())
            .ok_or(Error::Limit("decoded xref and object streams"))?;
        Ok(bytes)
    }
}

pub(crate) fn read(data: &[u8]) -> Result<Parsed> {
    let version = header(data)?;
    let (startxref, data) = startxref(data)?;
    let mut budget = Budget {
        entries: MAX_ENTRIES,
        decoded: MAX_DECODED,
    };
    let mut seen = BTreeSet::new();
    let mut xref = Xref::new();
    let mut trailer = Dict::new();
    let mut next = Some(startxref);
    while let Some(at) = next {
        // A linearized file's /Prev can point forward. Test for cycles instead
        // of requiring offsets to decrease.
        if !seen.insert(at) {
            return Err(Error::Invalid("cycle in xref /Prev chain".into()));
        }
        if seen.len() > MAX_REVISIONS {
            return Err(Error::Limit("xref revisions"));
        }
        let mut section = Xref::new();
        let dict = if data.get(at..).is_some_and(|s| s.starts_with(b"xref")) {
            table(data, at, &mut section, &mut budget)?
        } else {
            xref_stream(data, at, &mut section, &mut budget)?
        };
        next = offset(&dict, "Prev")?;
        if seen.len() == 1 {
            trailer = dict;
            xref = section;
        } else {
            inherit(&mut trailer, dict);
            for (number, entry) in section {
                xref.entry(number).or_insert(entry);
            }
        }
    }

    let mut offsets: Vec<_> = seen.into_iter().collect();
    for entry in xref.values() {
        if let Entry::Direct { offset, .. } = entry {
            if *offset >= data.len() {
                return Err(Error::Parse {
                    offset: *offset,
                    message: "xref object offset out of bounds".into(),
                });
            }
            offsets.push(*offset);
        }
    }
    offsets.sort_unstable();
    let mut loader = Loader {
        data,
        xref: &xref,
        offsets,
        budget,
        loading: Vec::new(),
        objects: BTreeMap::new(),
    };
    for (&number, &entry) in &xref {
        if let Some(id) = entry.id(number) {
            loader.load(id)?;
        }
    }
    Ok(Parsed {
        version,
        objects: loader.objects,
        trailer,
        startxref,
    })
}

fn header(data: &[u8]) -> Result<String> {
    let header = data
        .windows(9)
        .take(1024)
        .find(|w| w.starts_with(b"%PDF-"))
        .ok_or_else(|| Error::Invalid("missing PDF header".into()))?;
    if !header[5].is_ascii_digit()
        || header[6] != b'.'
        || !header[7].is_ascii_digit()
        || !matches!(header[8], b'\r' | b'\n' | b' ' | b'\t')
    {
        return Err(Error::Invalid("invalid PDF version".into()));
    }
    Ok(format!("{}.{}", header[5] as char, header[7] as char))
}

// Cut off the final pointer and EOF marker so no object or /Prev target can
// overlap them. File offsets still refer to the original start of the file.
fn startxref(data: &[u8]) -> Result<(usize, &[u8])> {
    let tail = data.len().saturating_sub(1024);
    let eof = data[tail..]
        .windows(5)
        .rposition(|w| w == b"%%EOF")
        .ok_or_else(|| Error::Invalid("missing final %%EOF".into()))?
        + tail;
    let tail = eof.saturating_sub(1024);
    let at = data[tail..eof]
        .windows(9)
        .rposition(|w| w == b"startxref")
        .ok_or_else(|| Error::Invalid("missing startxref".into()))?
        + tail;
    let mut p = Parser::new(&data[..eof], at);
    if at == 0 || data[at - 1].is_ascii_alphanumeric() || p.token()? != b"startxref" {
        return Err(Error::Invalid("invalid startxref keyword".into()));
    }
    let pos = decimal(p.token()?)?;
    p.skip_ws();
    if p.position() != eof || pos >= at {
        return Err(Error::Invalid("invalid startxref offset".into()));
    }
    Ok((pos, &data[..at]))
}

fn decimal(token: &[u8]) -> Result<usize> {
    std::str::from_utf8(token)
        .ok()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| Error::Invalid("expected unsigned decimal integer".into()))
}

fn integer(value: Option<&Object>, key: &str) -> Result<usize> {
    value
        .and_then(Object::as_i64)
        .and_then(|n| usize::try_from(n).ok())
        .ok_or_else(|| Error::Invalid(format!("missing or invalid /{key} integer")))
}

fn offset(dict: &Dict, key: &str) -> Result<Option<usize>> {
    match dict.get(key) {
        None | Some(Object::Null) => Ok(None),
        value => integer(value, key).map(Some),
    }
}

fn trailer_size(dict: &Dict) -> Result<usize> {
    if !matches!(dict.get("Encrypt"), None | Some(Object::Null)) {
        return Err(Error::Unsupported("encrypted PDF".into()));
    }
    let size = integer(dict.get("Size"), "Size")?;
    if size == 0 || size > i32::MAX as usize {
        return Err(Error::Invalid("xref /Size out of range".into()));
    }
    Ok(size)
}

fn inherit(newer: &mut Dict, mut older: Dict) {
    for key in ["Root", "Info", "ID"] {
        if !newer.contains_key(key)
            && let Some(value) = older.remove(key)
        {
            newer.insert(key, value);
        }
    }
}

fn generation(n: usize) -> Result<u16> {
    u16::try_from(n).map_err(|_| Error::Invalid("xref generation out of range".into()))
}

fn table(data: &[u8], at: usize, entries: &mut Xref, budget: &mut Budget) -> Result<Dict> {
    let mut p = Parser::new(data, at);
    if p.token()? != b"xref" {
        return Err(Error::Invalid("invalid xref keyword".into()));
    }
    loop {
        let first = p.token()?;
        if first == b"trailer" {
            break;
        }
        let range = budget.subsection(decimal(first)?, decimal(p.token()?)?)?;
        for number in range {
            let offset = decimal(p.token()?)?;
            let generation = generation(decimal(p.token()?)?)?;
            let entry = match p.token()? {
                b"n" if number != 0 => Entry::Direct { offset, generation },
                b"f" => Entry::Free,
                _ => return Err(Error::Invalid("invalid xref table entry".into())),
            };
            if entries.insert(number, entry).is_some() {
                return Err(Error::Invalid("overlapping xref subsections".into()));
            }
        }
    }
    let Object::Dict(mut dict) = p.object()? else {
        return Err(Error::Invalid("expected trailer dictionary".into()));
    };
    let size = trailer_size(&dict)?;
    if entries
        .last_key_value()
        .is_some_and(|(&n, _)| n as usize >= size)
    {
        return Err(Error::Invalid("xref table exceeds /Size".into()));
    }
    if let Some(at) = offset(&dict, "XRefStm")? {
        // A hybrid's stream replaces table placeholders in this revision only.
        // The table's /Prev, not the supplement's, links to the older revision.
        let supplement = xref_stream(data, at, entries, budget)?;
        inherit(&mut dict, supplement);
    }
    Ok(dict)
}

fn object_at(data: &[u8], at: usize) -> Result<Parser<'_>> {
    if !data.get(at).is_some_and(u8::is_ascii_digit) {
        return Err(Error::Parse {
            offset: at,
            message: "expected indirect object at xref offset".into(),
        });
    }
    Ok(Parser::new(data, at))
}

fn field(bytes: &[u8]) -> Result<usize> {
    let mut buf = [0; 8];
    buf[8 - bytes.len()..].copy_from_slice(bytes);
    usize::try_from(u64::from_be_bytes(buf)).map_err(|_| Error::Limit("xref field"))
}

fn xref_stream(data: &[u8], at: usize, entries: &mut Xref, budget: &mut Budget) -> Result<Dict> {
    // The xref stream must be readable without resolving any other object.
    let (_, obj) = object_at(data, at)?
        .indirect(|_| Err(Error::Invalid("xref stream requires direct /Length".into())))?;
    let Object::Stream(stream) = obj else {
        return Err(Error::Invalid("expected xref stream".into()));
    };
    let dict = &stream.dict;
    if !dict.get("Type").is_some_and(|o| o.is_name("XRef")) {
        return Err(Error::Invalid("expected /Type /XRef".into()));
    }
    let size = trailer_size(dict)?;
    let Some([a, b, c]) = dict.get("W").and_then(Object::as_array) else {
        return Err(Error::Invalid("expected three xref /W widths".into()));
    };
    let widths = [
        integer(Some(a), "W")?,
        integer(Some(b), "W")?,
        integer(Some(c), "W")?,
    ];
    if widths.iter().any(|&w| w > 8) || widths == [0; 3] {
        return Err(Error::Invalid("invalid xref field widths".into()));
    }
    let default_index = [Object::Int(0), Object::Int(size as i64)];
    let index = match dict.get("Index") {
        None | Some(Object::Null) => &default_index[..],
        Some(Object::Array(v)) if !v.is_empty() && v.len() % 2 == 0 => v,
        _ => return Err(Error::Invalid("invalid xref /Index pairs".into())),
    };
    let bytes = budget.decode(&stream)?;
    let mut rows = bytes.chunks_exact(widths.iter().sum());
    let mut end = 0;
    for [start, count] in index.as_chunks::<2>().0 {
        let range = budget.subsection(
            integer(Some(start), "Index")?,
            integer(Some(count), "Index")?,
        )?;
        if range.start < end || range.end as usize > size {
            return Err(Error::Invalid("invalid xref /Index range".into()));
        }
        end = range.end;
        for number in range {
            let row = rows
                .next()
                .ok_or_else(|| Error::Invalid("short xref stream".into()))?;
            let (kind, rest) = row.split_at(widths[0]);
            let (a, b) = rest.split_at(widths[1]);
            let kind = if kind.is_empty() { 1 } else { field(kind)? };
            let entry = match kind {
                1 => Entry::Direct {
                    offset: field(a)?,
                    generation: generation(field(b)?)?,
                },
                2 => Entry::Compressed {
                    stream: u32::try_from(field(a)?)
                        .map_err(|_| Error::Limit("object stream number"))?,
                    index: field(b)?,
                },
                // Unknown types designate null, and must also shadow older entries.
                _ => Entry::Free,
            };
            if number == 0 && !matches!(entry, Entry::Free) {
                return Err(Error::Invalid("object zero must be free".into()));
            }
            entries.insert(number, entry);
        }
    }
    if rows.next().is_some() || !rows.remainder().is_empty() {
        return Err(Error::Invalid("extra data in xref stream".into()));
    }
    Ok(stream.dict)
}

struct Loader<'a> {
    data: &'a [u8],
    xref: &'a Xref,
    offsets: Vec<usize>,
    budget: Budget,
    loading: Vec<ObjId>,
    objects: BTreeMap<ObjId, Object>,
}

impl Loader<'_> {
    fn load(&mut self, id: ObjId) -> Result<()> {
        if self.objects.contains_key(&id) {
            return Ok(());
        }
        if self.loading.contains(&id) {
            return Err(Error::Invalid(format!("cyclic stream dependency at {id}")));
        }
        if self.loading.len() >= MAX_DEPTH {
            return Err(Error::Limit("stream dependency depth"));
        }
        let entry = self
            .xref
            .get(&id.0)
            .filter(|e| e.id(id.0) == Some(id))
            .ok_or(Error::Missing(id))?;
        self.loading.push(id);
        match *entry {
            Entry::Direct { offset, .. } => {
                // A /Length may not consume another live object or xref section.
                let next = self.offsets.partition_point(|&n| n <= offset);
                let end = self.offsets.get(next).copied().unwrap_or(self.data.len());
                let mut p = object_at(&self.data[..end], offset)?;
                let (actual, obj) = p.indirect(|length| self.length(length))?;
                if actual != id {
                    return Err(Error::Parse {
                        offset,
                        message: format!("expected {id}, found {actual}"),
                    });
                }
                self.objects.insert(id, obj);
            }
            Entry::Compressed { stream, .. } => {
                self.expand(ObjId(stream, 0))?;
                if !self.objects.contains_key(&id) {
                    return Err(Error::Invalid(format!(
                        "missing {id} in object stream {stream}"
                    )));
                }
            }
            Entry::Free => return Err(Error::Missing(id)),
        }
        self.loading.pop();
        Ok(())
    }

    fn length(&mut self, mut id: ObjId) -> Result<usize> {
        for _ in 0..MAX_DEPTH {
            self.load(id)?;
            match self.objects.get(&id) {
                Some(Object::Ref(next)) => id = *next,
                value => return integer(value, "Length"),
            }
        }
        Err(Error::Limit("indirect /Length chain or cycle"))
    }

    fn expand(&mut self, id: ObjId) -> Result<()> {
        if !matches!(self.xref.get(&id.0), Some(Entry::Direct { .. })) {
            return Err(Error::Invalid(format!(
                "invalid object stream reference {id}"
            )));
        }
        self.load(id)?;
        let stream = self
            .objects
            .get(&id)
            .and_then(Object::as_stream)
            .filter(|s| s.dict.get("Type").is_some_and(|v| v.is_name("ObjStm")))
            .ok_or_else(|| Error::Invalid(format!("expected /ObjStm at {id}")))?;
        let count = integer(stream.dict.get("N"), "N")?;
        let first = integer(stream.dict.get("First"), "First")?;
        if count > MAX_ENTRIES {
            return Err(Error::Limit("object stream members"));
        }
        let bytes = self.budget.decode(stream)?;
        let (header, body) = bytes
            .split_at_checked(first)
            .ok_or_else(|| Error::Invalid("object stream /First out of bounds".into()))?;
        let mut p = Parser::new(header, 0);
        let mut members = Vec::new();
        for i in 0..count {
            let number =
                u32::try_from(decimal(p.token()?)?).map_err(|_| Error::Limit("object number"))?;
            let start = decimal(p.token()?)?;
            if number == 0
                || start >= body.len()
                || (i == 0 && start != 0)
                || members.last().is_some_and(|&(_, prev)| start <= prev)
            {
                return Err(Error::Invalid("invalid object stream header".into()));
            }
            members.push((number, start));
        }
        p.skip_ws();
        if p.position() != header.len() {
            return Err(Error::Invalid(
                "extra data before object stream /First".into(),
            ));
        }

        // Expand all live members together, so each container is decoded once.
        // Never resurrect a member superseded or freed in a later revision.
        for (i, &(number, start)) in members.iter().enumerate() {
            let Some(&Entry::Compressed { stream, index }) = self.xref.get(&number) else {
                continue;
            };
            if stream != id.0 {
                continue;
            }
            if index != i {
                return Err(Error::Invalid(format!(
                    "wrong object stream index for {number}"
                )));
            }
            let end = members.get(i + 1).map_or(body.len(), |&(_, pos)| pos);
            let mut p = Parser::new(&body[start..end], 0);
            let obj = p.object()?;
            p.skip_ws();
            if p.position() != end - start {
                return Err(Error::Invalid(format!(
                    "extra data in object stream member {number}"
                )));
            }
            self.objects.insert(ObjId(number, 0), obj);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn finish(pdf: &mut Vec<u8>, at: usize) {
        writeln!(pdf, "startxref\n{at}\n%%EOF").unwrap();
    }

    fn compressed(pdf: &mut Vec<u8>, number: u32, dict: &str, raw: &[u8]) -> usize {
        let at = pdf.len();
        let stream = Stream::compressed(Dict::new(), raw).unwrap();
        writeln!(
            pdf,
            "{number} 0 obj\n<<{dict} /Filter /FlateDecode /Length {}>>\nstream",
            stream.data.len()
        )
        .unwrap();
        pdf.extend_from_slice(&stream.data);
        pdf.extend_from_slice(b"\nendstream\nendobj\n");
        at
    }

    #[test]
    fn incremental_reuse_and_deletion_hide_older_generations() {
        let mut pdf = b"\xef\xbb\xbf%PDF-1.7\r\n".to_vec();
        let catalog = pdf.len();
        pdf.extend_from_slice(b"1 0 obj << /Type /Catalog >> endobj\n");
        let old = pdf.len();
        pdf.extend_from_slice(b"2 0 obj (old) endobj\n");
        let deleted = pdf.len();
        pdf.extend_from_slice(b"3 0 obj (obsolete) endobj\n");
        let prev = pdf.len();
        writeln!(pdf, "xref\n0 4\n0000000000 65535 f \n{catalog:010} 00000 n \n{old:010} 00000 n \n{deleted:010} 00000 n \ntrailer\n<< /Size 4 /Root 1 0 R >>").unwrap();
        finish(&mut pdf, prev);
        let replacement = pdf.len();
        pdf.extend_from_slice(b"2 1 obj (new) endobj\n");
        let at = pdf.len();
        writeln!(pdf, "xref\n2 2\n{replacement:010} 00001 n \n0000000000 00001 f \ntrailer\n<< /Size 4 /Prev {prev} >>").unwrap();
        finish(&mut pdf, at);

        let parsed = read(&pdf).unwrap();
        assert_eq!(parsed.version, "1.7");
        assert_eq!(parsed.startxref, at);
        assert_eq!(parsed.trailer.get("Root"), Some(&Object::Ref(ObjId(1, 0))));
        assert_eq!(parsed.objects.len(), 2);
        assert_eq!(parsed.objects[&ObjId(2, 1)], Object::string("new"));
        assert!(!parsed.objects.contains_key(&ObjId(2, 0)));
        assert!(!parsed.objects.contains_key(&ObjId(3, 0)));
    }

    #[test]
    fn compressed_length_and_catalog_survive_a_partial_update() {
        let mut pdf = b"%PDF-1.7\n".to_vec();
        let data = pdf.len();
        pdf.extend_from_slice(
            b"1 0 obj <</Length 3 0 R>>\nstream\nA\nendstream\nB\nendstream\nendobj\n",
        );
        let container = compressed(
            &mut pdf,
            2,
            "/Type/ObjStm/N 3/First 12",
            b"3 0 6 3 4 9 13 (old) <</Type/Catalog/Data 1 0 R>>",
        );
        let prev = pdf.len();
        let mut rows = Vec::new();
        for (kind, value, extra) in [
            (0, 0, 65535u16),
            (1, data, 0),
            (1, container, 0),
            (2, 2, 0),
            (2, 2, 2),
            (1, prev, 0),
            (2, 2, 1),
        ] {
            rows.push(kind);
            rows.extend_from_slice(&(value as u32).to_be_bytes());
            rows.extend_from_slice(&extra.to_be_bytes());
        }
        compressed(&mut pdf, 5, "/Type/XRef/Size 7/Root 4 0 R/W[1 4 2]", &rows);
        finish(&mut pdf, prev);
        assert_eq!(
            read(&pdf).unwrap().objects[&ObjId(6, 0)],
            Object::string("old")
        );

        let at = pdf.len();
        writeln!(
            pdf,
            "xref\n6 1\n0000000000 00001 f \ntrailer\n<< /Size 7 /Prev {prev} >>"
        )
        .unwrap();
        finish(&mut pdf, at);
        let parsed = read(&pdf).unwrap();
        assert!(!parsed.objects.contains_key(&ObjId(6, 0)));
        assert_eq!(
            &*parsed.objects[&ObjId(1, 0)].as_stream().unwrap().data,
            b"A\nendstream\nB"
        );
        let catalog = parsed.objects[&ObjId(4, 0)].as_dict().unwrap();
        assert_eq!(catalog.get("Data"), Some(&Object::Ref(ObjId(1, 0))));
    }

    #[test]
    fn hybrid_supplement_uses_the_exact_object_stream_index() {
        for index in [0, 1] {
            let mut pdf = b"%PDF-1.6\n".to_vec();
            let container = compressed(
                &mut pdf,
                1,
                "/Type/ObjStm/N 1/First 4",
                b"3 0 <</Type/Catalog>>",
            );
            let supplement = compressed(
                &mut pdf,
                2,
                "/Type/XRef/Size 4/Index[3 1]/W[1 2 1]",
                &[2, 0, 1, index],
            );
            let at = pdf.len();
            writeln!(pdf, "xref\n0 4\n0000000000 65535 f \n{container:010} 00000 n \n{supplement:010} 00000 n \n0000000000 00000 f \ntrailer\n<< /Size 4 /Root 3 0 R /XRefStm {supplement} >>").unwrap();
            finish(&mut pdf, at);
            if index == 0 {
                assert!(
                    read(&pdf).unwrap().objects[&ObjId(3, 0)]
                        .as_dict()
                        .is_some()
                );
            } else {
                assert!(read(&pdf).is_err());
            }
        }
    }

    #[test]
    fn sparse_xref_stream_defaults_and_invalid_row_layouts() {
        let mut pdf = b"%PDF-1.7\n1 0 obj <</Type/Catalog>> endobj\n".to_vec();
        let at = pdf.len();
        let rows = [9u32.to_be_bytes(), (at as u32).to_be_bytes()].concat();
        for (layout, valid) in [
            ("/Index[1 1 9 1]/W[0 4 0]", true),
            ("/Index[1 1 9 1]/W[0 4 1]", false),
            ("/Index[1 1 9]/W[0 4 0]", false),
            ("/Index[1 1 1 1]/W[0 4 0]", false),
            ("/Index[1 2]/W[0 0 0]", false),
            ("/Index[1 2]/W[0 9999999999 0]", false),
            ("/Index[1 2147483647]/W[0 4 0]", false),
        ] {
            pdf.truncate(at);
            compressed(
                &mut pdf,
                9,
                &format!("/Type/XRef/Size 10/Root 1 0 R{layout}"),
                &rows,
            );
            finish(&mut pdf, at);
            assert_eq!(read(&pdf).is_ok(), valid, "{layout}");
        }
    }

    #[test]
    fn cycles_wrong_offsets_and_encryption_fail_without_repair() {
        let mut pdf =
            b"%PDF-1.7\n1 0 obj <</Length 1 0 R>>\nstream\n\nendstream\nendobj\n".to_vec();
        let at = pdf.len();
        for (position, extra) in [
            (9, String::new()),
            (10, String::new()),
            (9, format!("/Prev {at}")),
            (9, "/Encrypt 7 0 R".into()),
        ] {
            pdf.truncate(at);
            writeln!(
                pdf,
                "xref\n1 1\n{position:010} 00000 n \ntrailer\n<< /Size 2 {extra} >>"
            )
            .unwrap();
            finish(&mut pdf, at);
            match read(&pdf) {
                Err(Error::Unsupported(_)) if extra.starts_with("/Encrypt") => (),
                Err(Error::Parse { .. }) if position == 10 => (),
                Err(Error::Invalid(message)) if message.contains("cycl") => (),
                _ => panic!("unexpected result for {position} {extra}"),
            }
        }
    }
}
