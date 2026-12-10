use super::{Action, Commander, shortcuts};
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
    Preview,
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

    fn primary_index(action: Action) -> usize {
        shortcuts::COMMANDS
            .iter()
            .position(|(_, _, _, candidate)| *candidate == Some(action))
            .expect("primary command must have a shortcut")
    }

    fn shortcut(&self, state: &Commander) -> Option<shortcuts::Binding> {
        match self.target {
            Target::Primary(action) => Some(state.bindings.borrow()[Self::primary_index(action)]),
            Target::Menu if self.id == "search-files" => state.bindings.borrow().last().copied(),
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
            Target::Primary(action) => state.actions[Self::primary_index(action)].is_sensitive(),
            Target::Refresh => state.refresh.is_sensitive(),
            Target::Hidden => state.hidden.is_sensitive(),
            Target::History | Target::Preview => true,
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
            Target::Preview => state.toggle_inline_preview(),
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
        "batch-rename",
        "Групповое переименование",
        "маски пакетное batch rename",
        Target::Menu,
    )
    .with_ctrl(gdk::Key::m),
    Command::new(
        "operation-history",
        "Журнал операций",
        "история очередь восстановление journal history log",
        Target::History,
    ),
    Command::new(
        "inline-preview",
        "Встроенный предпросмотр",
        "текст изображение inline preview",
        Target::Preview,
    )
    .with_ctrl(gdk::Key::p),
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
        "Просмотр файла в отдельном окне",
        "читать изображение viewer",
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
        let title = fold(command.title);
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
    let item = gio::MenuItem::new(Some("Палитра команд…"), Some(NAME));
    item.set_attribute_value("accel", Some(&accelerator.to_variant()));
    item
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
    results: RefCell<Vec<&'static Command>>,
}

pub(super) fn open(state: &Rc<Commander>) {
    let Some(window) = state.window.upgrade() else {
        return;
    };
    let dialog = gtk::Dialog::builder()
        .title("Палитра команд")
        .transient_for(&window)
        .destroy_with_parent(true)
        .modal(true)
        .default_width(540)
        .default_height(420)
        .build();
    let search = gtk::Entry::builder()
        .max_length(128)
        .placeholder_text("Название команды или ключевые слова")
        .primary_icon_name("system-search-symbolic")
        .build();
    search.update_property(&[gtk::accessible::Property::Label("Поиск команд")]);

    let list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::Single)
        .activate_on_single_click(false)
        .build();
    let placeholder = gtk::Label::builder()
        .label("Команды не найдены. Попробуйте другой запрос.")
        .wrap(true)
        .margin_start(12)
        .margin_end(12)
        .css_classes(["dim-label"])
        .build();
    list.set_placeholder(Some(&placeholder));
    list.set_header_func(|row, previous| {
        let pinned = row.has_css_class("pinned-command");
        let heading = match (
            pinned,
            previous.map(|row| row.has_css_class("pinned-command")),
        ) {
            (true, None) => Some("Закреплённые"),
            (false, Some(true)) => Some("Остальные команды"),
            _ => None,
        };
        let label = heading.map(|heading| {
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
    let pin = gtk::Button::with_label("Закрепить");
    pin.set_tooltip_text(Some(
        "Закрепить или открепить выбранную команду (Shift+Enter)",
    ));
    let run = gtk::Button::with_label("Выполнить");
    run.add_css_class("suggested-action");
    let buttons = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(6)
        .halign(gtk::Align::End)
        .build();
    buttons.append(&pin);
    buttons.append(&run);
    let hint = gtk::Label::builder()
        .label("↑/↓ — выбрать, Enter — выполнить, Shift+Enter — закрепить или открепить")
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
            move |_, row| palette.execute(palette.command_at(row.index()))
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
        let results = results(self.search.text().as_str(), &pins);
        let selected = results
            .iter()
            .position(|command| Some(command.id) == selection)
            .unwrap_or_default() as i32;
        for command in &results {
            let label = gtk::Label::builder()
                .label(command.title)
                .xalign(0.0)
                .hexpand(true)
                .ellipsize(pango::EllipsizeMode::End)
                .build();
            let content = gtk::Box::new(gtk::Orientation::Horizontal, 12);
            content.set_margin_start(12);
            content.set_margin_end(12);
            content.set_margin_top(7);
            content.set_margin_bottom(7);
            content.append(&label);
            if let Some((key, modifiers)) = command.shortcut(&state) {
                let shortcut = gtk::Label::new(Some(&gtk::accelerator_get_label(key, modifiers)));
                shortcut.add_css_class("dim-label");
                content.append(&shortcut);
            }
            let row = gtk::ListBoxRow::builder().child(&content).build();
            if pins.contains(&command.id) {
                row.add_css_class("pinned-command");
            }
            self.list.append(&row);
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

    fn command_at(&self, index: i32) -> Option<&'static Command> {
        self.results
            .borrow()
            .get(usize::try_from(index).ok()?)
            .copied()
    }

    fn selected(&self) -> Option<&'static Command> {
        self.command_at(self.list.selected_row()?.index())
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
        self.pin.set_sensitive(selected.is_some());
        let pinned = selected.is_some_and(|command| self.pins.borrow().contains(&command.id));
        self.pin.set_label(if pinned {
            "Открепить"
        } else {
            "Закрепить"
        });
    }

    fn message(&self, message: Option<&str>) {
        self.feedback.set_text(message.unwrap_or_default());
        self.feedback.set_visible(message.is_some());
    }

    fn toggle_pin(&self) {
        let (Some(state), Some(command)) = (self.state.upgrade(), self.selected()) else {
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
            self.message(Some(&format!(
                "Не удалось сохранить закреплённые команды: {error}"
            )));
            return;
        }
        self.pins.replace(pins);
        self.rebuild(Some(command.id));
    }

    fn execute(&self, command: Option<&Command>) {
        let (Some(state), Some(command), Some(dialog)) =
            (self.state.upgrade(), command, self.dialog.upgrade())
        else {
            return;
        };
        if !command.can_run(&state) {
            self.message(Some("Команда недоступна для текущей панели или выделения."));
            return;
        }
        dialog.close();
        command.run(&state);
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
