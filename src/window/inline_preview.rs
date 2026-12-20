use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::Rc,
    time::Duration,
};

use gtk::{gdk, gio, glib, pango, prelude::*};

use super::Commander;
use crate::{files, preview};

const DEBOUNCE: Duration = Duration::from_millis(120);

#[derive(PartialEq, Eq)]
enum Target {
    Hidden,
    Loading,
    NoFile,
    File {
        pane: usize,
        path: PathBuf,
        identity: files::FileIdentity,
    },
}

pub(super) struct InlinePreview {
    pub(super) toggle: gtk::ToggleButton,
    pub(super) layout: gtk::Paned,
    area: gtk::Box,
    title: gtk::Label,
    details: gtk::Label,
    body: gtk::Stack,
    message: gtk::Label,
    text: gtk::TextBuffer,
    scroll: gtk::ScrolledWindow,
    picture: gtk::Picture,
    target: RefCell<Target>,
    generation: Cell<u64>,
    idle: RefCell<Option<glib::SourceId>>,
    debounce: RefCell<Option<glib::SourceId>>,
    ready: Cell<bool>,
    reading: Cell<bool>,
}

impl InlinePreview {
    pub(super) fn new(split: &gtk::Paned) -> Self {
        let toggle = gtk::ToggleButton::with_label(crate::tr!("Предпросмотр"));
        toggle.set_focus_on_click(false);
        toggle.set_tooltip_text(Some(crate::tr!("Предпросмотр файла под курсором (Ctrl+P)")));

        let title = gtk::Label::builder()
            .hexpand(true)
            .xalign(0.0)
            .ellipsize(pango::EllipsizeMode::Middle)
            .build();
        title.add_css_class("pane-title");
        let details = gtk::Label::new(None);
        details.add_css_class("dim-label");
        let heading = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        heading.set_margin_start(10);
        heading.set_margin_end(10);
        heading.set_margin_top(4);
        heading.set_margin_bottom(4);
        heading.append(&title);
        heading.append(&details);

        let message = gtk::Label::builder()
            .ellipsize(pango::EllipsizeMode::End)
            .margin_start(10)
            .margin_end(10)
            .build();
        message.add_css_class("dim-label");
        let view = gtk::TextView::builder()
            .editable(false)
            .cursor_visible(false)
            .monospace(true)
            .wrap_mode(gtk::WrapMode::WordChar)
            .left_margin(10)
            .right_margin(10)
            .top_margin(6)
            .bottom_margin(6)
            .build();
        view.update_property(&[gtk::accessible::Property::Label(crate::tr!(
            "Текст предпросмотра"
        ))]);
        let text = view.buffer();
        let scroll = gtk::ScrolledWindow::builder().child(&view).build();
        let picture = gtk::Picture::builder()
            .can_shrink(true)
            .margin_top(6)
            .margin_bottom(6)
            .margin_start(10)
            .margin_end(10)
            .build();
        picture.update_property(&[gtk::accessible::Property::Label(crate::tr!(
            "Изображение предпросмотра"
        ))]);

        let body = gtk::Stack::builder()
            .height_request(78)
            .vexpand(true)
            .build();
        body.add_child(&message);
        body.add_child(&scroll);
        body.add_child(&picture);
        let area = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .accessible_role(gtk::AccessibleRole::Region)
            .visible(false)
            .build();
        area.update_property(&[gtk::accessible::Property::Label(crate::tr!(
            "Панель предпросмотра"
        ))]);
        area.append(&heading);
        area.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        area.append(&body);
        let layout = gtk::Paned::builder()
            .orientation(gtk::Orientation::Vertical)
            .wide_handle(true)
            .vexpand(true)
            .start_child(split)
            .end_child(&area)
            .resize_start_child(true)
            .resize_end_child(false)
            .shrink_start_child(false)
            .shrink_end_child(false)
            .build();
        Self {
            toggle,
            layout,
            area,
            title,
            details,
            body,
            message,
            text,
            scroll,
            picture,
            target: RefCell::new(Target::Hidden),
            generation: Cell::new(0),
            idle: RefCell::new(None),
            debounce: RefCell::new(None),
            ready: Cell::new(false),
            reading: Cell::new(false),
        }
    }

    fn show_message(&self, message: &str) {
        self.body.set_visible_child(&self.message);
        self.message.set_text(message);
        self.message.set_tooltip_text(Some(message));
    }

    fn reset(&self, name: &str, message: &str) {
        self.title.set_text(name);
        self.title.set_tooltip_text(Some(name));
        self.details.set_text("");
        self.show_message(message);
        self.text.set_text("");
        self.picture.set_paintable(gdk::Paintable::NONE);
    }

    fn render(&self, content: preview::Content) {
        match content {
            preview::Content::Empty => self.show_message(crate::tr!("Файл пуст.")),
            preview::Content::Text { text, truncated } => {
                self.text.set_text(&text);
                if truncated {
                    self.details.set_text(crate::tr!("Показано начало файла"));
                }
                self.body.set_visible_child(&self.scroll);
                let adjustment = self.scroll.vadjustment();
                adjustment.set_value(adjustment.lower());
            }
            preview::Content::Image { pixels, dimensions } => {
                let (width, height) = pixels.dimensions();
                let bytes = glib::Bytes::from_owned(pixels.into_raw());
                let texture = gdk::MemoryTexture::new(
                    width as i32,
                    height as i32,
                    gdk::MemoryFormat::R8g8b8a8,
                    &bytes,
                    4 * width as usize,
                );
                self.picture.set_paintable(Some(&texture));
                self.details
                    .set_text(&crate::trf!("{} × {} пикс.", dimensions.0, dimensions.1));
                self.body.set_visible_child(&self.picture);
            }
        }
    }
}

impl Drop for InlinePreview {
    fn drop(&mut self) {
        for source in [&mut self.idle, &mut self.debounce] {
            if let Some(source) = source.get_mut().take() {
                source.remove();
            }
        }
    }
}

pub(super) fn connect(state: &Rc<Commander>) {
    let weak = Rc::downgrade(state);
    state.preview.toggle.connect_toggled(move |toggle| {
        let Some(state) = weak.upgrade() else { return };
        let restore_focus = !toggle.is_active()
            && state
                .window
                .upgrade()
                .and_then(|window| RootExt::focus(&window))
                .is_some_and(|focus| focus.is_ancestor(&state.preview.area));
        synchronize(&state);
        if restore_focus {
            state.focus_pane(state.active.get());
        }
    });
    for (i, pane) in state.panes.iter().enumerate() {
        let weak = Rc::downgrade(state);
        pane.connect_cursor_changed(move || {
            if let Some(state) = weak.upgrade() {
                schedule(&state, i);
            }
        });
        let weak = Rc::downgrade(state);
        pane.selection.connect_selection_changed(move |_, _, _| {
            if let Some(state) = weak.upgrade() {
                schedule(&state, i);
            }
        });
        let weak = Rc::downgrade(state);
        pane.selection.connect_items_changed(move |_, _, _, _| {
            if let Some(state) = weak.upgrade() {
                schedule(&state, i);
            }
        });
    }
}

pub(super) fn schedule(state: &Rc<Commander>, pane: usize) {
    let preview = &state.preview;
    if pane != state.active.get() || !preview.toggle.is_active() || preview.idle.borrow().is_some()
    {
        return;
    }
    // A listing or selection change can emit several signals before the
    // model and the tracked cursor agree. Inspect them after that update.
    let weak = Rc::downgrade(state);
    preview
        .idle
        .replace(Some(glib::idle_add_local_once(move || {
            if let Some(state) = weak.upgrade() {
                state.preview.idle.take();
                synchronize(&state);
            }
        })));
}

fn synchronize(state: &Rc<Commander>) {
    let preview = &state.preview;
    let i = state.active.get();
    let pane = &state.panes[i];
    let target = if !preview.toggle.is_active() {
        Target::Hidden
    } else if pane.loading.get() {
        Target::Loading
    } else if let Some((path, identity)) = pane.document_target() {
        Target::File {
            pane: i,
            path,
            identity,
        }
    } else {
        Target::NoFile
    };
    if *preview.target.borrow() == target {
        return;
    }
    let generation = preview.generation.get().wrapping_add(1);
    preview.generation.set(generation);
    preview.ready.set(false);
    if let Some(timer) = preview.debounce.take() {
        timer.remove();
    }
    let visible = target != Target::Hidden;
    if visible && !preview.area.is_visible() && !preview.layout.is_position_set() {
        let height = preview.layout.height();
        if height > 0 {
            preview
                .layout
                .set_position(height - (height / 3).clamp(135, 240));
        }
    }
    preview.area.set_visible(visible);
    match &target {
        Target::Hidden => preview.reset("", ""),
        Target::Loading => preview.reset(crate::tr!("Предпросмотр"), crate::tr!("Читаю каталог…")),
        Target::NoFile => preview.reset(
            crate::tr!("Предпросмотр"),
            crate::tr!("Выберите локальный файл в активной панели."),
        ),
        Target::File { path, .. } => {
            let name = files::display(path.file_name().unwrap_or(path.as_os_str()));
            preview.reset(&name, crate::tr!("Читаю файл…"));
            let weak = Rc::downgrade(state);
            preview
                .debounce
                .replace(Some(glib::timeout_add_local_once(DEBOUNCE, move || {
                    let Some(state) = weak.upgrade() else { return };
                    state.preview.debounce.take();
                    synchronize(&state);
                    if state.preview.generation.get() == generation {
                        state.preview.ready.set(true);
                        start_ready(&state);
                    }
                })));
        }
    }
    preview.target.replace(target);
}

fn start_ready(state: &Rc<Commander>) {
    let preview = &state.preview;
    if preview.reading.get() || !preview.ready.replace(false) {
        return;
    }
    let (path, identity) = match &*preview.target.borrow() {
        Target::File { path, identity, .. } => (path.clone(), *identity),
        _ => return,
    };
    // A running decode is not interrupted. Keep only the latest target
    // waiting and never publish a result from a previous generation.
    preview.reading.set(true);
    let generation = preview.generation.get();
    let weak = Rc::downgrade(state);
    glib::spawn_future_local(async move {
        let result = gio::spawn_blocking(move || preview::read(&path, identity)).await;
        let Some(state) = weak.upgrade() else { return };
        synchronize(&state);
        let preview = &state.preview;
        preview.reading.set(false);
        if preview.generation.get() == generation {
            match result {
                Ok(Ok(content)) => preview.render(content),
                Ok(Err(error)) => preview.show_message(&error.to_string()),
                Err(_) => preview.show_message(crate::tr!("Сбой фонового чтения файла.")),
            }
        }
        start_ready(&state);
    });
}
