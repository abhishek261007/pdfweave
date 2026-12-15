use crate::{Dict, Document, Error, ObjId, Object, Result};
use std::{collections::BTreeSet, io::Write};

const HEX: &[u8] = b"0123456789ABCDEF";

fn hex(out: &mut Vec<u8>, byte: u8) {
    out.extend_from_slice(&[HEX[(byte >> 4) as usize], HEX[(byte & 15) as usize]]);
}

fn name(out: &mut Vec<u8>, bytes: &[u8]) {
    out.push(b'/');
    for &b in bytes {
        if (33..=126).contains(&b) && !b"#%()/<>[]{}".contains(&b) {
            out.push(b);
        } else {
            out.push(b'#');
            hex(out, b);
        }
    }
}

fn string(out: &mut Vec<u8>, bytes: &[u8]) {
    if bytes.iter().any(|b| !(32..=126).contains(b)) {
        out.push(b'<');
        for &b in bytes {
            hex(out, b);
        }
        out.push(b'>');
    } else {
        out.push(b'(');
        for &b in bytes {
            if matches!(b, b'(' | b')' | b'\\') {
                out.push(b'\\');
            }
            out.push(b);
        }
        out.push(b')');
    }
}

fn dictionary(out: &mut Vec<u8>, d: &Dict, length: Option<usize>, depth: usize) -> Result<()> {
    out.extend_from_slice(b"<<");
    for (key, value) in d.iter() {
        if key == b"Length" && length.is_some() {
            continue;
        }
        out.push(b' ');
        name(out, key);
        out.push(b' ');
        append(out, value, depth + 1)?;
    }
    if let Some(length) = length {
        write!(out, " /Length {length}")?;
    }
    out.extend_from_slice(b" >>");
    Ok(())
}

pub(crate) fn append(out: &mut Vec<u8>, obj: &Object, depth: usize) -> Result<()> {
    if depth > 128 {
        return Err(Error::Limit("object nesting"));
    }
    match obj {
        Object::Null => out.extend_from_slice(b"null"),
        Object::Bool(v) => write!(out, "{v}")?,
        Object::Int(n) => write!(out, "{n}")?,
        Object::Real(n) => {
            if !n.is_finite() {
                return Err(Error::Invalid("non-finite PDF number".into()));
            }
            // PDF has no exponent syntax; f64's Display uses decimal notation.
            write!(out, "{n}")?;
            if n.fract() == 0.0 {
                out.extend_from_slice(b".0");
            }
        }
        Object::Name(bytes) => name(out, bytes),
        Object::String(bytes) => string(out, bytes),
        Object::Array(items) => {
            out.push(b'[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(b' ');
                }
                append(out, item, depth + 1)?;
            }
            out.push(b']');
        }
        Object::Dict(d) => dictionary(out, d, None, depth)?,
        Object::Ref(id) => write!(out, "{id}")?,
        Object::Stream(s) if depth == 0 => {
            dictionary(out, &s.dict, Some(s.data.len()), depth)?;
            out.extend_from_slice(b"\nstream\n");
            out.extend_from_slice(&s.data);
            out.extend_from_slice(b"\nendstream");
        }
        Object::Stream(_) => {
            return Err(Error::Invalid("stream must be an indirect object".into()));
        }
    }
    Ok(())
}

pub(crate) fn serialize(obj: &Object) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    append(&mut out, obj, 0)?;
    Ok(out)
}

fn reachable(doc: &Document, trailer: &Dict) -> Result<BTreeSet<ObjId>> {
    let mut pending: Vec<_> = trailer.iter().map(|(_, v)| v).collect();
    let mut ids = BTreeSet::new();
    while let Some(obj) = pending.pop() {
        match obj {
            Object::Ref(id) if ids.insert(*id) => {
                // An unresolved reference designates null in PDF. Keep the reference
                // but don't invent an object for it.
                if let Ok(target) = doc.get(*id) {
                    pending.push(target);
                } else {
                    ids.remove(id);
                }
            }
            Object::Array(items) => pending.extend(items),
            Object::Dict(dict) => pending.extend(dict.iter().map(|(_, v)| v)),
            Object::Stream(s) => pending.extend(
                s.dict
                    .iter()
                    .filter(|(k, _)| *k != b"Length")
                    .map(|(_, v)| v),
            ),
            _ => (),
        }
    }
    Ok(ids)
}

pub(crate) fn write(doc: &Document, incremental: bool) -> Result<Vec<u8>> {
    if doc.page_count()? == 0 {
        return Err(Error::Invalid("add at least one page before saving".into()));
    }
    let mut trailer = doc.trailer().clone();
    for key in [
        "Type",
        "W",
        "Index",
        "Length",
        "Filter",
        "DecodeParms",
        "DL",
        "Prev",
        "XRefStm",
    ] {
        trailer.remove(key);
    }
    let mut out = Vec::new();
    let ids = if incremental {
        let source = doc
            .source
            .as_ref()
            .ok_or_else(|| Error::Invalid("incremental save needs a loaded PDF".into()))?;
        out.extend_from_slice(&source.bytes);
        if doc.dirty.is_empty() {
            return Ok(out);
        }
        out.push(b'\n');
        trailer.insert("Prev", source.startxref as i64);
        doc.dirty.clone()
    } else {
        writeln!(out, "%PDF-{}", doc.version())?;
        out.extend_from_slice(b"%\xe2\xe3\xcf\xd3\n");
        reachable(doc, &trailer)?
    };
    let mut size = 1i64;
    if incremental {
        size = trailer.get("Size").and_then(Object::as_i64).unwrap_or(1);
        if let Some((id, _)) = doc.objects().last() {
            size = size.max(i64::from(id.0) + 1);
        }
    }
    let mut entries = Vec::with_capacity(ids.len());
    for id in ids {
        if id.0 == 0 || entries.last().is_some_and(|&(prev, _, _)| prev == id.0) {
            return Err(Error::Invalid(format!("conflicting object number {id}")));
        }
        if out.len() as u64 > 9_999_999_999 {
            return Err(Error::Limit("classic xref offset"));
        }
        entries.push((id.0, id.1, out.len()));
        size = size.max(i64::from(id.0) + 1);
        writeln!(out, "{} {} obj", id.0, id.1)?;
        append(&mut out, doc.get(id)?, 0)?;
        out.extend_from_slice(b"\nendobj\n");
    }
    let start = out.len();
    out.extend_from_slice(b"xref\n0 1\n0000000000 65535 f \n");
    // Sparse sections keep output proportional to live objects, not the maximum ID.
    for section in entries.chunk_by(|a, b| b.0 == a.0 + 1) {
        writeln!(out, "{} {}", section[0].0, section.len())?;
        for &(_, generation, offset) in section {
            writeln!(out, "{offset:010} {generation:05} n ")?;
        }
    }
    trailer.insert("Size", size);
    out.extend_from_slice(b"trailer\n");
    dictionary(&mut out, &trailer, None, 0)?;
    writeln!(out, "\nstartxref\n{start}\n%%EOF")?;
    Ok(out)
}
