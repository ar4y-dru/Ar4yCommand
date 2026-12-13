use super::*;

pub(super) struct Watch {
    path: PathBuf,
    monitor: gio::FileMonitor,
    pending: Option<glib::SourceId>,
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.monitor.cancel();
        if let Some(source) = self.pending.take() {
            source.remove();
        }
    }
}

// A manual read already covers events queued up before it starts. Changes
// reported while it is reading still schedule the next pass.
pub(super) fn cover_pending(state: &Commander, i: usize) {
    if let Some(watch) = state.directory_watches[i].borrow_mut().as_mut() {
        if let Some(source) = watch.pending.take() {
            source.remove();
        }
    }
}

pub(super) fn watch(state: &Rc<Commander>, i: usize) {
    let path = state.panes[i].local_dir();
    let mut active = state.directory_watches[i].borrow_mut();
    if active.as_ref().map(|watch| &watch.path) == path.as_ref() {
        return;
    }
    *active = None;
    let Some(path) = path else { return };
    let file = gio::File::for_path(&path);
    let Ok(monitor) =
        file.monitor_directory(gio::FileMonitorFlags::WATCH_MOVES, gio::Cancellable::NONE)
    else {
        return;
    };
    let weak = Rc::downgrade(state);
    monitor.connect_changed(move |monitor, _, _, _| {
        let Some(state) = weak.upgrade() else { return };
        let mut active = state.directory_watches[i].borrow_mut();
        let Some(watch) = active.as_mut().filter(|watch| &watch.monitor == monitor) else {
            return;
        };
        if watch.pending.is_some() {
            return;
        }
        let weak = Rc::downgrade(&state);
        watch.pending = Some(glib::timeout_add_local(
            Duration::from_millis(240),
            move || {
                let Some(state) = weak.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                if state.busy.get() || state.panes[i].loading.get() {
                    return glib::ControlFlow::Continue;
                }
                let path = state.directory_watches[i]
                    .borrow_mut()
                    .as_mut()
                    .map(|watch| {
                        // Returning Break removes this source; Drop must no longer remove it.
                        watch.pending.take();
                        watch.path.clone()
                    });
                if path.is_some() && path == state.panes[i].local_dir() {
                    state.refresh_panel(i);
                }
                glib::ControlFlow::Break
            },
        ));
    });
    *active = Some(Watch {
        path,
        monitor,
        pending: None,
    });
}
