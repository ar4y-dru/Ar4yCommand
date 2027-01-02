//! F3 lives in the main window. The file panels and their selections stay
//! mounted underneath, including while a slow plugin starts or stops.
use super::*;
use crate::{locations::Entry, preview, wlx};

mod html;
mod layout;
mod source;
mod text;
pub(super) use source::{open, open_archive, open_wfx};

#[derive(Clone)]
struct Visit {
    file: Arc<preview::Document>,
    label: String,
    root: Option<PathBuf>,
    anchor: Option<String>,
    partial: bool,
}

enum Native {
    Message(String),
    Text {
        text: String,
        html: Option<html::Page>,
        truncated: bool,
    },
    Picture {
        texture: gdk::Texture,
        dimensions: (u32, u32),
    },
}

pub(super) struct Panel {
    pages: gtk::Stack,
    headers: gtk::Stack,
    title: gtk::Label,
    back: gtk::Button,
    forward: gtk::Button,
    close: gtk::Button,
    mode: gtk::ComboBoxText,
    external: gtk::Button,
    spinner: gtk::Spinner,
    wrap: gtk::ToggleButton,
    smaller: gtk::Button,
    larger: gtk::Button,
    reset: gtk::Button,
    find: gtk::Button,
    search: gtk::Box,
    query: gtk::SearchEntry,
    previous: gtk::Button,
    next: gtk::Button,
    dismiss: gtk::Button,
    surface: gtk::Stack,
    text: gtk::TextView,
    text_area: gtk::ScrolledWindow,
    picture: gtk::Picture,
    image_area: gtk::ScrolledWindow,
    message: gtk::Label,
    status: gtk::Label,

    history: RefCell<Vec<Visit>>,
    index: Cell<usize>,
    ticket: Cell<u64>,
    cancel: RefCell<Option<wfx_panel::CancelOnDrop>>,
    native: RefCell<Option<Native>>,
    scale: RefCell<Option<gtk::TextTag>>,
    display: RefCell<Option<wlx::Display>>,
    plugin: RefCell<Option<String>>,
    timer: RefCell<Option<glib::SourceId>>,
    updating: Cell<bool>,
    zoom: Cell<i32>,
}

impl Panel {
    pub(super) fn visible(&self) -> bool {
        self.pages.visible_child_name().as_deref() == Some("viewer")
    }

    fn current(&self) -> Option<Visit> {
        self.history.borrow().get(self.index.get()).cloned()
    }

    pub(super) fn set_status(&self, text: &str) {
        self.status.set_text(text);
        self.status.set_tooltip_text(Some(text));
    }

    fn stop_wlx(&self) {
        if let Some(source) = self.timer.take() {
            source.remove();
        }
        self.display.take();
        self.spinner.stop();
    }

    fn next_ticket(&self) -> u64 {
        let next = self.ticket.get().wrapping_add(1);
        self.ticket.set(next);
        self.cancel.take();
        self.stop_wlx();
        next
    }

    fn reset_document(&self) {
        self.native.take();
        self.plugin.take();
        self.scale.take();
        self.reset_text_scroll();
        // GTK 4.14 can still validate the text layout after the stack switches
        // pages. Keep its buffer and marks alive until the next document.
        self.text.buffer().set_text("");
        self.picture.set_paintable(None::<&gdk::Paintable>);
        self.picture.set_size_request(-1, -1);
        self.search.set_visible(false);
        self.query.set_text("");
        self.external.set_visible(false);
        self.mode.set_sensitive(false);
        self.back.set_sensitive(false);
        self.forward.set_sensitive(false);
    }

    fn navigation(&self) {
        self.back.set_sensitive(self.index.get() > 0);
        self.forward
            .set_sensitive(self.index.get() + 1 < self.history.borrow().len());
    }

    fn show(&self, page: &str) {
        self.surface.set_visible_child_name(page);
        let text = page == "text";
        self.find.set_sensitive(text);
        self.wrap.set_visible(text);
        if !text {
            self.search.set_visible(false);
        }
        for control in [&self.larger, &self.smaller, &self.reset] {
            control.set_sensitive(page != "message");
        }
        self.zoom.set(0);
        self.zoom_by(0);
    }

    fn is_text(&self) -> bool {
        self.surface.visible_child_name().as_deref() == Some("text")
    }

    fn zoom_by(&self, steps: i32) {
        if self.surface.visible_child_name().as_deref() == Some("message") {
            self.reset.set_label("100%");
            return;
        }
        let text = self.is_text();
        let mut level = self.zoom.get();
        if steps == 0 {
            level = 0;
        } else if !text && self.picture.halign() == gtk::Align::Fill {
            let width = self
                .picture
                .paintable()
                .map(|p| p.intrinsic_width())
                .unwrap_or(1);
            let height = self
                .picture
                .paintable()
                .map(|p| p.intrinsic_height())
                .unwrap_or(1);
            let fit = (f64::from(self.image_area.width().max(1)) / f64::from(width.max(1)))
                .min(f64::from(self.image_area.height().max(1)) / f64::from(height.max(1)));
            level = fit.log(1.2).round() as i32 + steps;
        } else {
            level += steps;
        }
        let level = level.clamp(if text { -4 } else { -12 }, 8);
        self.zoom.set(level);
        let factor = 1.2_f64.powi(level);
        if text {
            if let Some(scale) = self.scale.borrow().as_ref() {
                scale.set_scale(factor);
            }
        } else {
            let fit = steps == 0;
            if fit {
                self.picture.set_size_request(-1, -1);
                self.image_area
                    .set_policy(gtk::PolicyType::Never, gtk::PolicyType::Never);
                self.picture.set_halign(gtk::Align::Fill);
                self.picture.set_valign(gtk::Align::Fill);
                self.reset.set_label(crate::tr!("Вписать"));
                return;
            }
            self.image_area
                .set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Automatic);
            self.picture.set_halign(gtk::Align::Center);
            self.picture.set_valign(gtk::Align::Center);
            if let Some(image) = self.picture.paintable() {
                let side = |size: i32| (f64::from(size) * factor).round().max(1.0) as i32;
                self.picture.set_size_request(
                    side(image.intrinsic_width()),
                    side(image.intrinsic_height()),
                );
            }
        }
        self.reset.set_label(&format!("{:.0}%", factor * 100.0));
    }

    fn show_native(&self) {
        let native = self.native.borrow();
        match native.as_ref() {
            Some(Native::Text {
                text,
                html,
                truncated,
            }) => {
                let page = html
                    .as_ref()
                    .filter(|_| self.mode.active_id().as_deref() != Some("source"));
                self.set_text(text, page);
                self.show("text");
                let kind = if page.is_some() { "HTML" } else { "UTF-8" };
                let info = if *truncated || page.is_some_and(|page| page.truncated) {
                    crate::tr!("Показано начало файла")
                } else {
                    crate::tr!("Просмотр")
                };
                self.set_status(&format!("{kind}  ·  {info}  ·  Ctrl+F"));
                self.text.grab_focus();
            }
            Some(Native::Picture {
                texture,
                dimensions: (width, height),
            }) => {
                self.picture.set_paintable(Some(texture));
                self.show("picture");
                self.set_status(&format!("{width} × {height}  ·  Ctrl+− / Ctrl++"));
                self.image_area.grab_focus();
            }
            Some(Native::Message(message)) => {
                self.message.set_text(message);
                self.show("message");
                self.set_status(crate::tr!("Встроенный просмотр"));
            }
            None => {}
        }
    }

    fn frame(&self, id: String, frame: wlx::Frame) {
        let format = if frame.channels == 4 {
            gdk::MemoryFormat::R8g8b8a8
        } else {
            gdk::MemoryFormat::R8g8b8
        };
        let texture = gdk::MemoryTexture::new(
            frame.width as i32,
            frame.height as i32,
            format,
            &glib::Bytes::from_owned(frame.pixels),
            (frame.width * frame.channels) as usize,
        );
        self.picture.set_paintable(Some(&texture));
        if self.spinner.is_spinning() {
            self.show("picture");
            self.image_area.grab_focus();
            self.external.set_visible(true);
            self.set_status(&crate::trf!(
                "WLX · {} · Для управления откройте окно плагина.",
                id
            ));
            self.plugin.replace(Some(id));
            self.spinner.stop();
        }
    }
}

fn close(state: &Rc<Commander>) {
    let panel = &state.viewer;
    panel.next_ticket();
    panel.reset_document();
    panel.history.borrow_mut().clear();
    panel.index.set(0);
    panel.headers.set_visible_child_name("files");
    panel.pages.set_visible_child_name("files");
    state.focus_pane(state.active.get());
}

fn mode_changed(state: &Rc<Commander>, interactive: bool) {
    let panel = &state.viewer;
    if panel.updating.get() || !panel.visible() || !panel.mode.is_sensitive() {
        return;
    }
    let Some(visit) = panel.current() else { return };
    panel.stop_wlx();
    let mode = panel.mode.active_id().unwrap_or_default();
    let id = if interactive {
        panel.plugin.borrow().clone()
    } else {
        mode.strip_prefix("wlx:").map(str::to_owned)
    };
    panel.plugin.replace(id.clone());
    panel.external.set_visible(id.is_some() && !interactive);
    panel.show_native();
    if visit.partial || (id.is_none() && mode != "auto") {
        return;
    }
    let size = (
        panel.surface.width().max(640),
        panel.surface.height().max(360),
    );
    let display = match wlx::Display::start(visit.file, id, interactive, size) {
        Ok(display) => display,
        Err(message) => return panel.set_status(&message),
    };
    panel.display.replace(Some(display));
    panel.spinner.start();
    let weak = Rc::downgrade(state);
    let timer = glib::timeout_add_local(Duration::from_millis(75), move || {
        let Some(state) = weak.upgrade() else {
            return glib::ControlFlow::Break;
        };
        let panel = &state.viewer;
        let event = panel
            .display
            .borrow()
            .as_ref()
            .and_then(wlx::Display::event);
        match event {
            None => return glib::ControlFlow::Continue,
            Some(wlx::Event::Frame(id, frame)) => {
                panel.frame(id, frame);
                return glib::ControlFlow::Continue;
            }
            Some(wlx::Event::Window(id)) => {
                panel.spinner.stop();
                panel.set_status(&crate::trf!("WLX · {} · Открыто окно плагина.", id));
                return glib::ControlFlow::Continue;
            }
            Some(wlx::Event::Unmatched) => {}
            Some(wlx::Event::Closed) => {
                panel.show_native();
                panel.external.set_visible(panel.plugin.borrow().is_some());
            }
            Some(wlx::Event::Error(id, message)) => {
                panel.show_native();
                panel.external.set_visible(id.is_some());
                panel.set_status(&format!(
                    "WLX · {}  ·  {message}",
                    id.as_deref().unwrap_or_default()
                ));
                panel.plugin.replace(id);
            }
        }
        panel.spinner.stop();
        panel.display.take();
        panel.timer.take();
        glib::ControlFlow::Break
    });
    panel.timer.replace(Some(timer));
}

fn on_click(
    state: &Rc<Commander>,
    button: &gtk::Button,
    handler: impl Fn(&Rc<Commander>) + 'static,
) {
    let weak = Rc::downgrade(state);
    button.connect_clicked(move |_| {
        if let Some(state) = weak.upgrade() {
            handler(&state);
        }
    });
}

pub(super) fn connect(state: &Rc<Commander>) {
    let panel = &state.viewer;
    on_click(state, &panel.close, close);
    on_click(state, &panel.back, |s| source::history(s, -1));
    on_click(state, &panel.forward, |s| source::history(s, 1));
    on_click(state, &panel.smaller, |s| s.viewer.zoom_by(-1));
    on_click(state, &panel.larger, |s| s.viewer.zoom_by(1));
    on_click(state, &panel.reset, |s| s.viewer.zoom_by(0));
    on_click(state, &panel.external, |s| mode_changed(s, true));
    let weak = Rc::downgrade(state);
    panel.mode.connect_changed(move |_| {
        if let Some(state) = weak.upgrade() {
            mode_changed(&state, false);
        }
    });
    text::connect(state);
}

pub(super) fn key(
    state: &Rc<Commander>,
    key: gdk::Key,
    modifiers: gdk::ModifierType,
) -> glib::Propagation {
    use gdk::{Key as K, ModifierType as M};
    let panel = &state.viewer;
    let mask =
        modifiers & (M::CONTROL_MASK | M::SHIFT_MASK | M::ALT_MASK | M::META_MASK | M::SUPER_MASK);
    match (key, mask) {
        (K::Escape, m) if m.is_empty() && panel.search.is_visible() => panel.toggle_search(false),
        (K::Escape, m) if m.is_empty() => close(state),
        (K::w | K::W, M::CONTROL_MASK) => close(state),
        (K::Left, M::ALT_MASK) => source::history(state, -1),
        (K::Right, M::ALT_MASK) => source::history(state, 1),
        (K::f | K::F, M::CONTROL_MASK) => panel.toggle_search(true),
        (K::F3, m) if panel.search.is_visible() => panel.find_text(m == M::SHIFT_MASK, false),
        (K::F3, m) if m.is_empty() => close(state),
        (K::Return | K::KP_Enter, M::SHIFT_MASK) if panel.search.is_visible() => {
            panel.find_text(true, false)
        }
        (K::plus | K::equal | K::KP_Add, m) if m - M::SHIFT_MASK == M::CONTROL_MASK => {
            panel.zoom_by(1)
        }
        (K::minus | K::KP_Subtract, M::CONTROL_MASK) => panel.zoom_by(-1),
        (K::_0 | K::KP_0, M::CONTROL_MASK) => panel.zoom_by(0),
        (K::u | K::U, M::CONTROL_MASK)
            if matches!(
                panel.native.borrow().as_ref(),
                Some(Native::Text { html: Some(_), .. })
            ) =>
        {
            let source = panel.mode.active_id().as_deref() == Some("source");
            panel
                .mode
                .set_active_id(Some(if source { "native" } else { "source" }));
        }
        (K::Tab | K::ISO_Left_Tab, m)
            if panel.text.has_focus() && panel.jump_link(m == M::SHIFT_MASK) => {}
        (K::Return | K::KP_Enter, m) if m.is_empty() && panel.text.has_focus() => {
            if let Some(link) = panel.link_at(panel.text.buffer().cursor_position()) {
                source::follow(state, &link);
            }
        }
        _ => return glib::Propagation::Proceed,
    }
    glib::Propagation::Stop
}
