//! Read-only real-file check: compare page geometry and decoded instructions
//! across a compact rewrite. Run with `cargo run --release --example verify -- file.pdf`.
use pdfweave::{Document, Error, Result};

fn main() -> Result<()> {
    let file = std::env::args_os()
        .nth(1)
        .ok_or_else(|| Error::Invalid("expected a PDF".into()))?;
    let original = Document::load(file)?;
    let pages = original.page_count()?;
    let bytes = original.to_bytes()?;
    let saved = Document::from_bytes(&bytes)?;
    assert_eq!(pages, saved.page_count()?);
    let mut ops = 0usize;
    for page in 0..pages {
        let check = || -> Result<usize> {
            let a = original.media_box(page)?;
            let b = saved.media_box(page)?;
            assert_eq!((a.x, a.y, a.width, a.height), (b.x, b.y, b.width, b.height));
            assert_eq!(original.rotation(page)?, saved.rotation(page)?);
            let raw = original.page_content(page)?;
            assert!(raw == saved.page_content(page)?, "changed page contents");
            let parsed = pdfweave::parse_content(&raw)?;
            let encoded = pdfweave::encode_content(&parsed)?;
            assert!(
                parsed == pdfweave::parse_content(&encoded)?,
                "changed instructions"
            );
            Ok(parsed.len())
        };
        ops += check().map_err(|e| Error::Invalid(format!("page {}: {e}", page + 1)))?;
    }
    println!(
        "Verified {pages} pages, {ops} instructions, {} bytes after rewrite.",
        bytes.len()
    );
    Ok(())
}
