//! One serial worker per plugin, shared by the two panes. The private socket
//! is also used for synchronous SDK prompts. Neither answers nor plugin logs
//! go through argv, stdout, temporary files or the file operation history.
use std::{
    collections::HashMap,
    io::{self, Read, Write},
    net::Shutdown,
    os::{
        fd::{AsFd, OwnedFd},
        unix::net::UnixStream,
    },
    path::Path,
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex, OnceLock, TryLockError,
        atomic::{AtomicBool, AtomicI32, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize, de::DeserializeOwned};

use super::{Listing, Operation, Reply, Request, WORKER, native};
use crate::{
    files::FileIdentity,
    locations::WfxLocation,
    plugins::{self, PluginType},
};

const POLL: Duration = Duration::from_millis(100);
const MAX_FRAME: usize = 128 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
pub struct Prompt {
    pub kind: i32,
    pub title: String,
    pub text: String,
    pub initial: String,
    pub limit: usize,
    pub wide: bool,
}

#[derive(Serialize, Deserialize)]
enum Event {
    Response(Result<Reply, String>),
    Prompt(Prompt),
    Progress(i32),
}

fn invalid() -> String {
    crate::tr!("WFX-плагин вернул некорректный ответ.").into()
}

fn write_frame<T: Serialize>(stream: &mut UnixStream, value: &T) -> Result<(), String> {
    let bytes = serde_json::to_vec(value).map_err(|_| invalid())?;
    if bytes.len() > MAX_FRAME {
        return Err(invalid());
    }
    stream
        .write_all(&(bytes.len() as u32).to_le_bytes())
        .and_then(|()| stream.write_all(&bytes))
        .map_err(|e| e.to_string())
}

fn read_frame<T: DeserializeOwned>(
    stream: &mut UnixStream,
    check: impl Fn() -> Result<(), String>,
) -> Result<T, String> {
    let mut read = |mut buffer: &mut [u8]| -> Result<(), String> {
        while !buffer.is_empty() {
            check()?;
            match stream.read(buffer) {
                Ok(0) => return Err(invalid()),
                Ok(n) => buffer = &mut buffer[n..],
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::TimedOut
                            | io::ErrorKind::WouldBlock
                            | io::ErrorKind::Interrupted
                    ) =>
                {
                    continue;
                }
                Err(error) => return Err(error.to_string()),
            }
        }
        Ok(())
    };
    let mut length = [0; 4];
    read(&mut length)?;
    let length = u32::from_le_bytes(length) as usize;
    if length > MAX_FRAME {
        return Err(invalid());
    }
    let mut bytes = vec![0; length];
    read(&mut bytes)?;
    serde_json::from_slice(&bytes).map_err(|_| invalid())
}

static CHANNEL: OnceLock<Mutex<UnixStream>> = OnceLock::new();

pub(super) fn ask(
    kind: i32,
    title: String,
    text: String,
    initial: String,
    limit: usize,
    wide: bool,
) -> Option<String> {
    if !(0..=10).contains(&kind) {
        return None;
    }
    let mut stream = CHANNEL.get()?.lock().ok()?;
    write_frame(
        &mut stream,
        &Event::Prompt(Prompt {
            kind,
            title,
            text,
            initial,
            limit,
            wide,
        }),
    )
    .ok()?;
    read_frame(&mut stream, || Ok(())).ok()?
}

pub(super) fn progress(percent: i32) -> bool {
    CHANNEL.get().is_none_or(|channel| {
        channel
            .lock()
            .is_ok_and(|mut stream| write_frame(&mut stream, &Event::Progress(percent)).is_ok())
    })
}

pub(super) fn serve(plugin: &Path, ini: &Path) {
    if let Ok(language) = std::env::var("AR4Y_PLUGIN_LANGUAGE") {
        crate::i18n::set_language_code(&language);
    }
    let Ok(socket) = io::stdin().as_fd().try_clone_to_owned() else {
        return;
    };
    let stream = CHANNEL.get_or_init(|| Mutex::new(UnixStream::from(socket)));
    let module = native::Module::open(plugin, ini);
    loop {
        let request = {
            let Ok(mut connection) = stream.lock() else {
                break;
            };
            let Ok(request) = read_frame::<Request>(&mut connection, || Ok(())) else {
                break;
            };
            request
        };
        let reply = match &module {
            Ok(module) => module.run(request),
            Err(error) => Err(error.clone()),
        };
        let Ok(mut connection) = stream.lock() else {
            break;
        };
        if write_frame(&mut connection, &Event::Response(reply)).is_err() || module.is_err() {
            break;
        }
    }
}

struct Connection {
    child: Child,
    stream: UnixStream,
    identity: FileIdentity,
}

impl Drop for Connection {
    fn drop(&mut self) {
        let _ = self.stream.shutdown(Shutdown::Both);
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Connection {
    fn new(location: &WfxLocation, identity: FileIdentity) -> Result<Self, String> {
        let create = |error: io::Error| {
            crate::trf!("Не удалось запустить WFX-плагин: {error}", error = error)
        };
        let ini = plugins::plugin_ini(PluginType::Wfx, &location.id)?;
        let (stream, worker) = UnixStream::pair().map_err(create)?;
        stream.set_read_timeout(Some(POLL)).map_err(create)?;
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .map_err(create)?;
        let child = Command::new(std::env::current_exe().map_err(create)?)
            .args([WORKER, "serve"])
            .arg(&location.plugin)
            .arg(ini)
            .env("AR4Y_PLUGIN_LANGUAGE", crate::i18n::current_language_code())
            .stdin(Stdio::from(OwnedFd::from(worker)))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(create)?;
        Ok(Self {
            stream,
            child,
            identity,
        })
    }

    fn request(
        &mut self,
        client: &Client,
        location: &WfxLocation,
        operation: Operation,
    ) -> Result<Result<Reply, String>, String> {
        let timeout = match operation {
            Operation::Put { .. } | Operation::Get { .. } => Duration::from_secs(300),
            _ => Duration::from_secs(30),
        };
        write_frame(
            &mut self.stream,
            &Request {
                path: location.path.clone(),
                operation,
            },
        )?;
        let mut last = Instant::now();
        let mut prompts = 0;
        loop {
            let event: Event = read_frame(&mut self.stream, || {
                client.check()?;
                if last.elapsed() > timeout {
                    return Err(crate::tr!("WFX-плагин не ответил вовремя.").into());
                }
                Ok(())
            })?;
            match event {
                Event::Response(reply) => return Ok(reply),
                Event::Progress(percent) => {
                    if (0..=100).contains(&percent)
                        && client.percent.swap(percent, Ordering::Relaxed) != percent
                    {
                        last = Instant::now();
                    }
                }
                Event::Prompt(prompt) => {
                    prompts += 1;
                    if prompts > 32 || prompt.limit > 32_768 || !(0..=10).contains(&prompt.kind) {
                        return Err(invalid());
                    }
                    let answer = (client.prompt)(&location.id, prompt, client.cancelled.clone());
                    client.check()?;
                    write_frame(&mut self.stream, &answer)?;
                    last = Instant::now();
                }
            }
        }
    }
}

type Slot = Arc<Mutex<Option<Connection>>>;

#[derive(Clone, Default)]
pub struct Pool(Arc<Mutex<HashMap<String, Slot>>>);

#[derive(Clone)]
pub struct Client {
    pool: Pool,
    pub cancelled: Arc<AtomicBool>,
    pub percent: Arc<AtomicI32>,
    prompt: Arc<PromptHandler>,
}

type PromptHandler = dyn Fn(&str, Prompt, Arc<AtomicBool>) -> Option<String> + Send + Sync;

impl Pool {
    pub fn client(
        &self,
        prompt: impl Fn(&str, Prompt, Arc<AtomicBool>) -> Option<String> + Send + Sync + 'static,
    ) -> Client {
        Client {
            pool: self.clone(),
            prompt: Arc::new(prompt),
            cancelled: Default::default(),
            percent: Arc::new(AtomicI32::new(-1)),
        }
    }

    pub fn forget(&self, plugin: &str) {
        if let Ok(mut workers) = self.0.lock() {
            workers.remove(plugin);
        }
    }
}

impl Client {
    pub(super) fn check(&self) -> Result<(), String> {
        if self.cancelled.load(Ordering::Relaxed) {
            Err(crate::tr!("Операция прервана.").into())
        } else {
            Ok(())
        }
    }

    pub(super) fn call(
        &self,
        location: &WfxLocation,
        operation: Operation,
    ) -> Result<Reply, String> {
        self.check()?;
        let slot = self
            .pool
            .0
            .lock()
            .map_err(|_| invalid())?
            .entry(location.id.clone())
            .or_default()
            .clone();
        let mut connection = loop {
            self.check()?;
            match slot.try_lock() {
                Ok(guard) => break guard,
                Err(TryLockError::WouldBlock) => thread::sleep(Duration::from_millis(30)),
                Err(_) => return Err(invalid()),
            }
        };
        // The registry may have changed while another panel owned the worker.
        let enabled = plugins::enabled_plugins(PluginType::Wfx)?;
        if !enabled
            .iter()
            .any(|(p, path)| p.id == location.id && *path == location.plugin)
        {
            *connection = None;
            return Err(crate::tr!("Плагин отключён или удалён.").into());
        }
        let identity = FileIdentity::from_path(&location.plugin).map_err(|e| e.to_string())?;
        if connection
            .as_mut()
            .is_none_or(|c| c.identity != identity || !matches!(c.child.try_wait(), Ok(None)))
        {
            *connection = Some(Connection::new(location, identity)?);
        }
        let worker = connection.as_mut().expect("connected");
        let result = worker.request(self, location, operation);
        match result {
            Ok(reply) => reply,
            Err(mut error) => {
                if let Ok(Some(status)) = worker.child.try_wait() {
                    error = crate::trf!("Сбой WFX-плагина ({status}).", status = status);
                }
                // Never retry a mutation after a crash: it might already have run.
                *connection = None;
                Err(error)
            }
        }
    }

    pub(super) fn list(&self, location: &WfxLocation) -> Result<Listing, String> {
        let Reply::Listing(listing) = self.call(location, Operation::List)? else {
            return Err(invalid());
        };
        if listing.entries.len() > super::MAX_ENTRIES
            || listing
                .entries
                .iter()
                .any(|item| !super::valid_name(&item.name))
        {
            return Err(invalid());
        }
        Ok(listing)
    }
}
