use super::*;
use crate::archive::{self, Index};
use crate::files::{CopyChoice, CopyConflict, DirectoryIdentity, FileIdentity};

pub(super) fn open(state: &Rc<Commander>, i: usize, path: PathBuf, identity: FileIdentity) {
    let pane = &state.panes[i];
    if let Some(task) = pane.pending.borrow_mut().take() {
        task.abort();
    }
    let request = pane.request.get().wrapping_add(1);
    pane.request.set(request);
    state.set_loading(i, true);
    pane.update_info();
    state.update_buttons();
    let weak = Rc::downgrade(state);
    let task = glib::spawn_future_local(async move {
        let result = gio::spawn_blocking(move || archive::Index::open(path, identity)).await;
        let Some(state) = weak.upgrade() else { return };
        let pane = &state.panes[i];
        if pane.request.get() != request {
            return;
        }
        state.set_loading(i, false);
        match result {
            Ok(Ok(index)) => {
                state.set_status(crate::tr!(
                    "Архив только для чтения. F3 — просмотр, F5 — извлечение."
                ));
                state.navigate(i, Location::Archive(index, PathBuf::new()));
            }
            Ok(Err(error)) => state.show_error(
                crate::tr!("Не удалось открыть архив"),
                &error.to_string(),
                true,
            ),
            Err(_) => state.show_error(
                crate::tr!("Не удалось открыть архив"),
                crate::tr!("Ошибка фонового чтения."),
                true,
            ),
        }
        if !pane.loading.get() {
            pane.update_info();
            state.update_buttons();
        }
    });
    *pane.pending.borrow_mut() = Some(task);
}

pub(super) fn preview(state: &Rc<Commander>, index: Arc<Index>, member: PathBuf) {
    let (mime, _) = gio::content_type_guess(Some(&member), None);
    let image = mime.starts_with("image/");
    let limit = context_menu::preview_limit(image);
    let title = files::display(member.as_os_str());
    let weak = Rc::downgrade(state);
    glib::spawn_future_local(async move {
        let result = gio::spawn_blocking(move || index.preview(&member, limit)).await;
        let Some(state) = weak.upgrade() else { return };
        match result {
            Ok(Ok(data)) => context_menu::preview_data(&state, &title, image, data),
            Ok(Err(error)) => state.show_error(
                crate::tr!("Просмотр файла из архива"),
                &error.to_string(),
                true,
            ),
            Err(_) => state.show_error(
                crate::tr!("Просмотр файла из архива"),
                crate::tr!("Не удалось прочитать файл."),
                true,
            ),
        }
    });
}

pub(super) fn confirm_copy(state: &Rc<Commander>, i: usize, current: &Location) {
    let peer = &state.panes[1 - i];
    let Some(target) = peer.local_dir().filter(|_| !peer.loading.get()) else {
        state.set_status(crate::tr!(
            "Для извлечения откройте локальную папку в соседней панели."
        ));
        return;
    };
    let entries = state.panes[i].selected_entries();
    if entries.is_empty()
        || entries
            .iter()
            .any(|e| !matches!(e.kind, Kind::File | Kind::Directory))
    {
        state.set_status(crate::tr!(
            "Выделите файлы или папки. Ссылки и специальные файлы не извлекаются."
        ));
        return;
    }
    let directory = match DirectoryIdentity::from_path(&target) {
        Ok(directory) => directory,
        Err(error) => {
            state.set_status(&error.to_string());
            return;
        }
    };
    let name = if entries.len() == 1 {
        entries[0].name.clone()
    } else {
        crate::trf!("объектов: {}", entries.len())
    };
    let detail = crate::trf!(
        "Из архива: {}\nКуда: {}\nПрограмма не заменит совпадающие файлы.",
        current.label(),
        path_label(&target)
    );
    let job = Job::ArchiveCopy { target, directory };
    let items: Vec<_> = entries
        .into_iter()
        .map(|entry| (entry.location, None))
        .collect();
    let weak = Rc::downgrade(state);
    state.confirm(
        &crate::trf!("Извлечь — {name}?", name = name),
        &detail,
        crate::tr!("Извлечь"),
        false,
        true,
        move || {
            if let Some(state) = weak.upgrade() {
                state.enqueue_copy(job.clone(), items.clone(), &name);
            }
        },
    );
}

pub(super) fn copy(
    source: &Location,
    target: &Path,
    directory: DirectoryIdentity,
    progress: &JobProgress,
) -> std::io::Result<bool> {
    use std::io::{Error, ErrorKind};
    let Location::Archive(index, member) = source else {
        return Err(ErrorKind::InvalidInput.into());
    };
    let name = member.file_name().ok_or(ErrorKind::InvalidInput)?;
    directory.verify(target)?;
    let mut destination = target.join(name);
    let mut number = 1;
    let mut keep_both = false;
    let mut staged = None;
    loop {
        if progress.interrupted() {
            return Err(ErrorKind::Interrupted.into());
        }
        directory.verify(target)?;
        match fs::symlink_metadata(&destination) {
            Ok(_) => {
                if !keep_both {
                    match progress.resolve_conflict(CopyConflict {
                        destination,
                        can_replace: false,
                        remember: true,
                    }) {
                        CopyChoice::KeepBoth => keep_both = true,
                        CopyChoice::Skip => return Ok(false),
                        CopyChoice::Cancel => return Err(ErrorKind::Interrupted.into()),
                        CopyChoice::Replace => {
                            return Err(Error::other(crate::tr!(
                                "При извлечении нельзя заменить файл."
                            )));
                        }
                    }
                }
                destination = files::copy_name(member, target, number)?;
                number += 1;
                continue;
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        if staged.is_none() {
            staged = Some(index.stage(
                member,
                target,
                &|| progress.interrupted(),
                &mut |name, copied, total| {
                    progress.update_local(name, copied, total);
                },
                Some(&|path| progress.record_stage(recovery::Stage::Local(path.to_owned()))),
            )?);
        }
        if progress.interrupted() {
            return Err(ErrorKind::Interrupted.into());
        }
        directory.verify(target)?;
        let item = staged
            .as_ref()
            .expect("extracted member")
            .path()
            .join("item");
        match files::publish_copy(&item, &destination, files::publish) {
            Ok(()) => return Ok(true),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
}
