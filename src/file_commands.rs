use std::{
    collections::HashSet,
    ffi::OsString,
    fs::{self, File},
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write},
    os::fd::AsFd,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use gtk::glib::{Checksum, ChecksumType};

use crate::files;

pub type Selected = (PathBuf, files::FileIdentity);

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

pub fn name(text: &str) -> io::Result<&str> {
    if text.trim().is_empty() || matches!(text, "." | "..") || text.contains(['/', '\0']) {
        return Err(invalid("Введите одно имя без пути."));
    }
    Ok(text)
}

fn filename(path: &Path) -> &std::ffi::OsStr {
    path.file_name().unwrap_or_default()
}

pub fn rename(selected: &[Selected], text: &str, batch: bool) -> io::Result<String> {
    let text = name(text)?;
    let mut changes = Vec::new();
    for (index, (path, identity)) in selected.iter().enumerate() {
        identity.verify(path)?;
        let target = if batch {
            let mut basename = OsString::from(format!("{text}{:03}", index + 1));
            if let Some(ext) = path.extension() {
                basename.push(".");
                basename.push(ext);
            }
            path.with_file_name(basename)
        } else {
            path.with_file_name(text)
        };
        if target != *path {
            match fs::symlink_metadata(&target) {
                Ok(_) => return Err(io::ErrorKind::AlreadyExists.into()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => (),
                Err(error) => return Err(error),
            }
            changes.push((path, identity, target));
        }
    }
    for (index, (source, identity, target)) in changes.iter().enumerate() {
        if let Err(error) = identity
            .verify(source)
            .and_then(|()| files::publish(source, target))
        {
            return Err(io::Error::other(format!(
                "Переименовано {index} из {}. {error}",
                changes.len()
            )));
        }
    }
    Ok(format!("Переименовано: {}", changes.len()))
}

pub struct RenameRule {
    pub mask: String,
    pub find: String,
    pub replacement: String,
    pub regex: bool,
    pub start: u32,
    pub digits: usize,
}

fn render_name(rule: &RenameRule, path: &Path, number: u32) -> io::Result<String> {
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or_else(|| invalid("Маски поддерживают только имена в UTF-8."))?;
    let extension = path.extension().and_then(|s| s.to_str()).unwrap_or("");
    let counter = format!("{number:0width$}", width = rule.digits.min(10));
    let mut rendered = String::new();
    // Substitute only tokens in the mask, never tokens that were part of a file name.
    let mut rest = rule.mask.as_str();
    while let Some(index) = rest.find('[') {
        rendered.push_str(&rest[..index]);
        rest = &rest[index..];
        if let Some(value) = rest.strip_prefix("[N]") {
            rendered.push_str(stem);
            rest = value;
        } else if let Some(value) = rest.strip_prefix("[E]") {
            if !extension.is_empty() {
                rendered.push('.');
                rendered.push_str(extension);
            }
            rest = value;
        } else if let Some(value) = rest.strip_prefix("[C]") {
            rendered.push_str(&counter);
            rest = value;
        } else {
            rendered.push('[');
            rest = &rest[1..];
        }
    }
    rendered.push_str(rest);
    Ok(rendered)
}

pub fn rename_plan(selected: &[Selected], rule: &RenameRule) -> io::Result<Vec<PathBuf>> {
    let regex = if rule.regex && !rule.find.is_empty() {
        Some(
            regex::RegexBuilder::new(&rule.find)
                .size_limit(1024 * 1024)
                .build()
                .map_err(|e| invalid(&format!("Некорректное регулярное выражение: {e}")))?,
        )
    } else {
        None
    };
    let mut names = HashSet::new();
    selected
        .iter()
        .enumerate()
        .map(|(index, (source, identity))| {
            let number = u32::try_from(index)
                .ok()
                .and_then(|index| rule.start.checked_add(index))
                .ok_or_else(|| invalid("Слишком большой номер в счётчике."))?;
            if filename(source).to_str().is_none() {
                return Err(invalid("Маски поддерживают только имена в UTF-8."));
            }
            let rendered = render_name(rule, source, number)?;
            // Reject exceptionally large expansions before allocating the replacement.
            if rendered.len() > 4096 || rule.replacement.len() > 1024 {
                return Err(invalid("Новое имя слишком длинное."));
            }
            let new_name = if let Some(regex) = &regex {
                regex
                    .replace_all(&rendered, rule.replacement.as_str())
                    .into_owned()
            } else if !rule.find.is_empty() {
                rendered.replace(&rule.find, &rule.replacement)
            } else {
                rendered
            };
            name(&new_name)?;
            if new_name.len() > 255 {
                return Err(invalid("Новое имя длиннее 255 байт."));
            }
            let target = source.with_file_name(new_name);
            if !names.insert(target.clone()) {
                return Err(invalid(&format!(
                    "Имена повторяются: {}",
                    files::display(filename(&target))
                )));
            }
            identity.verify(source)?;
            if target != *source {
                match fs::symlink_metadata(&target) {
                    Ok(_) => {
                        return Err(io::Error::new(
                            io::ErrorKind::AlreadyExists,
                            format!("Имя уже занято: {}", files::display(filename(&target))),
                        ));
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                    Err(e) => return Err(e),
                }
            }
            Ok(target)
        })
        .collect()
}

pub fn apply_rename_plan(selected: &[Selected], rule: &RenameRule) -> io::Result<String> {
    let targets = rename_plan(selected, rule)?;
    let mut changed = 0;
    for ((source, identity), target) in selected.iter().zip(targets) {
        if *source != target {
            identity
                .verify(source)
                .and_then(|()| files::publish(source, &target))
                .map_err(|e| io::Error::other(format!("Переименовано {changed}: {e}")))?;
            changed += 1;
        }
    }
    Ok(format!("Переименовано: {changed}"))
}

#[cfg(test)]
#[test]
fn rename_masks_apply_regex_counter_and_recheck_the_preview() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let (first, second) = (
        root.path().join("IMG-12.jpg"),
        root.path().join("IMG-14.png"),
    );
    fs::write(&first, b"one")?;
    fs::write(&second, b"two")?;
    let items = [(&first, b"one"), (&second, b"two")]
        .map(|(path, _)| (path.clone(), files::FileIdentity::from_path(path).unwrap()));
    let mut rule = RenameRule {
        mask: "[C]-[N][E]".into(),
        find: "IMG-([0-9]+)".into(),
        replacement: "фото-$1".into(),
        regex: true,
        start: 3,
        digits: 2,
    };
    let preview = rename_plan(&items, &rule)?;
    assert_eq!(
        preview,
        [
            root.path().join("03-фото-12.jpg"),
            root.path().join("04-фото-14.png")
        ]
    );
    fs::write(&preview[1], b"occupant")?;
    assert!(apply_rename_plan(&items, &rule).is_err());
    assert_eq!(fs::read(&first)?, b"one");
    assert_eq!(fs::read(&second)?, b"two");
    fs::remove_file(&preview[1])?;
    apply_rename_plan(&items, &rule)?;
    assert_eq!(fs::read(&preview[0])?, b"one");
    assert_eq!(fs::read(&preview[1])?, b"two");
    rule.mask = "../[N]".into();
    assert!(
        rename_plan(
            &[(
                preview[0].clone(),
                files::FileIdentity::from_path(&preview[0])?
            )],
            &rule
        )
        .is_err()
    );
    Ok(())
}

pub fn shortcut(source: &Path, target: &Path) -> io::Result<String> {
    std::os::unix::fs::symlink(source, target)?;
    Ok("Символическая ссылка создана.".into())
}

pub(crate) fn regular(path: &Path) -> io::Result<File> {
    regular_at(rustix::fs::CWD, path)
}

fn regular_at(dir: impl AsFd, path: &Path) -> io::Result<File> {
    use rustix::fs::{Mode, OFlags, openat};
    let file = File::from(openat(
        dir,
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    if !file.metadata()?.is_file() {
        return Err(invalid("Выберите обычный файл."));
    }
    Ok(file)
}

fn private_dir(parent: &Path) -> io::Result<tempfile::TempDir> {
    use std::os::unix::fs::PermissionsExt;
    tempfile::Builder::new()
        .prefix(".ar4y-command-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(parent)
}

fn run(command: &mut Command, program: &str, allow_one: bool) -> io::Result<bool> {
    let mut errors = tempfile::tempfile()?;
    let status = command
        .stdin(Stdio::null())
        .stderr(errors.try_clone()?)
        .status()
        .map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                return io::Error::new(error.kind(), format!("Утилита {program} недоступна."));
            }
            error
        })?;
    match (status.code(), allow_one) {
        (Some(0), _) => Ok(true),
        (Some(1), true) => Ok(false),
        _ => {
            use std::io::Seek;
            errors.rewind()?;
            let mut bytes = Vec::new();
            errors.take(4096).read_to_end(&mut bytes)?;
            Err(io::Error::other(format!(
                "{program}: {status}\n{}",
                files::display(std::ffi::OsStr::from_bytes(&bytes))
            )))
        }
    }
}

use std::os::unix::ffi::OsStrExt;

pub fn pack(parent: &Path, selected: &[Selected], target: &Path) -> io::Result<String> {
    if target
        .extension()
        .is_some_and(|suffix| suffix.as_bytes().eq_ignore_ascii_case(b"zip"))
    {
        crate::archive::pack_zip(selected, target)?;
        return Ok("ZIP-архив создан.".into());
    }
    if !target.as_os_str().as_bytes().ends_with(b".tar.gz") {
        return Err(invalid(
            "Имя архива должно заканчиваться на .tar.gz или .zip.",
        ));
    }
    let dest = target
        .parent()
        .ok_or_else(|| invalid("Укажите папку назначения."))?;
    let canonical_dest = dest.canonicalize()?;
    for (path, _) in selected {
        if fs::symlink_metadata(path)?.is_dir() && canonical_dest.starts_with(path) {
            return Err(invalid("Нельзя создать архив внутри выбранной папки."));
        }
    }
    let stage = private_dir(dest)?;
    let archive = stage.path().join("archive");
    run(
        Command::new("tar")
            .env_remove("TAR_OPTIONS")
            .args(["-czf"])
            .arg(&archive)
            .arg("-C")
            .arg(parent)
            .arg("--")
            .args(selected.iter().map(|(path, _)| filename(path)))
            .stdout(Stdio::null()),
        "tar",
        false,
    )?;
    files::publish(&archive, target)?;
    Ok("Архив создан.".into())
}

pub fn extract(source: &Path, identity: files::FileIdentity, target: &Path) -> io::Result<String> {
    crate::archive::extract(source, identity, target)?;
    Ok("Архив распакован в новую папку.".into())
}

pub fn test_archives(selected: &[Selected]) -> io::Result<String> {
    for (path, identity) in selected {
        crate::archive::verify(path, *identity)?;
    }
    Ok(format!("Проверено архивов: {}", selected.len()))
}

pub fn compare(left: &Path, right: &Path, detailed: bool) -> io::Result<String> {
    let (_left, _right) = (regular(left)?, regular(right)?);
    if !detailed {
        let same = run(
            Command::new("cmp")
                .args(["-s", "--"])
                .args([left, right])
                .stdout(Stdio::null()),
            "cmp",
            true,
        )?;
        return Ok(if same {
            "Файлы совпадают."
        } else {
            "Файлы различаются."
        }
        .into());
    }
    let mut output = tempfile::tempfile()?;
    if run(
        Command::new("diff")
            .args(["-u", "--"])
            .args([left, right])
            .stdout(output.try_clone()?),
        "diff",
        true,
    )? {
        return Ok("Файлы совпадают.".into());
    }
    use std::io::Seek;
    output.rewind()?;
    let mut data = Vec::new();
    output.take(256 * 1024 + 1).read_to_end(&mut data)?;
    let truncated = data.len() > 256 * 1024;
    data.truncate(256 * 1024);
    let mut text = String::from_utf8_lossy(&data).replace('\0', "�");
    if truncated {
        text.push_str("\n… Вывод сокращён до 256 КиБ.\n");
    }
    Ok(text)
}

pub fn print(path: &Path) -> io::Result<String> {
    let _file = regular(path)?;
    let flatpak_helper = "/app/bin/ar4ycommander-print";
    if Path::new(flatpak_helper).is_file() {
        run(
            Command::new(flatpak_helper).arg(path).stdout(Stdio::null()),
            "CUPS",
            false,
        )?;
    } else {
        run(
            Command::new("lp").arg("--").arg(path).stdout(Stdio::null()),
            "lp",
            false,
        )?;
    }
    Ok("Файл отправлен на принтер по умолчанию.".into())
}

const PARTS_MANIFEST: &str = "manifest.json";
const PARTS_VERSION: u32 = 1;
const MAX_PARTS: u64 = 999_999;
const MAX_MANIFEST_BYTES: u64 = 512;

// Version, nominal part size, original size, SHA-256 of the complete stream.
type PartManifest = (u32, u64, u64, String);

fn part_count(total: u64, size: u64) -> Option<u64> {
    (size != 0)
        .then(|| total.div_ceil(size).max(1))
        .filter(|&count| count <= MAX_PARTS)
}

fn stream_part(
    input: &mut File,
    output: &mut File,
    mut size: u64,
    buffer: &mut [u8],
    hash: &mut Checksum,
) -> io::Result<()> {
    while size != 0 {
        let chunk = size.min(buffer.len() as u64) as usize;
        let bytes = &mut buffer[..chunk];
        input.read_exact(bytes)?;
        output.write_all(bytes)?;
        hash.update(bytes);
        size -= chunk as u64;
    }
    Ok(())
}

pub fn split(path: &Path, directory: &Path, mib: &str) -> io::Result<String> {
    let size = mib
        .parse::<u64>()
        .ok()
        .and_then(|value| value.checked_mul(1024 * 1024))
        .filter(|&value| value > 0)
        .ok_or_else(|| invalid("Введите целый размер части в МиБ."))?;
    let mut input = regular(path)?;
    let before = input.metadata()?;
    let original_len = before.len();
    let parts =
        part_count(original_len, size).ok_or_else(|| invalid("Выберите больший размер части."))?;
    let destination = files::DirectoryIdentity::from_path(directory)?;
    let mut basename = filename(path).to_os_string();
    basename.push(".parts");
    let stage = private_dir(directory)?;
    let contents = stage.path().join("parts");
    fs::create_dir(&contents)?;
    let mut remaining = original_len;
    let mut buffer = vec![0; 256 * 1024];
    let mut hash = Checksum::new(ChecksumType::Sha256).expect("SHA-256 is available");
    for index in 1..=parts {
        let mut part = File::create_new(contents.join(format!("{index:06}.part")))?;
        let length = size.min(remaining);
        stream_part(&mut input, &mut part, length, &mut buffer, &mut hash)?;
        part.sync_all()?;
        remaining -= length;
    }
    files::verify_copied_file(&input, &before, original_len - remaining)?;
    files::FileIdentity::from_metadata(&before).verify(path)?;
    let manifest = File::create_new(contents.join(PARTS_MANIFEST))?;
    let sha256 = hash.string().expect("SHA-256 string").to_string();
    serde_json::to_writer(&manifest, &(PARTS_VERSION, size, original_len, sha256))?;
    manifest.sync_all()?;
    destination.verify(directory)?;
    files::publish(&contents, &directory.join(basename))?;
    Ok(format!("Частей создано: {parts}"))
}

pub fn join(directory: &Path, target: &Path) -> io::Result<String> {
    use rustix::fs::{Dir, Mode, OFlags, open};

    let source = open(
        directory,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let manifest = regular_at(&source, Path::new(PARTS_MANIFEST)).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            invalid("Нет manifest.json: нельзя подтвердить полноту старого или неполного набора .parts.")
        } else {
            error
        }
    })?;
    let bad_manifest = || invalid("Недопустимый manifest.json в наборе .parts.");
    let mut data = Vec::new();
    manifest
        .take(MAX_MANIFEST_BYTES + 1)
        .read_to_end(&mut data)?;
    if data.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(bad_manifest());
    }
    let (version, size, total, sha256): PartManifest =
        serde_json::from_slice(&data).map_err(|_| bad_manifest())?;
    if version != PARTS_VERSION
        || sha256.len() != 64
        || !sha256.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(bad_manifest());
    }
    let parts = part_count(total, size).ok_or_else(bad_manifest)?;
    let mut count = 0;
    for entry in Dir::read_from(&source)? {
        if !matches!(entry?.file_name().to_bytes(), b"." | b"..") {
            count += 1;
            if count > parts + 1 {
                break;
            }
        }
    }
    if count != parts + 1 {
        return Err(invalid(
            "Набор .parts не содержит ровно столько частей, сколько указано в manifest.json.",
        ));
    }
    let parent = target
        .parent()
        .ok_or_else(|| invalid("Укажите папку назначения."))?;
    let destination = files::DirectoryIdentity::from_path(parent)?;
    let mut output = tempfile::NamedTempFile::new_in(parent)?;
    let mut remaining = total;
    let mut buffer = vec![0; 256 * 1024];
    let mut hash = Checksum::new(ChecksumType::Sha256).expect("SHA-256 is available");
    for index in 1..=parts {
        let name = format!("{index:06}.part");
        let mut part = regular_at(&source, Path::new(&name))?;
        let before = part.metadata()?;
        let length = size.min(remaining);
        if before.len() != length {
            return Err(invalid(&format!("Неверный размер части {name}.")));
        }
        stream_part(
            &mut part,
            output.as_file_mut(),
            length,
            &mut buffer,
            &mut hash,
        )?;
        files::verify_copied_file(&part, &before, length)?;
        remaining -= length;
    }
    if !hash
        .string()
        .expect("SHA-256 string")
        .eq_ignore_ascii_case(&sha256)
    {
        return Err(invalid(
            "Контрольная сумма SHA-256 не совпала. Файл не собран.",
        ));
    }
    output.as_file().sync_all()?;
    destination.verify(parent)?;
    output.persist_noclobber(target)?;
    Ok("Файл собран.".into())
}

pub fn encode(source: &Path, target: &Path, format: &str) -> io::Result<String> {
    let _file = regular(source)?;
    let option = match format.trim().to_ascii_uppercase().as_str() {
        "MIME" | "BASE64" => "-b",
        "UUE" => "-u",
        "XXE" => "-x",
        _ => return Err(invalid("Выберите MIME, UUE или XXE.")),
    };
    let mut output = tempfile::NamedTempFile::new_in(
        target
            .parent()
            .ok_or_else(|| invalid("Укажите папку назначения."))?,
    )?;
    if option == "-b" {
        let safe_name: String = filename(source)
            .as_bytes()
            .iter()
            .map(|&byte| {
                if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.') {
                    char::from(byte)
                } else {
                    '_'
                }
            })
            .collect();
        write!(
            output,
            "MIME-Version: 1.0\nContent-Type: application/octet-stream\nContent-Disposition: attachment; filename=\"{safe_name}\"\nContent-Transfer-Encoding: base64\n\n"
        )?;
    }
    run(
        Command::new("uuenview")
            .arg(option)
            .arg(source)
            .stdout(output.as_file().try_clone()?),
        "uuenview",
        false,
    )?;
    output.persist_noclobber(target)?;
    Ok("Кодировка сохранена.".into())
}

pub fn decode(selected: &[Selected], target: &Path) -> io::Result<String> {
    let stage = private_dir(
        target
            .parent()
            .ok_or_else(|| invalid("Укажите папку назначения."))?,
    )?;
    let contents = stage.path().join("decoded");
    fs::create_dir(&contents)?;
    let mut mime_inputs = Vec::new();
    for (path, _) in selected {
        if !decode_uu_or_xx(regular(path)?, &contents)? {
            mime_inputs.push(path);
        }
    }
    if !mime_inputs.is_empty() {
        let mut output_dir = contents.as_os_str().to_os_string();
        output_dir.push("/");
        run(
            Command::new("uudeview")
                .env("TMPDIR", stage.path())
                .args(["-i", "+o", "-p"])
                .arg(output_dir)
                .args(mime_inputs)
                .stdout(Stdio::null()),
            "uudeview",
            false,
        )?;
    }
    if fs::read_dir(&contents)?.next().is_none() {
        return Err(invalid(
            "В выбранных файлах не нашли данных для декодирования.",
        ));
    }
    files::publish(&contents, target)?;
    Ok("Данные декодированы в новую папку.".into())
}

fn encoded_line(reader: &mut BufReader<File>, line: &mut Vec<u8>) -> io::Result<bool> {
    line.clear();
    let len = reader.take(1025).read_until(b'\n', line)?;
    if len == 1025 && !line.ends_with(b"\n") {
        return Err(invalid("Слишком длинная строка UUE/XXE."));
    }
    if line.ends_with(b"\n") {
        line.pop();
        if line.ends_with(b"\r") {
            line.pop();
        }
    }
    Ok(len > 0)
}

fn decode_uu_or_xx(input: File, directory: &Path) -> io::Result<bool> {
    let mut reader = BufReader::new(input);
    if !reader.fill_buf()?.starts_with(b"begin ") {
        return Ok(false);
    }
    let mut line = Vec::new();
    encoded_line(&mut reader, &mut line)?;
    let header = line.splitn(3, |&byte| byte == b' ').collect::<Vec<_>>();
    let [_, mode, basename] = header.as_slice() else {
        return Err(invalid("Повреждён заголовок UUE/XXE."));
    };
    if !(3..=4).contains(&mode.len()) || !mode.iter().all(|byte| matches!(byte, b'0'..=b'7')) {
        return Err(invalid("Повреждён заголовок UUE/XXE."));
    }
    let basename = Path::new(std::ffi::OsStr::from_bytes(basename));
    if basename.file_name() != Some(basename.as_os_str()) {
        return Err(invalid("Имя декодированного файла должно быть без пути."));
    }
    let target = directory.join(basename);
    let start = reader.stream_position()?;
    let xx = loop {
        if !encoded_line(&mut reader, &mut line)? {
            return Err(invalid("В данных UUE/XXE нет завершающей строки."));
        }
        match line.as_slice() {
            b"+" => break true,
            b"`" | b" " => break false,
            _ => (),
        }
    };
    if !encoded_line(&mut reader, &mut line)? || line != b"end" {
        return Err(invalid("В данных UUE/XXE нет завершающей строки end."));
    }
    reader.seek(SeekFrom::Start(start))?;
    let mut output = File::create_new(target)?;
    let alphabet = b"+-0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    let value = |byte: u8| {
        if xx {
            alphabet
                .iter()
                .position(|&symbol| symbol == byte)
                .map(|pos| pos as u8)
        } else {
            (b' '..=b'`').contains(&byte).then(|| (byte - b' ') & 63)
        }
        .ok_or_else(|| invalid("Недопустимый символ в UUE/XXE."))
    };
    loop {
        if !encoded_line(&mut reader, &mut line)? || line.is_empty() {
            return Err(invalid("Повреждена строка UUE/XXE."));
        }
        let count = usize::from(value(line[0])?);
        if count == 0 {
            break;
        }
        let body = &line[1..];
        if body.len() != count.div_ceil(3) * 4 {
            return Err(invalid("Длина строки UUE/XXE не совпадает с заголовком."));
        }
        let mut remaining = count;
        for group in body.chunks_exact(4) {
            let a = value(group[0])?;
            let b = value(group[1])?;
            let c = value(group[2])?;
            let d = value(group[3])?;
            let decoded = [(a << 2) | (b >> 4), (b << 4) | (c >> 2), (c << 6) | d];
            let len = remaining.min(3);
            output.write_all(&decoded[..len])?;
            remaining -= len;
        }
    }
    Ok(true)
}

fn digest(path: &Path) -> io::Result<String> {
    let mut file = regular(path)?;
    let algorithms = [ChecksumType::Md5, ChecksumType::Sha1, ChecksumType::Sha256];
    let mut checksums =
        algorithms.map(|kind| Checksum::new(kind).expect("supported GLib checksum"));
    let table: [u32; 256] = std::array::from_fn(|value| {
        (0..8).fold(value as u32, |crc, _| {
            (crc >> 1) ^ if crc & 1 == 0 { 0 } else { 0xedb8_8320 }
        })
    });
    let mut crc = !0u32;
    let mut bytes = [0; 32 * 1024];
    loop {
        let len = file.read(&mut bytes)?;
        if len == 0 {
            break;
        }
        for checksum in &mut checksums {
            checksum.update(&bytes[..len]);
        }
        for &byte in &bytes[..len] {
            crc = (crc >> 8) ^ table[((crc as u8) ^ byte) as usize];
        }
    }
    let [md5, sha1, sha256] = checksums.map(|sum| sum.string().expect("checksum string"));
    Ok(format!(
        "CRC32 {:08x}\nMD5 {md5}\nSHA1 {sha1}\nSHA256 {sha256}\n",
        !crc
    ))
}

fn sidecar(path: &Path) -> PathBuf {
    let mut basename = filename(path).to_os_string();
    basename.push(".checksums");
    path.with_file_name(basename)
}

pub enum Checksums {
    Show,
    Save,
    Verify,
}

pub fn checksums(selected: &[Selected], action: Checksums) -> io::Result<String> {
    let mut report = String::new();
    for (path, _) in selected {
        let sums = digest(path)?;
        let status = match action {
            Checksums::Show => sums,
            Checksums::Save => {
                let mut output = tempfile::NamedTempFile::new_in(
                    path.parent()
                        .ok_or_else(|| invalid("Укажите папку назначения."))?,
                )?;
                output.write_all(sums.as_bytes())?;
                output.persist_noclobber(sidecar(path))?;
                "Сохранён файл .checksums\n".into()
            }
            Checksums::Verify => {
                let mut expected = Vec::new();
                regular(&sidecar(path))?
                    .take(4096)
                    .read_to_end(&mut expected)?;
                if expected == sums.as_bytes() {
                    "Контрольные суммы совпадают\n".into()
                } else {
                    "Контрольные суммы различаются\n".into()
                }
            }
        };
        report.push_str(&format!("{}\n{status}\n", files::display(filename(path))));
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn selected(path: PathBuf) -> io::Result<Selected> {
        let identity = files::FileIdentity::from_path(&path)?;
        Ok((path, identity))
    }

    #[test]
    fn decodes_short_uu_and_xx_files() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let input = root.path().join("input");
        for (encoded, output) in [
            ("begin 644 uu.bin\n!80``\n`\nend\n", "uu.bin"),
            ("begin 644 xx.bin\n-ME++\n+\nend\n", "xx.bin"),
        ] {
            fs::write(&input, encoded)?;
            assert!(decode_uu_or_xx(regular(&input)?, root.path())?);
            assert_eq!(fs::read(root.path().join(output))?, b"a");
        }
        Ok(())
    }

    #[test]
    fn rename_collision_preserves_all_files() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let source = root.path().join("source.txt");
        let existing = root.path().join("number-001.txt");
        fs::write(&source, b"source")?;
        fs::write(&existing, b"existing")?;
        let result = rename(&[selected(source.clone())?], "number-", true);
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(source)?, b"source");
        assert_eq!(fs::read(existing)?, b"existing");
        Ok(())
    }

    #[test]
    fn archives_round_trip_without_overwriting() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let input = root.path().join("-example.txt");
        let archive = root.path().join("example.tar.gz");
        let output = root.path().join("output");
        fs::write(&input, b"archive contents")?;
        pack(root.path(), &[selected(input)?], &archive)?;
        test_archives(&[selected(archive.clone())?])?;
        extract(&archive, files::FileIdentity::from_path(&archive)?, &output)?;
        assert_eq!(fs::read(output.join("-example.txt"))?, b"archive contents");
        assert_eq!(
            extract(&archive, files::FileIdentity::from_path(&archive)?, &output)
                .unwrap_err()
                .kind(),
            io::ErrorKind::AlreadyExists
        );
        Ok(())
    }

    #[test]
    fn split_join_and_checksum_round_trip() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let source = root.path().join("input.bin");
        let joined = root.path().join("joined.bin");
        let bytes = vec![0x5a; 1024 * 1024 + 17];
        fs::write(&source, &bytes)?;
        split(&source, root.path(), "1")?;
        join(&root.path().join("input.bin.parts"), &joined)?;
        assert_eq!(fs::read(&joined)?, bytes);
        let original = [selected(source.clone())?];
        checksums(&original, Checksums::Save)?;
        assert!(checksums(&original, Checksums::Verify)?.contains("совпадают"));
        fs::write(&source, b"123456789")?;
        assert!(digest(&source)?.starts_with("CRC32 cbf43926\n"));
        assert!(checksums(&[selected(source)?], Checksums::Verify)?.contains("различаются"));
        Ok(())
    }

    #[test]
    fn join_does_not_create_output_for_missing_or_corrupt_parts() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let source = root.path().join("input.bin");
        let output = root.path().join("output");
        fs::write(&source, vec![0; 1024 * 1024 + 2])?;
        split(&source, root.path(), "1")?;
        let parts = root.path().join("input.bin.parts");
        let last = parts.join("000002.part");

        fs::remove_file(&last)?;
        assert!(join(&parts, &output).is_err());
        assert!(!output.exists());
        fs::write(&last, [0, 1])?; // Same size, different hash.
        assert!(join(&parts, &output).is_err());
        assert!(!output.exists());
        fs::write(&last, [0])?;
        assert!(join(&parts, &output).is_err());
        assert!(!output.exists());
        fs::write(&last, [0, 0])?;
        fs::remove_file(parts.join(PARTS_MANIFEST))?;
        assert!(join(&parts, &output).is_err());
        assert!(!output.exists());

        let empty = root.path().join("empty");
        fs::write(empty.as_path(), b"")?;
        split(&empty, root.path(), "1")?;
        join(&root.path().join("empty.parts"), &output)?;
        assert_eq!(fs::metadata(output)?.len(), 0);
        Ok(())
    }
}
