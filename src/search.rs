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

pub mod templates;

const CONTENT_LIMIT: u64 = 16 * 1024 * 1024;
const RESULT_LIMIT: usize = 10_000;

#[derive(Clone, Copy, Default)]
pub enum NameMode {
    #[default]
    Text,
    Regex,
    Masks,
}

impl NameMode {
    pub fn from_index(index: u32) -> Self {
        match index {
            1 => Self::Regex,
            2 => Self::Masks,
            _ => Self::Text,
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum ObjectProperty {
    #[default]
    Any,
    Hidden,
    EmptyDirectory,
    HardLink,
    NotSymlink,
    UnreadableDirectory,
}

impl ObjectProperty {
    pub const ALL: [Self; 6] = [
        Self::Any,
        Self::Hidden,
        Self::EmptyDirectory,
        Self::HardLink,
        Self::NotSymlink,
        Self::UnreadableDirectory,
    ];

    pub fn from_index(index: u32) -> Self {
        Self::ALL.get(index as usize).copied().unwrap_or_default()
    }

    fn checks_directory(self) -> bool {
        matches!(self, Self::EmptyDirectory | Self::UnreadableDirectory)
    }
}

#[derive(Clone, Default)]
pub struct Query {
    pub roots: Vec<PathBuf>,
    pub omit_root_directory: bool,
    pub name: String,
    pub name_mode: NameMode,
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
    pub property: ObjectProperty,
    pub label: Option<String>,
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
        .ok_or_else(|| crate::tr!("Некорректное регулярное выражение.").into())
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

enum Filename {
    Pattern(glib::Regex),
    Masks {
        include: Option<regex::Regex>,
        exclude: Option<regex::Regex>,
    },
}

impl Filename {
    fn new(name: &str, mode: NameMode, case: bool) -> Result<Self, String> {
        match mode {
            NameMode::Text => Ok(Self::Pattern(regex(&wildcard(name), case)?)),
            NameMode::Regex => Ok(Self::Pattern(regex(name, case)?)),
            NameMode::Masks => {
                if name.len() > 4096 {
                    return Err(crate::tr!("Список масок слишком длинный.").into());
                }
                let (include, exclude) = name.split_once('|').unwrap_or((name, ""));
                if exclude.contains('|') {
                    return Err(
                        crate::tr!("После одного знака | укажите исключения через ;.").into(),
                    );
                }
                let include = mask_pattern(include, case)?;
                let exclude = mask_pattern(exclude, case)?;
                if include.is_none() && exclude.is_none() && !name.trim().is_empty() {
                    return Err(crate::tr!("Укажите хотя бы одну маску.").into());
                }
                Ok(Self::Masks { include, exclude })
            }
        }
    }

    fn matches(&self, name: &std::ffi::OsStr) -> bool {
        match self {
            Self::Pattern(pattern) => matches(pattern, &crate::files::display(name)),
            Self::Masks { include, exclude } => {
                let name = name.to_string_lossy();
                include
                    .as_ref()
                    .is_none_or(|pattern| pattern.is_match(&name))
                    && !exclude
                        .as_ref()
                        .is_some_and(|pattern| pattern.is_match(&name))
            }
        }
    }
}

pub(crate) fn mask_pattern(masks: &str, case: bool) -> Result<Option<regex::Regex>, String> {
    let mut masks = masks
        .split(';')
        .map(str::trim)
        .filter(|mask| !mask.is_empty())
        .peekable();
    if masks.peek().is_none() {
        return Ok(None);
    }
    let mut pattern = String::from(r"\A(?:");
    for (index, mask) in masks.enumerate() {
        if index > 0 {
            pattern.push('|');
        }
        let mut start = 0;
        for (index, wildcard) in mask.match_indices(['*', '?']) {
            pattern.push_str(&regex::escape(&mask[start..index]));
            pattern.push_str(if wildcard == "*" { ".*" } else { "." });
            start = index + 1;
        }
        pattern.push_str(&regex::escape(&mask[start..]));
    }
    pattern.push_str(r")\z");
    regex::RegexBuilder::new(&pattern)
        .case_insensitive(!case)
        .dot_matches_new_line(true)
        .size_limit(1024 * 1024)
        .build()
        .map(Some)
        .map_err(|_| crate::tr!("Не удалось обработать список масок.").into())
}

fn hex(text: &str) -> Result<Vec<u8>, String> {
    let digits: Vec<_> = text
        .bytes()
        .filter(|byte| !byte.is_ascii_whitespace())
        .collect();
    if digits.is_empty() || digits.len() % 2 != 0 {
        return Err(crate::tr!("Для HEX нужны пары шестнадцатеричных цифр.").into());
    }
    digits
        .chunks_exact(2)
        .map(|pair| {
            std::str::from_utf8(pair)
                .ok()
                .and_then(|pair| u8::from_str_radix(pair, 16).ok())
                .ok_or_else(|| crate::tr!("Некорректный HEX-запрос.").into())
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
            Ok(0) => {
                break Err(io::Error::other(crate::tr!(
                    "Превышен лимит чтения содержимого."
                )));
            }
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
            return Err(io::Error::other(crate::tr!("Архив не прочитан.")));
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
    let name = Filename::new(&query.name, query.name_mode, query.case)?;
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
    let include_hidden = query.hidden || query.property == ObjectProperty::Hidden;
    let inspect_directory = query.property.checks_directory();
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
        if level > 0 && is_hidden && !include_hidden {
            continue;
        }
        let descend = meta.is_dir()
            && query.depth.is_none_or(|depth| level <= depth)
            && visited.insert((meta.dev(), meta.ino()));
        let mut directory_matches = false;
        if descend || (inspect_directory && meta.is_dir()) {
            match fs::read_dir(&path) {
                Ok(entries) => {
                    let mut entries = entries.peekable();
                    if inspect_directory {
                        let first = entries.peek();
                        directory_matches = match query.property {
                            ObjectProperty::EmptyDirectory => first.is_none(),
                            ObjectProperty::UnreadableDirectory => first
                                .and_then(|entry| entry.as_ref().err())
                                .is_some_and(|error| {
                                    error.kind() == io::ErrorKind::PermissionDenied
                                }),
                            _ => false,
                        };
                        if !descend && first.is_some_and(Result::is_err) {
                            report.unread += 1;
                        }
                    }
                    if descend {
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
                }
                Err(error) => {
                    directory_matches = query.property == ObjectProperty::UnreadableDirectory
                        && error.kind() == io::ErrorKind::PermissionDenied;
                    report.unread += 1;
                }
            }
        }
        let property_matches = match query.property {
            ObjectProperty::Any => true,
            ObjectProperty::Hidden => is_hidden,
            ObjectProperty::HardLink => meta.is_file() && meta.nlink() > 1,
            ObjectProperty::NotSymlink => !meta.is_symlink(),
            ObjectProperty::EmptyDirectory | ObjectProperty::UnreadableDirectory => {
                directory_matches
            }
        };
        if (query.omit_root_directory && level == 0 && meta.is_dir())
            || !property_matches
            || !name.matches(filename)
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
            || query.label.as_deref().is_some_and(|expected| {
                crate::files::read_label_path(&path).as_deref() != Some(expected)
            })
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
                Ok(value) if plugin.matches(&value) => {}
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

pub(crate) fn hash(path: &std::path::Path, cancel: &AtomicBool) -> io::Result<Vec<u8>> {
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
        .map_err(|_| crate::tr!("Укажите дату в формате ГГГГ-ММ-ДД.").to_owned())?;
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
    use std::{
        ffi::OsStr,
        os::unix::fs::{PermissionsExt, symlink},
        path::Path,
    };

    fn in_directory(root: &Path, query: Query) -> Report {
        run(
            Query {
                roots: vec![root.to_path_buf()],
                omit_root_directory: true,
                ..query
            },
            &AtomicBool::new(false),
        )
        .unwrap()
    }

    #[test]
    fn mask_lists_match_whole_names_and_keep_extensions_literal() {
        let preset = |title| {
            templates::catalog()
                .into_iter()
                .find(|p| p.name == title)
                .unwrap()
        };
        let cpp = Filename::new(preset("Код C/C++").masks, NameMode::Masks, false).unwrap();
        for name in ["Makefile", "source.c++", "source.CPP", "HEADER.HPP"] {
            assert!(cpp.matches(OsStr::new(name)), "{name}");
        }
        for name in [
            "another-makefile",
            "Makefile.bak",
            "source.c++.txt",
            "source_c++",
        ] {
            assert!(!cpp.matches(OsStr::new(name)), "{name}");
        }
        let php = Filename::new(preset("PHP").masks, NameMode::Masks, true).unwrap();
        for (name, matches) in [
            ("index.php", true),
            ("index.php7", true),
            ("index.PHP", false),
            ("index.php78", false),
        ] {
            assert_eq!(php.matches(OsStr::new(name)), matches, "{name}");
        }
        let literal = Filename::new("draft[1].txt", NameMode::Masks, false).unwrap();
        assert!(literal.matches(OsStr::new("draft[1].txt")));
        assert!(!literal.matches(OsStr::new("draft1.txt")));
        // Legacy text mode still accepts an unanchored substring.
        let text = Filename::new("makefile", NameMode::Text, false).unwrap();
        assert!(text.matches(OsStr::new("my-Makefile.bak")));
    }

    #[test]
    fn mask_lists_exclude_names_before_reporting_matches() {
        let stage = tempfile::tempdir().unwrap();
        let root = stage.path();
        let first = root.join("data.Reg");
        let second = root.join("other.key");
        for path in [
            &first,
            &second,
            &root.join("WINCMD.KEY"),
            &root.join("data.reg.bak"),
        ] {
            fs::write(path, "").unwrap();
        }
        fs::create_dir(root.join("directory.reg")).unwrap();
        let template = templates::catalog()
            .into_iter()
            .find(|p| p.name == "Ключ реестра")
            .unwrap();
        let report = in_directory(
            root,
            Query {
                name: template.masks.into(),
                name_mode: NameMode::Masks,
                kind: 1,
                ..Query::default()
            },
        );
        assert_eq!(report.paths, [first, second]);
        let excludes = Filename::new("| *.bak; draft?.reg", NameMode::Masks, false).unwrap();
        assert!(excludes.matches(OsStr::new("readme")));
        assert!(!excludes.matches(OsStr::new("registry.BAK")));
        assert!(!excludes.matches(OsStr::new("draft1.reg")));
        assert!(Filename::new("*|a|b", NameMode::Masks, false).is_err());
        assert!(Filename::new(";;|;", NameMode::Masks, false).is_err());
        assert!(Filename::new(&"*".repeat(4097), NameMode::Masks, false).is_err());
    }

    #[test]
    fn native_object_filters_distinguish_hidden_entries_links_and_empty_directories() {
        let stage = tempfile::tempdir().unwrap();
        let root = stage.path();
        let empty = root.join("empty");
        let populated = root.join("populated");
        let hidden = populated.join(".hidden");
        let first = root.join("first");
        let second = root.join("second");
        let symlink_path = root.join("symlink");
        fs::create_dir(&empty).unwrap();
        fs::create_dir(&populated).unwrap();
        fs::write(&hidden, "").unwrap();
        fs::write(&first, "").unwrap();
        fs::hard_link(&first, &second).unwrap();
        symlink(&empty, &symlink_path).unwrap();
        let find = |property| {
            in_directory(
                root,
                Query {
                    property,
                    depth: Some(0),
                    ..Query::default()
                },
            )
            .paths
        };
        // Direct children are inspected even at the depth limit. A hidden
        // child makes the directory nonempty even if it would not be listed.
        assert_eq!(find(ObjectProperty::EmptyDirectory), [empty]);
        assert_eq!(find(ObjectProperty::HardLink), [first, second]);
        assert!(!find(ObjectProperty::NotSymlink).contains(&symlink_path));
        assert_eq!(
            in_directory(
                root,
                Query {
                    property: ObjectProperty::Hidden,
                    ..Query::default()
                }
            )
            .paths,
            [hidden]
        );
    }

    #[test]
    fn inaccessible_directories_do_not_count_as_empty() {
        let stage = tempfile::tempdir().unwrap();
        let root = stage.path();
        let blocked = root.join("blocked");
        fs::create_dir(&blocked).unwrap();
        fs::write(blocked.join("content"), "").unwrap();
        fs::set_permissions(&blocked, fs::Permissions::from_mode(0o000)).unwrap();
        let access_denied = fs::read_dir(&blocked)
            .is_err_and(|error| error.kind() == io::ErrorKind::PermissionDenied);
        let find = |property| {
            in_directory(
                root,
                Query {
                    property,
                    ..Query::default()
                },
            )
        };
        let unreadable = find(ObjectProperty::UnreadableDirectory);
        let empty = find(ObjectProperty::EmptyDirectory);
        fs::set_permissions(&blocked, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(empty.paths.is_empty());
        if access_denied {
            assert_eq!(unreadable.paths, [blocked]);
            assert_eq!(unreadable.unread, 1);
        } else {
            // Elevated users can read the directory on Linux.
            assert!(unreadable.paths.is_empty());
        }
    }

    #[test]
    fn matches_modification_age_and_size_boundaries_within_scope() {
        let stage = tempfile::tempdir().unwrap();
        let root = stage.path();
        let now = SystemTime::now();
        let mib = 1024 * 1024;
        for (name, size, minutes) in [
            ("recent.mkv", 2, 1),
            ("new.txt", 0, 1),
            ("old.mkv", 10, 8),
            ("exact.mkv", 20 * mib, 8),
            ("large.mkv", 4096 * mib + 1, 10),
            ("equal.mkv", 4096 * mib, 8),
        ] {
            let file = fs::File::create(root.join(name)).unwrap();
            file.set_len(size).unwrap();
            file.set_times(
                fs::FileTimes::new().set_modified(now - Duration::from_secs(minutes * 60)),
            )
            .unwrap();
        }
        assert_eq!(
            in_directory(
                root,
                Query {
                    since: Some(now - Duration::from_secs(5 * 60)),
                    ..Query::default()
                }
            )
            .paths,
            [root.join("new.txt"), root.join("recent.mkv")]
        );
        assert_eq!(
            in_directory(
                root,
                Query {
                    max_size: Some(20 * mib - 1),
                    ..Query::default()
                }
            )
            .paths,
            [
                root.join("new.txt"),
                root.join("old.mkv"),
                root.join("recent.mkv")
            ]
        );
        let hdrip = templates::catalog()
            .into_iter()
            .find(|p| p.name == "HDRip-видео")
            .unwrap();
        let templates::Filter::MinimumSize(min_size) = hdrip.filter else {
            panic!("HDRip size filter")
        };
        assert_eq!(
            in_directory(
                root,
                Query {
                    min_size: Some(min_size),
                    name: hdrip.masks.into(),
                    name_mode: NameMode::Masks,
                    ..Query::default()
                }
            )
            .paths,
            [root.join("large.mkv")]
        );
    }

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
    fn label_filter_matches_only_the_requested_colour() {
        let root = tempfile::tempdir().unwrap();
        let matching = root.path().join("matching.txt");
        let different = root.path().join("different.txt");
        let unlabelled = root.path().join("unlabelled.txt");
        for path in [&matching, &different, &unlabelled] {
            fs::write(path, "content").unwrap();
        }
        for (path, color) in [(&matching, "#66A7FF"), (&different, "#FF667A")] {
            let identity = crate::files::FileIdentity::from_path(path).unwrap();
            crate::files::write_label(path, identity, color).unwrap();
        }
        let report = in_directory(
            root.path(),
            Query {
                label: Some("#66A7FF".into()),
                ..Query::default()
            },
        );
        assert_eq!(report.paths, [matching]);
    }

    #[test]
    fn absent_label_never_matches_a_label_filter() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("plain.txt");
        fs::write(&path, "content").unwrap();
        let report = in_directory(
            root.path(),
            Query {
                label: Some("#65DD9B".into()),
                ..Query::default()
            },
        );
        assert!(report.paths.is_empty());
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
