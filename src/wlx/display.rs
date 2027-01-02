use super::{TIMEOUT, probe, protocol::*};
use crate::{
    files::FileIdentity,
    plugins::{self, PluginType},
    preview::Document,
};
use std::{
    collections::HashMap,
    fs,
    io::{self, Read, Write},
    os::{
        fd::OwnedFd,
        unix::{fs::OpenOptionsExt, net::UnixStream},
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub channels: u32,
    pub pixels: Vec<u8>,
}

pub enum Event {
    Unmatched,
    Frame(String, Frame),
    Window(String),
    Closed,
    Error(Option<String>, String),
}

pub struct Display {
    cancelled: Arc<AtomicBool>,
    // The renderer never queues up frames behind a busy GTK main loop.
    latest: Arc<Mutex<Option<Event>>>,
}

impl Display {
    pub fn start(
        document: Arc<Document>,
        id: Option<String>,
        interactive: bool,
        size: (i32, i32),
    ) -> Result<Self, String> {
        let cancelled = Arc::new(AtomicBool::new(false));
        let latest = Arc::new(Mutex::new(None));
        let stop = cancelled.clone();
        let output = latest.clone();
        thread::Builder::new()
            .name("wlx-display".into())
            .spawn(move || {
                let mut selected = id.clone();
                let notify = |event| {
                    if let Ok(mut value) = output.lock() {
                        *value = Some(event);
                    }
                };
                let mut render = || -> Result<(), String> {
                    let Some((plugin, path)) = choose(&document.path, id.as_deref(), &stop)? else {
                        notify(Event::Unmatched);
                        return Ok(());
                    };
                    selected = Some(plugin.clone());
                    if stop.load(Ordering::Relaxed) {
                        return Ok(());
                    }
                    let mut worker =
                        Worker::start(&document, &plugin, &path, interactive, id.is_some(), size)?;
                    worker.receive(&stop, &plugin, notify)
                };
                if let Err(message) = render() {
                    notify(Event::Error(selected, message));
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Self { cancelled, latest })
    }

    pub fn event(&self) -> Option<Event> {
        self.latest.lock().ok()?.take()
    }
}

impl Drop for Display {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

// Only opt into automatic loading for pure extension alternatives. A complex
// TC condition (e.g. a header byte check or FORCE) must not be weakened.
fn matches(detect: &str, file: &Path) -> bool {
    let Some(extension) = file.extension().and_then(|ext| ext.to_str()) else {
        return false;
    };
    let mut found = false;
    let mut depth = 0_i32;
    for part in detect.split('|') {
        let mut part = part.trim();
        while let Some(rest) = part.strip_prefix('(') {
            depth += 1;
            part = rest.trim_start();
        }
        while let Some(rest) = part.strip_suffix(')') {
            depth -= 1;
            if depth < 0 {
                return false;
            }
            part = rest.trim_end();
        }
        let Some((key, value)) = part.split_once('=') else {
            return false;
        };
        let Some(value) = value
            .trim()
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
        else {
            return false;
        };
        if !key.trim().eq_ignore_ascii_case("EXT") || value.contains('"') {
            return false;
        }
        found |= value.eq_ignore_ascii_case(extension);
    }
    depth == 0 && found
}

fn choose(
    file: &Path,
    id: Option<&str>,
    stop: &AtomicBool,
) -> Result<Option<(String, PathBuf)>, String> {
    type DetectionCache = Mutex<HashMap<PathBuf, (FileIdentity, String)>>;
    static DETECTION: OnceLock<DetectionCache> = OnceLock::new();
    let cache = DETECTION.get_or_init(Default::default);
    for (plugin, path) in plugins::enabled_plugins(PluginType::Wlx)? {
        if stop.load(Ordering::Relaxed) {
            return Ok(None);
        }
        if let Some(id) = id {
            if plugin.id == id {
                return Ok(Some((plugin.id, path)));
            }
            continue;
        }
        let Ok(identity) = FileIdentity::from_path(&path) else {
            continue;
        };
        let cached = cache.lock().ok().and_then(|map| {
            map.get(&path)
                .filter(|(key, _)| *key == identity)
                .map(|(_, rule)| rule.clone())
        });
        let detect = match cached {
            Some(detect) => detect,
            None => {
                let Ok(probe) = probe(&path, &|| stop.load(Ordering::Relaxed)) else {
                    continue;
                };
                if let Ok(mut map) = cache.lock() {
                    map.insert(path.clone(), (identity, probe.detect_string.clone()));
                }
                probe.detect_string
            }
        };
        if matches(&detect, file) {
            return Ok(Some((plugin.id, path)));
        }
    }
    if id.is_some() {
        return Err(crate::tr!("Плагин отключён или удалён.").into());
    }
    Ok(None)
}

fn invalid() -> String {
    crate::tr!("WLX-плагин вернул некорректный ответ.").to_owned()
}

struct Worker {
    child: Child,
    stream: UnixStream,
}

impl Worker {
    fn start(
        document: &Document,
        id: &str,
        plugin: &Path,
        interactive: bool,
        force: bool,
        size: (i32, i32),
    ) -> Result<Self, String> {
        let ini = plugins::plugin_ini(PluginType::Wlx, id)?;
        // A registry change during detection must not start a disabled module.
        if !plugins::enabled_plugins(PluginType::Wlx)?
            .iter()
            .any(|(entry, path)| entry.id == id && path == plugin)
        {
            return Err(crate::tr!("Плагин отключён или удалён.").into());
        }
        let spawn = || -> io::Result<Self> {
            document.identity.verify(&document.path)?;
            let (dev, ino, sec, ns) = document.identity.record();
            let cache = gtk::glib::user_cache_dir().join("ar4yCommander");
            fs::create_dir_all(&cache)?;
            let temporary = tempfile::Builder::new()
                .prefix(".wlx-")
                .tempdir_in(&cache)?;
            let executable = temporary.path().join("wlx-host");
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o700)
                .open(&executable)?
                .write_all(include_bytes!(concat!(env!("OUT_DIR"), "/wlx-host")))?;
            let (stream, child) = UnixStream::pair()?;
            stream.set_read_timeout(Some(Duration::from_millis(100)))?;
            stream.set_write_timeout(Some(Duration::from_millis(100)))?;
            let child = Command::new(&executable)
                .arg(plugin)
                .arg(&document.path)
                .arg(ini)
                .arg(format!("{dev}:{ino}:{sec}:{ns}"))
                .arg(if interactive { "window" } else { "panel" })
                .arg(if force { "force" } else { "auto" })
                .arg(size.0.to_string())
                .arg(size.1.to_string())
                .stdin(Stdio::from(OwnedFd::from(child)))
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()?;
            Ok(Self { child, stream })
        };
        spawn().map_err(|e| crate::trf!("Не удалось запустить WLX-плагин: {error}", error = e))
    }

    fn receive(
        &mut self,
        stop: &AtomicBool,
        id: &str,
        notify: impl Fn(Event),
    ) -> Result<(), String> {
        let mut last = Instant::now();
        loop {
            let mut read = |mut buffer: &mut [u8]| -> Result<(), String> {
                while !buffer.is_empty() {
                    if stop.load(Ordering::Relaxed) {
                        return Err(crate::tr!("Операция прервана.").into());
                    }
                    if last.elapsed() > TIMEOUT {
                        return Err(crate::tr!("WLX-плагин не ответил вовремя.").into());
                    }
                    match self.stream.read(buffer) {
                        Ok(0) => {
                            return Err(match self.child.try_wait() {
                                Ok(Some(status)) => {
                                    crate::trf!("Сбой WLX-плагина ({status}).", status = status)
                                }
                                _ => crate::tr!("Процесс просмотра WLX завершился неожиданно.")
                                    .into(),
                            });
                        }
                        Ok(n) => buffer = &mut buffer[n..],
                        Err(e)
                            if matches!(
                                e.kind(),
                                io::ErrorKind::TimedOut
                                    | io::ErrorKind::WouldBlock
                                    | io::ErrorKind::Interrupted
                            ) => {}
                        Err(error) => return Err(error.to_string()),
                    }
                }
                Ok(())
            };
            let mut number = || {
                let mut bytes = [0; 4];
                read(&mut bytes)?;
                Ok::<_, String>(u32::from_le_bytes(bytes))
            };
            match number()? {
                PULSE => {}
                INTERACTIVE => notify(Event::Window(id.to_string())),
                FRAME => {
                    let (width, height, channels) = (number()?, number()?, number()?);
                    if !valid(width, height, channels) { return Err(invalid()); }
                    let mut pixels = vec![0; (width * height * channels) as usize];
                    read(&mut pixels)?;
                    notify(Event::Frame(id.to_string(), Frame { width, height, channels, pixels }));
                }
                CLOSED => {
                    notify(Event::Closed);
                    return Ok(());
                }
                TOOLKIT_ERROR => return Err(crate::tr!("Для этого модуля WLX нужна совместимая библиотека GTK2 или GTK3 и графический сеанс.").into()),
                LOAD_ERROR => return Err(crate::tr!("Модуль WLX не смог открыть файл.").into()),
                FILE_ERROR => return Err(crate::preview::Error::Changed.to_string()),
                SIZE_ERROR => return Err(crate::tr!("Изображение слишком большое для предпросмотра.").into()),
                _ => return Err(invalid()),
            }
            last = Instant::now();
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        // Give the host time to run ListCloseWindow. A stuck plugin must not
        // block GTK, the next preview or application shutdown.
        let _ = self.stream.write_all(&[STOP]);
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
        for _ in 0..20 {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
