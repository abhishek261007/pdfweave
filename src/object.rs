use std::{collections::BTreeMap, fmt, sync::Arc};

/// Object number and generation. Both participate in identity.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct ObjId(pub u32, pub u16);

impl fmt::Display for ObjId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {} R", self.0, self.1)
    }
}

/// PDF names are arbitrary byte strings. Keys here never include a leading slash.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Dict(BTreeMap<Vec<u8>, Object>);

impl Dict {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, key: impl AsRef<[u8]>) -> Option<&Object> {
        self.0.get(key.as_ref())
    }

    pub fn get_mut(&mut self, key: impl AsRef<[u8]>) -> Option<&mut Object> {
        self.0.get_mut(key.as_ref())
    }

    pub fn contains_key(&self, key: impl AsRef<[u8]>) -> bool {
        self.0.contains_key(key.as_ref())
    }

    pub fn remove(&mut self, key: impl AsRef<[u8]>) -> Option<Object> {
        self.0.remove(key.as_ref())
    }

    pub fn insert(&mut self, key: impl AsRef<[u8]>, value: impl Into<Object>) -> Option<Object> {
        self.0.insert(key.as_ref().to_vec(), value.into())
    }

    pub fn iter(&self) -> impl Iterator<Item = (&[u8], &Object)> {
        self.0.iter().map(|(k, v)| (k.as_slice(), v))
    }

    pub fn values_mut(&mut self) -> impl Iterator<Item = &mut Object> {
        self.0.values_mut()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// Encoded bytes are retained verbatim, even for filters the editor cannot decode.
#[derive(Clone, PartialEq)]
pub struct Stream {
    pub dict: Dict,
    pub data: Arc<[u8]>,
}

impl Stream {
    pub fn new(dict: Dict, data: impl Into<Arc<[u8]>>) -> Self {
        Self {
            dict,
            data: data.into(),
        }
    }
}

impl fmt::Debug for Stream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Stream")
            .field("dict", &self.dict)
            .field("encoded_len", &self.data.len())
            .finish()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Object {
    Null,
    Bool(bool),
    Int(i64),
    Real(f64),
    Name(Vec<u8>),
    String(Vec<u8>),
    Array(Vec<Object>),
    Dict(Dict),
    Stream(Stream),
    Ref(ObjId),
}

impl Object {
    pub fn name(bytes: impl AsRef<[u8]>) -> Self {
        Self::Name(bytes.as_ref().to_vec())
    }

    pub fn string(bytes: impl AsRef<[u8]>) -> Self {
        Self::String(bytes.as_ref().to_vec())
    }

    /// Construct a metadata/annotation string, as opposed to a font-encoded glyph string.
    pub fn text(text: &str) -> Self {
        if text
            .bytes()
            .all(|b| (32..=126).contains(&b) || matches!(b, 9 | 10 | 13))
        {
            return Self::string(text);
        }
        let mut bytes = vec![0xfe, 0xff];
        bytes.extend(text.encode_utf16().flat_map(u16::to_be_bytes));
        Self::String(bytes)
    }

    pub fn as_text(&self) -> Option<String> {
        let bytes = self.as_bytes()?;
        if bytes.starts_with(&[0xfe, 0xff]) || bytes.starts_with(&[0xff, 0xfe]) {
            let big = bytes[0] == 0xfe;
            let units = bytes[2..].chunks_exact(2).map(|c| {
                if big {
                    u16::from_be_bytes([c[0], c[1]])
                } else {
                    u16::from_le_bytes([c[0], c[1]])
                }
            });
            return Some(
                char::decode_utf16(units)
                    .map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER))
                    .collect(),
            );
        }
        if let Some(utf8) = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]) {
            return Some(String::from_utf8_lossy(utf8).into_owned());
        }
        Some(bytes.iter().copied().map(pdf_doc_char).collect())
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Int(n) => Some(*n),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Int(n) => Some(*n as f64),
            Self::Real(n) => Some(*n),
            _ => None,
        }
    }

    pub fn as_name(&self) -> Option<&[u8]> {
        match self {
            Self::Name(n) => Some(n),
            _ => None,
        }
    }

    pub fn is_name(&self, name: impl AsRef<[u8]>) -> bool {
        self.as_name() == Some(name.as_ref())
    }

    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Self::String(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_ref_id(&self) -> Option<ObjId> {
        match self {
            Self::Ref(id) => Some(*id),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[Object]> {
        match self {
            Self::Array(a) => Some(a),
            _ => None,
        }
    }

    pub fn as_dict(&self) -> Option<&Dict> {
        match self {
            Self::Dict(d) => Some(d),
            Self::Stream(s) => Some(&s.dict),
            _ => None,
        }
    }

    pub fn as_dict_mut(&mut self) -> Option<&mut Dict> {
        match self {
            Self::Dict(d) => Some(d),
            Self::Stream(s) => Some(&mut s.dict),
            _ => None,
        }
    }

    pub fn as_stream(&self) -> Option<&Stream> {
        match self {
            Self::Stream(s) => Some(s),
            _ => None,
        }
    }
}

fn pdf_doc_char(b: u8) -> char {
    const MARKS: [char; 8] = ['˘', 'ˇ', 'ˆ', '˙', '˝', '˛', '˚', '˜'];
    const SPECIAL: [char; 32] = [
        '•', '†', '‡', '…', '—', '–', 'ƒ', '⁄', '‹', '›', '−', '‰', '„', '“', '”', '‘', '’', '‚',
        '™', 'ﬁ', 'ﬂ', 'Ł', 'Œ', 'Š', 'Ÿ', 'Ž', 'ı', 'ł', 'œ', 'š', 'ž', '�',
    ];
    match b {
        24..=31 => MARKS[(b - 24) as usize],
        0x80..=0x9f => SPECIAL[(b - 0x80) as usize],
        0xa0 => '€',
        0x7f | 0xad => char::REPLACEMENT_CHARACTER,
        _ => b as char,
    }
}

macro_rules! convert {
    ($ty:ty, $variant:ident) => {
        impl From<$ty> for Object {
            fn from(value: $ty) -> Self {
                Self::$variant(value.into())
            }
        }
    };
}

convert!(i32, Int);
convert!(i64, Int);
convert!(u32, Int);
convert!(f64, Real);
convert!(ObjId, Ref);
convert!(bool, Bool);
convert!(Vec<Object>, Array);
convert!(Dict, Dict);
convert!(Stream, Stream);
