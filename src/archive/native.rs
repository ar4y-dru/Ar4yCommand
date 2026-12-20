//! A small libarchive adapter. The library only reads/writes an already-open file
//! descriptor; it never resolves or extracts member paths itself.

use std::{
    ffi::{CStr, CString, c_char, c_int, c_void},
    fs::File,
    io::{self, Read, Write},
    os::fd::AsRawFd,
    path::PathBuf,
    ptr::{self, NonNull},
};

use std::os::unix::ffi::{OsStrExt, OsStringExt};

type Handle = *mut c_void;

macro_rules! api {
    ($($name:ident($($arg:ty),*) -> $ret:ty;)*) => {
        pub(super) struct Library {
            $($name: unsafe extern "C" fn($($arg),*) -> $ret,)*
            _library: libloading::Library,
        }

        impl Library {
            pub fn open() -> io::Result<Self> {
                let error = |err: libloading::Error| io::Error::new(
                    io::ErrorKind::Unsupported,
                    crate::trf!("Нужна системная библиотека libarchive.so.13: {err}", err = err),
                );
                // SAFETY: only a fixed system soname is accepted, never a user-supplied library.
                let lib = unsafe { libloading::Library::new("libarchive.so.13") }.map_err(error)?;
                Ok(Self {
                    // SAFETY: declarations use libarchive's stable C ABI. Keep the library
                    // alive for the lifetime of every copied function pointer.
                    $($name: *unsafe { lib.get(concat!(stringify!($name), "\0").as_bytes()) }
                        .map_err(error)?,)*
                    _library: lib,
                })
            }
        }
    };
}

api! {
    archive_error_string(Handle) -> *const c_char;
    archive_read_new() -> Handle;
    archive_read_support_filter_gzip(Handle) -> c_int;
    archive_read_support_filter_bzip2(Handle) -> c_int;
    archive_read_support_filter_xz(Handle) -> c_int;
    archive_read_support_filter_zstd(Handle) -> c_int;
    archive_read_support_format_tar(Handle) -> c_int;
    archive_read_support_format_zip_seekable(Handle) -> c_int;
    archive_read_support_format_7zip(Handle) -> c_int;
    archive_read_support_format_rar(Handle) -> c_int;
    archive_read_support_format_rar5(Handle) -> c_int;
    archive_read_open_fd(Handle, c_int, usize) -> c_int;
    archive_read_next_header(Handle, *mut Handle) -> c_int;
    archive_read_data(Handle, *mut c_void, usize) -> isize;
    archive_read_free(Handle) -> c_int;
    archive_entry_pathname(Handle) -> *const c_char;
    archive_entry_filetype(Handle) -> u32;
    archive_entry_symlink(Handle) -> *const c_char;
    archive_entry_hardlink(Handle) -> *const c_char;
    archive_entry_size_is_set(Handle) -> c_int;
    archive_entry_size(Handle) -> i64;
    archive_entry_new() -> Handle;
    archive_entry_free(Handle) -> ();
    archive_entry_set_pathname_utf8(Handle, *const c_char) -> ();
    archive_entry_set_filetype(Handle, u32) -> ();
    archive_entry_set_perm(Handle, u32) -> ();
    archive_entry_set_size(Handle, i64) -> ();
    archive_write_new() -> Handle;
    archive_write_set_format_zip(Handle) -> c_int;
    archive_write_zip_set_compression_deflate(Handle) -> c_int;
    archive_write_open_fd(Handle, c_int) -> c_int;
    archive_write_header(Handle, Handle) -> c_int;
    archive_write_data(Handle, *const c_void, usize) -> isize;
    archive_write_finish_entry(Handle) -> c_int;
    archive_write_close(Handle) -> c_int;
    archive_write_free(Handle) -> c_int;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    Directory,
    Regular,
    Unsupported,
}

const REGULAR: u32 = 0o100000;
const DIRECTORY: u32 = 0o040000;

pub(super) struct Header {
    pub name: PathBuf,
    pub kind: Kind,
    pub size: Option<u64>,
}

impl Library {
    fn error(&self, handle: Handle) -> io::Error {
        // SAFETY: a live archive object owns this optional NUL-terminated string.
        let detail = unsafe {
            let message = (self.archive_error_string)(handle);
            (!message.is_null()).then(|| CStr::from_ptr(message))
        };
        io::Error::new(
            io::ErrorKind::InvalidData,
            detail.map_or_else(
                || crate::tr!("Ошибка чтения или записи архива.").into(),
                |text| crate::files::display(std::ffi::OsStr::from_bytes(text.to_bytes())),
            ),
        )
    }

    fn check(&self, handle: Handle, code: c_int) -> io::Result<()> {
        if code == 0 {
            Ok(())
        } else {
            Err(self.error(handle))
        }
    }
}

pub(super) struct Reader<'a> {
    api: &'a Library,
    handle: NonNull<c_void>,
    pub file: File,
}

impl<'a> Reader<'a> {
    pub fn open(api: &'a Library, file: File) -> io::Result<Self> {
        // SAFETY: the handle is fresh, and Drop releases it even if configuration fails.
        unsafe {
            let handle =
                NonNull::new((api.archive_read_new)()).ok_or(io::ErrorKind::OutOfMemory)?;
            let reader = Self { api, handle, file };
            let h = handle.as_ptr();
            for enable in [
                api.archive_read_support_format_tar,
                // All our inputs are files. Require the central directory/end
                // record instead of falling back to a possibly incomplete stream.
                api.archive_read_support_format_zip_seekable,
                api.archive_read_support_format_7zip,
                api.archive_read_support_format_rar,
                api.archive_read_support_format_rar5,
            ] {
                api.check(h, enable(h))?;
            }
            for enable in [
                api.archive_read_support_filter_gzip,
                api.archive_read_support_filter_bzip2,
                api.archive_read_support_filter_xz,
                api.archive_read_support_filter_zstd,
            ] {
                // ARCHIVE_WARN means only an external decompressor was found. The
                // distro builds we support have these filters built into libarchive.
                api.check(h, enable(h))?;
            }
            api.check(
                h,
                (api.archive_read_open_fd)(h, reader.file.as_raw_fd(), 64 * 1024),
            )?;
            Ok(reader)
        }
    }

    pub fn next_header(&mut self) -> io::Result<Option<Header>> {
        let h = self.handle.as_ptr();
        // SAFETY: libarchive owns entry and strings through the next header/read.
        // Copy everything needed by Rust before returning.
        unsafe {
            let api = self.api;
            let mut entry = ptr::null_mut();
            let code = (api.archive_read_next_header)(h, &mut entry);
            if code == 1 {
                return Ok(None);
            }
            api.check(h, code)?;
            let entry = NonNull::new(entry)
                .ok_or(io::ErrorKind::InvalidData)?
                .as_ptr();
            let name = NonNull::new((api.archive_entry_pathname)(entry).cast_mut())
                .ok_or(io::ErrorKind::InvalidData)?;
            let name =
                std::ffi::OsString::from_vec(CStr::from_ptr(name.as_ptr()).to_bytes().to_vec());
            let kind = if !(api.archive_entry_hardlink)(entry).is_null()
                || !(api.archive_entry_symlink)(entry).is_null()
            {
                Kind::Unsupported
            } else {
                match (api.archive_entry_filetype)(entry) {
                    REGULAR => Kind::Regular,
                    DIRECTORY => Kind::Directory,
                    _ => Kind::Unsupported,
                }
            };
            let size = if (api.archive_entry_size_is_set)(entry) != 0 {
                Some(
                    u64::try_from((api.archive_entry_size)(entry))
                        .map_err(|_| io::ErrorKind::InvalidData)?,
                )
            } else {
                None
            };
            Ok(Some(Header {
                name: name.into(),
                kind,
                size,
            }))
        }
    }
}

impl Read for Reader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let h = self.handle.as_ptr();
        // SAFETY: the live handle can write at most the specified buffer length.
        let size = unsafe { (self.api.archive_read_data)(h, buf.as_mut_ptr().cast(), buf.len()) };
        usize::try_from(size)
            .ok()
            .filter(|n| *n <= buf.len())
            .ok_or_else(|| self.api.error(h))
    }
}

impl Drop for Reader<'_> {
    fn drop(&mut self) {
        // SAFETY: uniquely owned handle; file and library outlive the call.
        unsafe { (self.api.archive_read_free)(self.handle.as_ptr()) };
    }
}

pub(super) struct Zip<'a> {
    api: &'a Library,
    handle: NonNull<c_void>,
    file: &'a File,
}

impl<'a> Zip<'a> {
    pub fn open(api: &'a Library, file: &'a File) -> io::Result<Self> {
        // SAFETY: a fresh write handle, kept alive alongside its borrowed descriptor.
        unsafe {
            let handle =
                NonNull::new((api.archive_write_new)()).ok_or(io::ErrorKind::OutOfMemory)?;
            let writer = Self { api, handle, file };
            let h = handle.as_ptr();
            api.check(h, (api.archive_write_set_format_zip)(h))?;
            api.check(h, (api.archive_write_zip_set_compression_deflate)(h))?;
            api.check(h, (api.archive_write_open_fd)(h, writer.file.as_raw_fd()))?;
            Ok(writer)
        }
    }

    pub fn entry(&mut self, name: &std::path::Path, size: Option<u64>) -> io::Result<()> {
        let name = CString::new(name.to_str().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                crate::tr!("Для ZIP нужны имена в UTF-8."),
            )
        })?)?;
        let length = i64::try_from(size.unwrap_or(0)).map_err(|_| io::ErrorKind::InvalidInput)?;
        // SAFETY: the entry is new, libarchive copies the pathname, and write_header
        // does not take ownership of the entry.
        unsafe {
            let api = self.api;
            let h = self.handle.as_ptr();
            let e = NonNull::new((api.archive_entry_new)())
                .ok_or(io::ErrorKind::OutOfMemory)?
                .as_ptr();
            (api.archive_entry_set_pathname_utf8)(e, name.as_ptr());
            let (kind, perm) = if size.is_some() {
                (REGULAR, 0o600)
            } else {
                (DIRECTORY, 0o700)
            };
            (api.archive_entry_set_filetype)(e, kind);
            (api.archive_entry_set_perm)(e, perm);
            (api.archive_entry_set_size)(e, length);
            let code = (api.archive_write_header)(h, e);
            (api.archive_entry_free)(e);
            api.check(h, code)
        }
    }

    pub fn end_entry(&mut self) -> io::Result<()> {
        let h = self.handle.as_ptr();
        // SAFETY: this handle is exclusively borrowed.
        self.api
            .check(h, unsafe { (self.api.archive_write_finish_entry)(h) })
    }

    pub fn close(self) -> io::Result<()> {
        let h = self.handle.as_ptr();
        // SAFETY: this handle is exclusively owned, and is freed in Drop.
        self.api
            .check(h, unsafe { (self.api.archive_write_close)(h) })
    }
}

impl Write for Zip<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let h = self.handle.as_ptr();
        // SAFETY: buf remains readable for the specified length until the call returns.
        let size = unsafe { (self.api.archive_write_data)(h, buf.as_ptr().cast(), buf.len()) };
        usize::try_from(size)
            .ok()
            .filter(|n| *n <= buf.len())
            .ok_or_else(|| self.api.error(h))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for Zip<'_> {
    fn drop(&mut self) {
        // SAFETY: uniquely owned handle; file and library outlive the call.
        unsafe { (self.api.archive_write_free)(self.handle.as_ptr()) };
    }
}
