use std::process::Command;

use super::*;

const REPO: &str = "https://github.com/ar4y-dru/Ar4yCommand";
const LATEST: &str = "https://github.com/ar4y-dru/Ar4yCommand/releases/latest";
const INSTALLED: &str = env!("CARGO_PKG_VERSION");

const INSTALLER: &str = include_str!("../../../install.sh");
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Channel {
    Deb,
    Rpm,
    Suse,
    Arch,
    AppImage,
    User,
    Flatpak,
    Source,
}

impl Channel {
    fn installed(tag: &str) -> Self {
        if in_flatpak() {
            return Self::Flatpak;
        }
        let Ok(exe) = std::env::current_exe() else {
            return Self::Source;
        };
        if exe == Path::new("/usr/bin/ar4ycommander") {
            return run_script(tag, "--native", None)
                .map(|out| Self::from_plan(&out))
                .unwrap_or(Self::Source);
        }
        if exe == glib::home_dir().join(".local/bin/ar4ycommander") {
            return Self::User;
        }
        if appimage_path().is_some() {
            return Self::AppImage;
        }
        Self::Source
    }

    fn from_plan(output: &[u8]) -> Self {
        match output.split(|b| *b == b' ').next() {
            Some(b"deb") => Self::Deb,
            Some(b"rpm") => Self::Rpm,
            Some(b"suse") => Self::Suse,
            Some(b"arch") => Self::Arch,
            _ => Self::Source,
        }
    }

    fn method(self) -> &'static str {
        match self {
            Self::Deb => crate::tr!("DEB · установка через APT с подтверждением администратора"),
            Self::Rpm => crate::tr!("RPM · установка через DNF с подтверждением администратора"),
            Self::Suse => {
                crate::tr!("RPM · установка через Zypper с подтверждением администратора")
            }
            Self::Arch => {
                crate::tr!("Пакет Arch · установка через pacman с подтверждением администратора")
            }
            Self::User => crate::tr!("Обновить ~/.local/bin/ar4ycommander готовой сборкой Linux"),
            Self::AppImage => crate::tr!("Заменить текущий AppImage на месте"),
            Self::Flatpak => {
                crate::tr!("Скачать пакет в «Загрузки» и открыть системный установщик Flatpak")
            }
            Self::Source => {
                crate::tr!(
                    "Для этой установки автоматическая замена недоступна. Открыть страницу релиза"
                )
            }
        }
    }

    fn manager(self) -> Option<&'static [&'static str]> {
        match self {
            Self::Deb => Some(&["/usr/bin/apt-get", "install", "--no-remove", "-y"]),
            Self::Rpm => Some(&["/usr/bin/dnf", "install", "-y"]),
            Self::Suse => Some(&["/usr/bin/zypper", "--non-interactive", "install"]),
            Self::Arch => Some(&["/usr/bin/pacman", "-U", "--noconfirm"]),
            _ => None,
        }
    }
}

fn appimage_path() -> Option<PathBuf> {
    let path = PathBuf::from(std::env::var_os("APPIMAGE")?);
    let dir = PathBuf::from(std::env::var_os("APPDIR")?);
    let exe = std::env::current_exe().ok()?;
    (path.is_absolute()
        && exe.starts_with(&dir)
        && path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("AppImage"))
        && fs::symlink_metadata(&path).is_ok_and(|m| m.is_file()))
    .then_some(path)
}

fn run_script(tag: &str, method: &str, dir: Option<&Path>) -> io::Result<Vec<u8>> {
    let url = format!("{REPO}/releases/tag/{tag}");
    if !release_tag(&url).is_some_and(|valid| version(&valid[1..]) > version(INSTALLED)) {
        return Err(io::Error::other(crate::tr!(
            "Некорректная версия обновления."
        )));
    }
    let mut cmd = Command::new("/bin/sh");
    cmd.env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin").args([
        "-c",
        INSTALLER,
        "install.sh",
        method,
        "--installed-version",
        INSTALLED,
        "--version",
        tag,
    ]);
    if let Some(dir) = dir {
        cmd.current_dir(dir).arg("--download-only");
    } else {
        cmd.arg("--print-plan");
    }
    let out = cmd.output()?;
    if !out.status.success() {
        return Err(io::Error::other(
            String::from_utf8_lossy(&out.stderr).trim().to_owned(),
        ));
    }
    Ok(out.stdout)
}

enum Outcome {
    Installed,
    Terminal,
    Bundle(PathBuf),
}

fn install(channel: Channel, tag: &str) -> io::Result<Outcome> {
    let method = match channel {
        Channel::AppImage => "--appimage",
        Channel::User => "--binary-archive",
        Channel::Flatpak => "--flatpak",
        Channel::Source => return Err(io::Error::other(crate::tr!("Нет подходящей сборки."))),
        _ => "--native",
    };
    let plan = run_script(tag, method, None)?;
    let name = std::str::from_utf8(&plan)
        .ok()
        .and_then(|line| line.trim().split_once(' '))
        .map(|(_, name)| name)
        .filter(|name| {
            name.starts_with("ar4ycommander") || name.starts_with("com.ar4y.Ar4yCommander-")
        })
        .filter(|name| Path::new(name).file_name() == Some(OsStr::new(name)))
        .ok_or_else(|| io::Error::other(crate::tr!("Не удалось выбрать файл обновления.")))?;
    let stage = tempfile::tempdir()?;
    let file = stage.path().join(name);
    if let Some(manager) = channel.manager() {
        if Channel::from_plan(&plan) != channel {
            return Err(io::Error::other(crate::tr!("Изменился формат пакета.")));
        }
        if !Path::new("/usr/bin/pkexec").is_file() || !Path::new(manager[0]).is_file() {
            launch_installer(tag)?;
            return Ok(Outcome::Terminal);
        }
        run_script(tag, method, Some(stage.path()))?;
        let out = Command::new("/usr/bin/pkexec")
            .arg("--disable-internal-agent")
            .args(manager)
            .arg(&file)
            .output()?;
        if out.status.code() == Some(127) {
            launch_installer(tag)?;
            return Ok(Outcome::Terminal);
        }
        if !out.status.success() {
            let detail = String::from_utf8_lossy(&out.stderr);
            return Err(io::Error::other(if detail.trim().is_empty() {
                crate::tr!("Установка отменена или завершилась ошибкой.").to_owned()
            } else {
                detail.trim().to_owned()
            }));
        }
        let installed = Command::new("/usr/bin/ar4ycommander")
            .arg("--version")
            .output()?;
        if !installed.status.success()
            || String::from_utf8_lossy(&installed.stdout).trim()
                != format!("ar4yCommander {}", &tag[1..])
        {
            return Err(io::Error::other(crate::tr!(
                "Пакетный менеджер завершил работу, но версия не изменилась."
            )));
        }
        return Ok(Outcome::Installed);
    }
    run_script(tag, method, Some(stage.path()))?;
    if channel == Channel::Flatpak {
        let dir = glib::user_special_dir(glib::UserDirectory::Downloads)
            .unwrap_or_else(|| glib::home_dir().join("Downloads"));
        fs::create_dir_all(&dir)?;
        let dest = dir.join(format!("ar4ycommander-{tag}.flatpak"));
        let mut temp = tempfile::NamedTempFile::new_in(&dir)?;
        io::copy(&mut fs::File::open(file)?, &mut temp)?;
        temp.as_file().sync_all()?;
        if let Err(e) = temp.persist_noclobber(&dest) {
            if e.error.kind() != io::ErrorKind::AlreadyExists
                || !fs::symlink_metadata(&dest)?.is_file()
                || crate::search::hash(&dest, &AtomicBool::new(false))?
                    != crate::search::hash(e.file.path(), &AtomicBool::new(false))?
            {
                return Err(io::Error::other(crate::trf!(
                    "Не удалось сохранить пакет. Проверьте файл {}",
                    dest.display()
                )));
            }
        }
        return Ok(Outcome::Bundle(dest));
    }
    let target = if channel == Channel::User {
        glib::home_dir().join(".local/bin/ar4ycommander")
    } else {
        appimage_path()
            .ok_or_else(|| io::Error::other(crate::tr!("Не найден исходный AppImage.")))?
    };
    replace_portable(&target, &file, channel, tag)?;
    Ok(Outcome::Installed)
}

fn replace_portable(target: &Path, file: &Path, channel: Channel, tag: &str) -> io::Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let old = fs::symlink_metadata(target)?;
    if !old.is_file()
        || (channel == Channel::User && {
            let exe = fs::metadata("/proc/self/exe")?;
            (exe.dev(), exe.ino()) != (old.dev(), old.ino())
        })
    {
        return Err(io::Error::other(crate::tr!(
            "Исполняемый файл уже заменён. Перезапустите приложение."
        )));
    }
    let mut temp = tempfile::NamedTempFile::new_in(
        target
            .parent()
            .ok_or_else(|| io::Error::other(crate::tr!("Нет папки установки.")))?,
    )?;
    if channel == Channel::User {
        let status = Command::new("/usr/bin/tar")
            .arg("-xOzf")
            .arg(file)
            .arg("ar4ycommander")
            .stdout(temp.as_file().try_clone()?)
            .status()?;
        if !status.success() {
            return Err(io::Error::other(crate::tr!(
                "Не удалось извлечь программу."
            )));
        }
    } else {
        io::copy(&mut fs::File::open(file)?, &mut temp)?;
    }
    temp.as_file()
        .set_permissions(fs::Permissions::from_mode(old.mode() & 0o755))?;
    temp.as_file().sync_all()?;
    let temp = temp.into_temp_path();
    let mut command = Command::new(&temp);
    command.env_remove("APPIMAGE").env_remove("APPDIR");
    if channel == Channel::AppImage {
        command.arg("--appimage-extract-and-run");
    }
    let result = command.arg("--version").output()?;
    if !result.status.success()
        || String::from_utf8_lossy(&result.stdout).trim() != format!("ar4yCommander {}", &tag[1..])
    {
        return Err(io::Error::other(crate::tr!(
            "Загруженная версия не запускается. Прежняя копия сохранена."
        )));
    }
    let current = fs::symlink_metadata(target)?;
    if (
        current.dev(),
        current.ino(),
        current.ctime(),
        current.ctime_nsec(),
    ) != (old.dev(), old.ino(), old.ctime(), old.ctime_nsec())
    {
        return Err(io::Error::other(crate::tr!(
            "Файл изменился во время обновления."
        )));
    }
    temp.persist(target)?;
    Ok(())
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
        "/usr/bin/curl",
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
            .unwrap_or(crate::tr!("Не удалось связаться с GitHub."))
            .trim()
            .to_owned());
    }
    output
        .as_deref()
        .and_then(release_tag)
        .map(str::to_owned)
        .ok_or_else(|| crate::tr!("GitHub не вернул ожидаемый адрес релиза.").into())
}

pub(in crate::window) fn check_updates(state: &Rc<Commander>) {
    if state
        .preferences
        .settings
        .get(crate::settings::OptionId::CheckUpdates)
    {
        check(state, true);
    }
}

pub(in crate::window) fn open(state: &Rc<Commander>) {
    check(state, false);
}

fn check(state: &Rc<Commander>, startup: bool) {
    if state.system_actions.updating.get() || state.system_actions.checking.replace(true) {
        state.set_status(crate::tr!(
            "Проверка или установка обновления уже выполняется."
        ));
        return;
    }
    if !startup {
        state.set_status(crate::tr!("Проверяем обновления на GitHub…"));
    }
    let weak = Rc::downgrade(state);
    glib::spawn_future_local(async move {
        let result = latest().await;
        let Some(state) = weak.upgrade() else {
            return;
        };
        let tag = match result {
            Ok(tag) => tag,
            Err(error) => {
                state.system_actions.checking.set(false);
                if !startup {
                    state.show_error(crate::tr!("Не удалось проверить обновления"), &error, true);
                }
                state.set_status(crate::tr!("Не удалось проверить обновления."));
                return;
            }
        };
        if version(&tag[1..]) <= version(INSTALLED) {
            state.system_actions.checking.set(false);
            if !startup {
                state.set_status(&crate::trf!(
                    "Установлена актуальная версия {INSTALLED}.",
                    INSTALLED = INSTALLED
                ));
            }
            return;
        }
        let target = tag.clone();
        let channel = gio::spawn_blocking(move || Channel::installed(&target))
            .await
            .unwrap_or(Channel::Source);
        state.system_actions.checking.set(false);
        let Some(window) = state.window.upgrade() else {
            return;
        };
        state.set_status(&crate::trf!("Доступна версия {tag}.", tag = tag));
        if startup
            && (state.file_operations_busy() || state.has_waiting_copy() || !window.is_active())
        {
            return;
        }
        let automatic = startup
            && channel != Channel::Source
            && state
                .preferences
                .settings
                .get(crate::settings::OptionId::AutoInstall);
        if !automatic {
            let prompt = gtk::MessageDialog::builder()
                .transient_for(&window)
                .modal(true)
                .text(crate::trf!("Доступна версия {tag}", tag = tag))
                .secondary_text(crate::trf!(
                    "Установлена версия {INSTALLED}.\n{}.",
                    channel.method(),
                    INSTALLED = INSTALLED
                ))
                .build();
            prompt.add_button(crate::tr!("Позже"), gtk::ResponseType::Cancel);
            prompt.add_button(
                match channel {
                    Channel::Source => crate::tr!("Открыть релиз"),
                    Channel::Flatpak => crate::tr!("Загрузить и открыть"),
                    _ => crate::tr!("Загрузить и установить"),
                },
                gtk::ResponseType::Accept,
            );
            prompt.set_default_response(gtk::ResponseType::Cancel);
            let answer = prompt.run_future().await;
            prompt.close();
            if answer != gtk::ResponseType::Accept {
                return;
            }
        }
        if channel == Channel::Source {
            let uri = format!("{REPO}/releases/tag/{tag}");
            if let Err(error) =
                gio::AppInfo::launch_default_for_uri(&uri, gio::AppLaunchContext::NONE)
            {
                state.show_error(
                    crate::tr!("Не удалось открыть релиз"),
                    &error.to_string(),
                    true,
                );
            }
            return;
        }
        if state.file_operations_busy()
            || state.has_waiting_copy()
            || state.system_actions.keep_window_open()
        {
            state.show_error(
                crate::tr!("Обновление отложено"),
                crate::tr!("Завершите файловые операции, очередь и системные команды."),
                true,
            );
            return;
        }
        state.system_actions.updating.set(true);
        state.set_status(&crate::trf!("Загрузка и проверка {tag}…", tag = tag));
        let detail = crate::tr!(
            "Загрузка и проверка SHA-256. Для системного пакета подтвердите установку в диалоге авторизации."
        );
        let progress = gtk::MessageDialog::builder()
            .transient_for(&window)
            .modal(true)
            .deletable(false)
            .text(crate::trf!("Обновление до {tag}", tag = tag))
            .secondary_text(detail)
            .build();
        let spinner = gtk::Spinner::new();
        spinner.start();
        progress.content_area().append(&spinner);
        progress.present();
        let target = tag.clone();
        let result = gio::spawn_blocking(move || install(channel, &target))
            .await
            .unwrap_or_else(|_| Err(io::Error::other(crate::tr!("Сбой установки."))));
        progress.close();
        state.system_actions.updating.set(false);
        let text = match result {
            Ok(Outcome::Installed) => {
                let restart =
                    crate::tr!("Закройте все окна ar4yCommander и запустите приложение снова.");
                crate::trf!(
                    "Версия {tag} установлена. {restart}",
                    tag = tag,
                    restart = restart
                )
            }
            Ok(Outcome::Terminal) => {
                let info = crate::tr!(
                    "Следуйте инструкциям в терминале. После успешной установки перезапустите приложение."
                );
                info.to_owned()
            }
            Ok(Outcome::Bundle(path)) => {
                let uri = gio::File::for_path(&path).uri();
                if gio::AppInfo::launch_default_for_uri(&uri, gio::AppLaunchContext::NONE).is_err()
                {
                    crate::trf!(
                        "Откройте скачанный пакет в установщике Flatpak: {}",
                        path.display()
                    )
                } else {
                    crate::trf!(
                        "Подтвердите установку Flatpak. Файл сохранён в {}",
                        path.display()
                    )
                }
            }
            Err(error) => {
                state.set_status(crate::tr!("Обновление не завершено."));
                state.show_error(
                    crate::tr!("Не удалось обновить приложение"),
                    &error.to_string(),
                    true,
                );
                return;
            }
        };
        state.set_status(&text);
        let done = gtk::MessageDialog::builder()
            .transient_for(&window)
            .modal(true)
            .text(text)
            .buttons(gtk::ButtonsType::Close)
            .build();
        done.run_future().await;
        done.close();
    });
}

fn launch_installer(tag: &str) -> std::io::Result<()> {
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
        ("kgx", "--"),
        ("kitty", "--"),
        ("alacritty", "-e"),
        ("foot", "-e"),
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
    fn download_plans_require_newer_release_and_preserve_format() {
        assert!(run_script(&format!("v{INSTALLED}"), "--native", None).is_err());
        assert!(run_script("v999.0.0;echo", "--native", None).is_err());
        for (method, prefix) in [
            ("--binary-archive", "binary ar4ycommander-debian12-"),
            ("--flatpak", "flatpak com.ar4y.Ar4yCommander-"),
            ("--appimage", "appimage ar4ycommander-999.0.0-"),
        ] {
            let result = run_script("v999.0.0", method, None).unwrap();
            assert!(result.starts_with(prefix.as_bytes()));
        }
    }

    #[test]
    fn portable_file_is_replaced_only_after_successful_version_check() -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir()?;
        let target = temp.path().join("old.AppImage");
        let download = temp.path().join("update.AppImage");
        fs::write(&target, b"previous")?;
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755))?;
        fs::write(&download, b"#!/bin/sh\necho ar4yCommander 9.0.1\n")?;
        assert!(replace_portable(&target, &download, Channel::AppImage, "v9.0.0").is_err());
        assert_eq!(fs::read(&target)?, b"previous");
        replace_portable(&target, &download, Channel::AppImage, "v9.0.1")?;
        assert_eq!(fs::read(&target)?, fs::read(&download)?);
        Ok(())
    }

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
            ("suse", Channel::Suse),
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
