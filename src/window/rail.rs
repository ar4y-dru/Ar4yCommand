use super::{Commander, context_menu, file_menu, file_shelf, workspaces};
use crate::{
    files::FileIdentity,
    locations::{Kind, Location, Place, RemoteUri},
    panel::Panel,
};
use gtk::{glib, prelude::*};
use std::{cell::RefCell, ffi::OsStr, io, path::Path, rc::Rc};

#[derive(Clone, Copy)]
enum Tool {
    Pack,
    Extract,
    Refresh,
    Shelf,
    Context,
    DesktopLink,
    Paste,
    Copy,
}

const TOOLS: [(Tool, &str, &str); 8] = [
    (Tool::Pack, "package-x-generic-symbolic", "Упаковать…"),
    (Tool::Extract, "folder-download-symbolic", "Распаковать…"),
    (
        Tool::Refresh,
        "view-refresh-symbolic",
        "Обновить активную панель с сохранением выделения",
    ),
    (Tool::Shelf, "folder-documents-symbolic", "Файловая полка…"),
    (
        Tool::Context,
        "view-more-symbolic",
        "Показать контекстное меню",
    ),
    (
        Tool::DesktopLink,
        "user-desktop-symbolic",
        "Создать ярлык папки на рабочем столе",
    ),
    (
        Tool::Paste,
        "edit-paste-symbolic",
        "Вставить из буфера обмена",
    ),
    (
        Tool::Copy,
        "edit-copy-symbolic",
        "Копировать в буфер обмена",
    ),
];

pub(super) struct Rail {
    pub root: gtk::Box,
    places: [gtk::Button; Place::ALL.len()],
    tools: [gtk::Button; TOOLS.len()],
    pinned_box: gtk::Box,
    pinned_separator: gtk::Separator,
    pinned_buttons: RefCell<Vec<(gtk::Button, RemoteUri)>>,
    pinned_signature: RefCell<Vec<(String, String)>>,
    pinned_icon: &'static str,
}

fn icon_button(icon: &str, size: i32, label: &str) -> gtk::Button {
    let image = gtk::Image::from_icon_name(icon);
    image.set_pixel_size(size);
    let button = gtk::Button::builder()
        .child(&image)
        .tooltip_text(label)
        .focus_on_click(false)
        .css_classes(["flat"])
        .build();
    button.update_property(&[gtk::accessible::Property::Label(label)]);
    button
}

impl Rail {
    pub(super) fn new(window: &gtk::Widget) -> Self {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 3);
        root.add_css_class("places-rail");
        root.update_property(&[gtk::accessible::Property::Label(
            "Центральная панель инструментов",
        )]);
        let toggle = icon_button("view-list-symbolic", 16, "Показать файловые команды");
        root.append(&toggle);
        root.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        let stack = gtk::Stack::new();
        stack.set_vhomogeneous(false);
        let scroll = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vscrollbar_policy(gtk::PolicyType::Automatic)
            .vexpand(true)
            .child(&stack)
            .build();
        root.append(&scroll);

        let places_page = gtk::Box::new(gtk::Orientation::Vertical, 3);
        let icons = gtk::IconTheme::for_display(&window.display());
        let mut index = 0;
        let places = Place::ALL.map(|place| {
            index += 1;
            if matches!(place, Place::Network) {
                places_page.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
            }
            let (colored, symbolic) = place.icon();
            let icon = if icons.has_icon(colored) {
                colored
            } else {
                symbolic
            };
            let button = icon_button(icon, 20, &format!("{} (Alt+{index})", place.label()));
            places_page.append(&button);
            button
        });
        let pinned_separator = gtk::Separator::new(gtk::Orientation::Horizontal);
        pinned_separator.set_visible(false);
        places_page.append(&pinned_separator);
        let pinned_box = gtk::Box::new(gtk::Orientation::Vertical, 3);
        pinned_box.set_visible(false);
        places_page.append(&pinned_box);
        places_page.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        places_page.append(&workspaces::link_toggle());
        stack.add_named(&places_page, Some("places"));

        let tools_page = gtk::Box::new(gtk::Orientation::Vertical, 3);
        let tools = TOOLS.map(|(_, icon, label)| {
            let button = icon_button(icon, 18, label);
            tools_page.append(&button);
            button
        });
        stack.add_named(&tools_page, Some("tools"));
        stack.set_visible_child_name("places");
        toggle.connect_clicked(move |button| {
            let show_tools = stack.visible_child_name().as_deref() == Some("places");
            let (page, icon, label) = if show_tools {
                ("tools", "folder-symbolic", "Показать быстрые переходы")
            } else {
                ("places", "view-list-symbolic", "Показать файловые команды")
            };
            stack.set_visible_child_name(page);
            scroll.vadjustment().set_value(0.0);
            if let Some(image) = button.child().and_downcast::<gtk::Image>() {
                image.set_icon_name(Some(icon));
            }
            button.set_tooltip_text(Some(label));
            button.update_property(&[gtk::accessible::Property::Label(label)]);
        });
        let pinned_icon = if icons.has_icon("folder-remote-symbolic") {
            "folder-remote-symbolic"
        } else if icons.has_icon("network-server-symbolic") {
            "network-server-symbolic"
        } else {
            "network-workgroup-symbolic"
        };
        Self {
            root,
            places,
            tools,
            pinned_box,
            pinned_separator,
            pinned_buttons: RefCell::new(Vec::new()),
            pinned_signature: RefCell::new(Vec::new()),
            pinned_icon,
        }
    }

    pub(super) fn sync_pinned(&self, state: &Rc<Commander>) {
        let favorites: Vec<_> = state
            .preferences
            .settings
            .network_favorites()
            .into_iter()
            .filter(|item| item.pinned)
            .collect();
        let signature = favorites
            .iter()
            .map(|item| (item.name.clone(), item.last.as_str().into()))
            .collect::<Vec<(String, String)>>();
        if *self.pinned_signature.borrow() == signature {
            return;
        }

        while let Some(child) = self.pinned_box.first_child() {
            self.pinned_box.remove(&child);
        }
        let mut buttons = Vec::with_capacity(favorites.len());
        for item in favorites {
            let tooltip = format!("{} — {}", item.name, item.last.as_str());
            let button = icon_button(self.pinned_icon, 20, &tooltip);
            let weak = Rc::downgrade(state);
            let uri = item.last.clone();
            button.connect_clicked(move |_| {
                if let Some(state) = weak.upgrade() {
                    let i = state.active.get();
                    if state.can_navigate() && !state.panes[i].loading.get() {
                        state.navigate(i, Location::Remote(uri.clone()));
                        state.focus_pane(i);
                    }
                }
            });
            self.pinned_box.append(&button);
            buttons.push((button, item.last));
        }
        self.pinned_box.set_visible(!buttons.is_empty());
        self.pinned_separator.set_visible(!buttons.is_empty());
        *self.pinned_buttons.borrow_mut() = buttons;
        *self.pinned_signature.borrow_mut() = signature;
        let current = state.panes[state.active.get()].location.borrow().clone();
        self.update_buttons(state, current.as_ref());
    }

    pub(super) fn update_buttons(&self, state: &Commander, current: Option<&Location>) {
        let can_navigate = state.can_navigate();
        for (button, destination) in self.places.iter().zip(&state.destinations) {
            button.set_sensitive(can_navigate);
            if current == Some(destination) {
                button.add_css_class("current-place");
            } else {
                button.remove_css_class("current-place");
            }
        }
        for (button, uri) in self.pinned_buttons.borrow().iter() {
            button.set_sensitive(can_navigate);
            if current == Some(&Location::Remote(uri.clone())) {
                button.add_css_class("current-place");
            } else {
                button.remove_css_class("current-place");
            }
        }
        let pane = &state.panes[state.active.get()];
        let ready = !pane.loading.get();
        let idle = ready && can_navigate && !state.file_operations_busy();
        let directory = matches!(current, Some(Location::Local(_)));
        let selected = pane.selected_rows();
        let single = (selected.size() == 1)
            .then(|| pane.item(selected.minimum()))
            .flatten();
        let archive = single.as_ref().is_some_and(|entry| {
            entry.kind == Kind::File
                && entry
                    .location
                    .local_path()
                    .is_some_and(crate::archive::supported)
        });
        let selected_folder = single.as_ref().is_some_and(|entry| {
            entry.kind == Kind::Directory
                && entry.identity.is_some()
                && entry.location.local_path().is_some()
        });
        for ((tool, _, _), button) in TOOLS.iter().zip(&self.tools) {
            button.set_sensitive(match tool {
                Tool::Pack => idle && directory && !selected.is_empty(),
                Tool::Extract => idle && archive,
                Tool::Refresh => ready && can_navigate && current.is_some(),
                Tool::Shelf => true,
                Tool::Context => ready && current.is_some(),
                Tool::DesktopLink => idle && (selected_folder || directory && selected.is_empty()),
                Tool::Paste => idle && directory,
                Tool::Copy => {
                    ready && current.is_some_and(Location::is_local_source) && !selected.is_empty()
                }
            });
        }
    }
}

pub(super) fn connect(state: &Rc<Commander>) {
    state.rail.sync_pinned(state);
    for (index, button) in state.rail.places.iter().enumerate() {
        let weak = Rc::downgrade(state);
        button.connect_clicked(move |_| {
            if let Some(state) = weak.upgrade() {
                state.open_place(index);
            }
        });
    }
    for ((tool, _, _), button) in TOOLS.into_iter().zip(&state.rail.tools) {
        let weak = Rc::downgrade(state);
        button.connect_clicked(move |_| {
            if let Some(state) = weak.upgrade() {
                activate(&state, tool);
            }
        });
    }
}

fn activate(state: &Rc<Commander>, tool: Tool) {
    let i = state.active.get();
    let pane = &state.panes[i];
    match tool {
        Tool::Pack => file_menu::activate(state, file_menu::Command::Pack),
        Tool::Extract => file_menu::activate(state, file_menu::Command::Extract),
        Tool::Refresh => state.refresh_panel(i),
        Tool::Shelf => file_shelf::open(state),
        Tool::Context => file_menu::activate(state, file_menu::Command::Context),
        Tool::DesktopLink => desktop_link(state, pane),
        Tool::Paste => {
            if let Some(path) = pane.local_dir().filter(|_| !pane.loading.get()) {
                context_menu::paste(state, path);
            }
        }
        Tool::Copy => {
            if !pane.loading.get() {
                context_menu::set_clipboard(state, pane.selected_files(), false);
            }
        }
    }
}

fn desktop_link(state: &Rc<Commander>, pane: &Panel) {
    if state.file_operations_busy() || !state.can_navigate() || pane.loading.get() {
        return;
    }
    let rows = pane.selected_rows();
    let source = match rows.size() {
        0 => pane.local_dir().map(|path| (path, None)),
        1 => pane.item(rows.minimum()).and_then(|entry| {
            if entry.kind != Kind::Directory {
                return None;
            }
            Some((
                entry.location.local_path()?.to_owned(),
                Some(entry.identity?),
            ))
        }),
        _ => None,
    };
    let Some((source, identity)) = source else {
        return;
    };
    let Some(desktop) = glib::user_special_dir(glib::UserDirectory::Desktop)
        .filter(|path| path.is_absolute() && *path != state.home)
    else {
        state.set_status("В системе не настроена отдельная папка рабочего стола.");
        return;
    };
    file_menu::run(
        state,
        "Создать ярлык папки на рабочем столе",
        move || link_to_desktop(&source, identity, &desktop),
        |state, _, ()| state.set_status("Ярлык папки создан на рабочем столе."),
    );
}

fn link_to_desktop(
    source: &Path,
    identity: Option<FileIdentity>,
    desktop: &Path,
) -> io::Result<()> {
    use rustix::fs::{Mode, OFlags, open, symlinkat};

    // Pin the destination directory; symlinkat publishes the link without overwriting anything.
    let dir = open(
        desktop,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| {
        io::Error::other(format!("Не удалось открыть папку рабочего стола: {error}"))
    })?;
    if let Some(identity) = identity {
        identity.verify(source)?;
    }
    if !std::fs::symlink_metadata(source)?.is_dir() {
        return Err(io::Error::other("Исходная папка недоступна."));
    }
    let name = source
        .file_name()
        .unwrap_or_else(|| OsStr::new("Корневая папка"));
    match symlinkat(source, dir, name) {
        Ok(()) => Ok(()),
        Err(rustix::io::Errno::EXIST) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "На рабочем столе уже есть объект с таким именем.",
        )),
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn folder_shortcut_never_replaces_an_existing_object() -> io::Result<()> {
        let fixture = tempfile::tempdir()?;
        let source = fixture.path().join("folder");
        let desktop = fixture.path().join("Desktop");
        fs::create_dir(&source)?;
        fs::create_dir(&desktop)?;
        let identity = Some(FileIdentity::from_path(&source)?);
        let link = desktop.join("folder");
        fs::write(&link, "keep this file")?;
        assert_eq!(
            link_to_desktop(&source, identity, &desktop)
                .unwrap_err()
                .kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(fs::read_to_string(&link)?, "keep this file");
        fs::remove_file(&link)?;
        link_to_desktop(&source, identity, &desktop)?;
        assert_eq!(fs::read_link(&link)?, source);
        Ok(())
    }
}
