use std::{collections::BTreeMap, ffi::OsString};

use super::*;

const LIMIT: usize = 1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Difference {
    Left,
    Right,
    Changed,
    Unreadable,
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
        state.set_status("Дождитесь загрузки обеих папок.");
        return;
    }
    let [Some(left), Some(right)] = state.panes.each_ref().map(Panel::local_dir) else {
        state.set_status("Для сравнения откройте локальные папки в обеих панелях.");
        return;
    };
    let Some(window) = state.window.upgrade() else {
        return;
    };
    let dialog = gtk::Dialog::builder()
        .title("Сравнение папок")
        .transient_for(&window)
        .default_width(680)
        .default_height(440)
        .build();
    dialog.add_button("Закрыть", gtk::ResponseType::Close);
    let check = gtk::CheckButton::with_label("Сравнивать содержимое по SHA-256");
    let run = gtk::Button::with_label("Сравнить");
    run.add_css_class("suggested-action");
    let status = gtk::Label::builder().xalign(0.0).wrap(true).build();
    let list = gtk::ListBox::new();
    list.set_selection_mode(gtk::SelectionMode::None);
    let content = dialog.content_area();
    content.set_spacing(8);
    content.set_margin_top(12);
    content.set_margin_start(12);
    content.set_margin_end(12);
    for (side, path) in [("Слева", &left), ("Справа", &right)] {
        content.append(
            &gtk::Label::builder()
                .label(format!("{side} — {}", path_label(path)))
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
    let cancel = Arc::new(AtomicBool::new(false));
    let closing = Arc::clone(&cancel);
    dialog.connect_close_request(move |_| {
        closing.store(true, Ordering::Relaxed);
        glib::Propagation::Proceed
    });
    dialog.connect_response(|dialog, _| dialog.close());
    run.connect_clicked(move |button| {
        button.set_sensitive(false);
        let contents = check.is_active();
        check.set_sensitive(false);
        while let Some(child) = list.first_child() {
            list.remove(&child);
        }
        status.set_text("Сравниваю папки…");
        let roots = [left.clone(), right.clone()];
        let (button, check, status, list) =
            (button.clone(), check.clone(), status.clone(), list.clone());
        let cancelled = Arc::clone(&cancel);
        let worker_cancel = Arc::clone(&cancel);
        glib::spawn_future_local(async move {
            let result =
                gio::spawn_blocking(move || compare(roots, contents, &worker_cancel)).await;
            if cancelled.load(Ordering::Relaxed) {
                return;
            }
            button.set_sensitive(true);
            check.set_sensitive(true);
            let Ok(result) = result else {
                status.set_text("Сравнение прервалось.");
                return;
            };
            status.set_text(&match result.len() {
                0 => "Различий нет.".into(),
                n if n > LIMIT => format!("Показаны первые {LIMIT} различий."),
                n => format!("Различий: {n}"),
            });
            for (relative, difference) in result.into_iter().take(LIMIT) {
                let (caption, class) = match difference {
                    Difference::Left => ("Только слева", "diff-left"),
                    Difference::Right => ("Только справа", "diff-right"),
                    Difference::Changed => ("Отличается", "diff-changed"),
                    Difference::Unreadable => ("Не удалось прочитать", "diff-unreadable"),
                };
                let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
                row.append(
                    &gtk::Label::builder()
                        .label(caption)
                        .xalign(0.0)
                        .width_chars(24)
                        .css_classes(["diff-label", class])
                        .build(),
                );
                row.append(
                    &gtk::Label::builder()
                        .label(if relative.as_os_str().is_empty() {
                            ".".into()
                        } else {
                            path_label(&relative)
                        })
                        .xalign(0.0)
                        .ellipsize(pango::EllipsizeMode::Middle)
                        .selectable(true)
                        .hexpand(true)
                        .build(),
                );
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
}
