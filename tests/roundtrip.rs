use pdfweave::{Bookmark, Dict, Document, Error, Object, Rect, Result, Stream};

fn invoice() -> Result<Document> {
    let mut doc = Document::new();
    doc.add_page(612., 792.)?;
    doc.draw_text(0, "Invoice 123", 50., 730., 14.)?;
    doc.add_page(300., 420.)?;
    doc.draw_text(1, "Terms", 12., 400., 11.)?;
    doc.set_metadata("Title", "Bill • 請求書")?;
    Ok(doc)
}

#[test]
fn edit_is_searchable_and_full_save_drops_superseded_contents() -> Result<()> {
    let bytes = invoice()?.to_bytes()?;
    let mut doc = Document::from_bytes(&bytes)?;
    assert_eq!(doc.metadata("Title")?.as_deref(), Some("Bill • 請求書"));
    assert_eq!(doc.replace_text(0, "123", "567")?, 1);
    let full = doc.to_bytes()?;
    let reopened = Document::from_bytes(&full)?;
    assert_eq!(reopened.extract_text(0)?.trim(), "Invoice 567");
    assert_eq!(reopened.extract_text(1)?.trim(), "Terms");
    for (_, object) in reopened.objects() {
        if let Some(stream) = object.as_stream() {
            assert!(!stream.decoded()?.windows(3).any(|s| s == b"123"));
        }
    }
    Ok(())
}

#[test]
fn append_two_revisions_then_compact() -> Result<()> {
    let base = invoice()?.to_bytes()?;
    let mut doc = Document::from_bytes(&base)?;
    assert_eq!(doc.to_incremental_bytes()?, base);
    doc.rotate_page(1, -90)?;
    doc.set_metadata("Author", "Renée")?;
    let first = doc.to_incremental_bytes()?;
    assert!(first.starts_with(&base));
    let mut doc = Document::from_bytes(&first)?;
    doc.draw_text(1, "Paid", 12., 100., 16.)?;
    let second = doc.to_incremental_bytes()?;
    assert!(second.starts_with(&first));
    let final_doc = Document::from_bytes(&second)?;
    assert_eq!(final_doc.rotation(1)?, 270);
    assert_eq!(final_doc.metadata("Author")?.as_deref(), Some("Renée"));
    let compact = final_doc.to_bytes()?;
    assert!(compact.len() < second.len());
    let compact = Document::from_bytes(&compact)?;
    assert!(compact.extract_text(1)?.contains("Paid"));
    Ok(())
}

#[test]
fn transactional_failure_keeps_original_and_its_page_index() -> Result<()> {
    let mut doc = invoice()?;
    let before = doc.to_bytes()?;
    let failure = doc.transaction(|draft| {
        draft.remove_page(0)?;
        draft.set_metadata("Title", "should roll back")?;
        draft.rotate_page(0, 15)
    });
    assert!(failure.is_err());
    assert_eq!(doc.to_bytes()?, before);
    assert_eq!(doc.page_count()?, 2);
    Ok(())
}

#[test]
fn inherited_resources_survive_page_moves_and_imports() -> Result<()> {
    let mut source = invoice()?;
    let root = source.catalog()?.get("Pages").unwrap().as_ref_id().unwrap();
    let child = source.page_id(0)?;
    let resources = source.page_dict_mut(0)?.remove("Resources").unwrap();
    let bounds = source.page_dict_mut(0)?.remove("MediaBox").unwrap();
    source.page_dict_mut(0)?.remove("Rotate");
    let mut branch = Dict::new();
    branch.insert("Type", Object::name("Pages"));
    branch.insert("Parent", root);
    branch.insert("Kids", vec![Object::Ref(child)]);
    branch.insert("Count", 1);
    branch.insert("Rotate", 90);
    branch.insert("MediaBox", bounds);
    branch.insert("Resources", resources);
    let branch = source.add_object(branch);
    let other = source.page_id(1)?;
    source
        .get_mut(child)?
        .as_dict_mut()
        .unwrap()
        .insert("Parent", branch);
    source
        .get_mut(root)?
        .as_dict_mut()
        .unwrap()
        .insert("Kids", vec![branch.into(), other.into()]);
    source.move_page(0, 1)?;
    assert_eq!(source.rotation(1)?, 90);
    let mut target = source.extract_pages(&[1, 0])?;
    target.duplicate_page(0)?;
    target.set_crop_box(0, Rect::new(2., 4., 300., 400.))?;
    target.replace_text(0, "123", "999")?;
    let doc = Document::from_bytes(&target.to_bytes()?)?;
    assert_eq!(doc.media_box(0)?.width, 612.);
    assert_eq!(doc.crop_box(0)?.width, 300.);
    assert_eq!(doc.extract_text(0)?.trim(), "Invoice 999");
    assert_eq!(doc.extract_text(1)?.trim(), "Terms");
    assert_eq!(doc.extract_text(2)?.trim(), "Invoice 123");
    Ok(())
}

#[test]
fn links_and_bookmarks_follow_page_identity() -> Result<()> {
    let mut doc = invoice()?;
    doc.set_bookmarks(&[Bookmark::new("Start", 0).with_children(vec![Bookmark::new("Terms", 1)])])?;
    doc.add_page_link(0, Rect::new(0., 0., 62., 30.), 1)?;
    doc.move_page(0, 1)?;
    let reopened = Document::from_bytes(&doc.to_bytes()?)?;
    let bookmarks = reopened.bookmarks()?;
    assert_eq!(bookmarks[0].page, Some(1));
    assert_eq!(bookmarks[0].children[0].page, Some(0));
    Ok(())
}

#[test]
fn cycles_are_bounded_and_unknown_streams_pass_through() -> Result<()> {
    let mut doc = invoice()?;
    let mut dict = Dict::new();
    dict.insert("Filter", Object::name("OpaqueCodec"));
    let payload = b"\0endstream\nendobj\n%%EOF\xff";
    let id = doc.add_object(Stream::new(dict, payload.as_slice()));
    doc.catalog_mut()?.insert("PrivateStream", id);
    let mut doc = Document::from_bytes(&doc.to_bytes()?)?;
    let stream = doc.get(id)?.as_stream().unwrap();
    assert_eq!(stream.data.as_ref(), payload);
    assert!(matches!(stream.decoded(), Err(Error::Unsupported(_))));
    let root = doc.catalog()?.get("Pages").unwrap().as_ref_id().unwrap();
    doc.get_mut(root)?
        .as_dict_mut()
        .unwrap()
        .insert("Kids", vec![Object::Ref(root)]);
    assert!(doc.page_count().is_err());
    Ok(())
}

#[test]
fn byte_keys_escaped_strings_binary_data_and_numbers_roundtrip() -> Result<()> {
    let mut dict = Dict::new();
    dict.insert(b"# \t[\xff%", Object::string(b"a(\\)b"));
    dict.insert("data", Object::string([0, 1, 255, 13]));
    dict.insert("precision", 0.000_000_000_001);
    let obj = Object::Dict(dict);
    assert_eq!(Object::parse(&obj.to_pdf_bytes()?)?, obj);
    assert!(Object::Real(f64::NAN).to_pdf_bytes().is_err());
    Ok(())
}
