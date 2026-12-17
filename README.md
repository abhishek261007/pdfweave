# PDFWeave

PDFWeave is a native Rust PDF editing SDK, command-line tool and desktop editor. Replacements change the text-showing instructions themselves. Pages, text, and vector drawings stay editable. The SDK uses `#![forbid(unsafe_code)]` and has its own PDF parser, writer and page interpreter. Only previews are rasterized.

## Quick start

From the directory containing `Cargo.toml`, with a current stable Rust toolchain:

```powershell
cargo build --release --locked
cargo test --locked
cargo run --release --example proof -- proof.pdf
cargo run --release --locked --manifest-path studio/Cargo.toml -- proof.pdf
```

On Windows the CLI is `target\release\pdfweave.exe` and the desktop application is `studio\target\release\pdfweave-studio.exe`. On Linux or macOS omit `.exe`. Studio is a separate Cargo package so projects using the SDK do not build the GUI. In the Windows release archive, open `pdfweave-studio.exe` or run `.\pdfweave.exe --help` from the extracted directory.

The [proof example](examples/proof.rs) creates a print proof with a measured paragraph, two interactive fields, a bookmark and an embedded CSV. It then reopens the PDF, replaces a word, highlights a phrase and fills both fields. Try these commands on the result:

```powershell
$pw = if (Test-Path .\pdfweave.exe) { ".\pdfweave.exe" } else { ".\target\release\pdfweave.exe" }
& $pw find proof.pdf "Coastal atlas"
& $pw render proof.pdf 1 preview.png 144
& $pw hit-pixel proof.pdf 1 140 270 144
& $pw select proof.pdf 1 45 625 340 60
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
- Preview pages as RGBA or PNG. Map pixels to unrotated page coordinates through cropping, page rotation and `/UserUnit`.
- Pick text, annotations, images, forms and paths in painting order. Select individual glyphs, replace a selection or highlight just that region.
- Detect candidate text blocks and rewrap a chosen range of horizontal runs in a measured rectangle.
- Inspect, transform, recolor and delete supported vector paths.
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

Pages start at **1** in the CLI. Run, annotation, path, placement and match indices start at **0**. Coordinates are unrotated page units, typically points from the bottom left. `hit-pixel` instead takes top-left pixel coordinates and the same DPI as the preview. Run `pdfweave --help` for all commands.

```powershell
# Find a word across all pages, or inspect runs on page 1
& $pw find input.pdf "Draft"
& $pw runs input.pdf 1
& $pw replace-all input.pdf output.pdf "Draft" "Final"
& $pw replace-one input.pdf output.pdf 1 0 "Draft" "Final"

# Change an entire run's font and fit its existing width
& $pw fit-run input.pdf output.pdf 1 0 16 "Revised title" C:\Windows\Fonts\arial.ttf
& $pw text-box input.pdf output.pdf 1 54 620 360 90 12 "A paragraph to wrap."

# Select an occurrence by geometry, even if the text occurs twice
& $pw select input.pdf 1 72 700 80 20
& $pw replace-selection input.pdf output.pdf 1 72 700 80 20 "Approved"
& $pw highlight-selection input.pdf marked.pdf 1 72 700 80 20

# Inspect run ranges, then reflow runs 3, 4 and 5 (end is exclusive)
& $pw blocks input.pdf 1
& $pw reflow input.pdf output.pdf 1 3 6 50 490 460 75 12 "New paragraph."

# Move one painted vector path, then change its color (8-bit RGB)
& $pw paths input.pdf 1
& $pw edit input.pdf output.pdf move-path 1 0 12 4 -- color-path 1 0 0 104 98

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

### Preview and edit a selection

```rust
use pdfweave::{Document, Rect, Result};

fn revise(doc: &mut Document, drag_in_pixels: Rect) -> Result<()> {
    let preview = doc.render_page(0, 144.)?;
    let rect = preview.viewport.pixels_to_rect(drag_in_pixels);
    println!("Selected: {}", doc.select_text(0, rect)?);
    if doc.replace_selected_text(0, rect, "Approved")? {
        doc.save("approved.pdf")?;
        doc.render_page(0, 144.)?.save_png("approved.png")?;
    }
    Ok(())
}
```

Use `hit_test_pixel(page, &preview.viewport, x, y)` for a single click. `Hit::index` is the run index for text, the placement occurrence for images and forms, or the relevant annotation/path index. Refresh indices and geometry after an edit. A selection rectangle uses glyph centers, keeping multi-character ligatures together. A replacement must be one contiguous line; for a paragraph, choose a `text_blocks` range and use `reflow_text`.

The interpreter uses `tiny-skia` for CPU rasterization. `RenderedPage::rgba` is opaque, in top-down row order, with four bytes per pixel. Rendering defaults to visible annotations and widgets; `render_page_with_options` can hide them. Inspect `RenderedPage::warnings` for omissions and substitutions. A render is limited to 24 million pixels and 16,384 pixels per axis. Reduce the DPI for large pages.

### Choosing an edit

| Goal | API | Behavior |
| --- | --- | --- |
| Find a phrase | `find_text` / `search_text` | Literal, case-sensitive matches. Results include run ranges, occurrence indices and page-space quadrilaterals. |
| Keep the original font | `replace_text` / `replace_text_occurrence` | Preserves later pen positions. Long replacements can overlap nearby content. |
| Change font, size or color | `replace_text_run_styled` | Rewrites one entire run, restoring the previous text state afterwards. |
| Keep the old width | `replace_text_run_fitted` | Adjusts horizontal scaling for one run. |
| Edit part of a line | `replace_selected_text` / `highlight_selection` | Targets the glyphs in a page-space rectangle, including parts of `TJ` arrays. |
| Rewrap a paragraph | `text_blocks` / `reflow_text` | Removes the selected original shows and lays out new searchable text; overflow fails atomically. |
| Edit a shape | `vector_paths` / `transform_path` / `recolor_path` / `delete_path` | Works on individual supported paths, with separate indices from XObjects. |
| Edit a reusable drawing | `extract_form_text` / `replace_form_text` | Targets a single directly placed Form XObject. |
| Make a lower-level edit | `operations` / `set_operations` | Read and rewrite a page's operator list. `get` / `get_mut` expose raw objects by `ObjId`. |

### Saving and verification

`save` writes the reachable objects to a new PDF, dropping old revisions and unreferenced objects. `save_incremental` appends changed objects and a new cross-reference table to a loaded source; old content is recoverable. Neither operation constitutes secure redaction. `set_metadata` edits the Info dictionary rather than synchronizing an independent XMP packet.

`cargo run --release --example verify -- input.pdf --text` compares page geometry, decoded content, operator round trips and extracted text across a full rewrite without writing over the file.

## Scope

- Encrypted PDFs are currently rejected.
- Direct-page search follows content order, with inferred spaces and line breaks. Search geometry uses horizontal advances and estimated em heights. Scanned images require separate OCR.
- Existing subset fonts can lack glyphs. Supply a different font to `fit-run` or `restyle`. TrueType embedding maps supplied characters individually; no complex-script shaping or bidirectional layout is applied.
- Text block boundaries are inferred. Reflow targets a chosen range and box, with a supplied style. It does not shift neighboring objects or paginate automatically. Page import copies page resources, not catalog-level forms, outlines or structure trees.
- Previews approximate device and ICC colors and may substitute local fonts. Shadings, patterns, graphics-state soft masks and some transparency groups are not fully rendered. Selection uses glyph advance boxes, transformed placement footprints and path geometry; transparent pixels and arbitrary clipping can affect visibility. Forms are selected as one placement.
- Raster extraction targets JPEG and common grayscale/RGB images. Unsupported stream payloads can still pass through without decoding.

## License

MIT
