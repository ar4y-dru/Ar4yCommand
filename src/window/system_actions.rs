use std::ffi::OsStr;

use super::*;

mod network;
pub(super) use update::{check_updates, installation_diagnostics, open as update};
mod update;

#[derive(Default)]
pub(super) struct SystemActions {
    power_timer: RefCell<Option<glib::SourceId>>,
    network_timer: RefCell<Option<glib::SourceId>>,
    checkpoint: RefCell<Option<(gio::DBusConnection, glib::variant::ObjectPath)>>,
    running: Cell<usize>,
    checking: Cell<bool>,
    updating: Cell<bool>,
}

impl SystemActions {
    pub fn keep_window_open(&self) -> bool {
        self.updating.get() || self.running.get() != 0 || self.power_timer.borrow().is_some()
    }
}

#[derive(Clone, Copy)]
enum Action {
    System(&'static [&'static str]),
    Delayed(&'static str),
    CancelPower,
    Network(bool),
    TemporaryNetwork,
    TemporaryAdapter,
    RestoreNetwork,
}

const POWER: &[(&str, &str, Action)] = &[
    (
        "poweroff",
        "Выключить компьютер",
        Action::System(&["systemctl", "poweroff"]),
    ),
    (
        "reboot",
        "Перезагрузить компьютер",
        Action::System(&["systemctl", "reboot"]),
    ),
    (
        "suspend",
        "Перейти в спящий режим",
        Action::System(&["systemctl", "suspend"]),
    ),
    (
        "hibernate",
        "Перейти в гибернацию",
        Action::System(&["systemctl", "hibernate"]),
    ),
    (
        "lock",
        "Заблокировать сеанс",
        Action::System(&["loginctl", "lock-session"]),
    ),
    (
        "display-off",
        "Погасить экран (X11)",
        Action::System(&["xset", "dpms", "force", "off"]),
    ),
    (
        "firmware",
        "Перезагрузить в UEFI",
        Action::System(&["systemctl", "reboot", "--firmware-setup"]),
    ),
];
const TIMERS: &[(&str, &str, Action)] = &[
    (
        "poweroff-later",
        "Выключить компьютер через…",
        Action::Delayed("poweroff"),
    ),
    (
        "reboot-later",
        "Перезагрузить компьютер через…",
        Action::Delayed("reboot"),
    ),
    (
        "cancel-power",
        "Отменить таймер питания",
        Action::CancelPower,
    ),
];
const NETWORK: &[(&str, &str, Action)] = &[
    ("network-off", "Отключить сеть", Action::Network(false)),
    (
        "network-temporary",
        "Отключить сеть на несколько секунд…",
        Action::TemporaryNetwork,
    ),
    (
        "adapter-temporary",
        "Отключить сетевой адаптер на несколько секунд…",
        Action::TemporaryAdapter,
    ),
    ("network-on", "Включить сеть", Action::Network(true)),
    (
        "network-restore",
        "Завершить отключение досрочно",
        Action::RestoreNetwork,
    ),
];

pub(super) fn menu(state: &Rc<Commander>, window: &gtk::ApplicationWindow) -> gtk::MenuButton {
    let menu = gio::Menu::new();
    for (title, items) in [
        (None, POWER),
        (Some(crate::tr!("Таймер питания")), TIMERS),
        (Some(crate::tr!("Сеть")), NETWORK),
    ] {
        let section = gio::Menu::new();
        for &(id, label, action) in items {
            let label = crate::tr!(label);
            let item = gio::SimpleAction::new(id, None);
            let weak = Rc::downgrade(state);
            item.connect_activate(move |_, _| {
                if let Some(state) = weak.upgrade() {
                    activate(&state, label, action);
                }
            });
            window.add_action(&item);
            section.append(Some(label), Some(&format!("win.{id}")));
        }
        if let Some(title) = title {
            menu.append_submenu(Some(title), &section);
        } else {
            menu.append_section(None, &section);
        }
    }
    let button = gtk::MenuButton::builder()
        .icon_name("system-shutdown-symbolic")
        .tooltip_text(crate::tr!("Питание и сеть"))
        .menu_model(&menu)
        .build();
    style_menu(&button);
    button.update_property(&[gtk::accessible::Property::Label(crate::tr!(
        "Питание и сеть"
    ))]);
    button.add_css_class("flat");
    button
}

pub(super) fn offer_poweroff(state: &Rc<Commander>) {
    activate(
        state,
        crate::tr!("Копирование завершено. Выключить компьютер?"),
        Action::System(&["systemctl", "poweroff"]),
    );
}

fn activate(state: &Rc<Commander>, label: &'static str, action: Action) {
    let system = &state.system_actions;
    if matches!(action, Action::CancelPower) {
        let message = if let Some(timer) = system.power_timer.take() {
            timer.remove();
            crate::tr!("Таймер питания отменён.")
        } else {
            crate::tr!("Таймер питания не запущен.")
        };
        state.set_status(message);
        return;
    }
    if in_flatpak() {
        state.show_error(
            label,
            crate::tr!("Эта команда доступна в нативной сборке приложения."),
            true,
        );
        return;
    }
    if system.running.get() != 0 {
        state.set_status(crate::tr!("Дождитесь завершения системной команды."));
        return;
    }
    if matches!(action, Action::RestoreNetwork) {
        network::restore(state);
        return;
    }
    if system.checkpoint.borrow().is_some()
        && !matches!(action, Action::System(["loginctl" | "xset", ..]))
    {
        state.set_status(crate::tr!(
            "Дождитесь восстановления сети или завершите отключение досрочно."
        ));
        return;
    }
    if system.power_timer.borrow().is_some()
        && matches!(action, Action::TemporaryNetwork | Action::TemporaryAdapter)
    {
        state.set_status(crate::tr!("Сначала отмените таймер питания."));
        return;
    }
    if matches!(action, Action::System(["xset", ..]))
        && std::env::var("XDG_SESSION_TYPE").as_deref() == Ok("wayland")
    {
        state.show_error(
            label,
            crate::tr!("Эта команда поддерживает только сеансы X11."),
            true,
        );
        return;
    }
    let Some(window) = state.window.upgrade() else {
        return;
    };
    let dialog = gtk::Dialog::builder()
        .title(label.trim_end_matches('…'))
        .transient_for(&window)
        .modal(true)
        .build();
    dialog.add_button(crate::tr!("Отмена"), gtk::ResponseType::Cancel);
    dialog.add_button(crate::tr!("Подтвердить"), gtk::ResponseType::Accept);
    dialog.set_default_response(gtk::ResponseType::Cancel);
    let body = gtk::Box::new(gtk::Orientation::Vertical, 8);
    body.set_margin_top(12);
    body.set_margin_bottom(12);
    body.set_margin_start(16);
    body.set_margin_end(16);
    let timed = matches!(
        action,
        Action::Delayed(_) | Action::TemporaryNetwork | Action::TemporaryAdapter
    );
    let delay = timed.then(|| {
        let hint = if matches!(action, Action::Delayed(_)) {
            crate::tr!("Задержка в секундах. Оставьте приложение открытым.")
        } else {
            crate::tr!("Задержка в секундах. NetworkManager восстановит подключение.")
        };
        body.append(&gtk::Label::new(Some(hint)));
        let spin = gtk::SpinButton::with_range(1.0, 86_400.0, 1.0);
        spin.set_value(60.0);
        body.append(&spin);
        spin
    });
    let adapter = if matches!(action, Action::TemporaryAdapter) {
        let mut names: Vec<_> = fs::read_dir("/sys/class/net")
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| name != "lo" && !name.starts_with('-'))
            .collect();
        names.sort();
        if names.is_empty() {
            state.show_error(label, crate::tr!("Сетевые адаптеры не найдены."), true);
            return;
        }
        let labels: Vec<_> = names.iter().map(String::as_str).collect();
        body.append(&gtk::Label::new(Some(crate::tr!("Сетевой адаптер"))));
        let dropdown = gtk::DropDown::from_strings(&labels);
        body.append(&dropdown);
        Some((dropdown, names))
    } else {
        None
    };
    if !timed {
        body.append(&gtk::Label::new(Some(crate::tr!(
            "Выполнить системную команду?"
        ))));
    }
    dialog.content_area().append(&body);
    let weak = Rc::downgrade(state);
    dialog.connect_response(move |dialog, response| {
        if let Some(state) = weak
            .upgrade()
            .filter(|_| response == gtk::ResponseType::Accept)
        {
            let seconds = delay.as_ref().map(|spin| {
                spin.update();
                spin.value_as_int() as u32
            });
            let adapter = adapter
                .as_ref()
                .and_then(|(dropdown, names)| names.get(dropdown.selected() as usize).cloned());
            match action {
                Action::System(["systemctl", ..]) if state.file_operations_busy() => {
                    state.set_status(crate::tr!("Дождитесь завершения файловой операции."));
                }
                Action::System(args) => run(&state, label, owned(args), |state, _| {
                    state.set_status(label)
                }),
                Action::Delayed(verb) => schedule_power(&state, verb, seconds.unwrap_or(60)),
                Action::Network(on) => {
                    run(
                        &state,
                        label,
                        owned(&["nmcli", "networking", if on { "on" } else { "off" }]),
                        |state, _| state.set_status(label),
                    );
                }
                Action::TemporaryNetwork | Action::TemporaryAdapter => {
                    if !matches!(action, Action::TemporaryAdapter) || adapter.is_some() {
                        network::disconnect(&state, adapter, seconds.unwrap_or(60));
                    }
                }
                Action::CancelPower | Action::RestoreNetwork => {}
            }
        }
        dialog.close();
    });
    dialog.present();
}

fn schedule_power(state: &Rc<Commander>, verb: &'static str, seconds: u32) {
    let weak = Rc::downgrade(state);
    let timer = glib::timeout_add_local_once(Duration::from_secs(seconds.into()), move || {
        if let Some(state) = weak.upgrade() {
            state.system_actions.power_timer.take();
            if state.file_operations_busy() {
                state.show_error(
                    crate::tr!("Таймер питания"),
                    crate::tr!("Команда отменена, потому что выполняется файловая операция."),
                    true,
                );
            } else {
                run(
                    &state,
                    crate::tr!("Таймер питания"),
                    owned(&["systemctl", verb]),
                    |_, _| {},
                );
            }
        }
    });
    if let Some(previous) = state.system_actions.power_timer.replace(Some(timer)) {
        previous.remove();
    }
    state.set_status(&crate::trf!(
        "Таймер питания установлен на {seconds} с.",
        seconds = seconds
    ));
}

fn owned(args: &[&str]) -> Vec<String> {
    args.iter().map(|arg| (*arg).to_owned()).collect()
}

fn run(
    state: &Rc<Commander>,
    label: &'static str,
    args: Vec<String>,
    done: impl FnOnce(&Rc<Commander>, &str) + 'static,
) {
    let argv: Vec<_> = args.iter().map(OsStr::new).collect();
    let launcher = gio::SubprocessLauncher::new(
        gio::SubprocessFlags::STDOUT_PIPE | gio::SubprocessFlags::STDERR_PIPE,
    );
    launcher.setenv("LC_ALL", "C", true);
    let process = match launcher.spawn(&argv) {
        Ok(process) => process,
        Err(err) => {
            state.show_error(label, &err.to_string(), true);
            return;
        }
    };
    state
        .system_actions
        .running
        .set(state.system_actions.running.get() + 1);
    let state = Rc::clone(state);
    glib::spawn_future_local(async move {
        let result = process.communicate_utf8_future(None).await;
        state
            .system_actions
            .running
            .set(state.system_actions.running.get() - 1);
        match result {
            Ok((output, _)) if process.is_successful() => {
                done(&state, output.as_deref().unwrap_or(""))
            }
            Ok((_, error)) => state.show_error(
                label,
                error
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(crate::tr!("Системная команда завершилась с ошибкой.")),
                true,
            ),
            Err(error) => state.show_error(label, &error.to_string(), true),
        }
    });
}

fn in_flatpak() -> bool {
    Path::new("/.flatpak-info").exists()
}
