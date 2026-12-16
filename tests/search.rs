use pdfweave::{Color, Dict, Document, Error, Object, Result};

fn sample() -> Result<Document> {
    let mut doc = Document::new();
    doc.add_page(400., 600.)?;
    let mut font = Dict::new();
    font.insert("Type", Object::name("Font"));
    font.insert("Subtype", Object::name("Type1"));
    font.insert("BaseFont", Object::name("Courier"));
    font.insert("Encoding", Object::name("WinAnsiEncoding"));
    doc.set_resource(0, "Font", b"F", font.into())?;
    // The first hit is in the middle of a TJ; the second straddles a Tj
    // boundary, at 90 degrees and with a different text rise.
    doc.set_page_content(
        0,
        b"BT /F 10 Tf 10 30 Td [(Xab) -200 (cd!)] TJ
        0 1 -1 0 200 100 Tm 2 Ts (ab) Tj (cd) Tj ET",
    )?;
    Ok(doc)
}

fn near(x: f64, expected: f64) {
    assert!((x - expected).abs() < 0.0001, "{x} != {expected}");
}

#[test]
fn search_matches_kerning_rotation_and_edit_indices() -> Result<()> {
    let mut doc = sample()?;
    doc.duplicate_page(0)?;
    let hits = doc.search_text("abcd")?;
    assert_eq!(hits.len(), 4);
    assert_eq!(hits[0].runs, 0..1);
    near(hits[0].bounds.x, 16.);
    near(hits[0].bounds.width, 26.);
    assert_eq!(hits[1].runs, 1..3);
    near(hits[1].bounds.x, 190.);
    near(hits[1].bounds.y, 100.);
    near(hits[1].bounds.height, 24.);
    let chosen = &hits[3];
    assert_eq!((chosen.page, chosen.occurrence), (1, 1));
    assert!(doc.replace_text_occurrence(chosen.page, "abcd", "EFGH", chosen.occurrence)?);
    assert_eq!(doc.replace_text_all("abcd", "done")?, 3);
    let saved = Document::from_bytes(&doc.to_bytes()?)?;
    assert_eq!(saved.extract_text(0)?, "Xdone!\ndone");
    assert_eq!(saved.extract_text(1)?, "Xdone!\nEFGH");
    Ok(())
}

#[test]
fn consecutive_hits_do_not_drift_and_highlights_retain_quad_points() -> Result<()> {
    let mut doc = sample()?;
    doc.set_page_content(0, b"BT /F 10 Tf 1 Tc 50 Tz 30 60 Td (aaa) Tj ET")?;
    let hits = doc.find_text(0, "a")?;
    assert_eq!(hits.len(), 3);
    near(hits[2].bounds.x, 37.);
    near(hits[2].bounds.width, 3.5);
    let mut doc = sample()?;
    let original = doc.page_content(0)?;
    assert_eq!(doc.highlight_text(0, "abcd", Color::YELLOW)?, 2);
    let saved = Document::from_bytes(&doc.to_bytes()?)?;
    assert_eq!(saved.page_content(0)?, original);
    let annots = saved
        .page_dict(0)?
        .get("Annots")
        .unwrap()
        .as_array()
        .unwrap();
    let highlight = saved.resolve(&annots[1])?.as_dict().unwrap();
    let points = highlight.get("QuadPoints").unwrap().as_array().unwrap();
    assert_eq!(points.len(), 16);
    near(points[0].as_f64().unwrap(), 190.);
    near(points[1].as_f64().unwrap(), 100.);
    near(points[2].as_f64().unwrap(), 190.);
    near(points[3].as_f64().unwrap(), 112.);
    Ok(())
}

#[test]
fn document_replacement_rolls_back_on_unsupported_later_font() -> Result<()> {
    let mut doc = sample()?;
    doc.add_page(200., 200.)?;
    let mut narrow = Dict::new();
    narrow.insert("Type", Object::name("Font"));
    narrow.insert("Subtype", Object::name("Type1"));
    narrow.insert("BaseFont", Object::name("AAAAAA+Tiny"));
    narrow.insert("Encoding", Object::name("WinAnsiEncoding"));
    narrow.insert("FirstChar", 97);
    narrow.insert("LastChar", 100);
    narrow.insert("Widths", vec![Object::Int(500); 4]);
    doc.set_resource(1, "Font", b"F", narrow.into())?;
    doc.set_page_content(1, b"BT /F 10 Tf (abcd) Tj ET")?;
    let original = doc.to_bytes()?;
    assert!(matches!(
        doc.replace_text_all("abcd", "oops"),
        Err(Error::Unsupported(_))
    ));
    assert_eq!(doc.to_bytes()?, original);
    assert!(doc.find_text(0, "").is_err());
    Ok(())
}
