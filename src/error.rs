use crate::ObjId;
use std::{fmt, io};

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    Parse { offset: usize, message: String },
    Invalid(String),
    Missing(ObjId),
    Unsupported(String),
    Limit(&'static str),
    Io(io::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Parse { offset, message } => write!(f, "PDF byte {offset}: {message}"),
            Self::Invalid(msg) => write!(f, "invalid PDF or edit: {msg}"),
            Self::Missing(id) => write!(f, "missing PDF object {id}"),
            Self::Unsupported(msg) => write!(f, "unsupported: {msg}"),
            Self::Limit(msg) => write!(f, "PDF limit exceeded: {msg}"),
            Self::Io(e) => fmt::Display::fmt(e, f),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}
