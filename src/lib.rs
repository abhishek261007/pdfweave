//! Native PDF object parsing, editing, and serialization.
#![forbid(unsafe_code)]

mod bookmarks;
mod content;
mod document;
mod error;
mod filters;
mod font;
mod forms;
mod graphics;
mod images;
mod import;
mod object;
mod pages;
mod placements;
mod reader;
mod syntax;
mod text;
mod writer;

pub use bookmarks::*;
pub use content::{Operation, encode_content, parse_content};
pub use document::Document;
pub use error::{Error, Result};
pub use forms::*;
pub use graphics::*;
pub use images::*;
pub use object::{Dict, ObjId, Object, Stream};
pub use placements::*;
pub use text::*;
