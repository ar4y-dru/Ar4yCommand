use super::*;

fn roots(state: &Commander) -> Option<[Location; 2]> {
    if !state.can_navigate() || state.panes.iter().any(|pane| pane.loading.get()) {
        state.set_status(crate::tr!("Дождитесь загрузки обеих папок."));
        return None;
    }
    let [Some(a), Some(b)] = state
        .panes
        .each_ref()
        .map(|pane| pane.location.borrow().clone().filter(eligible))
    else {
        state.set_status(crate::tr!("Откройте две локальные или сетевые папки."));
        return None;
    };
    Some([a, b])
}

fn validate(roots: &[Location; 2]) -> Result<(), String> {
    let overlap = if let [Some(a), Some(b)] = roots.each_ref().map(Location::local_path) {
        let canonical = |p: &Path| p.canonicalize().map_err(|e| e.to_string());
        let (a, b) = (canonical(a)?, canonical(b)?);
        a.starts_with(&b)
            || b.starts_with(&a)
            || files::DirectoryIdentity::from_path(&a).is_ok_and(|id| id.verify(&b).is_ok())
    } else {
        let [Some(a), Some(b)] = roots.each_ref().map(Location::file) else {
            return Err(crate::tr!(
                "Операция доступна только для локальных и сетевых GIO-расположений."
            )
            .into());
        };
        a.equal(&b) || a.has_prefix(&b) || b.has_prefix(&a)
    };
    if overlap {
        return Err(
            crate::tr!("Папки должны быть разными и не находиться одна внутри другой.").into(),
        );
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Both,
    Right,
    Left,
}

struct Row {
    name: PathBuf,
    action: &'static str,
    task: Option<QueuedCopy>,
    replaces: bool,
}

fn prepare(
    roots: &[Location; 2],
    mode: Mode,
    hash: bool,
    exclude: &str,
    stop: &AtomicBool,
    cancel: &gio::Cancellable,
) -> Result<Vec<Row>, String> {
    validate(roots)?;
    let skip = crate::search::mask_pattern(exclude, true)?;
    let diffs = if let [Some(left), Some(right)] = roots.each_ref().map(Location::local_path) {
        compare([left.to_owned(), right.to_owned()], hash, stop)
    } else {
        compare_remote(roots, hash, cancel)
    };
    if diffs.len() > LIMIT {
        return Err(crate::trf!(
            "Более {LIMIT} различий. Выберите меньшую подпапку для полного предпросмотра.",
            LIMIT = LIMIT
        ));
    }
    let mut rows = Vec::new();
    for (name, diff) in diffs {
        if stop.load(Ordering::Relaxed) || cancel.is_cancelled() {
            return Err(crate::tr!("Сравнение отменено.").into());
        }
        let mut row = Row {
            name: name.clone(),
            action: crate::tr!("Пропуск"),
            task: None,
            replaces: false,
        };
        if skip.as_ref().is_some_and(|pattern| {
            name.iter()
                .any(|part| pattern.is_match(&part.to_string_lossy()))
        }) {
            row.action = crate::tr!("Исключено");
        } else if diff == Difference::Unreadable {
            row.action = crate::tr!("Ошибка чтения");
        } else if diff == Difference::Changed && roots.iter().any(Location::is_transfer_remote) {
            row.action = crate::tr!("Конфликт в сети");
        } else {
            let side = match (diff, mode) {
                (Difference::Left, Mode::Left) | (Difference::Right, Mode::Right) => None,
                (Difference::Left, _) | (_, Mode::Right) => Some(0),
                (Difference::Right, _) | (_, Mode::Left) => Some(1),
                (Difference::Changed, Mode::Both) => {
                    row.action = crate::tr!("Конфликт");
                    let [a, b] = roots.each_ref().map(|r| {
                        fs::symlink_metadata(r.local_path()?.join(&name))
                            .ok()?
                            .modified()
                            .ok()
                    });
                    match a.zip(b) {
                        Some((a, b)) if a > b => Some(0),
                        Some((a, b)) if b > a => Some(1),
                        _ => None,
                    }
                }
                _ => None,
            };
            if let Some(from) = side {
                row.action = crate::tr!("Недоступно");
                if let Some(mut item) = plan(roots, &name, diff, from, cancel) {
                    row.replaces = diff == Difference::Changed;
                    if let Job::Copy { intent, .. } = &mut item.job {
                        if let files::CopyIntent::Compared(Some(expected)) = *intent {
                            *intent = files::CopyIntent::Sync(expected);
                        }
                    }
                    row.action = match (from, row.replaces) {
                        (0, true) => crate::tr!("→ Заменить справа"),
                        (0, false) => crate::tr!("→ Добавить справа"),
                        (_, true) => crate::tr!("← Заменить слева"),
                        _ => crate::tr!("← Добавить слева"),
                    };
                    row.task = Some(QueuedCopy {
                        label: format!("{} → {}", item.source.0.label(), item.target),
                        job: item.job,
                        items: vec![item.source],
                    });
                }
            }
        }
        rows.push(row);
    }
    Ok(rows)
}

fn batch(tasks: Vec<QueuedCopy>) -> Vec<QueuedCopy> {
    let mut result: Vec<QueuedCopy> = Vec::new();
    for task in tasks {
        if let Job::Copy {
            target,
            directory,
            intent: files::CopyIntent::Compared(None),
        } = &task.job
        {
            if let Some(last) = result.last_mut() {
                if matches!(&last.job,Job::Copy{target:t,directory:d,intent:files::CopyIntent::Compared(None)} if t==target&&d==directory)
                {
                    last.items.extend(task.items);
                    last.label = crate::trf!(
                        "Синхронизация: {} → {}",
                        last.items.len(),
                        path_label(target)
                    );
                    continue;
                }
            }
        }
        result.push(task);
    }
    result
}

pub(in crate::window) fn synchronize(state: &Rc<Commander>) {
    let (Some(roots), Some(parent)) = (roots(state), state.window.upgrade()) else {
        return;
    };
    let weak = Rc::downgrade(state);
    glib::spawn_future_local(async move {
        let dialog = gtk::Dialog::builder()
            .title(crate::tr!("Синхронизация папок"))
            .transient_for(&parent)
            .modal(true)
            .default_width(760)
            .default_height(510)
            .build();
        dialog.add_button(crate::tr!("Закрыть"), gtk::ResponseType::Close);
        let refresh = dialog.add_button(crate::tr!("Сравнить"), gtk::ResponseType::Apply);
        let apply = dialog.add_button(crate::tr!("Синхронизировать"), gtk::ResponseType::Accept);
        apply.add_css_class("suggested-action");
        let body = dialog.content_area();
        body.set_spacing(8);
        body.set_margin_start(14);
        body.set_margin_end(14);
        body.set_margin_top(12);
        for (caption, folder) in [crate::tr!("Слева"), crate::tr!("Справа")]
            .iter()
            .zip(&roots)
        {
            body.append(
                &gtk::Label::builder()
                    .xalign(0.0)
                    .label(format!("{caption} — {}", folder.label()))
                    .ellipsize(pango::EllipsizeMode::Middle)
                    .tooltip_text(folder.label())
                    .build(),
            );
        }
        let tools = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        let mode = gtk::DropDown::from_strings(&[
            crate::tr!("↔ В обе стороны, новые версии"),
            crate::tr!("→ Слева направо"),
            crate::tr!("← Справа налево"),
        ]);
        let sha = gtk::CheckButton::with_label(crate::tr!("Сравнить по SHA-256"));
        sha.set_active(true);
        tools.append(&mode);
        tools.append(&sha);
        body.append(&tools);
        let exclude = gtk::Entry::builder()
            .placeholder_text(crate::tr!(
                "Исключить строки по имени, например *.tmp; .git"
            ))
            .tooltip_text(crate::tr!(
                "Маски действуют на строки плана. Новая папка копируется целиком."
            ))
            .build();
        body.append(&exclude);
        let status = gtk::Label::builder().xalign(0.0).wrap(true).build();
        body.append(&status);
        let list = gtk::Box::new(gtk::Orientation::Vertical, 4);
        body.append(
            &gtk::ScrolledWindow::builder()
                .vexpand(true)
                .child(&list)
                .build(),
        );
        body.append(
            &gtk::Label::builder()
                .xalign(0.0)
                .wrap(true)
                .label(crate::tr!(
                    "Удаления нет. Новые папки копируются целиком. Конфликты пропускаются."
                ))
                .build(),
        );
        let stop = Arc::new(AtomicBool::new(false));
        let cancel = gio::Cancellable::new();
        let closing = stop.clone();
        let remote = cancel.clone();
        dialog.connect_response(move |d, response| {
            if !matches!(
                response,
                gtk::ResponseType::Apply | gtk::ResponseType::Accept
            ) {
                closing.store(true, Ordering::Relaxed);
                remote.cancel();
                d.close();
            }
        });
        let invalidate = {
            let apply = apply.clone();
            let status = status.clone();
            move || {
                apply.set_sensitive(false);
                status.set_text(crate::tr!("Параметры изменились. Нажмите «Сравнить»."));
            }
        };
        let changed = invalidate.clone();
        mode.connect_selected_notify(move |_| changed());
        let changed = invalidate.clone();
        sha.connect_toggled(move |_| changed());
        exclude.connect_changed(move |_| invalidate());
        dialog.present();
        loop {
            while let Some(row) = list.first_child() {
                list.remove(&row);
            }
            apply.set_sensitive(false);
            refresh.set_sensitive(false);
            tools.set_sensitive(false);
            exclude.set_sensitive(false);
            status.set_text(crate::tr!("Сравнение папок…"));
            let (paths, halt, token) = (roots.clone(), stop.clone(), cancel.clone());
            let direction = match mode.selected() {
                1 => Mode::Right,
                2 => Mode::Left,
                _ => Mode::Both,
            };
            let hash = sha.is_active();
            let filter = exclude.text().to_string();
            let result = gio::spawn_blocking(move || {
                prepare(&paths, direction, hash, &filter, &halt, &token)
            })
            .await;
            if stop.load(Ordering::Relaxed) {
                return;
            }
            refresh.set_sensitive(true);
            tools.set_sensitive(true);
            exclude.set_sensitive(true);
            let mut selected = Vec::new();
            match result {
                Ok(Ok(rows)) => {
                    let total = rows.len();
                    for row in rows {
                        let check = gtk::CheckButton::new();
                        let cells = gtk::Box::new(gtk::Orientation::Horizontal, 10);
                        cells.append(&check);
                        let enabled = row.task.is_some();
                        check.set_sensitive(enabled);
                        check.set_active(enabled);
                        let name = path_label(&row.name);
                        cells.append(
                            &gtk::Label::builder()
                                .label(row.action)
                                .xalign(0.0)
                                .width_chars(21)
                                .build(),
                        );
                        cells.append(
                            &gtk::Label::builder()
                                .label(&name)
                                .tooltip_text(&name)
                                .xalign(0.0)
                                .hexpand(true)
                                .ellipsize(pango::EllipsizeMode::Middle)
                                .build(),
                        );
                        list.append(&cells);
                        if let Some(task) = row.task {
                            selected.push((check, task, row.replaces));
                        }
                    }
                    status.set_text(&crate::trf!(
                        "Различий: {total}. Доступно для копирования: {}. Пропущено: {}.",
                        selected.len(),
                        total - selected.len(),
                        total = total
                    ));
                    apply.set_sensitive(!selected.is_empty());
                }
                Ok(Err(message)) => status.set_text(&message),
                Err(_) => status.set_text(crate::tr!("Сравнение прервалось.")),
            }
            loop {
                match dialog.run_future().await {
                    gtk::ResponseType::Apply => break,
                    gtk::ResponseType::Accept if apply.is_sensitive() => {
                        let Some(state) = weak.upgrade() else {
                            dialog.close();
                            return;
                        };
                        let mut changes = 0;
                        let tasks: Vec<_> = selected
                            .iter()
                            .filter(|(check, _, _)| check.is_active())
                            .map(|(_, task, replace)| {
                                changes += usize::from(*replace);
                                task.clone()
                            })
                            .collect();
                        if tasks.is_empty() {
                            status.set_text(crate::tr!("Отметьте хотя бы одну строку."));
                            continue;
                        }
                        let count = tasks.len();
                        let tasks = batch(tasks);
                        if tasks.len() + state.copy_queue.borrow().len() > copy_queue::MAX_PENDING {
                            status.set_text(crate::tr!("Слишком много заданий. Снимите часть отметок или освободите очередь."));
                            continue;
                        }
                        let confirm = gtk::MessageDialog::builder()
                            .title(crate::tr!("Подтверждение синхронизации"))
                            .transient_for(&dialog)
                            .modal(true)
                            .text(crate::tr!("Применить отмеченные изменения?"))
                            .secondary_text(crate::trf!(
                                "Объектов: {count}. Из них с заменой: {changes}. Удаления нет.",
                                count = count,
                                changes = changes
                            ))
                            .build();
                        confirm.add_button(crate::tr!("Отмена"), gtk::ResponseType::Cancel);
                        confirm.add_button(crate::tr!("В очередь"), gtk::ResponseType::Accept);
                        confirm.set_default_response(gtk::ResponseType::Cancel);
                        let answer = confirm.run_future().await;
                        confirm.close();
                        if answer != gtk::ResponseType::Accept {
                            continue;
                        }
                        dialog.close();
                        state.push_copies(tasks, |_| {});
                        return;
                    }
                    _ => {
                        dialog.close();
                        return;
                    }
                }
            }
        }
    });
}

fn snapshot(roots: [Location; 2], name: &str) -> Result<QueuedCopy, String> {
    validate(&roots)?;
    let [source, target] = roots;
    let parent = source.parent().ok_or(crate::tr!(
        "Для копии выберите отдельную папку, не корень диска."
    ))?;
    let source_file = source.file().ok_or(crate::tr!(
        "Операция доступна только для локальных и сетевых GIO-расположений."
    ))?;
    let basename = source_file
        .basename()
        .ok_or(crate::tr!("У папки нет имени."))?;
    if source_file.query_file_type(NO_LINKS, gio::Cancellable::NONE) != gio::FileType::Directory {
        return Err(crate::tr!("Источник должен быть папкой.").into());
    }
    let folder = child(&target, Path::new(name)).ok_or(crate::tr!("Недопустимый путь."))?;
    folder
        .file()
        .ok_or(crate::tr!(
            "Операция доступна только для локальных и сетевых GIO-расположений."
        ))?
        .make_directory(gio::Cancellable::NONE)
        .map_err(|e| e.to_string())?;
    let item = plan(
        &[parent, folder.clone()],
        &basename,
        Difference::Left,
        0,
        &gio::Cancellable::new(),
    )
    .filter(|item| {
        item.source
            .0
            .file()
            .zip(source.file())
            .is_some_and(|(a, b)| a.equal(&b))
    })
    .ok_or(crate::tr!(
        "Не удалось подготовить копию. Проверьте доступ к обеим папкам."
    ))?;
    Ok(QueuedCopy {
        label: crate::trf!("Резервная копия {} → {}", source.label(), folder.label()),
        job: item.job,
        items: vec![item.source],
    })
}

pub(in crate::window) fn backup(state: &Rc<Commander>) {
    let Some(mut roots) = roots(state) else {
        return;
    };
    roots.swap(0, state.active.get());
    let Ok(time) = glib::DateTime::now_local().and_then(|d| d.format("%Y-%m-%d_%H-%M-%S")) else {
        return;
    };
    let name = format!("Backup-{time}-{}", &glib::uuid_string_random()[..8]);
    let detail = crate::trf!(
        "Источник: {}\nНазначение: {}/{}\nКопируется вся активная папка. Предыдущие копии сохранятся.",
        roots[0].label(),
        roots[1].label(),
        name
    );
    let weak = Rc::downgrade(state);
    state.confirm(
        crate::tr!("Создать резервную копию папки?"),
        &detail,
        crate::tr!("Создать"),
        false,
        true,
        move || {
            let Some(state) = weak.upgrade() else {
                return;
            };
            let (paths, folder) = (roots.clone(), name.clone());
            let task = state.clone();
            state.queue_task(async move {
                if task.copy_queue.borrow().len() >= copy_queue::MAX_PENDING {
                    task.set_status(crate::tr!("Очередь заполнена."));
                    return;
                }
                match gio::spawn_blocking(move || snapshot(paths, &folder)).await {
                    Ok(Ok(copy)) => {
                        if task.append_copies(vec![copy]).await.is_ok() {
                            task.start_next_copy().await;
                        }
                    }
                    Ok(Err(error)) => task.show_error(
                        crate::tr!("Не удалось создать резервную копию"),
                        &error,
                        true,
                    ),
                    Err(_) => {
                        task.set_status(crate::tr!("Не удалось подготовить резервную копию."))
                    }
                }
            });
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_and_snapshot() {
        let tmp = tempfile::tempdir().unwrap();
        let [a, b] = ["left", "right"].map(|n| tmp.path().join(n));
        for dir in [&a, &b] {
            fs::create_dir(dir).unwrap();
        }
        let roots = [a.clone(), b.clone()].map(Location::Local);
        let scan = |mode| {
            prepare(
                &roots,
                mode,
                true,
                "*.tmp",
                &AtomicBool::new(false),
                &gio::Cancellable::new(),
            )
            .unwrap()
            .into_iter()
            .filter_map(|r| r.task)
            .collect::<Vec<_>>()
        };
        let execute = |t: QueuedCopy| {
            run_all(t.job, t.items, &JobProgress::default())
                .failures
                .len()
        };
        for (dir, name) in [(&a, "a"), (&a, "b"), (&b, "c"), (&b, "d.tmp")] {
            fs::write(dir.join(name), name).unwrap();
        }
        assert_eq!(batch(scan(Mode::Right)).len(), 1);
        assert_eq!(scan(Mode::Left).len(), 1);
        for task in batch(scan(Mode::Both)) {
            assert_eq!(execute(task), 0);
        }
        assert!(a.join("c").exists() && b.join("b").exists() && !a.join("d.tmp").exists());
        let set = |dir: &Path, value: &str, secs| {
            let path = dir.join("a");
            fs::write(&path, value).unwrap();
            fs::File::open(path)
                .unwrap()
                .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs))
                .unwrap();
        };
        set(&a, "one", 100);
        set(&b, "two", 100);
        assert!(scan(Mode::Both).is_empty());
        set(&a, "one", 200);
        let stale = scan(Mode::Both).pop().unwrap();
        set(&b, "changed", 150);
        assert_eq!(execute(stale), 1);
        assert_eq!(fs::read(b.join("a")).unwrap(), b"changed");
        assert_eq!(execute(scan(Mode::Both).pop().unwrap()), 0);
        assert_eq!(fs::read(b.join("a")).unwrap(), b"one");
        assert_eq!(execute(snapshot(roots.clone(), "Backup").unwrap()), 0);
        assert!(snapshot(roots.clone(), "Backup").is_err());
        set(&a, "new", 300);
        assert_eq!(execute(snapshot(roots, "Backup2").unwrap()), 0);
        assert_eq!(fs::read(b.join("Backup/left/a")).unwrap(), b"one");
        assert_eq!(fs::read(b.join("Backup2/left/a")).unwrap(), b"new");
        assert!(
            validate(&[
                Location::Local(b.clone()),
                Location::Local(b.join("Backup"))
            ])
            .is_err()
        );
    }
}
