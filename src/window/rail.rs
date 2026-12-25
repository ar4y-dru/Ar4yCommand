use super::{Commander, context_menu, file_menu, file_shelf, workspaces};
use crate::{
    files::{self, FileIdentity},
    locations::{Kind, Listing, Location, Place, RemoteUri},
    panel::Panel,
    settings::NetworkResource,
};
use gtk::{gio, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    ffi::OsStr,
    io,
    path::{Path, PathBuf},
    rc::Rc,
};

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
    Terminal,
}

const TOOLS: [(Tool, &str, &str); 9] = [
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
        Tool::Terminal,
        "utilities-terminal-symbolic",
        "Встроенный терминал",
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

#[derive(Clone, PartialEq, Eq)]
enum PinnedTarget {
    Local(PathBuf),
    Remote(RemoteUri),
}

impl PinnedTarget {
    fn location(&self) -> Location {
        match self {
            Self::Local(path) => Location::Local(path.clone()),
            Self::Remote(uri) => Location::Remote(uri.clone()),
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
enum PinnedRemoval {
    Local(PathBuf),
    NetworkFavorite(RemoteUri),
    NetworkResource { favorite: RemoteUri, uri: RemoteUri },
}

#[derive(Clone)]
struct PinnedItem {
    label: String,
    tooltip: String,
    target: PinnedTarget,
    removal: PinnedRemoval,
    icon: &'static str,
}

pub(super) struct Rail {
    pub root: gtk::Box,
    places: [gtk::Button; Place::ALL.len()],
    tools: [gtk::Button; TOOLS.len()],
    pinned_box: gtk::Box,
    pinned_separator: gtk::Separator,
    pinned_buttons: RefCell<Vec<(gtk::Button, PinnedTarget)>>,
    pinned_signature: RefCell<Vec<(String, String, PinnedTarget, PinnedRemoval)>>,
    pinned_icon: &'static str,
    local_icon: &'static str,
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
        root.update_property(&[gtk::accessible::Property::Label(crate::tr!(
            "Центральная панель инструментов"
        ))]);
        let toggle = icon_button(
            "view-list-symbolic",
            16,
            crate::tr!("Показать файловые команды"),
        );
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
            let button = icon_button(icon, 18, crate::tr!(label));
            tools_page.append(&button);
            button
        });
        stack.add_named(&tools_page, Some("tools"));
        stack.set_visible_child_name("places");
        toggle.connect_clicked(move |button| {
            let show_tools = stack.visible_child_name().as_deref() == Some("places");
            let (page, icon, label) = if show_tools {
                (
                    "tools",
                    "folder-symbolic",
                    crate::tr!("Показать быстрые переходы"),
                )
            } else {
                (
                    "places",
                    "view-list-symbolic",
                    crate::tr!("Показать файловые команды"),
                )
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
        let local_icon = if icons.has_icon("folder") {
            "folder"
        } else {
            "folder-symbolic"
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
            local_icon,
        }
    }

    pub(super) fn remember_remote_listing(&self, state: &Rc<Commander>, listing: &Listing) {
        let Location::Remote(parent) = &listing.location else {
            return;
        };
        if !is_smb_server_root(parent) {
            return;
        }
        let discovered = smb_listing_resources(parent, listing);

        let settings = &state.preferences.settings;
        let mut favorites = settings.network_favorites();
        let mut changed = false;
        for favorite in &mut favorites {
            if favorite.root != *parent {
                continue;
            }
            let resources = visible_network_resources(&discovered, &favorite.dismissed_resources);
            if favorite.resources != resources {
                favorite.resources = resources.clone();
                changed = true;
            }
            if !resources.is_empty() && !favorite.pinned && !favorite.suppressed {
                favorite.pinned = true;
                changed = true;
            }
        }
        if changed {
            settings.set_network_favorites(&favorites);
            if let Err(error) = settings.save() {
                state.set_status(&crate::trf!(
                    "Не удалось сохранить сетевые папки на центральной панели: {error}",
                    error = error
                ));
            }
            self.sync_pinned(state);
        }
    }

    pub(super) fn sync_pinned(&self, state: &Rc<Commander>) {
        let mut items = Vec::new();
        for path in state.preferences.settings.favorites() {
            let label = path
                .file_name()
                .map(files::display)
                .unwrap_or_else(|| files::display(path.as_os_str()));
            let tooltip = if path.file_name().is_some() {
                format!("{label} — {}", files::display(path.as_os_str()))
            } else {
                label.clone()
            };
            push_pinned(
                &mut items,
                PinnedItem {
                    label,
                    tooltip,
                    removal: PinnedRemoval::Local(path.clone()),
                    target: PinnedTarget::Local(path),
                    icon: self.local_icon,
                },
            );
        }

        let favorites = state
            .preferences
            .settings
            .network_favorites()
            .into_iter()
            .filter(|item| item.pinned);
        for item in favorites {
            let favorite_root = item.root.clone();
            push_pinned(
                &mut items,
                PinnedItem {
                    label: item.name.clone(),
                    tooltip: format!("{} — {}", item.name, item.last.as_str()),
                    target: PinnedTarget::Remote(item.last),
                    removal: PinnedRemoval::NetworkFavorite(item.root),
                    icon: self.pinned_icon,
                },
            );
            for resource in item.resources {
                let uri = resource.uri.clone();
                push_pinned(
                    &mut items,
                    PinnedItem {
                        label: resource.name.clone(),
                        tooltip: format!("{} — {}", resource.name, resource.uri.as_str()),
                        target: PinnedTarget::Remote(resource.uri),
                        removal: PinnedRemoval::NetworkResource {
                            favorite: favorite_root.clone(),
                            uri,
                        },
                        icon: self.pinned_icon,
                    },
                );
            }
        }

        let signature = items
            .iter()
            .map(|item| {
                (
                    item.label.clone(),
                    item.tooltip.clone(),
                    item.target.clone(),
                    item.removal.clone(),
                )
            })
            .collect::<Vec<(String, String, PinnedTarget, PinnedRemoval)>>();
        if *self.pinned_signature.borrow() == signature {
            return;
        }

        while let Some(child) = self.pinned_box.first_child() {
            self.pinned_box.remove(&child);
        }
        let mut buttons = Vec::with_capacity(items.len());
        for item in items {
            let button = icon_button(item.icon, 20, &item.tooltip);
            let weak = Rc::downgrade(state);
            let destination = item.target.location();
            let target = item.target;
            button.connect_clicked(move |_| {
                if let Some(state) = weak.upgrade() {
                    let i = state.active.get();
                    if state.can_navigate() && !state.panes[i].loading.get() {
                        state.navigate(i, destination.clone());
                        state.focus_pane(i);
                    }
                }
            });
            install_pinned_menu(&button, state, item.removal);
            self.pinned_box.append(&button);
            buttons.push((button, target));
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
        for (button, target) in self.pinned_buttons.borrow().iter() {
            button.set_sensitive(can_navigate);
            if current == Some(&target.location()) {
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
                Tool::Terminal => ready && can_navigate && directory,
                Tool::Paste => idle && directory,
                Tool::Copy => {
                    ready && current.is_some_and(Location::is_local_source) && !selected.is_empty()
                }
            });
        }
    }
}

fn install_pinned_menu(button: &gtk::Button, state: &Rc<Commander>, removal: PinnedRemoval) {
    let menu = gio::Menu::new();
    menu.append(
        Some(crate::tr!("Убрать с центральной панели")),
        Some("pinned.remove"),
    );

    let popover = gtk::PopoverMenu::from_model(Some(&menu));
    popover.set_has_arrow(false);
    let actions = gio::SimpleActionGroup::new();
    let action = gio::SimpleAction::new("remove", None);
    let pending_removal = Rc::new(Cell::new(false));
    let pending_for_action = Rc::clone(&pending_removal);
    let popover_for_action = popover.downgrade();
    action.connect_activate(move |_, _| {
        pending_for_action.set(true);
        if let Some(popover) = popover_for_action.upgrade() {
            popover.popdown();
        }
    });
    actions.add_action(&action);
    popover.insert_action_group("pinned", Some(&actions));

    let weak = Rc::downgrade(state);
    let removal = removal.clone();
    popover.connect_closed(move |popover| {
        let weak_popover = popover.downgrade();
        let weak_state = weak.clone();
        let pending_removal = Rc::clone(&pending_removal);
        let removal = removal.clone();
        glib::idle_add_local_once(move || {
            if let Some(popover) = weak_popover
                .upgrade()
                .filter(|popover| popover.parent().is_some())
            {
                popover.unparent();
            }
            if pending_removal.replace(false) {
                if let Some(state) = weak_state.upgrade() {
                    remove_pinned(&state, &removal);
                }
            }
        });
    });

    let popup = popover.clone();
    let click = gtk::GestureClick::builder().button(3).build();
    click.connect_pressed(move |gesture, _, _, _| {
        let Some(button) = gesture.widget().and_downcast::<gtk::Button>() else {
            return;
        };
        if popup.parent().is_none() {
            popup.set_parent(&button);
        }
        popup.popup();
    });
    button.add_controller(click);
}

fn remove_pinned(state: &Rc<Commander>, removal: &PinnedRemoval) {
    match removal {
        PinnedRemoval::Local(path) => context_menu::favorite(state, path, true),
        PinnedRemoval::NetworkFavorite(favorite) => {
            remove_network_pinned(state, favorite, None);
        }
        PinnedRemoval::NetworkResource { favorite, uri } => {
            remove_network_pinned(state, favorite, Some(uri));
        }
    }
}

fn remove_network_pinned(
    state: &Rc<Commander>,
    favorite_root: &RemoteUri,
    resource: Option<&RemoteUri>,
) {
    let settings = &state.preferences.settings;
    let mut favorites = settings.network_favorites();
    if !dismiss_network_pin(&mut favorites, favorite_root, resource) {
        return;
    }
    settings.set_network_favorites(&favorites);
    if let Err(error) = settings.save() {
        state.set_status(&crate::trf!(
            "Не удалось сохранить сетевые папки на центральной панели: {error}",
            error = error
        ));
    }
    state.rail.sync_pinned(state);
}

fn smb_listing_resources(parent: &RemoteUri, listing: &Listing) -> Vec<NetworkResource> {
    listing
        .entries
        .iter()
        .filter_map(|entry| {
            if !matches!(entry.kind, Kind::Directory | Kind::Network) {
                return None;
            }
            let Location::Remote(uri) = &entry.location else {
                return None;
            };
            (uri != parent).then(|| NetworkResource {
                name: entry.name.clone(),
                uri: uri.clone(),
            })
        })
        .collect()
}

fn dismiss_network_pin(
    favorites: &mut [crate::settings::NetworkFavorite],
    favorite_root: &RemoteUri,
    resource: Option<&RemoteUri>,
) -> bool {
    let mut changed = false;
    for favorite in favorites {
        if favorite.root != *favorite_root {
            continue;
        }
        if let Some(uri) = resource {
            let previous = favorite.resources.len();
            favorite.resources.retain(|item| item.uri != *uri);
            if previous != favorite.resources.len() {
                changed = true;
            }
            if !favorite.dismissed_resources.contains(uri) {
                favorite.dismissed_resources.push(uri.clone());
                changed = true;
            }
        } else if favorite.pinned || !favorite.suppressed {
            favorite.pinned = false;
            favorite.suppressed = true;
            changed = true;
        }
    }
    changed
}

fn visible_network_resources(
    resources: &[NetworkResource],
    dismissed: &[RemoteUri],
) -> Vec<NetworkResource> {
    resources
        .iter()
        .filter(|resource| !dismissed.contains(&resource.uri))
        .cloned()
        .collect()
}

fn push_pinned(items: &mut Vec<PinnedItem>, item: PinnedItem) {
    if !items.iter().any(|existing| existing.target == item.target) {
        items.push(item);
    }
}

fn is_smb_server_root(uri: &RemoteUri) -> bool {
    let Some(rest) = uri.as_str().strip_prefix("smb://") else {
        return false;
    };
    let address = rest.trim_end_matches('/');
    !address.is_empty() && !address.contains('/')
}

pub(super) fn connect(state: &Rc<Commander>) {
    state.rail.sync_pinned(state);
    prime_pinned_network_roots(state);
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

fn prime_pinned_network_roots(state: &Rc<Commander>) {
    let roots = state
        .preferences
        .settings
        .network_favorites()
        .into_iter()
        .filter(|favorite| favorite.pinned && is_smb_server_root(&favorite.root))
        .map(|favorite| favorite.root)
        .collect::<Vec<_>>();
    for root in roots {
        let weak = Rc::downgrade(state);
        glib::spawn_future_local(async move {
            let Ok(listing) = crate::locations::scan_remote(root, false).await else {
                return;
            };
            if let Some(state) = weak.upgrade() {
                state.rail.remember_remote_listing(&state, &listing);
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
        Tool::Terminal => state.terminal.toggle(state),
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
        state.set_status(crate::tr!(
            "В системе не настроена отдельная папка рабочего стола."
        ));
        return;
    };
    file_menu::run(
        state,
        crate::tr!("Создать ярлык папки на рабочем столе"),
        move || link_to_desktop(&source, identity, &desktop),
        |state, _, ()| state.set_status(crate::tr!("Ярлык папки создан на рабочем столе.")),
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
        io::Error::other(crate::trf!(
            "Не удалось открыть папку рабочего стола: {error}",
            error = error
        ))
    })?;
    if let Some(identity) = identity {
        identity.verify(source)?;
    }
    if !std::fs::symlink_metadata(source)?.is_dir() {
        return Err(io::Error::other(crate::tr!("Исходная папка недоступна.")));
    }
    let name = source
        .file_name()
        .unwrap_or_else(|| OsStr::new(crate::tr!("Корневая папка")));
    match symlinkat(source, dir, name) {
        Ok(()) => Ok(()),
        Err(rustix::io::Errno::EXIST) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            crate::tr!("На рабочем столе уже есть объект с таким именем."),
        )),
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::Settings;
    use std::fs;

    fn network_favorite(
        root: &str,
        resources: Vec<NetworkResource>,
        dismissed_resources: Vec<RemoteUri>,
    ) -> crate::settings::NetworkFavorite {
        let root = RemoteUri::parse(root).unwrap();
        crate::settings::NetworkFavorite {
            name: "Synology NAS".into(),
            last: root.clone(),
            root,
            pinned: true,
            suppressed: false,
            resources,
            dismissed_resources,
        }
    }

    fn remote_entry(name: &str, uri: &str, kind: Kind) -> crate::locations::Entry {
        crate::locations::Entry {
            location: Location::Remote(RemoteUri::parse(uri).unwrap()),
            name: name.into(),
            kind,
            size: None,
            modified: None,
            identity: None,
            remote_identity: None,
            label: None,
        }
    }

    #[test]
    fn discovers_synology_smb_folders_from_a_server_listing() {
        let parent = RemoteUri::parse("smb://nas.local/").unwrap();
        let listing = Listing {
            location: Location::Remote(parent.clone()),
            entries: vec![
                remote_entry("Downloads", "smb://nas.local/Downloads", Kind::Directory),
                remote_entry("Documents", "smb://nas.local/Documents", Kind::Network),
                remote_entry("note.txt", "smb://nas.local/note.txt", Kind::File),
            ],
            vanished: 0,
        };
        let resources = smb_listing_resources(&parent, &listing);
        assert_eq!(resources.len(), 2);
        assert_eq!(resources[0].name, "Downloads");
        assert_eq!(resources[1].uri.as_str(), "smb://nas.local/Documents");
    }

    #[test]
    fn removing_one_network_resource_keeps_the_other_resource() {
        let root = "smb://nas.local/";
        let downloads = RemoteUri::parse("smb://nas.local/Downloads").unwrap();
        let documents = RemoteUri::parse("smb://nas.local/Documents").unwrap();
        let mut favorites = vec![network_favorite(
            root,
            vec![
                NetworkResource {
                    name: "Downloads".into(),
                    uri: downloads.clone(),
                },
                NetworkResource {
                    name: "Documents".into(),
                    uri: documents.clone(),
                },
            ],
            Vec::new(),
        )];
        assert!(dismiss_network_pin(
            &mut favorites,
            &RemoteUri::parse(root).unwrap(),
            Some(&downloads)
        ));
        assert_eq!(favorites[0].resources.len(), 1);
        assert_eq!(favorites[0].resources[0].uri, documents);
        assert_eq!(favorites[0].dismissed_resources, vec![downloads]);
        assert!(favorites[0].pinned);
    }

    #[test]
    fn dismissed_resource_survives_settings_round_trip_and_stale_keys_are_cleared() {
        let settings = Settings::from_serialized("");
        let root = RemoteUri::parse("smb://nas.local/").unwrap();
        let downloads = RemoteUri::parse("smb://nas.local/Downloads").unwrap();
        let documents = RemoteUri::parse("smb://nas.local/Documents").unwrap();
        settings.set_network_favorites(&[network_favorite(
            root.as_str(),
            vec![
                NetworkResource {
                    name: "Downloads".into(),
                    uri: downloads.clone(),
                },
                NetworkResource {
                    name: "Documents".into(),
                    uri: documents.clone(),
                },
            ],
            Vec::new(),
        )]);
        let mut favorites = settings.network_favorites();
        favorites[0].resources.retain(|item| item.uri != downloads);
        favorites[0].dismissed_resources.push(downloads.clone());
        settings.set_network_favorites(&favorites);
        assert!(!settings.has_key("Network favorite 0", "resource-1-uri"));

        let restored = Settings::from_serialized(&settings.serialized());
        let favorite = &restored.network_favorites()[0];
        assert_eq!(favorite.resources.len(), 1);
        assert_eq!(favorite.dismissed_resources, vec![downloads]);
        let visible = visible_network_resources(
            &[
                NetworkResource {
                    name: "Downloads".into(),
                    uri: RemoteUri::parse("smb://nas.local/Downloads").unwrap(),
                },
                NetworkResource {
                    name: "Documents".into(),
                    uri: documents,
                },
            ],
            &favorite.dismissed_resources,
        );
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].name, "Documents");
    }

    #[test]
    fn dismissed_network_resources_are_not_restored() {
        let visible_uri = RemoteUri::parse("smb://nas/Downloads").unwrap();
        let hidden_uri = RemoteUri::parse("smb://nas/Archive").unwrap();
        let discovered = vec![
            NetworkResource {
                name: "Downloads".into(),
                uri: visible_uri.clone(),
            },
            NetworkResource {
                name: "Archive".into(),
                uri: hidden_uri.clone(),
            },
        ];
        let visible = visible_network_resources(&discovered, &[hidden_uri]);
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].uri, visible_uri);
    }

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
