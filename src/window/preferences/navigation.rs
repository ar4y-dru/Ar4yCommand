use super::super::clear_box;
use super::*;

pub(super) fn paths_menu(
    menu: &gtk::MenuButton,
    items: impl IntoIterator<Item = (String, Location)>,
    action: impl Fn(Location) + 'static,
) {
    let list = gtk::Box::new(gtk::Orientation::Vertical, 2);
    let popover = gtk::Popover::new();
    let callback = Rc::new(action);
    for (label, destination) in items {
        let item = button(&label, &destination.label());
        item.add_css_class("flat");
        let callback = callback.clone();
        let weak = popover.downgrade();
        item.connect_clicked(move |_| {
            if let Some(popover) = weak.upgrade() {
                popover.popdown();
            }
            callback(destination.clone());
        });
        list.append(&item);
    }
    let scroller = gtk::ScrolledWindow::builder()
        .child(&list)
        .min_content_width(170)
        .max_content_height(300)
        .propagate_natural_height(true)
        .build();
    popover.set_child(Some(&scroller));
    menu.set_popover(Some(&popover));
}

pub(super) fn update_drives(state: &Rc<Commander>) {
    let p = &state.preferences;
    let drives = p.settings.get(Drives);
    let dual = p.settings.get(DualDrives);
    let dropdown = p.settings.get(DriveMenu);
    p.drive_menu.set_visible(dropdown);
    p.drive_header.set_visible(dropdown || drives && !dual);
    let mut locations = vec![("/".into(), Location::Local(PathBuf::from("/")))];
    for mount in p.mounts.mounts() {
        if let Some(path) = mount.root().path() {
            if !locations
                .iter()
                .any(|(_, location)| location.local_path() == Some(path.as_path()))
            {
                locations.push((mount.name().to_string(), Location::Local(path)));
            }
        }
    }
    for i in 0..2 {
        let bar = &p.drives[i];
        let parent = if dual {
            &state.panes[i].root
        } else {
            &p.shared_drives
        };
        if let Some(old) = bar.parent().and_downcast::<gtk::Box>() {
            if old != *parent {
                old.remove(bar);
            }
        }
        if bar.parent().is_none() {
            parent.prepend(bar);
        }
        bar.set_visible(drives && (dual || i == 0));
        clear_box(bar);
        if !drives || (!dual && i != 0) {
            continue;
        }
        for (label, location) in &locations {
            let item = button(label, &location.label());
            item.add_css_class("drive-button");
            if p.settings.get(FlatDrives) {
                item.add_css_class("flat");
            }
            let dest = location.clone();
            let weak = Rc::downgrade(state);
            item.connect_clicked(move |_| {
                if let Some(state) = weak.upgrade() {
                    open_mount(
                        &state,
                        if dual { i } else { state.active.get() },
                        dest.clone(),
                    );
                }
            });
            bar.append(&item);
        }
    }
    let weak = Rc::downgrade(state);
    paths_menu(&p.drive_menu, locations, move |location| {
        if let Some(state) = weak.upgrade() {
            open_mount(&state, state.active.get(), location);
        }
    });
}

pub(super) fn open_mount(state: &Rc<Commander>, i: usize, root: Location) {
    let p = &state.preferences;
    let remembered = (!p.settings.get(RootMount))
        .then(|| {
            p.pane[i]
                .history
                .borrow()
                .iter()
                .find(|location| {
                    location
                        .local_path()
                        .zip(root.local_path())
                        .is_some_and(|(path, root)| path.starts_with(root))
                })
                .cloned()
        })
        .flatten();
    state.navigate(i, remembered.unwrap_or(root));
    state.focus_pane(i);
}

pub(in crate::window) fn wfx_return(state: &Commander, i: usize) -> Option<Location> {
    let nav = &state.preferences.pane[i];
    nav.wfx_returns
        .borrow()
        .get(nav.tab.get())
        .cloned()
        .flatten()
}

pub(in crate::window) fn location_changed(state: &Rc<Commander>, i: usize) {
    let pane = &state.panes[i];
    let Some(location) = pane.location.borrow().clone() else {
        return;
    };
    let p = &state.preferences;
    let updated_favorites = match &location {
        Location::Remote(uri) => crate::window::network_favorites::remember(&p.settings, uri),
        _ => false,
    };
    let nav = &p.pane[i];
    let mut history = nav.history.borrow_mut();
    history.retain(|entry| *entry != location);
    history.push_front(location.clone());
    history.truncate(p.settings.history_limit());
    drop(history);
    let mut tabs = nav.paths.borrow_mut();
    if tabs.is_empty() {
        tabs.push(location);
        nav.wfx_returns.borrow_mut().push(None);
    } else {
        let tab = nav.tab.get();
        if location.wfx().is_none() {
            nav.wfx_returns.borrow_mut()[tab] = None;
        } else if tabs[tab].wfx().is_none() {
            nav.wfx_returns.borrow_mut()[tab] = Some(tabs[tab].clone());
        }
        tabs[tab] = location;
    }
    drop(tabs);
    sync_navigation(state, i);
    if updated_favorites {
        sync_navigation(state, 1 - i);
    }
    state.rail.sync_pinned(state);
}

pub(in crate::window) fn refresh_navigation(state: &Rc<Commander>) {
    for i in 0..2 {
        sync_navigation(state, i);
    }
    state.rail.sync_pinned(state);
}

pub(super) fn sync_navigation(state: &Rc<Commander>, i: usize) {
    let p = &state.preferences;
    let nav = &p.pane[i];
    let weak = Rc::downgrade(state);
    let navigate = move |location| {
        if let Some(state) = weak.upgrade() {
            state.navigate(i, location);
            state.focus_pane(i);
        }
    };
    if p.settings.get(History) {
        let history = nav.history.borrow();
        paths_menu(
            &nav.shortcuts,
            Place::ALL
                .into_iter()
                .zip(&state.destinations)
                .map(|(place, location)| (place.label().into(), location.clone()))
                .chain(p.settings.favorites().map(|path| {
                    let location = Location::Local(path);
                    (format!("★ {}", location.label()), location)
                }))
                .chain(
                    crate::locations::synology_drive(&state.home)
                        .map(|location| ("★ Synology Drive".into(), location)),
                )
                .chain(
                    p.settings
                        .network_favorites()
                        .into_iter()
                        .map(|item| (format!("★ {}", item.name), Location::Remote(item.last))),
                )
                .chain(
                    history
                        .iter()
                        .map(|location| (location.label(), location.clone())),
                ),
            navigate.clone(),
        );
    }
    if p.settings.get(Breadcrumbs) {
        let mut next = state.panes[i].location.borrow().clone();
        let mut locations = Vec::new();
        while let Some(location) = next.filter(|_| locations.len() < 64) {
            next = location.parent();
            locations.push((location.label(), location));
        }
        locations.reverse();
        paths_menu(&nav.crumbs, locations, navigate);
    }
    if !p.settings.get(Tabs) {
        return;
    }
    let popover = gtk::Popover::new();
    let tab_list = gtk::Box::new(gtk::Orientation::Vertical, 2);
    let scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .min_content_width(160)
        .max_content_height(260)
        .propagate_natural_height(true)
        .child(&tab_list)
        .build();
    let body = gtk::Box::new(gtk::Orientation::Vertical, 4);
    body.append(&scroll);
    body.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    popover.set_child(Some(&body));
    for (index, location) in nav.paths.borrow().iter().enumerate() {
        let title = location
            .local_path()
            .and_then(Path::file_name)
            .map(files::display)
            .unwrap_or_else(|| location.label());
        let item = button(&title, &location.label());
        item.add_css_class("flat");
        if index == nav.tab.get() {
            item.add_css_class("suggested-action");
        }
        let weak = Rc::downgrade(state);
        let popup = popover.downgrade();
        item.connect_clicked(move |_| {
            if let Some(popup) = popup.upgrade() {
                popup.popdown();
            }
            if let Some(state) = weak.upgrade() {
                switch_tab(&state, i, index, false);
            }
        });
        tab_list.append(&item);
    }
    for (label, tip, add) in [
        (
            crate::tr!("Новая вкладка"),
            crate::tr!("Новая вкладка (Ctrl+T)"),
            true,
        ),
        (
            crate::tr!("Закрыть вкладку"),
            crate::tr!("Закрыть вкладку (Ctrl+W)"),
            false,
        ),
    ] {
        let item = button(label, tip);
        item.add_css_class("flat");
        item.set_sensitive(if add {
            nav.paths.borrow().len() < MAX_TABS
        } else {
            nav.paths.borrow().len() > 1
        });
        let weak = Rc::downgrade(state);
        let popup = popover.downgrade();
        item.connect_clicked(move |_| {
            if let Some(popup) = popup.upgrade() {
                popup.popdown();
            }
            if let Some(state) = weak.upgrade() {
                change_tabs(&state, i, add);
            }
        });
        body.append(&item);
    }
    nav.tabs.set_popover(Some(&popover));
}

pub(in crate::window) fn switch_tab(
    state: &Rc<Commander>,
    i: usize,
    tab: usize,
    close_previous: bool,
) {
    let nav = &state.preferences.pane[i];
    if !state.can_navigate() || state.panes[i].loading.get() {
        return;
    }
    let location = nav.paths.borrow().get(tab).cloned();
    if let Some(location) = location {
        if nav.tab.get() != tab {
            workspaces::unlink_for_tab(state);
        }
        state.load_with(
            i,
            location,
            LoadIntent::Tab {
                select: tab,
                close_previous,
            },
        );
        state.focus_pane(i);
    }
}

pub(in crate::window) fn select_loaded_tab(
    state: &Rc<Commander>,
    i: usize,
    index: usize,
    close_previous: bool,
) {
    let nav = &state.preferences.pane[i];
    let index = if close_previous {
        let old = nav.tab.get();
        nav.paths.borrow_mut().remove(old);
        nav.wfx_returns.borrow_mut().remove(old);
        index - usize::from(old < index)
    } else {
        index
    };
    nav.tab.set(index);
}

pub(in crate::window) fn capture_tabs(state: &Commander, i: usize) -> Option<SavedPane> {
    let nav = &state.preferences.pane[i];
    SavedPane::capture(&nav.paths.borrow(), nav.tab.get())
}

pub(in crate::window) fn restore_tabs(state: &Commander, i: usize, pane: SavedPane) {
    let nav = &state.preferences.pane[i];
    nav.wfx_returns.replace(vec![None; pane.tabs.len()]);
    nav.paths
        .replace(pane.tabs.iter().map(|folder| folder.location()).collect());
    nav.tab.set(pane.selected);
}

pub(in crate::window) fn open_in_tab(state: &Rc<Commander>, i: usize, location: Location) -> bool {
    let p = &state.preferences;
    if !state.can_navigate() || state.panes[i].loading.get() {
        return false;
    }
    let mut tabs = p.pane[i].paths.borrow_mut();
    if tabs.len() >= MAX_TABS {
        state.set_status(&crate::trf!(
            "Открыто {MAX_TABS} вкладки в этой панели.",
            MAX_TABS = MAX_TABS
        ));
        return false;
    }
    let tab = tabs.len();
    let origin = wfx_return(state, i);
    p.pane[i].wfx_returns.borrow_mut().push(origin);
    tabs.push(location);
    drop(tabs);
    p.settings.set(Tabs, true);
    apply(state);
    switch_tab(state, i, tab, false);
    true
}

pub(super) fn change_tabs(state: &Rc<Commander>, i: usize, add: bool) {
    let nav = &state.preferences.pane[i];
    if !state.can_navigate() || state.panes[i].loading.get() {
        return;
    }
    let mut tabs = nav.paths.borrow_mut();
    let index = if add {
        if tabs.len() >= MAX_TABS {
            return;
        }
        let Some(location) = state.panes[i].location.borrow().clone() else {
            return;
        };
        let index = tabs.len();
        let origin = wfx_return(state, i);
        nav.wfx_returns.borrow_mut().push(origin);
        tabs.push(location);
        index
    } else {
        if tabs.len() <= 1 {
            return;
        }
        let index = nav.tab.get();
        if index + 1 < tabs.len() {
            index + 1
        } else {
            index - 1
        }
    };
    drop(tabs);
    switch_tab(state, i, index, !add);
}
