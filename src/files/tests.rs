use super::*;
use std::os::unix::ffi::OsStringExt;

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
    let copy = |choice| {
        copy_with_conflicts(
            &source,
            &target,
            identity,
            &mut None,
            &|| false,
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
fn replacement_rejects_changed_target_and_preserves_cancelled_copy() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let source = root.path().join("file");
    let target = root.path().join("target");
    fs::create_dir(&target)?;
    let destination = target.join("file");
    fs::write(&source, b"new")?;
    fs::write(&destination, b"old")?;
    let identity = DirectoryIdentity::from_path(&target)?;
    let result = copy_with_conflicts(
        &source,
        &target,
        identity,
        &mut None,
        &|| false,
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
        &source,
        &target,
        identity,
        &mut Some(&mut progress),
        &|| cancelled.get(),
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
        copy_interruptible(&source, &target, &mut Some(&mut progress), &|| cancelled
            .get())
        .is_err()
    );
    assert_eq!(fs::read_dir(&target)?.count(), 0);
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
    copy_with_progress(&source, &destination, &mut Some(&mut update))?;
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
    move_into(&src, &dst)?;
    assert!(!src.exists());
    assert_eq!(fs::read(dst.join("source/file"))?, b"contents");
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
