use super::*;
use std::os::unix::ffi::OsStringExt;

fn copy_into(source: &Path, target: &Path) -> io::Result<()> {
    copy_without_replacing(source, target, &mut None, &|| false)
}

#[test]
fn copying_does_not_confuse_procfs_with_an_empty_file() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let empty = root.path().join("empty");
    let target = root.path().join("dest");
    fs::write(&empty, b"")?;
    fs::create_dir(&target)?;
    copy_into(&empty, &target)?;
    assert_eq!(fs::metadata(target.join("empty"))?.len(), 0);

    let proc_file = Path::new("/proc/version");
    assert_eq!(fs::metadata(proc_file)?.len(), 0);
    assert!(!fs::read(proc_file)?.is_empty());
    assert!(copy_into(proc_file, &target).is_err());
    assert_eq!(fs::read_dir(target)?.count(), 1);
    Ok(())
}

fn copy_without_replacing<'f>(
    source: &Path,
    target: &Path,
    progress: &mut Option<&'f mut CopyProgress<'f>>,
    cancelled: &dyn Fn() -> bool,
) -> io::Result<()> {
    let target = target.canonicalize()?;
    if copy_with_conflicts(
        (source, FileIdentity::from_path(source)?),
        (&target, DirectoryIdentity::from_path(&target)?),
        CopyIntent::Ordinary,
        &mut TransferControl {
            verify: true,
            progress,
            cancelled,
            record_stage: None,
        },
        &mut |_| CopyChoice::Skip,
    )? {
        Ok(())
    } else {
        Err(io::ErrorKind::AlreadyExists.into())
    }
}

#[test]
fn copy_conflict_skip_keep_both_and_replace() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let source = root.path().join("report.txt");
    let target = root.path().join("target");
    fs::create_dir(&target)?;
    let existing = target.join("report.txt");
    fs::write(&source, b"new")?;
    fs::write(&existing, b"old")?;
    fs::write(target.join("report (копия 1).txt"), b"other")?;
    let identity = DirectoryIdentity::from_path(&target)?;
    let source_identity = FileIdentity::from_path(&source)?;
    let copy = |choice| {
        copy_with_conflicts(
            (&source, source_identity),
            (&target, identity),
            CopyIntent::Ordinary,
            &mut TransferControl {
                verify: false,
                progress: &mut None,
                cancelled: &|| false,
                record_stage: None,
            },
            &mut |conflict| {
                assert_eq!(conflict.destination, existing);
                assert!(conflict.can_replace);
                choice
            },
        )
    };
    assert!(!copy(CopyChoice::Skip)?);
    assert!(copy(CopyChoice::KeepBoth)?);
    assert_eq!(fs::read(&existing)?, b"old");
    assert_eq!(fs::read(target.join("report (копия 1).txt"))?, b"other");
    assert_eq!(fs::read(target.join("report (копия 2).txt"))?, b"new");
    assert!(copy(CopyChoice::Replace)?);
    assert_eq!(fs::read(&existing)?, b"new");
    Ok(())
}

#[test]
fn shelf_copies_cannot_replace_an_existing_file_or_remember_a_choice() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let source = root.path().join("file");
    let target = root.path().join("target");
    fs::create_dir(&target)?;
    fs::write(&source, "shelf source")?;
    let destination = target.join("file");
    fs::write(&destination, "keep existing")?;
    let copy = |choice| {
        copy_with_conflicts(
            (&source, FileIdentity::from_path(&source)?),
            (&target, DirectoryIdentity::from_path(&target)?),
            CopyIntent::Shelf,
            &mut TransferControl {
                verify: false,
                progress: &mut None,
                cancelled: &|| false,
                record_stage: None,
            },
            &mut |conflict| {
                assert!(!conflict.remember);
                assert!(!conflict.can_replace);
                choice
            },
        )
    };
    assert!(copy(CopyChoice::Replace).is_err());
    assert!(copy(CopyChoice::KeepBoth)?);
    assert_eq!(fs::read_to_string(&destination)?, "keep existing");
    assert_eq!(
        fs::read_to_string(target.join("file (копия 1)"))?,
        "shelf source"
    );
    Ok(())
}

#[test]
fn replacement_rejects_changed_target_and_preserves_cancelled_copy() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let source = root.path().join("file");
    let target = root.path().join("target");
    fs::create_dir(&target)?;
    let destination = target.join("file");
    fs::write(&source, b"new")?;
    fs::write(&destination, b"old")?;
    let identity = DirectoryIdentity::from_path(&target)?;
    let source_identity = FileIdentity::from_path(&source)?;
    let result = copy_with_conflicts(
        (&source, source_identity),
        (&target, identity),
        CopyIntent::Ordinary,
        &mut TransferControl {
            verify: false,
            progress: &mut None,
            cancelled: &|| false,
            record_stage: None,
        },
        &mut |_| {
            fs::rename(&destination, target.join("moved")).unwrap();
            fs::write(&destination, b"changed").unwrap();
            CopyChoice::Replace
        },
    );
    assert!(result.is_err());
    assert_eq!(fs::read(&destination)?, b"changed");
    let cancelled = std::cell::Cell::new(false);
    let mut progress = |_: &OsStr, done, _| {
        if done > 0 {
            cancelled.set(true);
        }
    };
    let result = copy_with_conflicts(
        (&source, source_identity),
        (&target, identity),
        CopyIntent::Ordinary,
        &mut TransferControl {
            verify: false,
            progress: &mut Some(&mut progress),
            cancelled: &|| cancelled.get(),
            record_stage: None,
        },
        &mut |_| CopyChoice::Replace,
    );
    assert!(result.is_err());
    assert_eq!(fs::read(&destination)?, b"changed");
    assert_eq!(fs::read_dir(&target)?.count(), 2);
    Ok(())
}

#[test]
fn interrupted_copy_never_publishes_partial_data() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let source = root.path().join("large");
    let target = root.path().join("target");
    File::create(&source)?.set_len(9 * 1024 * 1024)?;
    fs::create_dir(&target)?;
    let cancelled = std::cell::Cell::new(false);
    let mut progress = |_: &OsStr, done, _| {
        if done > 0 {
            cancelled.set(true);
        }
    };
    assert!(
        copy_without_replacing(&source, &target, &mut Some(&mut progress), &|| cancelled
            .get())
        .is_err()
    );
    assert_eq!(fs::read_dir(&target)?.count(), 0);
    Ok(())
}

#[test]
fn copying_a_tree_rejects_a_file_truncated_mid_transfer() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let source = root.path().join("source");
    let target = root.path().join("target");
    fs::create_dir(&source)?;
    fs::create_dir(&target)?;
    let file = File::create(source.join("large"))?;
    let size = 9 * 1024 * 1024;
    file.set_len(size)?;

    let mut truncated = false;
    let mut update = |name: &OsStr, copied, total| {
        assert_eq!(name, "large");
        assert_eq!(total, size);
        if copied != 0 && !truncated {
            assert!(copied < total);
            file.set_len(copied).unwrap();
            truncated = true;
        }
    };
    let result = copy_without_replacing(&source, &target, &mut Some(&mut update), &|| false);
    assert!(truncated);
    assert!(result.is_err());
    assert_eq!(fs::read_dir(&target)?.count(), 0);
    Ok(())
}

#[test]
fn copying_a_tree_rejects_a_same_size_rewrite() -> io::Result<()> {
    use std::os::unix::fs::FileExt;

    let root = tempfile::tempdir()?;
    let source = root.path().join("source");
    let target = root.path().join("target");
    fs::create_dir(&source)?;
    fs::create_dir(&target)?;
    let file = File::create(source.join("large"))?;
    let size = 9 * 1024 * 1024;
    file.set_len(size)?;
    let mut rewritten = false;
    let mut update = |_: &OsStr, copied, total| {
        if copied != 0 && !rewritten {
            assert!(copied < total);
            file.write_all_at(b"changed", 0).unwrap();
            file.set_times(FileTimes::new().set_modified(std::time::UNIX_EPOCH))
                .unwrap();
            rewritten = true;
        }
    };
    let result = copy_without_replacing(&source, &target, &mut Some(&mut update), &|| false);
    assert!(rewritten);
    assert!(result.is_err());
    assert_eq!(file.metadata()?.len(), size);
    assert_eq!(fs::read_dir(&target)?.count(), 0);
    Ok(())
}

#[test]
fn comments_survive_rename_but_are_not_read_through_symlinks() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let before = root.path().join("original");
    let after = root.path().join("renamed");
    let link = root.path().join("link");
    fs::write(&before, b"bytes")?;
    let identity = FileIdentity::from_path(&before)?;
    assert!(read_comment(&before, identity)?.is_empty());
    write_comment(&before, identity, "Комментарий\nтест")?;
    fs::rename(&before, &after)?;
    symlink(&after, &link)?;
    let identity = FileIdentity::from_path(&after)?;
    assert_eq!(read_comment(&after, identity)?, "Комментарий\nтест");
    assert!(read_comment(&link, FileIdentity::from_path(&link)?).is_err());
    assert!(write_comment(&after, identity, &"z".repeat(COMMENT_LIMIT + 1)).is_err());
    write_comment(&after, identity, "")?;
    assert!(read_comment(&after, FileIdentity::from_path(&after)?)?.is_empty());
    assert_eq!(fs::read(after)?, b"bytes");
    Ok(())
}

#[test]
fn color_labels_normalize_and_apply_in_batches() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let first = root.path().join("first");
    let second = root.path().join("second");
    fs::write(&first, b"one")?;
    fs::write(&second, b"two")?;
    assert_eq!(normalize_label(" 42d9d0 "), Some("#42D9D0".into()));
    assert_eq!(normalize_label("#ff667a"), Some("#FF667A".into()));
    assert_eq!(normalize_label("#12345"), None);
    assert_eq!(normalize_label("#GGGGGG"), None);

    let objects = [&first, &second];
    for path in objects {
        let identity = FileIdentity::from_path(path)?;
        write_label(path, identity, "42d9d0")?;
    }
    for path in objects {
        let identity = FileIdentity::from_path(path)?;
        assert_eq!(read_label(path, identity)?.as_deref(), Some("#42D9D0"));
    }
    for path in objects {
        let identity = FileIdentity::from_path(path)?;
        write_label(path, identity, "")?;
        let identity = FileIdentity::from_path(path)?;
        assert_eq!(read_label(path, identity)?, None);
    }
    Ok(())
}

#[test]
fn unsupported_label_errors_are_actionable() {
    let unsupported = label_errno(rustix::io::Errno::OPNOTSUPP);
    assert_eq!(unsupported.kind(), io::ErrorKind::Unsupported);
    assert!(unsupported.to_string().contains("не поддерживает"));
    assert_eq!(
        label_errno(rustix::io::Errno::NOSYS).kind(),
        io::ErrorKind::Unsupported
    );
    assert_eq!(
        label_errno(rustix::io::Errno::IO).raw_os_error(),
        Some(rustix::io::Errno::IO.raw_os_error())
    );
}

#[test]
fn copying_a_tree_carries_only_its_commander_comments() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let source = root.path().join("source");
    let destination = root.path().join("destination");
    fs::create_dir(&source)?;
    fs::create_dir(&destination)?;
    let file = source.join("file");
    fs::write(&file, b"contents")?;
    write_comment(&file, FileIdentity::from_path(&file)?, "Комментарий файла")?;
    write_comment(
        &source,
        FileIdentity::from_path(&source)?,
        "Комментарий папки",
    )?;
    let other = "user.fixture";
    rx::fsetxattr(File::open(&file)?, other, b"other", rx::XattrFlags::empty())?;

    copy_into(&source, &destination)?;
    let copied = destination.join("source");
    for (path, expected) in [
        (copied.clone(), "Комментарий папки"),
        (copied.join("file"), "Комментарий файла"),
    ] {
        assert_eq!(
            read_comment(&path, FileIdentity::from_path(&path)?)?,
            expected
        );
    }
    assert_eq!(fs::read(copied.join("file"))?, b"contents");
    assert_eq!(
        rx::fgetxattr(File::open(copied.join("file"))?, other, &mut [0; 16][..]),
        Err(rustix::io::Errno::NODATA)
    );
    Ok(())
}

#[test]
fn destination_identity_rejects_replaced_directory() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let target = root.path().join("target");
    fs::create_dir(&target)?;
    let identity = DirectoryIdentity::from_path(&target)?;
    fs::write(target.join("other-file"), b"unrelated change")?;
    identity.verify(&target)?;
    fs::rename(&target, root.path().join("old"))?;
    fs::create_dir(&target)?;
    assert!(identity.verify(&target).is_err());
    Ok(())
}

#[test]
fn copy_reports_progress_inside_one_file() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let source = root.path().join("large");
    let destination = root.path().join("destination");
    let size = 9 * 1024 * 1024;
    File::create(&source)?.set_len(size)?;
    fs::create_dir(&destination)?;
    let mut updates = Vec::new();
    let mut update = |name: &OsStr, copied, total| {
        assert_eq!(name, "large");
        assert_eq!(total, size);
        updates.push(copied);
    };
    copy_without_replacing(&source, &destination, &mut Some(&mut update), &|| false)?;
    assert_eq!(updates.first(), Some(&0));
    assert!(updates.iter().any(|&value| value > 0 && value < size));
    assert_eq!(updates.last(), Some(&size));
    assert_eq!(fs::metadata(destination.join("large"))?.len(), size);
    Ok(())
}

#[test]
fn lists_directories_first_and_preserves_non_utf8_paths() -> io::Result<()> {
    let tmp = tempfile::tempdir()?;
    fs::create_dir(tmp.path().join("z-dir"))?;
    fs::write(tmp.path().join("a.txt"), b"abc")?;
    fs::write(tmp.path().join(".hidden"), b"hidden")?;
    let encoded = std::ffi::OsString::from_vec(b"q-\xff".to_vec());
    fs::write(tmp.path().join(&encoded), b"binary name")?;
    let list = scan(tmp.path(), false)?;
    assert_eq!(list.entries.len(), 3);
    assert!(list.entries[0].kind == Kind::Directory);
    assert_eq!(list.entries[1].size, Some(3));
    assert_eq!(
        list.entries[2]
            .location
            .local_path()
            .unwrap()
            .file_name()
            .unwrap(),
        encoded
    );
    assert_eq!(list.entries[2].name, "q-\\xff");
    assert_eq!(scan(tmp.path(), true)?.entries.len(), 4);
    Ok(())
}

#[test]
fn mkdir_only_accepts_a_single_name() -> io::Result<()> {
    let tmp = tempfile::tempdir()?;
    for invalid in ["", "  ", ".", "..", "a/../b", "/other", "a\0b"] {
        assert_eq!(
            make_dir(tmp.path(), invalid).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }
    make_dir(tmp.path(), "новая папка")?;
    assert!(tmp.path().join("новая папка").is_dir());
    assert_eq!(
        make_dir(tmp.path(), "новая папка").unwrap_err().kind(),
        io::ErrorKind::AlreadyExists
    );
    Ok(())
}

#[test]
fn copy_tree_keeps_dangling_symlinks_and_regular_contents() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let src = root.path().join("source");
    let dst = root.path().join("target");
    fs::create_dir_all(src.join("nested"))?;
    fs::create_dir(&dst)?;
    fs::write(src.join("nested/item.txt"), b"keep me")?;
    symlink("../missing", src.join("nested/link"))?;
    copy_into(&src, &dst)?;
    assert_eq!(fs::read(dst.join("source/nested/item.txt"))?, b"keep me");
    assert_eq!(
        fs::read_link(dst.join("source/nested/link"))?,
        Path::new("../missing")
    );
    assert_eq!(fs::read_dir(&dst)?.count(), 1);
    Ok(())
}

#[test]
fn copy_and_move_do_not_overwrite_a_dangling_link() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let src = root.path().join("item");
    let dst = root.path().join("target");
    fs::create_dir(&dst)?;
    fs::write(&src, b"source")?;
    symlink("missing", dst.join("item"))?;
    assert_eq!(
        copy_into(&src, &dst).unwrap_err().kind(),
        io::ErrorKind::AlreadyExists
    );
    assert_eq!(
        move_into(&src, &dst).unwrap_err().kind(),
        io::ErrorKind::AlreadyExists
    );
    assert_eq!(fs::read_link(dst.join("item"))?, Path::new("missing"));
    assert_eq!(fs::read(src)?, b"source");
    Ok(())
}

#[test]
fn copy_cannot_go_inside_source_through_symlink() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let src = root.path().join("source");
    let inside = src.join("subdir");
    fs::create_dir_all(&inside)?;
    let alias = root.path().join("alias");
    symlink(&inside, &alias)?;
    assert_eq!(
        copy_into(&src, &alias).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
    assert_eq!(fs::read_dir(inside)?.count(), 0);
    Ok(())
}

#[test]
fn failed_copy_cleans_staged_tree_and_leaves_source_untouched() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let src = root.path().join("source");
    let dst = root.path().join("target");
    fs::create_dir(&src)?;
    fs::create_dir(&dst)?;
    fs::write(src.join("file"), b"source")?;
    rx::mknodat(
        rx::CWD,
        src.join("pipe"),
        rx::FileType::Fifo,
        Mode::RUSR | Mode::WUSR,
        0,
    )?;
    assert_eq!(
        copy_into(&src, &dst).unwrap_err().kind(),
        io::ErrorKind::Unsupported
    );
    assert_eq!(fs::read_dir(&dst)?.count(), 0);
    assert_eq!(fs::read(src.join("file"))?, b"source");
    Ok(())
}

#[test]
fn move_publishes_tree_on_same_filesystem() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let src = root.path().join("source");
    let dst = root.path().join("target");
    fs::create_dir(&src)?;
    fs::create_dir(&dst)?;
    fs::write(src.join("file"), b"contents")?;
    move_selected(
        &src,
        FileIdentity::from_path(&src)?,
        &dst,
        DirectoryIdentity::from_path(&dst)?,
        &mut TransferControl {
            verify: false,
            progress: &mut None,
            cancelled: &|| false,
            record_stage: None,
        },
    )
    .map_err(io::Error::other)?;
    assert!(!src.exists());
    assert_eq!(fs::read(dst.join("source/file"))?, b"contents");
    Ok(())
}

#[test]
fn move_to_replaced_directory_leaves_source_alone() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let source = root.path().join("source");
    let target = root.path().join("target");
    let renamed = root.path().join("original-target");
    fs::write(&source, b"unchanged")?;
    fs::create_dir(&target)?;
    let directory = DirectoryIdentity::from_path(&target)?;
    fs::rename(&target, &renamed)?;
    fs::create_dir(&target)?;
    assert!(
        move_selected(
            &source,
            FileIdentity::from_path(&source)?,
            &target,
            directory,
            &mut TransferControl {
                verify: false,
                progress: &mut None,
                cancelled: &|| false,
                record_stage: None
            },
        )
        .is_err()
    );
    assert_eq!(fs::read(&source)?, b"unchanged");
    assert_eq!(fs::read_dir(target)?.count(), 0);
    assert_eq!(fs::read_dir(renamed)?.count(), 0);
    Ok(())
}

#[test]
fn only_one_concurrent_copy_wins_a_destination_name() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let left = root.path().join("left");
    let right = root.path().join("right");
    let target = root.path().join("target");
    for dir in [&left, &right, &target] {
        fs::create_dir(dir)?;
    }
    fs::write(left.join("item"), b"left")?;
    fs::write(right.join("item"), b"right")?;
    let barrier = std::sync::Barrier::new(2);
    let (a, b) = std::thread::scope(|scope| {
        let a = scope.spawn(|| {
            barrier.wait();
            copy_into(&left.join("item"), &target)
        });
        let b = scope.spawn(|| {
            barrier.wait();
            copy_into(&right.join("item"), &target)
        });
        (a.join().unwrap(), b.join().unwrap())
    });
    let expected: &[u8] = match (a, b) {
        (Ok(()), Err(e)) if e.kind() == io::ErrorKind::AlreadyExists => b"left",
        (Err(e), Ok(())) if e.kind() == io::ErrorKind::AlreadyExists => b"right",
        other => panic!("expected a single winner: {other:?}"),
    };
    assert_eq!(fs::read(target.join("item"))?, expected);
    assert_eq!(fs::read_dir(target)?.count(), 1);
    Ok(())
}

#[test]
fn cross_device_move_does_not_remove_source() -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;

    let root = tempfile::tempdir()?;
    let Ok(target) = tempfile::tempdir_in("/dev/shm") else {
        return Ok(());
    };
    if fs::metadata(root.path())?.dev() == fs::metadata(target.path())?.dev() {
        return Ok(());
    }
    let source = root.path().join("item");
    fs::write(&source, b"safe")?;
    assert_eq!(
        move_into(&source, target.path()).unwrap_err().kind(),
        io::ErrorKind::CrossesDevices
    );
    assert_eq!(fs::read(&source)?, b"safe");
    assert!(!target.path().join("item").exists());
    Ok(())
}

#[test]
fn cross_device_move_can_be_cancelled_mid_file_without_publishing() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let Ok(target) = tempfile::tempdir_in("/dev/shm") else {
        return Ok(());
    };
    if fs::metadata(root.path())?.dev() == fs::metadata(target.path())?.dev() {
        return Ok(());
    }
    let source = root.path().join("source");
    fs::create_dir(&source)?;
    let original = source.join("large");
    let size = 9 * 1024 * 1024;
    File::create(&original)?.set_len(size)?;
    let cancelled = std::cell::Cell::new(false);
    let mut update = |name: &OsStr, copied, total| {
        assert_eq!(name, "large");
        if copied != 0 {
            assert!(copied < total);
            cancelled.set(true);
        }
    };
    let result = move_selected(
        &source,
        FileIdentity::from_path(&source)?,
        target.path(),
        DirectoryIdentity::from_path(target.path())?,
        &mut TransferControl {
            verify: false,
            progress: &mut Some(&mut update),
            cancelled: &|| cancelled.get(),
            record_stage: None,
        },
    );
    assert!(cancelled.get());
    assert!(result.is_err());
    assert_eq!(fs::metadata(original)?.len(), size);
    assert_eq!(fs::read_dir(target.path())?.count(), 0);
    Ok(())
}

#[test]
fn cross_device_move_cancelled_after_publication_keeps_both_copies() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let Ok(target) = tempfile::tempdir_in("/dev/shm") else {
        return Ok(());
    };
    if fs::metadata(root.path())?.dev() == fs::metadata(target.path())?.dev() {
        return Ok(());
    }
    let source = root.path().join("source");
    let published = target.path().join("source");
    fs::write(&source, b"complete data")?;
    let error = move_selected(
        &source,
        FileIdentity::from_path(&source)?,
        target.path(),
        DirectoryIdentity::from_path(target.path())?,
        &mut TransferControl {
            verify: false,
            progress: &mut None,
            cancelled: &|| published.is_file(),
            record_stage: None,
        },
    )
    .unwrap_err();
    assert!(error.to_string().contains("Копия создана."));
    assert_eq!(fs::read(&source)?, b"complete data");
    assert_eq!(fs::read(&published)?, b"complete data");
    assert_eq!(fs::read_dir(target.path())?.count(), 1);
    Ok(())
}

#[test]
fn move_copy_preserves_acl_xattrs_permissions_and_links() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let source = root.path().join("source");
    let target = root.path().join("target");
    fs::create_dir(&source)?;
    fs::create_dir(&target)?;
    fs::set_permissions(&source, fs::Permissions::from_mode(0o750))?;
    let path = source.join("file");
    fs::write(&path, b"content")?;
    fs::hard_link(&path, source.join("alias"))?;
    symlink("file", source.join("link"))?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o640))?;
    let file = File::open(&path)?;
    let mtime = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_500_000_000);
    file.set_times(FileTimes::new().set_modified(mtime))?;
    rx::fsetxattr(&file, "user.fixture", b"attribute", rx::XattrFlags::empty())?;
    // Linux POSIX access ACL with an explicit entry for a different user.
    let mut acl = 2u32.to_le_bytes().to_vec();
    let different_user = if file.metadata()?.uid() == 65534 {
        65533
    } else {
        65534
    };
    for (tag, permissions, id) in [
        (1u16, 6u16, u32::MAX),
        (2, 4, different_user),
        (4, 4, u32::MAX),
        (16, 4, u32::MAX),
        (32, 0, u32::MAX),
    ] {
        acl.extend(tag.to_le_bytes());
        acl.extend(permissions.to_le_bytes());
        acl.extend(id.to_le_bytes());
    }
    rx::fsetxattr(
        &file,
        "system.posix_acl_access",
        &acl,
        rx::XattrFlags::empty(),
    )?;
    assert!(copy_staged(
        (&source, FileIdentity::from_path(&source)?),
        (&target, DirectoryIdentity::from_path(&target)?),
        CopyIntent::Ordinary,
        true,
        &mut TransferControl {
            verify: false,
            progress: &mut None,
            cancelled: &|| false,
            record_stage: None,
        },
        &mut |_| CopyChoice::Skip,
    )?);
    let dest = target.join("source");
    let copied = File::open(dest.join("file"))?;
    let meta = copied.metadata()?;
    assert_eq!(meta.ino(), fs::metadata(dest.join("alias"))?.ino());
    assert_eq!(meta.nlink(), 2);
    assert_eq!(meta.mode() & 0o7777, 0o640);
    assert_eq!(meta.modified()?, mtime);
    assert_eq!(fs::metadata(&dest)?.mode() & 0o7777, 0o750);
    assert_eq!(fs::read_link(dest.join("link"))?, Path::new("file"));
    let mut actual = [0; 128];
    let len = rx::fgetxattr(&copied, "user.fixture", &mut actual[..])?;
    assert_eq!(&actual[..len], b"attribute");
    let len = rx::fgetxattr(&copied, "system.posix_acl_access", &mut actual[..])?;
    assert_eq!(&actual[..len], acl);
    assert_eq!(fs::read(dest.join("alias"))?, b"content");
    Ok(())
}

#[test]
fn identity_rejects_replaced_file() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let selected = root.path().join("selected");
    let replacement = root.path().join("replacement");
    fs::write(&selected, b"original")?;
    fs::write(&replacement, b"replacement")?;
    let identity = FileIdentity::from_path(&selected)?;
    identity.verify(&selected)?;

    fs::rename(&replacement, &selected)?;
    assert!(identity.verify(&selected).is_err());
    Ok(())
}

#[test]
fn copy_publication_falls_back_to_a_link_without_overwriting() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let staged = root.path().join("staged");
    let destination = root.path().join("destination");
    let unsupported = |_: &Path, _: &Path| Err(rustix::io::Errno::OPNOTSUPP.into());
    fs::write(&staged, b"complete copy")?;
    publish_copy(&staged, &destination, unsupported)?;
    assert_eq!(fs::read(&destination)?, b"complete copy");

    fs::remove_file(&staged)?;
    fs::write(&staged, b"second copy")?;
    assert_eq!(
        publish_copy(&staged, &destination, unsupported)
            .unwrap_err()
            .kind(),
        io::ErrorKind::AlreadyExists
    );
    assert_eq!(fs::read(&destination)?, b"complete copy");
    Ok(())
}

#[test]
fn detects_corruption_after_first_chunk_and_respects_cancellation() -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    let input = tempfile::tempfile()?;
    let output = tempfile::tempfile()?;
    let size = 262145;
    input.set_len(size)?;
    output.set_len(size)?;
    verify_bytes(&input, &output, size, &|| false)?;
    assert!(verify_bytes(&input, &output, size, &|| true).is_err());
    output.write_all_at(b"x", size - 1)?;
    assert!(verify_bytes(&input, &output, size, &|| false).is_err());
    Ok(())
}
