//! Separate executable for GTK2/GTK3 WLX libraries. GTK4 must never be linked
//! here. The toolkit is resolved in the plugin's own dependency tree.
#[path = "../plugin_loader.rs"]
mod plugin_loader;
mod protocol;

use plugin_loader::Library;
use protocol::*;
use std::{
    env,
    ffi::{CString, c_char, c_int, c_void},
    fs,
    io::{self, Read, Write},
    os::{
        fd::FromRawFd,
        unix::{ffi::OsStrExt, fs::MetadataExt, net::UnixStream},
    },
    path::Path,
    ptr,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

type Widget = *mut c_void;
type Load = unsafe extern "C" fn(Widget, *mut c_char, c_int) -> Widget;
type LoadWide = unsafe extern "C" fn(Widget, *mut u16, c_int) -> Widget;
type Close = unsafe extern "C" fn(Widget);
type SetParams = unsafe extern "C" fn(*mut Params);
type Getter = unsafe extern "C" fn(Widget) -> c_int;
type DeleteEvent = unsafe extern "C" fn(Widget, Widget, Widget) -> c_int;
type Snapshot = Box<dyn Fn() -> Result<Widget, u32>>;

#[repr(C)]
struct Params {
    size: c_int,
    low: u32,
    high: u32,
    ini: [c_char; 260],
}

static CLOSING: AtomicBool = AtomicBool::new(false);

unsafe extern "C" fn close_window(_: Widget, _: Widget, _: Widget) -> c_int {
    CLOSING.store(true, Ordering::Relaxed);
    // Delay destruction until after ListCloseWindow.
    1
}

fn message(stream: &mut UnixStream, code: u32) -> io::Result<()> {
    stream.write_all(&code.to_le_bytes())
}

// GtkOffscreenWindow cannot give GTK2 plugins such as gstplayer a native
// XID. Redirect a private child window with XComposite. The child includes
// video drawn by the plugin outside GTK's paint cycle. Never read the root
// window or a region of the desktop.
fn native_panel(gtk: &Library) -> Option<(Widget, Widget, Snapshot)> {
    type CopyPixels = unsafe extern "C" fn(
        Widget,
        Widget,
        Widget,
        c_int,
        c_int,
        c_int,
        c_int,
        c_int,
        c_int,
    ) -> Widget;
    type SetPair = unsafe extern "C" fn(Widget, c_int, c_int);
    type SetFlag = unsafe extern "C" fn(Widget, c_int);
    unsafe {
        // These drawable APIs only exist in GTK2. GTK3 and servers without
        // compositing keep using the regular offscreen widget.
        let copy = gtk.symbol::<CopyPixels>(c"gdk_pixbuf_get_from_drawable")?;
        let display = gtk.symbol::<unsafe extern "C" fn() -> Widget>(c"gdk_display_get_default")?();
        if display.is_null()
            || gtk.symbol::<Getter>(c"gdk_display_supports_composite")?(display) == 0
        {
            return None;
        }
        let create = gtk.symbol::<unsafe extern "C" fn(c_int) -> Widget>(c"gtk_window_new")?;
        let frame = gtk.symbol::<unsafe extern "C" fn() -> Widget>(c"gtk_event_box_new")?;
        let add = gtk.symbol::<unsafe extern "C" fn(Widget, Widget)>(c"gtk_container_add")?;
        let focus = gtk.symbol::<SetFlag>(c"gtk_window_set_accept_focus")?;
        let move_to = gtk.symbol::<SetPair>(c"gtk_window_move")?;
        let realize = gtk.symbol::<unsafe extern "C" fn(Widget)>(c"gtk_widget_realize")?;
        let destroy = gtk.symbol::<unsafe extern "C" fn(Widget)>(c"gtk_widget_destroy")?;
        let drawable =
            gtk.symbol::<unsafe extern "C" fn(Widget) -> Widget>(c"gtk_widget_get_window")?;
        let redirect = gtk.symbol::<SetFlag>(c"gdk_window_set_composited")?;
        let redirected = gtk.symbol::<Getter>(c"gdk_window_get_composited")?;
        let dimensions = gtk.symbol::<unsafe extern "C" fn(Widget, *mut c_int, *mut c_int)>(
            c"gdk_drawable_get_size",
        )?;

        let window = create(1); // GTK_WINDOW_POPUP, unmanaged by the window manager
        if window.is_null() {
            return None;
        }
        let child = frame();
        if child.is_null() {
            destroy(window);
            return None;
        }
        add(window, child);
        focus(window, 0);
        // Stay outside the visible screen, within the signed X11 coordinate range.
        move_to(window, -32000, -32000);
        realize(child);
        let target = drawable(child);
        if target.is_null() {
            destroy(window);
            return None;
        }
        redirect(target, 1);
        if redirected(target) == 0 {
            destroy(window);
            return None;
        }
        let snapshot = move || {
            let (mut w, mut h) = (0, 0);
            dimensions(target, &mut w, &mut h);
            if !valid(w as u32, h as u32, 3) {
                return Err(SIZE_ERROR);
            }
            Ok(copy(
                ptr::null_mut(),
                target,
                ptr::null_mut(),
                0,
                0,
                0,
                0,
                w,
                h,
            ))
        };
        Some((window, child, Box::new(snapshot)))
    }
}

struct Capture {
    pixbuf: Snapshot,
    width: Getter,
    height: Getter,
    channels: Getter,
    stride: Getter,
    pixels: unsafe extern "C" fn(Widget) -> *const u8,
    unref: unsafe extern "C" fn(Widget),
    previous: Vec<u8>,
    current: Vec<u8>,
}

impl Capture {
    fn new(gtk: &Library, pixbuf: Snapshot) -> Option<Self> {
        unsafe {
            Some(Self {
                pixbuf,
                width: gtk.symbol(c"gdk_pixbuf_get_width")?,
                height: gtk.symbol(c"gdk_pixbuf_get_height")?,
                channels: gtk.symbol(c"gdk_pixbuf_get_n_channels")?,
                stride: gtk.symbol(c"gdk_pixbuf_get_rowstride")?,
                pixels: gtk.symbol(c"gdk_pixbuf_get_pixels")?,
                unref: gtk.symbol(c"g_object_unref")?,
                previous: Vec::new(),
                current: Vec::new(),
            })
        }
    }

    fn update(&mut self, stream: &mut UnixStream) -> Result<(), u32> {
        unsafe {
            let image = (self.pixbuf)()?;
            if image.is_null() {
                return Err(TOOLKIT_ERROR);
            }
            let width = (self.width)(image) as u32;
            let height = (self.height)(image) as u32;
            let channels = (self.channels)(image) as u32;
            let stride = (self.stride)(image) as u32;
            let pixels = (self.pixels)(image);
            if !valid(width, height, channels)
                || pixels.is_null()
                || stride < width * channels
                || stride > MAX_SIDE * 4 + 64
            {
                (self.unref)(image);
                return Err(SIZE_ERROR);
            }
            self.current.clear();
            for field in [width, height, channels] {
                self.current.extend_from_slice(&field.to_le_bytes());
            }
            for y in 0..height {
                let row = pixels.add((y * stride) as usize);
                self.current.extend_from_slice(std::slice::from_raw_parts(
                    row,
                    (width * channels) as usize,
                ));
            }
            (self.unref)(image);
        }
        if self.previous != self.current {
            message(stream, FRAME)
                .and_then(|()| stream.write_all(&self.current))
                .map_err(|_| CLOSED)?;
            std::mem::swap(&mut self.previous, &mut self.current);
        }
        Ok(())
    }
}

fn run(stream: &mut UnixStream) -> Result<(), u32> {
    let mut args = env::args_os().skip(1);
    let plugin = args.next().ok_or(LOAD_ERROR)?;
    let file = args.next().ok_or(FILE_ERROR)?;
    let ini = args.next().ok_or(LOAD_ERROR)?;
    let identity = args.next().ok_or(FILE_ERROR)?;
    let interactive = args.next().is_some_and(|mode| mode == "window");
    let manual = args.next().is_some_and(|mode| mode == "force");
    let dimension = |value: Option<std::ffi::OsString>, default: i32| {
        value
            .and_then(|value| value.to_str()?.parse::<i32>().ok())
            .unwrap_or(default)
            .clamp(240, 1920)
    };
    let width = dimension(args.next(), 960);
    let height = dimension(args.next(), 600);

    let library = Library::open(Path::new(&plugin), "WLX").map_err(|_| LOAD_ERROR)?;
    let gtk;
    let toolkit = if unsafe { library.symbol::<Widget>(c"gtk_init_check") }.is_some() {
        &library
    } else {
        gtk = Library::open(Path::new("libgtk-x11-2.0.so.0"), "GTK")
            .or_else(|_| Library::open(Path::new("libgtk-3.so.0"), "GTK"))
            .map_err(|_| TOOLKIT_ERROR)?;
        &gtk
    };
    macro_rules! gtk_fn {
        ($name:literal, $signature:ty) => {
            toolkit.symbol::<$signature>($name).ok_or(TOOLKIT_ERROR)?
        };
    }
    // Resolve the GTK2/3 entry points in this process only. Do not initialize
    // the toolkit in the browser process or pass native widgets across GTK ABIs.
    unsafe {
        let init = gtk_fn!(
            c"gtk_init_check",
            unsafe extern "C" fn(*mut c_int, *mut *mut *mut c_char) -> c_int
        );
        let container = gtk_fn!(
            c"gtk_vbox_new",
            unsafe extern "C" fn(c_int, c_int) -> Widget
        );
        let add = gtk_fn!(c"gtk_container_add", unsafe extern "C" fn(Widget, Widget));
        let size = gtk_fn!(
            c"gtk_window_set_default_size",
            unsafe extern "C" fn(Widget, c_int, c_int)
        );
        let show = gtk_fn!(c"gtk_widget_show_all", unsafe extern "C" fn(Widget));
        let destroy = gtk_fn!(c"gtk_widget_destroy", unsafe extern "C" fn(Widget));
        let parent = gtk_fn!(
            c"gtk_widget_get_parent",
            unsafe extern "C" fn(Widget) -> Widget
        );
        let pending = gtk_fn!(c"gtk_events_pending", unsafe extern "C" fn() -> c_int);
        let iterate = gtk_fn!(
            c"gtk_main_iteration_do",
            unsafe extern "C" fn(c_int) -> c_int
        );
        if init(ptr::null_mut(), ptr::null_mut()) == 0 {
            return Err(TOOLKIT_ERROR);
        }
        let (window, content, mut capture) = if interactive {
            let window = gtk_fn!(c"gtk_window_new", unsafe extern "C" fn(c_int) -> Widget)(0);
            if window.is_null() {
                return Err(TOOLKIT_ERROR);
            }
            let connect = gtk_fn!(
                c"g_signal_connect_data",
                unsafe extern "C" fn(
                    Widget,
                    *const c_char,
                    DeleteEvent,
                    Widget,
                    Widget,
                    c_int,
                ) -> usize
            );
            connect(
                window,
                c"delete-event".as_ptr(),
                close_window,
                ptr::null_mut(),
                ptr::null_mut(),
                0,
            );
            let title = CString::new(format!(
                "WLX · {}",
                Path::new(&file)
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
            ))
            .map_err(|_| FILE_ERROR)?;
            gtk_fn!(
                c"gtk_window_set_title",
                unsafe extern "C" fn(Widget, *const c_char)
            )(window, title.as_ptr());
            (window, window, None)
        } else {
            let (window, content, snapshot) = match native_panel(toolkit) {
                Some(panel) => panel,
                None => {
                    let snapshot = gtk_fn!(
                        c"gtk_offscreen_window_get_pixbuf",
                        unsafe extern "C" fn(Widget) -> Widget
                    );
                    let window = gtk_fn!(
                        c"gtk_offscreen_window_new",
                        unsafe extern "C" fn() -> Widget
                    )();
                    if window.is_null() {
                        return Err(TOOLKIT_ERROR);
                    }
                    let read: Snapshot = Box::new(move || Ok(snapshot(window)));
                    (window, window, read)
                }
            };
            let capture = Capture::new(toolkit, snapshot).ok_or(TOOLKIT_ERROR)?;
            (window, content, Some(capture))
        };
        let host = container(0, 0);
        add(content, host);
        size(window, width, height);
        show(window);

        let mut params = Params {
            size: std::mem::size_of::<Params>() as c_int,
            low: 0,
            high: 2,
            ini: [0; 260],
        };
        if ini.len() >= params.ini.len() {
            return Err(LOAD_ERROR);
        }
        for (to, &byte) in params.ini.iter_mut().zip(ini.as_bytes()) {
            *to = byte as c_char;
        }
        if let Some(set) = library.symbol::<SetParams>(c"ListSetDefaultParams") {
            set(&mut params);
        }

        let meta = fs::symlink_metadata(&file).map_err(|_| FILE_ERROR)?;
        let actual = format!(
            "{}:{}:{}:{}",
            meta.dev(),
            meta.ino(),
            meta.ctime(),
            meta.ctime_nsec()
        );
        if !meta.is_file() || identity.to_str() != Some(actual.as_str()) {
            return Err(FILE_ERROR);
        }
        // lcp_wraptext | lcp_fittowindow | lcp_center, lcp_forceshow on explicit selection.
        let flags = 1 | 2 | 64 | if manual { 16 } else { 0 };
        let view = if let (Some(load), Some(name)) =
            (library.symbol::<LoadWide>(c"ListLoadW"), file.to_str())
        {
            let mut path: Vec<_> = name.encode_utf16().chain([0]).collect();
            load(host, path.as_mut_ptr(), flags)
        } else {
            let load = library.symbol::<Load>(c"ListLoad").ok_or(LOAD_ERROR)?;
            let mut path = CString::new(file.as_bytes())
                .map_err(|_| FILE_ERROR)?
                .into_bytes_with_nul();
            load(host, path.as_mut_ptr().cast(), flags)
        };
        if view.is_null() {
            return Err(LOAD_ERROR);
        }
        let close = library.symbol::<Close>(c"ListCloseWindow");
        if view != host && parent(view).is_null() {
            add(host, view);
        }
        show(window);
        if interactive {
            message(stream, INTERACTIVE).map_err(|_| CLOSED)?;
        }

        // Allow the first GTK layout and paint cycle before taking a snapshot.
        let mut next_update = Instant::now() + Duration::from_millis(40);
        let mut heartbeat = next_update + Duration::from_secs(1);
        let outcome = loop {
            for _ in 0..64 {
                if pending() == 0 {
                    break;
                }
                iterate(0);
            }
            if CLOSING.load(Ordering::Relaxed) {
                break Ok(());
            }
            if let Some(capture) = capture.as_mut() {
                if Instant::now() >= next_update {
                    if let Err(code) = capture.update(stream) {
                        break Err(code);
                    }
                    next_update = Instant::now() + Duration::from_millis(150);
                }
            }
            if Instant::now() >= heartbeat {
                if message(stream, PULSE).is_err() {
                    break Ok(());
                }
                heartbeat = Instant::now() + Duration::from_secs(1);
            }
            let mut command = [0_u8; 1];
            match stream.read(&mut command) {
                Ok(0) => break Ok(()),
                Ok(_) if command[0] == STOP => break Ok(()),
                Ok(_) => {}
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::TimedOut
                            | io::ErrorKind::WouldBlock
                            | io::ErrorKind::Interrupted
                    ) => {}
                Err(_) => break Ok(()),
            }
        };
        if let Some(close) = close {
            close(view);
        }
        destroy(window);
        outcome
    }
}

fn main() {
    // The parent supplies a duplex Unix socket as descriptor 0. Plugins may
    // write arbitrary diagnostics to stdout and stderr without corrupting it.
    let mut stream = unsafe { UnixStream::from_raw_fd(0) };
    if stream
        .set_read_timeout(Some(Duration::from_millis(12)))
        .is_err()
        || stream
            .set_write_timeout(Some(Duration::from_secs(3)))
            .is_err()
    {
        return;
    }
    let result = run(&mut stream);
    let _ = message(&mut stream, result.err().unwrap_or(CLOSED));
}
