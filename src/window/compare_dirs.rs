use std::{
    collections::{BTreeMap, HashMap},
    ffi::OsString,
};

use super::*;

mod sync;
pub(super) use sync::{backup, synchronize};

const LIMIT: usize = 1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Difference {
    Left,
    Right,
    Changed,
    Unreadable,
}

const NO_LINKS: gio::FileQueryInfoFlags = gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS;
const META: &str = "standard::name,standard::type,standard::size,standard::symlink-target,time::modified,time::modified-nsec,time::modified-usec";

fn child(root: &Location, relative: &Path) -> Option<Location> {
    if !relative
        .components()
        .all(|c| matches!(c, std::path::Component::Normal(_)))
    {
        return None;
    }
    if relative.as_os_str().is_empty() {
        return Some(root.clone());
    }
    match root {
        Location::Local(path) => Some(Location::Local(path.join(relative))),
        Location::Remote(uri) => {
            RemoteUri::parse(&uri.file().resolve_relative_path(relative).uri())
                .map(Location::Remote)
        }
        _ => None,
    }
}

fn eligible(location: &Location) -> bool {
    location.local_path().is_some() || location.is_transfer_remote()
}

fn hash_stream(file: &gio::File, cancel: &gio::Cancellable) -> Result<Vec<u8>, glib::Error> {
    let stream = file.read(Some(cancel))?;
    let mut hash = glib::Checksum::new(glib::ChecksumType::Sha256).expect("SHA-256 is available");
    let mut bytes = vec![0_u8; 256 * 1024];
    loop {
        let size = stream.read(&mut bytes, Some(cancel))?;
        if size == 0 {
            break;
        }
        hash.update(&bytes[..size]);
    }
    Ok(hash.digest())
}

fn read_dir(
    root: &Location,
    relative: &Path,
    cancel: &gio::Cancellable,
) -> Option<BTreeMap<OsString, gio::FileInfo>> {
    let folder = child(root, relative)?.file()?;
    if folder.query_file_type(NO_LINKS, Some(cancel)) != gio::FileType::Directory {
        return None;
    }
    let kids = folder
        .enumerate_children(META, NO_LINKS, Some(cancel))
        .ok()?;
    let mut result = BTreeMap::new();
    while let Some(info) = kids.next_file(Some(cancel)).ok()? {
        let name = info.name();
        if !matches!(name.components().next(), Some(std::path::Component::Normal(part)) if part == name.as_os_str())
        {
            return None;
        }
        result.insert(name.into_os_string(), info);
    }
    Some(result)
}

fn compare_remote(
    roots: &[Location; 2],
    contents: bool,
    cancel: &gio::Cancellable,
) -> Vec<(PathBuf, Difference)> {
    use gio::FileType::{Directory, Regular, SymbolicLink};
    let mut result = Vec::new();
    let [Some(left_root), Some(right_root)] = roots.each_ref().map(Location::file) else {
        return result;
    };
    if left_root.equal(&right_root) {
        return result;
    }
    let mut pending = vec![PathBuf::new()];
    while let Some(relative) = pending.pop() {
        if cancel.is_cancelled() {
            break;
        }
        let [Some(a), Some(b)] = roots
            .each_ref()
            .map(|root| read_dir(root, &relative, cancel))
        else {
            result.push((relative, Difference::Unreadable));
            if result.len() > LIMIT {
                break;
            }
            continue;
        };
        let mut pairs = BTreeMap::new();
        for (index, entries) in [a, b].into_iter().enumerate() {
            for (name, info) in entries {
                let pair: &mut [Option<gio::FileInfo>; 2] = pairs.entry(name).or_default();
                pair[index] = Some(info);
            }
        }
        for (name, pair) in pairs {
            if cancel.is_cancelled() {
                return result;
            }
            let relative = relative.join(name);
            let diff = match pair {
                [Some(_), None] => Difference::Left,
                [None, Some(_)] => Difference::Right,
                [Some(a), Some(b)] => match (a.file_type(), b.file_type()) {
                    (Directory, Directory) => {
                        pending.push(relative);
                        continue;
                    }
                    (Regular, Regular) if a.size() == b.size() => {
                        if contents {
                            let digest = |root: &Location| {
                                let file = child(root, &relative)?.file()?;
                                if file.query_file_type(NO_LINKS, Some(cancel))
                                    != gio::FileType::Regular
                                {
                                    return None;
                                }
                                hash_stream(&file, cancel).ok()
                            };
                            match digest(&roots[0]).zip(digest(&roots[1])) {
                                Some((a, b)) if a == b => continue,
                                Some(_) => Difference::Changed,
                                None => Difference::Unreadable,
                            }
                        } else {
                            let modified = |info: &gio::FileInfo| {
                                info.has_attribute("time::modified").then(|| {
                                    (
                                        info.attribute_uint64("time::modified"),
                                        if info.has_attribute("time::modified-usec") {
                                            info.attribute_uint32("time::modified-usec")
                                        } else {
                                            info.attribute_uint32("time::modified-nsec") / 1000
                                        },
                                    )
                                })
                            };
                            match modified(&a).zip(modified(&b)) {
                                Some((a, b)) if a == b => continue,
                                Some(_) => Difference::Changed,
                                None => Difference::Unreadable,
                            }
                        }
                    }
                    (SymbolicLink, SymbolicLink) => {
                        match a.symlink_target().zip(b.symlink_target()) {
                            Some((a, b)) if a == b => continue,
                            Some(_) => Difference::Changed,
                            None => Difference::Unreadable,
                        }
                    }
                    _ => Difference::Changed,
                },
                [None, None] => continue,
            };
            result.push((relative, diff));
            if result.len() > LIMIT {
                return result;
            }
        }
    }
    result.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    result
}

#[derive(Clone)]
struct Transfer {
    job: Job,
    source: JobItem,
    target: String,
}

fn plan(
    roots: &[Location; 2],
    relative: &Path,
    diff: Difference,
    from: usize,
    cancel: &gio::Cancellable,
) -> Option<Transfer> {
    let allowed = match diff {
        Difference::Left => from == 0,
        Difference::Right => from == 1,
        Difference::Changed => true,
        Difference::Unreadable => false,
    };
    if !allowed || cancel.is_cancelled() {
        return None;
    }
    let source = child(&roots[from], relative)?;
    let other = child(&roots[1 - from], relative)?;
    let target = child(&roots[1 - from], relative.parent()?)?;
    let directory = target
        .local_path()
        .map(files::DirectoryIdentity::from_path)
        .transpose()
        .ok()?;
    let target_file = target.file()?;
    let source_file = source.file()?;
    let other_file = other.file()?;
    if target_file.query_file_type(NO_LINKS, Some(cancel)) != gio::FileType::Directory {
        return None;
    }
    if diff == Difference::Changed
        && (source_file.query_file_type(NO_LINKS, Some(cancel)) != gio::FileType::Regular
            || other_file.query_file_type(NO_LINKS, Some(cancel)) != gio::FileType::Regular)
    {
        return None;
    }
    let identity = source
        .local_path()
        .map(files::FileIdentity::from_path)
        .transpose()
        .ok()?;
    let job = if let (Some(target), Some(directory), Some(_)) =
        (target.local_path(), directory, identity)
    {
        let expected = other
            .local_path()
            .and_then(|path| files::FileIdentity::from_path(path).ok());
        if (diff == Difference::Changed) != expected.is_some() {
            return None;
        }
        Job::Copy {
            target: target.to_owned(),
            directory,
            intent: files::CopyIntent::Compared(expected),
        }
    } else if network_copy::accepts_network_copy(Some(&source), Some(&target))
        && matches!(
            source_file.query_file_type(NO_LINKS, Some(cancel)),
            gio::FileType::Regular | gio::FileType::Directory
        )
    {
        let mut snapshots = HashMap::new();
        if let Location::Remote(uri) = &source {
            let info = source_file
                .query_info(
                    locations::REMOTE_IDENTITY_ATTRIBUTES,
                    NO_LINKS,
                    Some(cancel),
                )
                .ok()?;
            if !matches!(
                locations::remote_file_type(&info),
                gio::FileType::Regular | gio::FileType::Directory
            ) {
                return None;
            }
            snapshots.insert(uri.clone(), locations::RemoteIdentity::capture(&info)?);
        }
        Job::NetworkCopy {
            target: target.clone(),
            directory,
            snapshots: Arc::new(snapshots),
            resume: None,
        }
    } else {
        return None;
    };
    Some(Transfer {
        job,
        source: (source, identity),
        target: target.label(),
    })
}

fn compare(roots: [PathBuf; 2], contents: bool, cancel: &AtomicBool) -> Vec<(PathBuf, Difference)> {
    if roots[0] == roots[1] {
        return Vec::new();
    }
    let mut result = Vec::new();
    let mut pending = vec![PathBuf::new()];
    while let Some(relative) = pending.pop() {
        let mut entries: BTreeMap<OsString, [bool; 2]> = BTreeMap::new();
        let mut unreadable = false;
        for (side, root) in roots.iter().enumerate() {
            let folder = root.join(&relative);
            let Ok(children) = fs::symlink_metadata(&folder).and_then(|meta| {
                if meta.is_dir() {
                    fs::read_dir(&folder)
                } else {
                    Err(std::io::ErrorKind::NotADirectory.into())
                }
            }) else {
                unreadable = true;
                break;
            };
            for entry in children {
                if cancel.load(Ordering::Relaxed) {
                    return result;
                }
                match entry {
                    Ok(entry) => entries.entry(entry.file_name()).or_default()[side] = true,
                    Err(_) => unreadable = true,
                }
            }
        }
        if unreadable {
            result.push((relative, Difference::Unreadable));
            if result.len() > LIMIT {
                break;
            }
            continue;
        }
        for (name, present) in entries {
            if cancel.load(Ordering::Relaxed) {
                return result;
            }
            let relative = relative.join(name);
            let difference = match present {
                [true, false] => Difference::Left,
                [false, true] => Difference::Right,
                _ => {
                    let [left, right] = roots.each_ref().map(|root| root.join(&relative));
                    match (fs::symlink_metadata(&left), fs::symlink_metadata(&right)) {
                        (Ok(a), Ok(b)) if a.is_dir() && b.is_dir() => {
                            pending.push(relative);
                            continue;
                        }
                        (Ok(a), Ok(b)) if a.is_file() && b.is_file() && a.len() == b.len() => {
                            let equal = if contents {
                                crate::search::hash(&left, cancel).and_then(|hash| {
                                    crate::search::hash(&right, cancel).map(|other| hash == other)
                                })
                            } else {
                                a.modified()
                                    .and_then(|date| b.modified().map(|other| date == other))
                            };
                            match equal {
                                Ok(true) => continue,
                                Ok(false) => Difference::Changed,
                                Err(_) => Difference::Unreadable,
                            }
                        }
                        (Ok(a), Ok(b)) if a.is_symlink() && b.is_symlink() => {
                            match (fs::read_link(left), fs::read_link(right)) {
                                (Ok(a), Ok(b)) if a == b => continue,
                                (Ok(_), Ok(_)) => Difference::Changed,
                                _ => Difference::Unreadable,
                            }
                        }
                        (Ok(_), Ok(_)) => Difference::Changed,
                        _ => Difference::Unreadable,
                    }
                }
            };
            result.push((relative, difference));
            if result.len() > LIMIT {
                return result;
            }
        }
    }
    result.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    result
}

pub(super) fn open(state: &Rc<Commander>) {
    if state.panes.iter().any(|pane| pane.loading.get()) {
        state.set_status(crate::tr!("Дождитесь загрузки обеих папок."));
        return;
    }
    let [Some(left), Some(right)] = state
        .panes
        .each_ref()
        .map(|pane| pane.location.borrow().clone().filter(eligible))
    else {
        state.set_status(crate::tr!(
            "Для сравнения откройте локальные папки или сетевые расположения в обеих панелях."
        ));
        return;
    };
    let Some(window) = state.window.upgrade() else {
        return;
    };
    let dialog = gtk::Dialog::builder()
        .title(crate::tr!("Сравнение папок"))
        .transient_for(&window)
        .default_width(680)
        .default_height(440)
        .build();
    dialog.add_button(crate::tr!("Закрыть"), gtk::ResponseType::Close);
    let check = gtk::CheckButton::with_label(crate::tr!("Сравнивать содержимое по SHA-256"));
    let run = gtk::Button::with_label(crate::tr!("Сравнить"));
    run.add_css_class("suggested-action");
    let status = gtk::Label::builder().xalign(0.0).wrap(true).build();
    let list = gtk::ListBox::new();
    list.set_selection_mode(gtk::SelectionMode::Multiple);
    let content = dialog.content_area();
    content.set_spacing(8);
    content.set_margin_top(12);
    content.set_margin_start(12);
    content.set_margin_end(12);
    for (side, path) in [(crate::tr!("Слева"), &left), (crate::tr!("Справа"), &right)] {
        content.append(
            &gtk::Label::builder()
                .label(format!("{side} — {}", path.label()))
                .xalign(0.0)
                .ellipsize(pango::EllipsizeMode::Middle)
                .selectable(true)
                .build(),
        );
    }
    let toolbar = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    toolbar.append(&check);
    toolbar.append(&run);
    content.append(&toolbar);
    content.append(&status);
    content.append(
        &gtk::ScrolledWindow::builder()
            .vexpand(true)
            .child(&list)
            .build(),
    );
    let action_bar = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let hint = gtk::Label::builder()
        .label(crate::tr!(
            "Выберите строки для копирования. Удаления не будет."
        ))
        .xalign(0.0)
        .wrap(true)
        .hexpand(true)
        .build();
    hint.add_css_class("dim-label");
    action_bar.append(&hint);
    let plans: Rc<RefCell<Vec<[Option<Transfer>; 2]>>> = Default::default();
    let buttons = [
        crate::tr!("Копировать вправо →"),
        crate::tr!("← Копировать влево"),
    ]
    .map(gtk::Button::with_label);
    for (side, button) in buttons.iter().enumerate() {
        button.set_sensitive(false);
        action_bar.append(button);
        let weak = Rc::downgrade(state);
        let weak_list = list.downgrade();
        let weak_dialog = dialog.downgrade();
        let plans = plans.clone();
        button.connect_clicked(move |_| {
            let (Some(state), Some(list)) = (weak.upgrade(), weak_list.upgrade()) else {
                return;
            };
            let plans = plans.borrow();
            let rows = list.selected_rows();
            let copies: Vec<_> = rows
                .iter()
                .filter_map(|row| plans.get(row.index() as usize)?[side].clone())
                .collect();
            if copies.is_empty() || !state.can_navigate() {
                return;
            }
            let summary = copies
                .iter()
                .take(5)
                .map(|copy| format!("{} → {}", copy.source.0.label(), copy.target))
                .collect::<Vec<_>>()
                .join("\n");
            let extra = if copies.len() < rows.len() {
                crate::trf!(
                    "\nСтроки, недоступные в этом направлении: {}.",
                    rows.len() - copies.len()
                )
            } else {
                String::new()
            };
            let weak = Rc::downgrade(&state);
            let dialog = weak_dialog.clone();
            let detail = crate::trf!(
                "Объектов: {}. Ничего не будет удалено.{extra}\n{summary}",
                copies.len(),
                extra = extra,
                summary = summary
            );
            if let Some(confirm) = state.confirm(
                crate::tr!("Скопировать выбранные различия?"),
                &detail,
                crate::tr!("Копировать"),
                false,
                true,
                move || {
                    if let Some(state) = weak.upgrade() {
                        // Persist the entire plan before starting the first job.
                        let tasks = copies
                            .iter()
                            .map(|copy| QueuedCopy {
                                label: format!("{} → {}", copy.source.0.label(), copy.target),
                                job: copy.job.clone(),
                                items: vec![copy.source.clone()],
                            })
                            .collect();
                        let dialog = dialog.clone();
                        if let Some(dialog) = dialog.upgrade() {
                            dialog.set_sensitive(false);
                        }
                        state.push_copies(tasks, move |result| {
                            if let Some(dialog) = dialog.upgrade() {
                                if result.is_ok() {
                                    dialog.close();
                                } else {
                                    dialog.set_sensitive(true);
                                }
                            }
                        });
                    }
                },
            ) {
                if let Some(parent) = weak_dialog.upgrade() {
                    confirm.set_transient_for(Some(&parent));
                }
            }
        });
    }
    content.append(&action_bar);
    let selected_plans = plans.clone();
    list.connect_selected_rows_changed(move |list| {
        let plans = selected_plans.borrow();
        let rows = list.selected_rows();
        for (side, button) in buttons.iter().enumerate() {
            button.set_sensitive(rows.iter().any(|row| {
                plans
                    .get(row.index() as usize)
                    .is_some_and(|plan| plan[side].is_some())
            }));
        }
    });
    let cancel = Arc::new(AtomicBool::new(false));
    let cancellable = gio::Cancellable::new();
    let remote_cancel = cancellable.clone();
    let closing = Arc::clone(&cancel);
    dialog.connect_close_request(move |_| {
        closing.store(true, Ordering::Relaxed);
        remote_cancel.cancel();
        glib::Propagation::Proceed
    });
    dialog.connect_response(|dialog, _| dialog.close());
    run.connect_clicked(move |button| {
        button.set_sensitive(false);
        let contents = check.is_active();
        check.set_sensitive(false);
        plans.borrow_mut().clear();
        while let Some(child) = list.first_child() {
            list.remove(&child);
        }
        status.set_text(crate::tr!("Сравниваю папки…"));
        let roots = [left.clone(), right.clone()];
        let (button, check, status, list) =
            (button.clone(), check.clone(), status.clone(), list.clone());
        let cancelled = Arc::clone(&cancel);
        let worker_cancel = Arc::clone(&cancel);
        let remote_cancel = cancellable.clone();
        let plans = plans.clone();
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(move || {
                let diffs = if let [Some(a), Some(b)] = roots.each_ref().map(Location::local_path) {
                    compare([a.to_owned(), b.to_owned()], contents, &worker_cancel)
                } else {
                    compare_remote(&roots, contents, &remote_cancel)
                };
                let limited = diffs.len() > LIMIT;
                let rows = diffs
                    .into_iter()
                    .take(LIMIT)
                    .map(|(relative, diff)| {
                        let transfers =
                            [0, 1].map(|side| plan(&roots, &relative, diff, side, &remote_cancel));
                        (relative, diff, transfers)
                    })
                    .collect::<Vec<_>>();
                (rows, limited)
            })
            .await;
            if cancelled.load(Ordering::Relaxed) {
                return;
            }
            button.set_sensitive(true);
            check.set_sensitive(true);
            let Ok((result, limited)) = result else {
                status.set_text(crate::tr!("Сравнение прервалось."));
                return;
            };
            status.set_text(&match result.len() {
                0 => crate::tr!("Различий нет.").into(),
                _ if limited => crate::trf!("Показаны первые {LIMIT} различий.", LIMIT = LIMIT),
                n => crate::trf!("Различий: {n}", n = n),
            });
            for (relative, difference, transfers) in result {
                let (caption, class) = match difference {
                    Difference::Left => (crate::tr!("Только слева"), "diff-left"),
                    Difference::Right => (crate::tr!("Только справа"), "diff-right"),
                    Difference::Changed => (crate::tr!("Отличается"), "diff-changed"),
                    Difference::Unreadable => {
                        (crate::tr!("Не удалось прочитать"), "diff-unreadable")
                    }
                };
                let row = gtk::ListBoxRow::new();
                row.set_selectable(transfers.iter().any(Option::is_some));
                let cells = gtk::Box::new(gtk::Orientation::Horizontal, 12);
                cells.append(
                    &gtk::Label::builder()
                        .label(caption)
                        .xalign(0.0)
                        .width_chars(24)
                        .css_classes(["diff-label", class])
                        .build(),
                );
                let label = if relative.as_os_str().is_empty() {
                    ".".into()
                } else {
                    path_label(&relative)
                };
                cells.append(
                    &gtk::Label::builder()
                        .label(&label)
                        .tooltip_text(&label)
                        .xalign(0.0)
                        .ellipsize(pango::EllipsizeMode::Middle)
                        .hexpand(true)
                        .build(),
                );
                row.set_child(Some(&cells));
                plans.borrow_mut().push(transfers);
                list.append(&row);
            }
        });
    });
    dialog.present();
    run.emit_clicked();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_relative_paths_and_equal_size_files_without_following_links() {
        let left = tempfile::tempdir().unwrap();
        let right = tempfile::tempdir().unwrap();
        for root in [left.path(), right.path()] {
            fs::create_dir(root.join("nested")).unwrap();
            fs::write(root.join("same"), b"identical").unwrap();
            std::os::unix::fs::symlink(".", root.join("loop")).unwrap();
        }
        fs::write(left.path().join("nested/left"), b"left").unwrap();
        fs::write(right.path().join("nested/right"), b"right").unwrap();
        fs::write(left.path().join("different"), b"abc").unwrap();
        fs::write(right.path().join("different"), b"abd").unwrap();
        assert_eq!(
            compare(
                [left.path().into(), right.path().into()],
                true,
                &AtomicBool::new(false)
            ),
            vec![
                ("different".into(), Difference::Changed),
                ("nested/left".into(), Difference::Left),
                ("nested/right".into(), Difference::Right)
            ]
        );
    }

    #[test]
    fn content_comparison_finds_changes_that_match_in_size_and_modified_time() {
        use std::{fs::FileTimes, time::UNIX_EPOCH};

        let left = tempfile::tempdir().unwrap();
        let right = tempfile::tempdir().unwrap();
        for (root, bytes) in [(left.path(), b"abc"), (right.path(), b"xyz")] {
            let path = root.join("entry");
            fs::write(&path, bytes).unwrap();
            fs::File::open(&path)
                .unwrap()
                .set_times(FileTimes::new().set_modified(UNIX_EPOCH))
                .unwrap();
        }
        let compare_pair = |contents| {
            compare(
                [left.path().into(), right.path().into()],
                contents,
                &AtomicBool::new(false),
            )
        };
        assert!(compare_pair(false).is_empty());
        assert_eq!(compare_pair(true), [("entry".into(), Difference::Changed)]);
    }

    #[test]
    fn directional_plan_keeps_nested_paths_and_refuses_a_stale_destination() -> std::io::Result<()>
    {
        let left = tempfile::tempdir()?;
        let right = tempfile::tempdir()?;
        for root in [left.path(), right.path()] {
            fs::create_dir(root.join("nested"))?;
        }
        let relative = Path::new("nested/file");
        let source = left.path().join(relative);
        let destination = right.path().join(relative);
        fs::write(&source, b"copy me")?;
        let roots = [left.path(), right.path()].map(|path| Location::Local(path.into()));
        let cancel = gio::Cancellable::new();
        let make_plan = |diff| plan(&roots, relative, diff, 0, &cancel).unwrap();
        let copy = |transfer: Transfer| {
            let progress = JobProgress::default();
            *progress.policy.lock().unwrap() = Some(files::CopyChoice::Replace);
            run_all(transfer.job, vec![transfer.source], &progress)
        };
        assert!(plan(&roots, relative, Difference::Left, 1, &cancel).is_none());
        let absent = make_plan(Difference::Left);
        fs::write(&destination, b"new destination")?;
        assert_eq!(copy(absent).failures.len(), 1);
        assert_eq!(fs::read(&destination)?, b"new destination");

        let changed = make_plan(Difference::Changed);
        fs::write(&destination, b"edited since the comparison")?;
        assert_eq!(copy(changed).failures.len(), 1);
        assert_eq!(fs::read(&destination)?, b"edited since the comparison");

        fs::remove_file(&destination)?;
        assert_eq!(copy(make_plan(Difference::Left)).done, 1);
        assert_eq!(fs::read(&destination)?, b"copy me");
        assert!(!right.path().join("file").exists());
        Ok(())
    }
}
