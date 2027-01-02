use std::{io, path::PathBuf};

use super::{Commander, path_label};
use crate::{file_commands as commands, files};
use gtk::{gdk, gio, glib, prelude::*};
use std::rc::Rc;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Command {
    Pack,
    PackHere,
    Extract,
    Test,
    Link,
    Rename,
    RenameOne,
    BatchRename,
    Undo,
    Redo,
    SystemContext,
    Context,
    ContextOne,
    Compare,
    Diff,
    Print,
    Split,
    Join,
    Encode,
    Decode,
    ShowSums,
    SaveSums,
    VerifySums,
}

use Command::*;

type MenuItem = (Command, &'static str, &'static str, Option<&'static str>);

const GROUPS: &[&[MenuItem]] = &[
    &[
        (Pack, "pack", "Упаковать…", Some("<Alt>F5")),
        (PackHere, "pack-here", "Упаковать в текущую папку…", None),
        (Extract, "extract", "Распаковать…", Some("<Alt>F9")),
        (
            Test,
            "test-archive",
            "Протестировать архивы",
            Some("<Alt><Shift>F9"),
        ),
        (Link, "link", "Создать ярлык…", Some("<Control><Shift>F5")),
    ],
    &[
        (Rename, "rename", "Переименовать…", Some("<Shift>F6")),
        (
            RenameOne,
            "rename-one",
            "Переименовать файл под курсором…",
            Some("F2"),
        ),
        (
            BatchRename,
            "batch-rename",
            "Групповое переименование…",
            Some("<Control>m"),
        ),
        (
            Undo,
            super::rename_undo::ACTION,
            "Отменить",
            Some("<Control>z"),
        ),
        (
            Redo,
            super::rename_undo::REDO_ACTION,
            "Повторить",
            Some("<Control><Shift>z"),
        ),
    ],
    &[
        (
            SystemContext,
            "system-context",
            "Открыть с помощью…",
            Some("<Shift>F10"),
        ),
        (Context, "context", "Внутреннее контекстное меню", None),
        (
            ContextOne,
            "context-one",
            "Внутреннее меню файла под курсором",
            None,
        ),
        (Compare, "compare", "Сравнить по содержимому", None),
        (
            Diff,
            "diff",
            "Сравнить внутренним инструментом",
            Some("<Alt>c"),
        ),
        (Print, "print", "Печать…", None),
    ],
    &[
        (Split, "split", "Разбить файл…", None),
        (Join, "join", "Собрать файлы…", None),
        (Encode, "encode", "Кодировать (MIME, UUE, XXE)…", None),
        (
            Decode,
            "decode",
            "Декодировать (MIME, UUE, XXE, BinHex)…",
            None,
        ),
        (ShowSums, "show-sums", "Посмотреть контрольные суммы", None),
        (
            SaveSums,
            "save-sums",
            "Посчитать и сохранить контрольные суммы",
            None,
        ),
        (
            VerifySums,
            "verify-sums",
            "Проверить контрольные суммы",
            None,
        ),
    ],
];

pub(super) fn build(state: &Rc<Commander>, window: &gtk::ApplicationWindow) -> gtk::MenuButton {
    let menu = gio::Menu::new();
    menu.append_item(&super::command_palette::menu_item(state, window));
    let search = gio::SimpleAction::new("search-files", None);
    let weak = Rc::downgrade(state);
    search.connect_activate(move |_, _| {
        if let Some(state) = weak.upgrade().filter(|state| !state.viewer.visible()) {
            super::search_dialog::open(&state);
        }
    });
    window.add_action(&search);
    menu.append(Some(crate::tr!("Поиск файлов…")), Some("win.search-files"));
    let compare = gio::SimpleAction::new("compare-directories", None);
    let weak = Rc::downgrade(state);
    compare.connect_activate(move |_, _| {
        if let Some(state) = weak.upgrade() {
            super::compare_dirs::open(&state);
        }
    });
    window.add_action(&compare);
    menu.append(
        Some(crate::tr!("Сравнить папки…")),
        Some("win.compare-directories"),
    );
    for (id, label, open) in [
        (
            "disk-usage",
            crate::tr!("Анализ дискового пространства…"),
            super::disk_usage::open as fn(&Rc<Commander>),
        ),
        (
            "synchronize",
            crate::tr!("Синхронизировать папки…"),
            super::compare_dirs::synchronize as fn(&Rc<Commander>),
        ),
        (
            "backup-directory",
            crate::tr!("Резервная копия папки…"),
            super::compare_dirs::backup,
        ),
        (
            "wfx",
            crate::tr!("Виртуальные файловые системы (WFX)…"),
            super::wfx_panel::open,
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
    menu.append_section(None, &super::file_shelf::menu(state, window));
    for group in GROUPS {
        let section = gio::Menu::new();
        for &(command, id, label, accelerator) in *group {
            let action = gio::SimpleAction::new(id, None);
            if matches!(command, Undo | Redo) {
                action.set_enabled(false);
            }
            let weak = Rc::downgrade(state);
            action.connect_activate(move |_, _| {
                if let Some(state) = weak.upgrade() {
                    activate(&state, command);
                }
            });
            window.add_action(&action);
            let item = gio::MenuItem::new(Some(crate::tr!(label)), Some(&format!("win.{id}")));
            if let Some(accelerator) = accelerator {
                item.set_attribute_value("accel", Some(&accelerator.to_variant()));
            }
            section.append_item(&item);
        }
        menu.append_section(None, &section);
    }
    gtk::MenuButton::builder()
        .label(crate::tr!("Файл"))
        .menu_model(&menu)
        .build()
}

pub(super) fn shortcut(key: gdk::Key, modifiers: gdk::ModifierType) -> Option<Command> {
    use gdk::{Key as K, ModifierType as M};
    let key = key.to_lower();
    match (key, modifiers) {
        (K::F5, M::ALT_MASK) => Some(Pack),
        (K::F9, M::ALT_MASK) => Some(Extract),
        (K::F9, mask) if mask == M::ALT_MASK | M::SHIFT_MASK => Some(Test),
        (K::F5, mask) if mask == M::CONTROL_MASK | M::SHIFT_MASK => Some(Link),
        (K::F6, M::SHIFT_MASK) => Some(Rename),
        (K::F2, mask) if mask.is_empty() => Some(RenameOne),
        (K::m | K::M, M::CONTROL_MASK) => Some(BatchRename),
        (K::z, mask) if mask == M::CONTROL_MASK => Some(Undo),
        (K::z, mask) if mask == M::CONTROL_MASK | M::SHIFT_MASK => Some(Redo),
        (K::y, mask) if mask == M::CONTROL_MASK => Some(Redo),
        (K::F10, M::SHIFT_MASK) => Some(Context),
        (K::Menu, mask) if mask.is_empty() => Some(Context),
        (K::c | K::C, M::ALT_MASK) => Some(Diff),
        _ => None,
    }
}

pub(super) fn activate(state: &Rc<Commander>, command: Command) {
    if matches!(command, Undo | Redo) {
        super::rename_undo::confirm(state, command == Redo);
        return;
    }
    if matches!(command, Context | ContextOne) {
        super::context_menu::show_for_selection(state, command == ContextOne);
        return;
    }
    if state.file_operations_busy() {
        state.set_status(crate::tr!("Дождитесь завершения файловой операции."));
        return;
    }
    let active = state.active.get();
    let pane = &state.panes[active];
    if pane.loading.get() {
        return;
    }
    if matches!(command, Rename | RenameOne)
        && matches!(
            *pane.location.borrow(),
            Some(crate::locations::Location::Wfx(_))
        )
    {
        super::wfx_panel::rename(state, active, command == RenameOne);
        return;
    }
    if matches!(command, Rename | RenameOne)
        && pane
            .location
            .borrow()
            .as_ref()
            .is_some_and(crate::locations::Location::is_transfer_remote)
    {
        super::remote_actions::rename(state, active, command == RenameOne);
        return;
    }
    let mut selected = pane.selected_files();
    let comparison = matches!(command, Compare | Diff);
    if comparison && selected.len() == 1 && !state.panes[1 - active].loading.get() {
        selected.extend(state.panes[1 - active].selected_files());
    }
    if selected.is_empty() || (comparison && selected.len() != 2) {
        state.set_status(if comparison {
            crate::tr!("Выберите два файла для сравнения.")
        } else {
            crate::tr!("Выделите файл или папку.")
        });
        return;
    }
    if matches!(command, RenameOne | ContextOne | SystemContext) {
        if let Some(current) = pane.file_at_cursor() {
            selected = vec![current];
        } else {
            selected.truncate(1);
        }
    }
    if !matches!(
        command,
        Pack | PackHere
            | Test
            | BatchRename
            | Context
            | Compare
            | Diff
            | Decode
            | ShowSums
            | SaveSums
            | VerifySums
    ) && selected.len() != 1
    {
        state.set_status(crate::tr!("Для этой команды выберите один объект."));
        return;
    }
    let first = selected[0].0.clone();
    let parent = if let Some(parent) = pane.local_dir() {
        parent
    } else if matches!(command, Pack | PackHere) {
        state.set_status(crate::tr!("Для упаковки откройте папку с файлами."));
        return;
    } else {
        first.parent().unwrap_or(&first).to_owned()
    };
    let label = files::display(first.file_name().unwrap_or_default());
    let peer = &state.panes[1 - active];
    let destination = if peer.loading.get() {
        None
    } else {
        peer.local_dir()
    };
    let destination = destination.unwrap_or_else(|| parent.clone());
    match command {
        SystemContext => {
            let Some(window) = state.window.upgrade() else {
                return;
            };
            let dialog = gtk::AppChooserDialog::new(
                Some(&window),
                gtk::DialogFlags::MODAL,
                &gio::File::for_path(&first),
            );
            dialog.connect_response(move |dialog, response| {
                if response == gtk::ResponseType::Ok {
                    if let Some(app) = dialog.app_info() {
                        if let Err(error) =
                            app.launch(&[gio::File::for_path(&first)], gio::AppLaunchContext::NONE)
                        {
                            tracing_status(dialog, &error.to_string());
                        }
                    }
                }
                dialog.close();
            });
            dialog.present();
        }
        Context | ContextOne | Undo | Redo => unreachable!(),
        Rename | RenameOne => input_prompt(
            state,
            crate::tr!("Переименовать"),
            crate::tr!("Новое имя"),
            first
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or(""),
            move |state, title, value| {
                let item = selected[0].clone();
                super::rename_undo::perform(state, title, move || commands::rename(&item, &value));
            },
        ),
        BatchRename => super::batch_rename::open(state, selected),
        Link => path_prompt(
            state,
            crate::tr!("Создать символическую ссылку"),
            &format!("{label}.link"),
            destination,
            selected,
            |files, path| commands::shortcut(&files[0].0, path),
        ),
        Pack | PackHere => {
            let dest = if command == PackHere {
                parent.clone()
            } else {
                destination
            };
            path_prompt(
                state,
                crate::tr!("Упаковать: укажите имя с .tar.gz или .zip"),
                &format!("{label}.tar.gz"),
                dest,
                selected,
                move |files, path| commands::pack(&parent, files, path),
            );
        }
        Extract => path_prompt(
            state,
            crate::tr!("Распаковать в новую папку"),
            &format!("{label}.extracted"),
            destination,
            selected,
            |files, path| commands::extract(&files[0].0, files[0].1, path),
        ),
        Test => execute(
            state,
            crate::tr!("Проверка архивов"),
            selected,
            commands::test_archives,
        ),
        Compare | Diff => execute(
            state,
            crate::tr!("Сравнение файлов"),
            selected,
            move |files| commands::compare(&files[0].0, &files[1].0, command == Diff),
        ),
        Print => {
            let weak = Rc::downgrade(state);
            state.confirm(
                crate::tr!("Отправить файл на печать?"),
                &path_label(&first),
                crate::tr!("Печать"),
                false,
                false,
                move || {
                    if let Some(state) = weak.upgrade() {
                        execute(
                            &state,
                            crate::tr!("Печать"),
                            selected.clone(),
                            |files| commands::print(&files[0].0),
                        );
                    }
                },
            );
        }
        Split => prompt(
            state,
            crate::tr!("Разбить файл"),
            crate::tr!("Размер одной части в МиБ"),
            "64",
            selected,
            move |files, value| commands::split(&files[0].0, &destination, value),
        ),
        Join => {
            let output = label
                .strip_suffix(".parts")
                .map(str::to_owned)
                .unwrap_or_else(|| format!("{label}.joined"));
            path_prompt(
                state,
                crate::tr!("Собрать файлы из папки .parts"),
                &output,
                destination,
                selected,
                |files, path| commands::join(&files[0].0, path),
            );
        }
        Encode => prompt(
            state,
            crate::tr!("Кодировать"),
            crate::tr!("Формат MIME, UUE или XXE"),
            "MIME",
            selected,
            move |files, format| {
                let mut output = files[0].0.file_name().unwrap_or_default().to_os_string();
                output.push(".encoded");
                commands::encode(&files[0].0, &destination.join(output), format)
            },
        ),
        Decode => path_prompt(
            state,
            crate::tr!("Декодировать в новую папку"),
            &format!("{label}.decoded"),
            destination,
            selected,
            commands::decode,
        ),
        ShowSums | SaveSums | VerifySums => execute(
            state,
            crate::tr!("Контрольные суммы"),
            selected,
            move |files| {
                let mode = match command {
                    ShowSums => commands::Checksums::Show,
                    SaveSums => commands::Checksums::Save,
                    _ => commands::Checksums::Verify,
                };
                commands::checksums(files, mode)
            },
        ),
    }
}

fn tracing_status(dialog: &gtk::AppChooserDialog, message: &str) {
    let error = gtk::MessageDialog::builder()
        .transient_for(dialog)
        .text(crate::tr!("Не удалось открыть файл"))
        .secondary_text(message)
        .buttons(gtk::ButtonsType::Close)
        .build();
    error.connect_response(|error, _| error.close());
    error.present();
}

fn path_prompt(
    state: &Rc<Commander>,
    title: &str,
    initial: &str,
    directory: PathBuf,
    selected: Vec<commands::Selected>,
    op: impl Fn(&[commands::Selected], &std::path::Path) -> io::Result<String> + Send + Sync + 'static,
) {
    prompt(
        state,
        title,
        &crate::trf!("Имя в папке {}", path_label(&directory)),
        initial,
        selected,
        move |files, value| op(files, &directory.join(commands::name(value)?)),
    );
}

fn prompt(
    state: &Rc<Commander>,
    title: &str,
    label: &str,
    initial: &str,
    selected: Vec<commands::Selected>,
    op: impl Fn(&[commands::Selected], &str) -> io::Result<String> + Send + Sync + 'static,
) {
    let op = std::sync::Arc::new(op);
    input_prompt(state, title, label, initial, move |state, title, value| {
        let op = op.clone();
        execute(state, title, selected.clone(), move |files| {
            op(files, &value)
        });
    });
}

pub(super) fn input_prompt(
    state: &Rc<Commander>,
    title: &str,
    label: &str,
    initial: &str,
    accept: impl Fn(&Rc<Commander>, &str, String) + 'static,
) {
    let Some(window) = state.window.upgrade() else {
        return;
    };
    let dialog = gtk::Dialog::builder()
        .title(title)
        .modal(true)
        .transient_for(&window)
        .default_width(430)
        .build();
    let content = dialog.content_area();
    content.set_margin_top(12);
    content.set_margin_bottom(12);
    content.set_margin_start(12);
    content.set_margin_end(12);
    content.set_spacing(8);
    let caption = gtk::Label::builder()
        .label(label)
        .wrap(true)
        .xalign(0.0)
        .build();
    let entry = gtk::Entry::builder()
        .text(initial)
        .activates_default(true)
        .build();
    content.append(&caption);
    content.append(&entry);
    dialog.add_button(crate::tr!("Отмена"), gtk::ResponseType::Cancel);
    dialog.add_button(crate::tr!("Выполнить"), gtk::ResponseType::Accept);
    dialog.set_default_response(gtk::ResponseType::Accept);
    let weak = Rc::downgrade(state);
    let stem_only = title == crate::tr!("Переименовать")
        && state
            .preferences
            .settings
            .get(crate::settings::OptionId::RenameStem);
    let title = title.to_owned();
    let input = entry.downgrade();
    dialog.connect_response(move |dialog, response| {
        let value = input.upgrade().map(|input| input.text().to_string());
        dialog.close();
        if let (gtk::ResponseType::Accept, Some(state), Some(value)) =
            (response, weak.upgrade(), value)
        {
            accept(&state, &title, value);
        }
    });
    dialog.present();
    entry.grab_focus();
    let end = if stem_only {
        std::path::Path::new(initial)
            .file_stem()
            .and_then(|stem| stem.to_str())
            .map_or(-1, |stem| stem.chars().count() as i32)
    } else {
        -1
    };
    entry.select_region(0, end);
}

pub(super) fn execute(
    state: &Rc<Commander>,
    title: &str,
    selected: Vec<commands::Selected>,
    op: impl FnOnce(&[commands::Selected]) -> io::Result<String> + Send + 'static,
) {
    run(
        state,
        title,
        move || {
            for (path, identity) in &selected {
                identity.verify(path)?;
            }
            op(&selected)
        },
        |state, title, text| {
            if text.contains('\n') {
                state.set_status(crate::tr!("Готово."));
                show_report(state, title, &text);
            } else {
                state.set_status(&text);
            }
        },
    );
}

pub(super) fn run<T: Send + 'static>(
    state: &Rc<Commander>,
    title: &str,
    op: impl FnOnce() -> io::Result<T> + Send + 'static,
    finish: impl FnOnce(&Commander, &str, T) + 'static,
) {
    if !state.try_start_file_operation() {
        return;
    }
    state.update_buttons();
    state.set_status(&format!("{title}…"));
    let weak = Rc::downgrade(state);
    let title = title.to_owned();
    glib::spawn_future_local(async move {
        let result = gio::spawn_blocking(op).await;
        let Some(state) = weak.upgrade() else {
            return;
        };
        state.busy.set(false);
        state.update_buttons();
        state.refresh();
        match result {
            Ok(Ok(output)) => finish(&state, &title, output),
            Ok(Err(error)) => state.show_error(&title, &error.to_string(), true),
            Err(_) => state.show_error(&title, crate::tr!("Фоновая операция прервалась."), true),
        }
        state.schedule_next_copy();
    });
}

pub(super) fn show_report(state: &Commander, title: &str, text: &str) {
    let Some(window) = state.window.upgrade() else {
        return;
    };
    let dialog = gtk::Dialog::builder()
        .title(title)
        .transient_for(&window)
        .default_width(720)
        .default_height(420)
        .build();
    let view = gtk::TextView::builder()
        .editable(false)
        .monospace(true)
        .wrap_mode(gtk::WrapMode::None)
        .build();
    view.buffer().set_text(text);
    view.set_cursor_visible(false);
    let scroll = gtk::ScrolledWindow::builder()
        .hexpand(true)
        .vexpand(true)
        .child(&view)
        .build();
    dialog.content_area().append(&scroll);
    dialog.add_button(crate::tr!("Закрыть"), gtk::ResponseType::Close);
    dialog.connect_response(|dialog, _| dialog.close());
    dialog.present();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn undo_and_redo_have_distinct_keyboard_shortcuts() {
        use gdk::{Key as K, ModifierType as M};

        assert!(matches!(
            shortcut(K::z, M::CONTROL_MASK),
            Some(Command::Undo)
        ));
        assert!(matches!(
            shortcut(K::Z, M::CONTROL_MASK | M::SHIFT_MASK),
            Some(Command::Redo)
        ));
        assert!(matches!(
            shortcut(K::y, M::CONTROL_MASK),
            Some(Command::Redo)
        ));
    }
}
