use std::path::Path;

use gtk::{gio, glib, prelude::*};
use vte4::{PtyFlags, Terminal, TerminalExt, TerminalExtManual};

use super::Commander;

const TERMINAL_HEIGHT: i32 = 230;

/// Embedded terminal drawer. A fresh shell is started in the active local
/// folder each time the drawer is opened, so closing it also closes the PTY.
pub(super) struct Panel {
    pub root: gtk::Revealer,
    host: gtk::Box,
    location: gtk::Label,
}

impl Panel {
    pub(super) fn new() -> Self {
        let root = gtk::Revealer::builder()
            .transition_type(gtk::RevealerTransitionType::SlideUp)
            .transition_duration(160)
            .reveal_child(false)
            .build();
        root.add_css_class("embedded-terminal");
        // A hidden revealer still propagates its child's "expand" flag to the
        // vertical window box. Keep the drawer out of the layout while closed
        // and never let its terminal host compete with the file panes for
        // extra height.
        root.set_vexpand_set(true);
        root.set_vexpand(false);
        root.set_visible(false);
        root.connect_child_revealed_notify(|root| {
            if !root.reveals_child() && !root.is_child_revealed() {
                root.set_visible(false);
            }
        });

        let frame = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let header = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        header.add_css_class("terminal-header");
        let icon = gtk::Image::from_icon_name("utilities-terminal-symbolic");
        icon.set_pixel_size(16);
        header.append(&icon);
        let title = gtk::Label::new(Some(crate::tr!("Встроенный терминал")));
        title.add_css_class("heading");
        header.append(&title);
        let location = gtk::Label::new(None);
        location.set_xalign(0.0);
        location.set_hexpand(true);
        location.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        location.add_css_class("dim-label");
        header.append(&location);
        let close = gtk::Button::from_icon_name("window-close-symbolic");
        close.add_css_class("flat");
        close.set_tooltip_text(Some(crate::tr!("Закрыть терминал")));
        header.append(&close);
        frame.append(&header);

        let host = gtk::Box::new(gtk::Orientation::Vertical, 0);
        host.set_height_request(TERMINAL_HEIGHT);
        host.set_hexpand(true);
        // Keep the terminal at the drawer height instead of allowing its
        // expand flag to compete with the file panes for the remaining space.
        host.set_vexpand_set(true);
        host.set_vexpand(false);
        host.add_css_class("terminal-host");
        frame.append(&host);
        root.set_child(Some(&frame));

        let panel = Self {
            root,
            host,
            location,
        };
        let weak = panel.root.downgrade();
        let weak_host = panel.host.downgrade();
        close.connect_clicked(move |_| {
            if let Some(root) = weak.upgrade() {
                root.set_reveal_child(false);
            }
            if let Some(host) = weak_host.upgrade() {
                while let Some(child) = host.first_child() {
                    host.remove(&child);
                }
            }
        });
        panel
    }

    pub(super) fn hide(&self) {
        self.root.set_reveal_child(false);
        while let Some(child) = self.host.first_child() {
            self.host.remove(&child);
        }
    }

    pub(super) fn toggle(&self, state: &std::rc::Rc<Commander>) {
        if self.root.reveals_child() {
            self.hide();
            return;
        }
        let pane = &state.panes[state.active.get()];
        let Some(path) = pane.local_dir().filter(|path| path.is_dir()) else {
            state.set_status(crate::tr!(
                "Терминал можно открыть только в локальной папке."
            ));
            return;
        };
        self.open_at(state, &path);
    }

    fn open_at(&self, state: &std::rc::Rc<Commander>, path: &Path) {
        self.hide();
        let Some(directory) = path.to_str() else {
            state.set_status(crate::tr!(
                "Путь содержит символы, не поддерживаемые встроенным терминалом."
            ));
            return;
        };
        let terminal = Terminal::new();
        terminal.set_hexpand(true);
        terminal.set_vexpand_set(true);
        terminal.set_vexpand(false);
        terminal.set_scrollback_lines(10_000);
        terminal.set_mouse_autohide(true);
        terminal.set_allow_hyperlink(false);
        terminal.update_property(&[gtk::accessible::Property::Label(crate::tr!(
            "Встроенный терминал"
        ))]);
        // VTE reports its natural height for a full default grid, which makes
        // the drawer grow far beyond TERMINAL_HEIGHT. A scrolled window with
        // non-propagated natural height bounds the terminal without changing
        // how VTE manages its own scrollback.
        let terminal_scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Automatic)
            .vscrollbar_policy(gtk::PolicyType::Automatic)
            .min_content_height(TERMINAL_HEIGHT)
            .max_content_height(TERMINAL_HEIGHT)
            .propagate_natural_height(false)
            .hexpand(true)
            .child(&terminal)
            .build();
        terminal_scroller.set_vexpand_set(true);
        terminal_scroller.set_vexpand(false);
        self.host.append(&terminal_scroller);
        self.location.set_text(directory);
        self.root.set_visible(true);
        self.root.set_reveal_child(true);

        let shell = user_shell();
        let argv = [shell.as_str()];
        // VTE replaces the child environment with this list. Preserve the
        // desktop session (PATH, HOME, D-Bus, locale, SSH agent, etc.) and only
        // override the terminal capabilities.
        let environment = terminal_environment();
        let env = environment.iter().map(String::as_str).collect::<Vec<_>>();
        let weak = std::rc::Rc::downgrade(state);
        let weak_host = self.host.downgrade();
        let terminal_scroller_for_error = terminal_scroller.clone();
        terminal.spawn_async(
            PtyFlags::DEFAULT,
            Some(directory),
            &argv,
            &env,
            glib::SpawnFlags::SEARCH_PATH,
            || {},
            -1,
            None::<&gio::Cancellable>,
            move |result| {
                if let Err(error) = result {
                    if let Some(host) = weak_host.upgrade() {
                        host.remove(&terminal_scroller_for_error);
                    }
                    if let Some(state) = weak.upgrade() {
                        state.set_status(&crate::trf!(
                            "Не удалось запустить оболочку: {error}",
                            error = error
                        ));
                    }
                }
            },
        );
        terminal.grab_focus();
    }
}

fn terminal_environment() -> Vec<String> {
    let mut environment = std::env::vars_os()
        .map(|(key, value)| format!("{}={}", key.to_string_lossy(), value.to_string_lossy()))
        .collect::<Vec<_>>();
    for (key, value) in [("TERM", "xterm-256color"), ("COLORTERM", "truecolor")] {
        environment.retain(|item| item.split_once('=').is_none_or(|(name, _)| name != key));
        environment.push(format!("{key}={value}"));
    }
    environment
}

fn user_shell() -> String {
    let candidate = std::env::var_os("SHELL")
        .map(std::path::PathBuf::from)
        .filter(|path| path.is_absolute() && path.is_file());
    let fallback = ["/bin/bash", "/bin/sh"]
        .into_iter()
        .map(std::path::PathBuf::from)
        .find(|path| path.is_file());
    candidate
        .or(fallback)
        .unwrap_or_else(|| "/bin/sh".into())
        .to_string_lossy()
        .into_owned()
}
