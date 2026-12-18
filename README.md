# PDFWeave

Edit a PDF visually in **Studio**, automate a batch of edits with the **CLI**, or embed the **Rust SDK** in your app. PDFWeave changes the text instructions, images and drawing objects in the PDF. The saved document stays editable and searchable. Only the on-screen preview and PNG export are rasterized.

[Get started](#get-started) · [Studio guide](#studio-guide) · [CLI recipes](#cli) · [Rust SDK](#rust-library) · [Troubleshooting](#troubleshooting) · [Limitations](#scope)

![PDFWeave Studio showing the sample print proof, with 500 copies selected and 850 copies ready to apply in the inspector](docs/studio.png)

## Get started

### Windows x64 package

If you have `pdfweave-0.3.0-windows-x64.zip`, extract it first. Open `pdfweave-studio.exe` and drop the bundled `proof.pdf` into the window. You can also open a PDF from PowerShell in the extracted folder:

```powershell
.\pdfweave-studio.exe .\proof.pdf
.\pdfweave.exe --help
```

### Build from source

Install [stable Rust and Cargo](https://rustup.rs/) and a native linker. On Windows, use the **Desktop development with C++** workload in Visual Studio Build Tools. PDFWeave has its own parser, writer and renderer; you don't need a PDF engine or service.

```powershell
git clone https://github.com/abhishek261007/pdfweave.git
cd pdfweave
cargo build --release --locked
cargo run --release --locked --example proof -- proof.pdf
cargo run --release --locked --manifest-path studio/Cargo.toml -- proof.pdf
```

Already have the source ZIP? Start at `cargo build` in the folder containing `Cargo.toml`. The [proof example](examples/proof.rs) generates the sample shown above. To open your own document, replace `proof.pdf` on the **last** line with its path in quotes.

| Component | Windows build output |
| --- | --- |
| Command line | `target\release\pdfweave.exe` |
| Desktop editor | `studio\target\release\pdfweave-studio.exe` |
| Rust library | Use the [path dependency](#rust-library) below |

On Linux or macOS use `/` in paths and omit `.exe`. Studio is a separate package so library and CLI users can skip the GUI build.

## Studio guide

### Make your first edit

1. Open `proof.pdf` and choose **Objects** above the inspector.
2. Click **500 copies** in the quantity column. The inspector shows text run `#11`.
3. Type `850 copies` in the text box. Leave **Keep original font** selected.
4. Click **Apply changes** or press **Ctrl+Enter**. The page preview refreshes. **Reset** discards a pending edit; **Undo** reverses an applied edit.
5. Click the **Reviewer** field containing `Sam Rivera`, enter a new name and apply.
6. Choose **Save As…** and save to `revised.pdf`. Reopen that file to check the quantity and name. **Export PNG…** saves just the current preview without the selection outline.

**Save As** also applies pending inspector changes. Use a different output filename to keep your original. Finish or reset a pending edit before switching pages, tools or selections.

### Choose the right tool

| Goal | In Studio |
| --- | --- |
| Change a few letters | Choose **Select text**. Drag a rectangle around the letters, enclosing their centers. Check the highlighted glyphs, edit the single-line value and apply. |
| Copy or highlight several lines | Use **Select text**, drag a box, then click **Copy** or **Highlight**. A highlight is an editable PDF annotation. |
| Edit a whole text run | Choose **Objects** and click the text. A run is one PDF text instruction; it may be part of a word or an entire line. **Change style** sets font, size and color. **Fit original width** scales the replacement horizontally. |
| Rewrap an existing paragraph | Click a run with **Objects**, then **Edit paragraph…**. Check the outlined block and run count. **Join lines** turns the detected line breaks into spaces. Edit the text, choose one style, adjust the box and apply. |
| Write in an empty area | Choose **Add text**, drag a box, then type and apply. The resulting text is searchable. **Wrap in box** on an existing run replaces just that run. |
| Move or resize | In **Objects**, drag an object to move it. For exact positions, edit **X** and **Y**. Use **W** and **H** where enabled. Click a number to type it. |
| Replace an image | Click it in **Objects**, then **Choose PNG or JPEG…**. The inspector reports shared uses: replacing the resource affects all uses of that name on this page. Moving one occurrence moves only that occurrence. |
| Edit a shape, comment or field | Click it in **Objects**. Recolor an editable path, change the comment, or set the field value. **Delete object** removes supported objects. |

Text boxes wrap and may shrink to fit, down to 6 units or the requested size if smaller. Neighboring content stays in place. For a paragraph that already has markup, review the separate annotations after reflow: they stay at their old coordinates.

### Word spacing and missing letters

Some PDFs move the text cursor between words instead of storing space characters. Studio shows those gaps as spaces in **Objects**, **Select text** and **Edit paragraph…**. For example, `[(is) -333 (the) -334 (Nyquist)] TJ` reads as `is the Nyquist`. Leave **Keep original font** selected to retain the original spacing and letter positioning around an edit. You can type a new word space even when the font has no space character.

If a PDF embeds only part of a font, a new letter may be missing. In **Objects**, the inspector identifies the first missing character. Choose **Apply with Helvetica** when offered, or **Apply with a .ttf file…** to embed a TrueType font that contains the text. Both change the **whole run** and preserve its size, baseline and color. The new font can change the width. Canceling the file picker or choosing an unusable font leaves the draft available.

Started with **Select text**? For a selection within one run, **Edit full run…** carries the draft into **Objects** at the selected occurrence. Review the whole run before applying. **Undo** restores the previous text and font together.

### Find, replace and highlight

Press **Ctrl+F** or click **Find…**. Enter a case-sensitive phrase and press **Enter**. Studio scans direct page text in the background and starts at the first match on or after the current page, wrapping to the start if needed. **Previous** and **Next** center the active match in orange. Other matches on that page appear in yellow. Closing the bar cancels a scan and clears these temporary marks.

- **Replace** changes the active occurrence and advances to the next match. Leave the replacement empty to delete the matched text.
- **Replace all** edits every matching page in one undo step. If a font cannot encode the new text, the entire change rolls back. To use a different font for a particular run, edit it with **Objects**.
- **Highlight on page** creates saved, editable highlight annotations for all matches on the visible page. Undo removes them together.

After other edits or undo/redo, press **Search** again to refresh the results. Use a more specific phrase if a search exceeds 100,000 matches.

### Make a study pack from a textbook

1. Press **Ctrl+F**, type a topic such as `Nyquist` and press **Enter**.
2. Click **Results** to browse short excerpts. Click a result to center the exact occurrence.
3. Choose **Study pack…** and save a new PDF. Each matching page appears once, in source order, with editable highlights. The linked index lists original page numbers, the first matching excerpt and the number of hits. Bookmarks also jump to each source page.

In Studio, choose **Objects**, click an index row and use **Go to page**. Press **Ctrl+Home** to return to the first index page. The exported PDF retains the source page content and rotation. The index uses Latin fonts and spells out unsupported symbols as Unicode code points. Scanned pages need a text layer to be searchable.

The SDK equivalent is `doc.study_pack("Nyquist")?.save("notes.pdf")?`. If you already have current `search_text` results, `study_pack_from_matches` accepts an ordered subset without repeating the search.

### Organize pages

Click **Deselect** to see **Manage page** in the inspector. Rotate the current page left or right, move it one position earlier or later, duplicate it, or insert a blank page after it. Select **Add text** to start writing on a blank page. **Delete page** is disabled for the last remaining page.

**Append PDF…** adds all pages of another file at the end and jumps to the first imported page. **Save page as…** exports just the current page as a separate editable PDF. It leaves the working document open and does not mark pending document changes as saved. Import and page export copy page resources, not document-level bookmarks or form catalogs.

### Navigation and shortcuts

Click the page number to jump directly to a page. Click the zoom percentage for actual size. Use **Fit page** to show the whole crop.

| Action | Shortcut |
| --- | --- |
| Open / Save As | `Ctrl+O` / `Ctrl+S` |
| Find and replace / close search | `Ctrl+F` or `Ctrl+H` / `Esc` |
| Next / previous match | `F3` / `Shift+F3` |
| Apply inspector changes | `Ctrl+Enter` |
| Undo / Redo | `Ctrl+Z` / `Ctrl+Y` or `Ctrl+Shift+Z` |
| Previous / next page | `Page Up` / `Page Down` |
| First / last page | `Ctrl+Home` / `Ctrl+End` |
| Zoom in / out / fit page | `Ctrl++` / `Ctrl+-` / `Ctrl+0` |
| Deselect / delete a supported object | `Esc` / `Delete` |

When typing, text fields handle their own editing keys. On macOS use Command in place of Ctrl.

## CLI

### Try the sample in PowerShell

Run these commands from the extracted Windows package or the repository root after generating `proof.pdf`:

```powershell
$pw = if (Test-Path .\pdfweave.exe) { ".\pdfweave.exe" } else { ".\target\release\pdfweave.exe" }
& $pw info proof.pdf
& $pw render proof.pdf 1 preview.png 144
& $pw hit-pixel proof.pdf 1 140 270 144
& $pw find proof.pdf "500" 1
& $pw select proof.pdf 1 413 386 27 18
```

The pixel hit identifies **Coastal atlas**. The last command selects **500** without selecting “copies”. Change that selection, fill the form and add a note in one save:

```powershell
& $pw edit proof.pdf revised.pdf replace-selection 1 413 386 27 18 "850" -- fill Reviewer "Jamie Lee" -- note 1 480 325 "Confirm quantity"
& $pw find revised.pdf "850 copies" 1
& $pw fields revised.pdf
& $pw render revised.pdf 1 revised.png 144
& $pw flatten revised.pdf print.pdf
& $pw get-file revised.pdf specifications.csv extracted.csv
```

`revised.pdf` keeps the fields interactive. `print.pdf` flattens their appearances into the page. The CSV attachment is independent of the visible quantity, so `extracted.csv` still contains the original specification.

### Command conventions

- A single edit uses `pdfweave COMMAND IN OUT [ARGS...]`. Run `pdfweave --help` for every command.
- `edit` loads once and runs actions from left to right, separated by `--`. If any action fails, the destination is not written. Later actions see earlier edits, so indices may change.
- CLI pages start at **1**. Runs, annotations, paths, placements and match indices start at **0**. `4..6` includes runs 4 and 5. `replace-one` uses a match index on the specified page.
- `X Y W H` means lower-left corner, width and height in unrotated page coordinates, typically points. `hit-pixel` uses top-left pixels at the supplied render DPI. Use `find`, `runs`, `blocks`, `objects`, `paths` or `annotations` to get the right coordinates and indices.

### Reflow the sample paragraph

The sample paragraph spans runs `4..6`. Remove its old highlight (annotation `2`) before replacing the paragraph:

```powershell
& $pw blocks proof.pdf 1
& $pw annotations proof.pdf 1
& $pw edit proof.pdf rewrapped.pdf remove-note 1 2 -- reflow 1 4 6 50 487 488 78 13 "Check the revised labels at full size. Keep the map key visible when the sheet is folded."
```

### Recipes for your own documents

Each example below starts from its input file. Replace the filenames, numbers and text with values from your own document. Use the `$pw` variable set above.

```powershell
# Find a word across all pages, or inspect runs on page 1
& $pw find input.pdf "Draft"
& $pw study-pack input.pdf topic.pdf "Nyquist"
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

# Add a checkbox, fill a text field, or attach a supporting file
& $pw add-checkbox input.pdf output.pdf 1 Approved 72 100 16 16 false
& $pw fields input.pdf
& $pw fill input.pdf output.pdf Reviewer "Jamie Lee"
& $pw attach input.pdf output.pdf notes.csv .\notes.csv

# List image names and placements, then move a single placed object
& $pw images input.pdf 1
& $pw objects input.pdf 1
& $pw position input.pdf output.pdf 1 0 72 360 144 100

# Combine pages, or use page 2 as a translucent background on page 1
& $pw extract input.pdf output.pdf "3,1,4"
& $pw merge a.pdf combined.pdf b.pdf c.pdf
& $pw stamp input.pdf output.pdf 1 2 72 72 150 200 0.3 background

# Append a revision, preserving the original file as a byte prefix
& $pw --incremental add-text input.pdf output.pdf 1 72 720 14 "Reviewed"
```

## Rust library

The SDK uses `#![forbid(unsafe_code)]`. Add a path dependency in a neighboring crate's `Cargo.toml`:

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

Use `hit_test_pixel(page, &preview.viewport, x, y)` for a single click. `Hit::index` is the run index for text, the placement occurrence for images and forms, or the relevant annotation/path index. For a drag, `text_selection(page, rect)` returns `None` or a `TextSelection` with the selected text, glyph quads, enclosing run range and `replaceable` flag. Draw the quads for an exact overlay. A rectangle uses glyph centers, keeping multi-character ligatures together. Refresh indices and geometry after an edit.

`TextRun::text` and `TextSelection::text` include inferred word spaces. `GlyphRun::glyphs` and selection quads correspond to actual PDF character codes. For one contiguous fragment within one run, `TextSelection::run_bytes` gives the UTF-8 byte range in that run's text. Use this range rather than counting glyphs. Phrase searches can cross an inferred space when the match begins and ends on actual glyphs.

The interpreter uses `tiny-skia` for CPU rasterization. `RenderedPage::rgba` is opaque, in top-down row order, with four bytes per pixel. Rendering defaults to visible annotations and widgets; `render_page_with_options` can hide them. Inspect `RenderedPage::warnings` for omissions and substitutions. A render is limited to 24 million pixels and 16,384 pixels per axis. Reduce the DPI for large pages.

### Choosing an edit

| Goal | API | Behavior |
| --- | --- | --- |
| Find a phrase | `find_text` / `search_text` | Literal, case-sensitive matches. Results include run ranges, occurrence indices and page-space quadrilaterals. |
| Keep the original font | `replace_text` / `replace_text_occurrence` | Preserves later pen positions. Long replacements can overlap nearby content. |
| Handle a missing character | `missing_text_glyph` / `replace_text_run_with_font` | Check `doc.missing_text_glyph(page, &run.font, text)?` before editing. Use `font.can_encode(doc, text)` to check a candidate, then switch the run's font while retaining its size and colors. |
| Change font, size or color | `replace_text_run_styled` | Rewrites one entire run, restoring the previous text state afterwards. |
| Keep the old width | `replace_text_run_fitted` | Adjusts horizontal scaling for one run. |
| Edit part of a line | `replace_selected_text` / `highlight_selection` | Targets the glyphs in a page-space rectangle, including parts of `TJ` arrays. |
| Rewrap a paragraph | `text_blocks` / `reflow_text` | Removes the selected original shows and lays out new searchable text; overflow fails atomically. |
| Edit a shape | `vector_paths` / `transform_path` / `recolor_path` / `delete_path` | Works on individual supported paths, with separate indices from XObjects. |
| Edit a reusable drawing | `extract_form_text` / `replace_form_text` | Targets a single directly placed Form XObject. |
| Fill interactive forms | `form_fields` / `set_field_value` / `flatten_forms` | Inspect fields, update values and appearances, or bake supported widgets into page content. |
| Organize pages | `rotate_page` / `duplicate_page` / `extract_pages` / `append_document` | Edit page order and geometry or combine documents. |
| Add navigation or attachments | `set_bookmarks` / `attach_file` / `attachment_data` | Update the outline or store and retrieve embedded files. |
| Make a lower-level edit | `operations` / `set_operations` | Read and rewrite a page's operator list. `get` / `get_mut` expose raw objects by `ObjId`. |

### Saving and verification

`save` writes the reachable objects to a new PDF, dropping old revisions and unreferenced objects. `save_incremental` appends changed objects and a new cross-reference table to a loaded source; old content is recoverable. Neither operation constitutes secure redaction. `set_metadata` edits the Info dictionary rather than synchronizing an independent XMP packet.

The parser handles classic cross-reference tables, cross-reference streams, hybrid PDFs, compressed objects and incremental revisions. It decodes Flate, LZW, ASCII85, ASCIIHex and RunLength streams with output limits. Use `parse_content` and `encode_content` for individual operator sequences.

From the repository root:

```powershell
cargo test --locked
cargo test --locked --manifest-path studio/Cargo.toml
cargo run --release --locked --example verify -- proof.pdf --text
```

The [verification example](examples/verify.rs) compares page media boxes, rotation, decoded content, operator round trips and extracted text across an in-memory full rewrite. It does not overwrite the input. To check a specific edit, reopen the output, search for the new text and compare previews at the same DPI.

To build the Windows x64 and source ZIPs from a clean Git checkout, use PowerShell 7.3+ and the Windows x64 MSVC Rust toolchain. Run `pwsh -File .\scripts\package-windows.ps1`. The packages and SHA-256 checksums go in `dist\`.

## Troubleshooting

| Symptom | What to do |
| --- | --- |
| Clicking a word selects an image or a highlight | Try **Select text** to reach the direct page text under an annotation. Check `pdfweave text input.pdf 1`. A scanned page may have no text layer. |
| A selection only offers Copy and Highlight | Draw a narrower box around a single continuous line. For several lines, choose **Objects → Edit paragraph…**. |
| The font can't encode a replacement | Use the [font choices in the inspector](#word-spacing-and-missing-letters) or supply a suitable `.ttf` to `restyle`, `fit-run` or `reflow`. |
| An earlier edit joined the words | Use **Undo** or reopen the original and redo the edit. A saved line that has lost both its spaces and its positioning information needs the word boundaries restored manually. |
| New text overlaps the next word | Following glyphs keep their positions. Select a whole run and use **Fit original width**, or reflow the paragraph. |
| The text won't fit the box | Increase **W** or **H**, reduce the size or shorten the text. The CLI `reflow` command requires the specified size to fit. |
| Page navigation or PNG export is disabled | Apply or reset the inspector edit, then wait for the current preview to finish. |
| Studio shows a preview warning | Click the warning count for details. A missing local font can change the preview. Check the saved PDF in another viewer for print-sensitive work. |
| Preview exceeds the size limit | Lower the render DPI, e.g. `pdfweave render input.pdf 1 preview.png 72`. |

## Scope

- Encrypted PDFs are currently rejected.
- Direct-page search follows content order. Word gaps are estimated from positioning and font metrics; unusual letter spacing can be ambiguous. A positioned gap represents one word boundary, regardless of its width. Search geometry uses horizontal advances and estimated em heights. Scanned images require separate OCR.
- Existing subset fonts can lack glyphs. Supply a different font to `fit-run` or `restyle`. TrueType embedding maps supplied characters individually; no complex-script shaping or bidirectional layout is applied.
- Text block boundaries are inferred. Reflow targets a chosen range and box, with a supplied style. It does not shift neighboring objects or paginate automatically. Page import copies page resources, not catalog-level forms, outlines or structure trees.
- Previews approximate device and ICC colors and may substitute local fonts. Recognized process inks in DeviceN and Separation spaces are supported, including indexed palettes. Custom spot-color transforms, shadings, patterns, graphics-state soft masks and some transparency groups are not fully rendered. Selection uses glyph advance boxes, transformed placement footprints and path geometry; transparent pixels and arbitrary clipping can affect visibility. Forms are selected as one placement.
- Raster extraction targets JPEG and common grayscale/RGB images. Unsupported stream payloads can still pass through without decoding.

## License

MIT
