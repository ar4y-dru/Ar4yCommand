//! Messages over the private host socket. A frame contains tightly packed RGB(A)
//! rows. No GTK object, pixbuf handle or plugin pointer crosses the boundary.
pub const PULSE: u32 = 0;
pub const FRAME: u32 = 1;
pub const INTERACTIVE: u32 = 2;
pub const CLOSED: u32 = 3;
pub const LOAD_ERROR: u32 = 4;
pub const TOOLKIT_ERROR: u32 = 5;
pub const FILE_ERROR: u32 = 6;
pub const SIZE_ERROR: u32 = 7;
pub const STOP: u8 = 0;
pub const MAX_SIDE: u32 = 4096;
pub const MAX_PIXELS: u32 = 4_194_304;

pub fn valid(width: u32, height: u32, channels: u32) -> bool {
    (1..=MAX_SIDE).contains(&width)
        && (1..=MAX_SIDE).contains(&height)
        && width * height <= MAX_PIXELS
        && matches!(channels, 3 | 4)
}
