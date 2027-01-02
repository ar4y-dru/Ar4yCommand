use super::*;
use std::time::Instant;

pub(super) fn transfer_options() -> (gtk::MenuButton, Arc<AtomicUsize>, gtk::CheckButton) {
    let limit = Arc::new(AtomicUsize::new(0));
    let button = gtk::MenuButton::builder()
        .icon_name("preferences-system-symbolic")
        .tooltip_text(crate::tr!("Параметры передачи"))
        .visible(false)
        .build();
    let options = gtk::Box::new(gtk::Orientation::Vertical, 8);
    options.set_margin_top(12);
    options.set_margin_start(12);
    options.set_margin_end(12);
    options.set_margin_bottom(12);
    options.append(&gtk::Label::new(Some(crate::tr!(
        "Лимит, МиБ/с (0 — без ограничения)"
    ))));
    let rate = gtk::SpinButton::with_range(0.0, 10240.0, 1.0);
    let value = limit.clone();
    rate.connect_value_changed(move |rate| {
        value.store(rate.value_as_int() as usize, Ordering::Relaxed)
    });
    options.append(&rate);
    let power =
        gtk::CheckButton::with_label(crate::tr!("Предложить выключение после успешной очереди"));
    power.set_visible(
        std::env::var_os("FLATPAK_ID").is_none() && !Path::new("/.flatpak-info").exists(),
    );
    options.append(&power);
    button.set_popover(Some(&gtk::Popover::builder().child(&options).build()));
    (button, limit, power)
}

impl JobProgress {
    pub(super) fn update_local(&self, name: &std::ffi::OsStr, copied: u64, total: u64) {
        if copied == 0 {
            self.file.lock().unwrap().replace(FileProgress {
                name: files::display(name),
                copied,
                total,
            });
        } else {
            self.update_bytes(copied, None);
        }
    }

    pub(super) fn update_bytes(&self, copied: u64, total: Option<u64>) {
        let delta = {
            let mut guard = self.file.lock().unwrap();
            let Some(file) = guard.as_mut() else {
                return;
            };
            let delta = copied.saturating_sub(file.copied);
            file.copied = copied;
            if let Some(total) = total {
                file.total = total;
            }
            delta
        };
        self.transferred.fetch_add(delta, Ordering::Relaxed);
        // Pace worker callbacks without holding the UI progress lock.
        let mut clock = self.pace.lock().unwrap();
        let now = Instant::now();
        let start = clock.unwrap_or(now);
        loop {
            let rate = self.rate_limit.load(Ordering::Relaxed);
            if rate == 0 || self.interrupted() {
                break;
            }
            let target = Duration::from_secs_f64(delta as f64 / (rate as f64 * 1048576.0));
            let wait = target.saturating_sub(start.elapsed());
            if wait.is_zero() {
                break;
            }
            std::thread::sleep(wait.min(Duration::from_millis(40)));
        }
        *clock = Some(Instant::now());
    }
}

fn progress_text(fraction: f64, remaining: u64, speed: f64, paused: bool) -> String {
    let mut label = crate::trf!("Текущий файл: {:.0}%", fraction * 100.0);
    if paused {
        label.push_str(crate::tr!(" · Пауза"));
    } else if speed > 0.0 {
        label.push_str(&crate::trf!(" · {:.2} МиБ/с", speed / 1048576.0));
        if remaining > 0 {
            let seconds = (remaining as f64 / speed).ceil() as u64;
            label.push_str(&crate::trf!(
                " · осталось {}:{:02}",
                seconds / 60,
                seconds % 60
            ));
        }
    }
    label
}

impl Commander {
    pub(super) fn enqueue_copy(self: &Rc<Self>, job: Job, items: Vec<JobItem>, name: &str) {
        let target = job.copy_destination().expect("copy job");
        self.push_copy(QueuedCopy {
            label: format!("{name} → {target}"),
            job,
            items,
        });
    }

    pub(super) fn push_copy(self: &Rc<Self>, copy: QueuedCopy) {
        self.push_copies(vec![copy], |_| {});
    }

    pub(super) fn push_copies(
        self: &Rc<Self>,
        copies: Vec<QueuedCopy>,
        completed: impl FnOnce(Result<(), Vec<QueuedCopy>>) + 'static,
    ) {
        let state = self.clone();
        self.queue_task(async move {
            let result = state.append_copies(copies).await;
            let accepted = result.is_ok();
            completed(result);
            if accepted {
                state.start_next_copy().await;
            }
        });
    }

    pub(super) async fn append_copies(
        self: &Rc<Self>,
        copies: Vec<QueuedCopy>,
    ) -> Result<(), Vec<QueuedCopy>> {
        let start = self.copy_queue.borrow().len();
        // An interrupted active batch may need to return to the waiting list.
        let reserved = usize::from(
            self.queue_store
                .as_ref()
                .is_some_and(copy_queue::Disk::has_active),
        );
        if start + copies.len() + reserved > copy_queue::MAX_PENDING {
            self.show_error(
                crate::tr!("Недостаточно места в очереди"),
                crate::tr!("Выберите меньше объектов, уберите задания из очереди или дождитесь их завершения."),
                true,
            );
            return Err(copies);
        }
        let mut waiting = self.copy_queue.borrow().clone();
        waiting.extend(copies.into_iter().map(Arc::new));
        if let Err(error) = self.persist_queue(&waiting).await {
            let copies = waiting.drain(start..).map(Arc::unwrap_or_clone).collect();
            self.show_error(
                crate::tr!("Не удалось сохранить очередь"),
                &error.to_string(),
                true,
            );
            return Err(copies);
        }
        self.copy_queue.replace(waiting);
        self.update_queue();
        Ok(())
    }

    pub(super) fn set_pause(&self, paused: bool) {
        self.paused.set(paused);
        if let Some(active) = self.active_copy.borrow().as_ref() {
            active.set_paused(paused);
        }
        self.update_pause();
    }

    pub(super) fn update_pause(&self) {
        let paused = self.paused.get();
        self.pause.set_label(if paused {
            crate::tr!("Продолжить")
        } else {
            crate::tr!("Пауза")
        });
        self.pause
            .set_visible(self.copying.get() || paused && self.has_waiting_copy());
    }

    pub(super) fn has_waiting_copy(&self) -> bool {
        !self.copy_queue.borrow().is_empty()
            || self
                .queue_store
                .as_ref()
                .is_some_and(copy_queue::Disk::has_active)
    }

    pub(super) fn update_queue(self: &Rc<Self>) {
        self.update_pause();
        while let Some(row) = self.queue_rows.first_child() {
            self.queue_rows.remove(&row);
        }
        let queue = self.copy_queue.borrow();
        self.queue_button.set_visible(!queue.is_empty());
        if queue.is_empty() {
            self.queue_button.popdown();
            return;
        }
        self.queue_button
            .set_label(&crate::trf!("В очереди: {}", queue.len()));
        let transient = self.transient_queued();
        if transient != 0 {
            let note = gtk::Label::new(Some(&crate::trf!(
                "Только до закрытия окна: {transient}",
                transient = transient
            )));
            note.set_xalign(0.0);
            note.add_css_class("dim-label");
            self.queue_rows.append(&note);
        }
        for (index, copy) in queue.iter().enumerate() {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            let label = gtk::Label::builder()
                .label(&copy.label)
                .xalign(0.0)
                .hexpand(true)
                .ellipsize(pango::EllipsizeMode::Middle)
                .max_width_chars(55)
                .tooltip_text(&copy.label)
                .build();
            row.append(&label);
            let first = gtk::Button::from_icon_name("go-top-symbolic");
            first.set_tooltip_text(Some(crate::tr!("В начало очереди")));
            first.update_property(&[gtk::accessible::Property::Label(crate::tr!(
                "В начало очереди"
            ))]);
            first.set_sensitive(index > 0);
            let weak = Rc::downgrade(self);
            let target = Arc::downgrade(copy);
            first.connect_clicked(move |_| {
                let (Some(state), Some(copy)) = (weak.upgrade(), target.upgrade()) else {
                    return;
                };
                let task = state.clone();
                state.queue_task(async move {
                    let mut waiting = task.copy_queue.borrow().clone();
                    let Some(pos) = waiting.iter().position(|item| Arc::ptr_eq(item, &copy)) else {
                        return;
                    };
                    waiting.remove(pos);
                    waiting.push_front(copy);
                    if let Err(error) = task.persist_queue(&waiting).await {
                        task.show_error(
                            crate::tr!("Не удалось изменить очередь"),
                            &error.to_string(),
                            true,
                        );
                        return;
                    }
                    task.copy_queue.replace(waiting);
                    task.update_queue();
                });
            });
            row.append(&first);
            let remove = gtk::Button::from_icon_name("list-remove-symbolic");
            remove.set_tooltip_text(Some(crate::tr!("Убрать задание из очереди")));
            remove.update_property(&[gtk::accessible::Property::Label(crate::tr!(
                "Убрать задание из очереди"
            ))]);
            let weak = Rc::downgrade(self);
            let copy = Arc::downgrade(copy);
            remove.connect_clicked(move |_| {
                let (Some(state), Some(copy)) = (weak.upgrade(), copy.upgrade()) else {
                    return;
                };
                let task = state.clone();
                state.queue_task(async move {
                    task.remove_copy(&copy).await;
                });
            });
            row.append(&remove);
            self.queue_rows.append(&row);
        }
    }

    pub(super) async fn remove_copy(self: &Rc<Self>, copy: &Arc<QueuedCopy>) {
        let mut waiting = self.copy_queue.borrow().clone();
        let Some(index) = waiting.iter().position(|queued| Arc::ptr_eq(copy, queued)) else {
            return;
        };
        waiting.remove(index);
        if let Err(error) = self.persist_queue(&waiting).await {
            self.show_error(
                crate::tr!("Не удалось убрать задание"),
                &error.to_string(),
                true,
            );
            return;
        }
        self.copy_queue.replace(waiting);
        self.update_queue();
        if !self.has_waiting_copy() && !self.copying.get() {
            self.set_pause(false);
        }
    }

    pub(super) fn show_job_history(self: &Rc<Self>) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let dialog = gtk::Dialog::builder()
            .title(crate::tr!("Журнал операций"))
            .transient_for(&window)
            .modal(true)
            .default_width(720)
            .default_height(420)
            .build();
        let rows = gtk::Box::new(gtk::Orientation::Vertical, 10);
        rows.set_margin_top(12);
        rows.set_margin_bottom(12);
        rows.set_margin_start(12);
        rows.set_margin_end(12);
        if self.copying.get() || self.has_waiting_copy() {
            let status = if self.paused.get() {
                crate::tr!("Пауза")
            } else {
                crate::tr!("Копирование")
            };
            let summary = gtk::Label::builder()
                .label(crate::trf!(
                    "{status} · Ожидают: {}",
                    self.copy_queue.borrow().len(),
                    status = status
                ))
                .xalign(0.0)
                .build();
            rows.append(&summary);
            for job in self.copy_queue.borrow().iter() {
                rows.append(
                    &gtk::Label::builder()
                        .label(&job.label)
                        .xalign(0.0)
                        .wrap(true)
                        .build(),
                );
            }
        }
        self.append_recovery(&rows, &dialog);
        for entry in self.job_history.borrow().iter() {
            let label = gtk::Label::builder()
                .label(&entry.description)
                .wrap(true)
                .selectable(true)
                .xalign(0.0)
                .build();
            rows.append(&label);
            for (index, (error, task)) in entry.retries.iter().enumerate() {
                let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
                let label = gtk::Label::builder()
                    .label(error)
                    .wrap(true)
                    .xalign(0.0)
                    .hexpand(true)
                    .selectable(true)
                    .build();
                let resumes = task.borrow().as_ref().is_some_and(|copy| {
                    matches!(
                        copy.job,
                        Job::NetworkCopy {
                            resume: Some(_),
                            ..
                        }
                    )
                });
                let retry = gtk::Button::with_label(if resumes {
                    crate::tr!("Докачать")
                } else {
                    crate::tr!("Повторить")
                });
                retry.set_valign(gtk::Align::Center);
                retry.set_sensitive(task.borrow().is_some());
                let entry = Rc::clone(entry);
                let state = Rc::downgrade(self);
                let window = dialog.downgrade();
                retry.connect_clicked(move |button| {
                    if let Some(state) = state.upgrade() {
                        let slot = &entry.retries[index].1;
                        let task = slot.take();
                        if let Some(task) = task {
                            button.set_sensitive(false);
                            let (entry, window, button) =
                                (entry.clone(), window.clone(), button.downgrade());
                            state.push_copies(vec![task], move |result| match result {
                                Ok(()) => {
                                    if let Some(window) = window.upgrade() {
                                        window.close();
                                    }
                                }
                                Err(mut tasks) => {
                                    entry.retries[index].1.replace(tasks.pop());
                                    if let Some(button) = button.upgrade() {
                                        button.set_sensitive(true);
                                    }
                                }
                            });
                        }
                    }
                });
                row.append(&label);
                row.append(&retry);
                rows.append(&row);
            }
            rows.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        }
        if rows.first_child().is_none() {
            let empty = gtk::Label::new(Some(crate::tr!("Записей пока нет.")));
            empty.set_xalign(0.0);
            empty.add_css_class("dim-label");
            rows.append(&empty);
        }
        dialog.content_area().append(
            &gtk::ScrolledWindow::builder()
                .vexpand(true)
                .hscrollbar_policy(gtk::PolicyType::Never)
                .child(&rows)
                .build(),
        );
        dialog.add_button(crate::tr!("Закрыть"), gtk::ResponseType::Close);
        dialog.connect_response(|dialog, _| dialog.close());
        dialog.present();
    }

    pub(super) fn schedule_next_copy(self: &Rc<Self>) {
        if !self.busy.get() && !self.paused.get() && self.has_waiting_copy() {
            let state = self.clone();
            self.queue_task(async move {
                state.start_next_copy().await;
            });
        }
    }

    // Only called from a queue transaction, which holds the file operation
    // slot even while awaiting disk writes.
    pub(super) async fn start_next_copy(self: &Rc<Self>) -> bool {
        if self.busy.get() || self.paused.get() {
            return false;
        }
        if let Some(store) = self.queue_store.as_ref().filter(|store| store.has_active()) {
            // Normally startup and the worker resolve this reference. If a
            // checkpoint write failed, retry only from the explicit resume.
            let mut waiting = self.copy_queue.borrow().clone();
            match store
                .update(move |store| {
                    store.restore_active(&mut waiting)?;
                    Ok(waiting)
                })
                .await
            {
                Ok(waiting) => {
                    self.copy_queue.replace(waiting);
                }
                Err(error) => {
                    self.set_pause(true);
                    self.show_error(
                        crate::tr!("Не удалось восстановить очередь"),
                        &error.to_string(),
                        true,
                    );
                    return false;
                }
            }
            self.refresh_recovery().await;
            self.update_queue();
            if self.busy.get() || self.paused.get() {
                return false;
            }
        }
        let mut waiting = self.copy_queue.borrow().clone();
        if let Some(copy) = waiting.pop_front() {
            let active = if let Some(store) = &self.queue_store {
                let (copy, waiting) = (copy.clone(), waiting.clone());
                store
                    .update(move |store| store.begin(&copy, &waiting))
                    .await
            } else {
                Ok(None)
            };
            let active = match active {
                Ok(active) => active,
                Err(error) => {
                    self.set_pause(true);
                    self.update_buttons();
                    self.show_error(
                        crate::tr!("Не удалось сохранить очередь"),
                        &error.to_string(),
                        true,
                    );
                    return false;
                }
            };
            self.copy_queue.replace(waiting);
            self.update_queue();
            let copy = Arc::unwrap_or_clone(copy);
            self.start_job_with_active(copy.job, copy.items, active);
            return true;
        }
        false
    }

    pub(super) fn start_job(self: &Rc<Self>, job: Job, items: Vec<JobItem>) {
        if self.try_start_file_operation() {
            self.run_job(job, items, None);
        }
    }

    pub(super) fn start_job_with_active(
        self: &Rc<Self>,
        job: Job,
        items: Vec<JobItem>,
        active: Option<String>,
    ) {
        debug_assert!(self.queue_transactions.is_running() && !self.busy.get());
        self.busy.set(true);
        self.run_job(job, items, active);
    }

    pub(super) fn run_job(self: &Rc<Self>, job: Job, items: Vec<JobItem>, active: Option<String>) {
        let copying = job.copy_destination().is_some();
        let transferring = copying || matches!(&job, Job::Move { .. });
        let remote_changed = copying || matches!(&job, Job::Remote(_));
        let wfx = match &job {
            Job::Wfx(operation) => Some(operation.client.clone()),
            _ => None,
        };
        let wfx_changed = wfx.is_some();
        self.copying.set(copying);
        self.transfer_menu.set_visible(transferring);
        self.power_after.set_sensitive(copying);
        let count = items.len();
        let files = items
            .iter()
            .take(6)
            .map(|(path, _)| path.label())
            .collect::<Vec<_>>()
            .join("\n");
        let operation = match &job {
            Job::Copy { target, .. } => crate::trf!("Копирование в {}", path_label(target)),
            Job::NetworkCopy { target, .. } => crate::trf!("Копирование в {}", target.label()),
            Job::ArchiveCopy { target, .. } => crate::trf!("Извлечение в {}", path_label(target)),
            Job::Remote(action) => action.description(),
            Job::Wfx(operation) => operation.description(),
            Job::Move { target, .. } => crate::trf!("Перемещение в {}", path_label(target)),
            Job::Trash => crate::tr!("В корзину").into(),
            Job::NewFolder { .. } => crate::tr!("Создание папки").into(),
        };
        self.set_status(&crate::trf!(
            "Выполняю операцию, объектов: {count}…",
            count = count
        ));
        self.update_buttons();
        let durable = active.is_some();
        let progress = Arc::new(JobProgress {
            cancelled: wfx
                .as_ref()
                .map(|client| client.cancelled.clone())
                .unwrap_or_default(),
            rate_limit: self.rate_limit.clone(),
            verify_copy: self
                .preferences
                .settings
                .get(crate::settings::OptionId::VerifyCopy),
            policy: Arc::clone(&self.copy_policy),
            recovery: self.queue_store.as_ref().map(|store| {
                let journal = store.recovery();
                match active {
                    Some(id) => journal.start_with_id(id, operation.clone(), count),
                    None => journal.start(operation.clone(), count),
                }
            }),
            defer_recovery_finish: durable,
            ..JobProgress::default()
        });
        if copying {
            progress.set_paused(self.paused.get());
            *self.active_copy.borrow_mut() = Some(Arc::clone(&progress));
        }
        self.update_pause();
        self.progress.set_fraction(0.0);
        self.progress.set_text(Some(&crate::trf!(
            "Задание: 0 / {count} объектов",
            count = count
        )));
        self.progress.set_visible(true);
        self.current_copy
            .set_text(crate::tr!("Подготовка операции…"));
        self.current_copy.set_visible(transferring);
        self.file_progress.set_fraction(0.0);
        self.file_progress
            .set_text(Some(crate::tr!("Текущий файл: 0%")));
        self.file_progress.set_visible(transferring);
        self.cancel.set_sensitive(true);
        self.cancel.set_visible(true);
        let cancellation = progress.clone();
        let weak = Rc::downgrade(self);
        let cancel_handler = self.cancel.connect_clicked(move |button| {
            cancellation.cancel();
            button.set_sensitive(false);
            if let Some(state) = weak.upgrade() {
                state.set_status(if transferring || wfx_changed {
                    crate::tr!("Останавливаю операцию…")
                } else {
                    crate::tr!("Отмена после завершения текущего объекта…")
                });
            }
        });
        let updates = progress.clone();
        let weak = Rc::downgrade(self);
        let mut sample = (Instant::now(), 0);
        let mut speed = 0.0;
        let timer = glib::timeout_add_local(Duration::from_millis(100), move || {
            let Some(state) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if let Some((conflict, sender)) = updates.conflict.lock().unwrap().take() {
                state.confirm_copy_conflict(conflict, sender);
            }
            let finished = updates.finished.load(Ordering::Relaxed);
            let staged_files = updates.staged_files.load(Ordering::Relaxed);
            state
                .progress
                .set_fraction(finished as f64 / count.max(1) as f64);
            let mut summary = crate::trf!(
                "Задание: {finished} / {count} объектов",
                finished = finished,
                count = count
            );
            if staged_files > 0 {
                summary.push_str(&crate::trf!(
                    " · Файлов в текущем объекте: {staged_files}",
                    staged_files = staged_files
                ));
            }
            state.progress.set_text(Some(&summary));
            if let Some(client) = &wfx {
                let percent = client.percent.load(Ordering::Relaxed);
                state.file_progress.set_visible(percent >= 0);
                if percent >= 0 {
                    state.file_progress.set_fraction(f64::from(percent) / 100.0);
                    state
                        .file_progress
                        .set_text(Some(&format!("WFX · {percent}%")));
                }
            }
            let elapsed = sample.0.elapsed().as_secs_f64();
            if elapsed >= 0.5 {
                let bytes = updates.transferred.load(Ordering::Relaxed);
                speed = bytes.saturating_sub(sample.1) as f64 / elapsed;
                sample = (Instant::now(), bytes);
            }
            let file = updates.file.lock().unwrap();
            if let Some(file) = &*file {
                let fraction = if file.total == 0 {
                    1.0
                } else {
                    (file.copied as f64 / file.total as f64).min(1.0)
                };
                state.current_copy.set_text(&file.name);
                state.file_progress.set_fraction(fraction);
                state.file_progress.set_text(Some(&progress_text(
                    fraction,
                    file.total.saturating_sub(file.copied),
                    speed,
                    state.paused.get(),
                )));
            }
            glib::ControlFlow::Continue
        });
        let weak = Rc::downgrade(self);
        let retry_job = copying.then(|| job.clone());
        glib::spawn_future_local(async move {
            let worker = Arc::clone(&progress);
            let mut result = gio::spawn_blocking(move || run_all(job, items, &worker)).await;
            let Some(state) = weak.upgrade() else {
                return;
            };
            timer.remove();
            state.cancel.set_sensitive(false);
            let task = state.clone();
            state.queue_task(async move {
                let state = task;
                if durable {
                    state
                        .finish_copy_checkpoint(progress, count, &mut result)
                        .await;
                }
                state.refresh_recovery().await;
                state.cancel.disconnect(cancel_handler);
                state.cancel.set_visible(false);
                state.transfer_menu.set_visible(false);
                if !copying
                    || !result.as_ref().is_ok_and(|r| {
                        !r.cancelled
                            && r.failures.is_empty()
                            && r.skipped == 0
                            && r.journal_error.is_none()
                    })
                {
                    state.power_after.set_active(false);
                }
                state.progress.set_visible(false);
                state.current_copy.set_visible(false);
                state.file_progress.set_visible(false);
                state.busy.set(false);
                state.copying.set(false);
                state.active_copy.borrow_mut().take();
                if !state.has_waiting_copy() {
                    state.set_pause(false);
                }
                state.update_buttons();
                match result {
                    Ok(mut report) => {
                        let undo_unavailable = report.undo_unavailable;
                        let undo = std::mem::take(&mut report.undo);
                        if !undo.is_empty() {
                            rename_undo::record(
                                &state,
                                crate::file_commands::HistoryEntry::new(operation.clone(), undo),
                            );
                        }
                        let failed = report.failures.len();
                        let mut text = if report.cancelled {
                            crate::trf!(
                                "Отменено. Завершено: {}. Ошибок: {}. Пропущено: {}.",
                                report.done,
                                failed,
                                report.skipped
                            )
                        } else if failed == 0 && report.skipped == 0 {
                            crate::trf!("Готово. Обработано объектов: {}.", report.done)
                        } else {
                            crate::trf!(
                                "Завершено: {}. Ошибок: {}. Пропущено: {}.",
                                report.done,
                                failed,
                                report.skipped
                            )
                        };
                        if report.journal_error.is_some() {
                            text.push_str(crate::tr!(" Не удалось сохранить журнал операций."));
                        }
                        if undo_unavailable > 0 {
                            text.push_str(&crate::trf!(
                                " Отмена недоступна для выполненных объектов: {undo_unavailable}.",
                                undo_unavailable = undo_unavailable
                            ));
                        }
                        state.set_status(&text);
                        if let Some(window) = state.window.upgrade().filter(|w| !w.is_active()) {
                            if let Some(app) = window.application() {
                                let note = gio::Notification::new(crate::tr!(
                                    "ar4yCommander — файловая операция"
                                ));
                                note.set_body(Some(&text));
                                app.send_notification(Some("operations"), &note);
                            }
                        }
                        {
                            let time = glib::DateTime::now_local()
                                .and_then(|time| time.format("%H:%M:%S"))
                                .unwrap_or_default();
                            let mut errors = report
                                .failures
                                .iter()
                                .take(5)
                                .map(|failure| failure.message.as_str())
                                .collect::<Vec<_>>()
                                .join("\n\n");
                            if let Some(error) = &report.journal_error {
                                if !errors.is_empty() {
                                    errors.push_str("\n\n");
                                }
                                errors.push_str(&crate::trf!(
                                    "Журнал операций: {error}",
                                    error = error
                                ));
                            }
                            let mut description = format!("{time} {operation}\n{text}\n{files}");
                            if (retry_job.is_none() || report.journal_error.is_some())
                                && !errors.is_empty()
                            {
                                description.push('\n');
                                description.push_str(&errors);
                            }
                            if failed > 0 || report.journal_error.is_some() {
                                let mut detail = errors;
                                if failed > 5 {
                                    detail.push_str(crate::tr!("\n\nПоказаны первые пять ошибок."));
                                }
                                state.show_error(&text, &detail, !copying);
                            }
                            let retries = if let Some(job) = retry_job {
                                let target = job.copy_destination().expect("copy job");
                                report
                                    .failures
                                    .into_iter()
                                    .map(
                                        |Failure {
                                             item,
                                             message,
                                             partial,
                                         }| {
                                            let label = format!("{} → {target}", item.0.label());
                                            let mut job = job.clone();
                                            if let Job::NetworkCopy { resume, .. } = &mut job {
                                                *resume = partial.map(|partial| {
                                                    Arc::new(Mutex::new(Some(partial)))
                                                });
                                            }
                                            (
                                                message,
                                                RefCell::new(Some(QueuedCopy {
                                                    items: vec![item],
                                                    job,
                                                    label,
                                                })),
                                            )
                                        },
                                    )
                                    .collect()
                            } else {
                                Vec::new()
                            };
                            let mut history = state.job_history.borrow_mut();
                            history.push_front(Rc::new(JobHistory {
                                description,
                                retries,
                            }));
                            history.truncate(20);
                        }
                    }
                    Err(_) => {
                        state.set_status(crate::tr!(
                            "Фоновая операция прервалась. Проверьте содержимое панелей."
                        ));
                        state.show_error(
                            crate::tr!("Операция прервалась"),
                            crate::tr!("Проверьте исходный каталог и каталог назначения."),
                            !copying,
                        );
                    }
                }
                state.update_queue();
                // A later local queue item has no knowledge of virtual folders.
                if wfx_changed {
                    for (i, pane) in state.panes.iter().enumerate() {
                        if matches!(*pane.location.borrow(), Some(Location::Wfx(_))) {
                            state.refresh_panel(i);
                        }
                    }
                }
                if !state.start_next_copy().await {
                    if !state.has_waiting_copy() && state.power_after.is_active() {
                        state.power_after.set_active(false);
                        let owner = Rc::downgrade(&state);
                        glib::idle_add_local_once(move || {
                            if let Some(state) = owner
                                .upgrade()
                                .filter(|s| !s.file_operations_busy() && !s.has_waiting_copy())
                            {
                                system_actions::offer_poweroff(&state);
                            }
                        });
                    }
                    state.copy_policy.lock().unwrap().take();
                    for (i, pane) in state.panes.iter().enumerate() {
                        if !pane.loading.get() {
                            let location = pane.location.borrow().clone();
                            if location.is_some_and(|location| {
                                location.local_path().is_some()
                                    || (remote_changed && location.is_transfer_remote())
                            }) {
                                state.refresh_panel(i);
                            }
                        }
                    }
                }
            });
        });
    }

    pub(super) fn confirm_copy_conflict(
        &self,
        conflict: files::CopyConflict,
        sender: std::sync::mpsc::SyncSender<files::CopyChoice>,
    ) {
        use files::CopyChoice;
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let dialog = gtk::MessageDialog::builder()
            .transient_for(&window)
            .modal(true)
            .title(crate::tr!("Конфликт копирования"))
            .text(crate::tr!("Объект с таким именем уже существует"))
            .secondary_text(path_label(&conflict.destination))
            .build();
        let all =
            gtk::CheckButton::with_label(crate::tr!("Применить к остальным конфликтам очереди"));
        all.set_visible(conflict.remember);
        all.set_margin_start(16);
        all.set_margin_end(16);
        all.set_margin_bottom(12);
        dialog.content_area().append(&all);
        dialog.add_button(crate::tr!("Отменить задание"), gtk::ResponseType::Cancel);
        dialog.add_button(crate::tr!("Пропустить"), gtk::ResponseType::Reject);
        dialog.add_button(crate::tr!("Сохранить обе копии"), gtk::ResponseType::Accept);
        if conflict.can_replace {
            dialog
                .add_button(crate::tr!("Заменить"), gtk::ResponseType::Other(1))
                .add_css_class("destructive-action");
        }
        dialog.set_default_response(gtk::ResponseType::Reject);
        let policy = Arc::clone(&self.copy_policy);
        dialog.connect_response(move |dialog, response| {
            let choice = match response {
                gtk::ResponseType::Reject => CopyChoice::Skip,
                gtk::ResponseType::Accept => CopyChoice::KeepBoth,
                gtk::ResponseType::Other(1) => CopyChoice::Replace,
                _ => CopyChoice::Cancel,
            };
            if conflict.remember && all.is_active() && !matches!(choice, CopyChoice::Cancel) {
                policy.lock().unwrap().replace(choice);
            }
            let _ = sender.try_send(choice);
            dialog.close();
        });
        dialog.present();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn speed_respects_resume_offsets_and_eta() {
        let job = JobProgress::default();
        job.file.lock().unwrap().replace(FileProgress {
            name: "resume".into(),
            total: 600,
            copied: 400,
        });
        job.update_bytes(500, None);
        job.update_bytes(500, None);
        assert_eq!(job.transferred.load(Ordering::Relaxed), 100);
        assert!(progress_text(0.5, 65, 1.0, false).contains("1:05"));
        assert!(!progress_text(0.5, 65, 1.0, true).contains("1:05"));
    }

    #[test]
    fn limit_can_be_cancelled_mid_chunk() {
        let job = Arc::new(JobProgress::default());
        job.rate_limit.store(1, Ordering::Relaxed);
        job.update_local(std::ffi::OsStr::new("x"), 0, 4194304);
        let worker = job.clone();
        let start = Instant::now();
        let thread = std::thread::spawn(move || worker.update_bytes(4194304, None));
        std::thread::sleep(Duration::from_millis(100));
        assert!(!thread.is_finished());
        job.cancel();
        thread.join().unwrap();
        assert!(start.elapsed() < Duration::from_secs(3));
    }
}
