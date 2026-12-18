//! Native PDF object parsing, editing, and serialization.
//!
//! ```
//! use pdfweave::{Color, Document, Result};
//!
//! # fn main() -> Result<()> {
//! let mut document = Document::new();
//! let page = document.add_page(595., 842.)?;
//! document.draw_text(page, "Status: Draft", 54., 760., 14.)?;
//! document.replace_text_all("Draft", "Final")?;
//! document.highlight_text(page, "Final", Color::YELLOW)?;
//! let edited = Document::from_bytes(&document.to_bytes()?)?;
//! assert_eq!(edited.extract_text(page)?, "Status: Final");
//! # Ok(()) }
//! ```
//!
//! Pages, runs, matches and placements are indexed from zero. Coordinates are
//! unrotated PDF user units, with the origin normally at the bottom left.
//! [`Document::save`] writes the reachable graph; [`Document::save_incremental`]
//! retains the source bytes and appends a revision.
#![forbid(unsafe_code)]

mod annotations;
mod attachments;
mod bookmarks;
mod content;
mod document;
mod editor;
mod error;
mod filters;
mod font;
mod forms;
mod graphics;
mod hit;
mod images;
mod import;
mod layout;
mod object;
mod pages;
mod paths;
mod placements;
mod reader;
mod render;
mod stamps;
mod study;
mod syntax;
mod text;
mod viewport;
mod writer;

pub use annotations::*;
pub use attachments::*;
pub use bookmarks::*;
pub use content::{Operation, encode_content, parse_content};
pub use document::Document;
pub use editor::Editor;
pub use error::{Error, Result};
pub use forms::*;
pub use graphics::*;
pub use hit::{Hit, HitKind};
pub use images::*;
pub use layout::*;
pub use object::{Dict, ObjId, Object, Stream};
pub use paths::*;
pub use placements::*;
pub use render::{RenderOptions, RenderedPage};
pub use text::*;
pub use viewport::PageViewport;
