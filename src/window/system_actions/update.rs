use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};

use super::*;

const REPO: &str = "https://github.com/ar4y-dru/Ar4yCommand";
const LATEST: &str = "https://github.com/ar4y-dru/Ar4yCommand/releases/latest";
const INSTALLED: &str = env!("CARGO_PKG_VERSION");
const UPDATE_LOG_LIMIT: u64 = 64 * 1024;
const RESTART_HELPER: &str = "while kill -0 \"$2\" 2>/dev/null; do sleep 0.2; done\nexec \"$1\"";

const INSTALLER: &str = include_str!("../../../install.sh");
#[derive(Clone, Debug, Eq, PartialEq)]
pub(in crate::window) struct InstallDiagnostics {
    pub source: String,
    pub executable: String,
    pub conflict: Option<String>,
    pub path_note: String,
    pub update_guidance: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct InstallInfo {
    source: &'static str,
    executable: PathBuf,
    conflict: Option<PathBuf>,
    path_note: String,
}

fn update_log_path() -> PathBuf {
    glib::user_cache_dir().join("ar4yCommander/update.log")
}

fn backup_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".1");
    PathBuf::from(name)
}

fn sanitize_url(value: &str) -> String {
    let value = value.trim();
    let Some((scheme, rest)) = value.split_once("://") else {
        return value
            .split(['?', '#'])
            .next()
            .unwrap_or_default()
            .to_owned();
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let mut sanitized = String::with_capacity(value.len());
    sanitized.push_str(scheme);
    sanitized.push_str("://");
    sanitized.push_str(host);
    if authority_end < rest.len() {
        let suffix = &rest[authority_end..];
        sanitized.push_str(suffix.split(['?', '#']).next().unwrap_or_default());
    }
    sanitized
}

fn sanitize_log_text(value: &str) -> String {
    value
        .split_whitespace()
        .map(|token| {
            if token.contains("://") {
                return sanitize_url(token);
            }
            if let Some((key, _)) = token.split_once('=') {
                let normalized = key.to_ascii_lowercase();
                if normalized.contains("token")
                    || normalized.contains("password")
                    || normalized.contains("passwd")
                    || normalized.contains("secret")
                    || normalized.contains("auth")
                    || normalized.contains("signature")
                {
                    return format!("{key}=[redacted]");
                }
            }
            token.to_owned()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn append_update_log_at(path: &Path, message: &str, limit: u64) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let time = glib::DateTime::now_local()
        .and_then(|time| time.format("%Y-%m-%d %H:%M:%S"))
        .unwrap_or_default();
    let line = format!("{time} {}\n", sanitize_log_text(message));
    if fs::metadata(path)
        .is_ok_and(|metadata| metadata.len().saturating_add(line.len() as u64) > limit)
    {
        let backup = backup_path(path);
        if fs::symlink_metadata(&backup).is_ok() {
            fs::remove_file(&backup)?;
        }
        fs::rename(path, &backup)?;
    }
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    file.write_all(line.as_bytes())?;
    file.flush()
}

fn log_update_at(path: &Path, message: &str) {
    let _ = append_update_log_at(path, message, UPDATE_LOG_LIMIT);
}

fn log_update(message: &str) {
    log_update_at(&update_log_path(), message);
}

fn restart_command(target: &Path, pid: u32, channel: Channel) -> Command {
    let mut command = Command::new("/bin/sh");
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .args(["-c", RESTART_HELPER, "ar4ycommander-restart"])
        .arg(target)
        .arg(pid.to_string())
        .process_group(0);
    if channel == Channel::AppImage {
        command.env_remove("APPIMAGE").env_remove("APPDIR");
    }
    command
}

fn spawn_restart(target: &Path, channel: Channel) -> io::Result<()> {
    restart_command(target, std::process::id(), channel)
        .spawn()
        .map(|_| ())
}

fn is_flatpak() -> bool {
    Path::new("/.flatpak-info").is_file()
}

fn executable_version(path: &Path) -> Option<String> {
    let output = Command::new(path).arg("--version").output().ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .strip_prefix("ar4yCommander ")
        .map(str::to_owned)
}

fn install_info_for(
    exe: &Path,
    home: &Path,
    path_var: Option<&OsStr>,
    flatpak: bool,
    appimage: Option<&Path>,
    probe: impl Fn(&Path) -> Option<String>,
) -> InstallInfo {
    let exe = if exe.is_absolute() {
        exe.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|dir| dir.join(exe))
            .unwrap_or_else(|_| exe.to_path_buf())
    };
    let exe_display = exe.display().to_string();
    let current_version = probe(&exe);
    let source = if flatpak {
        "Flatpak"
    } else if appimage.is_some() {
        "AppImage"
    } else if exe == Path::new("/usr/bin/ar4ycommander") {
        "системный пакет (/usr/bin)"
    } else if exe == Path::new("/usr/local/bin/ar4ycommander") {
        "пользовательская копия (/usr/local/bin)"
    } else if exe == home.join(".local/bin/ar4ycommander") {
        "пользовательская копия (~/.local/bin)"
    } else if exe == home.join(".local/opt/ar4ycommander/ar4ycommander") {
        "пользовательская копия (~/.local/opt)"
    } else if exe_display.ends_with("/target/release/ar4ycommander")
        || exe_display.ends_with("/target/debug/ar4ycommander")
    {
        "локальная сборка (target)"
    } else {
        "запуск из другого пути"
    };

    let path_candidates: Vec<PathBuf> = path_var
        .into_iter()
        .flat_map(|value| {
            value
                .to_string_lossy()
                .split(':')
                .filter(|entry| !entry.is_empty())
                .map(|entry| PathBuf::from(entry).join("ar4ycommander"))
                .collect::<Vec<_>>()
        })
        .collect();
    let first_path_copy = path_candidates
        .iter()
        .find(|candidate| **candidate == exe || probe(candidate).is_some())
        .cloned();
    let path_shadowed = first_path_copy
        .clone()
        .filter(|candidate| candidate != &exe);
    let mut fixed: Vec<PathBuf> = Vec::new();
    for candidate in [
        PathBuf::from("/usr/bin/ar4ycommander"),
        PathBuf::from("/usr/local/bin/ar4ycommander"),
        home.join(".local/bin/ar4ycommander"),
        home.join(".local/opt/ar4ycommander/ar4ycommander"),
    ] {
        if candidate != exe && probe(&candidate).is_some() && !fixed.contains(&candidate) {
            fixed.push(candidate);
        }
    }
    let path_conflicts: Vec<PathBuf> = path_candidates
        .iter()
        .filter(|candidate| **candidate != exe && probe(candidate).is_some())
        .cloned()
        .collect();
    let conflict = fixed
        .iter()
        .chain(path_conflicts.iter())
        .find(|candidate| {
            let version = probe(candidate);
            version.is_some() && version != current_version
        })
        .cloned()
        .or_else(|| path_conflicts.first().cloned())
        .or_else(|| fixed.first().cloned());
    let path_note = if flatpak {
        "Flatpak изолирует приложение; системные копии не влияют на запуск.".to_owned()
    } else if first_path_copy.as_ref().is_some_and(|first| first == &exe) {
        format!(
            "В PATH первым находится {}; это текущий запущенный файл.",
            exe.display()
        )
    } else if let Some(shadowed) = path_shadowed {
        format!(
            "Команда ar4ycommander в PATH запускает другую копию: {}.",
            shadowed.display()
        )
    } else if let Some(path_var) = path_var {
        let entries: Vec<_> = path_var
            .to_string_lossy()
            .split(':')
            .map(str::to_owned)
            .collect();
        if entries.iter().any(|entry| entry.is_empty() || entry == ".") {
            "В PATH есть относительный элемент (.). Проверьте, какая копия запускается.".to_owned()
        } else {
            "PATH не содержит отдельной копии ar4ycommander.".to_owned()
        }
    } else {
        "PATH не задан.".to_owned()
    };

    InstallInfo {
        source,
        executable: exe,
        conflict,
        path_note,
    }
}

pub(in crate::window) fn installation_diagnostics() -> InstallDiagnostics {
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("ar4ycommander"));
    let home = glib::home_dir();
    let path_var = std::env::var_os("PATH");
    let appimage = appimage_path();
    let info = install_info_for(
        &exe,
        &home,
        path_var.as_deref(),
        is_flatpak(),
        appimage.as_deref(),
        executable_version,
    );
    let channel = if is_flatpak() {
        Channel::Flatpak
    } else if info.source == "AppImage" {
        Channel::AppImage
    } else if info.executable == Path::new("/usr/bin/ar4ycommander") {
        channel_for_system(&info.executable)
    } else if info.executable == home.join(".local/bin/ar4ycommander") {
        Channel::User
    } else {
        Channel::Source
    };
    let update_guidance = match channel {
        Channel::Deb
        | Channel::Rpm
        | Channel::Suse
        | Channel::Arch
        | Channel::User
        | Channel::AppImage
        | Channel::Flatpak => channel.method().to_owned(),
        Channel::Source => format!(
            "Автоматическое обновление недоступно для пути {}. Откройте страницу релизов GitHub или установите пакет DEB/RPM/pacman/Flatpak.",
            info.executable.display()
        ),
    };
    InstallDiagnostics {
        source: info.source.to_owned(),
        executable: info.executable.display().to_string(),
        conflict: info.conflict.map(|path| {
            let version = executable_version(&path)
                .map(|version| format!(" · версия {version}"))
                .unwrap_or_default();
            format!("{}{}", path.display(), version)
        }),
        path_note: info.path_note,
        update_guidance,
    }
}

fn channel_for_system(exe: &Path) -> Channel {
    if exe != Path::new("/usr/bin/ar4ycommander") {
        return Channel::Source;
    }
    Channel::installed("v999.0.0")
}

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

    fn log_name(self) -> &'static str {
        match self {
            Self::Deb => "deb",
            Self::Rpm => "rpm",
            Self::Suse => "suse",
            Self::Arch => "arch",
            Self::AppImage => "appimage",
            Self::User => "user",
            Self::Flatpak => "flatpak",
            Self::Source => "source",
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
    if release_tag(&url).is_none_or(|valid| version(&valid[1..]) <= version(INSTALLED)) {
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
    Installed { channel: Channel, target: PathBuf },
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
        return Ok(Outcome::Installed {
            channel,
            target: PathBuf::from("/usr/bin/ar4ycommander"),
        });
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
    Ok(Outcome::Installed { channel, target })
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
    log_update(&format!(
        "Проверка обновлений: запуск (установлена версия {INSTALLED})."
    ));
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
                log_update(&format!("Проверка обновлений: ошибка: {error}"));
                if !startup {
                    state.show_error(crate::tr!("Не удалось проверить обновления"), &error, true);
                }
                state.set_status(crate::tr!("Не удалось проверить обновления."));
                return;
            }
        };
        if version(&tag[1..]) <= version(INSTALLED) {
            state.system_actions.checking.set(false);
            log_update(&format!(
                "Проверка обновлений: версия {INSTALLED} актуальна (последний релиз {tag})."
            ));
            if !startup {
                state.set_status(&crate::trf!(
                    "Установлена актуальная версия {INSTALLED}.",
                    INSTALLED = INSTALLED
                ));
            }
            return;
        }
        log_update(&format!("Проверка обновлений: доступна версия {tag}."));
        let target = tag.clone();
        let channel = gio::spawn_blocking(move || Channel::installed(&target))
            .await
            .unwrap_or(Channel::Source);
        log_update(&format!("Выбран канал обновления: {}.", channel.log_name()));
        state.system_actions.checking.set(false);
        let Some(window) = state.window.upgrade() else {
            return;
        };
        state.set_status(&crate::trf!("Доступна версия {tag}.", tag = tag));
        if startup
            && (state.file_operations_busy() || state.has_waiting_copy() || !window.is_active())
        {
            log_update(&format!(
                "Установка {tag} отложена: окно неактивно или выполняются операции."
            ));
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
                log_update(&format!("Обновление {tag} отложено пользователем."));
                return;
            }
        }
        if channel == Channel::Source {
            log_update(&format!("Открытие страницы релиза {tag}."));
            let uri = format!("{REPO}/releases/tag/{tag}");
            if let Err(error) =
                gio::AppInfo::launch_default_for_uri(&uri, gio::AppLaunchContext::NONE)
            {
                log_update(&format!(
                    "Не удалось открыть страницу релиза {tag}: {error}"
                ));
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
            log_update(&format!("Установка {tag} отложена: приложение занято."));
            state.show_error(
                crate::tr!("Обновление отложено"),
                crate::tr!("Завершите файловые операции, очередь и системные команды."),
                true,
            );
            return;
        }
        state.system_actions.updating.set(true);
        log_update(&format!(
            "Начало установки {tag}: канал {}.",
            channel.log_name()
        ));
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
            Ok(Outcome::Installed {
                channel: installed_channel,
                target,
            }) => {
                log_update(&format!(
                    "Установка {tag} завершена: канал {}, цель {}.",
                    installed_channel.log_name(),
                    target.display()
                ));
                let text = crate::trf!("Версия {tag} установлена.", tag = tag);
                state.set_status(&text);
                let prompt = gtk::MessageDialog::builder()
                    .transient_for(&window)
                    .modal(true)
                    .text(&text)
                    .secondary_text(crate::tr!(
                        "Перезапустить приложение сейчас? Новый процесс запустится после закрытия текущего окна."
                    ))
                    .build();
                prompt.add_button(crate::tr!("Позже"), gtk::ResponseType::Cancel);
                prompt.add_button(
                    crate::tr!("Перезапустить сейчас"),
                    gtk::ResponseType::Accept,
                );
                prompt.set_default_response(gtk::ResponseType::Cancel);
                let answer = prompt.run_future().await;
                prompt.close();
                if answer == gtk::ResponseType::Accept {
                    log_update(&format!(
                        "Запланирован перезапуск после установки {tag}: {}.",
                        target.display()
                    ));
                    match spawn_restart(&target, installed_channel) {
                        Ok(()) => {
                            log_update(&format!("Перезапуск запущен: {}.", target.display()));
                            state.system_actions.updating.set(false);
                            state.confirmed_close.set(true);
                            window.close();
                        }
                        Err(error) => {
                            let detail = error.to_string();
                            log_update(&format!(
                                "Ошибка перезапуска после установки {tag}: {detail}"
                            ));
                            state.show_error(
                                crate::tr!("Не удалось перезапустить приложение"),
                                &detail,
                                true,
                            );
                        }
                    }
                }
                return;
            }
            Ok(Outcome::Terminal) => {
                log_update(&format!("Установка {tag} передана в графический терминал."));
                crate::tr!(
                    "Следуйте инструкциям в терминале. После успешной установки перезапустите приложение."
                )
                .to_owned()
            }
            Ok(Outcome::Bundle(path)) => {
                log_update(&format!(
                    "Пакет Flatpak {tag} сохранён: {}.",
                    path.display()
                ));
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
                let detail = error.to_string();
                log_update(&format!("Ошибка установки {tag}: {detail}"));
                state.set_status(crate::tr!("Обновление не завершено."));
                state.show_error(crate::tr!("Не удалось обновить приложение"), &detail, true);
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
    fn update_log_redacts_urls_and_secrets() {
        assert_eq!(
            sanitize_url("https://user:secret@example.com:8443/path?token=abc#frag"),
            "https://example.com:8443/path"
        );
        assert_eq!(
            sanitize_log_text(
                "GET https://user:secret@example.com/release?token=abc#frag token=xyz password=pw"
            ),
            "GET https://example.com/release token=[redacted] password=[redacted]"
        );
    }

    #[test]
    fn update_log_rotates_at_limit() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("update.log");
        append_update_log_at(
            &path,
            "first https://user:secret@example.com/release?token=abc",
            1,
        )?;
        append_update_log_at(&path, "second token=xyz", 1)?;
        let current = fs::read_to_string(&path)?;
        let backup = fs::read_to_string(backup_path(&path))?;
        assert!(current.ends_with(" second token=[redacted]\n"));
        assert!(backup.contains("first https://example.com/release\n"));
        assert!(!current.contains("xyz"));
        assert!(!backup.contains("abc"));
        Ok(())
    }

    #[test]
    fn update_log_errors_are_ignored() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let invalid = temp.path().join("update.log");
        fs::create_dir(&invalid)?;
        log_update_at(&invalid, "message");
        assert!(invalid.is_dir());
        Ok(())
    }

    #[test]
    fn restart_command_passes_path_as_argument_not_shell_code() {
        let target = Path::new("/tmp/update dir/ar4y; $(touch /tmp/x)");
        let command = restart_command(target, 4242, Channel::User);
        assert_eq!(command.get_program(), OsStr::new("/bin/sh"));
        let args: Vec<_> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            [
                "-c",
                RESTART_HELPER,
                "ar4ycommander-restart",
                "/tmp/update dir/ar4y; $(touch /tmp/x)",
                "4242",
            ]
        );
        assert_eq!(command.get_envs().count(), 0);

        let appimage = restart_command(Path::new("/opt/ar4y.AppImage"), 7, Channel::AppImage);
        let envs: Vec<_> = appimage.get_envs().collect();
        assert_eq!(envs.len(), 2);
        assert!(
            envs.iter()
                .any(|(key, value)| { *key == OsStr::new("APPIMAGE") && value.is_none() })
        );
        assert!(
            envs.iter()
                .any(|(key, value)| { *key == OsStr::new("APPDIR") && value.is_none() })
        );
    }

    #[test]
    fn installation_diagnostics_detect_path_shadowing_and_sources() {
        let home = Path::new("/home/test");
        let exe = home.join(".local/bin/ar4ycommander");
        let path = OsStr::new("/home/test/.local/bin:/usr/local/bin:/usr/bin");
        let versions = |path: &Path| {
            if path == exe {
                Some(INSTALLED.to_owned())
            } else if path == Path::new("/usr/local/bin/ar4ycommander") {
                Some("0.2.14".to_owned())
            } else {
                None
            }
        };
        let info = install_info_for(&exe, home, Some(path), false, None, versions);
        assert_eq!(info.source, "пользовательская копия (~/.local/bin)");
        assert!(info.path_note.contains("текущий запущенный файл"));
        assert_eq!(
            info.conflict.as_deref(),
            Some(Path::new("/usr/local/bin/ar4ycommander"))
        );

        let system = Path::new("/usr/bin/ar4ycommander");
        let info = install_info_for(
            system,
            home,
            Some(OsStr::new("/home/test/.local/bin:/usr/bin")),
            false,
            None,
            |path| {
                if path == Path::new("/usr/bin/ar4ycommander") {
                    Some(INSTALLED.to_owned())
                } else if path == Path::new("/home/test/.local/bin/ar4ycommander") {
                    Some("0.2.14".to_owned())
                } else {
                    None
                }
            },
        );
        assert_eq!(info.source, "системный пакет (/usr/bin)");
        assert!(info.path_note.contains("другую копию"));

        let appimage = PathBuf::from(format!("/opt/ar4ycommander-{INSTALLED}-x86_64.AppImage"));
        let info = install_info_for(
            &appimage,
            home,
            Some(OsStr::new("/usr/bin")),
            false,
            Some(&appimage),
            |_| None,
        );
        assert_eq!(info.source, "AppImage");
        let flatpak = install_info_for(
            Path::new("/app/bin/ar4ycommander"),
            home,
            None,
            true,
            None,
            |_| None,
        );
        assert_eq!(flatpak.source, "Flatpak");
        assert!(flatpak.path_note.contains("изолирует"));
    }

    #[test]
    fn installation_diagnostics_report_local_build_guidance() {
        let home = Path::new("/home/test");
        let exe = Path::new("/workspace/target/release/ar4ycommander");
        let info = install_info_for(
            exe,
            home,
            Some(OsStr::new("/workspace/target/release:/usr/bin")),
            false,
            None,
            |path| (path == exe).then(|| INSTALLED.to_owned()),
        );
        assert_eq!(info.source, "локальная сборка (target)");
        assert!(info.path_note.contains("текущий запущенный файл"));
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
