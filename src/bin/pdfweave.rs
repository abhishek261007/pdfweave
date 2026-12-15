#![forbid(unsafe_code)]

use pdfweave::{Document, Error, Rect, Result};
use std::{env, process::ExitCode, str::FromStr};

const HELP: &str = "\
pdfweave [--incremental] COMMAND ...

  info           IN
  text           IN PAGE
  runs           IN PAGE
  objects        IN PAGE
  create         OUT TEXT
  rewrite        IN OUT
  replace        IN OUT PAGE FIND REPLACEMENT
  add-text       IN OUT PAGE X Y SIZE TEXT
  position       IN OUT PAGE OCCURRENCE X Y WIDTH HEIGHT
  delete-object  IN OUT PAGE OCCURRENCE
  rotate         IN OUT PAGE DEGREES
  crop           IN OUT PAGE X Y WIDTH HEIGHT
  extract        IN OUT PAGES
  merge          IN OUT OTHER...
  metadata       IN OUT KEY VALUE

PAGE is 1-based. PAGES is a comma-separated list such as 3,1,4.
Object occurrence numbers start at 0. Coordinates are unrotated PDF points.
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

fn run() -> Result<()> {
    let args: Vec<_> = env::args().skip(1).collect();
    let incremental = args.first().is_some_and(|s| s == "--incremental");
    let Some((command, args)) = args[usize::from(incremental)..].split_first() else {
        println!("{HELP}");
        return Ok(());
    };
    let usage = || Error::Invalid(format!("incorrect arguments\n\n{HELP}"));
    let cmd = command.as_str();
    if matches!(cmd, "help" | "--help" | "-h") {
        println!("{HELP}");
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
        ("runs", [p]) => {
            for run in doc.text_runs(page(p)?)? {
                println!("{run:?}");
            }
            return Ok(());
        }
        ("objects", [p]) => {
            for item in doc.placements(page(p)?)? {
                println!(
                    "{} {:?} /{} {:?}",
                    item.occurrence,
                    item.kind,
                    String::from_utf8_lossy(&item.name),
                    item.bounds
                );
            }
            return Ok(());
        }
        _ => {}
    }
    let (out, args) = args.split_first().ok_or_else(usage)?;
    match (cmd, args) {
        ("rewrite", []) => (),
        ("replace", [p, find, replacement]) => {
            let count = doc.replace_text(page(p)?, find, replacement)?;
            if count == 0 {
                return Err(Error::Invalid("no matching text; no output written".into()));
            }
            eprintln!("{count} replacement(s)");
        }
        ("add-text", [p, x, y, size, text]) => {
            doc.draw_text(page(p)?, text, number(x)?, number(y)?, number(size)?)?
        }
        ("position", [p, i, x, y, w, h]) => {
            doc.set_placement_bounds(page(p)?, number(i)?, rect(x, y, w, h)?)?
        }
        ("delete-object", [p, i]) => doc.delete_placement(page(p)?, number(i)?)?,
        ("rotate", [p, degrees]) => doc.rotate_page(page(p)?, number(degrees)?)?,
        ("crop", [p, x, y, w, h]) => doc.set_crop_box(page(p)?, rect(x, y, w, h)?)?,
        ("extract", [indices]) if !incremental => {
            let pages = indices.split(',').map(page).collect::<Result<Vec<_>>>()?;
            doc = doc.extract_pages(&pages)?;
        }
        ("merge", files) if !files.is_empty() => {
            for file in files {
                doc.append_document(&Document::load(file)?)?;
            }
        }
        ("metadata", [key, value]) => doc.set_metadata(key, value)?,
        _ => return Err(usage()),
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
