use std::{
    fmt,
    fs::{self, File},
    io::{self, Cursor, Read},
    os::{
        fd::AsRawFd,
        unix::{ffi::OsStrExt, fs::MetadataExt},
    },
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

use gtk::{gdk, glib, prelude::*};
use image::{DynamicImage, ImageDecoder, ImageError, ImageFormat, ImageReader, Limits, RgbaImage};
use rustix::fs::{Mode, OFlags, open};
use sha2::{Digest, Sha256};

use crate::files::FileIdentity;

const TEXT_LIMIT: usize = 128 * 1024;
const MAX_LINE_BYTES: usize = 4 * 1024;
const MAX_LINES: usize = 2048;
const IMAGE_LIMIT: usize = 16 * 1024 * 1024;
const MAX_SIDE: u32 = 8192;
const MAX_PIXELS: u64 = 16 * 1024 * 1024;
const THUMBNAIL_SIDE: u32 = 1280;
const THUMBNAIL_CACHE_MAX_BYTES: u64 = 512 * 1024 * 1024;
const THUMBNAIL_CACHE_MAX_FILES: usize = 512;

// A downloaded/extracted file lives as long as its viewer or WLX worker.
pub struct Document {
    pub path: PathBuf,
    pub identity: FileIdentity,
    pub temporary: Option<tempfile::TempDir>,
}

pub enum Content {
    Empty,
    Text {
        text: String,
        truncated: bool,
    },
    Image {
        pixels: RgbaImage,
        dimensions: (u32, u32),
    },
}

pub fn is_image_path(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "jpg" | "jpeg" | "png" | "gif" | "webp"
            )
        })
}

/// Decode a local image into a small, cover-sized RGBA preview for a file row.
/// The source file is pinned and checked exactly like the large preview.
pub fn thumbnail(
    path: &Path,
    expected: FileIdentity,
    width: u32,
    height: u32,
) -> Result<RgbaImage, Error> {
    match read(path, expected)? {
        Content::Image { pixels, .. } => Ok(DynamicImage::ImageRgba8(pixels)
            .thumbnail(width.max(1), height.max(1))
            .into_rgba8()),
        _ => Err(Error::Unsupported),
    }
}

fn thumbnail_cache_dir() -> PathBuf {
    glib::user_cache_dir().join("ar4yCommander/thumbnails")
}

/// Decode a thumbnail from the on-disk cache when the source and requested
/// dimensions still match. Cache I/O is best-effort: inability to use the
/// cache never prevents an otherwise valid thumbnail from being shown.
pub fn cached_thumbnail(
    path: &Path,
    expected: FileIdentity,
    width: u32,
    height: u32,
) -> Result<RgbaImage, Error> {
    cached_thumbnail_in(path, expected, width, height, &thumbnail_cache_dir())
}

fn cached_thumbnail_in(
    path: &Path,
    expected: FileIdentity,
    width: u32,
    height: u32,
    dir: &Path,
) -> Result<RgbaImage, Error> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_file() || FileIdentity::from_metadata(&metadata) != expected {
        return Err(Error::Changed);
    }
    let key = thumbnail_cache_key(path, expected, &metadata, width, height);
    let cache_path = dir.join(format!("{key}.png"));
    let cached = (|| -> io::Result<Vec<u8>> {
        let file = crate::file_commands::regular(&cache_path)?;
        let mut bytes = Vec::new();
        file.take(IMAGE_LIMIT as u64 + 1).read_to_end(&mut bytes)?;
        Ok(bytes)
    })();
    if let Ok(bytes) = cached {
        if bytes.len() <= IMAGE_LIMIT
            && let Some(pixels) = decode_cached_thumbnail(&bytes, width, height)
        {
            // The file may have changed while the cache entry was being read.
            if expected.verify(path).is_err() {
                return Err(Error::Changed);
            }
            return Ok(pixels);
        }
    }

    let pixels = thumbnail(path, expected, width, height)?;
    if fs::create_dir_all(dir).is_ok() {
        if let Ok(mut temp) = tempfile::NamedTempFile::new_in(dir) {
            if pixels
                .write_to(temp.as_file_mut(), ImageFormat::Png)
                .is_ok()
            {
                let _ = std::io::Write::flush(temp.as_file_mut());
                let _ = temp.persist(&cache_path);
            }
        }
        let _ = enforce_cache_limit(dir, THUMBNAIL_CACHE_MAX_BYTES, THUMBNAIL_CACHE_MAX_FILES);
    }
    Ok(pixels)
}

fn thumbnail_cache_key(
    path: &Path,
    expected: FileIdentity,
    metadata: &fs::Metadata,
    width: u32,
    height: u32,
) -> String {
    let mut hasher = Sha256::new();
    let path_bytes = path.as_os_str().as_bytes();
    hasher.update((path_bytes.len() as u64).to_le_bytes());
    hasher.update(path_bytes);
    let (device, inode, seconds, nanos) = expected.record();
    for value in [device, inode] {
        hasher.update(value.to_le_bytes());
    }
    for value in [seconds as u64, nanos as u64] {
        hasher.update(value.to_le_bytes());
    }
    hasher.update(metadata.len().to_le_bytes());
    hasher.update(metadata.mtime().to_le_bytes());
    hasher.update(metadata.mtime_nsec().to_le_bytes());
    hasher.update(width.to_le_bytes());
    hasher.update(height.to_le_bytes());
    let digest = hasher.finalize();
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut key = String::with_capacity(64);
    for byte in digest {
        key.push(HEX[(byte >> 4) as usize] as char);
        key.push(HEX[(byte & 0x0f) as usize] as char);
    }
    key
}

fn decode_cached_thumbnail(bytes: &[u8], width: u32, height: u32) -> Option<RgbaImage> {
    let width = width.max(1);
    let height = height.max(1);
    let mut reader = ImageReader::with_format(Cursor::new(bytes), ImageFormat::Png);
    let mut limits = Limits::default();
    limits.max_image_width = Some(width.min(THUMBNAIL_SIDE));
    limits.max_image_height = Some(height.min(THUMBNAIL_SIDE));
    reader.limits(limits);
    let image = reader.decode().ok()?;
    (image.width() <= width && image.height() <= height).then(|| image.into_rgba8())
}

fn enforce_cache_limit(dir: &Path, max_bytes: u64, max_files: usize) -> io::Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let mut files = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|extension| extension.to_str()) != Some("png") {
            continue;
        }
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        files.push((
            metadata.modified().unwrap_or(UNIX_EPOCH),
            path,
            metadata.len(),
        ));
    }
    let mut count = files.len();
    let mut bytes = files
        .iter()
        .fold(0u64, |total, (_, _, size)| total.saturating_add(*size));
    if count <= max_files && bytes <= max_bytes {
        return Ok(());
    }
    files.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
    for (_, path, size) in files {
        if count <= max_files && bytes <= max_bytes {
            break;
        }
        if fs::remove_file(&path).is_ok() {
            count -= 1;
            bytes = bytes.saturating_sub(size);
        }
    }
    Ok(())
}

/// Convert decoded pixels into a GTK texture without copying the pixel buffer.
pub fn texture(pixels: RgbaImage) -> gdk::Texture {
    let (width, height) = pixels.dimensions();
    let bytes = glib::Bytes::from_owned(pixels.into_raw());
    gdk::MemoryTexture::new(
        width as i32,
        height as i32,
        gdk::MemoryFormat::R8g8b8a8,
        &bytes,
        4 * width as usize,
    )
    .upcast()
}

#[derive(Debug)]
pub enum Error {
    Read(io::Error),
    Changed,
    Unsupported,
    ImageLimit,
    InvalidImage,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(error) => write!(
                f,
                "{}",
                crate::trf!("Не удалось прочитать файл: {error}", error = error)
            ),
            Self::Changed => f.write_str(crate::tr!(
                "Файл изменился. Обновите панель и выберите его заново."
            )),
            Self::Unsupported => f.write_str(crate::tr!(
                "Доступны текст UTF-8 и изображения PNG, JPEG, GIF и WebP."
            )),
            Self::ImageLimit => {
                f.write_str(crate::tr!("Изображение слишком большое для предпросмотра."))
            }
            Self::InvalidImage => f.write_str(crate::tr!("Не удалось прочитать изображение.")),
        }
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Read(error)
    }
}

pub fn read(path: &Path, expected: FileIdentity) -> Result<Content, Error> {
    read_with_limit(path, expected, THUMBNAIL_SIDE)
}

pub fn read_document(file: &Document) -> Result<Content, Error> {
    read_with_limit(&file.path, file.identity, MAX_SIDE)
}

fn read_with_limit(path: &Path, expected: FileIdentity, max_side: u32) -> Result<Content, Error> {
    // Pin the selected inode without opening it for I/O. A file replaced with a
    // symlink, FIFO or device cannot redirect the automatic read.
    let pinned = File::from(
        open(
            path,
            OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(io::Error::from)?,
    );
    let metadata = pinned.metadata()?;
    if !metadata.is_file() || FileIdentity::from_metadata(&metadata) != expected {
        return Err(Error::Changed);
    }
    let mut file = File::from(
        open(
            format!("/proc/self/fd/{}", pinned.as_raw_fd()).as_str(),
            OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(io::Error::from)?,
    );
    let mut bytes = Vec::new();
    file.by_ref()
        .take((TEXT_LIMIT + 1) as u64)
        .read_to_end(&mut bytes)?;
    let format = image::guess_format(&bytes).ok().filter(|format| {
        matches!(
            format,
            ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::Gif | ImageFormat::WebP
        )
    });
    let content = if let Some(format) = format {
        if metadata.len() > IMAGE_LIMIT as u64 {
            return Err(Error::ImageLimit);
        }
        file.take((IMAGE_LIMIT + 1 - bytes.len()) as u64)
            .read_to_end(&mut bytes)?;
        if bytes.len() > IMAGE_LIMIT {
            return Err(Error::ImageLimit);
        }
        picture(&bytes, format, max_side)
    } else {
        text(bytes)
    };
    if expected.verify(path).is_err() {
        return Err(Error::Changed);
    }
    content
}

fn text(mut bytes: Vec<u8>) -> Result<Content, Error> {
    let truncated = bytes.len() > TEXT_LIMIT;
    bytes.truncate(TEXT_LIMIT);
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
    let text = match std::str::from_utf8(bytes) {
        Ok(text) => text,
        Err(error) if truncated && error.error_len().is_none() => {
            std::str::from_utf8(&bytes[..error.valid_up_to()]).map_err(|_| Error::Unsupported)?
        }
        Err(_) => return Err(Error::Unsupported),
    };
    if text
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\t' | '\n' | '\r'))
    {
        return Err(Error::Unsupported);
    }
    if text.is_empty() {
        return Ok(Content::Empty);
    }
    let mut text = if text.contains('\r') {
        text.replace("\r\n", "\n").replace('\r', "\n")
    } else {
        text.to_owned()
    };
    // Bound GTK's layout work as well as the file read. A single huge
    // paragraph or a run of empty lines can otherwise stall the UI.
    let mut end = 0;
    for line in text.split_inclusive('\n').take(MAX_LINES) {
        if line.strip_suffix('\n').unwrap_or(line).len() > MAX_LINE_BYTES {
            end += MAX_LINE_BYTES;
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            break;
        }
        end += line.len();
    }
    let truncated = truncated || end < text.len();
    text.truncate(end);
    Ok(Content::Text { text, truncated })
}

fn image_error(error: ImageError) -> Error {
    match error {
        ImageError::Limits(_) => Error::ImageLimit,
        _ => Error::InvalidImage,
    }
}

fn picture(data: &[u8], format: ImageFormat, max_side: u32) -> Result<Content, Error> {
    let mut reader = ImageReader::with_format(Cursor::new(data), format);
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SIDE);
    limits.max_image_height = Some(MAX_SIDE);
    reader.limits(limits);
    let decoder = reader.into_decoder().map_err(image_error)?;
    let dimensions = decoder.dimensions();
    let (width, height) = dimensions;
    if width == 0 || height == 0 {
        return Err(Error::InvalidImage);
    }
    if u64::from(width) * u64::from(height) > MAX_PIXELS {
        return Err(Error::ImageLimit);
    }
    // Decode only a still image, also for animated formats.
    let image = DynamicImage::from_decoder(decoder).map_err(image_error)?;
    let pixels = if width.max(height) > max_side {
        image.thumbnail(max_side, max_side)
    } else {
        image
    }
    .into_rgba8();
    Ok(Content::Image { pixels, dimensions })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn text_handles_bom_crlf_and_a_split_utf8_character() {
        let data = b"\xef\xbb\xbfresult\r\ntext\r".to_vec();
        assert!(matches!(
            text(data),
            Ok(Content::Text { text, truncated: false }) if text == "result\ntext\n"
        ));
        let mut data = vec![b'a'; TEXT_LIMIT - 1];
        for offset in (79..data.len()).step_by(80) {
            data[offset] = b'\n';
        }
        data.extend("я".as_bytes());
        assert!(matches!(
            text(data),
            Ok(Content::Text { text, truncated: true }) if text.len() == TEXT_LIMIT - 1
        ));
    }

    #[test]
    fn bounds_long_lines_and_the_number_of_paragraphs_for_layout() {
        let prefix = format!("first\n{}", "a".repeat(MAX_LINE_BYTES - 1));
        let data = format!("{prefix}я\nlast\n").into_bytes();
        assert!(matches!(
            text(data),
            Ok(Content::Text { text, truncated: true }) if text == prefix
        ));
        assert!(matches!(
            text(vec![b'\n'; MAX_LINES + 1]),
            Ok(Content::Text { text, truncated: true }) if text.len() == MAX_LINES
        ));
    }

    #[test]
    fn binary_and_invalid_utf8_are_not_rendered_as_text() {
        for data in [&b"one\0two"[..], b"\xff", b"\xe2\x82"] {
            assert!(matches!(text(data.to_vec()), Err(Error::Unsupported)));
        }
        assert!(matches!(text(Vec::new()), Ok(Content::Empty)));
    }

    #[test]
    fn detects_and_scales_a_png_by_content_not_extension() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("without-image-extension");
        RgbaImage::from_pixel(2048, 32, image::Rgba([1, 2, 3, 255]))
            .save_with_format(&path, ImageFormat::Png)
            .unwrap();
        let expected = FileIdentity::from_path(&path).unwrap();
        assert!(matches!(
            read(&path, expected),
            Ok(Content::Image { pixels, dimensions: (2048, 32) })
                if pixels.dimensions() == (1280, 20) && pixels[(0, 0)] == image::Rgba([1, 2, 3, 255])
        ));
    }

    #[test]
    fn reads_jpeg_gif_and_webp_by_signature() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("picture.dat");
        for format in [ImageFormat::Jpeg, ImageFormat::Gif, ImageFormat::WebP] {
            DynamicImage::new_rgb8(12, 9)
                .save_with_format(&path, format)
                .unwrap();
            let expected = FileIdentity::from_path(&path).unwrap();
            assert!(
                matches!(
                    read(&path, expected),
                    Ok(Content::Image { pixels, dimensions: (12, 9) })
                        if pixels.dimensions() == (12, 9)
                ),
                "{format:?}"
            );
        }
    }

    #[test]
    fn rejects_oversized_and_damaged_images() {
        let mut data = Cursor::new(Vec::new());
        DynamicImage::new_rgb8(MAX_SIDE + 1, 1)
            .write_to(&mut data, ImageFormat::Png)
            .unwrap();
        assert!(matches!(
            picture(data.get_ref(), ImageFormat::Png, THUMBNAIL_SIDE),
            Err(Error::ImageLimit)
        ));
        assert!(matches!(
            picture(b"\x89PNG\r\n\x1a\n", ImageFormat::Png, THUMBNAIL_SIDE),
            Err(Error::InvalidImage)
        ));
    }

    fn write_picture(path: &Path, color: [u8; 4]) {
        RgbaImage::from_pixel(32, 24, image::Rgba(color))
            .save_with_format(path, ImageFormat::Png)
            .unwrap();
    }

    #[test]
    fn disk_thumbnail_cache_hits_and_recovers_from_corruption() {
        let source = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let path = source.path().join("picture.png");
        write_picture(&path, [10, 20, 30, 255]);
        let expected = FileIdentity::from_path(&path).unwrap();

        let first = cached_thumbnail_in(&path, expected, 128, 96, cache.path()).unwrap();
        assert_eq!(first.dimensions(), (128, 96));
        let entries: Vec<_> = fs::read_dir(cache.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(entries.len(), 1);
        let second = cached_thumbnail_in(&path, expected, 128, 96, cache.path()).unwrap();
        assert_eq!(first, second);
        assert_eq!(fs::read_dir(cache.path()).unwrap().count(), 1);

        fs::write(&entries[0], b"damaged cache entry").unwrap();
        let recovered = cached_thumbnail_in(&path, expected, 128, 96, cache.path()).unwrap();
        assert_eq!(recovered, first);
        assert!(
            fs::read(&entries[0])
                .unwrap()
                .starts_with(b"\x89PNG\r\n\x1a\n")
        );
    }

    #[test]
    fn disk_thumbnail_cache_invalidates_when_source_changes() {
        let source = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let path = source.path().join("picture.png");
        write_picture(&path, [200, 0, 0, 255]);
        let expected = FileIdentity::from_path(&path).unwrap();
        let red = cached_thumbnail_in(&path, expected, 32, 24, cache.path()).unwrap();

        std::thread::sleep(std::time::Duration::from_millis(20));
        write_picture(&path, [0, 0, 200, 255]);
        let changed = FileIdentity::from_path(&path).unwrap();
        assert!(matches!(
            cached_thumbnail_in(&path, expected, 32, 24, cache.path()),
            Err(Error::Changed)
        ));
        let blue = cached_thumbnail_in(&path, changed, 32, 24, cache.path()).unwrap();
        assert_ne!(red, blue);
        assert_eq!(blue[(0, 0)], image::Rgba([0, 0, 200, 255]));
        assert_eq!(fs::read_dir(cache.path()).unwrap().count(), 2);
    }

    #[test]
    fn disk_thumbnail_cache_does_not_store_damaged_images() {
        let source = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let path = source.path().join("broken.png");
        fs::write(&path, b"\x89PNG\r\n\x1a\n").unwrap();
        let expected = FileIdentity::from_path(&path).unwrap();
        assert!(cached_thumbnail_in(&path, expected, 128, 96, cache.path()).is_err());
        assert_eq!(fs::read_dir(cache.path()).unwrap().count(), 0);
    }

    #[test]
    fn disk_thumbnail_cache_enforces_file_count_and_byte_limits() {
        let cache = tempfile::tempdir().unwrap();
        for (name, data) in [("a.png", b"aaa"), ("b.png", b"bbb"), ("c.png", b"ccc")] {
            fs::write(cache.path().join(name), data).unwrap();
        }
        enforce_cache_limit(cache.path(), 1024, 2).unwrap();
        assert_eq!(fs::read_dir(cache.path()).unwrap().count(), 2);
        enforce_cache_limit(cache.path(), 2, 10).unwrap();
        assert_eq!(fs::read_dir(cache.path()).unwrap().count(), 0);
    }

    #[test]
    fn rejects_replacement_paths_and_does_not_follow_links() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chosen");
        let replacement = dir.path().join("replacement");
        fs::write(&path, b"selected").unwrap();
        let expected = FileIdentity::from_path(&path).unwrap();
        fs::write(&replacement, b"wrong").unwrap();
        fs::rename(&replacement, &path).unwrap();
        assert!(matches!(read(&path, expected), Err(Error::Changed)));
        std::os::unix::fs::symlink(&path, &replacement).unwrap();
        let link_id = FileIdentity::from_path(&replacement).unwrap();
        assert!(matches!(read(&replacement, link_id), Err(Error::Changed)));

        let pipe = dir.path().join("pipe");
        rustix::fs::mknodat(
            rustix::fs::CWD,
            &pipe,
            rustix::fs::FileType::Fifo,
            Mode::RUSR,
            0,
        )
        .unwrap();
        let pipe_id = FileIdentity::from_path(&pipe).unwrap();
        assert!(matches!(read(&pipe, pipe_id), Err(Error::Changed)));
    }
}
