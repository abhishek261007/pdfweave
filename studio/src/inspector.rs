use crate::{
    app::Action,
    edit::{Item, Mode, Selection, TextTarget, Tool, Workspace},
    theme::{self, hint, section},
};
use eframe::egui::{self, Button, Color32, ComboBox, DragValue, Frame, RichText, TextEdit, Ui};
use pdfweave::{FieldKind, Font, FormField};

pub fn show(ctx: &egui::Context, file: &mut Workspace, action: &mut Option<Action>) {
    egui::SidePanel::right("inspector")
        .default_width(314.)
        .width_range(285.0..=420.0)
        .frame(Frame::new().fill(Color32::WHITE).inner_margin(18))
        .show(ctx, |ui| {
            ui.add_enabled_ui(!file.pending(), |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().button_padding.x = 7.;
                    for (tool, label, tip) in [
                        (Tool::Objects, "Objects", "Click to inspect, drag to move"),
                        (
                            Tool::SelectText,
                            "Select text",
                            "Drag a box around the words to copy, highlight or edit",
                        ),
                        (Tool::AddText, "Add text", "Drag a box for a new paragraph"),
                    ] {
                        if ui
                            .selectable_label(file.tool == tool, label)
                            .on_hover_text(tip)
                            .clicked()
                            && file.tool != tool
                        {
                            file.tool = tool;
                            file.selection = None;
                        }
                    }
                });
            });
            ui.separator();
            ui.horizontal(|ui| {
                ui.heading("Inspector");
                if file.selection.is_some() {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add_enabled(!file.pending(), Button::new("Deselect").frame(false))
                            .clicked()
                        {
                            *action = Some(Action::Clear);
                        }
                    });
                }
            });
            ui.separator();
            let Some(selected) = &mut file.selection else {
                egui::ScrollArea::vertical().show(ui, |ui| page_details(ui, file, action));
                return;
            };
            let id = (
                file.page,
                file.revision,
                selected.title(),
                selected.index,
                selected.original.x.to_bits(),
                selected.original.y.to_bits(),
            );
            egui::ScrollArea::vertical().id_salt(id).show(ui, |ui| {
                ui.push_id(id, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(selected.title()).strong().size(17.));
                        if !matches!(
                            selected.item,
                            Item::Fragment { .. }
                                | Item::Text {
                                    target: TextTarget::New,
                                    ..
                                }
                        ) {
                            ui.label(hint(format!("#{}", selected.index)));
                        }
                    });
                    if item_controls(ui, selected, action) {
                        selected.check_font(file.editor.document(), file.page);
                    }
                    if let Some((ch, helvetica)) = selected.missing_glyph() {
                        ui.add_space(6.);
                        ui.label(RichText::new(format!("This PDF’s font can’t write {ch:?}.")).color(theme::AMBER));
                        ui.label(hint("Apply this run with a different font. The size, position and color stay the same."));
                        if helvetica && ui.add(theme::primary("Apply with Helvetica")).clicked() {
                            *action = Some(Action::ApplyHelvetica);
                        }
                        if ui.button("Apply with a .ttf file…").clicked() {
                            *action = Some(Action::ApplyTrueType);
                        }
                        if ui.button("Reset").clicked() {
                            *action = Some(Action::Reset);
                        }
                        return;
                    }
                    if selected.movable() {
                        geometry(ui, selected);
                    }
                    if matches!(
                        selected.item,
                        Item::Fragment {
                            replaceable: false,
                            ..
                        }
                    ) {
                        return;
                    }
                    ui.add_space(6.);
                    ui.separator();
                    let pending = selected.changed();
                    ui.horizontal(|ui| {
                        if ui
                            .add_enabled(pending, theme::primary("Apply changes"))
                            .on_hover_text("Ctrl+Enter")
                            .clicked()
                        {
                            *action = Some(Action::Apply);
                        }
                        if ui.add_enabled(pending, Button::new("Reset")).clicked() {
                            *action = Some(Action::Reset);
                        }
                    });
                    if pending {
                        ui.label(hint(
                            "Apply or reset these changes before selecting another object.",
                        ));
                    } else if selected.deletable()
                        && ui
                            .add(
                                Button::new(RichText::new("Delete object").color(theme::RED))
                                    .frame(false),
                            )
                            .clicked()
                    {
                        *action = Some(Action::Delete);
                    }
                });
            });
        });
}

fn page_details(ui: &mut Ui, file: &Workspace, action: &mut Option<Action>) {
    let doc = file.editor.document();
    section(ui, "CURRENT PAGE");
    ui.label(
        RichText::new(format!("Page {} of {}", file.page + 1, file.pages))
            .size(17.)
            .strong(),
    );
    if let (Ok(crop), Ok(angle)) = (doc.crop_box(file.page), doc.rotation(file.page)) {
        ui.label(hint(format!(
            "{:.1} × {:.1} units   /   {angle}° rotation",
            crop.width, crop.height
        )));
    }
    ui.label(hint(format!("PDF {}", doc.version())));
    crate::pages::controls(ui, file, action);
    ui.add_space(10.);
    ui.separator();
    match file.tool {
        Tool::Objects => {
            section(ui, "EDIT OBJECTS");
            ui.label(
                "Click text, an image, a path or an annotation to inspect it. Drag to move it.",
            );
            ui.label(hint("Click a text run to edit its paragraph, or choose Select text to change just a few words."));
        }
        Tool::SelectText => {
            section(ui, "SELECT TEXT");
            ui.label(
                "Drag a rectangle around the words you want. Include the center of each letter.",
            );
            ui.label(hint(
                "Copy or highlight any selection. To replace words, select one continuous line.",
            ));
        }
        Tool::AddText => {
            section(ui, "ADD TEXT");
            ui.label("Drag a rectangle on the page, then type your text here.");
            ui.label(hint(
                "New text wraps in the box. To change existing words, use Objects or Select text.",
            ));
        }
    }
    ui.add_space(9.);
    Frame::new()
        .fill(theme::PALE)
        .inner_margin(12)
        .corner_radius(7)
        .show(ui, |ui| {
            ui.label(RichText::new("Save as PDF").strong().color(theme::TEAL));
            ui.label(
                "Keep text and drawings editable. Export PNG captures just this page as an image.",
            );
        });
}

fn item_controls(ui: &mut Ui, s: &mut Selection, action: &mut Option<Action>) -> bool {
    let pending = s.changed();
    let mut check_font = false;
    match &mut s.item {
        Item::Fragment {
            value,
            quads,
            replaceable,
            run_bytes,
        } => {
            section(ui, "SELECTED GLYPHS");
            ui.label(hint(format!("{} glyphs", quads.len())));
            if *replaceable {
                ui.add(TextEdit::singleline(value).desired_width(f32::INFINITY));
                ui.label(hint(
                    "Edits keep the original font. Longer text may overlap the next word.",
                ));
                if run_bytes.is_some()
                    && ui
                        .button("Edit full run…")
                        .on_hover_text(
                            "Keep your draft and choose a different font for the whole run",
                        )
                        .clicked()
                {
                    *action = Some(Action::EditFullRun);
                }
            } else {
                ui.label(value.as_str());
                ui.label(hint("For replacement, select one continuous line of visible text. To rewrap a paragraph, use Objects."));
            }
            ui.horizontal(|ui| {
                if ui.button("Copy").clicked() {
                    ui.ctx().copy_text(value.clone());
                }
                if ui.add_enabled(!pending, Button::new("Highlight")).clicked() {
                    *action = Some(Action::Highlight);
                }
            });
        }
        Item::Text {
            value,
            target,
            mode,
            size,
            font,
            rgb,
        } => {
            section(ui, "TEXT");
            let changed = text_area(ui, value);
            match target {
                TextTarget::Run { resource, .. } => {
                    check_font = changed;
                    ui.label(hint(format!(
                        "Original: /{}",
                        String::from_utf8_lossy(resource)
                    )));
                    if ui
                        .add_enabled(!pending, Button::new("Edit paragraph…"))
                        .clicked()
                    {
                        *action = Some(Action::Paragraph);
                    }
                    section(ui, "REPLACEMENT");
                    let modes = [
                        (Mode::Original, "Keep original font"),
                        (Mode::Styled, "Change style"),
                        (Mode::Fit, "Fit original width"),
                        (Mode::Wrap, "Wrap in box"),
                    ];
                    let was_wrap = *mode == Mode::Wrap;
                    ComboBox::from_id_salt("mode")
                        .width(ui.available_width())
                        .selected_text(modes[*mode as usize].1)
                        .show_ui(ui, |ui| {
                            for (choice, label) in modes {
                                ui.selectable_value(mode, choice, label);
                            }
                        });
                    if was_wrap && *mode != Mode::Wrap {
                        s.bounds.width = s.original.width;
                        s.bounds.height = s.original.height;
                    }
                }
                TextTarget::Block { end, .. } => {
                    let count = *end - s.index;
                    let runs = if count == 1 { "run" } else { "runs" };
                    ui.label(hint(format!("Replaces {count} text {runs} in one style. Check the outlined area before applying.")));
                    if value.contains('\n') && ui.button("Join lines").clicked() {
                        *value = value.lines().map(str::trim).collect::<Vec<_>>().join(" ");
                    }
                    section(ui, "PARAGRAPH STYLE");
                }
                TextTarget::New => section(ui, "TEXT STYLE"),
            }
            if *mode != Mode::Original {
                ComboBox::from_id_salt("font")
                    .width(ui.available_width())
                    .selected_text(format!("{font:?}"))
                    .show_ui(ui, |ui| {
                        for choice in [
                            Font::Helvetica,
                            Font::HelveticaBold,
                            Font::TimesRoman,
                            Font::TimesBold,
                            Font::Courier,
                        ] {
                            ui.selectable_value(font, choice, format!("{choice:?}"));
                        }
                    });
                ui.horizontal(|ui| {
                    ui.label("Size");
                    ui.add(
                        DragValue::new(size)
                            .speed(0.2)
                            .range(0.1..=1000.)
                            .max_decimals(2),
                    );
                    ui.label("Color");
                    ui.color_edit_button_srgb(rgb);
                });
            }
            if *mode == Mode::Wrap {
                ui.label(hint(
                    "Adjust the box below. Text wraps and can shrink to fit.",
                ));
            }
        }
        Item::Image {
            name,
            uses,
            replacement,
        } => {
            section(ui, "SOURCE");
            ui.label(format!("/{}", String::from_utf8_lossy(name)));
            if *uses > 1 {
                ui.label(hint(format!(
                    "Replacement affects all {uses} uses on this page."
                )));
            }
            if ui.button("Choose PNG or JPEG…").clicked() {
                *action = Some(Action::ChooseImage);
            }
            if let Some(path) = replacement {
                ui.label(hint(path.display().to_string()));
            }
        }
        Item::Form {
            name,
            find,
            replace,
        } => {
            ui.label(hint(format!("Resource /{name}")));
            section(ui, "TEXT IN THIS PLACEMENT");
            ui.add(
                TextEdit::singleline(find)
                    .desired_width(f32::INFINITY)
                    .hint_text("Find text"),
            );
            ui.add(
                TextEdit::singleline(replace)
                    .desired_width(f32::INFINITY)
                    .hint_text("Replace with"),
            );
        }
        Item::Annotation {
            subtype,
            contents,
            destination,
        } => {
            ui.label(hint(format!("Type: {subtype}")));
            if let Some(page) = *destination
                && ui
                    .add_enabled(
                        !pending,
                        theme::primary(&format!("Go to page {}", page + 1)),
                    )
                    .clicked()
            {
                *action = Some(Action::Page(page));
            }
            section(ui, "COMMENT");
            if matches!(subtype.as_str(), "FreeText" | "Popup") {
                ui.label(contents.as_str());
                ui.label(hint("This comment is read-only."));
            } else {
                text_area(ui, contents);
            }
        }
        Item::Widget {
            field: Some(field),
            value,
        } => field_controls(ui, field, value),
        Item::Widget { field: None, .. } => {
            ui.label(hint("This widget has no editable field."));
        }
        Item::Path {
            editable: false, ..
        } => {
            ui.label(hint(
                "Read-only path: clipping or interleaved instructions prevent isolated edits.",
            ));
        }
        Item::Path { recolor, rgb, .. } => {
            section(ui, "APPEARANCE");
            ui.horizontal(|ui| {
                ui.checkbox(recolor, "Recolor path");
                if ui.color_edit_button_srgb(rgb).changed() {
                    *recolor = true;
                }
            });
        }
    }
    check_font
}

fn field_controls(ui: &mut Ui, field: &FormField, value: &mut String) {
    section(ui, "FIELD VALUE");
    ui.label(&field.name);
    let readonly = field.flags & 1 != 0;
    ui.add_enabled_ui(!readonly, |ui| {
        if field.kind == FieldKind::Text {
            let multiline = field.flags & (1 << 12) != 0;
            let entry = if multiline {
                TextEdit::multiline(value).desired_rows(3)
            } else {
                TextEdit::singleline(value)
            };
            ui.add(
                entry
                    .password(field.flags & (1 << 13) != 0)
                    .desired_width(f32::INFINITY),
            );
        } else {
            ComboBox::from_id_salt("options")
                .width(ui.available_width())
                .selected_text(value.as_str())
                .show_ui(ui, |ui| {
                    if field.kind != FieldKind::Choice {
                        ui.selectable_value(value, "Off".to_owned(), "Off");
                    }
                    for option in &field.options {
                        ui.selectable_value(value, option.clone(), option);
                    }
                });
        }
    });
    if readonly {
        ui.label(hint("This field is read-only."));
    }
}

fn text_area(ui: &mut Ui, text: &mut String) -> bool {
    egui::ScrollArea::vertical()
        .max_height(150.)
        .show(ui, |ui| {
            ui.add(
                TextEdit::multiline(text)
                    .desired_width(f32::INFINITY)
                    .desired_rows(3),
            )
            .changed()
        })
        .inner
}

fn geometry(ui: &mut Ui, s: &mut Selection) {
    section(ui, "POSITION & SIZE");
    let resize = !matches!(s.item, Item::Text { mode, .. } if mode != Mode::Wrap);
    let new = &mut s.bounds;
    let cell_width = (ui.available_width() - ui.spacing().item_spacing.x) / 2.;
    let number = |ui: &mut Ui, label, value: &mut f64, positive: bool, enabled: bool| {
        ui.add_enabled_ui(enabled, |ui| {
            let input = DragValue::new(value)
                .speed(0.25)
                .max_decimals(2)
                .prefix(label);
            let input = if positive {
                input.range(0.01..=1e7).clamp_existing_to_range(false)
            } else {
                input
            };
            ui.add_sized([cell_width, 29.], input);
        });
    };
    ui.horizontal(|ui| {
        number(ui, "X  ", &mut new.x, false, true);
        number(ui, "Y  ", &mut new.y, false, true);
    });
    ui.horizontal(|ui| {
        number(
            ui,
            "W  ",
            &mut new.width,
            true,
            resize && s.original.width > 0.,
        );
        number(
            ui,
            "H  ",
            &mut new.height,
            true,
            resize && s.original.height > 0.,
        );
    });
    ui.label(hint(
        "Lower-left corner in unrotated PDF units. Drag a value or click to type.",
    ));
}
