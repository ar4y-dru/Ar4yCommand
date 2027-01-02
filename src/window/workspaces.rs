use super::{Commander, LoadIntent, preferences, read_location};
use crate::{
    settings::Settings,
    workspace::{Folder, MAX_NAME, MAX_SETS, Workspace, valid_name},
};
use gtk::{gio, glib, pango, prelude::*};
use std::{
    cell::{Cell, RefCell},
    rc::{Rc, Weak},
};

pub(super) struct Controls {
    sets: RefCell<Vec<Workspace>>,
    saved_menu: gio::Menu,
    open_action: gio::SimpleAction,
    link_action: gio::SimpleAction,
    roots: RefCell<Option<[Folder; 2]>>,
    serial: Cell<u64>,
    mirror: Cell<Option<(usize, u64)>>,
    restoring: RefCell<Option<glib::JoinHandle<()>>>,
}

impl Controls {
    pub fn new(settings: &Settings) -> Self {
        Self {
            sets: RefCell::new(settings.workspaces()),
            saved_menu: gio::Menu::new(),
            open_action: gio::SimpleAction::new("open-workspace", Some(glib::VariantTy::STRING)),
            link_action: gio::SimpleAction::new_stateful("link-panels", None, &false.to_variant()),
            roots: Default::default(),
            serial: Default::default(),
            mirror: Default::default(),
            restoring: Default::default(),
        }
    }

    pub fn is_restoring(&self) -> bool {
        self.restoring.borrow().is_some()
    }

    fn sync_menu(&self) {
        self.saved_menu.remove_all();
        for set in self.sets.borrow().iter() {
            // GTK treats underscores as mnemonics in menu item labels.
            let item = gio::MenuItem::new(Some(&set.name.replace('_', "__")), None);
            item.set_action_and_target_value(
                Some("win.open-workspace"),
                Some(&set.name.to_variant()),
            );
            self.saved_menu.append_item(&item);
        }
    }
}

impl Drop for Controls {
    fn drop(&mut self) {
        if let Some(task) = self.restoring.get_mut().take() {
            task.abort();
        }
    }
}

pub(super) fn connect(state: &Rc<Commander>, window: &gtk::ApplicationWindow) {
    let manager = gio::SimpleAction::new("manage-workspaces", None);
    let weak = Rc::downgrade(state);
    manager.connect_activate(move |_, _| {
        if let Some(state) = weak.upgrade() {
            open_manager(&state);
        }
    });
    window.add_action(&manager);

    let controls = &state.workspaces;
    let weak = Rc::downgrade(state);
    controls.open_action.connect_activate(move |_, target| {
        if let (Some(state), Some(name)) = (weak.upgrade(), target.and_then(glib::Variant::str)) {
            restore(&state, name);
        }
    });
    window.add_action(&controls.open_action);
    let weak = Rc::downgrade(state);
    controls.link_action.connect_change_state(move |_, value| {
        let Some(state) = weak.upgrade() else { return };
        match value.and_then(glib::Variant::get::<bool>) {
            Some(true) if state.workspaces.roots.borrow().is_none() && can_restore(&state) => {
                let [Some(left), Some(right)] = folders(&state) else {
                    return;
                };
                state.workspaces.roots.replace(Some([left, right]));
                state.workspaces.link_action.set_state(&true.to_variant());
                state.set_status(crate::tr!(
                    "Навигация связана. Панели открывают одноимённые подпапки."
                ));
            }
            Some(false) => {
                unlink(&state);
                state.set_status(crate::tr!("Навигация панелей разъединена."));
            }
            _ => {}
        }
        update_buttons(&state);
    });
    window.add_action(&controls.link_action);
    controls.sync_menu();
}

pub(super) fn menu_model(state: &Rc<Commander>) -> gio::Menu {
    let menu = gio::Menu::new();
    menu.append_section(None, &state.workspaces.saved_menu);
    let actions = gio::Menu::new();
    actions.append(
        Some(crate::tr!("Рабочие наборы…")),
        Some("win.manage-workspaces"),
    );
    actions.append(
        Some(crate::tr!("Связать навигацию панелей")),
        Some("win.link-panels"),
    );
    menu.append_section(None, &actions);
    menu
}

pub(super) fn link_toggle() -> gtk::ToggleButton {
    const LABEL: &str = "Связать навигацию панелей";
    let toggle = gtk::ToggleButton::builder()
        .icon_name("insert-link-symbolic")
        .action_name("win.link-panels")
        .focus_on_click(false)
        .tooltip_text(crate::tr!(
            "Связать навигацию панелей: открывать одноимённые подпапки"
        ))
        .build();
    toggle.update_property(&[gtk::accessible::Property::Label(crate::tr!(LABEL))]);
    toggle
}

pub(super) fn reload_saved(state: &Commander) {
    let controls = &state.workspaces;
    controls
        .sets
        .replace(state.preferences.settings.workspaces());
    controls.sync_menu();
}

fn folders(state: &Commander) -> [Option<Folder>; 2] {
    state.panes.each_ref().map(|pane| {
        pane.location
            .borrow()
            .as_ref()
            .and_then(Folder::from_location)
    })
}

fn can_restore(state: &Commander) -> bool {
    state.can_navigate() && state.panes.iter().all(|pane| !pane.loading.get())
}

pub(super) fn update_buttons(state: &Commander) {
    let controls = &state.workspaces;
    let ready = can_restore(state);
    controls.open_action.set_enabled(ready);
    controls.link_action.set_enabled(
        controls.roots.borrow().is_some() || (ready && folders(state).iter().all(Option::is_some)),
    );
}

fn cancel_mirror(state: &Rc<Commander>) {
    if let Some((i, request)) = state.workspaces.mirror.take() {
        let pane = &state.panes[i];
        if pane.request.get() == request {
            state.invalidate_load(i);
            state.set_loading(i, false);
            pane.update_info();
            state.update_buttons();
        }
    }
}

pub(super) fn mirror_finished(state: &Commander, i: usize, request: u64) {
    if state.workspaces.mirror.get() == Some((i, request)) {
        state.workspaces.mirror.set(None);
    }
}

pub(super) fn navigation_started(state: &Rc<Commander>) -> u64 {
    cancel_mirror(state);
    let serial = state.workspaces.serial.get().wrapping_add(1);
    state.workspaces.serial.set(serial);
    serial
}

fn unlink(state: &Rc<Commander>) -> bool {
    if state.workspaces.roots.borrow_mut().take().is_none() {
        return false;
    }
    navigation_started(state);
    state.workspaces.link_action.set_state(&false.to_variant());
    true
}

pub(super) fn unlink_for_tab(state: &Rc<Commander>) {
    if unlink(state) {
        state.set_status(crate::tr!("При смене вкладки связь панелей выключена."));
    }
}

pub(super) fn follow(state: &Rc<Commander>, i: usize, serial: u64) {
    if state.workspaces.serial.get() != serial || !state.can_navigate() {
        return;
    }
    let peer = 1 - i;
    let current = folders(state);
    let (target, root) = {
        let roots = state.workspaces.roots.borrow();
        let Some(roots) = roots.as_ref() else { return };
        (
            current[i]
                .as_ref()
                .and_then(|folder| roots[i].counterpart(folder, &roots[peer])),
            roots[peer].clone(),
        )
    };
    let Some(target) = target else {
        unlink(state);
        update_buttons(state);
        state.set_status(crate::tr!(
            "Связь выключена: открыта папка за пределами связанной пары."
        ));
        return;
    };
    if current[peer].as_ref() == Some(&target) && !state.panes[peer].loading.get() {
        return;
    }
    state.reveal[peer].borrow_mut().take();
    if let Some(request) = state.load_with(peer, target.location(), LoadIntent::Linked(root)) {
        state.workspaces.mirror.set(Some((peer, request)));
    }
}

fn restore(state: &Rc<Commander>, name: &str) {
    if !can_restore(state) {
        return;
    }
    let Some(set) = state
        .workspaces
        .sets
        .borrow()
        .iter()
        .find(|set| set.name == name)
        .cloned()
    else {
        return;
    };
    for i in 0..2 {
        state.invalidate_load(i);
        state.set_loading(i, true);
        state.panes[i].update_info();
    }
    state.set_status(&crate::trf!(
        "Открываю набор «{}»… Esc — отменить.",
        set.name
    ));
    let weak = Rc::downgrade(state);
    let window = state.window.clone();
    let hidden = state.hidden.is_active();
    let credentials = state.network_credentials.clone();
    let settings = state.preferences.settings.clone();
    let wfx = state.wfx.clone();
    let task = glib::spawn_future_local(async move {
        let read = async {
            let [left, right] = set.panes.each_ref().map(|pane| pane.current().location());
            let left = read_location(
                left,
                hidden,
                window.clone(),
                None,
                credentials.clone(),
                settings.clone(),
                wfx.clone(),
            )
            .await
            .map_err(|error| crate::trf!("Левая панель: {error}", error = error))?;
            let right = read_location(right, hidden, window, None, credentials, settings, wfx)
                .await
                .map_err(|error| crate::trf!("Правая панель: {error}", error = error))?;
            Ok::<_, String>([left, right])
        }
        .await;
        let Some(state) = weak.upgrade() else { return };
        state.workspaces.restoring.borrow_mut().take();
        // A set is applied only after both active folders have loaded.
        match read {
            Ok(listings) => {
                unlink(&state);
                for (i, (saved, listing)) in set.panes.into_iter().zip(listings).enumerate() {
                    preferences::restore_tabs(&state, i, saved);
                    state.reveal[i].borrow_mut().take();
                    state.install_listing(i, listing, false);
                }
                state.focus_pane(set.active);
                state.set_status(&crate::trf!("Открыт набор «{}».", set.name));
            }
            Err(error) => state.set_status(&crate::trf!(
                "Набор «{}» не открыт, панели не изменились. {error}",
                set.name,
                error = error
            )),
        }
        finish_restore(&state);
    });
    state.workspaces.restoring.replace(Some(task));
    state.update_buttons();
}

fn finish_restore(state: &Rc<Commander>) {
    for i in 0..2 {
        state.set_loading(i, false);
        state.panes[i].update_info();
    }
    state.update_buttons();
}

pub(super) fn cancel_restore(state: &Rc<Commander>) -> bool {
    let task = state.workspaces.restoring.borrow_mut().take();
    let Some(task) = task else { return false };
    task.abort();
    state.set_status(crate::tr!(
        "Открытие набора отменено. Панели не изменились."
    ));
    finish_restore(state);
    true
}

struct Manager {
    state: Weak<Commander>,
    dialog: glib::WeakRef<gtk::Dialog>,
    saved: gtk::ComboBoxText,
    paths: [gtk::Label; 2],
    name: gtk::Entry,
    feedback: gtk::Label,
    open: gtk::Button,
    replace: gtk::Button,
    delete: gtk::Button,
}

fn label(text: &str) -> gtk::Label {
    gtk::Label::builder()
        .label(text)
        .xalign(0.0)
        .wrap(true)
        .build()
}

fn open_manager(state: &Rc<Commander>) {
    let Some(window) = state.window.upgrade() else {
        return;
    };
    let dialog = gtk::Dialog::builder()
        .title(crate::tr!("Рабочие наборы"))
        .transient_for(&window)
        .modal(true)
        .default_width(520)
        .build();
    dialog.add_button(crate::tr!("Закрыть"), gtk::ResponseType::Close);
    let contents = dialog.content_area();
    contents.set_spacing(8);
    contents.set_margin_top(16);
    contents.set_margin_bottom(12);
    contents.set_margin_start(16);
    contents.set_margin_end(16);

    let heading = label(crate::tr!("Сохранённые наборы"));
    heading.add_css_class("heading");
    contents.append(&heading);
    let saved = gtk::ComboBoxText::new();
    saved.update_property(&[gtk::accessible::Property::Label(crate::tr!(
        "Сохранённый набор"
    ))]);
    contents.append(&saved);
    let paths = std::array::from_fn(|_| {
        let path = gtk::Label::builder()
            .xalign(0.0)
            .ellipsize(pango::EllipsizeMode::Middle)
            .build();
        path.add_css_class("dim-label");
        contents.append(&path);
        path
    });
    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let open = gtk::Button::with_label(crate::tr!("Открыть набор"));
    open.add_css_class("suggested-action");
    let replace = gtk::Button::with_label(crate::tr!("Заменить набор…"));
    let delete = gtk::Button::with_label(crate::tr!("Удалить набор…"));
    for button in [&open, &replace, &delete] {
        actions.append(button);
    }
    contents.append(&actions);
    let rule = gtk::Separator::new(gtk::Orientation::Horizontal);
    rule.set_margin_top(4);
    rule.set_margin_bottom(4);
    contents.append(&rule);
    let heading = label(crate::tr!("Сохранить текущие панели"));
    heading.add_css_class("heading");
    contents.append(&heading);
    contents.append(&label(crate::tr!(
        "Сохраняются вкладки локальных папок и поддерживаемых сетевых расположений."
    )));
    let create = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let name = gtk::Entry::builder()
        .placeholder_text(crate::tr!("Название нового набора"))
        .hexpand(true)
        .max_length(MAX_NAME as i32)
        .build();
    name.update_property(&[gtk::accessible::Property::Label(crate::tr!(
        "Название нового набора"
    ))]);
    let save = gtk::Button::with_label(crate::tr!("Сохранить"));
    create.append(&name);
    create.append(&save);
    contents.append(&create);
    let feedback = label("");
    feedback.set_visible(false);
    contents.append(&feedback);
    let editor = Rc::new(Manager {
        state: Rc::downgrade(state),
        dialog: dialog.downgrade(),
        saved,
        paths,
        name,
        feedback,
        open,
        replace,
        delete,
    });
    let weak = Rc::downgrade(&editor);
    editor.saved.connect_changed(move |_| {
        if let Some(editor) = weak.upgrade() {
            editor.update_selection();
        }
    });
    let weak = Rc::downgrade(&editor);
    editor.name.connect_activate(move |_| {
        if let Some(editor) = weak.upgrade() {
            editor.save();
        }
    });
    let weak = Rc::downgrade(&editor);
    save.connect_clicked(move |_| {
        if let Some(editor) = weak.upgrade() {
            editor.save();
        }
    });
    let weak = Rc::downgrade(&editor);
    editor.open.connect_clicked(move |_| {
        let Some(editor) = weak.upgrade() else { return };
        let Some(state) = editor.state.upgrade() else {
            return;
        };
        if !can_restore(&state) {
            editor.report(crate::tr!(
                "Дождитесь окончания загрузки папок или файловой операции."
            ));
        } else if let Some(name) = editor.selected_name() {
            if let Some(dialog) = editor.dialog.upgrade() {
                dialog.close();
            }
            restore(&state, &name);
        }
    });
    for (button, replace) in [(&editor.replace, true), (&editor.delete, false)] {
        let weak = Rc::downgrade(&editor);
        button.connect_clicked(move |_| {
            if let Some(editor) = weak.upgrade() {
                editor.confirm_edit(replace);
            }
        });
    }
    editor.refresh(None);
    if editor.saved.active().is_none() {
        gtk::prelude::GtkWindowExt::set_focus(&dialog, Some(&editor.name));
    }
    // The dialog owns the editor; the editor only weakly references the dialog.
    dialog.connect_response(move |dialog, _| {
        let _keep_alive = &editor;
        dialog.close();
    });
    dialog.present();
}

impl Manager {
    fn report(&self, message: &str) {
        self.feedback.set_text(message);
        self.feedback.set_visible(!message.is_empty());
    }

    fn selected_name(&self) -> Option<String> {
        self.saved.active_id().map(|name| name.to_string())
    }

    fn refresh(&self, name: Option<&str>) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        self.saved.remove_all();
        for item in state.workspaces.sets.borrow().iter() {
            self.saved.append(Some(&item.name), &item.name);
        }
        if name.is_none() || !self.saved.set_active_id(name) {
            self.saved.set_active(Some(0));
        }
        self.update_selection();
    }

    fn update_selection(&self) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let sets = state.workspaces.sets.borrow();
        let selected = self
            .selected_name()
            .and_then(|name| sets.iter().find(|set| set.name == name));
        self.saved.set_sensitive(!sets.is_empty());
        self.open.set_sensitive(selected.is_some());
        self.replace.set_sensitive(selected.is_some());
        self.delete.set_sensitive(selected.is_some());
        for (i, path) in self.paths.iter().enumerate() {
            if let Some(set) = selected {
                let pane = &set.panes[i];
                let side = state.panes[i].name;
                let text = format!(
                    "{side} ({}): {}",
                    pane.tabs.len(),
                    pane.current().location().label()
                );
                path.set_label(&text);
                path.set_tooltip_text(Some(&text));
            } else {
                path.set_label(crate::tr!("Нет сохранённых наборов."));
                path.set_tooltip_text(None);
            }
            path.set_visible(i == 0 || selected.is_some());
        }
    }

    fn capture(&self, state: &Commander, name: String) -> Option<Workspace> {
        if !can_restore(state) {
            self.report(crate::tr!(
                "Дождитесь окончания загрузки папок или файловой операции."
            ));
            return None;
        }
        let [Some(left), Some(right)] = [0, 1].map(|i| preferences::capture_tabs(state, i)) else {
            self.report(crate::tr!(
                "Откройте в каждой панели локальную папку или поддерживаемое сетевое расположение."
            ));
            return None;
        };
        Some(Workspace {
            name,
            panes: [left, right],
            active: state.active.get(),
        })
    }

    fn persist(&self, state: &Commander, sets: Vec<Workspace>, selection: Option<&str>) -> bool {
        if let Err(error) = state.preferences.settings.save_workspaces(&sets) {
            self.report(&crate::trf!(
                "Не удалось сохранить наборы: {error}",
                error = error
            ));
            return false;
        }
        state.workspaces.sets.replace(sets);
        state.workspaces.sync_menu();
        self.refresh(selection);
        true
    }

    fn save(&self) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let name = self.name.text().trim().to_owned();
        if !valid_name(&name) {
            self.report(crate::tr!("Введите название для нового набора."));
            return;
        }
        let mut sets = state.workspaces.sets.borrow().clone();
        if sets
            .iter()
            .any(|set| set.name.to_lowercase() == name.to_lowercase())
        {
            self.report(crate::tr!(
                "Набор с таким названием уже есть. Выберите его и нажмите «Заменить набор…»."
            ));
            return;
        }
        if sets.len() >= MAX_SETS {
            self.report(&crate::trf!(
                "Можно сохранить до {MAX_SETS} наборов. Удалите ненужный набор.",
                MAX_SETS = MAX_SETS
            ));
            return;
        }
        let Some(set) = self.capture(&state, name.clone()) else {
            return;
        };
        sets.push(set);
        if self.persist(&state, sets, Some(&name)) {
            self.name.set_text("");
            self.report(&crate::trf!("Набор «{name}» сохранён.", name = name));
        }
    }

    fn confirm_edit(self: &Rc<Self>, replace: bool) {
        let (Some(parent), Some(name)) = (self.dialog.upgrade(), self.selected_name()) else {
            return;
        };
        let (title, caption) = if replace {
            (
                crate::tr!("Заменить сохранённые вкладки текущими?"),
                crate::tr!("Заменить"),
            )
        } else {
            (crate::tr!("Удалить рабочий набор?"), crate::tr!("Удалить"))
        };
        let confirm = gtk::MessageDialog::builder()
            .transient_for(&parent)
            .modal(true)
            .message_type(gtk::MessageType::Question)
            .text(title)
            .secondary_text(&name)
            .build();
        confirm.add_button(crate::tr!("Отмена"), gtk::ResponseType::Cancel);
        confirm.add_button(caption, gtk::ResponseType::Accept);
        confirm.set_default_response(gtk::ResponseType::Cancel);
        let weak = Rc::downgrade(self);
        confirm.connect_response(move |dialog, response| {
            dialog.close();
            if response == gtk::ResponseType::Accept {
                if let Some(editor) = weak.upgrade() {
                    editor.edit(&name, replace);
                }
            }
        });
        confirm.present();
    }

    fn edit(&self, name: &str, replace: bool) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let mut sets = state.workspaces.sets.borrow().clone();
        let Some(i) = sets.iter().position(|item| item.name == name) else {
            return;
        };
        if replace {
            let Some(set) = self.capture(&state, name.into()) else {
                return;
            };
            sets[i] = set;
        } else {
            sets.remove(i);
        }
        if self.persist(&state, sets, replace.then_some(name)) {
            let outcome = if replace {
                crate::tr!("обновлён")
            } else {
                crate::tr!("удалён")
            };
            self.report(&crate::trf!(
                "Набор «{name}» {outcome}.",
                name = name,
                outcome = outcome
            ));
        }
    }
}
