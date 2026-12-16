use std::process::Command;

use super::*;

const REPO: &str = "https://github.com/ar4y-dru/Ar4yCommand";
const LATEST: &str = "https://github.com/ar4y-dru/Ar4yCommand/releases/latest";
const INSTALLED: &str = env!("CARGO_PKG_VERSION");

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Channel {
    Deb,
    Rpm,
    Arch,
    AppImage,
    Flatpak,
    Source,
}

impl Channel {
    fn installed() -> Self {
        if in_flatpak() {
            return Self::Flatpak;
        }
        if std::env::var_os("APPIMAGE").is_some() {
            return Self::AppImage;
        }
        let packaged =
            std::env::current_exe().is_ok_and(|path| path == Path::new("/usr/bin/ar4ycommander"));
        if !packaged {
            return Self::Source;
        }
        let output = Command::new("/bin/sh")
            .args([
                "-c",
                include_str!("../../../install.sh"),
                "install.sh",
                "--print-plan",
                "--native",
                "--version",
                concat!("v", env!("CARGO_PKG_VERSION")),
            ])
            .output();
        match output {
            Ok(out) if out.status.success() => Self::from_plan(&out.stdout),
            _ => Self::Source,
        }
    }

    fn from_plan(output: &[u8]) -> Self {
        match output.split(|b| *b == b' ').next() {
            Some(b"deb") => Self::Deb,
            Some(b"rpm" | b"suse") => Self::Rpm,
            Some(b"arch") => Self::Arch,
            _ => Self::Source,
        }
    }
    fn method(self) -> &'static str {
        match self {
            Self::Deb => "Установка DEB через терминал",
            Self::Rpm => "Установка RPM через терминал",
            Self::Arch => "Установка пакета Arch Linux через терминал",
            Self::AppImage => "Скачать новый AppImage на странице релиза",
            Self::Flatpak => "Пакет Flatpak на странице релиза",
            Self::Source => "Архив исходников на странице релиза",
        }
    }
}

fn version(value: &str) -> Option<(u32, u32, u32)> {
    let mut parts = value.split('.');
    let result = (
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
    );
    parts.next().is_none().then_some(result)
}

fn release_tag(url: &str) -> Option<&str> {
    let tag = url.strip_prefix(REPO)?.strip_prefix("/releases/tag/")?;
    let value = tag.strip_prefix('v')?;
    if value
        .bytes()
        .all(|byte| byte.is_ascii_digit() || byte == b'.')
        && version(value).is_some()
    {
        Some(tag)
    } else {
        None
    }
}

async fn latest() -> Result<String, String> {
    let args = [
        "curl",
        "--disable",
        "--fail",
        "--silent",
        "--show-error",
        "--location",
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
        "--max-time",
        "15",
        "--output",
        "/dev/null",
        "--write-out",
        "%{url_effective}",
        LATEST,
    ];
    let argv: Vec<_> = args.iter().map(OsStr::new).collect();
    let launcher = gio::SubprocessLauncher::new(
        gio::SubprocessFlags::STDOUT_PIPE | gio::SubprocessFlags::STDERR_PIPE,
    );
    let process = launcher.spawn(&argv).map_err(|error| error.to_string())?;
    let (output, error) = process
        .communicate_utf8_future(None)
        .await
        .map_err(|error| error.to_string())?;
    if !process.is_successful() {
        return Err(error
            .as_deref()
            .unwrap_or("Не удалось связаться с GitHub.")
            .trim()
            .to_owned());
    }
    output
        .as_deref()
        .and_then(release_tag)
        .map(str::to_owned)
        .ok_or_else(|| "GitHub не вернул ожидаемый адрес релиза.".into())
}

pub(in crate::window) fn open(state: &Rc<Commander>) {
    let Some(window) = state.window.upgrade() else {
        return;
    };
    let channel = Rc::new(Cell::new(Channel::Source));
    let detected = channel.clone();
    let dialog = gtk::Dialog::builder()
        .transient_for(&window)
        .modal(true)
        .title("Обновление ar4yCommander")
        .default_width(440)
        .default_height(155)
        .build();
    let status = gtk::Label::builder()
        .label(format!("Установлена версия {INSTALLED}. Проверяем GitHub…"))
        .xalign(0.0)
        .wrap(true)
        .margin_top(16)
        .margin_bottom(16)
        .margin_start(16)
        .margin_end(16)
        .build();
    dialog.content_area().append(&status);
    dialog.add_button("Закрыть", gtk::ResponseType::Close);
    let accept = dialog
        .add_button("Открыть релиз", gtk::ResponseType::Accept)
        .downcast::<gtk::Button>()
        .expect("dialog action button");
    accept.set_sensitive(false);
    dialog.set_default_response(gtk::ResponseType::Close);
    let release = Rc::new(RefCell::new(None::<String>));
    let selection = Rc::clone(&release);
    let weak = Rc::downgrade(state);
    dialog.connect_response(move |dialog, response| {
        dialog.close();
        let Some(state) = weak
            .upgrade()
            .filter(|_| response == gtk::ResponseType::Accept)
        else {
            return;
        };
        let tag = selection.borrow();
        if let Some(tag) = tag
            .as_deref()
            .filter(|_| matches!(channel.get(), Channel::Deb | Channel::Rpm | Channel::Arch))
        {
            if let Err(error) = launch_installer(tag) {
                state.show_error("Не удалось запустить обновление", &error.to_string(), true);
            }
        } else {
            let uri = tag.as_ref().map_or_else(
                || LATEST.to_owned(),
                |tag| format!("{REPO}/releases/tag/{tag}"),
            );
            if let Err(error) =
                gio::AppInfo::launch_default_for_uri(&uri, gio::AppLaunchContext::NONE)
            {
                state.show_error("Не удалось открыть релиз", &error.to_string(), true);
            }
        }
    });
    dialog.present();
    let dialog = dialog.downgrade();
    glib::spawn_future_local(async move {
        let channel = detected;
        channel.set(
            gio::spawn_blocking(Channel::installed)
                .await
                .unwrap_or(Channel::Source),
        );
        let result = latest().await;
        if !dialog.upgrade().is_some_and(|dialog| dialog.is_visible()) {
            return;
        }
        match result {
            Ok(tag) => {
                let available = &tag[1..];
                let newer = version(available) > version(INSTALLED);
                let summary = if newer {
                    channel.get().method()
                } else {
                    "Обновление не требуется"
                };
                status.set_text(&format!(
                    "Установленная версия: {INSTALLED}\nВерсия на GitHub: {available}\n{summary}."
                ));
                if newer {
                    release.replace(Some(tag));
                    let label =
                        if matches!(channel.get(), Channel::Deb | Channel::Rpm | Channel::Arch) {
                            "Загрузить и установить"
                        } else {
                            "Открыть релиз"
                        };
                    accept.set_label(label);
                    accept.set_sensitive(true);
                }
            }
            Err(error) => {
                status.set_text(&format!(
                    "Установленная версия: {INSTALLED}\nНе удалось проверить GitHub.\n{error}"
                ));
                accept.set_sensitive(true);
            }
        }
    });
}

fn launch_installer(tag: &str) -> std::io::Result<()> {
    const INSTALLER: &str = include_str!("../../../install.sh");
    const WRAPPER: &str = r#"
        /bin/sh -c "$1" install.sh --native --installed-version "$2" --version "$3"
        result=$?
        printf '\nНажмите Enter, чтобы закрыть терминал.\n'
        read -r unused || :
        exit "$result"
    "#;
    for (terminal, flag) in [
        ("xdg-terminal-exec", "--"),
        ("gnome-terminal", "--"),
        ("konsole", "-e"),
        ("xfce4-terminal", "-x"),
        ("mate-terminal", "-x"),
        ("x-terminal-emulator", "-e"),
        ("xterm", "-e"),
    ] {
        match Command::new(terminal)
            .args([
                flag,
                "/bin/sh",
                "-c",
                WRAPPER,
                "ar4ycommander-update",
                INSTALLER,
                INSTALLED,
                tag,
            ])
            .spawn()
        {
            Ok(mut child) => {
                std::thread::spawn(move || {
                    let _ = child.wait();
                });
                return Ok(());
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::NotFound,
        "Графический терминал не найден.",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_release_tags_from_project() {
        assert_eq!(
            release_tag(&format!("{REPO}/releases/tag/v0.2.10")),
            Some("v0.2.10")
        );
        assert!(version("0.2.10") > version("0.2.9"));
        for value in ["v0.2.4-rc1", "v0.2", "v+1.2.3", "v1.2.3?x=3"] {
            assert!(release_tag(&format!("{REPO}/releases/tag/{value}")).is_none());
        }
        assert!(release_tag("https://example.com/releases/tag/v0.2.4").is_none());
    }

    #[test]
    fn native_channels_follow_installer_availability() {
        for (prefix, expected) in [
            ("deb", Channel::Deb),
            ("rpm", Channel::Rpm),
            ("suse", Channel::Rpm),
            ("arch", Channel::Arch),
            ("other", Channel::Source),
        ] {
            assert_eq!(
                Channel::from_plan(format!("{prefix} asset").as_bytes()),
                expected
            );
        }
    }
}
