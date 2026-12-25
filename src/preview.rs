use std::{
    fmt,
    fs::File,
    io::{self, Cursor, Read},
    os::fd::AsRawFd,
    path::Path,
};

use gtk::{gdk, glib, prelude::*};
use image::{DynamicImage, ImageDecoder, ImageError, ImageFormat, ImageReader, Limits, RgbaImage};
use rustix::fs::{Mode, OFlags, open};

use crate::files::FileIdentity;

const TEXT_LIMIT: usize = 128 * 1024;
const MAX_LINE_BYTES: usize = 4 * 1024;
const MAX_LINES: usize = 2048;
const IMAGE_LIMIT: usize = 16 * 1024 * 1024;
const MAX_SIDE: u32 = 8192;
const MAX_PIXELS: u64 = 16 * 1024 * 1024;
const THUMBNAIL_SIDE: u32 = 1280;

pub enum Content {
    Empty,
    Text {
        // The gallery consumes images only; text previews remain covered by
        // unit tests and are kept for a future unified viewer.
        #[allow(dead_code)]
        text: String,
        #[allow(dead_code)]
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
        picture(&bytes, format)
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

fn picture(data: &[u8], format: ImageFormat) -> Result<Content, Error> {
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
    let pixels = if width.max(height) > THUMBNAIL_SIDE {
        image.thumbnail(THUMBNAIL_SIDE, THUMBNAIL_SIDE)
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
            picture(data.get_ref(), ImageFormat::Png),
            Err(Error::ImageLimit)
        ));
        assert!(matches!(
            picture(b"\x89PNG\r\n\x1a\n", ImageFormat::Png),
            Err(Error::InvalidImage)
        ));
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
