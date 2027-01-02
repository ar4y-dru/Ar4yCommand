use super::*;
use gdk::{Key as K, ModifierType as M};

pub(super) type Binding = (K, M);

pub(super) const COMMANDS: [(&str, &str, Binding, Option<Action>); 7] = [
    ("view", "Просмотр", (K::F3, M::empty()), Some(Action::View)),
    ("edit", "Правка", (K::F4, M::empty()), Some(Action::Edit)),
    (
        "copy",
        "Копировать",
        (K::F5, M::empty()),
        Some(Action::Copy),
    ),
    (
        "move",
        "Переместить",
        (K::F6, M::empty()),
        Some(Action::Move),
    ),
    (
        "folder",
        "Новая папка",
        (K::F7, M::empty()),
        Some(Action::NewFolder),
    ),
    (
        "trash",
        "В корзину",
        (K::F8, M::empty()),
        Some(Action::Trash),
    ),
    ("search", "Поиск файлов", (K::F7, M::ALT_MASK), None),
];

pub(super) fn index(action: Option<Action>) -> usize {
    COMMANDS
        .iter()
        .position(|row| row.3 == action)
        .expect("missing command binding")
}

pub(super) fn label(state: &Commander, action: Action) -> String {
    let (key, mods) = state.bindings.borrow()[index(Some(action))];
    gtk::accelerator_get_label(key, mods).to_string()
}

fn normalized((key, modifiers): Binding) -> Binding {
    (key.to_lower(), modifiers)
}

fn available((key, modifiers): Binding) -> bool {
    let function_key = (K::F1..=K::F12).contains(&key);
    let character = key.to_unicode().is_some_and(|c| c.is_alphanumeric());
    if !(function_key
        || character && modifiers.intersects(M::CONTROL_MASK | M::ALT_MASK | M::SUPER_MASK))
    {
        return false;
    }
    if (key, modifiers) == command_palette::BINDING || file_menu::shortcut(key, modifiers).is_some()
    {
        return false;
    }
    if modifiers == M::CONTROL_MASK
        && matches!(
            key,
            K::F1
                | K::F2
                | K::a
                | K::c
                | K::f
                | K::h
                | K::l
                | K::p
                | K::q
                | K::r
                | K::t
                | K::v
                | K::w
                | K::x
                | K::y
                | K::z
        )
    {
        return false;
    }
    if modifiers == M::CONTROL_MASK | M::SHIFT_MASK && matches!(key, K::p | K::z) {
        return false;
    }
    modifiers != M::ALT_MASK || !(K::_1..=K::_6).contains(&key)
}

pub(super) fn load(settings: &crate::settings::Settings) -> [Binding; COMMANDS.len()] {
    let bindings = COMMANDS.map(|(id, _, default, _)| {
        settings
            .shortcut(id)
            .and_then(gtk::accelerator_parse)
            .map(normalized)
            .filter(|binding| available(*binding))
            .unwrap_or(default)
    });
    if duplicate(&bindings).is_some() {
        return COMMANDS.map(|(_, _, default, _)| default);
    }
    bindings
}

fn duplicate(bindings: &[Binding]) -> Option<(usize, usize)> {
    bindings.iter().enumerate().find_map(|(i, binding)| {
        bindings[..i]
            .iter()
            .position(|other| other == binding)
            .map(|previous| (previous, i))
    })
}

pub(super) fn activate(state: &Rc<Commander>, binding: Binding) -> bool {
    let binding = normalized(binding);
    let Some(index) = state
        .bindings
        .borrow()
        .iter()
        .position(|candidate| *candidate == binding)
    else {
        return false;
    };
    if let Some(action) = COMMANDS[index].3 {
        state.action(action);
    } else {
        search_dialog::open(state);
    }
    true
}

pub(super) fn update_delete_button(state: &Commander, button: &gtk::Button, permanent: bool) {
    let caption = if permanent {
        crate::tr!("Удалить")
    } else {
        crate::tr!("В корзину")
    };
    if let Some(label) = button
        .child()
        .and_then(|row| row.last_child())
        .and_downcast::<gtk::Label>()
    {
        if label.text() != caption {
            label.set_text(caption);
        }
    }
    let title = if permanent {
        crate::tr!("Удалить без корзины")
    } else {
        caption
    };
    let tooltip = format!("{title} ({})", label(state, Action::Trash));
    if button.tooltip_text().as_deref() != Some(tooltip.as_str()) {
        button.set_tooltip_text(Some(&tooltip));
        button.update_property(&[gtk::accessible::Property::Label(&tooltip)]);
    }
}

pub(super) fn refresh(state: &Commander) {
    let bindings = load(&state.preferences.settings);
    state.bindings.replace(bindings);
    for (action, button) in &state.actions {
        let index = index(Some(*action));
        let (key, modifiers) = bindings[index];
        let label = gtk::accelerator_get_label(key, modifiers);
        let caption = crate::tr!(COMMANDS[index].1);
        if let Some(keycap) = button
            .child()
            .and_then(|row| row.first_child())
            .and_downcast::<gtk::Label>()
        {
            keycap.set_text(&label);
        }
        if *action == Action::Trash {
            update_delete_button(
                state,
                button,
                matches!(
                    *state.panes[state.active.get()].location.borrow(),
                    Some(Location::Wfx(_))
                ),
            );
            continue;
        }
        let tooltip = format!("{caption} ({label})");
        button.set_tooltip_text(Some(&tooltip));
        button.update_property(&[gtk::accessible::Property::Label(&tooltip)]);
    }
    if let Some(app) = state
        .window
        .upgrade()
        .and_then(|window| window.application())
    {
        let (key, modifiers) = bindings[index(None)];
        let accelerator = gtk::accelerator_name(key, modifiers);
        app.set_accels_for_action("win.search-files", &[accelerator.as_str()]);
    }
}

pub(super) fn dialog(state: &Rc<Commander>) {
    let Some(window) = state.window.upgrade() else {
        return;
    };
    let dialog = gtk::Dialog::builder()
        .title(crate::tr!("Сочетания клавиш"))
        .transient_for(&window)
        .modal(true)
        .default_width(510)
        .build();
    dialog.add_button(crate::tr!("Отмена"), gtk::ResponseType::Cancel);
    dialog
        .add_button(crate::tr!("Применить"), gtk::ResponseType::Accept)
        .add_css_class("suggested-action");
    let content = gtk::Box::new(gtk::Orientation::Vertical, 8);
    content.set_margin_top(16);
    content.set_margin_bottom(16);
    content.set_margin_start(16);
    content.set_margin_end(16);
    let hint = gtk::Label::builder()
        .label(crate::tr!(
            "Выберите поле и нажмите сочетание. Backspace возвращает значение по умолчанию."
        ))
        .wrap(true)
        .xalign(0.0)
        .build();
    content.append(&hint);
    let feedback = gtk::Label::builder().wrap(true).xalign(0.0).build();
    feedback.add_css_class("error");
    let draft = Rc::new(RefCell::new(*state.bindings.borrow()));
    for (i, (_, title, default, _)) in COMMANDS.iter().copied().enumerate() {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        let label = gtk::Label::builder()
            .label(crate::tr!(title))
            .xalign(0.0)
            .hexpand(true)
            .build();
        let entry = gtk::Entry::builder()
            .editable(false)
            .width_chars(17)
            .build();
        entry.update_property(&[gtk::accessible::Property::Label(crate::tr!(title))]);
        let (key, modifiers) = draft.borrow()[i];
        entry.set_text(&gtk::accelerator_get_label(key, modifiers));
        label.set_mnemonic_widget(Some(&entry));
        row.append(&label);
        row.append(&entry);
        content.append(&row);
        let controller = gtk::EventControllerKey::new();
        controller.set_propagation_phase(gtk::PropagationPhase::Capture);
        let selection = Rc::clone(&draft);
        let weak = entry.downgrade();
        let feedback = feedback.clone();
        controller.connect_key_pressed(move |controller, key, _, modifiers| {
            if matches!(key, K::Tab | K::ISO_Left_Tab | K::Escape) {
                return glib::Propagation::Proceed;
            }
            if controller.current_event().and_then(|event| event.downcast::<gdk::KeyEvent>().ok()).is_some_and(|event| event.is_modifier()) {
                return glib::Propagation::Stop;
            }
            let modifiers = modifiers & (M::CONTROL_MASK | M::SHIFT_MASK | M::ALT_MASK | M::SUPER_MASK | M::META_MASK);
            let binding = if key == K::BackSpace && modifiers.is_empty() { default } else { normalized((key, modifiers)) };
            if !available(binding) {
                feedback.set_text(crate::tr!("Сочетание занято или недоступно. Выберите функциональную клавишу или букву с модификатором."));
                return glib::Propagation::Stop;
            }
            selection.borrow_mut()[i] = binding;
            if let Some(entry) = weak.upgrade() {
                entry.set_text(&gtk::accelerator_get_label(binding.0, binding.1));
            }
            show_conflict(&feedback, &selection.borrow()[..]);
            glib::Propagation::Stop
        });
        entry.add_controller(controller);
    }
    content.append(&feedback);
    dialog.content_area().append(&content);
    let weak = Rc::downgrade(state);
    dialog.connect_response(move |dialog, response| {
        if response == gtk::ResponseType::Accept {
            let bindings = draft.borrow();
            if show_conflict(&feedback, &bindings[..]) {
                return;
            }
            if let Some(state) = weak.upgrade() {
                let settings = &state.preferences.settings;
                let previous = *state.bindings.borrow();
                for ((id, _, _, _), (key, modifiers)) in
                    COMMANDS.iter().zip(bindings.iter().copied())
                {
                    settings.set_shortcut(id, &gtk::accelerator_name(key, modifiers));
                }
                if let Err(error) = settings.save() {
                    for ((id, _, _, _), (key, modifiers)) in COMMANDS.iter().zip(previous) {
                        settings.set_shortcut(id, &gtk::accelerator_name(key, modifiers));
                    }
                    feedback.set_text(&crate::trf!(
                        "Не удалось сохранить сочетания: {error}",
                        error = error
                    ));
                    return;
                }
                refresh(&state);
            }
        }
        dialog.close();
    });
    dialog.present();
}

fn show_conflict(label: &gtk::Label, bindings: &[Binding]) -> bool {
    if let Some((a, b)) = duplicate(bindings) {
        label.set_text(&crate::trf!(
            "Одинаковые сочетания у команд «{}» и «{}».",
            crate::tr!(COMMANDS[a].1),
            crate::tr!(COMMANDS[b].1)
        ));
        true
    } else {
        label.set_text("");
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_targets_are_unique() {
        for (i, row) in COMMANDS.iter().enumerate() {
            assert_eq!(index(row.3), i);
        }
    }

    #[test]
    fn default_shortcuts_are_unique_and_reserved_keys_are_rejected() {
        let mut bindings = COMMANDS.map(|(_, _, default, _)| default);
        assert!(bindings.iter().copied().all(available));
        assert_eq!(duplicate(&bindings), None);
        bindings[2] = bindings[0];
        assert_eq!(duplicate(&bindings), Some((0, 2)));
        assert!(!available((K::F1, M::CONTROL_MASK)));
        assert!(!available((K::F5, M::ALT_MASK)));
        assert!(!available((K::q, M::CONTROL_MASK)));
        assert!(!available((K::p, M::CONTROL_MASK)));
        assert!(!available(command_palette::BINDING));
        assert!(available(normalized((
            K::K,
            M::CONTROL_MASK | M::SHIFT_MASK
        ))));
    }
}
