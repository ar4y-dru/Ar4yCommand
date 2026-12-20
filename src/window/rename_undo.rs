use super::{Commander, file_menu, path_label};
use crate::file_commands::{RenameReport, RenameUndo};
use gtk::{gio, prelude::*};
use std::{io, rc::Rc, sync::Arc};

pub(super) const ACTION: &str = "undo-rename";
const TITLE: &str = "Отмена переименования";

fn ready(state: &Commander) -> bool {
    !state.file_operations_busy() && !state.workspaces.is_restoring()
}

pub(super) fn update_action(state: &Commander) {
    if let Some(action) = state
        .window
        .upgrade()
        .and_then(|window| window.lookup_action(ACTION))
        .and_downcast::<gio::SimpleAction>()
    {
        action.set_enabled(ready(state) && state.last_rename.borrow().is_some());
    }
}

fn remember(state: &Commander, undo: RenameUndo) {
    state
        .last_rename
        .replace((!undo.is_empty()).then(|| Arc::new(undo)));
    update_action(state);
}

pub(super) fn perform(
    state: &Rc<Commander>,
    title: &str,
    op: impl FnOnce() -> io::Result<RenameReport> + Send + 'static,
) {
    file_menu::run(state, title, op, |state, title, report| {
        let RenameReport {
            changed,
            undo,
            error,
        } = report;
        let can_undo = !undo.is_empty();
        if changed != 0 {
            remember(state, undo);
        }
        let message = if changed == 0 && error.is_none() {
            crate::tr!("Имена не изменились.").to_owned()
        } else if can_undo {
            crate::trf!(
                "Переименовано: {changed}. Ctrl+Z — вернуть прежние имена.",
                changed = changed
            )
        } else {
            crate::trf!("Переименовано: {changed}.", changed = changed)
        };
        state.set_status(&message);
        if let Some(error) = error {
            state.show_error(title, &format!("{message}\n{error}"), true);
        }
    });
}

pub(super) fn confirm(state: &Rc<Commander>) {
    if !ready(state) {
        state.set_status(crate::tr!("Дождитесь завершения текущей операции."));
        return;
    }
    let Some(undo) = state.last_rename.borrow().clone() else {
        state.set_status(crate::tr!("Нет локального переименования для отмены."));
        return;
    };
    let count = undo.len();
    let mut detail = crate::trf!("Объектов: {count}", count = count);
    for (from, to) in undo.paths().take(3) {
        detail.push_str(&format!("\n{} → {}", path_label(from), path_label(to)));
    }
    if count > 3 {
        detail.push_str(&crate::trf!("\nИ ещё: {}.", count - 3));
    }
    detail.push_str(crate::tr!(
        "\n\nЕсли объект изменился или прежнее имя занято, имена не вернутся."
    ));
    let expected = Arc::downgrade(&undo);
    let weak = Rc::downgrade(state);
    state.confirm(
        crate::tr!("Вернуть прежние имена?"),
        &detail,
        crate::tr!("Вернуть имена"),
        false,
        false,
        move || {
            let Some(state) = weak.upgrade() else {
                return;
            };
            if !ready(&state) {
                state.set_status(crate::tr!("Дождитесь завершения текущей операции."));
                return;
            }
            let mut slot = state.last_rename.borrow_mut();
            if !slot
                .as_ref()
                .is_some_and(|current| expected.ptr_eq(&Arc::downgrade(current)))
            {
                drop(slot);
                state.set_status(crate::tr!(
                    "Последнее переименование изменилось. Откройте отмену заново."
                ));
                return;
            }
            let undo = slot.take().unwrap();
            drop(slot);
            file_menu::run(
                &state,
                crate::tr!(TITLE),
                move || {
                    let mut undo = Arc::unwrap_or_clone(undo);
                    let result = undo.revert();
                    Ok((undo, result))
                },
                |state, title, (undo, result)| {
                    remember(state, undo);
                    match result {
                        Ok(count) => state
                            .set_status(&crate::trf!("Возвращено имён: {count}.", count = count)),
                        Err(error) => {
                            state.set_status(crate::tr!(
                                "Не удалось завершить отмену переименования."
                            ));
                            state.show_error(title, &error.to_string(), true);
                        }
                    }
                },
            );
        },
    );
}
