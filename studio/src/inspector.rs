use crate::{
    app::Action,
    edit::{Item, Mode, Selection, Workspace},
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
                page_details(ui, file);
                return;
            };
            let id = (
                file.page,
                file.revision,
                selected.kind as u8,
                selected.index,
            );
            egui::ScrollArea::vertical().id_salt(id).show(ui, |ui| {
                ui.push_id(id, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(selected.title()).strong().size(17.));
                        ui.label(hint(format!("#{}", selected.index + 1)));
                    });
                    item_controls(ui, selected, action);
                    if selected.movable() {
                        geometry(ui, selected);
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
                    } else if selected.movable()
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

fn page_details(ui: &mut Ui, file: &Workspace) {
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
    ui.add_space(10.);
    ui.separator();
    section(ui, "EDIT OBJECTS");
    ui.label("Click text, an image, a path or an annotation to see its properties here.");
    ui.label(hint(
        "Drag an object on the page to move it. Select a form field to edit its value.",
    ));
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

fn item_controls(ui: &mut Ui, s: &mut Selection, action: &mut Option<Action>) {
    match &mut s.item {
        Item::Text {
            value,
            resource,
            mode,
            size,
            font,
            rgb,
        } => {
            section(ui, "TEXT");
            text_area(ui, value);
            ui.label(hint(format!("Original: /{resource}")));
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
        Item::Annotation { subtype, contents } => {
            ui.label(hint(format!("Type: {subtype}")));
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

fn text_area(ui: &mut Ui, text: &mut String) {
    egui::ScrollArea::vertical()
        .max_height(150.)
        .show(ui, |ui| {
            ui.add(
                TextEdit::multiline(text)
                    .desired_width(f32::INFINITY)
                    .desired_rows(3),
            );
        });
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
