//! Native PDF object parsing, editing, and serialization.
#![forbid(unsafe_code)]

mod content;
mod document;
mod error;
mod filters;
mod font;
mod forms;
mod graphics;
mod images;
mod object;
mod pages;
mod reader;
mod syntax;
mod text;
mod writer;

pub use content::{Operation, encode_content, parse_content};
pub use document::Document;
pub use error::{Error, Result};
pub use forms::*;
pub use graphics::*;
pub use images::*;
pub use object::{Dict, ObjId, Object, Stream};
pub use text::*;
