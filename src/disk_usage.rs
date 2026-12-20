use std::{
    collections::HashSet,
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

/// The largest number of immediate children kept in one report.
///
/// Folders with more entries keep the largest ones and report the rest in
/// [`Report::hidden`]. The totals always cover everything that was read.
pub const MAX_ITEMS: usize = 2000;

/// One immediate child of the analyzed folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    pub path: PathBuf,
    pub name: String,
    pub is_dir: bool,
    /// Bytes of files and symlinks below this entry. Directory metadata and
    /// symlink targets are not included, so a link never inflates the folder
    /// totals with the size of its target.
    pub size: u64,
    /// Files and symlinks below this entry.
    pub files: u64,
    /// Subdirectories including the entry itself when it is a directory.
    pub dirs: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub root: PathBuf,
    pub total: u64,
    pub files: u64,
    pub dirs: u64,
    /// Largest entries first, at most [`MAX_ITEMS`].
    pub items: Vec<Item>,
    /// Children that did not fit into [`Report::items`].
    pub hidden: usize,
    /// Entries that could not be read or inspected.
    pub errors: usize,
    pub cancelled: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Space {
    pub total: u64,
    pub available: u64,
}

/// Free and total bytes of the filesystem that stores `path`.
pub fn space(path: &Path) -> Option<Space> {
    let stats = rustix::fs::statvfs(path).ok()?;
    let block = if stats.f_frsize > 0 {
        stats.f_frsize
    } else {
        stats.f_bsize
    };
    Some(Space {
        total: stats.f_blocks.saturating_mul(block),
        available: stats.f_bavail.saturating_mul(block),
    })
}

/// Measures every immediate child of `root` without following symlinks.
///
/// `progress` receives the path being inspected and the number of bytes seen
/// so far, at most once per 256 entries. Unreadable entries are skipped and
/// counted in [`Report::errors`]; `cancel` stops the walk promptly.
pub fn scan(
    root: &Path,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&Path, u64),
) -> Result<Report, String> {
    let meta = fs::metadata(root).map_err(|error| {
        crate::trf!(
            "Не удалось открыть папку {}: {error}",
            root.display(),
            error = error
        )
    })?;
    if !meta.is_dir() {
        return Err(crate::tr!("Анализатор работает только с папками.").to_owned());
    }
    let entries = fs::read_dir(root).map_err(|error| {
        crate::trf!(
            "Не удалось прочитать папку {}: {error}",
            root.display(),
            error = error
        )
    })?;
    let mut report = Report {
        root: root.to_path_buf(),
        ..Report::default()
    };
    let mut visited = HashSet::new();
    visited.insert((meta.dev(), meta.ino()));
    let mut scanned = 0u64;
    let mut ticks = 0u64;
    'outer: for entry in entries {
        if cancel.load(Ordering::Relaxed) {
            report.cancelled = true;
            break;
        }
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => {
                report.errors += 1;
                continue;
            }
        };
        let path = entry.path();
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(_) => {
                report.errors += 1;
                continue;
            }
        };
        let mut item = Item {
            name: entry.file_name().to_string_lossy().into_owned(),
            path: path.clone(),
            is_dir: metadata.is_dir(),
            size: 0,
            files: 0,
            dirs: 0,
        };
        if metadata.is_dir() {
            item.dirs = 1;
            let mut pending = vec![path];
            while let Some(dir) = pending.pop() {
                if cancel.load(Ordering::Relaxed) {
                    report.cancelled = true;
                    break 'outer;
                }
                let children = match fs::read_dir(&dir) {
                    Ok(children) => children,
                    Err(_) => {
                        report.errors += 1;
                        continue;
                    }
                };
                for child in children {
                    if cancel.load(Ordering::Relaxed) {
                        report.cancelled = true;
                        break 'outer;
                    }
                    let child = match child {
                        Ok(child) => child,
                        Err(_) => {
                            report.errors += 1;
                            continue;
                        }
                    };
                    let child_path = child.path();
                    let child_meta = match fs::symlink_metadata(&child_path) {
                        Ok(metadata) => metadata,
                        Err(_) => {
                            report.errors += 1;
                            continue;
                        }
                    };
                    if child_meta.is_dir() {
                        if visited.insert((child_meta.dev(), child_meta.ino())) {
                            item.dirs += 1;
                            pending.push(child_path.clone());
                        }
                    } else {
                        item.files += 1;
                        item.size = item.size.saturating_add(child_meta.len());
                        scanned = scanned.saturating_add(child_meta.len());
                    }
                    ticks += 1;
                    if ticks % 256 == 0 {
                        progress(&child_path, scanned);
                    }
                }
            }
        } else {
            item.files = 1;
            item.size = metadata.len();
            scanned = scanned.saturating_add(item.size);
            ticks += 1;
            if ticks % 256 == 0 {
                progress(&path, scanned);
            }
        }
        report.total = report.total.saturating_add(item.size);
        report.files = report.files.saturating_add(item.files);
        report.dirs = report.dirs.saturating_add(item.dirs);
        report.items.push(item);
    }
    report.items.sort_by(|a, b| {
        b.size
            .cmp(&a.size)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.name.cmp(&b.name))
    });
    if report.items.len() > MAX_ITEMS {
        report.hidden = report.items.len() - MAX_ITEMS;
        report.items.truncate(MAX_ITEMS);
    }
    progress(root, scanned);
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, bytes: usize) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, vec![b'x'; bytes]).unwrap();
    }

    #[test]
    fn totals_sizes_and_sorts_the_largest_children_first() {
        let dir = tempfile::tempdir().unwrap();
        write(&dir.path().join("small.txt"), 10);
        write(&dir.path().join("big/deep/a.bin"), 300);
        write(&dir.path().join("big/b.bin"), 200);
        write(&dir.path().join("medium.bin"), 100);

        let report = scan(dir.path(), &AtomicBool::new(false), &mut |_, _| {}).unwrap();

        assert!(!report.cancelled);
        assert_eq!(report.total, 610);
        assert_eq!(report.files, 4);
        assert_eq!(report.dirs, 2);
        let names: Vec<_> = report.items.iter().map(|item| item.name.as_str()).collect();
        assert_eq!(names, ["big", "medium.bin", "small.txt"]);
        let big = &report.items[0];
        assert!(big.is_dir);
        assert_eq!(big.size, 500);
        assert_eq!(big.files, 2);
        assert_eq!(big.dirs, 2);
        assert_eq!(report.items[1].size, 100);
        assert_eq!(report.items[2].size, 10);
    }

    #[test]
    fn symlinks_do_not_follow_targets_or_loop() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        write(&outside.path().join("huge.bin"), 4096);
        write(&dir.path().join("plain.bin"), 7);
        std::os::unix::fs::symlink(outside.path().join("huge.bin"), dir.path().join("link.bin"))
            .unwrap();
        std::os::unix::fs::symlink(dir.path(), dir.path().join("loop")).unwrap();

        let report = scan(dir.path(), &AtomicBool::new(false), &mut |_, _| {}).unwrap();

        let links = fs::symlink_metadata(dir.path().join("link.bin"))
            .unwrap()
            .len()
            .saturating_add(fs::symlink_metadata(dir.path().join("loop")).unwrap().len());
        assert_eq!(report.total, 7 + links);
        assert!(report.items.iter().all(|item| !item.is_dir));
        let plain = report
            .items
            .iter()
            .find(|item| item.name == "plain.bin")
            .unwrap();
        assert_eq!(plain.size, 7);
    }

    #[test]
    fn a_root_symlink_is_opened_without_following_links_inside() {
        let dir = tempfile::tempdir().unwrap();
        write(&dir.path().join("target/file.bin"), 12);
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(dir.path().join("target"), &link).unwrap();

        let report = scan(&link, &AtomicBool::new(false), &mut |_, _| {}).unwrap();

        assert_eq!(report.root, link);
        assert_eq!(report.total, 12);
        assert_eq!(report.files, 1);
    }

    #[test]
    fn cancellation_returns_a_partial_report() {
        let dir = tempfile::tempdir().unwrap();
        for index in 0..10 {
            write(&dir.path().join(format!("file-{index}")), 1);
        }
        let cancel = AtomicBool::new(true);
        let report = scan(dir.path(), &cancel, &mut |_, _| {}).unwrap();
        assert!(report.cancelled);
        assert!(report.items.is_empty());
    }

    #[test]
    fn rejects_files_and_missing_folders() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file.txt");
        write(&file, 1);
        assert!(scan(&file, &AtomicBool::new(false), &mut |_, _| {}).is_err());
        assert!(
            scan(
                &dir.path().join("missing"),
                &AtomicBool::new(false),
                &mut |_, _| {}
            )
            .is_err()
        );
    }

    #[test]
    fn reports_progress_and_filesystem_space() {
        let dir = tempfile::tempdir().unwrap();
        for index in 0..300 {
            write(&dir.path().join(format!("file-{index}")), 3);
        }
        let mut calls = 0usize;
        let report = scan(dir.path(), &AtomicBool::new(false), &mut |_, _| calls += 1).unwrap();
        assert!(calls >= 1);
        assert_eq!(report.total, 900);
        let space = space(dir.path()).unwrap();
        assert!(space.total > 0);
        assert!(space.available <= space.total);
    }
}
