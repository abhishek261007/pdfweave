//! A small editable proof: `cargo run --example proof -- proof.pdf`.
use pdfweave::{Bookmark, Color, Document, Font, Rect, Result, TextBoxStyle, TextStyle};

fn main() -> Result<()> {
    let output = std::env::args_os()
        .nth(1)
        .unwrap_or_else(|| "proof.pdf".into());
    let mut proof = Document::new();
    let page = proof.add_page(612., 792.)?;
    let ink = Color::rgb8(18, 38, 54);
    let teal = Color::rgb8(0, 104, 98);
    let gray = Color::rgb8(78, 99, 112);
    let rule = Color::rgb8(185, 207, 209);
    let bold = |size| TextStyle::new(Font::HelveticaBold, size).with_color(ink);
    let label = TextStyle::new(Font::HelveticaBold, 10.).with_color(teal);
    let body = TextStyle::new(Font::Helvetica, 13.).with_color(gray);
    proof.set_metadata("Title", "Field notes / Print proof")?;
    proof.set_bookmarks(&[Bookmark::new("Print proof", page)])?;
    proof.draw_rect(page, Rect::new(0., 780., 612., 12.), None, Some(teal))?;
    proof.draw_text_styled(page, "FIELD NOTES    /    PRINT STUDIO", 50., 726., label)?;
    proof.draw_text_styled(page, "PROOF   014", 499., 726., label)?;
    proof.draw_line(page, (50., 703.), (562., 703.), rule, 1.)?;
    proof.draw_text_styled(page, "Coastal atlas", 48., 639., bold(42.))?;
    proof.draw_text_styled(page, "Draft proof   /   Second edition", 50., 605., body)?;
    proof.draw_text_box(
        page,
        "Check the fold marks and the shoreline labels at full size. The finished sheet should lie flat when opened, with the map key visible on the right.",
        Rect::new(50., 487., 488., 78.),
        TextBoxStyle::new(body),
    )?;
    proof.draw_rect(
        page,
        Rect::new(50., 353., 512., 116.),
        None,
        Some(Color::rgb8(235, 246, 243)),
    )?;
    for (x, title, value) in [
        (70., "TRIM SIZE", "240 x 320 mm"),
        (243., "PAPER", "120 gsm"),
        (413., "QUANTITY", "500 copies"),
    ] {
        proof.draw_text_styled(page, title, x, 427., label)?;
        proof.draw_text_styled(page, value, x, 390., bold(16.))?;
    }
    proof.draw_text_styled(page, "Reviewer", 50., 299., bold(20.))?;
    proof.draw_text_styled(page, "FULL NAME", 50., 259., label)?;
    proof.draw_rect(
        page,
        Rect::new(50., 207., 355., 36.),
        Some((rule, 1.)),
        None,
    )?;
    proof.add_text_field(page, "Reviewer", Rect::new(51., 208., 353., 34.), "")?;
    proof.add_checkbox(page, "Approved", Rect::new(50., 153., 17., 17.), false)?;
    proof.draw_text_styled(page, "Approved for print", 79., 156., body)?;
    proof.draw_line(page, (50., 86.), (562., 86.), rule, 1.)?;
    proof.draw_text_styled(page, "STUDIO ARCHIVE     /     014", 50., 54., label)?;
    proof.draw_text_styled(page, "01    /    01", 513., 54., label)?;
    proof.attach_file(
        "specifications.csv",
        b"trim_mm,paper_gsm,copies\n240x320,120,500\n",
    )?;

    // Open an actual serialized PDF and edit it in one transaction.
    let mut edited = Document::from_bytes(&proof.to_bytes()?)?;
    edited.transaction(|doc| {
        doc.replace_text(page, "Draft", "Final")?;
        doc.highlight_text(page, "shoreline labels", Color::YELLOW)?;
        doc.set_field_value("Reviewer", "Sam Rivera")?;
        doc.set_field_value("Approved", "Yes")?;
        Ok(())
    })?;
    edited.save(output)
}
