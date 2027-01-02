mod destinations;

use super::{Action, Commander, preferences, shortcuts};
use destinations::{Destination, Source};
use gtk::{gdk, gio, glib, pango, prelude::*};
use std::{
    cell::RefCell,
    rc::{Rc, Weak},
};

pub(super) const BINDING: shortcuts::Binding = (gdk::Key::k, gdk::ModifierType::CONTROL_MASK);

#[derive(Clone, Copy)]
enum Target {
    Menu,
    Primary(Action),
    History,
    Refresh,
    Hidden,
}

struct Command {
    id: &'static str,
    title: &'static str,
    aliases: &'static str,
    target: Target,
    fixed_key: Option<shortcuts::Binding>,
}

impl Command {
    const fn new(
        id: &'static str,
        title: &'static str,
        aliases: &'static str,
        target: Target,
    ) -> Self {
        Self {
            id,
            title,
            aliases,
            target,
            fixed_key: None,
        }
    }

    const fn with_ctrl(mut self, key: gdk::Key) -> Self {
        self.fixed_key = Some((key, gdk::ModifierType::CONTROL_MASK));
        self
    }

    const fn with_ctrl_shift(mut self, key: gdk::Key) -> Self {
        self.fixed_key = Some((
            key,
            gdk::ModifierType::CONTROL_MASK.union(gdk::ModifierType::SHIFT_MASK),
        ));
        self
    }

    fn shortcut(&self, state: &Commander) -> Option<shortcuts::Binding> {
        match self.target {
            Target::Primary(action) => {
                Some(state.bindings.borrow()[shortcuts::index(Some(action))])
            }
            Target::Menu if self.id == "search-files" => {
                Some(state.bindings.borrow()[shortcuts::index(None)])
            }
            _ => self.fixed_key,
        }
    }

    fn can_run(&self, state: &Commander) -> bool {
        match self.target {
            Target::Menu => state
                .window
                .upgrade()
                .and_then(|window| window.lookup_action(self.id))
                .is_some_and(|action| action.is_enabled()),
            Target::Primary(action) => state.action_enabled(action),
            Target::Refresh => state.refresh.is_sensitive(),
            Target::Hidden => state.hidden.is_sensitive(),
            Target::History => true,
        }
    }

    fn run(&self, state: &Rc<Commander>) {
        match self.target {
            Target::Menu => {
                if let Some(action) = state
                    .window
                    .upgrade()
                    .and_then(|window| window.lookup_action(self.id))
                {
                    action.activate(None);
                }
            }
            Target::Primary(action) => state.action(action),
            Target::History => state.show_job_history(),
            Target::Refresh => state.refresh(),
            Target::Hidden => state.toggle_hidden(),
        }
    }
}

// Only these built-in actions can be invoked. Queries and saved IDs are data,
// never executable names, action parameters, or paths.
const COMMANDS: &[Command] = &[
    Command::new(
        "search-files",
        "Поиск файлов",
        "найти search find",
        Target::Menu,
    ),
    Command::new(
        "compare-directories",
        "Сравнить папки",
        "сравнение каталог compare diff",
        Target::Menu,
    ),
    Command::new(
        "disk-usage",
        "Анализ дискового пространства",
        "диск место размер занято disk space usage",
        Target::Menu,
    ),
    Command::new(
        "batch-rename",
        "Групповое переименование",
        "маски пакетное batch rename",
        Target::Menu,
    )
    .with_ctrl(gdk::Key::m),
    Command::new(
        super::rename_undo::ACTION,
        "Отменить операцию",
        "отмена прежние имена undo rename copy move folder",
        Target::Menu,
    )
    .with_ctrl(gdk::Key::z),
    Command::new(
        super::rename_undo::REDO_ACTION,
        "Повторить операцию",
        "повтор redo rename copy move folder",
        Target::Menu,
    )
    .with_ctrl_shift(gdk::Key::z),
    Command::new(
        "operation-history",
        "Журнал операций",
        "история очередь восстановление journal history log",
        Target::History,
    ),
    Command::new("file-shelf", "Файловая полка", "shelf", Target::Menu),
    Command::new(
        "file-shelf-add",
        "Добавить на файловую полку",
        "shelf add collect",
        Target::Menu,
    ),
    Command::new(
        "refresh-panels",
        "Обновить обе панели",
        "перечитать refresh reload",
        Target::Refresh,
    )
    .with_ctrl(gdk::Key::r),
    Command::new(
        "toggle-hidden",
        "Показать или скрыть скрытые файлы",
        "точка hidden",
        Target::Hidden,
    )
    .with_ctrl(gdk::Key::h),
    Command::new(
        "network-favorites",
        "Избранные подключения",
        "сеть smb sftp network favorites",
        Target::Menu,
    ),
    Command::new(
        "manage-workspaces",
        "Рабочие наборы",
        "вкладки сохранить workspace tabs session",
        Target::Menu,
    ),
    Command::new(
        "link-panels",
        "Связать или разъединить навигацию панелей",
        "парные каталоги синхронно linked navigation",
        Target::Menu,
    ),
    Command::new(
        "shortcuts",
        "Сочетания клавиш",
        "горячие настройки keyboard shortcuts",
        Target::Menu,
    ),
    Command::new(
        "view",
        "Встроенный просмотр файла",
        "читать изображение viewer HTML WLX",
        Target::Primary(Action::View),
    ),
    Command::new(
        "edit",
        "Открыть в текстовом редакторе",
        "правка edit",
        Target::Primary(Action::Edit),
    ),
    Command::new(
        "copy",
        "Копировать в соседнюю панель",
        "копия извлечь copy",
        Target::Primary(Action::Copy),
    ),
    Command::new(
        "move",
        "Переместить в соседнюю панель",
        "перенос move",
        Target::Primary(Action::Move),
    ),
    Command::new(
        "folder",
        "Новая папка",
        "создать каталог mkdir new folder",
        Target::Primary(Action::NewFolder),
    ),
    Command::new(
        "wfx",
        "Виртуальные файловые системы (WFX)…",
        "плагины виртуальные WFX plugins filesystem",
        Target::Menu,
    ),
    Command::new(
        "trash",
        "Отправить в корзину",
        "удалить trash",
        Target::Primary(Action::Trash),
    ),
];

fn parse_pins(value: &str) -> Vec<&'static str> {
    let mut pins = Vec::new();
    for id in value.split_ascii_whitespace() {
        if let Some(command) = COMMANDS.iter().find(|command| command.id == id) {
            if !pins.contains(&command.id) {
                pins.push(command.id);
            }
        }
    }
    pins
}

fn fold(text: &str) -> String {
    text.chars()
        .flat_map(char::to_lowercase)
        .map(|c| if c == 'ё' { 'е' } else { c })
        .collect()
}

fn results(query: &str, pins: &[&str]) -> Vec<&'static Command> {
    let query = fold(query);
    let terms: Vec<_> = query.split_whitespace().collect();
    let mut matches = Vec::new();
    for command in COMMANDS {
        let title = format!(
            "{} {}",
            fold(command.title),
            fold(crate::tr!(command.title))
        );
        let aliases = fold(command.aliases);
        let score = terms.iter().try_fold(0, |score, term| {
            let cost = if title.split_whitespace().any(|word| word.starts_with(term)) {
                0
            } else if title.contains(term) {
                1
            } else if aliases.contains(term) {
                2
            } else {
                return None;
            };
            Some(score + cost)
        });
        if let Some(score) = score {
            let pin_order = pins.iter().position(|id| *id == command.id);
            matches.push(((pin_order.unwrap_or(usize::MAX), score), command));
        }
    }
    matches.sort_by_key(|(order, _)| *order);
    matches.into_iter().map(|(_, command)| command).collect()
}

pub(super) fn menu_item(state: &Rc<Commander>, window: &gtk::ApplicationWindow) -> gio::MenuItem {
    const NAME: &str = "win.command-palette";
    let action = gio::SimpleAction::new("command-palette", None);
    let weak = Rc::downgrade(state);
    action.connect_activate(move |_, _| {
        if let Some(state) = weak.upgrade() {
            open(&state);
        }
    });
    window.add_action(&action);
    let accelerator = gtk::accelerator_name(BINDING.0, BINDING.1);
    if let Some(app) = window.application() {
        app.set_accels_for_action(NAME, &[accelerator.as_str()]);
    }
    let item = gio::MenuItem::new(Some(crate::tr!("Палитра команд…")), Some(NAME));
    item.set_attribute_value("accel", Some(&accelerator.to_variant()));
    item
}

#[derive(Clone, Copy)]
enum Item {
    Command(&'static Command),
    Destination(usize),
}

impl Item {
    fn command(self) -> Option<&'static Command> {
        match self {
            Self::Command(command) => Some(command),
            Self::Destination(_) => None,
        }
    }
}

struct Palette {
    state: Weak<Commander>,
    dialog: glib::WeakRef<gtk::Dialog>,
    search: gtk::Entry,
    list: gtk::ListBox,
    scroll: gtk::ScrolledWindow,
    feedback: gtk::Label,
    pin: gtk::Button,
    run: gtk::Button,
    pins: RefCell<Vec<&'static str>>,
    destinations: Vec<Destination>,
    results: RefCell<Vec<Item>>,
}

pub(super) fn open(state: &Rc<Commander>) {
    if state.viewer.visible() {
        return;
    }
    let Some(window) = state.window.upgrade() else {
        return;
    };
    let dialog = gtk::Dialog::builder()
        .title(crate::tr!("Палитра команд"))
        .transient_for(&window)
        .destroy_with_parent(true)
        .modal(true)
        .default_width(600)
        .default_height(420)
        .build();
    let search = gtk::Entry::builder()
        .max_length(4096)
        .placeholder_text(crate::tr!("Команда, вкладка, имя папки или путь"))
        .primary_icon_name("system-search-symbolic")
        .build();
    search.update_property(&[gtk::accessible::Property::Label(crate::tr!(
        "Поиск команд и папок"
    ))]);

    let list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::Single)
        .activate_on_single_click(false)
        .build();
    let placeholder = gtk::Label::builder()
        .label(crate::tr!(
            "Совпадений нет. Попробуйте другое название или часть пути."
        ))
        .wrap(true)
        .margin_start(12)
        .margin_end(12)
        .css_classes(["dim-label"])
        .build();
    list.set_placeholder(Some(&placeholder));
    list.set_header_func(|row, previous| {
        let section = |row: &gtk::ListBoxRow| {
            if row.has_css_class("pinned-command") {
                crate::tr!("Закреплённые")
            } else if row.has_css_class("palette-destination") {
                crate::tr!("Папки и вкладки")
            } else {
                crate::tr!("Команды")
            }
        };
        let heading = section(row);
        let show = previous.map(section) != Some(heading)
            && (previous.is_some() || heading != crate::tr!("Команды"));
        let label = show.then(|| {
            gtk::Label::builder()
                .label(heading)
                .xalign(0.0)
                .margin_top(6)
                .margin_bottom(4)
                .margin_start(12)
                .margin_end(12)
                .css_classes(["dim-label", "heading"])
                .build()
        });
        row.set_header(label.as_ref());
    });
    let scroll = gtk::ScrolledWindow::builder()
        .child(&list)
        .has_frame(true)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .min_content_height(140)
        .vexpand(true)
        .build();
    let feedback = gtk::Label::builder()
        .wrap(true)
        .xalign(0.0)
        .max_width_chars(65)
        .visible(false)
        .css_classes(["error"])
        .build();
    let pin = gtk::Button::with_label(crate::tr!("Закрепить"));
    pin.set_tooltip_text(Some(crate::tr!(
        "Закрепить или открепить выбранную команду (Shift+Enter)"
    )));
    let run = gtk::Button::with_label(crate::tr!("Выполнить"));
    run.add_css_class("suggested-action");
    let buttons = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(6)
        .halign(gtk::Align::End)
        .build();
    buttons.append(&pin);
    buttons.append(&run);
    let hint = gtk::Label::builder()
        .label(crate::tr!(
            "↑/↓ — выбрать, Enter — открыть или выполнить, Shift+Enter — закрепить команду"
        ))
        .xalign(0.0)
        .wrap(true)
        .css_classes(["dim-label", "caption"])
        .build();
    let content = dialog.content_area();
    content.set_spacing(8);
    content.set_margin_top(12);
    content.set_margin_bottom(12);
    content.set_margin_start(12);
    content.set_margin_end(12);
    content.append(&search);
    content.append(&scroll);
    content.append(&feedback);
    content.append(&hint);
    content.append(&buttons);

    let pins = state.preferences.settings.pinned_commands();
    let palette = Rc::new(Palette {
        state: Rc::downgrade(state),
        dialog: dialog.downgrade(),
        search,
        list,
        scroll,
        feedback,
        pin,
        run,
        pins: RefCell::new(parse_pins(pins.as_deref().unwrap_or_default())),
        destinations: destinations::collect(state),
        results: RefCell::new(Vec::new()),
    });
    palette.connect(&dialog);
    palette.rebuild(None);
    gtk::prelude::GtkWindowExt::set_focus(&dialog, Some(&palette.search));
    dialog.present();
}

impl Palette {
    fn connect(self: &Rc<Self>, dialog: &gtk::Dialog) {
        use glib::clone;

        self.search.connect_changed(clone!(
            #[weak(rename_to = palette)]
            self,
            move |_| palette.rebuild(None)
        ));
        self.list.connect_row_selected(clone!(
            #[weak(rename_to = palette)]
            self,
            move |_, _| {
                palette.message(None);
                palette.update_buttons();
            }
        ));
        self.list.connect_row_activated(clone!(
            #[weak(rename_to = palette)]
            self,
            move |_, row| palette.execute(palette.item_at(row.index()))
        ));
        self.search.connect_activate(clone!(
            #[weak(rename_to = palette)]
            self,
            move |_| palette.execute(palette.selected())
        ));
        self.run.connect_clicked(clone!(
            #[weak(rename_to = palette)]
            self,
            move |_| palette.execute(palette.selected())
        ));
        self.pin.connect_clicked(clone!(
            #[weak(rename_to = palette)]
            self,
            move |_| palette.toggle_pin()
        ));

        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, key, _, modifiers| {
            if (modifiers & gtk::accelerator_get_default_mod_mask()).is_empty()
                && matches!(key, gdk::Key::Down | gdk::Key::Up)
            {
                if let Some(palette) = weak.upgrade() {
                    palette.select_adjacent(key == gdk::Key::Down);
                }
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        self.search.add_controller(keys);

        // The dialog owns this controller; all other widget signals use weak
        // references so closing the palette drops its results and callbacks.
        let palette = self.clone();
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        keys.connect_key_pressed(move |_, key, _, modifiers| {
            let modifiers = modifiers & gtk::accelerator_get_default_mod_mask();
            if key == gdk::Key::Escape && modifiers.is_empty() {
                if let Some(dialog) = palette.dialog.upgrade() {
                    dialog.close();
                }
            } else if matches!(key, gdk::Key::Return | gdk::Key::KP_Enter)
                && modifiers == gdk::ModifierType::SHIFT_MASK
            {
                palette.toggle_pin();
            } else {
                return glib::Propagation::Proceed;
            }
            glib::Propagation::Stop
        });
        dialog.add_controller(keys);
    }

    fn rebuild(&self, selection: Option<&str>) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        self.message(None);
        self.results.borrow_mut().clear();
        while let Some(row) = self.list.row_at_index(0) {
            self.list.remove(&row);
        }
        let pins = self.pins.borrow();
        let query = self.search.text();
        let commands = results(query.as_str(), &pins);
        let destinations = destinations::matches(&self.destinations, query.as_str());
        // Keep matching pins on top, and let an exact folder match take
        // precedence over unpinned command keywords.
        let insert_at = if destinations.first().is_some_and(|&(score, _)| score == 0)
            && !commands
                .first()
                .is_some_and(|command| pins.contains(&command.id))
        {
            0
        } else {
            commands.len()
        };
        let mut results: Vec<_> = commands.into_iter().map(Item::Command).collect();
        results.splice(
            insert_at..insert_at,
            destinations
                .into_iter()
                .map(|(_, index)| Item::Destination(index)),
        );
        let selected = selection
            .and_then(|id| {
                results
                    .iter()
                    .position(|item| item.command().is_some_and(|command| command.id == id))
            })
            .unwrap_or_default() as i32;
        for &item in &results {
            self.list.append(&self.result_row(&state, item, &pins));
        }
        drop(pins);
        self.results.replace(results);
        self.scroll.vadjustment().set_value(0.0);
        let row = self.list.row_at_index(selected);
        self.list.select_row(row.as_ref());
        if let Some(row) = row.filter(|_| selected > 0) {
            // Wait for new bounds if pinning moved the selected row.
            let weak = row.downgrade();
            self.scroll.add_tick_callback(move |scroll, _| {
                if let Some(row) = weak.upgrade().filter(|row| row.is_selected()) {
                    if !Self::reveal(scroll, &row) {
                        return glib::ControlFlow::Continue;
                    }
                }
                glib::ControlFlow::Break
            });
        }
        self.update_buttons();
    }

    fn result_row(&self, state: &Commander, item: Item, pins: &[&str]) -> gtk::ListBoxRow {
        let content = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        content.set_margin_start(12);
        content.set_margin_end(12);
        content.set_margin_top(7);
        content.set_margin_bottom(7);
        let row = gtk::ListBoxRow::builder().child(&content).build();
        let title = |text: &str| {
            gtk::Label::builder()
                .label(text)
                .xalign(0.0)
                .hexpand(true)
                .ellipsize(pango::EllipsizeMode::End)
                .build()
        };
        match item {
            Item::Command(command) => {
                let caption = if matches!(command.target, Target::Primary(Action::Trash))
                    && matches!(
                        *state.panes[state.active.get()].location.borrow(),
                        Some(crate::locations::Location::Wfx(_))
                    ) {
                    crate::tr!("Удалить без корзины")
                } else {
                    crate::tr!(command.title)
                };
                content.append(&title(caption));
                if let Some((key, modifiers)) = command.shortcut(state) {
                    let shortcut =
                        gtk::Label::new(Some(&gtk::accelerator_get_label(key, modifiers)));
                    shortcut.add_css_class("dim-label");
                    content.append(&shortcut);
                }
                if pins.contains(&command.id) {
                    row.add_css_class("pinned-command");
                }
            }
            Item::Destination(index) => {
                let item = &self.destinations[index];
                let labels = gtk::Box::new(gtk::Orientation::Vertical, 1);
                labels.set_hexpand(true);
                labels.append(&title(&item.title));
                if item.path != item.title {
                    labels.append(
                        &gtk::Label::builder()
                            .label(&item.path)
                            .xalign(0.0)
                            .ellipsize(pango::EllipsizeMode::Middle)
                            .css_classes(["dim-label", "caption"])
                            .build(),
                    );
                }
                content.append(&labels);
                let source = match item.source {
                    Source::Tab { pane, index } => {
                        crate::trf!("{}, вкладка {}", state.panes[pane].name, index + 1)
                    }
                    Source::Favorite => crate::tr!("Избранное").into(),
                    Source::History => crate::tr!("История").into(),
                };
                let label = gtk::Label::new(Some(&source));
                label.add_css_class("dim-label");
                label.add_css_class("caption");
                content.append(&label);
                row.add_css_class("palette-destination");
                row.set_tooltip_text(Some(&item.path));
            }
        }
        row
    }

    fn item_at(&self, index: i32) -> Option<Item> {
        self.results
            .borrow()
            .get(usize::try_from(index).ok()?)
            .copied()
    }

    fn selected(&self) -> Option<Item> {
        self.item_at(self.list.selected_row()?.index())
    }

    fn select_adjacent(&self, down: bool) {
        let last = self.results.borrow().len() as i32 - 1;
        if last < 0 {
            return;
        }
        let index = self.list.selected_row().map_or(0, |row| {
            (row.index() + if down { 1 } else { -1 }).clamp(0, last)
        });
        if let Some(row) = self.list.row_at_index(index) {
            self.list.select_row(Some(&row));
            Self::reveal(&self.scroll, &row);
        }
    }

    fn reveal(scroll: &gtk::ScrolledWindow, row: &gtk::ListBoxRow) -> bool {
        let Some(bounds) = row
            .parent()
            .and_then(|list| row.compute_bounds(&list))
            .filter(|bounds| bounds.height() > 0.0)
        else {
            return false;
        };
        let y = f64::from(bounds.y());
        scroll
            .vadjustment()
            .clamp_page(y, y + f64::from(bounds.height()));
        true
    }

    fn update_buttons(&self) {
        let selected = self.selected();
        self.run.set_sensitive(selected.is_some());
        self.run
            .set_label(if matches!(selected, Some(Item::Destination(_))) {
                crate::tr!("Перейти")
            } else {
                crate::tr!("Выполнить")
            });
        let command = selected.and_then(Item::command);
        self.pin.set_sensitive(command.is_some());
        let pinned = command.is_some_and(|command| self.pins.borrow().contains(&command.id));
        self.pin.set_label(if pinned {
            crate::tr!("Открепить")
        } else {
            crate::tr!("Закрепить")
        });
    }

    fn message(&self, message: Option<&str>) {
        self.feedback.set_text(message.unwrap_or_default());
        self.feedback.set_visible(message.is_some());
    }

    fn toggle_pin(&self) {
        let (Some(state), Some(command)) = (
            self.state.upgrade(),
            self.selected().and_then(Item::command),
        ) else {
            return;
        };
        let mut pins = self.pins.borrow().clone();
        if let Some(index) = pins.iter().position(|id| *id == command.id) {
            pins.remove(index);
        } else {
            pins.push(command.id);
        }
        let settings = &state.preferences.settings;
        let previous = settings.pinned_commands();
        let value = pins.join(" ");
        settings.set_pinned_commands((!value.is_empty()).then_some(&value));
        if let Err(error) = settings.save() {
            settings.set_pinned_commands(previous.as_deref());
            self.message(Some(&crate::trf!(
                "Не удалось сохранить закреплённые команды: {error}",
                error = error
            )));
            return;
        }
        self.pins.replace(pins);
        self.rebuild(Some(command.id));
    }

    fn execute(&self, item: Option<Item>) {
        let (Some(state), Some(item), Some(dialog)) =
            (self.state.upgrade(), item, self.dialog.upgrade())
        else {
            return;
        };
        match item {
            Item::Command(command) => {
                if !command.can_run(&state) {
                    self.message(Some(crate::tr!(
                        "Команда недоступна для текущей панели или выделения."
                    )));
                    return;
                }
                dialog.close();
                command.run(&state);
            }
            Item::Destination(index) => self.jump(&state, &dialog, &self.destinations[index]),
        }
    }

    fn jump(&self, state: &Rc<Commander>, dialog: &gtk::Dialog, item: &Destination) {
        if !state.can_navigate() {
            self.message(Some(crate::tr!(
                "Дождитесь завершения текущей операции и повторите переход."
            )));
            return;
        }
        match item.source {
            Source::Tab { pane, index } => {
                if state.panes[pane].loading.get() {
                    self.message(Some(crate::tr!(
                        "Дождитесь загрузки панели и повторите переход."
                    )));
                    return;
                }
                if state.preferences.tab_locations(pane).get(index) != Some(&item.location) {
                    self.message(Some(crate::tr!(
                        "Вкладка изменилась. Откройте палитру заново."
                    )));
                    return;
                }
                dialog.close();
                state.set_status(super::NAV_HINT);
                preferences::switch_tab(state, pane, index, false);
            }
            Source::Favorite | Source::History => {
                let pane = state.active.get();
                dialog.close();
                state.set_status(super::NAV_HINT);
                state.navigate(pane, item.location.clone());
                state.focus_pane(pane);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(query: &str, pins: &[&str]) -> Vec<&'static str> {
        results(query, pins)
            .iter()
            .map(|command| command.id)
            .collect()
    }

    #[test]
    fn searches_russian_title_fragments_and_aliases_without_case_or_word_order() {
        assert_eq!(ids("  ПЕРЕИМ  групп ", &[]), ["batch-rename"]);
        assert_eq!(ids("жур оп", &[]), ["operation-history"]);
        assert_eq!(ids("CATALOG", &[]), Vec::<&str>::new());
        assert_eq!(ids("  COMPARE  ", &[]), ["compare-directories"]);
        assert_eq!(ids("очерёдь journal", &[]), ["operation-history"]);
        assert_eq!(ids("batch; echo", &[]), Vec::<&str>::new());
    }

    #[test]
    fn pins_are_ordered_unique_known_and_do_not_bypass_filtering() {
        let pins = parse_pins("unknown\toperation-history\ncompare-directories operation-history");
        assert_eq!(pins, ["operation-history", "compare-directories"]);
        assert_eq!(
            &ids("", &pins)[..3],
            ["operation-history", "compare-directories", "search-files"]
        );
        assert_eq!(ids("compare", &pins), ["compare-directories"]);
        assert_eq!(ids("sftp", &pins), ["network-favorites"]);
        assert_eq!(
            ids("", &[]).len(),
            parse_pins(&ids("", &[]).join(" ")).len()
        );
    }
}
