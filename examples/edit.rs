//! cargo run --example edit -- input.pdf output.pdf
use pdfweave::{Document, Error, Result};
use std::env;

fn main() -> Result<()> {
    let mut args = env::args_os().skip(1);
    let usage = || Error::Invalid("expected input and output PDF paths".into());
    let input = args.next().ok_or_else(usage)?;
    let output = args.next().ok_or_else(usage)?;
    let mut doc = Document::load(input)?;
    doc.transaction(|draft| {
        let bounds = draft.crop_box(0)?;
        draft.draw_text(0, "Reviewed", bounds.x + 24., bounds.y + 24., 12.)?;
        draft.set_metadata("Subject", "Reviewed")?;
        Ok(())
    })?;
    doc.save(output)
}
