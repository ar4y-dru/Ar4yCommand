use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs,
    io::{self, Read},
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, SystemTime},
};

use gtk::glib;

const CONTENT_LIMIT: u64 = 16 * 1024 * 1024;
const RESULT_LIMIT: usize = 10_000;

#[derive(Clone, Default)]
pub struct Query {
    pub roots: Vec<PathBuf>,
    pub name: String,
    pub name_regex: bool,
    pub depth: Option<usize>,
    pub text: String,
    pub case: bool,
    pub words: bool,
    pub text_regex: bool,
    pub hex: bool,
    pub negate: bool,
    pub encoding: u32,
    pub archives: bool,
    pub min_size: Option<u64>,
    pub max_size: Option<u64>,
    pub since: Option<SystemTime>,
    pub until: Option<SystemTime>,
    pub kind: u32,
    pub hidden: bool,
    pub readonly: bool,
    pub duplicates: u32,
    pub plugin: Option<crate::wdx::Filter>,
}

#[derive(Default)]
pub struct Report {
    pub paths: Vec<PathBuf>,
    pub unread: usize,
    pub limited: bool,
    pub cancelled: bool,
}

fn regex(text: &str, case: bool) -> Result<glib::Regex, String> {
    let flags = if case {
        glib::RegexCompileFlags::DEFAULT
    } else {
        glib::RegexCompileFlags::CASELESS
    };
    glib::Regex::new(text, flags, glib::RegexMatchFlags::DEFAULT)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "Некорректное регулярное выражение.".into())
}

fn matches(regex: &glib::Regex, text: &str) -> bool {
    let text = glib::GString::from(text.replace('\0', "�"));
    regex
        .match_(text.as_gstr(), glib::RegexMatchFlags::DEFAULT)
        .is_ok_and(|info| info.matches())
}

fn wildcard(name: &str) -> String {
    if !name.contains(['*', '?']) {
        return glib::Regex::escape_string(name).to_string();
    }
    let mut pattern = String::from("^");
    for ch in name.chars() {
        match ch {
            '*' => pattern.push_str(".*"),
            '?' => pattern.push('.'),
            _ => pattern.push_str(&glib::Regex::escape_string(ch.to_string())),
        }
    }
    pattern.push('$');
    pattern
}

fn hex(text: &str) -> Result<Vec<u8>, String> {
    let digits: Vec<_> = text
        .bytes()
        .filter(|byte| !byte.is_ascii_whitespace())
        .collect();
    if digits.is_empty() || digits.len() % 2 != 0 {
        return Err("Для HEX нужны пары шестнадцатеричных цифр.".into());
    }
    digits
        .chunks_exact(2)
        .map(|pair| {
            std::str::from_utf8(pair)
                .ok()
                .and_then(|pair| u8::from_str_radix(pair, 16).ok())
                .ok_or_else(|| "Некорректный HEX-запрос.".into())
        })
        .collect()
}

fn decode(bytes: &[u8], encoding: u32) -> String {
    match encoding {
        1 => {
            let big = bytes.starts_with(&[0xfe, 0xff]);
            let units: Vec<_> = bytes
                .chunks_exact(2)
                .map(|p| {
                    if big {
                        u16::from_be_bytes([p[0], p[1]])
                    } else {
                        u16::from_le_bytes([p[0], p[1]])
                    }
                })
                .collect();
            String::from_utf16_lossy(&units)
        }
        2 | 3 => glib::convert(
            bytes,
            "UTF-8",
            if encoding == 2 {
                "WINDOWS-1251"
            } else {
                "CP866"
            },
        )
        .map(|(data, _)| String::from_utf8_lossy(&data).into_owned())
        .unwrap_or_default(),
        _ => String::from_utf8_lossy(bytes).into_owned(),
    }
}

fn read_content(path: &std::path::Path, archive: bool, cancel: &AtomicBool) -> io::Result<Vec<u8>> {
    use std::process::{Command, Stdio};
    let archive_name = path
        .file_name()
        .unwrap_or_default()
        .as_encoded_bytes()
        .to_ascii_lowercase();
    let use_archive = archive
        && [
            b".zip".as_slice(),
            b".tar",
            b".tar.gz",
            b".tgz",
            b".7z",
            b".docx",
            b".xlsx",
            b".odt",
            b".epub",
        ]
        .iter()
        .any(|extension| archive_name.ends_with(extension));
    let (mut child, stream): (Option<std::process::Child>, Box<dyn Read>) = if use_archive {
        let mut child = Command::new("bsdtar")
            .args(["-xOf"])
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let output = child.stdout.take().expect("piped output");
        (Some(child), Box::new(output))
    } else {
        (None, Box::new(crate::file_commands::regular(path)?))
    };
    let mut result = Vec::new();
    let mut stream = stream.take(CONTENT_LIMIT + 1);
    let mut buffer = [0; 16384];
    let result = loop {
        if cancel.load(Ordering::Relaxed) {
            break Err(io::ErrorKind::Interrupted.into());
        }
        match stream.read(&mut buffer) {
            Ok(0) if result.len() as u64 <= CONTENT_LIMIT => break Ok(result),
            Ok(0) => break Err(io::Error::other("Превышен лимит чтения содержимого.")),
            Ok(size) => result.extend_from_slice(&buffer[..size]),
            Err(error) => break Err(error),
        }
    };
    drop(stream);
    if let Some(mut child) = child.take() {
        if result.is_err() {
            let _ = child.kill();
        }
        if !child.wait()?.success() && result.is_ok() {
            return Err(io::Error::other("Архив не прочитан."));
        }
    }
    result
}

pub fn run(query: Query, cancel: &AtomicBool) -> Result<Report, String> {
    if let Some(plugin) = &query.plugin {
        if let Err(error) = plugin.read(None, cancel) {
            if cancel.load(Ordering::Relaxed) {
                return Ok(Report {
                    cancelled: true,
                    ..Report::default()
                });
            }
            return Err(error);
        }
    }
    let name_pattern = if query.name_regex {
        query.name.clone()
    } else {
        wildcard(&query.name)
    };
    let name = regex(&name_pattern, query.case)?;
    let text = if !query.text.is_empty() && !query.hex {
        let pattern = if query.text_regex {
            query.text.clone()
        } else {
            glib::Regex::escape_string(&query.text).to_string()
        };
        let pattern = if query.words {
            format!(r"\b(?:{pattern})\b")
        } else {
            pattern
        };
        Some(regex(&pattern, query.case)?)
    } else {
        None
    };
    let bytes = if query.hex && !query.text.is_empty() {
        Some(hex(&query.text)?)
    } else {
        None
    };
    let mut pending: VecDeque<_> = query.roots.into_iter().map(|path| (path, 0)).collect();
    let mut visited = HashSet::new();
    let mut duplicates: HashMap<Vec<u8>, Vec<PathBuf>> = HashMap::new();
    let mut report = Report::default();
    while let Some((path, level)) = pending.pop_front() {
        if cancel.load(Ordering::Relaxed) {
            report.cancelled = true;
            break;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            report.unread += 1;
            continue;
        };
        let filename = path.file_name().unwrap_or(path.as_os_str());
        let is_hidden = filename.as_bytes().starts_with(b".");
        if level > 0 && is_hidden && !query.hidden {
            continue;
        }
        if meta.is_dir()
            && query.depth.is_none_or(|depth| level <= depth)
            && visited.insert((meta.dev(), meta.ino()))
        {
            match fs::read_dir(&path) {
                Ok(entries) => {
                    for entry in entries {
                        if cancel.load(Ordering::Relaxed) {
                            break;
                        }
                        match entry {
                            Ok(entry) => pending.push_back((entry.path(), level + 1)),
                            Err(_) => report.unread += 1,
                        }
                    }
                }
                Err(_) => report.unread += 1,
            }
        }
        if !matches(&name, &crate::files::display(filename))
            || (query.kind == 1 && !meta.is_file())
            || (query.kind == 2 && !meta.is_dir())
            || (query.readonly && !meta.permissions().readonly())
            || query
                .min_size
                .is_some_and(|min| !meta.is_file() || meta.len() < min)
            || query
                .max_size
                .is_some_and(|max| !meta.is_file() || meta.len() > max)
            || query
                .since
                .is_some_and(|time| meta.modified().map_or(true, |modified| modified < time))
            || query
                .until
                .is_some_and(|time| meta.modified().map_or(true, |modified| modified >= time))
        {
            continue;
        }
        if text.is_some() || bytes.is_some() {
            if !meta.is_file() {
                continue;
            }
            let data = match read_content(&path, query.archives, cancel) {
                Ok(data) => data,
                Err(_) => {
                    report.unread += 1;
                    continue;
                }
            };
            let matched = if let Some(pattern) = &text {
                matches(pattern, &decode(&data, query.encoding))
            } else {
                bytes.as_ref().is_some_and(|pattern| {
                    data.windows(pattern.len()).any(|window| window == pattern)
                })
            };
            if matched == query.negate {
                continue;
            }
        }
        if let Some(plugin) = &query.plugin {
            if !meta.is_file() {
                continue;
            }
            match plugin.read(Some(&path), cancel) {
                Ok(value) if value.to_lowercase().contains(&plugin.value) => {}
                Ok(_) => continue,
                Err(_) if cancel.load(Ordering::Relaxed) => {
                    report.cancelled = true;
                    break;
                }
                Err(error) => {
                    return Err(format!(
                        "{} — {error}",
                        crate::files::display(path.as_os_str())
                    ));
                }
            }
        }
        let key = match query.duplicates {
            1 if meta.is_file() => Some(filename.as_bytes().to_vec()),
            2 if meta.is_file() => Some(meta.len().to_le_bytes().to_vec()),
            3 if meta.is_file() => match hash(&path, cancel) {
                Ok(value) => Some(value),
                Err(_) => {
                    report.unread += 1;
                    continue;
                }
            },
            1..=3 => continue,
            _ => None,
        };
        if let Some(key) = key {
            duplicates.entry(key).or_default().push(path);
        } else {
            if report.paths.len() == RESULT_LIMIT {
                report.limited = true;
                break;
            }
            report.paths.push(path);
        }
    }
    for group in duplicates.into_values().filter(|group| group.len() > 1) {
        report.paths.extend(group);
    }
    report.paths.sort_unstable();
    report.paths.dedup();
    if report.paths.len() > RESULT_LIMIT {
        report.paths.truncate(RESULT_LIMIT);
        report.limited = true;
    }
    report.cancelled |= cancel.load(Ordering::Relaxed);
    Ok(report)
}

fn hash(path: &std::path::Path, cancel: &AtomicBool) -> io::Result<Vec<u8>> {
    let mut file = crate::file_commands::regular(path)?;
    let mut checksum = glib::Checksum::new(glib::ChecksumType::Sha256).expect("SHA256");
    let mut buffer = [0; 65536];
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let size = file.read(&mut buffer)?;
        if size == 0 {
            break;
        }
        checksum.update(&buffer[..size]);
    }
    Ok(checksum.string().expect("checksum").as_bytes().to_vec())
}

pub fn date(text: &str, end: bool) -> Result<Option<SystemTime>, String> {
    if text.trim().is_empty() {
        return Ok(None);
    }
    let text = format!("{}T00:00:00", text.trim());
    let time = glib::DateTime::from_iso8601(&text, Some(&glib::TimeZone::local()))
        .map_err(|_| "Укажите дату в формате ГГГГ-ММ-ДД.".to_owned())?;
    let time = if end {
        time.add_days(1).map_err(|error| error.to_string())?
    } else {
        time
    };
    let seconds = time.to_unix();
    let value = if seconds < 0 {
        SystemTime::UNIX_EPOCH - Duration::from_secs(seconds.unsigned_abs())
    } else {
        SystemTime::UNIX_EPOCH + Duration::from_secs(seconds as u64)
    };
    Ok(Some(value))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn searches_names_content_depth_and_duplicates() {
        let root = tempfile::tempdir().unwrap();
        let first = root.path().join("first.txt");
        let second = root.path().join("second.txt");
        let deeper = root.path().join("deeper");
        fs::create_dir(&deeper).unwrap();
        fs::write(&first, "abc needle def").unwrap();
        fs::write(&second, "abc needle def").unwrap();
        fs::write(deeper.join("too-deep.txt"), "abc needle def").unwrap();
        fs::write(root.path().join(".hidden.txt"), "abc needle def").unwrap();
        fs::write(root.path().join("other.txt"), "needles").unwrap();
        let query = Query {
            roots: vec![root.path().to_path_buf()],
            name: "*.txt".into(),
            text: "needle".into(),
            words: true,
            duplicates: 3,
            depth: Some(0),
            ..Query::default()
        };
        let report = run(query, &AtomicBool::new(false)).unwrap();
        assert_eq!(report.paths, [first, second]);
        assert_eq!(report.unread, 0);
    }

    #[test]
    fn finds_duplicates_separated_by_more_than_the_display_limit() {
        let stage = tempfile::tempdir().unwrap();
        let folder = stage.path().join("other");
        fs::create_dir(&folder).unwrap();
        let first = stage.path().join("duplicate");
        let last = folder.join("duplicate");
        fs::write(&first, "").unwrap();
        fs::hard_link(&first, &last).unwrap();
        let mut roots = vec![first.clone()];
        for index in 0..RESULT_LIMIT {
            let path = stage.path().join(index.to_string());
            fs::hard_link(&first, &path).unwrap();
            roots.push(path);
        }
        roots.push(last.clone());
        let report = run(
            Query {
                roots,
                duplicates: 1,
                ..Query::default()
            },
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(report.paths, [first, last]);
        assert!(!report.limited);
    }

    #[test]
    fn cancellation_and_hex_are_distinct_from_no_matches() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        fs::write(&data, b"\x00\xff").unwrap();
        let query = Query {
            roots: vec![data.clone()],
            text: "00 FF".into(),
            hex: true,
            ..Query::default()
        };
        let report = run(query.clone(), &AtomicBool::new(false)).unwrap();
        assert_eq!(report.paths, [data]);
        assert!(run(query, &AtomicBool::new(true)).unwrap().cancelled);
    }
}
