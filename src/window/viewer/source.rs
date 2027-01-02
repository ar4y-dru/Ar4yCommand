use super::*;
use crate::plugins::{PluginType, enabled_plugins};

const HISTORY: usize = 48;
const MEMBER_LIMIT: u64 = 16 * 1024 * 1024;

#[derive(Clone, Copy)]
enum Navigation {
    Open,
    Follow,
    History(usize),
}

struct Prepared {
    visit: Visit,
    native: Result<preview::Content, preview::Error>,
    html: Option<html::Page>,
    plugins: Result<Vec<(String, String)>, String>,
}

impl Visit {
    fn new(file: preview::Document, label: String) -> Self {
        let root = file
            .temporary
            .is_none()
            .then(|| file.path.parent()?.canonicalize().ok())
            .flatten();
        Self {
            file: Arc::new(file),
            label,
            root,
            anchor: None,
            partial: false,
        }
    }

    fn prepare(self) -> Result<Prepared, String> {
        let file = &self.file;
        let native = preview::read_document(file);
        if let Err(error @ (preview::Error::Changed | preview::Error::Read(_))) = &native {
            return Err(error.to_string());
        }
        let html = match &native {
            Ok(preview::Content::Text { text, .. })
                if file
                    .path
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| {
                        matches!(ext.to_ascii_lowercase().as_str(), "htm" | "html" | "xhtml")
                    }) =>
            {
                Some(html::parse(text))
            }
            _ => None,
        };
        let plugins = if self.partial {
            Ok(Vec::new())
        } else {
            enabled_plugins(PluginType::Wlx).map(|entries| {
                entries
                    .into_iter()
                    .map(|(entry, _)| (entry.id, entry.name))
                    .collect()
            })
        };
        Ok(Prepared {
            visit: self,
            native,
            html,
            plugins,
        })
    }
}

pub(in crate::window) fn open(state: &Rc<Commander>, entry: Entry) {
    match entry.location {
        Location::Local(path) if entry.kind == Kind::File => {
            let Some(identity) = entry.identity else {
                return;
            };
            let title = path_label(&path);
            load(state, title.clone(), Navigation::Open, None, move || {
                Ok(Visit::new(
                    preview::Document {
                        path,
                        identity,
                        temporary: None,
                    },
                    title,
                ))
            });
        }
        Location::Archive(index, path) => open_archive(state, index, path),
        Location::Wfx(_) => open_wfx(state, entry),
        _ => state.set_status(crate::tr!("Поставьте курсор на локальный файл.")),
    }
}

pub(in crate::window) fn open_wfx(state: &Rc<Commander>, entry: Entry) {
    if entry.kind != Kind::File || !entry.location.wfx().is_some_and(|at| at.capabilities.get) {
        return state.set_status(crate::tr!("Плагин WFX не поддерживает эту операцию."));
    }
    let client = wfx_panel::client(&state.wfx, state.window.clone());
    let title = entry.location.label();
    let cancel = wfx_panel::CancelOnDrop(client.cancelled.clone());
    load(
        state,
        title.clone(),
        Navigation::Open,
        Some(cancel),
        move || Ok(Visit::new(client.preview(&entry)?, title)),
    );
}

pub(in crate::window) fn open_archive(
    state: &Rc<Commander>,
    index: Arc<crate::archive::Index>,
    member: PathBuf,
) {
    let title = Location::Archive(index.clone(), member.clone()).label();
    load(state, title.clone(), Navigation::Open, None, move || {
        let read = || -> io::Result<Visit> {
            let name = member
                .file_name()
                .ok_or_else(|| io::Error::other(crate::tr!("Недопустимый путь внутри архива.")))?;
            let data = index.preview(&member, MEMBER_LIMIT)?;
            let dir = tempfile::Builder::new().prefix(".ar4y-view-").tempdir()?;
            let path = dir.path().join(name);
            fs::write(&path, &data)?;
            let identity = files::FileIdentity::from_path(&path)?;
            let mut visit = Visit::new(
                preview::Document {
                    path,
                    identity,
                    temporary: Some(dir),
                },
                title,
            );
            // Never hand an incomplete archive member to ListLoad.
            visit.partial = data.len() as u64 > MEMBER_LIMIT;
            Ok(visit)
        };
        read().map_err(|e| e.to_string())
    });
}

fn load(
    state: &Rc<Commander>,
    label: String,
    navigation: Navigation,
    cancel: Option<wfx_panel::CancelOnDrop>,
    fetch: impl FnOnce() -> Result<Visit, String> + Send + 'static,
) {
    let panel = &state.viewer;
    let ticket = panel.next_ticket();
    panel.cancel.replace(cancel);
    if matches!(navigation, Navigation::Open) {
        panel.reset_document();
        panel.history.borrow_mut().clear();
        panel.index.set(0);
        panel.title.set_text(&label);
        panel.title.set_tooltip_text(Some(&label));
        panel.message.set_text(crate::tr!("Открываю файл…"));
        panel.set_status(crate::tr!("Просмотр"));
        panel.show("message");
        panel.headers.set_visible_child_name("viewer");
        panel.pages.set_visible_child_name("viewer");
        panel.close.grab_focus();
    } else {
        // Leave the current document in place until a link has loaded.
        panel.mode.set_sensitive(false);
        panel.set_status(crate::tr!("Открываю файл…"));
    }
    panel.spinner.start();
    let weak = Rc::downgrade(state);
    glib::spawn_future_local(async move {
        let result = gio::spawn_blocking(move || fetch()?.prepare()).await;
        let Some(state) = weak.upgrade().filter(|s| s.viewer.ticket.get() == ticket) else {
            return;
        };
        let panel = &state.viewer;
        panel.cancel.take();
        panel.spinner.stop();
        match result {
            Ok(Ok(prepared)) => {
                if !matches!(navigation, Navigation::Open) {
                    panel.reset_document();
                    panel.title.set_text(&label);
                    panel.title.set_tooltip_text(Some(&label));
                }
                install(&state, navigation, prepared);
            }
            error => {
                let reason = match error {
                    Ok(Err(message)) => message,
                    _ => crate::tr!("Не удалось прочитать файл.").to_owned(),
                };
                if matches!(navigation, Navigation::Open) {
                    panel.message.set_text(&reason);
                    return;
                }
                if let Navigation::History(index) = navigation {
                    panel.history.borrow_mut().remove(index);
                    if index < panel.index.get() {
                        panel.index.set(panel.index.get() - 1);
                    }
                }
                panel.mode.set_sensitive(true);
                panel.navigation();
                panel.set_status(&reason);
            }
        }
    });
}

fn install(state: &Rc<Commander>, navigation: Navigation, prepared: Prepared) {
    let panel = &state.viewer;
    let Prepared {
        visit,
        native,
        html,
        plugins,
    } = prepared;
    let mut history = panel.history.borrow_mut();
    match navigation {
        Navigation::History(index) => panel.index.set(index),
        _ => {
            history.truncate(panel.index.get() + 1);
            history.push(visit);
            if history.len() > HISTORY {
                history.remove(0);
            }
            panel.index.set(history.len() - 1);
        }
    }
    drop(history);
    panel.navigation();
    panel.updating.set(true);
    panel.mode.remove_all();
    let auto = plugins.as_ref().is_ok_and(|items| !items.is_empty());
    if auto {
        panel.mode.append(Some("auto"), crate::tr!("Автоматически"));
    }
    panel
        .mode
        .append(Some("native"), crate::tr!("Встроенный просмотр"));
    if html.is_some() {
        panel
            .mode
            .append(Some("source"), crate::tr!("Исходный код HTML (Ctrl+U)"));
    }
    if let Ok(entries) = &plugins {
        for (id, name) in entries {
            let title = name.chars().take(26).collect::<String>();
            panel
                .mode
                .append(Some(&format!("wlx:{id}")), &format!("WLX · {title}"));
        }
    }
    // Opening a link inside an HTML document never starts a plugin implicitly.
    let initial = if auto && matches!(navigation, Navigation::Open) {
        "auto"
    } else {
        "native"
    };
    panel.mode.set_active_id(Some(initial));
    panel.mode.set_sensitive(true);
    panel.updating.set(false);
    panel.native.replace(Some(match native {
        Ok(preview::Content::Empty) => Native::Message(crate::tr!("Файл пуст.").into()),
        Ok(preview::Content::Text { text, truncated }) => Native::Text {
            text,
            html,
            truncated,
        },
        Ok(preview::Content::Image { pixels, dimensions }) => Native::Picture {
            texture: preview::texture(pixels),
            dimensions,
        },
        Err(error) => Native::Message(error.to_string()),
    }));
    mode_changed(state, false);
    if let Err(message) = plugins {
        panel.set_status(&message);
    }
}

pub(super) fn history(state: &Rc<Commander>, step: isize) {
    let panel = &state.viewer;
    let Some(index) = panel.index.get().checked_add_signed(step) else {
        return;
    };
    let visit = panel.history.borrow().get(index).cloned();
    if let Some(visit) = visit {
        load(
            state,
            visit.label.clone(),
            Navigation::History(index),
            None,
            move || Ok(visit),
        );
    }
}

fn blocked() -> String {
    crate::tr!("Можно открыть ссылку внутри папки документа или подтверждённый адрес HTTP/HTTPS.")
        .into()
}

pub(super) fn follow(state: &Rc<Commander>, link: &str) {
    let panel = &state.viewer;
    let Some(mut current) = panel.current() else {
        return;
    };
    let link = link.trim();
    if link.chars().any(char::is_control) {
        return panel.set_status(&blocked());
    }
    if let Ok(uri) = glib::Uri::parse(link, glib::UriFlags::ENCODED) {
        if !matches!(uri.scheme().as_str(), "http" | "https")
            || uri.host().is_none()
            || uri.userinfo().is_some()
        {
            return panel.set_status(&blocked());
        }
        let weak = Rc::downgrade(state);
        let address = link.to_owned();
        state.confirm(
            crate::tr!("Открыть ссылку в браузере?"),
            link,
            crate::tr!("Открыть"),
            false,
            false,
            move || {
                if let Some(state) = weak.upgrade() {
                    state.launch_file(gio::File::for_uri(&address), address.clone());
                }
            },
        );
        return;
    }
    let (path, fragment) = link.split_once('#').unwrap_or((link, ""));
    let path = path.split('?').next().unwrap_or("");
    let Some(path) = glib::uri_unescape_string(path, None::<&str>) else {
        return panel.set_status(&blocked());
    };
    let anchor = glib::uri_unescape_string(fragment, None::<&str>).map(|value| value.to_string());
    if path.is_empty() {
        current.anchor = anchor;
        load(
            state,
            current.label.clone(),
            Navigation::Follow,
            None,
            move || Ok(current),
        );
        return;
    }
    let Some(root) = current.root else {
        return panel.set_status(&blocked());
    };
    if path.contains(['\\', ':']) || Path::new(path.as_str()).is_absolute() {
        return panel.set_status(&blocked());
    }
    let Some(parent) = current.file.path.parent() else {
        return;
    };
    let path = parent.join(path.as_str());
    let ticket = panel.ticket.get();
    let weak = Rc::downgrade(state);
    glib::spawn_future_local(async move {
        let result = gio::spawn_blocking(move || -> Result<Visit, String> {
            let path = path.canonicalize().map_err(|e| e.to_string())?;
            if !path.starts_with(&root) {
                return Err(blocked());
            }
            let metadata = fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
            if !metadata.is_file() {
                return Err(blocked());
            }
            let title = path_label(&path);
            let identity = files::FileIdentity::from_metadata(&metadata);
            let file = Arc::new(preview::Document {
                path,
                identity,
                temporary: None,
            });
            Ok(Visit {
                file,
                label: title,
                root: Some(root),
                anchor,
                partial: false,
            })
        })
        .await;
        let Some(state) = weak.upgrade().filter(|s| s.viewer.ticket.get() == ticket) else {
            return;
        };
        match result {
            Ok(Ok(visit)) => load(
                &state,
                visit.label.clone(),
                Navigation::Follow,
                None,
                move || Ok(visit),
            ),
            Ok(Err(message)) => state.viewer.set_status(&message),
            Err(_) => state
                .viewer
                .set_status(crate::tr!("Не удалось прочитать файл.")),
        }
    });
}
