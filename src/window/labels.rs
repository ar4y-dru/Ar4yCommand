use std::{cell::RefCell, collections::HashMap, path::PathBuf, rc::Rc};

use gtk::{gdk, glib};

use super::*;

const PRESETS: [(&str, &str); 8] = [
    ("Коралл", "#FF667A"),
    ("Апельсин", "#FF9E52"),
    ("Жёлтый", "#F6CC4F"),
    ("Зелёный", "#65DD9B"),
    ("Бирюзовый", "#42D9D0"),
    ("Синий", "#66A7FF"),
    ("Фиолетовый", "#B78AF5"),
    ("Розовый", "#F48CC4"),
];

thread_local! {
    static COLOR_PROVIDERS: RefCell<HashMap<String, gtk::CssProvider>> = RefCell::new(HashMap::new());
}

fn color_class(color: &str) -> String {
    format!(
        "label-color-{}",
        color.trim_start_matches('#').to_ascii_lowercase()
    )
}

/// Apply a validated `#RRGGBB` colour to a small marker or palette swatch.
/// Providers are cached per colour and attached to the display once, so
/// recycled file rows do not accumulate style providers.
pub(crate) fn apply_color(widget: &impl IsA<gtk::Widget>, color: Option<&str>) {
    for class in widget.css_classes() {
        if class.starts_with("label-color-") {
            widget.remove_css_class(&class);
        }
    }
    let Some(color) = color.and_then(files::normalize_label) else {
        return;
    };
    let class = color_class(&color);
    widget.add_css_class(&class);
    COLOR_PROVIDERS.with(|providers| {
        if providers.borrow().contains_key(&class) {
            return;
        }
        let provider = gtk::CssProvider::new();
        provider.load_from_data(&format!(".{class} {{ background-color: {color}; }}"));
        if let Some(display) = gdk::Display::default() {
            gtk::style_context_add_provider_for_display(
                &display,
                &provider,
                gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
            );
        }
        providers.borrow_mut().insert(class, provider);
    });
}

fn make_swatch(size: i32, color: Option<&str>) -> gtk::Box {
    let swatch = gtk::Box::new(gtk::Orientation::Vertical, 0);
    swatch.set_size_request(size, size);
    swatch.set_halign(gtk::Align::Center);
    swatch.set_valign(gtk::Align::Center);
    swatch.add_css_class("label-color-swatch");
    apply_color(&swatch, color);
    swatch
}

#[derive(Debug, PartialEq, Eq)]
enum CommonLabel {
    None,
    Uniform(String),
    Mixed,
}

fn common_label(labels: &[Option<String>]) -> CommonLabel {
    let Some(first) = labels.first() else {
        return CommonLabel::None;
    };
    if labels.iter().all(|label| label == first) {
        first
            .clone()
            .map_or(CommonLabel::None, CommonLabel::Uniform)
    } else {
        CommonLabel::Mixed
    }
}

fn read_labels(items: &[(PathBuf, files::FileIdentity)]) -> std::io::Result<Vec<Option<String>>> {
    items
        .iter()
        .map(|(path, identity)| files::read_label(path, *identity))
        .collect()
}

fn write_labels(items: &[(PathBuf, files::FileIdentity)], color: &str) -> std::io::Result<()> {
    for (path, identity) in items {
        files::write_label(path, *identity, color)?;
    }
    Ok(())
}

pub(super) fn open(state: &Rc<Commander>, items: Vec<(PathBuf, files::FileIdentity)>) {
    if items.is_empty() {
        return;
    }
    let weak = Rc::downgrade(state);
    glib::spawn_future_local(async move {
        let query = items.clone();
        let result = gio::spawn_blocking(move || read_labels(&query)).await;
        let Some(state) = weak.upgrade() else {
            return;
        };
        let current = match result {
            Ok(Ok(labels)) => common_label(&labels),
            Ok(Err(error)) => {
                state.show_error(crate::tr!("Цветовая метка"), &error.to_string(), true);
                return;
            }
            Err(_) => {
                state.set_status(crate::tr!("Не удалось прочитать цветовую метку."));
                return;
            }
        };
        let Some(window) = state.window.upgrade() else {
            return;
        };
        let count = items.len();
        let current_color = match &current {
            CommonLabel::Uniform(color) => Some(color.as_str()),
            CommonLabel::None | CommonLabel::Mixed => None,
        };

        let dialog = gtk::Dialog::builder()
            .title(crate::tr!("Цветовая метка"))
            .transient_for(&window)
            .modal(true)
            .default_width(460)
            .build();
        dialog.add_button(crate::tr!("Отмена"), gtk::ResponseType::Cancel);
        let save = dialog.add_button(crate::tr!("Сохранить"), gtk::ResponseType::Accept);
        save.add_css_class("suggested-action");
        let content = dialog.content_area();
        content.set_spacing(12);
        content.set_margin_top(16);
        content.set_margin_bottom(16);
        content.set_margin_start(18);
        content.set_margin_end(18);

        let heading = gtk::Label::builder()
            .label(crate::tr!("Цветовая метка"))
            .xalign(0.0)
            .build();
        heading.add_css_class("dialog-title");
        content.append(&heading);
        let name_text = if count == 1 {
            path_label(&items[0].0)
        } else {
            crate::trf!("Объектов: {}", count)
        };
        let name = gtk::Label::builder()
            .label(name_text)
            .xalign(0.0)
            .ellipsize(pango::EllipsizeMode::Middle)
            .build();
        name.add_css_class("dim-label");
        content.append(&name);

        let palette = gtk::Grid::builder()
            .column_spacing(10)
            .row_spacing(10)
            .halign(gtk::Align::Start)
            .build();
        let buttons = Rc::new(RefCell::new(Vec::<(gtk::Button, String)>::new()));
        for (index, (caption, color)) in PRESETS.iter().enumerate() {
            let caption = crate::tr!(*caption);
            let swatch = make_swatch(28, Some(color));
            let button = gtk::Button::builder()
                .width_request(48)
                .height_request(48)
                .tooltip_text(caption)
                .child(&swatch)
                .build();
            button.add_css_class("label-palette-button");
            button.update_property(&[gtk::accessible::Property::Label(caption)]);
            buttons
                .borrow_mut()
                .push((button.clone(), (*color).to_owned()));
            palette.attach(&button, (index % 4) as i32, (index / 4) as i32, 1, 1);
        }
        content.append(&palette);

        let custom = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        let custom_label = gtk::Label::builder()
            .label(crate::tr!("Свой цвет"))
            .xalign(0.0)
            .hexpand(true)
            .build();
        let preview = make_swatch(22, current_color);
        let entry = gtk::Entry::builder()
            .placeholder_text(if current == CommonLabel::Mixed {
                crate::tr!("Смешанная метка")
            } else {
                "#RRGGBB"
            })
            .max_length(7)
            .width_chars(9)
            .build();
        entry.set_text(current_color.unwrap_or(""));
        entry.update_property(&[gtk::accessible::Property::Label(crate::tr!(
            "Пользовательский цвет"
        ))]);
        custom.append(&custom_label);
        custom.append(&preview);
        custom.append(&entry);
        content.append(&custom);

        let clear = gtk::Button::builder()
            .label(crate::tr!("Без метки"))
            .halign(gtk::Align::Start)
            .build();
        content.append(&clear);

        let hint = gtk::Label::builder()
            .label(crate::tr!("Введите цвет в формате #RRGGBB. Метка хранится локально в расширенном атрибуте и не меняет содержимое файла."))
            .xalign(0.0)
            .wrap(true)
            .build();
        hint.add_css_class("dim-label");
        content.append(&hint);

        let refresh_selection = {
            let buttons = buttons.clone();
            move |text: &str| {
                let normalized = files::normalize_label(text);
                for (button, color) in buttons.borrow().iter() {
                    if normalized.as_deref() == Some(color.as_str()) {
                        button.add_css_class("selected");
                    } else {
                        button.remove_css_class("selected");
                    }
                }
            }
        };
        refresh_selection(entry.text().as_str());

        for (button, color) in buttons.borrow().iter() {
            let entry = entry.clone();
            let color = color.clone();
            button.connect_clicked(move |_| entry.set_text(&color));
        }
        let refresh = refresh_selection.clone();
        entry.connect_changed(move |entry| {
            let text = entry.text();
            let normalized = if text.trim().is_empty() {
                None
            } else {
                files::normalize_label(&text)
            };
            apply_color(&preview, normalized.as_deref());
            save.set_sensitive(text.trim().is_empty() || normalized.is_some());
            refresh(&text);
        });
        let entry_for_clear = entry.clone();
        clear.connect_clicked(move |_| entry_for_clear.set_text(""));

        let weak = Rc::downgrade(&state);
        dialog.connect_response(move |dialog, response| {
            if response == gtk::ResponseType::Accept {
                let text = entry.text();
                let label = if text.trim().is_empty() {
                    Some(String::new())
                } else {
                    files::normalize_label(&text)
                };
                let Some(label) = label else {
                    return;
                };
                if let Some(state) = weak.upgrade() {
                    file_menu::execute(
                        &state,
                        crate::tr!("Сохранить цветовую метку"),
                        items.clone(),
                        move |selected| {
                            write_labels(selected, &label)?;
                            Ok(if label.is_empty() {
                                crate::tr!("Цветовая метка удалена.").into()
                            } else {
                                crate::tr!("Цветовая метка сохранена.").into()
                            })
                        },
                    );
                }
            }
            dialog.close();
        });
        dialog.present();
    });
}

#[cfg(test)]
mod tests {
    use super::{CommonLabel, common_label, read_labels, write_labels};
    use crate::files::{FileIdentity, write_label};
    use std::{fs, io};

    #[test]
    fn common_label_keeps_a_shared_value_and_marks_a_mixed_selection() {
        assert_eq!(common_label(&[]), CommonLabel::None);
        assert_eq!(common_label(&[None]), CommonLabel::None);
        assert_eq!(
            common_label(&[Some("#FF667A".into()), Some("#FF667A".into())]),
            CommonLabel::Uniform("#FF667A".into())
        );
        assert_eq!(
            common_label(&[Some("#FF667A".into()), None]),
            CommonLabel::Mixed
        );
        assert_eq!(
            common_label(&[Some("#FF667A".into()), Some("#66A7FF".into())]),
            CommonLabel::Mixed
        );
    }

    #[test]
    fn batch_label_save_writes_every_selected_object() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let first = root.path().join("first");
        let second = root.path().join("second");
        fs::write(&first, b"one")?;
        fs::write(&second, b"two")?;
        let items = [&first, &second]
            .into_iter()
            .map(|path| Ok((path.to_path_buf(), FileIdentity::from_path(path)?)))
            .collect::<io::Result<Vec<_>>>()?;
        write_labels(&items, "#65DD9B")?;
        let refreshed = [&first, &second]
            .into_iter()
            .map(|path| Ok((path.to_path_buf(), FileIdentity::from_path(path)?)))
            .collect::<io::Result<Vec<_>>>()?;
        assert_eq!(
            read_labels(&refreshed)?,
            [Some("#65DD9B".into()), Some("#65DD9B".into())]
        );
        Ok(())
    }

    #[test]
    fn batch_label_clear_removes_every_selected_label() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let first = root.path().join("first");
        let second = root.path().join("second");
        fs::write(&first, b"one")?;
        fs::write(&second, b"two")?;
        let items = [&first, &second]
            .into_iter()
            .map(|path| Ok((path.to_path_buf(), FileIdentity::from_path(path)?)))
            .collect::<io::Result<Vec<_>>>()?;
        for (path, identity) in &items {
            write_label(path, *identity, "#B78AF5")?;
        }
        let items = [&first, &second]
            .into_iter()
            .map(|path| Ok((path.to_path_buf(), FileIdentity::from_path(path)?)))
            .collect::<io::Result<Vec<_>>>()?;
        write_labels(&items, "")?;
        let refreshed = [&first, &second]
            .into_iter()
            .map(|path| Ok((path.to_path_buf(), FileIdentity::from_path(path)?)))
            .collect::<io::Result<Vec<_>>>()?;
        assert_eq!(read_labels(&refreshed)?, [None, None]);
        Ok(())
    }
}
