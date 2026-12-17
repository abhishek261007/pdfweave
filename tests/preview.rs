use pdfweave::{
    Color, Dict, Document, Editor, Error, HitKind, Object, Rect, RenderOptions, RenderedPage,
    Result, Stream, TextBoxStyle,
};

fn pixel(page: &RenderedPage, x: u32, y: u32) -> &[u8] {
    let start = 4 * (y * page.viewport.width + x) as usize;
    &page.rgba[start..start + 4]
}

#[test]
fn rotated_click_edits_native_text_and_undo_restores_the_preview() -> Result<()> {
    let mut doc = Document::new();
    doc.add_page(300., 200.)?;
    doc.set_crop_box(0, Rect::new(30., 20., 240., 155.))?;
    doc.rotate_page(0, 90)?;
    doc.draw_rect(
        0,
        Rect::new(40., 40., 200., 100.),
        None,
        Some(Color::YELLOW),
    )?;
    doc.draw_text(0, "First draft", 60., 110., 20.)?;
    doc.draw_text(0, "Keep", 60., 50., 12.)?;
    let mut editor = Editor::new(Document::from_bytes(&doc.to_bytes()?)?, 4);
    let doc = editor.document();
    let preview = doc.render_page(0, 144.)?;
    assert_eq!(
        (preview.viewport.width, preview.viewport.height),
        (310, 480)
    );
    // Clockwise: (65,115) relative to the crop is (190,70) at 2x.
    let hit = doc
        .hit_test_pixel(0, &preview.viewport, 190., 70.)?
        .unwrap();
    assert_eq!(
        (hit.kind, hit.text.as_deref()),
        (HitKind::Text, Some("First draft"))
    );
    assert_eq!(doc.select_text(0, hit.bounds)?, "First draft");
    assert_eq!(doc.hit_test(0, 215., 105.)?.unwrap().kind, HitKind::Path);
    assert!(doc.hit_test_pixel(0, &preview.viewport, -1., 3.)?.is_none());
    editor.edit("Reflow", |doc| {
        doc.reflow_text(
            0,
            hit.index..hit.index + 1,
            "Edited native text in a box",
            Rect::new(60., 80., 105., 48.),
            TextBoxStyle::default(),
        )
    })?;
    let after = Document::from_bytes(&editor.document().to_bytes()?)?;
    let text = after.extract_text(0)?;
    assert!(!text.contains("draft"));
    assert!(text.contains("Keep") && text.contains("Edited") && text.contains("box"));
    assert!(after.images(0)?.is_empty());
    assert!(editor.undo());
    assert_eq!(editor.document().render_page(0, 144.)?.rgba, preview.rgba);
    assert!(editor.redo());
    assert_eq!(editor.document().extract_text(0)?, text);
    Ok(())
}

#[test]
fn drawing_state_clip_even_odd_and_restore_are_local() -> Result<()> {
    let mut doc = Document::new();
    doc.add_page(100., 100.)?;
    doc.set_page_content(
        0,
        b"q 1 0 0 1 10 10 cm 0 0 80 80 re 20 20 40 40 re W* n
        1 0 0 rg -10 -10 100 100 re f Q 0 0 1 rg 0 0 10 10 re f",
    )?;
    let page = doc.render_page(0, 72.)?;
    assert_eq!(pixel(&page, 20, 20), [255, 0, 0, 255]);
    assert_eq!(pixel(&page, 50, 50), [255; 4]);
    assert_eq!(pixel(&page, 5, 5), [255; 4]);
    assert_eq!(pixel(&page, 5, 95), [0, 0, 255, 255]);
    assert!(page.warnings.is_empty());
    Ok(())
}

#[test]
fn process_plates_preserve_palette_stride_and_ignore_nonprinting_inks() -> Result<()> {
    let mut doc = Document::new();
    doc.add_page(40., 20.)?;
    let tint = doc.add_object(Stream::new(
        Object::parse(
            b"<</FunctionType 4 /Domain [0 1 0 1 0 1 0 1 0 1] /Range [0 1 0 1 0 1 0 1]>>",
        )?
        .as_dict()
        .unwrap()
        .clone(),
        b"{5 4 roll pop}".as_slice(),
    ));
    let base = vec![
        Object::name("DeviceN"),
        Object::parse(b"[/Cyan /None /None /None /None]")?,
        Object::name("DeviceCMYK"),
        tint.into(),
    ];
    let palette = vec![
        Object::name("Indexed"),
        base.into(),
        1.into(),
        Object::string([0, 255, 200, 31, 99, 255, 0, 23, 200, 255]),
    ];
    doc.set_resource(0, "ColorSpace", b"Palette", palette.into())?;
    doc.set_resource(0, "ColorSpace", b"Ink", Object::parse(
        b"[/Separation /Cyan /DeviceCMYK <</FunctionType 2 /Domain [0 1] /C0 [0 0 0 0] /C1 [1 0 0 0] /N 1>>]"
    )?)?;
    doc.set_page_content(
        0,
        b"q 20 0 0 20 0 0 cm BI /W 2 /H 1 /BPC 8 /CS /Palette ID \0\x01 EI Q
        /Ink cs 1 scn 20 0 10 20 re f 1 0 0 0 k 30 0 10 20 re f",
    )?;
    let preview = doc.render_page(0, 72.)?;
    assert!(preview.warnings.is_empty(), "{:?}", preview.warnings);
    assert_eq!(pixel(&preview, 5, 10), [255; 4]);
    for x in [15, 25, 35] {
        assert_eq!(pixel(&preview, x, 10), [0, 174, 239, 255]);
    }
    Ok(())
}

#[test]
fn png_and_inline_images_have_the_correct_top_row_and_paint_order() -> Result<()> {
    let mut doc = Document::new();
    doc.add_page(20., 20.)?;
    doc.set_page_content(
        0,
        b"q 20 0 0 20 0 0 cm BI /W 1 /H 2 /BPC 8 /CS /RGB ID \xff\0\0\0\0\xff EI Q",
    )?;
    let page = doc.render_page(0, 72.)?;
    assert_eq!(pixel(&page, 10, 2), [255, 0, 0, 255]);
    assert_eq!(pixel(&page, 10, 18), [0, 0, 255, 255]);
    doc.add_page(80., 80.)?;
    doc.draw_text(1, "Hidden", 10., 30., 10.)?;
    doc.draw_image(1, &page.png_bytes()?, Rect::new(10., 10., 60., 60.))?;
    doc.draw_rect(1, Rect::new(20., 20., 10., 10.), None, Some(Color::GREEN))?;
    let page = doc.render_page(1, 72.)?;
    assert_eq!(pixel(&page, 40, 15), [255, 0, 0, 255]);
    assert_eq!(pixel(&page, 40, 65), [0, 0, 255, 255]);
    assert_eq!(pixel(&page, 25, 55), [0, 255, 0, 255]);
    assert_eq!(doc.hit_test(1, 12., 33.)?.unwrap().kind, HitKind::Image);
    assert_eq!(doc.hit_test(1, 25., 25.)?.unwrap().kind, HitKind::Path);
    doc.add_highlight(1, Rect::new(20., 20., 10., 10.), Color::YELLOW)?;
    assert_eq!(
        doc.hit_test(1, 25., 25.)?.unwrap().kind,
        HitKind::Annotation
    );
    Ok(())
}

#[test]
fn selected_widget_appearances_match_flattening_and_can_be_hidden() -> Result<()> {
    let mut doc = Document::new();
    doc.add_page(200., 100.)?;
    doc.add_checkbox(0, "ok", Rect::new(10., 20., 18., 18.), false)?;
    doc.add_text_field(0, "name", Rect::new(40., 20., 135., 20.), "Sam")?;
    let before = doc.render_page(0, 144.)?;
    doc.set_field_value("ok", "Yes")?;
    let checked = doc.render_page(0, 144.)?;
    assert_ne!(before.rgba, checked.rgba);
    let hidden = doc.render_page_with_options(
        0,
        RenderOptions {
            annotations: false,
            ..Default::default()
        },
    )?;
    assert!(hidden.rgba.iter().all(|b| *b == 255));
    doc.flatten_forms()?;
    assert_eq!(doc.render_page(0, 144.)?.rgba, checked.rgba);
    Ok(())
}

#[test]
fn isolated_stamp_applies_opacity_only_once_and_clips_to_crop() -> Result<()> {
    let mut doc = Document::new();
    doc.add_page(100., 100.)?;
    doc.add_page(100., 100.)?;
    doc.set_page_content(1, b"1 0 0 rg 0 0 100 100 re f 0 0 1 rg 50 0 50 100 re f")?;
    doc.set_crop_box(1, Rect::new(20., 20., 60., 60.))?;
    doc.stamp_page(0, 1, Rect::new(20., 20., 60., 60.), 0.5, false)?;
    let page = doc.render_page(0, 72.)?;
    assert_eq!(pixel(&page, 10, 50), [255; 4]);
    let p = pixel(&page, 60, 50);
    assert_eq!(p[0], p[1]);
    assert!((127..=128).contains(&p[0]));
    assert_eq!(p[2..], [255, 255]);
    assert_eq!(doc.hit_test(0, 60., 50.)?.unwrap().kind, HitKind::Form);
    Ok(())
}

#[test]
fn recursive_form_and_invalid_drawing_operands_are_bounded() -> Result<()> {
    let mut doc = Document::new();
    doc.add_page(64., 64.)?;
    let mut form = Dict::new();
    form.insert("Subtype", Object::name("Form"));
    form.insert("BBox", Object::parse(b"[0 0 64 64]")?);
    let id = doc.add_object(Stream::new(form, b"/Again Do".as_slice()));
    doc.set_resource(0, "XObject", b"Again", id.into())?;
    doc.set_page_content(0, b"/Again Do")?;
    assert!(matches!(doc.render_page(0, 72.), Err(Error::Limit(_))));
    doc.set_page_content(0, b"1 2 3 re f")?;
    assert!(doc.render_page(0, 72.).is_err());
    doc.set_page_content(0, b"/NoShading sh /Missing Do")?;
    let page = doc.render_page(0, 72.)?;
    assert!(page.warnings.iter().any(|s| s.contains("Shading")));
    assert!(page.warnings.iter().any(|s| s.contains("Missing")));
    Ok(())
}
