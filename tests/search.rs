use pdfweave::{Color, Dict, Document, Error, Object, Rect, Result};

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

// A typesetter's subset with no space glyph. The PDF stores word spaces
// and much smaller intra-word kerning in the same text-show instruction.
fn positioned_line() -> Result<Document> {
    let mut doc = sample()?;
    let mut font = Dict::new();
    font.insert("Type", Object::name("Font"));
    font.insert("Subtype", Object::name("Type1"));
    font.insert("BaseFont", Object::name("ABCDEF+Example"));
    font.insert("Encoding", Object::name("WinAnsiEncoding"));
    font.insert("FirstChar", 33);
    font.insert("LastChar", 126);
    font.insert("Widths", vec![Object::Int(500); 94]);
    doc.set_resource(0, "Font", b"F", font.into())?;
    doc.set_page_content(
        0,
        b"BT /F 1 Tf 10 0 0 10 20 200 Tm
          [(is) -333 (the) -334 (Nyquist) -333 (in) 28 (terv) 55 (al) -333 (for)] TJ
          (g) Tj ET",
    )?;
    Ok(doc)
}

#[test]
fn positioned_words_are_editable_without_encoding_spaces_or_moving_the_next_run() -> Result<()> {
    let mut doc = positioned_line()?;
    let before = doc.glyph_runs(0)?;
    let line = "is the Nyquist interval for";
    assert_eq!(before[0].run.text, line);
    assert_eq!(before[0].glyphs.len(), line.len() - 4);
    assert_eq!(
        doc.hit_test(0, 22., 200.)?.unwrap().text.as_deref(),
        Some(line)
    );
    assert_eq!(doc.select_text(0, before[0].bounds)?, line);
    assert!(doc.text_blocks(0)?[0].text.starts_with(line));
    let original = doc.page_content(0)?;
    doc.replace_text_run(0, 0, line)?;
    assert_eq!(doc.page_content(0)?, original);

    doc.replace_text_run(0, 0, "is the Nyquist interval of")?;
    let saved = Document::from_bytes(&doc.to_bytes()?)?;
    let after = saved.glyph_runs(0)?;
    assert_eq!(after[0].run.text, "is the Nyquist interval of");
    assert_eq!(&after[0].glyphs[..20], &before[0].glyphs[..20]);
    near(after[1].run.x, before[1].run.x);
    doc.replace_text_run(0, 0, "is a new interval")?;
    assert_eq!(doc.text_runs(0)?[0].text, "is a new interval");
    near(doc.text_runs(0)?[1].x, before[1].run.x);
    Ok(())
}

#[test]
fn search_and_box_edits_cross_positioned_spaces_without_shifting_offsets() -> Result<()> {
    let mut doc = positioned_line()?;
    let hit = doc.find_text(0, "Nyquist interval")?.remove(0);
    near(hit.bounds.x, 51.67);
    let selected = doc.text_selection(0, hit.bounds)?.unwrap();
    assert!(selected.replaceable);
    assert_eq!(selected.text, "Nyquist interval");
    assert_eq!(selected.run_bytes, Some(7..23));
    assert_eq!(selected.quads.len(), 15);
    let suffix = doc.find_text(0, "for")?[0].bounds;
    assert!(doc.replace_selected_text(0, hit.bounds, "short span")?);
    let mut saved = Document::from_bytes(&doc.to_bytes()?)?;
    assert_eq!(saved.text_runs(0)?[0].text, "is the short span for");
    near(saved.find_text(0, "for")?[0].bounds.x, suffix.x);
    assert_eq!(saved.replace_text(0, "the short", "a long")?, 1);
    assert_eq!(saved.text_runs(0)?[0].text, "is a long span for");
    near(saved.find_text(0, "for")?[0].bounds.x, suffix.x);
    Ok(())
}

#[test]
fn justified_word_gaps_survive_inserting_words_next_to_kerned_text() -> Result<()> {
    let mut doc = positioned_line()?;
    doc.set_page_content(0, b"BT /F 1 Tf 9 0 0 9 61 409 Tm
        [(under) -7 (standing,) -199.9 (changes) -100 -201.2 (in) -302.9 (re) 14.6 (search) -298.8 (methods,)] TJ
        (Next) Tj ET")?;
    let before = doc.glyph_runs(0)?;
    let line = "understanding, changes in research methods,";
    assert_eq!(before[0].run.text, line);
    assert_eq!(doc.select_text(0, before[0].bounds)?, line);
    let new = "understanding, updates now in research methods,";
    doc.replace_text_run(0, 0, new)?;
    let saved = Document::from_bytes(&doc.to_bytes()?)?;
    let after = saved.glyph_runs(0)?;
    assert_eq!(after[0].run.text, new);
    near(after[1].run.x, before[1].run.x);
    // Both the small positive kerning inside "research" and the larger
    // forward jump before "methods," stay in the original subset.
    near(
        saved.find_text(0, "research")?[0].bounds.width,
        (4. - 0.0146) * 9.,
    );
    let suffix = saved.find_text(0, "research methods,")?[0].bounds;
    near(suffix.width, (8. - 0.0146 + 0.2988) * 9.);
    Ok(())
}

#[test]
fn a_shorter_edit_only_inserts_a_gap_when_requested() -> Result<()> {
    let mut doc = positioned_line()?;
    doc.set_page_content(0, b"BT /F 10 Tf (oneXXtwo) Tj ET")?;
    let suffix = doc.find_text(0, "two")?[0].bounds;
    doc.replace_text(0, "XX", "A")?;
    assert_eq!(doc.extract_text(0)?, "oneAtwo");
    doc.replace_text(0, "A", " ")?;
    let saved = Document::from_bytes(&doc.to_bytes()?)?;
    assert_eq!(saved.extract_text(0)?, "one two");
    near(saved.find_text(0, "two")?[0].bounds.x, suffix.x);
    doc.set_page_content(0, b"BT /F 10 Tf [(long) -300 () (word)] TJ ET")?;
    assert_eq!(doc.replace_text(0, "word", "term")?, 1);
    assert_eq!(doc.replace_text(0, "long", "x")?, 1);
    assert_eq!(doc.extract_text(0)?, "x term");
    Ok(())
}

#[test]
fn gaps_respect_utf8_offsets_and_do_not_duplicate_literal_spaces_or_kerning() -> Result<()> {
    let mut doc = sample()?;
    doc.set_page_content(
        0,
        br"BT /F 10 Tf 10 100 Td
           [-400 (caf\351) -330 (au ) -375 (la) -25 (it) -300 ( ok) -400] TJ ET",
    )?;
    assert_eq!(doc.extract_text(0)?, "café au lait ok");
    assert_eq!(
        doc.select_text(0, Rect::new(0., 90., 200., 24.))?,
        "café au lait ok"
    );
    let hits = doc.find_text(0, "au lait")?;
    assert_eq!(doc.select_text(0, hits[0].bounds)?, "au lait");
    assert_eq!(doc.replace_text(0, "au lait", "noir")?, 1);
    assert_eq!(doc.extract_text(0)?, "café noir ok");
    Ok(())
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
