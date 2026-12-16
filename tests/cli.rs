use pdfweave::{Document, Result};
use std::{fs, process::Command};

#[test]
fn batch_saves_once_and_never_clobbers_input_on_failed_late_step() -> Result<()> {
    let path = std::env::temp_dir().join(format!("pdfweave-batch-{}.pdf", std::process::id()));
    let mut doc = Document::new();
    doc.add_page(400., 600.)?;
    doc.draw_text(0, "Draft for review", 45., 540., 12.)?;
    let before = doc.to_bytes()?;
    fs::write(&path, &before)?;
    let edit = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_pdfweave"))
            .args(["--incremental", "edit"])
            .arg(&path)
            .arg(&path)
            .args(args)
            .output()
    };
    let failed = edit(&["replace", "1", "Draft", "Final", "--", "rotate", "2", "90"])?;
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("step 2"));
    assert_eq!(fs::read(&path)?, before);

    let success = edit(&[
        "replace",
        "1",
        "Draft",
        "Final",
        "--",
        "highlight",
        "1",
        "Final",
        "--",
        "add-field",
        "1",
        "Review",
        "40",
        "400",
        "220",
        "30",
        "Pending",
        "--",
        "fill",
        "Review",
        "Complete",
        "--",
        "metadata",
        "Title",
        "One revision",
    ])?;
    assert!(
        success.status.success(),
        "{}",
        String::from_utf8_lossy(&success.stderr)
    );
    let after = fs::read(&path)?;
    fs::remove_file(&path)?;
    assert!(after.starts_with(&before));
    assert_eq!(
        after[before.len()..]
            .windows(9)
            .filter(|&w| w == b"startxref")
            .count(),
        1
    );
    let saved = Document::from_bytes(&after)?;
    assert_eq!(saved.extract_text(0)?, "Final for review");
    assert_eq!(saved.metadata("Title")?.as_deref(), Some("One revision"));
    assert_eq!(saved.form_fields()?[0].value.as_deref(), Some("Complete"));
    assert_eq!(saved.annotations(0)?.len(), 2);
    Ok(())
}
