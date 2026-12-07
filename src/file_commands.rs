use std::{
    ffi::OsString,
    fs::{self, File},
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write},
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

pub fn shortcut(source: &Path, target: &Path) -> io::Result<String> {
    std::os::unix::fs::symlink(source, target)?;
    Ok("Символическая ссылка создана.".into())
}

pub(crate) fn regular(path: &Path) -> io::Result<File> {
    use rustix::fs::{Mode, OFlags, open};
    let file = File::from(open(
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
    if !target.as_os_str().as_bytes().ends_with(b".tar.gz") {
        return Err(invalid("Имя архива должно заканчиваться на .tar.gz."));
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

pub fn extract(source: &Path, target: &Path) -> io::Result<String> {
    let _file = regular(source)?;
    let stage = private_dir(
        target
            .parent()
            .ok_or_else(|| invalid("Укажите папку назначения."))?,
    )?;
    let contents = stage.path().join("contents");
    fs::create_dir(&contents)?;
    let program = archive_reader(source);
    run(
        Command::new(program)
            .env_remove("TAR_OPTIONS")
            .args(["-x", "-k", "--no-same-owner", "--no-same-permissions"])
            .arg("--file")
            .arg(source)
            .arg("--directory")
            .arg(&contents)
            .stdout(Stdio::null()),
        program,
        false,
    )?;
    files::publish(&contents, target)?;
    Ok("Архив распакован в новую папку.".into())
}

fn archive_reader(source: &Path) -> &'static str {
    let name = source.as_os_str().as_bytes();
    if [
        b".tar".as_slice(),
        b".tar.gz",
        b".tgz",
        b".tar.bz2",
        b".tbz2",
        b".tar.xz",
        b".txz",
    ]
    .iter()
    .any(|extension| name.ends_with(extension))
    {
        "tar"
    } else {
        "bsdtar"
    }
}

pub fn test_archives(selected: &[Selected]) -> io::Result<String> {
    for (path, _) in selected {
        let _file = regular(path)?;
        let name = path.as_os_str().as_bytes();
        if archive_reader(path) == "tar" {
            if name.ends_with(b".gz") || name.ends_with(b".tgz") {
                run(
                    Command::new("gzip")
                        .args(["-t", "--"])
                        .arg(path)
                        .stdout(Stdio::null()),
                    "gzip",
                    false,
                )?;
            }
            run(
                Command::new("tar")
                    .env_remove("TAR_OPTIONS")
                    .arg("-tf")
                    .arg(path)
                    .stdout(Stdio::null()),
                "tar",
                false,
            )?;
        } else {
            run(
                Command::new("bsdtar")
                    .args(["-xOf"])
                    .arg(path)
                    .stdout(Stdio::null()),
                "bsdtar",
                false,
            )?;
        }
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

pub fn split(path: &Path, directory: &Path, mib: &str) -> io::Result<String> {
    let size = mib
        .parse::<u64>()
        .ok()
        .and_then(|value| value.checked_mul(1024 * 1024))
        .filter(|&value| value > 0)
        .ok_or_else(|| invalid("Введите целый размер части в МиБ."))?;
    let mut input = regular(path)?;
    let original_len = input.metadata()?.len();
    let parts = original_len.div_ceil(size).max(1);
    if parts > 999_999 {
        return Err(invalid("Выберите больший размер части."));
    }
    let mut basename = filename(path).to_os_string();
    basename.push(".parts");
    let stage = private_dir(directory)?;
    let contents = stage.path().join("parts");
    fs::create_dir(&contents)?;
    let mut copied = 0;
    for index in 1..=parts {
        let mut part = File::create_new(contents.join(format!("{index:06}.part")))?;
        copied += io::copy(&mut (&mut input).take(size), &mut part)?;
    }
    if copied != original_len || input.read(&mut [0])? > 0 {
        return Err(io::Error::other(
            "Размер файла изменился во время разбиения.",
        ));
    }
    files::publish(&contents, &directory.join(basename))?;
    Ok(format!("Частей создано: {parts}"))
}

pub fn join(directory: &Path, target: &Path) -> io::Result<String> {
    if !fs::symlink_metadata(directory)?.is_dir() {
        return Err(invalid("Выберите папку .parts."));
    }
    let mut parts = fs::read_dir(directory)?.collect::<io::Result<Vec<_>>>()?;
    parts.sort_unstable_by_key(|entry| entry.file_name());
    if parts.is_empty()
        || parts
            .iter()
            .enumerate()
            .any(|(i, part)| part.file_name() != format!("{:06}.part", i + 1).as_str())
    {
        return Err(invalid(
            "Выберите папку .parts с последовательными частями.",
        ));
    }
    let mut output = tempfile::NamedTempFile::new_in(
        target
            .parent()
            .ok_or_else(|| invalid("Укажите папку назначения."))?,
    )?;
    for part in parts {
        io::copy(&mut regular(&part.path())?, &mut output)?;
    }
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
        extract(&archive, &output)?;
        assert_eq!(fs::read(output.join("-example.txt"))?, b"archive contents");
        assert_eq!(
            extract(&archive, &output).unwrap_err().kind(),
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
}
