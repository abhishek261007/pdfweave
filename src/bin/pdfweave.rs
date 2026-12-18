#![forbid(unsafe_code)]

use pdfweave::{Color, Document, Error, Font, Rect, Result, TextBoxStyle, TextStyle};
use std::{env, fs, process::ExitCode, str::FromStr};

const HELP: &str = "\
pdfweave [--incremental] COMMAND ...

Inspect or export:
  info IN                   fields IN                 attachments IN
  text IN PAGE              runs IN PAGE              find IN QUERY [PAGE]
  objects IN PAGE           images IN PAGE            annotations IN PAGE
  get-image IN PAGE NAME OUT                          get-file IN NAME OUT
  form-text IN PAGE OCCURRENCE
  render IN PAGE OUT.png [DPI]                        blocks IN PAGE
  hit IN PAGE X Y           hit-pixel IN PAGE X Y DPI
  select IN PAGE X Y W H    paths IN PAGE

Create or edit:
  create OUT TEXT
  COMMAND IN OUT [ARGS...]
  edit IN OUT COMMAND [ARGS...] -- COMMAND [ARGS...] ...

Text:
  replace PAGE FIND NEW     replace-all FIND NEW      highlight PAGE FIND
  replace-one PAGE INDEX FIND NEW                     replace-run PAGE RUN TEXT
  replace-selection PAGE X Y W H TEXT                 highlight-selection PAGE X Y W H
  move-run PAGE RUN DX DY   restyle PAGE RUN SIZE TEXT [FONT.ttf]
  fit-run PAGE RUN SIZE TEXT [FONT.ttf]
  add-text PAGE X Y SIZE TEXT [FONT.ttf]
  text-box PAGE X Y W H SIZE TEXT [FONT.ttf]
  reflow PAGE FIRST END X Y W H SIZE TEXT [FONT.ttf]
  replace-form PAGE OCCURRENCE FIND NEW
Pages and objects:
  rotate PAGE DEGREES       crop PAGE X Y W H         extract PAGES
  study-pack PHRASE         create a new PDF (no --incremental)
  move-page FROM TO         remove-page PAGE          duplicate-page PAGE
  merge OTHER...            stamp PAGE SOURCE X Y W H OPACITY [background]
  position PAGE OCCURRENCE X Y W H                    delete-object PAGE OCCURRENCE
  add-image PAGE X Y W H FILE                         replace-image PAGE NAME FILE
  move-path PAGE INDEX DX DY                          delete-path PAGE INDEX
  color-path PAGE INDEX RED GREEN BLUE
Forms, notes and files:
  add-field PAGE NAME X Y W H VALUE                   fill NAME VALUE
  add-checkbox PAGE NAME X Y W H true|false           flatten
  note PAGE X Y TEXT        edit-note PAGE INDEX TEXT remove-note PAGE INDEX
  position-note PAGE INDEX X Y W H
  attach NAME FILE          detach NAME               metadata KEY VALUE
  rewrite

Pages start at 1; lists use commas (3,1,4). Other indices start at 0.
Reflow END is exclusive. Colors use 0..255. Render defaults to 144 DPI.
Positions are unrotated page coordinates, normally from the bottom left.
hit-pixel uses top-left pixels at the supplied render DPI.
--incremental retains the original bytes and all earlier revisions.";

fn number<T: FromStr>(s: &str) -> Result<T> {
    s.parse()
        .map_err(|_| Error::Invalid(format!("invalid number: {s}")))
}

fn page(s: &str) -> Result<usize> {
    number::<usize>(s)?
        .checked_sub(1)
        .ok_or_else(|| Error::Invalid("page numbers start at 1".into()))
}

fn rect(x: &str, y: &str, w: &str, h: &str) -> Result<Rect> {
    Ok(Rect::new(number(x)?, number(y)?, number(w)?, number(h)?))
}

fn usage() -> Error {
    Error::Invalid(format!("incorrect arguments\n\n{HELP}"))
}

fn require_matches(count: usize) -> Result<()> {
    if count == 0 {
        return Err(Error::Invalid("no matching text; no output written".into()));
    }
    Ok(())
}

fn text_style(doc: &mut Document, size: &str, text: &str, files: &[String]) -> Result<TextStyle> {
    let size = number(size)?;
    let font = match files {
        [] => Font::Helvetica,
        [path] => doc.embed_ttf(&fs::read(path)?, text)?,
        _ => return Err(usage()),
    };
    Ok(TextStyle::new(font, size))
}

fn apply(doc: &mut Document, cmd: &str, args: &[String], incremental: bool) -> Result<()> {
    match (cmd, args) {
        ("rewrite", []) => (),
        ("replace", [p, find, new]) => require_matches(doc.replace_text(page(p)?, find, new)?)?,
        ("replace-all", [find, new]) => require_matches(doc.replace_text_all(find, new)?)?,
        ("replace-one", [p, i, find, new]) => require_matches(usize::from(
            doc.replace_text_occurrence(page(p)?, find, new, number(i)?)?,
        ))?,
        ("replace-run", [p, i, text]) => doc.replace_text_run(page(p)?, number(i)?, text)?,
        ("replace-selection", [p, x, y, w, h, text]) => require_matches(usize::from(
            doc.replace_selected_text(page(p)?, rect(x, y, w, h)?, text)?,
        ))?,
        ("highlight-selection", [p, x, y, w, h]) => require_matches(usize::from(
            doc.highlight_selection(page(p)?, rect(x, y, w, h)?, Color::YELLOW)?,
        ))?,
        ("move-run", [p, i, dx, dy]) => {
            doc.move_text_run(page(p)?, number(i)?, number(dx)?, number(dy)?)?
        }
        ("restyle" | "fit-run", [p, i, size, text, files @ ..]) => {
            let style = text_style(doc, size, text, files)?;
            if cmd == "fit-run" {
                doc.replace_text_run_fitted(page(p)?, number(i)?, text, style)?;
            } else {
                doc.replace_text_run_styled(page(p)?, number(i)?, text, style)?;
            }
        }
        ("replace-form", [p, i, find, new]) => {
            require_matches(doc.replace_form_text(page(p)?, number(i)?, find, new)?)?
        }
        ("highlight", [p, find]) => {
            require_matches(doc.highlight_text(page(p)?, find, Color::YELLOW)?)?
        }
        ("add-text", [p, x, y, size, text, files @ ..]) => {
            let style = text_style(doc, size, text, files)?;
            doc.draw_text_styled(page(p)?, text, number(x)?, number(y)?, style)?;
        }
        ("text-box", [p, x, y, w, h, size, text, files @ ..]) => {
            let style = text_style(doc, size, text, files)?;
            doc.draw_text_box(page(p)?, text, rect(x, y, w, h)?, TextBoxStyle::new(style))?;
        }
        ("reflow", [p, first, end, x, y, w, h, size, text, files @ ..]) => {
            let style = text_style(doc, size, text, files)?;
            doc.reflow_text(
                page(p)?,
                number(first)?..number(end)?,
                text,
                rect(x, y, w, h)?,
                TextBoxStyle::new(style),
            )?;
        }
        ("move-path", [p, i, dx, dy]) => doc.transform_path(
            page(p)?,
            number(i)?,
            [1., 0., 0., 1., number(dx)?, number(dy)?],
        )?,
        ("color-path", [p, i, r, g, b]) => doc.recolor_path(
            page(p)?,
            number(i)?,
            Color::rgb8(number(r)?, number(g)?, number(b)?),
        )?,
        ("delete-path", [p, i]) => doc.delete_path(page(p)?, number(i)?)?,
        ("position", [p, i, x, y, w, h]) => {
            doc.set_placement_bounds(page(p)?, number(i)?, rect(x, y, w, h)?)?
        }
        ("delete-object", [p, i]) => doc.delete_placement(page(p)?, number(i)?)?,
        ("rotate", [p, degrees]) => doc.rotate_page(page(p)?, number(degrees)?)?,
        ("crop", [p, x, y, w, h]) => doc.set_crop_box(page(p)?, rect(x, y, w, h)?)?,
        ("study-pack", [needle]) if !incremental => *doc = doc.study_pack(needle)?,
        ("extract", [indices]) if !incremental => {
            let pages = indices.split(',').map(page).collect::<Result<Vec<_>>>()?;
            *doc = doc.extract_pages(&pages)?;
        }
        ("move-page", [from, to]) => doc.move_page(page(from)?, page(to)?)?,
        ("remove-page", [p]) => doc.remove_page(page(p)?)?,
        ("duplicate-page", [p]) => {
            doc.duplicate_page(page(p)?)?;
        }
        ("merge", files) if !files.is_empty() => {
            for file in files {
                doc.append_document(&Document::load(file)?)?;
            }
        }
        ("stamp", [p, source, x, y, w, h, opacity, options @ ..]) => {
            let background = match options {
                [] => false,
                [s] if s == "background" => true,
                _ => return Err(usage()),
            };
            doc.stamp_page(
                page(p)?,
                page(source)?,
                rect(x, y, w, h)?,
                number(opacity)?,
                background,
            )?;
        }
        ("add-image", [p, x, y, w, h, file]) => {
            doc.draw_image(page(p)?, &fs::read(file)?, rect(x, y, w, h)?)?;
        }
        ("replace-image", [p, name, file]) => {
            doc.replace_image(page(p)?, name, &fs::read(file)?)?
        }
        ("fill", [name, value]) => doc.set_field_value(name, value)?,
        ("add-field", [p, name, x, y, w, h, value]) => {
            doc.add_text_field(page(p)?, name, rect(x, y, w, h)?, value)?;
        }
        ("add-checkbox", [p, name, x, y, w, h, checked]) => {
            let value = checked
                .parse()
                .map_err(|_| Error::Invalid("expected true or false".into()))?;
            doc.add_checkbox(page(p)?, name, rect(x, y, w, h)?, value)?;
        }
        ("flatten", []) => {
            doc.flatten_forms()?;
        }
        ("note", [p, x, y, text]) => {
            doc.add_sticky_note(page(p)?, Rect::new(number(x)?, number(y)?, 20., 20.), text)?;
        }
        ("edit-note", [p, i, text]) => doc.set_annotation_contents(page(p)?, number(i)?, text)?,
        ("position-note", [p, i, x, y, w, h]) => {
            doc.set_annotation_bounds(page(p)?, number(i)?, rect(x, y, w, h)?)?
        }
        ("remove-note", [p, i]) => {
            doc.remove_annotation(page(p)?, number(i)?)?;
        }
        ("attach", [name, path]) => doc.attach_file(name, &fs::read(path)?)?,
        ("detach", [name]) => {
            if !doc.remove_attachment(name)? {
                return Err(Error::Invalid(format!("attachment {name:?} not found")));
            }
        }
        ("metadata", [key, value]) => doc.set_metadata(key, value)?,
        _ => return Err(usage()),
    }
    Ok(())
}

fn run() -> Result<()> {
    let args: Vec<_> = env::args().skip(1).collect();
    let incremental = args.first().is_some_and(|s| s == "--incremental");
    let Some((command, args)) = args[usize::from(incremental)..].split_first() else {
        println!("{HELP}");
        return Ok(());
    };
    let cmd = command.as_str();
    if matches!(cmd, "help" | "--help" | "-h") {
        println!("{HELP}");
        return Ok(());
    }
    if matches!(cmd, "--version" | "-V") {
        println!("pdfweave {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if cmd == "create" && !incremental {
        let [out, text] = args else {
            return Err(usage());
        };
        let mut doc = Document::new();
        doc.add_page(612., 792.)?;
        doc.draw_text(0, text, 72., 720., 18.)?;
        return doc.save(out);
    }
    let (input, args) = args.split_first().ok_or_else(usage)?;
    let mut doc = Document::load(input)?;
    match (cmd, args) {
        ("info", []) => {
            println!(
                "PDF {}\nPages: {}\nObjects: {}",
                doc.version(),
                doc.page_count()?,
                doc.objects().len()
            );
            for key in ["Title", "Author", "Creator", "Producer"] {
                if let Some(value) = doc.metadata(key)? {
                    println!("{key}: {value}");
                }
            }
            return Ok(());
        }
        ("text", [p]) => {
            println!("{}", doc.extract_text(page(p)?)?);
            return Ok(());
        }
        ("render", [p, out, options @ ..]) => {
            let dpi = match options {
                [] => 144.,
                [dpi] => number(dpi)?,
                _ => return Err(usage()),
            };
            let rendered = doc.render_page(page(p)?, dpi)?;
            rendered.save_png(out)?;
            for message in rendered.warnings {
                eprintln!("preview: {message}");
            }
            println!(
                "{}x{} at {dpi} DPI",
                rendered.viewport.width, rendered.viewport.height
            );
            return Ok(());
        }
        ("hit" | "hit-pixel", [p, x, y, options @ ..]) => {
            let (p, x, y) = (page(p)?, number(x)?, number(y)?);
            let hit = match (cmd, options) {
                ("hit", []) => doc.hit_test(p, x, y)?,
                ("hit-pixel", [dpi]) => {
                    doc.hit_test_pixel(p, &doc.viewport(p, number(dpi)?)?, x, y)?
                }
                _ => return Err(usage()),
            };
            if let Some(hit) = hit {
                let r = hit.bounds;
                println!(
                    "{:?} {} x={:.2} y={:.2} w={:.2} h={:.2} {:?}",
                    hit.kind,
                    hit.index,
                    r.x,
                    r.y,
                    r.width,
                    r.height,
                    hit.text.as_deref().unwrap_or_default()
                );
            } else {
                println!("No hit");
            }
            return Ok(());
        }
        ("select", [p, x, y, w, h]) => {
            println!("{}", doc.select_text(page(p)?, rect(x, y, w, h)?)?);
            return Ok(());
        }
        ("blocks", [p]) => {
            for block in doc.text_blocks(page(p)?)? {
                let r = block.bounds;
                println!(
                    "runs={:?} x={:.2} y={:.2} w={:.2} h={:.2} {:?}",
                    block.runs, r.x, r.y, r.width, r.height, block.text
                );
            }
            return Ok(());
        }
        ("paths", [p]) => {
            for path in doc.vector_paths(page(p)?)? {
                let r = path.bounds;
                println!(
                    "{} op={} x={:.2} y={:.2} w={:.2} h={:.2}",
                    path.index, path.operation_index, r.x, r.y, r.width, r.height
                );
            }
            return Ok(());
        }
        ("form-text", [p, i]) => {
            println!("{}", doc.extract_form_text(page(p)?, number(i)?)?);
            return Ok(());
        }
        ("runs", [p]) => {
            for (index, run) in doc.text_runs(page(p)?)?.into_iter().enumerate() {
                println!(
                    "{index} /{} {:.2}pt ({:.2}, {:.2}) {:?}",
                    String::from_utf8_lossy(&run.font),
                    run.font_size,
                    run.x,
                    run.y,
                    run.text
                );
            }
            return Ok(());
        }
        ("find", [needle, pages @ ..]) => {
            let range = match pages {
                [] => 0..doc.page_count()?,
                [p] => {
                    let index = page(p)?;
                    index..index + 1
                }
                _ => return Err(usage()),
            };
            for page in range {
                for hit in doc.find_text(page, needle)? {
                    let r = hit.bounds;
                    println!(
                        "page={} match={} runs={:?} x={:.2} y={:.2} w={:.2} h={:.2}",
                        page + 1,
                        hit.occurrence,
                        hit.runs,
                        r.x,
                        r.y,
                        r.width,
                        r.height
                    );
                }
            }
            return Ok(());
        }
        ("fields", []) => {
            for field in doc.form_fields()? {
                let options = if field.options.is_empty() {
                    String::new()
                } else {
                    format!(" options={:?}", field.options)
                };
                println!(
                    "{:?} {:?} value={:?}{options}",
                    field.name,
                    field.kind,
                    field.value.as_deref().unwrap_or_default()
                );
            }
            return Ok(());
        }
        ("annotations", [p]) => {
            for item in doc.annotations(page(p)?)? {
                let r = item.bounds;
                println!(
                    "{} {} x={:.2} y={:.2} w={:.2} h={:.2} {:?}",
                    item.index,
                    item.subtype,
                    r.x,
                    r.y,
                    r.width,
                    r.height,
                    item.contents.as_deref().unwrap_or_default()
                );
            }
            return Ok(());
        }
        ("attachments", []) => {
            for item in doc.attachments()? {
                let size = item
                    .size
                    .map_or_else(|| "size unknown".to_string(), |n| format!("{n} bytes"));
                println!("{:?} {size}", item.name);
            }
            return Ok(());
        }
        ("images", [p]) => {
            for image in doc.images(page(p)?)? {
                println!(
                    "{} {}x{}",
                    String::from_utf8_lossy(&image.name),
                    image.width,
                    image.height
                );
            }
            return Ok(());
        }
        ("get-image", [p, name, out]) => {
            fs::write(out, doc.extract_image(page(p)?, name)?.data)?;
            return Ok(());
        }
        ("get-file", [name, out]) => {
            fs::write(out, doc.attachment_data(name)?)?;
            return Ok(());
        }
        ("objects", [p]) => {
            for item in doc.placements(page(p)?)? {
                let r = item.bounds;
                println!(
                    "{} {:?} /{} x={:.2} y={:.2} w={:.2} h={:.2}",
                    item.occurrence,
                    item.kind,
                    String::from_utf8_lossy(&item.name),
                    r.x,
                    r.y,
                    r.width,
                    r.height
                );
            }
            return Ok(());
        }
        _ => {}
    }
    let (out, args) = args.split_first().ok_or_else(usage)?;
    // This process owns the in-memory document. Publish it only after every
    // action succeeds, even when the destination is also the source.
    if cmd == "edit" {
        for (i, action) in args.split(|s| s == "--").enumerate() {
            let (name, params) = action.split_first().ok_or_else(usage)?;
            apply(&mut doc, name, params, incremental)
                .map_err(|e| Error::Invalid(format!("step {} ({name}): {e}", i + 1)))?;
        }
    } else {
        apply(&mut doc, cmd, args, incremental)?;
    }
    if incremental {
        doc.save_incremental(out)
    } else {
        doc.save(out)
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("pdfweave: {e}");
            ExitCode::FAILURE
        }
    }
}
