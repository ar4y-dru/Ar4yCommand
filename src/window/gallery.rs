use std::{
    cell::Cell,
    fs, io,
    path::{Path, PathBuf},
    rc::Rc,
    time::{SystemTime, UNIX_EPOCH},
};

use gtk::{gdk, gio, glib, pango};

use super::*;
use crate::preview;

const THUMBNAIL_LIMIT: usize = 24;

#[derive(Clone)]
struct GalleryItem {
    path: PathBuf,
    name: String,
    identity: files::FileIdentity,
    size: u64,
    modified: Option<SystemTime>,
    label: Option<String>,
}

struct ThumbView {
    index: usize,
    button: gtk::Button,
    picture: gtk::Picture,
}

struct GalleryUi {
    pane: usize,
    items: Vec<GalleryItem>,
    current: Cell<usize>,
    generation: Cell<u64>,
    alive: Rc<Cell<bool>>,
    dialog: glib::WeakRef<gtk::Dialog>,
    counter: gtk::Label,
    selected_name: gtk::Label,
    size_value: gtk::Label,
    frame_value: gtk::Label,
    type_value: gtk::Label,
    date_value: gtk::Label,
    folder_value: gtk::Label,
    label_value: gtk::Label,
    label_marker: gtk::Box,
    previous: gtk::Button,
    next: gtk::Button,
    stack: gtk::Stack,
    picture: gtk::Picture,
    error: gtk::Label,
    thumbs: Vec<ThumbView>,
}

impl GalleryUi {
    fn show(&self, index: usize) {
        let Some(item) = self.items.get(index) else {
            return;
        };
        if let Some(previous) = self
            .thumbs
            .iter()
            .find(|thumb| thumb.index == self.current.get())
        {
            previous.button.remove_css_class("selected");
        }
        self.current.set(index);
        if let Some(current) = self.thumbs.iter().find(|thumb| thumb.index == index) {
            current.button.add_css_class("selected");
        }
        self.counter
            .set_text(&format!("{} / {}", index + 1, self.items.len()));
        self.selected_name.set_text(&item.name);
        self.selected_name.set_tooltip_text(Some(&item.name));
        self.size_value
            .set_text(&crate::panel::size_text(item.size));
        self.frame_value.set_text("—");
        self.type_value.set_text(&image_type(&item.path));
        self.date_value.set_text(&date_text(item.modified));
        self.folder_value.set_text(
            &item
                .path
                .parent()
                .map(path_label)
                .unwrap_or_else(|| "—".into()),
        );
        self.label_marker.set_visible(item.label.is_some());
        crate::window::labels::apply_color(&self.label_marker, item.label.as_deref());
        self.label_value
            .set_text(item.label.as_deref().unwrap_or(crate::tr!("Без метки")));
        self.previous.set_sensitive(index > 0);
        self.next.set_sensitive(index + 1 < self.items.len());
        self.stack.set_visible_child_name("loading");
        self.picture.set_paintable(gdk::Paintable::NONE);
        self.error.set_text("");

        let generation = self.generation.get().wrapping_add(1);
        self.generation.set(generation);
    }
}

fn load_current(ui: &Rc<GalleryUi>) {
    let index = ui.current.get();
    let Some(item) = ui.items.get(index).cloned() else {
        return;
    };
    let generation = ui.generation.get();
    let weak = Rc::downgrade(ui);
    let query = item.path.clone();
    glib::spawn_future_local(async move {
        let result = gio::spawn_blocking(move || preview::read(&query, item.identity)).await;
        let Some(ui) = weak.upgrade() else {
            return;
        };
        if ui.generation.get() != generation {
            return;
        }
        match result {
            Ok(Ok(preview::Content::Image { pixels, dimensions })) => {
                let texture = preview::texture(pixels);
                ui.picture.set_paintable(Some(&texture));
                ui.frame_value
                    .set_text(&format!("{} × {}", dimensions.0, dimensions.1));
                ui.stack.set_visible_child_name("image");
            }
            Ok(Ok(_)) => {
                ui.error
                    .set_text(crate::tr!("Файл не является изображением."));
                ui.stack.set_visible_child_name("error");
            }
            Ok(Err(error)) => {
                ui.error.set_text(&error.to_string());
                ui.stack.set_visible_child_name("error");
            }
            Err(_) => {
                ui.error
                    .set_text(crate::tr!("Фоновая загрузка изображения прервалась."));
                ui.stack.set_visible_child_name("error");
            }
        }
    });
}

fn load_thumbnail(picture: gtk::Picture, item: GalleryItem, alive: Rc<Cell<bool>>) {
    if !alive.get() {
        return;
    }
    let weak = picture.downgrade();
    let path = item.path;
    let identity = item.identity;
    glib::spawn_future_local(async move {
        let result =
            gio::spawn_blocking(move || preview::cached_thumbnail(&path, identity, 176, 124)).await;
        if !alive.get() {
            return;
        }
        if let Ok(Ok(pixels)) = result {
            if let Some(picture) = weak.upgrade() {
                if !alive.get() {
                    return;
                }
                let texture = preview::texture(pixels);
                picture.set_paintable(Some(&texture));
            }
        }
    });
}

pub(super) fn open(state: &Rc<Commander>, pane: usize, path: PathBuf) {
    let Some(folder) = path.parent().map(Path::to_path_buf) else {
        state.set_status(crate::tr!("Не удалось определить папку изображения."));
        return;
    };
    let show_hidden = state.hidden.is_active();
    let weak = Rc::downgrade(state);
    glib::spawn_future_local(async move {
        let query = folder.clone();
        let result = gio::spawn_blocking(move || scan_images(&query, show_hidden)).await;
        let Some(state) = weak.upgrade() else {
            return;
        };
        let items = match result {
            Ok(Ok(items)) if !items.is_empty() => items,
            Ok(Ok(_)) => {
                state.set_status(crate::tr!("В этой папке нет изображений."));
                return;
            }
            Ok(Err(error)) => {
                state.show_error(crate::tr!("Галерея"), &error.to_string(), true);
                return;
            }
            Err(_) => {
                state.set_status(crate::tr!("Не удалось прочитать список изображений."));
                return;
            }
        };
        let Some(window) = state.window.upgrade() else {
            return;
        };
        let initial = items.iter().position(|item| item.path == path).unwrap_or(0);
        present(&state, &window, pane, items, initial);
    });
}

fn present(
    state: &Rc<Commander>,
    window: &gtk::ApplicationWindow,
    pane: usize,
    items: Vec<GalleryItem>,
    initial: usize,
) {
    let dialog = gtk::Dialog::builder()
        .title(crate::tr!("Галерея"))
        .transient_for(window)
        .modal(true)
        .default_width(1040)
        .default_height(700)
        .build();
    dialog.add_css_class("gallery-dialog");
    let content = dialog.content_area();
    content.set_spacing(0);

    let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
    root.add_css_class("gallery-root");
    root.set_vexpand(true);

    let top = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    top.add_css_class("gallery-top");
    top.set_margin_start(14);
    top.set_margin_end(10);
    top.set_margin_top(8);
    top.set_margin_bottom(8);
    let icon = gtk::Image::from_icon_name("image-x-generic-symbolic");
    icon.set_pixel_size(18);
    let heading = gtk::Label::builder()
        .label(crate::tr!("Галерея"))
        .xalign(0.0)
        .build();
    heading.add_css_class("gallery-heading");
    let selected_name = gtk::Label::builder()
        .label("")
        .xalign(0.0)
        .hexpand(true)
        .ellipsize(pango::EllipsizeMode::Middle)
        .build();
    selected_name.add_css_class("dim-label");
    let counter = gtk::Label::builder().label("").build();
    counter.add_css_class("gallery-counter");
    let close = gtk::Button::from_icon_name("window-close-symbolic");
    close.add_css_class("flat");
    close.set_tooltip_text(Some(crate::tr!("Закрыть галерею (Esc)")));
    close.update_property(&[gtk::accessible::Property::Label(crate::tr!(
        "Закрыть галерею"
    ))]);
    let dialog_for_close = dialog.clone();
    close.connect_clicked(move |_| dialog_for_close.close());
    top.append(&icon);
    top.append(&heading);
    top.append(&selected_name);
    top.append(&counter);
    top.append(&close);
    root.append(&top);
    root.append(&gtk::Separator::new(gtk::Orientation::Horizontal));

    let body = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    body.set_vexpand(true);
    let viewer = gtk::Box::new(gtk::Orientation::Vertical, 0);
    viewer.set_hexpand(true);
    viewer.set_vexpand(true);
    let stack = gtk::Stack::builder()
        .hexpand(true)
        .vexpand(true)
        .transition_type(gtk::StackTransitionType::Crossfade)
        .build();
    let loading = gtk::Label::builder()
        .label(crate::tr!("Открываю изображение…"))
        .hexpand(true)
        .vexpand(true)
        .build();
    loading.add_css_class("dim-label");
    let error = gtk::Label::builder()
        .label("")
        .wrap(true)
        .justify(gtk::Justification::Center)
        .margin_start(40)
        .margin_end(40)
        .build();
    error.add_css_class("gallery-error");
    let picture = gtk::Picture::builder()
        .can_shrink(true)
        .content_fit(gtk::ContentFit::Contain)
        .hexpand(true)
        .vexpand(true)
        .margin_top(18)
        .margin_bottom(18)
        .margin_start(56)
        .margin_end(56)
        .build();
    picture.add_css_class("gallery-picture");
    stack.add_named(&loading, Some("loading"));
    stack.add_named(&picture, Some("image"));
    stack.add_named(&error, Some("error"));
    stack.set_visible_child_name("loading");
    let overlay = gtk::Overlay::new();
    overlay.set_vexpand(true);
    overlay.set_child(Some(&stack));
    let previous = gtk::Button::from_icon_name("go-previous-symbolic");
    previous.add_css_class("gallery-nav");
    previous.set_halign(gtk::Align::Start);
    previous.set_valign(gtk::Align::Center);
    previous.set_margin_start(12);
    previous.set_tooltip_text(Some(crate::tr!("Предыдущее изображение (←)")));
    let next = gtk::Button::from_icon_name("go-next-symbolic");
    next.add_css_class("gallery-nav");
    next.set_halign(gtk::Align::End);
    next.set_valign(gtk::Align::Center);
    next.set_margin_end(12);
    next.set_tooltip_text(Some(crate::tr!("Следующее изображение (→)")));
    overlay.add_overlay(&previous);
    overlay.add_overlay(&next);
    viewer.append(&overlay);
    let navigation_hint = gtk::Label::builder()
        .label(crate::tr!("←  →  переключают изображения"))
        .build();
    navigation_hint.add_css_class("dim-label");
    navigation_hint.add_css_class("gallery-hint");
    viewer.append(&navigation_hint);
    body.append(&viewer);
    body.append(&gtk::Separator::new(gtk::Orientation::Vertical));

    let sidebar = gtk::Box::new(gtk::Orientation::Vertical, 12);
    sidebar.add_css_class("gallery-sidebar");
    sidebar.set_size_request(258, -1);
    sidebar.set_margin_top(18);
    sidebar.set_margin_bottom(18);
    sidebar.set_margin_start(18);
    sidebar.set_margin_end(16);
    let selected_caption = gtk::Label::builder()
        .label(crate::tr!("ВЫБРАННЫЙ ФАЙЛ"))
        .xalign(0.0)
        .build();
    selected_caption.add_css_class("gallery-caption");
    let selected_title = gtk::Label::builder()
        .label("")
        .xalign(0.0)
        .wrap(true)
        .selectable(true)
        .build();
    selected_title.add_css_class("gallery-file-title");
    sidebar.append(&selected_caption);
    sidebar.append(&selected_title);

    let metadata = gtk::Grid::builder()
        .column_spacing(12)
        .row_spacing(9)
        .build();
    let size_value = meta_row(&metadata, 0, crate::tr!("Размер"), "—");
    let frame_value = meta_row(&metadata, 1, crate::tr!("Кадр"), "—");
    let type_value = meta_row(&metadata, 2, crate::tr!("Тип"), "—");
    let date_value = meta_row(&metadata, 3, crate::tr!("Дата"), "—");
    let folder_value = meta_row(&metadata, 4, crate::tr!("Папка"), "—");
    let label_caption = gtk::Label::builder()
        .label(crate::tr!("Метка"))
        .xalign(0.0)
        .build();
    label_caption.add_css_class("dim-label");
    let label_box = gtk::Box::new(gtk::Orientation::Horizontal, 7);
    let label_marker = gtk::Box::new(gtk::Orientation::Vertical, 0);
    label_marker.set_size_request(9, 9);
    label_marker.set_valign(gtk::Align::Center);
    label_marker.add_css_class("label-color-swatch");
    let label_value = gtk::Label::builder()
        .label(crate::tr!("Без метки"))
        .xalign(0.0)
        .ellipsize(pango::EllipsizeMode::End)
        .build();
    label_value.add_css_class("dim-label");
    label_box.append(&label_marker);
    label_box.append(&label_value);
    metadata.attach(&label_caption, 0, 5, 1, 1);
    metadata.attach(&label_box, 1, 5, 1, 1);
    sidebar.append(&metadata);

    let reveal = gtk::Button::with_label(crate::tr!("Показать в панели"));
    reveal.add_css_class("suggested-action");
    reveal.set_halign(gtk::Align::Fill);
    reveal.set_tooltip_text(Some(crate::tr!("Закрыть галерею и выделить файл в панели")));
    sidebar.append(&reveal);
    let shortcut = gtk::Label::builder()
        .label(crate::tr!("Стрелки ← → листают снимки. Закрытие — Esc."))
        .xalign(0.0)
        .wrap(true)
        .build();
    shortcut.add_css_class("dim-label");
    sidebar.append(&shortcut);
    body.append(&sidebar);
    root.append(&body);
    root.append(&gtk::Separator::new(gtk::Orientation::Horizontal));

    let tape = gtk::Box::new(gtk::Orientation::Vertical, 6);
    tape.add_css_class("gallery-tape");
    tape.set_margin_top(8);
    tape.set_margin_bottom(8);
    let tape_header = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    tape_header.set_margin_start(14);
    tape_header.set_margin_end(14);
    let tape_title = gtk::Label::builder()
        .label(crate::tr!("Лента снимков"))
        .xalign(0.0)
        .hexpand(true)
        .build();
    tape_title.add_css_class("gallery-caption");
    let tape_hint = gtk::Label::builder()
        .label(crate::tr!("Все изображения этой папки"))
        .build();
    tape_hint.add_css_class("dim-label");
    tape_header.append(&tape_title);
    tape_header.append(&tape_hint);
    tape.append(&tape_header);
    let strip = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    strip.set_margin_start(14);
    strip.set_margin_end(14);
    let strip_scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Automatic)
        .vscrollbar_policy(gtk::PolicyType::Never)
        .min_content_height(78)
        .child(&strip)
        .build();
    tape.append(&strip_scroll);
    root.append(&tape);
    content.append(&root);

    let thumbs_alive = Rc::new(Cell::new(true));
    let start = initial
        .saturating_sub(4)
        .min(items.len().saturating_sub(THUMBNAIL_LIMIT));
    let end = (start + THUMBNAIL_LIMIT).min(items.len());
    let mut thumbs = Vec::new();
    for (index, item) in items.iter().enumerate().skip(start).take(end - start) {
        let thumbnail = gtk::Picture::builder()
            .can_shrink(true)
            .content_fit(gtk::ContentFit::Cover)
            .width_request(88)
            .height_request(62)
            .build();
        thumbnail.add_css_class("gallery-thumb-picture");
        let thumb_marker = gtk::Box::new(gtk::Orientation::Vertical, 0);
        thumb_marker.set_size_request(9, 9);
        thumb_marker.set_halign(gtk::Align::Start);
        thumb_marker.set_valign(gtk::Align::End);
        thumb_marker.set_margin_start(7);
        thumb_marker.set_margin_bottom(7);
        thumb_marker.add_css_class("label-color-swatch");
        labels::apply_color(&thumb_marker, item.label.as_deref());
        thumb_marker.set_visible(item.label.is_some());
        let thumb_overlay = gtk::Overlay::new();
        thumb_overlay.set_child(Some(&thumbnail));
        thumb_overlay.add_overlay(&thumb_marker);
        let button = gtk::Button::builder()
            .child(&thumb_overlay)
            .tooltip_text(&item.name)
            .build();
        button.add_css_class("gallery-thumb");
        button.update_property(&[gtk::accessible::Property::Label(&item.name)]);
        strip.append(&button);
        thumbs.push(ThumbView {
            index,
            button,
            picture: thumbnail,
        });
    }

    let ui = Rc::new(GalleryUi {
        pane,
        items,
        current: Cell::new(initial),
        generation: Cell::new(0),
        alive: thumbs_alive.clone(),
        dialog: dialog.downgrade(),
        counter,
        selected_name,
        size_value,
        frame_value,
        type_value,
        date_value,
        folder_value,
        label_value,
        label_marker,
        previous,
        next,
        stack,
        picture,
        error,
        thumbs,
    });

    for thumb in &ui.thumbs {
        let weak = Rc::downgrade(&ui);
        let index = thumb.index;
        thumb.button.connect_clicked(move |_| {
            if let Some(ui) = weak.upgrade() {
                ui.show(index);
                load_current(&ui);
            }
        });
        if let Some(item) = ui.items.get(thumb.index).cloned() {
            load_thumbnail(thumb.picture.clone(), item, thumbs_alive.clone());
        }
    }
    {
        let weak = Rc::downgrade(&ui);
        ui.previous.connect_clicked(move |_| {
            if let Some(ui) = weak.upgrade() {
                let index = ui.current.get().saturating_sub(1);
                ui.show(index);
                load_current(&ui);
            }
        });
    }
    {
        let weak = Rc::downgrade(&ui);
        ui.next.connect_clicked(move |_| {
            if let Some(ui) = weak.upgrade() {
                let index = (ui.current.get() + 1).min(ui.items.len().saturating_sub(1));
                ui.show(index);
                load_current(&ui);
            }
        });
    }
    {
        let weak_state = Rc::downgrade(state);
        let weak_ui = Rc::downgrade(&ui);
        reveal.connect_clicked(move |_| {
            let (Some(state), Some(ui)) = (weak_state.upgrade(), weak_ui.upgrade()) else {
                return;
            };
            let Some(item) = ui.items.get(ui.current.get()) else {
                return;
            };
            let path = item.path.clone();
            state.set_active(ui.pane);
            if let Some(folder) = path.parent() {
                state.reveal[ui.pane].borrow_mut().replace(path.clone());
                state.load(ui.pane, Location::Local(folder.to_path_buf()));
            }
            if let Some(dialog) = ui.dialog.upgrade() {
                dialog.close();
            }
        });
    }

    let key = gtk::EventControllerKey::new();
    let weak = Rc::downgrade(&ui);
    key.connect_key_pressed(move |_, key, _, _| {
        let Some(ui) = weak.upgrade() else {
            return glib::Propagation::Proceed;
        };
        let current = ui.current.get();
        match key {
            gdk::Key::Left | gdk::Key::KP_Left => {
                let next = current.saturating_sub(1);
                ui.show(next);
                load_current(&ui);
                glib::Propagation::Stop
            }
            gdk::Key::Right | gdk::Key::KP_Right => {
                let next = (current + 1).min(ui.items.len().saturating_sub(1));
                ui.show(next);
                load_current(&ui);
                glib::Propagation::Stop
            }
            gdk::Key::Home => {
                ui.show(0);
                load_current(&ui);
                glib::Propagation::Stop
            }
            gdk::Key::End => {
                let last = ui.items.len().saturating_sub(1);
                ui.show(last);
                load_current(&ui);
                glib::Propagation::Stop
            }
            gdk::Key::Escape => {
                if let Some(dialog) = ui.dialog.upgrade() {
                    dialog.close();
                }
                glib::Propagation::Stop
            }
            _ => glib::Propagation::Proceed,
        }
    });
    dialog.add_controller(key);

    ui.show(initial);
    load_current(&ui);
    let keep_ui = ui;
    dialog.connect_destroy(move |_| {
        keep_ui.alive.set(false);
        keep_ui
            .generation
            .set(keep_ui.generation.get().wrapping_add(1));
    });
    dialog.present();
}

fn meta_row(grid: &gtk::Grid, row: i32, caption: &str, value: &str) -> gtk::Label {
    let caption = gtk::Label::builder()
        .label(caption)
        .xalign(0.0)
        .valign(gtk::Align::Start)
        .build();
    caption.add_css_class("dim-label");
    let value_label = gtk::Label::builder()
        .label(value)
        .xalign(0.0)
        .hexpand(true)
        .wrap(true)
        .build();
    grid.attach(&caption, 0, row, 1, 1);
    grid.attach(&value_label, 1, row, 1, 1);
    value_label
}

fn scan_images(folder: &Path, show_hidden: bool) -> io::Result<Vec<GalleryItem>> {
    let mut items = Vec::new();
    for entry in fs::read_dir(folder)? {
        let Ok(entry) = entry else {
            continue;
        };
        let path = entry.path();
        let name = entry.file_name();
        if !show_hidden && name.as_encoded_bytes().starts_with(b".") {
            continue;
        }
        if !preview::is_image_path(&path) {
            continue;
        }
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let identity = files::FileIdentity::from_metadata(&metadata);
        items.push(GalleryItem {
            name: files::display(&name),
            path: path.clone(),
            identity,
            size: metadata.len(),
            modified: metadata.modified().ok(),
            label: files::read_label_path(&path),
        });
    }
    items.sort_unstable_by(|left, right| {
        left.name
            .to_lowercase()
            .cmp(&right.name.to_lowercase())
            .then_with(|| left.path.cmp(&right.path))
    });
    Ok(items)
}

fn image_type(path: &Path) -> String {
    match path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("jpg" | "jpeg") => "JPEG".into(),
        Some("png") => "PNG".into(),
        Some("gif") => "GIF".into(),
        Some("webp") => "WebP".into(),
        _ => crate::tr!("Изображение").into(),
    }
}

fn date_text(date: Option<SystemTime>) -> String {
    let Some(date) = date else {
        return "—".into();
    };
    let seconds = match date.duration_since(UNIX_EPOCH) {
        Ok(delta) => i64::try_from(delta.as_secs()).ok(),
        Err(delta) => i64::try_from(delta.duration().as_secs())
            .ok()
            .map(|value| -value),
    };
    seconds
        .and_then(|seconds| glib::DateTime::from_unix_local(seconds).ok())
        .and_then(|date| date.format("%d.%m.%Y %H:%M").ok())
        .map(|text| text.to_string())
        .unwrap_or_else(|| "—".into())
}
