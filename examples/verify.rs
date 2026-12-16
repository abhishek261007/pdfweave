//! Read-only real-file check: compare page geometry and decoded instructions
//! across a compact rewrite. Add `--text` to also check extracted text.
//! `cargo run --release --example verify -- file.pdf --text`
use pdfweave::{Document, Error, Result};

fn main() -> Result<()> {
    let file = std::env::args_os()
        .nth(1)
        .ok_or_else(|| Error::Invalid("expected a PDF".into()))?;
    let text = std::env::args_os().any(|s| s == "--text");
    let original = Document::load(file)?;
    let pages = original.page_count()?;
    let bytes = original.to_bytes()?;
    let saved = Document::from_bytes(&bytes)?;
    assert_eq!(pages, saved.page_count()?);
    let mut ops = 0usize;
    let mut characters = 0usize;
    for page in 0..pages {
        let mut check = || -> Result<usize> {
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
            if text {
                let before = original.extract_text(page)?;
                if before != saved.extract_text(page)? {
                    return Err(Error::Invalid("changed page text".into()));
                }
                characters += before.chars().count();
            }
            Ok(parsed.len())
        };
        ops += check().map_err(|e| Error::Invalid(format!("page {}: {e}", page + 1)))?;
    }
    println!(
        "Verified {pages} pages, {ops} instructions, {} bytes after rewrite.",
        bytes.len()
    );
    if text {
        println!("Compared {characters} extracted characters.");
    }
    Ok(())
}
