# PDFWeave

PDFWeave is a Rust library and command-line editor that reads and rewrites PDF objects and content streams. Replacements change the text-showing instructions themselves. Pages, text, and vector drawings stay editable. The crate uses `#![forbid(unsafe_code)]` and has its own PDF parser and writer.

## Quick start

From the directory containing `Cargo.toml`, with a current stable Rust toolchain:

```powershell
cargo build --release --locked
cargo test --locked
cargo run --release --example proof -- proof.pdf
```

On Windows the executable is `target\release\pdfweave.exe`. On Linux or macOS use `target/release/pdfweave`. If you have the Windows release archive, run `.\pdfweave.exe --help` from the extracted directory.

The [proof example](examples/proof.rs) creates a print proof with a measured paragraph, two interactive fields, a bookmark and an embedded CSV. It then reopens the PDF, replaces a word, highlights a phrase and fills both fields. Try these commands on the result:

```powershell
$pw = if (Test-Path .\pdfweave.exe) { ".\pdfweave.exe" } else { ".\target\release\pdfweave.exe" }
& $pw find proof.pdf "Coastal atlas"
& $pw fields proof.pdf
& $pw edit proof.pdf revised.pdf replace 1 "500" "850" -- fill Reviewer "Jamie Lee" -- note 1 480 325 "Confirm quantity"
& $pw flatten revised.pdf print.pdf
& $pw get-file revised.pdf specifications.csv extracted.csv
```

`edit` executes actions from left to right, loading and saving only once. If one action fails the destination is not written. Later actions see earlier edits, so page and run indices may change. A standalone command has the form `pdfweave COMMAND IN OUT [ARGS...]`.

## What it can do

- Parse PDF files (classic xref tables, xref streams, hybrid files, object streams, incremental `/Prev` revisions).
- Decode common stream filters (`FlateDecode`, `LZWDecode`, `ASCII85Decode`, `ASCIIHexDecode`, `RunLengthDecode`) with predictor support and hard output limits.
- Inspect and edit page trees: page count/ids, boxes, rotation, insert/remove/move/duplicate/extract/import pages.
- Read and rewrite content streams as structured operations (`parse_content` / `encode_content`).
- Search, highlight, move and replace native text (`Tj`/`TJ`/`'`/`"`). Switch fonts or fit a replacement into an existing run's baseline width.
- Measure and wrap text in a box. Draw lines, rectangles, links, highlights and sticky notes. Inspect, move and remove annotations.
- Embed standalone TrueType fonts with a Unicode map. Stamp a cropped or rotated page as a reusable vector Form XObject, with opacity.
- List/replace/draw image XObjects (JPEG pass-through and PNG encode/decode paths), including page-local resource replacement.
- Create text and checkbox fields, fill AcroForm text/choice/button fields, regenerate appearances, and flatten supported widgets into page content.
- List, extract, add and remove embedded file attachments.
- Read/set bookmarks and add clickable internal page links.
- Move, resize and delete placed image/form XObjects by occurrence. Replace text in one instance of a shared Form XObject.
- Group changes into a transaction, or use `Editor` for bounded undo/redo.
- Save as a compact full rewrite or as an incremental append (`save_incremental`) to preserve original bytes/revisions.

## CLI

Pages start at **1** in the CLI. Run, annotation, placement and match indices start at **0**. Coordinates are unrotated page units, typically points from the bottom left. Run `pdfweave --help` for all commands.

```powershell
# Find a word across all pages, or inspect runs on page 1
& $pw find input.pdf "Draft"
& $pw runs input.pdf 1
& $pw replace-all input.pdf output.pdf "Draft" "Final"
& $pw replace-one input.pdf output.pdf 1 0 "Draft" "Final"

# Change an entire run's font and fit its existing width
& $pw fit-run input.pdf output.pdf 1 0 16 "Revised title" C:\Windows\Fonts\arial.ttf
& $pw text-box input.pdf output.pdf 1 54 620 360 90 12 "A paragraph to wrap."

# Combine pages, or use page 2 as a translucent background on page 1
& $pw extract input.pdf output.pdf 3,1,4
& $pw merge a.pdf combined.pdf b.pdf c.pdf
& $pw stamp input.pdf output.pdf 1 2 72 72 150 200 0.3 background

# Append a revision, preserving the original file as a byte prefix
& $pw --incremental add-text input.pdf output.pdf 1 72 720 14 "Reviewed"
```

## Rust library

Use a path dependency in a neighboring crate:

```toml
[dependencies]
pdfweave = { path = "../pdfweave" }
```

All Rust API indices are **zero-based**.

```rust
use pdfweave::{Color, Document, Editor, Result};

fn main() -> Result<()> {
    let mut editor = Editor::new(Document::load("input.pdf")?, 20);
    editor.edit("Approve", |doc| {
        doc.replace_text_all("Draft", "Final")?;
        doc.highlight_text(0, "Final", Color::YELLOW)?;
        doc.set_metadata("Subject", "Approved")
    })?;
    editor.document().save("output.pdf")
}
```

Use `editor.undo()` and `editor.redo()` to traverse actions. For a single atomic operation without history, use `Document::transaction`. `cargo doc --no-deps --open` generates the API reference.

### Choosing an edit

| Goal | API | Behavior |
| --- | --- | --- |
| Find a phrase | `find_text` / `search_text` | Literal, case-sensitive matches. Results include run ranges, occurrence indices and page-space quadrilaterals. |
| Keep the original font | `replace_text` / `replace_text_occurrence` | Preserves later pen positions. Long replacements can overlap nearby content. |
| Change font, size or color | `replace_text_run_styled` | Rewrites one entire run, restoring the previous text state afterwards. |
| Keep the old width | `replace_text_run_fitted` | Adjusts horizontal scaling for one run. |
| Edit a reusable drawing | `extract_form_text` / `replace_form_text` | Targets a single directly placed Form XObject. |
| Make a lower-level edit | `operations` / `set_operations` | Read and rewrite a page's operator list. `get` / `get_mut` expose raw objects by `ObjId`. |

### Saving and verification

`save` writes the reachable objects to a new PDF, dropping old revisions and unreferenced objects. `save_incremental` appends changed objects and a new cross-reference table to a loaded source; old content is recoverable. Neither operation constitutes secure redaction. `set_metadata` edits the Info dictionary rather than synchronizing an independent XMP packet.

`cargo run --release --example verify -- input.pdf --text` compares page geometry, decoded content, operator round trips and extracted text across a full rewrite without writing over the file.

## Scope

- Encrypted PDFs are currently rejected.
- Direct-page search follows content order, with inferred spaces and line breaks. Search geometry uses horizontal advances and estimated em heights. Scanned images require separate OCR.
- Existing subset fonts can lack glyphs. Supply a different font to `fit-run` or `restyle`. TrueType embedding maps supplied characters individually; no complex-script shaping or bidirectional layout is applied.
- Text boxes wrap new content; arbitrary existing page layouts are not automatically reflowed. Page import copies page resources, not catalog-level forms, outlines or structure trees.
- Raster extraction targets JPEG and common grayscale/RGB images. Unsupported stream payloads can still pass through without decoding.

## License

MIT
