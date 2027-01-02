use std::{
    cell::{Cell, Ref, RefCell},
    collections::VecDeque,
    io::Read,
    os::{fd::OwnedFd, unix::net::UnixStream},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use super::{Commander, LoadIntent, workspaces};
use crate::{
    files,
    locations::{Location, Place},
    panel::Panel,
    settings::{self, OptionId::*, Settings, WindowLayout},
    theme::{self, TextColor},
    workspace::{MAX_TABS, SavedPane},
};
use gtk::{gdk, gio, glib, pango, prelude::*};

mod backup;
mod navigation;
use navigation::*;
pub(super) use navigation::{
    capture_tabs, location_changed, open_in_tab, refresh_navigation, restore_tabs,
    select_loaded_tab, switch_tab, wfx_return,
};

struct Navigation {
    tabs: gtk::MenuButton,
    paths: RefCell<Vec<Location>>,
    // Only live tabs have a WFX return path. It is never saved to settings.
    wfx_returns: RefCell<Vec<Option<Location>>>,
    tab: Cell<usize>,
    history: RefCell<VecDeque<Location>>,
    shortcuts: gtk::MenuButton,
    crumbs: gtk::MenuButton,
}

pub(super) struct Preferences {
    pub settings: Settings,
    appearance_css: gtk::CssProvider,
    strip: gtk::Box,
    split: gtk::Paned,
    drive_header: gtk::Box,
    shared_drives: gtk::Box,
    drives: [gtk::Box; 2],
    mounts: gio::VolumeMonitor,
    drive_menu: gtk::MenuButton,
    pane: [Navigation; 2],
    command: gtk::ComboBoxText,
    commands: RefCell<Vec<String>>,
}

fn row() -> gtk::Box {
    gtk::Box::new(gtk::Orientation::Horizontal, 4)
}

fn language_labels(languages: &[crate::i18n::LanguageInfo]) -> Vec<String> {
    languages
        .iter()
        .map(|language| language.name.clone())
        .collect()
}

fn language_index(languages: &[crate::i18n::LanguageInfo], code: &str) -> Option<u32> {
    languages
        .iter()
        .position(|language| language.code == code)
        .map(|index| index as u32)
}

fn language_code(languages: &[crate::i18n::LanguageInfo], selected: u32) -> Option<&str> {
    languages
        .get(selected as usize)
        .map(|language| language.code.as_str())
}

fn button(label: &str, tip: &str) -> gtk::Button {
    let text = gtk::Label::builder()
        .label(label)
        .ellipsize(pango::EllipsizeMode::Middle)
        .max_width_chars(23)
        .build();
    gtk::Button::builder()
        .child(&text)
        .tooltip_text(tip)
        .focus_on_click(false)
        .build()
}

impl Preferences {
    pub(super) fn tab_locations(&self, i: usize) -> Ref<'_, [Location]> {
        Ref::map(self.pane[i].paths.borrow(), Vec::as_slice)
    }

    pub(super) fn location_history(&self, i: usize) -> Ref<'_, VecDeque<Location>> {
        self.pane[i].history.borrow()
    }

    pub fn new(
        content: &gtk::Box,
        split: &gtk::Paned,
        strip: &gtk::Box,
        panes: &[Panel; 2],
    ) -> Self {
        let settings = Settings::load();
        let commands = if settings.get(KeepCommands) {
            settings.commands()
        } else {
            Vec::new()
        };
        let drives = [row(), row()];
        let drive_header = row();
        drive_header.add_css_class("drive-bar");
        let shared_drives = row();
        let drive_menu = gtk::MenuButton::builder()
            .label(crate::tr!("Диски"))
            .build();
        drive_header.append(&drive_menu);
        drive_header.append(&shared_drives);
        content.prepend(&drive_header);
        let pane = std::array::from_fn(|i| {
            let tabs = gtk::MenuButton::builder()
                .label(crate::tr!("Вкладки"))
                .tooltip_text(crate::tr!(
                    "Вкладки папок (Ctrl+T — новая, Ctrl+W — закрыть)"
                ))
                .css_classes(["flat", "pane-tab-menu"])
                .visible(false)
                .build();
            let shortcuts = gtk::MenuButton::builder()
                .label(crate::tr!("История и избранное"))
                .build();
            let crumbs = gtk::MenuButton::builder()
                .label(crate::tr!("Цепочка пути"))
                .build();
            panes[i].title_bar.append(&tabs);
            panes[i].options_nav.append(&shortcuts);
            panes[i].options_nav.append(&crumbs);
            let history = if settings.get(KeepHistory) {
                settings.directory_history(i).map(Location::Local).collect()
            } else {
                VecDeque::new()
            };
            let paths: Vec<_> = if settings.get(KeepDirectories) {
                settings
                    .tabs(i)
                    .filter(|path| path.is_dir())
                    .map(Location::Local)
                    .collect()
            } else {
                Vec::new()
            };
            let active = settings
                .directory(i)
                .and_then(|path| {
                    paths
                        .iter()
                        .position(|tab| tab.local_path() == Some(path.as_path()))
                })
                .unwrap_or(0);
            Navigation {
                tabs,
                wfx_returns: RefCell::new(vec![None; paths.len()]),
                paths: RefCell::new(paths),
                tab: Cell::new(active),
                history: RefCell::new(history),
                shortcuts,
                crumbs,
            }
        });
        let command = gtk::ComboBoxText::with_entry();
        command.set_margin_start(10);
        command.set_margin_end(10);
        for line in &commands {
            command.append_text(line);
        }
        content.insert_child_after(&command, Some(strip));
        if let Some(entry) = command.child().and_downcast::<gtk::Entry>() {
            entry.set_placeholder_text(Some(crate::tr!("Команда в активном каталоге")));
            entry.update_property(&[gtk::accessible::Property::Label(crate::tr!(
                "Командная строка"
            ))]);
        }
        Self {
            settings,
            appearance_css: gtk::CssProvider::new(),
            strip: strip.clone(),
            split: split.clone(),
            drive_header,
            shared_drives,
            drives,
            mounts: gio::VolumeMonitor::get(),
            drive_menu,
            pane,
            command,
            commands: RefCell::new(commands),
        }
    }

    pub fn restore_layout(&self, window: &gtk::ApplicationWindow, panes: &[Panel; 2]) {
        let display = gtk::prelude::RootExt::display(window);
        gtk::style_context_add_provider_for_display(
            &display,
            &self.appearance_css,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION + 1,
        );
        let appearance_css = self.appearance_css.clone();
        window.connect_destroy(move |_| {
            gtk::style_context_remove_provider_for_display(&display, &appearance_css);
        });
        if self.settings.get(KeepLayout) || self.settings.has_imported_layout() {
            self.apply_window_layout(window, panes);
        }
        for pane in panes {
            pane.set_thumbnails(self.settings.get(Thumbnails));
        }
    }

    fn apply_window_layout(&self, window: &gtk::ApplicationWindow, panes: &[Panel; 2]) {
        let layout = self.settings.layout();
        window.set_default_size(layout.width, layout.height);
        if let Some(position) = layout.divider {
            self.split.set_position(position);
        }
        if layout.maximized {
            window.maximize();
        } else if window.is_maximized() {
            window.unmaximize();
        }
        for (pane, compact) in panes.iter().zip(layout.compact) {
            pane.set_compact(compact);
        }
    }

    fn window_layout(&self, window: &gtk::ApplicationWindow, panes: &[Panel; 2]) -> WindowLayout {
        let maximized = window.is_maximized();
        let (width, height) = if maximized {
            window.default_size()
        } else {
            (window.width(), window.height())
        };
        WindowLayout {
            width,
            height,
            divider: Some(self.split.position()),
            maximized,
            compact: panes.each_ref().map(Panel::is_compact),
        }
    }

    fn font_scale(&self) -> i32 {
        self.settings
            .number("font-scale")
            .unwrap_or(100)
            .clamp(80, 150)
    }

    pub fn start_directories(&self, [left, right]: [PathBuf; 2]) -> [PathBuf; 2] {
        if self.settings.get(KeepDirectories) {
            [
                self.settings.directory(0).unwrap_or(left),
                self.settings.directory(1).unwrap_or(right),
            ]
        } else {
            [left, right]
        }
    }

    pub fn save_session(&self, state: &Commander, window: &gtk::ApplicationWindow) {
        for (i, pane) in state.panes.iter().enumerate() {
            let local = self
                .settings
                .get(KeepDirectories)
                .then(|| pane.local_dir())
                .flatten();
            self.settings.set_directory(i, local.as_deref());
            let tabs = self.pane[i].paths.borrow();
            self.settings.set_tabs(
                i,
                tabs.iter()
                    .filter(|_| self.settings.get(KeepDirectories))
                    .filter_map(Location::local_path),
            );
            if self.settings.get(KeepHistory) {
                let history = self.pane[i].history.borrow();
                self.settings
                    .set_directory_history(i, history.iter().filter_map(Location::local_path));
            }
        }
        if self.settings.get(KeepLayout) {
            self.settings
                .set_layout(self.window_layout(window, &state.panes));
        }
        if self.settings.get(KeepCommands) {
            self.settings.set_commands(&self.commands.borrow());
        }
        if let Err(error) = self.settings.save() {
            state.set_status(&crate::trf!(
                "Не удалось сохранить настройки: {error}",
                error = error
            ));
        }
    }
}

pub(super) fn appearance_button(
    state: &Rc<Commander>,
    window: &gtk::ApplicationWindow,
) -> gtk::Button {
    let action = gio::SimpleAction::new("appearance-settings", None);
    let weak = Rc::downgrade(state);
    action.connect_activate(move |_, _| {
        if let Some(state) = weak.upgrade() {
            dialog(&state, 0);
        }
    });
    window.add_action(&action);
    let button = gtk::Button::builder()
        .label(crate::tr!("Внешний вид"))
        .action_name("win.appearance-settings")
        .build();
    button.update_property(&[gtk::accessible::Property::Label(crate::tr!("Внешний вид"))]);
    button
}

pub(super) fn menu(state: &Rc<Commander>, window: &gtk::ApplicationWindow) -> gtk::MenuButton {
    let menu = gio::Menu::new();
    let action = gio::SimpleAction::new("behavior-settings", None);
    let weak = Rc::downgrade(state);
    action.connect_activate(move |_, _| {
        if let Some(state) = weak.upgrade() {
            dialog(&state, 1);
        }
    });
    window.add_action(&action);
    menu.append(
        Some(crate::tr!(settings::BEHAVIOR)),
        Some("win.behavior-settings"),
    );
    menu.append_submenu(
        Some(crate::tr!("Рабочие наборы")),
        &super::workspaces::menu_model(state),
    );
    let update = gio::Menu::new();
    menu.append(Some(crate::tr!("Сочетания клавиш…")), Some("win.shortcuts"));
    let action = gio::SimpleAction::new("shortcuts", None);
    let weak = Rc::downgrade(state);
    action.connect_activate(move |_, _| {
        if let Some(state) = weak.upgrade() {
            super::shortcuts::dialog(&state);
        }
    });
    window.add_action(&action);
    for (id, label, open) in [
        (
            "network-favorites",
            crate::tr!("Сетевые подключения и NAS…"),
            super::network_favorites::open as fn(&Rc<Commander>),
        ),
        (
            "plugin-manager",
            crate::tr!("Менеджер плагинов…"),
            super::plugins::open as fn(&Rc<Commander>),
        ),
        (
            "job-history",
            crate::tr!("Журнал операций…"),
            Commander::show_job_history,
        ),
        (
            "about",
            crate::tr!("О программе…"),
            super::diagnostics::open,
        ),
    ] {
        let action = gio::SimpleAction::new(id, None);
        let weak = Rc::downgrade(state);
        action.connect_activate(move |_, _| {
            if let Some(state) = weak.upgrade() {
                open(&state);
            }
        });
        window.add_action(&action);
        menu.append(Some(label), Some(&format!("win.{id}")));
    }
    update.append(
        Some(crate::tr!("Загрузить и применить обновление…")),
        Some("win.install-update"),
    );
    menu.append_section(None, &update);
    let action = gio::SimpleAction::new("install-update", None);
    let weak = Rc::downgrade(state);
    action.connect_activate(move |_, _| {
        if let Some(state) = weak.upgrade() {
            super::system_actions::update(&state);
        }
    });
    window.add_action(&action);
    backup::add_menu(state, window, &menu);
    let maintenance = gio::Menu::new();
    maintenance.append(
        Some(crate::tr!("Сбросить настройки…")),
        Some("win.reset-settings"),
    );
    menu.append_section(None, &maintenance);
    let action = gio::SimpleAction::new("reset-settings", None);
    let weak = Rc::downgrade(state);
    action.connect_activate(move |_, _| {
        if let Some(state) = weak.upgrade() {
            confirm_reset(&state);
        }
    });
    window.add_action(&action);
    gtk::MenuButton::builder()
        .label(crate::tr!("Настройки"))
        .menu_model(&menu)
        .build()
}

fn confirm_reset(state: &Rc<Commander>) {
    let Some(window) = state.window.upgrade() else {
        return;
    };
    let dialog = gtk::MessageDialog::builder()
        .title(crate::tr!("Сброс настроек"))
        .transient_for(&window)
        .modal(true)
        .text(crate::tr!("Вернуть настройки по умолчанию?"))
        .secondary_text(crate::tr!("Оформление, вид панелей, сочетания клавиш и параметры поведения будут сброшены. Избранное, закреплённые команды, сохранённая история и шаблоны поиска сохранятся."))
        .build();
    dialog.add_button(crate::tr!("Отмена"), gtk::ResponseType::Cancel);
    dialog
        .add_button(crate::tr!("Сбросить"), gtk::ResponseType::Accept)
        .add_css_class("destructive-action");
    dialog.set_default_response(gtk::ResponseType::Cancel);
    let weak = Rc::downgrade(state);
    dialog.connect_response(move |dialog, response| {
        dialog.close();
        let Some(state) = weak
            .upgrade()
            .filter(|_| response == gtk::ResponseType::Accept)
        else {
            return;
        };
        let settings = &state.preferences.settings;
        settings.reset_preferences();
        super::shortcuts::refresh(&state);
        for pane in &state.panes {
            pane.set_compact(false);
        }
        apply(&state);
        match settings.save() {
            Ok(()) => state.set_status(crate::tr!("Настройки сброшены.")),
            Err(error) => state.show_error(
                crate::tr!("Не удалось сохранить сброс настроек"),
                &error.to_string(),
                true,
            ),
        }
    });
    dialog.present();
}

async fn choose_language_pack(window: &gtk::ApplicationWindow) -> Option<PathBuf> {
    let dialog = gtk::FileChooserDialog::new(
        Some(crate::tr!("Выберите языковой пакет")),
        Some(window),
        gtk::FileChooserAction::Open,
        &[
            (crate::tr!("Отмена"), gtk::ResponseType::Cancel),
            (crate::tr!("Выбрать"), gtk::ResponseType::Accept),
        ],
    );
    dialog.set_modal(true);
    let filter = gtk::FileFilter::new();
    filter.set_name(Some(crate::tr!("Языковые пакеты JSON (*.json)")));
    filter.add_pattern("*.json");
    filter.add_pattern("*.JSON");
    dialog.add_filter(&filter);
    let result = dialog.run_future().await;
    let path = (result == gtk::ResponseType::Accept)
        .then(|| dialog.file())
        .flatten()
        .and_then(|file| file.path());
    dialog.close();
    path
}

fn option_section(
    state: &Commander,
    heading: &'static str,
    definitions: &[settings::Item],
    controls: &mut Vec<(settings::OptionId, gtk::CheckButton)>,
) -> gtk::Box {
    let section = gtk::Box::new(gtk::Orientation::Vertical, 3);
    section.append(
        &gtk::Label::builder()
            .label(crate::tr!(heading))
            .xalign(0.0)
            .css_classes(["heading"])
            .build(),
    );
    section.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    for &(id, label, _, parent) in definitions {
        let check = gtk::CheckButton::with_label(crate::tr!(label));
        check.set_active(state.preferences.settings.get(id));
        if let Some((_, parent)) =
            parent.and_then(|parent| controls.iter().find(|(candidate, _)| *candidate == parent))
        {
            check.set_margin_start(parent.margin_start() + 22);
            let weak = check.downgrade();
            parent.connect_toggled(move |parent| update_child(parent, &weak));
            let weak = check.downgrade();
            parent.connect_sensitive_notify(move |parent| update_child(parent, &weak));
            update_child(parent, &check.downgrade());
        }
        section.append(&check);
        controls.push((id, check));
    }
    section
}

fn dialog(state: &Rc<Commander>, page: u32) {
    let Some(window) = state.window.upgrade() else {
        return;
    };
    let dialog_title = if page == 0 {
        crate::tr!("Внешний вид — ar4yCommander")
    } else {
        crate::tr!("Настройки — ar4yCommander")
    };
    let dialog = gtk::Dialog::builder()
        .title(dialog_title)
        .transient_for(&window)
        .modal(true)
        .default_width(620)
        .default_height(610)
        .build();
    dialog.add_button(crate::tr!("Отмена"), gtk::ResponseType::Cancel);
    dialog
        .add_button(crate::tr!("Применить"), gtk::ResponseType::Accept)
        .add_css_class("suggested-action");
    let notebook = gtk::Notebook::new();
    notebook.set_vexpand(true);
    notebook.set_show_tabs(false);
    let history_limit = gtk::SpinButton::with_range(1.0, 100.0, 1.0);
    let language_choices = Rc::new(RefCell::new(crate::i18n::available_languages()));
    let language_names = language_labels(&language_choices.borrow());
    let language_model = gtk::StringList::new(
        &language_names
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
    );
    let language = gtk::DropDown::builder().model(&language_model).build();
    let active_language = crate::i18n::current_language_code();
    language
        .set_selected(language_index(&language_choices.borrow(), &active_language).unwrap_or(0));
    language.update_property(&[gtk::accessible::Property::Label(crate::tr!(
        "Язык интерфейса"
    ))]);
    let install_language = gtk::Button::builder()
        .label(crate::tr!("Установить языковой пакет…"))
        .tooltip_text(crate::tr!(
            "Пакет должен содержать полный набор строк текущей версии приложения."
        ))
        .build();
    let language_feedback = gtk::Label::builder()
        .wrap(true)
        .xalign(0.0)
        .css_classes(["dim-label"])
        .build();
    {
        let window = window.clone();
        let picker = language.clone();
        let model = language_model.clone();
        let choices = language_choices.clone();
        let feedback = language_feedback.clone();
        install_language.connect_clicked(move |_| {
            let window = window.clone();
            let picker = picker.clone();
            let model = model.clone();
            let choices = choices.clone();
            let feedback = feedback.clone();
            glib::spawn_future_local(async move {
                let Some(path) = choose_language_pack(&window).await else {
                    return;
                };
                match crate::i18n::install_language_pack(&path) {
                    Ok(installed) => {
                        let updated = crate::i18n::available_languages();
                        let labels = language_labels(&updated);
                        let additions = labels.iter().map(String::as_str).collect::<Vec<_>>();
                        model.splice(0, model.n_items(), &additions);
                        *choices.borrow_mut() = updated;
                        picker.set_selected(
                            language_index(&choices.borrow(), &installed.code).unwrap_or(0),
                        );
                        feedback.set_text(&crate::trf!(
                            "Языковой пакет «{}» установлен.",
                            installed.name
                        ));
                    }
                    Err(error) => feedback.set_text(&crate::trf!(
                        "Не удалось установить языковой пакет: {}",
                        error
                    )),
                }
            });
        });
    }
    let appearance_names: Vec<_> = theme::APPEARANCES
        .into_iter()
        .map(|name| crate::tr!(name))
        .collect();
    let appearance = gtk::DropDown::from_strings(&appearance_names);
    appearance.add_css_class("appearance-picker");
    appearance.set_selected(state.preferences.settings.appearance());
    appearance.update_property(&[gtk::accessible::Property::Label(crate::tr!(
        "Тема оформления"
    ))]);
    let font_scale = gtk::SpinButton::with_range(80.0, 150.0, 5.0);
    font_scale.set_value(f64::from(state.preferences.font_scale()));
    font_scale.update_property(&[gtk::accessible::Property::Label(crate::tr!(
        "Размер шрифта, проценты"
    ))]);
    let (text_color_row, text_color) = text_color_control(
        &window,
        &appearance,
        state.preferences.settings.text_color(),
    );
    let transparency =
        transparency_control(&window, state.preferences.settings.window_transparency());
    let rail_width = gtk::SpinButton::with_range(
        f64::from(settings::MIN_RAIL_WIDTH),
        f64::from(settings::MAX_RAIL_WIDTH),
        1.0,
    );
    rail_width.set_value(f64::from(state.preferences.settings.rail_width()));
    rail_width.update_property(&[gtk::accessible::Property::Label(crate::tr!(
        "Ширина центральной панели, пиксели"
    ))]);
    let mut families: Vec<_> = window
        .pango_context()
        .list_families()
        .into_iter()
        .map(|family| family.name())
        .filter(|name| !name.is_empty() && !name.chars().any(char::is_control))
        .collect();
    families.sort_unstable_by_key(|name| name.to_lowercase());
    families.dedup();
    let names: Vec<_> = std::iter::once(crate::tr!("Системный шрифт"))
        .chain(families.iter().map(|name| name.as_str()))
        .collect();
    let font_family = gtk::DropDown::from_strings(&names);
    font_family.add_css_class("appearance-picker");
    font_family.set_enable_search(true);
    font_family.update_property(&[gtk::accessible::Property::Label(crate::tr!(
        "Семейство шрифта"
    ))]);
    if let Some(selected) = state
        .preferences
        .settings
        .font_family()
        .and_then(|saved| families.iter().position(|name| *name == saved))
    {
        font_family.set_selected(selected as u32 + 1);
    }
    history_limit.set_value(state.preferences.settings.history_limit() as f64);
    history_limit.update_property(&[gtk::accessible::Property::Label(crate::tr!(
        "Записей в истории каталогов"
    ))]);
    let mut controls: Vec<(crate::settings::OptionId, gtk::CheckButton)> = Vec::new();
    for (index, (title, groups)) in [
        (settings::VIEW, settings::VIEW_OPTIONS),
        (settings::BEHAVIOR, settings::BEHAVIOR_OPTIONS),
    ]
    .into_iter()
    .enumerate()
    {
        if index as u32 != page {
            continue;
        }
        let content = gtk::Box::new(gtk::Orientation::Vertical, 12);
        content.set_margin_top(16);
        content.set_margin_bottom(16);
        content.set_margin_start(20);
        content.set_margin_end(20);
        if title == settings::VIEW {
            let workspace = option_section(
                state,
                crate::tr!("Рабочая область"),
                settings::WORK_AREA_OPTIONS,
                &mut controls,
            );
            let rail_row = row();
            let label = gtk::Label::new(Some(crate::tr!("Ширина центральной панели, пкс")));
            label.set_xalign(0.0);
            label.set_hexpand(true);
            rail_row.append(&label);
            rail_row.append(&rail_width);
            workspace.append(&rail_row);
            content.append(&workspace);

            let appearance_row = row();
            let label = gtk::Label::new(Some(crate::tr!("Тема оформления")));
            label.set_xalign(0.0);
            label.set_hexpand(true);
            appearance_row.append(&label);
            appearance_row.append(&appearance);
            content.append(&appearance_row);
            let family_row = row();
            let label = gtk::Label::new(Some(crate::tr!("Шрифт интерфейса")));
            label.set_xalign(0.0);
            label.set_hexpand(true);
            family_row.append(&label);
            family_row.append(&font_family);
            content.append(&family_row);
            let font_row = row();
            let label = gtk::Label::new(Some(crate::tr!("Размер шрифта, %")));
            label.set_xalign(0.0);
            label.set_hexpand(true);
            font_row.append(&label);
            font_row.append(&font_scale);
            content.append(&font_row);
            content.append(&text_color_row);
            let transparency_row = row();
            let label = gtk::Label::new(Some(crate::tr!("Прозрачность окна")));
            label.set_xalign(0.0);
            label.set_hexpand(true);
            transparency_row.append(&label);
            transparency_row.append(&transparency);
            content.append(&transparency_row);
            if !transparency_available(&window) {
                let note = gtk::Label::builder()
                    .label(
                        crate::tr!("Прозрачность недоступна в этой графической сессии. Значение можно сохранить."),
                    )
                    .wrap(true)
                    .xalign(0.0)
                    .css_classes(["dim-label"])
                    .build();
                content.append(&note);
            }
        }
        for (heading, definitions) in groups {
            content.append(&option_section(state, heading, definitions, &mut controls));
        }
        if title == settings::BEHAVIOR {
            let language_row = row();
            let label = gtk::Label::new(Some(crate::tr!("Язык интерфейса")));
            label.set_xalign(0.0);
            label.set_hexpand(true);
            language_row.append(&label);
            language_row.append(&language);
            content.append(&language_row);
            let language_install_row = row();
            language_install_row.append(&install_language);
            content.append(&language_install_row);
            content.append(&language_feedback);
            let history_row = row();
            let label = gtk::Label::new(Some(crate::tr!("Записей в истории каталогов")));
            label.set_xalign(0.0);
            label.set_hexpand(true);
            history_row.append(&label);
            history_row.append(&history_limit);
            content.append(&history_row);
        }
        let scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .child(&content)
            .build();
        notebook.append_page(&scroller, Some(&gtk::Label::new(Some(crate::tr!(title)))));
    }
    dialog.content_area().append(&notebook);
    notebook.set_current_page(Some(0));
    let weak = Rc::downgrade(state);
    dialog.connect_unmap(move |_| {
        // Discard previews on Cancel, Escape or window-manager close. On
        // Apply this also uses the newly committed setting.
        let Some(state) = weak.upgrade() else {
            return;
        };
        if let Some(window) = state.window.upgrade() {
            set_window_transparency(&window, state.preferences.settings.window_transparency());
        }
    });
    let weak = Rc::downgrade(state);
    dialog.connect_response(move |dialog, response| {
        if response == gtk::ResponseType::Accept {
            if let Some(state) = weak.upgrade() {
                for (id, check) in &controls {
                    state.preferences.settings.set(*id, check.is_active());
                }
                state
                    .preferences
                    .settings
                    .set_number("history-limit", history_limit.value_as_int());
                font_scale.update();
                state
                    .preferences
                    .settings
                    .set_appearance(appearance.selected());
                let family = font_family
                    .selected()
                    .checked_sub(1)
                    .and_then(|index| families.get(index as usize));
                state
                    .preferences
                    .settings
                    .set_font_family(family.map(|name| name.as_str()));
                state
                    .preferences
                    .settings
                    .set_number("font-scale", font_scale.value_as_int());
                state.preferences.settings.set_text_color(text_color.get());
                state
                    .preferences
                    .settings
                    .set_window_transparency(transparency.value().round() as i32);
                rail_width.update();
                state
                    .preferences
                    .settings
                    .set_rail_width(rail_width.value_as_int());
                let selected_language =
                    language_code(&language_choices.borrow(), language.selected())
                        .unwrap_or("ru")
                        .to_owned();
                let language_changed = crate::i18n::current_language_code() != selected_language;
                state.preferences.settings.set_language(&selected_language);
                apply(&state);
                if let Some(window) = state.window.upgrade() {
                    if language_changed {
                        state.set_status(crate::tr!(
                            "Язык интерфейса изменится после перезапуска приложения."
                        ));
                    } else {
                        state.set_status(crate::tr!("Настройки применены."));
                    }
                    state.preferences.save_session(&state, &window);
                }
            }
        }
        dialog.close();
    });
    dialog.present();
}

fn text_color_control(
    window: &gtk::ApplicationWindow,
    appearance: &gtk::DropDown,
    saved: Option<TextColor>,
) -> (gtk::Box, Rc<Cell<Option<TextColor>>>) {
    // Unlike GtkColorDialogButton, GtkColorButton is available on GTK 4.6.
    let picker = gtk::ColorButton::builder()
        .title(crate::tr!("Цвет текста"))
        .tooltip_text(crate::tr!("Выбрать цвет текста"))
        .use_alpha(false)
        .build();
    let reset = gtk::Button::builder()
        .label(crate::tr!("Цвет темы"))
        .tooltip_text(crate::tr!("Вернуть цвет текста текущей темы"))
        .sensitive(saved.is_some())
        .css_classes(["theme-text-reset"])
        .build();
    let color = Rc::new(Cell::new(saved));

    let style = window.style_context();
    let desktop_color = style
        .lookup_color("window_fg_color")
        .or_else(|| style.lookup_color("theme_fg_color"))
        .unwrap_or_else(|| style.color());
    let theme_color =
        move |id| theme::appearance_text_color(id).map_or(desktop_color, TextColor::rgba);
    picker.set_rgba(&saved.map_or_else(|| theme_color(appearance.selected()), TextColor::rgba));
    // GtkColorButton delegates focus and accessibility to its internal button.
    if let Some(button) = picker.first_child().and_downcast::<gtk::Button>() {
        button.update_property(&[gtk::accessible::Property::Label(crate::tr!(
            "Выбрать цвет текста"
        ))]);
        let button = button.downgrade();
        let describe = move |picker: &gtk::ColorButton| {
            if let Some(button) = button.upgrade() {
                let value = TextColor::from_rgba(picker.rgba()).to_string();
                button.update_property(&[gtk::accessible::Property::Description(&value)]);
            }
        };
        describe(&picker);
        picker.connect_rgba_notify(describe);
    }
    picker.connect_color_set({
        let color = color.clone();
        let reset = reset.downgrade();
        move |picker| {
            color.set(Some(TextColor::from_rgba(picker.rgba())));
            if let Some(reset) = reset.upgrade() {
                reset.set_sensitive(true);
            }
        }
    });
    appearance.connect_selected_notify({
        let color = color.clone();
        let picker = picker.downgrade();
        move |appearance| {
            if color.get().is_none() {
                if let Some(picker) = picker.upgrade() {
                    picker.set_rgba(&theme_color(appearance.selected()));
                }
            }
        }
    });
    reset.connect_clicked({
        let color = color.clone();
        let appearance = appearance.clone();
        let picker = picker.clone();
        move |reset| {
            color.set(None);
            picker.set_rgba(&theme_color(appearance.selected()));
            reset.set_sensitive(false);
        }
    });

    let settings_row = row();
    let label = gtk::Label::new(Some(crate::tr!("Цвет текста")));
    label.set_xalign(0.0);
    label.set_hexpand(true);
    settings_row.append(&label);
    settings_row.append(&picker);
    settings_row.append(&reset);
    (settings_row, color)
}

fn transparency_control(window: &gtk::ApplicationWindow, percent: i32) -> gtk::Scale {
    let scale = gtk::Scale::with_range(
        gtk::Orientation::Horizontal,
        0.0,
        f64::from(settings::MAX_WINDOW_TRANSPARENCY),
        1.0,
    );
    scale.set_width_request(200);
    scale.set_digits(0);
    scale.set_draw_value(true);
    scale.set_value_pos(gtk::PositionType::Right);
    scale.set_format_value_func(|_, value| format!("{value:.0}%"));
    scale.set_value(f64::from(percent));
    scale.set_tooltip_text(Some(crate::tr!("0% — непрозрачное окно")));
    scale.update_property(&[gtk::accessible::Property::Label(crate::tr!(
        "Прозрачность окна"
    ))]);
    let weak = window.downgrade();
    scale.connect_value_changed(move |scale| {
        if let Some(window) = weak.upgrade() {
            set_window_transparency(&window, scale.value().round() as i32);
        }
    });
    scale
}

fn transparency_available(window: &gtk::ApplicationWindow) -> bool {
    let display = RootExt::display(window);
    display.is_composited() && display.is_rgba()
}

fn set_window_transparency(window: &gtk::ApplicationWindow, percent: i32) {
    // Without compositing, the alpha can be discarded and GTK's
    // premultiplied colors would only make the window darker.
    let opacity = if transparency_available(window) {
        1.0 - f64::from(percent) / 100.0
    } else {
        1.0
    };
    window.set_opacity(opacity);
}

fn update_child(parent: &gtk::CheckButton, weak: &glib::WeakRef<gtk::CheckButton>) {
    if let Some(check) = weak.upgrade() {
        check.set_sensitive(parent.is_active() && parent.is_sensitive());
    }
}

pub(super) fn apply(state: &Rc<Commander>) {
    state.rail.sync_pinned(state);
    let p = &state.preferences;
    let font_scale = p.font_scale();
    let mut font_style = String::new();
    if font_scale != 100 {
        font_style.push_str(&format!("font-size: {font_scale}%;"));
    }
    if let (Some(window), Some(family)) = (state.window.upgrade(), p.settings.font_family()) {
        if !family.chars().any(char::is_control)
            && window
                .pango_context()
                .list_families()
                .iter()
                .any(|available| available.name() == family)
        {
            let family = family.replace('\\', "\\\\").replace('"', "\\\"");
            font_style.push_str(&format!("font-family: \"{family}\";"));
        }
    }
    let mut css = theme::appearance_css(p.settings.appearance(), p.settings.text_color());
    if !font_style.is_empty() {
        css.push_str(&format!("\nwindow {{ {font_style} }}"));
    }
    p.appearance_css.load_from_data(&css);
    let get = |id| p.settings.get(id);
    state.hidden.set_visible(get(Toolbar));
    state.refresh.set_visible(get(Toolbar));
    state.rail.root.set_visible(get(Rail));
    state.rail.root.set_width_request(p.settings.rail_width());
    p.strip.set_visible(get(FunctionKeys));
    p.command.set_visible(get(Command));
    state.status.set_visible(get(Status));
    if let Some(window) = state.window.upgrade() {
        set_window_transparency(&window, p.settings.window_transparency());
        for (class, enabled) in [
            ("flat-layout", get(Flat)),
            ("system-background", get(SystemBackground)),
        ] {
            if enabled {
                window.add_css_class(class);
            } else {
                window.remove_css_class(class);
            }
        }
    }
    for (i, pane) in state.panes.iter().enumerate() {
        pane.bar.set_visible(get(PathBar) || get(Tabs));
        pane.path_bar.set_visible(get(PathBar));
        pane.options_nav
            .set_visible(get(History) || get(Breadcrumbs));
        p.pane[i].shortcuts.set_visible(get(History));
        p.pane[i].crumbs.set_visible(get(Breadcrumbs));
        p.pane[i].tabs.set_visible(get(Tabs));
        pane.set_parent_row(get(ParentRow));
        pane.set_thumbnails(get(Thumbnails));
        pane.view.set_single_click_activate(get(SingleClick));
        pane.set_mouse_selection(get(RightSelection), get(IconSelection), get(TouchIcons));
        if let Some(header) = pane
            .view
            .first_child()
            .filter(|widget| widget.css_name() == "header")
        {
            header.set_visible(get(Columns));
        }
        if get(CompletePaths) {
            pane.complete_address(get(CompleteNames));
        } else {
            pane.address.set_completion(None);
        }
        sync_navigation(state, i);
    }
    update_drives(state);
}

pub(super) fn connect(state: &Rc<Commander>) {
    let p = &state.preferences;
    let weak = Rc::downgrade(state);
    p.mounts.connect_mount_added(move |_, _| {
        if let Some(state) = weak.upgrade() {
            update_drives(&state);
        }
    });
    let weak = Rc::downgrade(state);
    p.mounts.connect_mount_removed(move |_, _| {
        if let Some(state) = weak.upgrade() {
            update_drives(&state);
        }
    });
    if let Some(entry) = p.command.child().and_downcast::<gtk::Entry>() {
        let weak = Rc::downgrade(state);
        entry.connect_activate(move |entry| {
            if let Some(state) = weak.upgrade() {
                run_command(&state, entry);
            }
        });
    }
    for (i, nav) in p.pane.iter().enumerate() {
        let weak = Rc::downgrade(state);
        state.panes[i].connect_context_menu(move |row, widget, x, y| {
            if let Some(state) = weak.upgrade() {
                state.set_active(i);
                let view = &state.panes[i].view;
                if let Some(point) =
                    widget.compute_point(view, &gtk::graphene::Point::new(x as f32, y as f32))
                {
                    super::context_menu::show_at_pointer(&state, row, point);
                }
            }
        });
        let motion = gtk::EventControllerMotion::new();
        let weak = Rc::downgrade(state);
        let target = nav.crumbs.downgrade();
        motion.connect_enter(move |_, _, _| {
            if weak
                .upgrade()
                .is_some_and(|state| state.preferences.settings.get(HoverCrumbs))
            {
                if let Some(target) = target.upgrade() {
                    target.popup();
                }
            }
        });
        nav.crumbs.add_controller(motion);
        let focus = gtk::EventControllerFocus::new();
        let weak = Rc::downgrade(state);
        focus.connect_leave(move |_| {
            if let Some(state) = weak.upgrade() {
                if !state.preferences.settings.get(PathBar) {
                    state.panes[i].path_bar.set_visible(false);
                    state.panes[i]
                        .bar
                        .set_visible(state.preferences.settings.get(Tabs));
                }
            }
        });
        state.panes[i].address.add_controller(focus);
    }
    apply(state);
}

pub(super) fn key(state: &Rc<Commander>, key: gdk::Key, modifiers: gdk::ModifierType) -> bool {
    use gdk::{Key as K, ModifierType as M};
    let p = &state.preferences;
    let i = state.active.get();
    match (key, modifiers) {
        (K::t | K::T | K::w | K::W, M::CONTROL_MASK) if p.settings.get(Tabs) => {
            change_tabs(state, i, matches!(key, K::t | K::T))
        }
        (K::Return | K::KP_Enter, M::CONTROL_MASK)
            if p.settings.get(Command) && !p.settings.get(CommandFocus) =>
        {
            if let Some(entry) = p.command.child().and_downcast::<gtk::Entry>() {
                run_command(state, &entry);
            }
        }
        (K::KP_Add | K::KP_Subtract | K::KP_Multiply, mask)
            if mask.is_empty() && state.panes[i].view.focus_child().is_some() =>
        {
            state.panes[i].select_matching(p.settings.get(FilesOnly), key);
        }
        (K::space, mask)
            if mask.is_empty()
                && p.settings.get(SpaceSize)
                && state.panes[i].view.focus_child().is_some() =>
        {
            measure_selected(state, i);
        }
        (K::p | K::P, mask) if mask == M::CONTROL_MASK | M::SHIFT_MASK => dialog(state, 0),
        (K::l | K::L, M::CONTROL_MASK) if !p.settings.get(PathBar) => {
            state.panes[i].bar.set_visible(true);
            state.panes[i].path_bar.set_visible(true);
            state.panes[i].address.grab_focus();
            state.panes[i].address.select_region(0, -1);
        }
        _ => return false,
    }
    true
}

fn measure_selected(state: &Rc<Commander>, i: usize) {
    let pane = &state.panes[i];
    let mut paths: Vec<_> = pane
        .selected_files()
        .into_iter()
        .map(|(path, _)| path)
        .collect();
    if paths.is_empty() {
        if let Some(path) = pane
            .cursor_index()
            .and_then(|row| pane.item(row))
            .and_then(|entry| entry.location.local_path().map(Path::to_path_buf))
        {
            paths.push(path);
        }
    }
    if paths.is_empty() {
        return;
    }
    let ticket = pane.request.get();
    pane.report_info(crate::tr!("Подсчитываю размер…"));
    let weak = Rc::downgrade(state);
    glib::spawn_future_local(async move {
        let result = gio::spawn_blocking(move || files::tree_size(&paths)).await;
        if let Some(state) = weak.upgrade() {
            let pane = &state.panes[i];
            if pane.request.get() != ticket {
                return;
            }
            match result {
                Ok(Ok(bytes)) => {
                    pane.report_info(&crate::trf!("Размер: {}", crate::panel::size_text(bytes)))
                }
                _ => pane.report_info(crate::tr!("Не удалось подсчитать размер.")),
            }
        }
    });
}

fn run_command(state: &Rc<Commander>, entry: &gtk::Entry) {
    let Some(directory) = state.panes[state.active.get()].local_dir() else {
        state.set_status(crate::tr!("Командная строка доступна в локальной папке."));
        return;
    };
    let text = entry.text().trim().to_owned();
    if text.is_empty() {
        return;
    }
    let Ok(args) = glib::shell_parse_argv(&text) else {
        state.set_status(crate::tr!("Проверьте кавычки и аргументы команды."));
        return;
    };
    let Some((program, args)) = args.split_first() else {
        return;
    };
    if !state.try_start_file_operation() {
        return;
    }
    let (program, args) = (program.clone(), args.to_vec());
    let p = &state.preferences;
    let mut commands = p.commands.borrow_mut();
    commands.retain(|line| *line != text);
    commands.insert(0, text.clone());
    commands.truncate(40);
    p.command.remove_all();
    for line in &*commands {
        p.command.append_text(line);
    }
    entry.set_text("");
    state.update_buttons();
    state.set_status(crate::tr!("Выполняется команда…"));
    let cancelled = Arc::new(AtomicBool::new(false));
    let worker_cancel = cancelled.clone();
    let cancel_flag = cancelled.clone();
    state.cancel.set_sensitive(true);
    state.cancel.set_visible(true);
    let cancel_handler = state.cancel.connect_clicked(move |button| {
        cancel_flag.store(true, Ordering::Relaxed);
        button.set_sensitive(false);
    });
    let weak = Rc::downgrade(state);
    glib::spawn_future_local(async move {
        let result = gio::spawn_blocking(
            move || -> std::io::Result<(std::process::ExitStatus, String)> {
                const OUTPUT_LIMIT: usize = 128 * 1024;
                // Drain both streams while retaining only the displayed prefix.
                let (mut output, writer) = UnixStream::pair()?;
                output.set_nonblocking(true)?;
                let stderr = writer.try_clone()?;
                let mut child = Command::new(program)
                    .args(args)
                    .current_dir(directory)
                    .stdin(Stdio::null())
                    .stdout(Stdio::from(OwnedFd::from(writer)))
                    .stderr(Stdio::from(OwnedFd::from(stderr)))
                    .spawn()?;
                let result = (|| -> std::io::Result<_> {
                    let mut bytes = Vec::new();
                    let mut buffer = [0; 8192];
                    let mut truncated = false;
                    let mut exited = None;
                    loop {
                        if worker_cancel.load(Ordering::Relaxed) {
                            return Err(std::io::ErrorKind::Interrupted.into());
                        }
                        match output.read(&mut buffer) {
                            Ok(0) => {
                                if let Some(status) = exited {
                                    break Ok((status, bytes, truncated));
                                }
                                std::thread::sleep(std::time::Duration::from_millis(10));
                            }
                            Ok(count) => {
                                let keep = count.min(OUTPUT_LIMIT - bytes.len());
                                bytes.extend_from_slice(&buffer[..keep]);
                                truncated |= keep < count;
                            }
                            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {
                                continue;
                            }
                            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                                if let Some(status) = exited {
                                    break Ok((status, bytes, truncated));
                                }
                                std::thread::sleep(std::time::Duration::from_millis(10));
                            }
                            Err(error) => break Err(error),
                        }
                        if exited.is_none() {
                            exited = child.try_wait()?;
                        }
                        // Descendants may keep the inherited socket open.
                        if let Some(status) = exited
                            && truncated
                        {
                            break Ok((status, bytes, true));
                        }
                    }
                })();
                if result.is_err() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
                let (status, bytes, truncated) = result?;
                let mut text = String::from_utf8_lossy(&bytes).replace('\0', "�");
                if truncated {
                    text.push_str(crate::tr!("\n… Показаны первые 128 КиБ.\n"));
                }
                Ok((status, text))
            },
        )
        .await;
        let Some(state) = weak.upgrade() else {
            return;
        };
        state.cancel.disconnect(cancel_handler);
        state.cancel.set_visible(false);
        state.busy.set(false);
        state.update_buttons();
        state.refresh();
        match result {
            _ if cancelled.load(Ordering::Relaxed) => {
                state.set_status(crate::tr!("Команда прервалась."))
            }
            Ok(Ok((status, output))) => {
                state.set_status(if status.success() {
                    crate::tr!("Команда выполнена.")
                } else {
                    crate::tr!("Команда завершилась с ошибкой.")
                });
                if !output.is_empty() {
                    super::file_menu::show_report(&state, &text, &output);
                }
            }
            Ok(Err(error)) => {
                state.show_error(crate::tr!("Командная строка"), &error.to_string(), true)
            }
            Err(_) => state.set_status(crate::tr!("Команда прервалась.")),
        }
        state.schedule_next_copy();
    });
}

#[cfg(test)]
mod language_selection_tests {
    use super::*;
    use crate::i18n::LanguageInfo;

    fn language(code: &str, name: &str, builtin: bool) -> LanguageInfo {
        LanguageInfo {
            code: code.into(),
            name: name.into(),
            builtin,
        }
    }

    #[test]
    fn language_choices_select_and_save_external_packages_by_code() {
        let languages = vec![
            language("ru", "Русский", true),
            language("en", "English", true),
            language("pl", "Polski", false),
        ];

        assert_eq!(language_index(&languages, "pl"), Some(2));
        assert_eq!(language_code(&languages, 2), Some("pl"));
        assert_eq!(
            language_labels(&languages),
            vec!["Русский", "English", "Polski"]
        );
    }

    #[test]
    fn unavailable_saved_language_has_no_dropdown_selection() {
        let languages = vec![language("ru", "Русский", true)];
        assert_eq!(language_index(&languages, "pl"), None);
        assert_eq!(language_code(&languages, 1), None);
    }
}
