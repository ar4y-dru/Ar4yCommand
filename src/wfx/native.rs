use std::{
    collections::HashSet,
    ffi::{CStr, c_char, c_int, c_void},
    io,
    path::Path,
    ptr,
    sync::atomic::{AtomicI32, Ordering},
};

use super::{Capabilities, Listing, Operation, Reply, Request, WfxEntry, session, valid_name};
use crate::{
    plugin_encoding::{decode_c_chars, decode_wide, encode_wide},
    plugin_loader::Library,
};

const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
const FILE_ATTRIBUTE_UNIX_MODE: u32 = 0x8000_0000;
const FILE_ATTRIBUTE_HIDDEN: u32 = 0x02;
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
const WINDOWS_TO_UNIX_TICKS: u64 = 116_444_736_000_000_000;
const TICKS_PER_SECOND: u64 = 10_000_000;

#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct FileTime {
    pub low: u32,
    pub high: u32,
}

#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct Win32FindDataA {
    pub attributes: u32,
    pub creation_time: FileTime,
    pub last_access_time: FileTime,
    pub last_write_time: FileTime,
    pub size_high: u32,
    pub size_low: u32,
    pub reserved0: u32,
    pub reserved1: u32,
    pub file_name: [c_char; 260],
    pub alternate_name: [c_char; 14],
}

#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct Win32FindDataW {
    pub attributes: u32,
    pub creation_time: FileTime,
    pub last_access_time: FileTime,
    pub last_write_time: FileTime,
    pub size_high: u32,
    pub size_low: u32,
    pub reserved0: u32,
    pub reserved1: u32,
    pub file_name: [u16; 260],
    pub alternate_name: [u16; 14],
}

#[repr(C)]
pub struct FsDefaultParamStruct {
    pub size: c_int,
    pub plugin_interface_version_low: u32,
    pub plugin_interface_version_high: u32,
    pub default_ini_name: [c_char; 260],
}

type ProgressProc = unsafe extern "C" fn(c_int, *mut c_char, *mut c_char, c_int) -> c_int;
type LogProc = unsafe extern "C" fn(c_int, c_int, *mut c_char);
type RequestProc =
    unsafe extern "C" fn(c_int, c_int, *mut c_char, *mut c_char, *mut c_char, c_int) -> c_int;
type ProgressProcW = unsafe extern "C" fn(c_int, *mut u16, *mut u16, c_int) -> c_int;
type LogProcW = unsafe extern "C" fn(c_int, c_int, *mut u16);
type RequestProcW =
    unsafe extern "C" fn(c_int, c_int, *mut u16, *mut u16, *mut u16, c_int) -> c_int;

type FsInit = unsafe extern "C" fn(c_int, ProgressProc, LogProc, RequestProc) -> c_int;
type FsInitW = unsafe extern "C" fn(c_int, ProgressProcW, LogProcW, RequestProcW) -> c_int;
type FsFindFirst = unsafe extern "C" fn(*mut c_char, *mut Win32FindDataA) -> *mut c_void;
type FsFindNext = unsafe extern "C" fn(*mut c_void, *mut Win32FindDataA) -> c_int;
type FsFindFirstW = unsafe extern "C" fn(*mut u16, *mut Win32FindDataW) -> *mut c_void;
type FsFindNextW = unsafe extern "C" fn(*mut c_void, *mut Win32FindDataW) -> c_int;
type FsFindClose = unsafe extern "C" fn(*mut c_void) -> c_int;
type FsGetDefRootName = unsafe extern "C" fn(*mut c_char, c_int);
type FsSetDefaultParams = unsafe extern "C" fn(*mut FsDefaultParamStruct);

#[repr(C)]
struct RemoteInfo {
    low: u32,
    high: u32,
    written: FileTime,
    attributes: c_int,
}

impl From<WfxEntry> for RemoteInfo {
    fn from(entry: WfxEntry) -> Self {
        let size = entry.size.unwrap_or_default();
        let ticks = entry
            .modified
            .and_then(|s| s.checked_mul(TICKS_PER_SECOND))
            .and_then(|s| s.checked_add(WINDOWS_TO_UNIX_TICKS))
            .unwrap_or_default();
        Self {
            low: size as u32,
            high: (size >> 32) as u32,
            written: FileTime {
                low: ticks as u32,
                high: (ticks >> 32) as u32,
            },
            attributes: entry.attributes as c_int,
        }
    }
}

// Both SDK variants use mutable pointers and differ only in the code unit
// width. Resolve each optional operation together with its matching encoding.
type Buffer = *mut c_void;
type Simple = unsafe extern "C" fn(Buffer) -> c_int;
type Get = unsafe extern "C" fn(Buffer, Buffer, c_int, *mut RemoteInfo) -> c_int;
type Put = unsafe extern "C" fn(Buffer, Buffer, c_int) -> c_int;
type RenMov = unsafe extern "C" fn(Buffer, Buffer, c_int, c_int, *mut RemoteInfo) -> c_int;
type Execute = unsafe extern "C" fn(Buffer, Buffer, Buffer) -> c_int;

enum PathBuffer {
    Ansi(Vec<u8>),
    Wide(Vec<u16>),
}

impl PathBuffer {
    fn new(path: &str, wide: bool) -> Result<Self, String> {
        let error = crate::tr!("Путь WFX слишком длинный.");
        if path.contains('\0') {
            return Err(error.into());
        }
        if wide {
            let mut units = encode_wide(path, Some(32_768), error)?;
            units.resize(32_768, 0);
            Ok(Self::Wide(units))
        } else {
            if path.len() >= 32_768 {
                return Err(error.into());
            }
            let mut bytes = vec![0; 32_768];
            bytes[..path.len()].copy_from_slice(path.as_bytes());
            Ok(Self::Ansi(bytes))
        }
    }

    fn pointer(&mut self) -> Buffer {
        match self {
            Self::Ansi(bytes) => bytes.as_mut_ptr().cast(),
            Self::Wide(units) => units.as_mut_ptr().cast(),
        }
    }

    fn value(&self) -> String {
        match self {
            Self::Ansi(bytes) => crate::plugin_encoding::decode_ansi(bytes),
            Self::Wide(units) => decode_wide(units),
        }
    }
}

fn missing() -> String {
    crate::tr!("В библиотеке WFX отсутствуют обязательные функции.").into()
}

fn unsupported() -> String {
    crate::tr!("Плагин WFX не поддерживает эту операцию.").into()
}

fn failed() -> String {
    crate::tr!("Плагин WFX не выполнил операцию.").into()
}

fn file_result(status: c_int) -> Result<Reply, String> {
    match status {
        0 => Ok(Reply::Done),
        1 | 7 => Err(crate::tr!("В папке назначения уже есть объект с таким именем.").into()),
        2 => Err(crate::tr!("Файл не найден.").into()),
        3 => Err(crate::tr!("Не удалось прочитать файл.").into()),
        4 => Err(crate::tr!("Не удалось записать файл.").into()),
        5 => Err(crate::tr!("Операция прервана.").into()),
        6 => Err(unsupported()),
        code => Err(format!("{} ({code})", failed())),
    }
}

static LAST_PERCENT: AtomicI32 = AtomicI32::new(-1);

unsafe extern "C" fn progress_callback(
    _: c_int,
    _: *mut c_char,
    _: *mut c_char,
    percent: c_int,
) -> c_int {
    if (0..=100).contains(&percent) && LAST_PERCENT.swap(percent, Ordering::Relaxed) != percent {
        return c_int::from(!session::progress(percent));
    }
    0
}

unsafe extern "C" fn progress_callback_w(
    _: c_int,
    _: *mut u16,
    _: *mut u16,
    percent: c_int,
) -> c_int {
    unsafe { progress_callback(0, ptr::null_mut(), ptr::null_mut(), percent) }
}

// Plugin logs can contain credentials, so never forward or persist them.
unsafe extern "C" fn log_callback(_: c_int, _: c_int, _: *mut c_char) {}
unsafe extern "C" fn log_callback_w(_: c_int, _: c_int, _: *mut u16) {}

unsafe fn bounded<T: Copy + Default + PartialEq>(p: *const T, limit: usize) -> Vec<T> {
    let mut out = Vec::new();
    if !p.is_null() {
        for i in 0..limit {
            let unit = unsafe { p.add(i).read_unaligned() };
            if unit == T::default() {
                break;
            }
            out.push(unit);
        }
    }
    out
}

unsafe extern "C" fn request_callback(
    _: c_int,
    kind: c_int,
    title: *mut c_char,
    text: *mut c_char,
    returned: *mut c_char,
    len: c_int,
) -> c_int {
    let len = len.clamp(0, 32_768) as usize;
    if kind < 8 && (returned.is_null() || len == 0) {
        return 0;
    }
    let string = |p, max| decode_c_chars(&unsafe { bounded(p, max) });
    let initial = if matches!(kind, 0 | 1 | 3 | 4 | 6 | 7) {
        string(returned, len)
    } else {
        String::new()
    };
    let Some(answer) = session::ask(
        kind,
        string(title, 1024),
        string(text, 4096),
        initial,
        len,
        false,
    ) else {
        return 0;
    };
    if kind >= 8 {
        return 1;
    }
    if returned.is_null() || answer.len() >= len {
        return 0;
    }
    unsafe {
        ptr::copy_nonoverlapping(answer.as_ptr(), returned.cast::<u8>(), answer.len());
        *returned.add(answer.len()) = 0;
    }
    1
}

unsafe extern "C" fn request_callback_w(
    _: c_int,
    kind: c_int,
    title: *mut u16,
    text: *mut u16,
    returned: *mut u16,
    len: c_int,
) -> c_int {
    let len = len.clamp(0, 32_768) as usize;
    if kind < 8 && (returned.is_null() || len == 0) {
        return 0;
    }
    let string = |p, max| decode_wide(&unsafe { bounded(p, max) });
    let initial = if matches!(kind, 0 | 1 | 3 | 4 | 6 | 7) {
        string(returned, len)
    } else {
        String::new()
    };
    let Some(answer) = session::ask(
        kind,
        string(title, 1024),
        string(text, 4096),
        initial,
        len,
        true,
    ) else {
        return 0;
    };
    if kind >= 8 {
        return 1;
    }
    let mut answer: Vec<_> = answer.encode_utf16().collect();
    if returned.is_null() || answer.len() >= len {
        return 0;
    }
    answer.push(0);
    unsafe { ptr::copy_nonoverlapping(answer.as_ptr(), returned, answer.len()) };
    1
}

fn invalid_handle(handle: *mut c_void) -> bool {
    handle.is_null() || handle as isize == -1
}

fn filetime_to_unix_seconds(value: FileTime) -> Option<u64> {
    let ticks = (u64::from(value.high) << 32) | u64::from(value.low);
    let unix_ticks = ticks.checked_sub(WINDOWS_TO_UNIX_TICKS)?;
    Some(unix_ticks / TICKS_PER_SECOND)
}

fn make_entry(
    name: String,
    attributes: u32,
    mode: u32,
    high: u32,
    low: u32,
    time: FileTime,
) -> WfxEntry {
    let unix = if attributes & FILE_ATTRIBUTE_UNIX_MODE != 0 {
        mode & 0o170000
    } else {
        0
    };
    let is_link = attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 || unix == 0o120000;
    // A missing type is common for plugins exposing only permission bits.
    // Explicit Unix devices, sockets and FIFOs must not be read as files.
    let is_special = !matches!(unix, 0 | 0o040000 | 0o100000 | 0o120000);
    let is_dir =
        !is_link && !is_special && (attributes & FILE_ATTRIBUTE_DIRECTORY != 0 || unix == 0o040000);
    let size = (u64::from(high) << 32) | u64::from(low);
    WfxEntry {
        hidden: name.starts_with('.') || attributes & FILE_ATTRIBUTE_HIDDEN != 0,
        name,
        size: (!is_dir && !is_link && !is_special && size != u64::MAX).then_some(size),
        modified: filetime_to_unix_seconds(time),
        attributes,
        is_dir,
        is_link,
        is_special,
    }
}

fn entry_ansi(data: &Win32FindDataA) -> WfxEntry {
    make_entry(
        decode_c_chars(&data.file_name),
        data.attributes,
        data.reserved0,
        data.size_high,
        data.size_low,
        data.last_write_time,
    )
}

fn entry_wide(data: &Win32FindDataW) -> WfxEntry {
    // The SDK uses packed structures. Copy before borrowing a u16 array.
    let name = data.file_name;
    make_entry(
        decode_wide(&name),
        data.attributes,
        data.reserved0,
        data.size_high,
        data.size_low,
        data.last_write_time,
    )
}

pub(super) struct Module {
    library: Library,
    root_name: String,
    wide: bool,
    close: FsFindClose,
}

impl Module {
    pub fn open(plugin: &Path, ini: &Path) -> Result<Self, String> {
        let library = Library::open(plugin, crate::tr!("Не удалось открыть WFX-плагин."))?;
        unsafe {
            let close = library
                .symbol::<FsFindClose>(c"FsFindClose")
                .ok_or_else(missing)?;
            let supports = |first, next| {
                library.symbol::<Buffer>(first).is_some()
                    && library.symbol::<Buffer>(next).is_some()
            };
            let wide = supports(c"FsFindFirstW", c"FsFindNextW");
            if !wide && !supports(c"FsFindFirst", c"FsFindNext") {
                return Err(missing());
            }
            let init_w = library.symbol::<FsInitW>(c"FsInitW");
            let init = library.symbol::<FsInit>(c"FsInit");
            let status = if let Some(init_w) = init_w.filter(|_| wide || init.is_none()) {
                init_w(0, progress_callback_w, log_callback_w, request_callback_w)
            } else {
                init.ok_or_else(missing)?(0, progress_callback, log_callback, request_callback)
            };
            if status != 0 {
                return Err(crate::tr!("WFX-плагин не инициализировался.").into());
            }
            if let Some(set) = library.symbol::<FsSetDefaultParams>(c"FsSetDefaultParams") {
                let mut params = FsDefaultParamStruct {
                    size: std::mem::size_of::<FsDefaultParamStruct>() as c_int,
                    plugin_interface_version_low: 1,
                    plugin_interface_version_high: 2,
                    default_ini_name: [0; 260],
                };
                let bytes = ini.as_os_str().as_encoded_bytes();
                if bytes.len() >= params.default_ini_name.len() {
                    return Err(crate::tr!("Слишком длинный путь к файлу настроек плагина.").into());
                }
                for (destination, source) in params.default_ini_name.iter_mut().zip(bytes) {
                    *destination = *source as c_char;
                }
                set(&mut params);
            }
            let mut root = [0; 260];
            if let Some(get) = library.symbol::<FsGetDefRootName>(c"FsGetDefRootName") {
                get(root.as_mut_ptr(), root.len() as c_int);
            }
            Ok(Self {
                library,
                root_name: decode_c_chars(&root),
                wide,
                close,
            })
        }
    }

    unsafe fn symbol<T: Copy>(
        &self,
        ansi: &'static CStr,
        wide: &'static CStr,
    ) -> Result<(T, bool), String> {
        unsafe {
            self.library
                .symbol::<T>(wide)
                .map(|f| (f, true))
                .or_else(|| self.library.symbol::<T>(ansi).map(|f| (f, false)))
                .ok_or_else(unsupported)
        }
    }

    fn capabilities(&self) -> Capabilities {
        let has = |a, w| unsafe { self.symbol::<Buffer>(a, w).is_ok() };
        Capabilities {
            get: has(c"FsGetFile", c"FsGetFileW"),
            put: has(c"FsPutFile", c"FsPutFileW"),
            mkdir: has(c"FsMkDir", c"FsMkDirW"),
            delete: has(c"FsDeleteFile", c"FsDeleteFileW"),
            rmdir: has(c"FsRemoveDir", c"FsRemoveDirW"),
            rename: has(c"FsRenMovFile", c"FsRenMovFileW"),
            execute: has(c"FsExecuteFile", c"FsExecuteFileW"),
        }
    }

    fn list(&self, path: &str) -> Result<Listing, String> {
        let mut listing = Listing {
            root_name: self.root_name.clone(),
            wide_api: self.wide,
            entries: Vec::new(),
            capabilities: self.capabilities(),
            truncated: false,
        };
        let mut path = PathBuffer::new(path, self.wide)?;
        // Some plugins retain Path until FsFindClose, so keep its storage alive.
        unsafe {
            if self.wide {
                let first = self
                    .library
                    .symbol::<FsFindFirstW>(c"FsFindFirstW")
                    .ok_or_else(missing)?;
                let next = self
                    .library
                    .symbol::<FsFindNextW>(c"FsFindNextW")
                    .ok_or_else(missing)?;
                let mut data = std::mem::zeroed::<Win32FindDataW>();
                errno::set_errno(errno::Errno(0));
                let handle = first(path.pointer().cast(), &mut data);
                self.collect(
                    &mut listing,
                    handle,
                    || entry_wide(&data),
                    |handle| {
                        let mut data = std::mem::zeroed::<Win32FindDataW>();
                        (next(handle, &mut data) != 0).then(|| entry_wide(&data))
                    },
                )?;
            } else {
                let first = self
                    .library
                    .symbol::<FsFindFirst>(c"FsFindFirst")
                    .ok_or_else(missing)?;
                let next = self
                    .library
                    .symbol::<FsFindNext>(c"FsFindNext")
                    .ok_or_else(missing)?;
                let mut data = std::mem::zeroed::<Win32FindDataA>();
                errno::set_errno(errno::Errno(0));
                let handle = first(path.pointer().cast(), &mut data);
                self.collect(
                    &mut listing,
                    handle,
                    || entry_ansi(&data),
                    |handle| {
                        let mut data = std::mem::zeroed::<Win32FindDataA>();
                        (next(handle, &mut data) != 0).then(|| entry_ansi(&data))
                    },
                )?;
            }
        }
        Ok(listing)
    }

    fn collect(
        &self,
        out: &mut Listing,
        handle: Buffer,
        first: impl FnOnce() -> WfxEntry,
        mut next: impl FnMut(Buffer) -> Option<WfxEntry>,
    ) -> Result<(), String> {
        if invalid_handle(handle) {
            if io::Error::last_os_error().kind() == io::ErrorKind::IsADirectory {
                return Ok(()); // Linux SDK ERROR_NO_MORE_FILES is EISDIR.
            }
            return Err(crate::tr!("WFX-плагин не вернул список файлов.").into());
        }
        let mut names = HashSet::new();
        let mut bytes = 0;
        let mut entry = Some(first());
        for index in 0..=super::MAX_ENTRIES + 2 {
            let Some(item) = entry.take() else { break };
            bytes += item.name.len();
            if out.entries.len() == super::MAX_ENTRIES
                || bytes > 16 * 1024 * 1024
                || index == super::MAX_ENTRIES + 2
            {
                out.truncated = true;
                break;
            }
            if !matches!(item.name.as_str(), "." | ".." | "") {
                if !valid_name(&item.name)
                    || item.name.contains('\u{fffd}')
                    || !names.insert(item.name.clone())
                {
                    out.truncated = true;
                } else {
                    out.entries.push(item);
                }
            }
            // A plugin can return FALSE for either EOF or an I/O failure.
            // Ignore stale errno, and never treat an interrupted listing as
            // proof that a directory is empty or a destination is vacant.
            errno::set_errno(errno::Errno(0));
            entry = next(handle);
            if entry.is_none() {
                let error = io::Error::last_os_error();
                if error.raw_os_error() != Some(0) && error.kind() != io::ErrorKind::IsADirectory {
                    out.truncated = true;
                }
            }
        }
        unsafe { (self.close)(handle) };
        Ok(())
    }

    pub fn run(&self, request: Request) -> Result<Reply, String> {
        LAST_PERCENT.store(-1, Ordering::Relaxed);
        let Request { path, operation } = request;
        let local_path = |path: &Path, wide| {
            PathBuffer::new(
                path.to_str()
                    .ok_or_else(|| crate::tr!("Путь WFX должен быть в UTF-8.").to_owned())?,
                wide,
            )
        };
        unsafe {
            match operation {
                Operation::List => self.list(&path).map(Reply::Listing),
                Operation::Mkdir | Operation::Remove { .. } => {
                    let (action, wide) = match operation {
                        Operation::Mkdir => self.symbol::<Simple>(c"FsMkDir", c"FsMkDirW"),
                        Operation::Remove { directory: true } => {
                            self.symbol::<Simple>(c"FsRemoveDir", c"FsRemoveDirW")
                        }
                        _ => self.symbol::<Simple>(c"FsDeleteFile", c"FsDeleteFileW"),
                    }?;
                    let mut name = PathBuffer::new(&path, wide)?;
                    if action(name.pointer()) != 0 {
                        Ok(Reply::Done)
                    } else {
                        Err(failed())
                    }
                }
                Operation::Get { local, entry } => {
                    let (get, wide) = self.symbol::<Get>(c"FsGetFile", c"FsGetFileW")?;
                    let mut remote = PathBuffer::new(&path, wide)?;
                    let mut local = local_path(&local, wide)?;
                    file_result(get(remote.pointer(), local.pointer(), 0, &mut entry.into()))
                }
                Operation::Put { local } => {
                    let (put, wide) = self.symbol::<Put>(c"FsPutFile", c"FsPutFileW")?;
                    let mut remote = PathBuffer::new(&path, wide)?;
                    let mut local = local_path(&local, wide)?;
                    file_result(put(local.pointer(), remote.pointer(), 0))
                }
                Operation::Rename { target, entry } => {
                    let (rename, wide) =
                        self.symbol::<RenMov>(c"FsRenMovFile", c"FsRenMovFileW")?;
                    let mut source = PathBuffer::new(&path, wide)?;
                    let mut target = PathBuffer::new(&target, wide)?;
                    file_result(rename(
                        source.pointer(),
                        target.pointer(),
                        1,
                        0,
                        &mut entry.into(),
                    ))
                }
                Operation::Open => {
                    let Ok((open, wide)) =
                        self.symbol::<Execute>(c"FsExecuteFile", c"FsExecuteFileW")
                    else {
                        return Ok(Reply::View);
                    };
                    let mut remote = PathBuffer::new(&path, wide)?;
                    let mut verb = PathBuffer::new("open", wide)?;
                    match open(ptr::null_mut(), remote.pointer(), verb.pointer()) {
                        0 => Ok(Reply::Done),
                        -1 => Ok(Reply::View),
                        -2 => Ok(Reply::Navigate(remote.value())),
                        -1000 => Err(unsupported()),
                        _ => Err(failed()),
                    }
                }
            }
        }
    }
}

#[derive(serde::Serialize)]
pub(super) struct WfxProbe {
    root_name: String,
    entries: Vec<String>,
    wide_api: bool,
}

pub(super) fn native_list(plugin: &Path, path: &str) -> Result<Listing, String> {
    let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
    Module::open(plugin, &tmp.path().join("wfx.ini"))?.list(path)
}

pub(super) fn probe(plugin: &Path, root: &str) -> Result<WfxProbe, String> {
    let listing = native_list(plugin, root)?;
    Ok(WfxProbe {
        root_name: listing.root_name,
        entries: listing
            .entries
            .into_iter()
            .map(|entry| entry.name)
            .collect(),
        wide_api: listing.wide_api,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, mem::size_of, path::PathBuf};

    #[test]
    fn wfx_abi_layout_matches_double_commander_linux_sdk() {
        assert_eq!(size_of::<Win32FindDataA>(), 318);
        assert_eq!(size_of::<Win32FindDataW>(), 592);
        assert_eq!(size_of::<FsDefaultParamStruct>(), 272);
    }

    #[test]
    fn filetime_conversion_handles_epoch_and_invalid_values() {
        let epoch = FileTime {
            low: WINDOWS_TO_UNIX_TICKS as u32,
            high: (WINDOWS_TO_UNIX_TICKS >> 32) as u32,
        };
        assert_eq!(filetime_to_unix_seconds(epoch), Some(0));
        assert_eq!(filetime_to_unix_seconds(FileTime { low: 0, high: 0 }), None);
        let value = WINDOWS_TO_UNIX_TICKS + 1_700_000_000 * TICKS_PER_SECOND;
        assert_eq!(
            filetime_to_unix_seconds(FileTime {
                low: value as u32,
                high: (value >> 32) as u32,
            }),
            Some(1_700_000_000)
        );
    }

    #[test]
    fn fixture_initializes_and_lists_root() -> Result<(), String> {
        let Some((_root, plugin)) = compile_fixture()? else {
            return Ok(());
        };
        let listing = native_list(&plugin, "/")?;
        assert_eq!(listing.root_name, "FixtureRoot");
        assert_eq!(listing.entries.len(), 2);
        assert_eq!(listing.entries[0].name, "first");
        assert!(listing.entries[0].is_dir);
        assert_eq!(listing.entries[0].size, None);
        assert_eq!(listing.entries[0].modified, Some(1_700_000_100));
        assert_eq!(listing.entries[1].name, "second");
        assert!(!listing.entries[1].is_dir);
        assert_eq!(listing.entries[1].size, Some(4096));
        assert!(listing.entries[1].hidden);
        assert_eq!(listing.entries[1].modified, Some(1_700_000_200));
        assert!(!listing.wide_api);
        assert!(!listing.truncated);
        let probe = probe(&plugin, "/")?;
        assert_eq!(probe.entries, ["first", "second"]);
        Ok(())
    }

    #[test]
    fn only_confirmed_end_of_listing_proves_a_directory_is_empty() -> Result<(), String> {
        let Some((_root, plugin)) = compile_fixture()? else {
            return Ok(());
        };
        let empty = native_list(&plugin, "/empty")?;
        assert!(empty.entries.is_empty());
        assert!(!empty.truncated);
        // Some GVFS modules return the same invalid handle without setting errno.
        assert!(native_list(&plugin, "/unknown").is_err());
        assert!(native_list(&plugin, "/unreadable").is_err());
        let interrupted = native_list(&plugin, "/interrupted")?;
        assert!(interrupted.entries.is_empty());
        assert!(interrupted.truncated);
        Ok(())
    }

    fn compile_fixture() -> Result<Option<(tempfile::TempDir, PathBuf)>, String> {
        let root = tempfile::tempdir().map_err(|error| error.to_string())?;
        let source = root.path().join("wfx_fixture.c");
        let library = root.path().join("wfx_fixture.so");
        fs::write(&source, FIXTURE_SOURCE).map_err(|error| error.to_string())?;
        let status = std::process::Command::new("cc")
            .args(["-shared", "-fPIC", "-O2", "-o"])
            .arg(&library)
            .arg(&source)
            .status();
        let Ok(status) = status else {
            return Ok(None);
        };
        if !status.success() {
            return Err(format!("cc failed with {status}"));
        }
        Ok(Some((root, library)))
    }

    const FIXTURE_SOURCE: &str = r#"
#include <errno.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

typedef struct __attribute__((packed)) {
    uint32_t low, high;
} FILETIME;
typedef struct __attribute__((packed)) {
    uint32_t attr;
    FILETIME created, accessed, written;
    uint32_t size_high, size_low, reserved0, reserved1;
    char name[260];
    char alternate[14];
} FindData;
typedef struct {
    int size;
    uint32_t low, high;
    char ini[260];
} Params;

static int initialized = 0;
static int configured = 0;
typedef struct { int index; } State;

static void set_unix_time(FILETIME *value, uint64_t seconds) {
    uint64_t ticks = 116444736000000000ULL + seconds * 10000000ULL;
    value->low = (uint32_t)ticks;
    value->high = (uint32_t)(ticks >> 32);
}

int FsInit(int number, void *progress, void *log, void *request) {
    (void)number; (void)progress; (void)log; (void)request;
    initialized = 1;
    return 0;
}
void FsSetDefaultParams(Params *params) {
    configured = params->size == 272 && params->high == 2;
}
void FsGetDefRootName(char *name, int maxlen) {
    if (maxlen > 0) {
        strncpy(name, "FixtureRoot", (size_t)maxlen - 1);
        name[maxlen - 1] = 0;
    }
}
void *FsFindFirst(char *path, FindData *data) {
    if (!initialized || !configured) return (void *)-1;
    if (strcmp(path, "/empty") == 0) {
        errno = EISDIR;
        return (void *)-1;
    }
    if (strcmp(path, "/unreadable") == 0) {
        errno = EIO;
        return (void *)-1;
    }
    int interrupted = strcmp(path, "/interrupted") == 0;
    if (!interrupted && strcmp(path, "/") != 0) return (void *)-1;
    State *state = (State *)calloc(1, sizeof(State));
    state->index = interrupted ? -1 : 0;
    memset(data, 0, sizeof(*data));
    data->attr = 0x10;
    set_unix_time(&data->written, 1700000100ULL);
    strcpy(data->name, interrupted ? ".." : "first");
    return state;
}
int FsFindNext(void *handle, FindData *data) {
    State *state = (State *)handle;
    if (state->index < 0) {
        errno = EIO;
        return 0;
    }
    memset(data, 0, sizeof(*data));
    if (state->index++ == 0) {
        data->attr = 0x02;
        data->size_low = 4096;
        set_unix_time(&data->written, 1700000200ULL);
        strcpy(data->name, "second");
        return 1;
    }
    return 0;
}
int FsFindClose(void *handle) {
    free(handle);
    return 0;
}
"#;
}
