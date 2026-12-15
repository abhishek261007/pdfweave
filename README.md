# PDFWeave

PDFWeave is a Rust library and CLI for native PDF editing. It works on the PDF object graph and content streams directly (no rasterization, no external PDF SDK), with `#![forbid(unsafe_code)]`.

## What it can do

- Parse PDF files (classic xref tables, xref streams, hybrid files, object streams, incremental `/Prev` revisions).
- Decode common stream filters (`FlateDecode`, `LZWDecode`, `ASCII85Decode`, `ASCIIHexDecode`, `RunLengthDecode`) with predictor support and hard output limits.
- Inspect and edit page trees: page count/ids, boxes, rotation, insert/remove/move/duplicate/extract/import pages.
- Read and rewrite content streams as structured operations (`parse_content` / `encode_content`).
- Extract text runs with positions/fonts; replace text in native text-showing operators (`Tj`/`TJ`/`'`/`"`), preserving untouched content where possible.
- Draw native text, lines, rectangles, links, highlights, and sticky notes. Embed TrueType fonts for Unicode text (when font data permits).
- List/replace/draw image XObjects (JPEG pass-through and PNG encode/decode paths), including page-local resource replacement.
- Read and set AcroForm field values (text/choice/button support where representable) and regenerate appearances.
- Read/set bookmarks and add clickable internal page links.
- Move/resize/delete placed image/form XObjects by occurrence.
- Save as a compact full rewrite or as an incremental append (`save_incremental`) to preserve original bytes/revisions.

## Build

```powershell
cd C:\Users\abhis\projects\pdfweave
cargo test
cargo run -- --help
```

## CLI

```powershell
# Inspect
cargo run -- info input.pdf
cargo run -- text input.pdf 1
cargo run -- runs input.pdf 1
cargo run -- objects input.pdf 1

# Edit
cargo run -- replace input.pdf out.pdf 1 "old" "new"
cargo run -- add-text input.pdf out.pdf 1 72 720 14 "Hello"
cargo run -- rotate input.pdf out.pdf 1 90
cargo run -- crop input.pdf out.pdf 1 36 36 540 720
cargo run -- extract input.pdf out.pdf 1,3,5
cargo run -- merge out.pdf a.pdf b.pdf
cargo run -- metadata input.pdf out.pdf Title "My Title"

# Keep original bytes/revisions (append-only)
cargo run -- --incremental replace input.pdf out.pdf 1 "old" "new"
```

## Library example

```rust
use pdfweave::{Document, Rect, Result};

fn main() -> Result<()> {
    let mut doc = Document::load("input.pdf")?;
    doc.replace_text(0, "Draft", "Final")?;
    doc.draw_text(0, "Approved", 72.0, 72.0, 12.0)?;
    doc.set_crop_box(0, Rect::new(36.0, 36.0, 540.0, 720.0))?;
    doc.save("output.pdf")?; // or doc.save_incremental(...)
    Ok(())
}
```

## Design notes

- Object graph is mutable (`Document` owns/edits `Object`/`Dict`/`Stream` values by `ObjId`).
- Edits are transactional in key APIs (`transaction`) so failed edits do not leave half-mutated documents.
- Decoding is bounded to reduce malformed-PDF memory blowups.
- Unknown/unsupported features are intended to be preserved where possible (especially on incremental save).

## Limits / honesty

This is a native from-scratch editor, not a full Adobe Acrobat clone. Real-world PDF support is broad but incomplete:

- Encrypted PDFs are currently rejected.
- Text replacement depends on fonts/encoding/maps available in the PDF; glyphs not representable by the target font/encoding may error instead of corrupting output.
- Complex layout reflow, OCR, redaction by content removal guarantees, color management, transparency groups, and full tagged-PDF semantic editing are limited.
- Form appearance generation is practical but not pixel-identical to Acrobat for every field type.
- Image decode support focuses on common cases (JPEG/PNG paths); exotic color spaces/filters may be unsupported.
- Always verify edited output for your document class.

## License

MIT (see `Cargo.toml`).
