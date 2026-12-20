use std::os::unix::{
    ffi::OsStrExt,
    fs::{PermissionsExt, symlink},
};

use super::*;
use crate::settings::NetworkFavorite;
use serde_json::json;

fn settings(raw: &str) -> Settings {
    Settings {
        data: parse(raw).unwrap(),
    }
}

fn layout() -> WindowLayout {
    WindowLayout {
        width: 918,
        height: 510,
        divider: Some(380),
        maximized: false,
        compact: [false, true],
    }
}

fn source() -> Settings {
    let settings = settings(
        "[Options]\ntabs=true\nrail=false\nappearance=4\nfont-family=Sans\ntext-color=#bce5ff\n",
    );
    settings.set_window_transparency(35);
    settings.set_rail_width(78);
    settings.set(OptionId::ParentRow, true);
    settings.set_number("history-limit", 35);
    settings.set_number("font-scale", 115);
    settings.set_shortcut("copy", "<Control>g");
    settings.set_pinned_commands(Some("compare-directories"));
    let favorite = Path::new(std::ffi::OsStr::from_bytes(b"/not-installed/caf\xe9 %"));
    settings.set_favorites([favorite]);
    settings.set_commands(&["local command history".into()]);
    settings.set_directory(0, Some(Path::new("/private/session")));
    settings.set_tabs(0, [Path::new("/private/tab")]);
    settings.set_directory_history(0, [Path::new("/private/recent")]);
    settings.set_wdx_plugins(&["/private/old-plugin.wdx".into()]);
    settings.data.set_string("Unknown", "key", "not portable");
    settings.set_search("Мой шаблон", Some(&["*.rs".into(), "/src".into()]));
    settings.set_network_favorites(&[NetworkFavorite {
        name: "My server".into(),
        root: super::super::RemoteUri::parse("sftp://login@nas.example/").unwrap(),
        last: super::super::RemoteUri::parse("sftp://login@nas.example/last").unwrap(),
        pinned: true,
        suppressed: false,
        resources: Vec::new(),
        dismissed_resources: Vec::new(),
    }]);
    let local = json!({"tabs": ["file:///tmp/local"], "selected": 0});
    let mixed = json!({
        "tabs": ["sftp://login@nas.example/docs", "file:///tmp/docs"],
        "selected": 1
    });
    let remote = json!({"tabs": ["sftp://login@nas.example/src"], "selected": 0});
    settings.data.set_string(
        "Workspaces",
        "sets-v1",
        &json!([
            {"name": "mixed", "active": 0, "panes": [mixed, local]},
            {"name": "remote only", "active": 1, "panes": [remote, local]},
        ])
        .to_string(),
    );
    settings
}

#[test]
fn portable_settings_round_trip_without_history_plugins_or_network() -> io::Result<()> {
    let source = source();
    let raw = source.export_backup(layout(), false)?;
    for private in ["nas.example", "local command", "/private/", "[Unknown]"] {
        assert!(!raw.contains(private), "{private}");
    }
    assert!(raw.contains("text-color=#BCE5FF"));
    let backup = SettingsBackup::from_bytes(raw.as_bytes())?;
    assert!(!backup.includes_network());

    let dest = settings(
        "[Options]\nfont-family=Old font\ntext-color=#AAAAAA\nrail=true\nunknown-key=my value\n\
         [Session]\nleft=file:///target/current\n\
         [Left history]\n0=file:///target/history\n\
         [Commands]\n0=target history\n\
         [Favorites]\n0=file:///target/old-favorite\n\
         [Network favorite 0]\nname=target server\nroot=smb://target.example/share/\n\
         [WDX]\n0=/target/plugin.wdx\n",
    );
    dest.set_search("Old", Some(&["*.txt".into()]));
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("settings.ini");
    dest.import_backup_at(&backup, true, &path)?;
    let saved = fs::read_to_string(&path)?;
    assert_eq!(dest.data.to_data().as_str(), saved);
    assert!(dest.get(OptionId::Tabs));
    assert!(!dest.get(OptionId::Rail));
    assert_eq!(dest.appearance(), 4);
    assert_eq!(dest.font_family().as_deref(), Some("Sans"));
    assert_eq!(dest.text_color(), TextColor::parse("#BCE5FF"));
    assert_eq!(settings(&saved).text_color(), dest.text_color());
    assert_eq!(dest.window_transparency(), 35);
    assert_eq!(settings(&saved).window_transparency(), 35);
    assert_eq!(dest.rail_width(), 78);
    assert_eq!(settings(&saved).rail_width(), 78);
    assert!(settings(&saved).get(OptionId::ParentRow));
    assert_eq!(dest.number("font-scale"), Some(115));
    assert_eq!(dest.history_limit(), 35);
    assert_eq!(dest.shortcut("copy").as_deref(), Some("<Control>g"));
    assert_eq!(
        dest.pinned_commands().as_deref(),
        Some("compare-directories")
    );
    assert_eq!(dest.layout().width, 918);
    assert_eq!(dest.layout().height, 510);
    assert_eq!(dest.layout().divider, Some(380));
    assert_eq!(dest.layout().compact, [false, true]);
    assert!(dest.has_imported_layout());
    assert!(!dest.get(OptionId::KeepLayout));
    assert_eq!(
        dest.favorites().collect::<Vec<_>>(),
        source.favorites().collect::<Vec<_>>()
    );
    assert_eq!(dest.search_names(), ["Мой шаблон"]);
    assert_eq!(dest.search_values("Мой шаблон"), ["*.rs", "/src"]);
    let sets = dest.workspaces();
    assert_eq!(sets.len(), 1);
    assert_eq!(sets[0].name, "mixed");
    assert_eq!(sets[0].panes[0].selected, 0);
    assert_eq!(sets[0].panes[0].tabs, [Folder::Local("/tmp/docs".into())]);

    assert!(saved.contains("left=file:///target/current"));
    assert_eq!(dest.commands(), ["target history"]);
    assert_eq!(dest.wdx_plugins(), ["/target/plugin.wdx"]);
    assert_eq!(dest.network_favorites()[0].name, "target server");
    assert_eq!(
        dest.directory_history(0).collect::<Vec<_>>(),
        [Path::new("/target/history")]
    );
    assert!(saved.contains("unknown-key=my value"));
    assert!(!saved.contains(HEADER));
    assert!(!saved.contains("old-favorite"));
    Ok(())
}

#[test]
fn personal_search_template_preserves_extended_search_values_in_backup() -> io::Result<()> {
    let source = settings("");
    let mut values = vec![String::new(); SEARCH_VALUE_COUNT];
    values[0] = "*.txt;*.md|draft*".into();
    values[1] = "/home/user".into();
    values[8] = "5 мин".into();
    values[10] = "2".into(); // Mask-list mode in the old regex slot.
    values[24] = "4".into(); // Do not match symlinks.
    source.set_search("My copy", Some(&values));
    let raw = source.export_backup(layout(), false)?;
    let backup = SettingsBackup::from_bytes(raw.as_bytes())?;
    assert_eq!(backup.profile.search_names(), ["My copy"]);
    assert_eq!(backup.profile.search_values("My copy"), values);
    Ok(())
}

#[test]
fn backup_without_text_color_uses_the_theme_default() -> io::Result<()> {
    let legacy = settings("[Options]\nappearance=3\n").export_backup(layout(), false)?;
    assert!(!legacy.contains(TEXT_COLOR_KEY));
    let backup = SettingsBackup::from_bytes(legacy.as_bytes())?;

    let dest = settings("[Options]\ntext-color=#55DDAA\n");
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("settings.ini");
    dest.import_backup_at(&backup, false, &path)?;
    assert_eq!(dest.appearance(), 3);
    assert_eq!(dest.text_color(), None);
    assert!(!fs::read_to_string(path)?.contains(TEXT_COLOR_KEY));
    Ok(())
}

#[test]
fn invalid_text_color_is_not_applied_or_imported() {
    for value in ["", "red", "#abc", "#12345678", "#12ZZ34", "#112233;"] {
        let invalid = format!("[Options]\ntext-color={value}\n");
        assert_eq!(settings(&invalid).text_color(), None);
        let backup = format!(
            "{invalid}[Session]\nwidth=900\nheight=610\n[{HEADER}]\nversion=1\nnetwork=false\n"
        );
        assert!(
            SettingsBackup::from_bytes(backup.as_bytes()).is_err(),
            "{value}"
        );
    }
    let dest = settings("[Options]\nappearance=4\ntext-color=#55DDAA\n");
    dest.reset_preferences();
    assert_eq!(dest.appearance(), 0);
    assert_eq!(dest.text_color(), None);
}

#[test]
fn window_transparency_uses_safe_limits_and_resets() -> io::Result<()> {
    use crate::settings::MAX_WINDOW_TRANSPARENCY;

    let profile = settings("");
    assert_eq!(profile.window_transparency(), 0);
    profile.set_window_transparency(-1);
    assert_eq!(profile.window_transparency(), 0);
    profile.set_window_transparency(100);
    assert_eq!(profile.window_transparency(), MAX_WINDOW_TRANSPARENCY);
    profile
        .data
        .set_integer("Options", WINDOW_TRANSPARENCY_KEY, i32::MAX);
    assert_eq!(profile.window_transparency(), MAX_WINDOW_TRANSPARENCY);
    let raw = profile.export_backup(layout(), false)?;
    let backup = SettingsBackup::from_bytes(raw.as_bytes())?;
    assert_eq!(
        backup.profile.window_transparency(),
        MAX_WINDOW_TRANSPARENCY
    );
    profile.reset_preferences();
    assert_eq!(profile.window_transparency(), 0);
    Ok(())
}

#[test]
fn older_backup_restores_an_opaque_window() -> io::Result<()> {
    let raw = settings("").export_backup(layout(), false)?;
    let backup = SettingsBackup::from_bytes(raw.as_bytes())?;
    let dest = settings("");
    dest.set_window_transparency(50);
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("settings.ini");
    dest.import_backup_at(&backup, false, &path)?;
    assert_eq!(dest.window_transparency(), 0);
    assert_eq!(
        settings(&fs::read_to_string(path)?).window_transparency(),
        0
    );
    Ok(())
}

#[test]
fn panel_preferences_use_safe_limits_and_default_when_missing() -> io::Result<()> {
    use crate::settings::{DEFAULT_RAIL_WIDTH, MAX_RAIL_WIDTH, MIN_RAIL_WIDTH};

    let profile = settings("");
    assert_eq!(profile.rail_width(), DEFAULT_RAIL_WIDTH);
    assert!(!profile.get(OptionId::ParentRow));
    profile.set_rail_width(0);
    assert_eq!(profile.rail_width(), MIN_RAIL_WIDTH);
    profile
        .data
        .set_integer("Options", RAIL_WIDTH_KEY, i32::MAX);
    let raw = profile.export_backup(layout(), false)?;
    let backup = SettingsBackup::from_bytes(raw.as_bytes())?;
    assert_eq!(backup.profile.rail_width(), MAX_RAIL_WIDTH);

    let raw = settings("").export_backup(layout(), false)?;
    let legacy = SettingsBackup::from_bytes(raw.as_bytes())?;
    profile.set(OptionId::ParentRow, true);
    let dir = tempfile::tempdir()?;
    profile.import_backup_at(&legacy, false, &dir.path().join("settings.ini"))?;
    assert_eq!(profile.rail_width(), DEFAULT_RAIL_WIDTH);
    assert!(!profile.get(OptionId::ParentRow));

    profile.set_rail_width(120);
    profile.set(OptionId::ParentRow, true);
    profile.reset_preferences();
    assert_eq!(profile.rail_width(), DEFAULT_RAIL_WIDTH);
    assert!(!profile.get(OptionId::ParentRow));
    Ok(())
}

#[test]
fn network_backup_requires_opt_in_for_restore_and_does_not_replay_unrelated_groups()
-> io::Result<()> {
    let source = source();
    let raw = source.export_backup(layout(), true)?;
    let injected = parse(&raw)?;
    injected.set_string("Commands", "0", "untrusted command");
    injected.set_string("WDX", "0", "/untrusted/library.wdx");
    injected.set_string("Shortcuts", "future-action", "unexpected shortcut");
    injected.set_string("Options", "future-key", "unexpected option");
    let backup = SettingsBackup::from_bytes(injected.to_data().as_bytes())?;
    assert!(backup.includes_network());

    let fresh = settings("");
    let dir = tempfile::tempdir()?;
    let target = dir.path().join("settings.ini");
    fresh.import_backup_at(&backup, false, &target)?;
    assert!(fresh.network_favorites().is_empty());
    assert_eq!(fresh.workspaces().len(), 1);
    fresh.import_backup_at(&backup, true, &target)?;
    assert_eq!(fresh.network_favorites()[0].name, "My server");
    assert!(fresh.network_favorites()[0].pinned);
    assert_eq!(fresh.workspaces(), source.workspaces());
    assert!(fresh.commands().is_empty());
    assert!(fresh.wdx_plugins().is_empty());
    assert!(fresh.shortcut("future-action").is_none());
    assert!(!fs::read_to_string(&target)?.contains("future-key"));
    Ok(())
}

#[test]
fn network_backup_preserves_keepass_configuration_but_not_a_master_password() -> io::Result<()> {
    let source = source();
    source.set_keepass_database(Some(Path::new("/home/test/vault.kdbx")));
    source.set_keepass_enabled(true);
    let raw = source.export_backup(layout(), true)?;
    assert!(raw.contains("[KeePass]"));
    assert!(raw.contains("database=/home/test/vault.kdbx"));
    assert!(raw.contains("enabled=true"));
    assert!(!raw.to_lowercase().contains("master"));
    assert!(!raw.contains("password"));

    let backup = SettingsBackup::from_bytes(raw.as_bytes())?;
    let dest = settings("");
    let dir = tempfile::tempdir()?;
    dest.import_backup_at(&backup, true, &dir.path().join("settings.ini"))?;
    assert!(dest.keepass_enabled());
    assert_eq!(
        dest.keepass_database(),
        Some(Path::new("/home/test/vault.kdbx").to_path_buf())
    );
    Ok(())
}

#[test]
fn keepass_enabled_without_a_database_is_rejected() {
    let mut raw = source().export_backup(layout(), true).unwrap();
    raw.push_str(
        "
[KeePass]
enabled=true
",
    );
    assert!(SettingsBackup::from_bytes(raw.as_bytes()).is_err());
}

#[test]
fn rejects_truncated_foreign_malformed_and_oversized_backups() -> io::Result<()> {
    let raw = source().export_backup(layout(), false)?;
    let truncated = raw.split_once(&format!("[{HEADER}]")).unwrap().0;
    let bad = [
        truncated.to_owned(),
        raw.replace("version=1", "version=2"),
        raw.replace("tabs=true", "tabs=invalid"),
        raw.replace("window-transparency=35", "window-transparency=invalid"),
        raw.replace("rail-width=78", "rail-width=invalid"),
        raw.replace("width=918", "width=not a number"),
        raw.replace("file:///not-installed/", "https://external.example/"),
        format!("{raw}\0"),
    ];
    for value in bad {
        assert!(SettingsBackup::from_bytes(value.as_bytes()).is_err());
    }
    assert!(SettingsBackup::from_bytes(&[0xff]).is_err());
    assert!(SettingsBackup::from_bytes(&vec![0; MAX_SETTINGS_BYTES]).is_err());
    Ok(())
}

#[test]
fn backup_cannot_store_inline_network_credentials() -> io::Result<()> {
    let raw = source().export_backup(layout(), true)?;
    let remote = "sftp://login:password@nas.example/";
    let bad = raw.replacen(
        "root=sftp://login@nas.example/",
        &format!("root={remote}"),
        1,
    );
    assert!(SettingsBackup::from_bytes(bad.as_bytes()).is_err());
    let bad = raw.replace("sftp://login@nas.example/docs", &format!("{remote}docs"));
    assert!(SettingsBackup::from_bytes(bad.as_bytes()).is_err());
    let bad = raw.replace(
        "last=sftp://login@nas.example/last",
        &format!("last={remote}last"),
    );
    let safe = SettingsBackup::from_bytes(bad.as_bytes())?;
    assert!(!safe.profile.data.to_data().contains("password"));
    Ok(())
}

fn sftp_password() -> serde_json::Value {
    json!({
        "attributes": {
            "xdg:schema": "org.gnome.keyring.NetworkPassword",
            "server": "nas.example",
            "protocol": "sftp",
            "user": "login",
            "authtype": "password",
        },
        "password": "synthetic-only-пароль",
    })
}

#[test]
fn encrypted_backup_authenticates_passwords_and_profile() -> io::Result<()> {
    const PASSPHRASE: &str = "a separate test passphrase";
    let raw = source().export_backup(layout(), true)?;
    let record = sftp_password();
    let saved = serde_json::from_value(record.clone()).unwrap();
    let sealed = EncryptedBackup::seal(&raw, &[saved], PASSPHRASE)?;
    assert!(EncryptedBackup::is_encrypted(&sealed));
    for value in ["nas.example", "synthetic-only", "[Options]", PASSPHRASE] {
        assert!(
            !sealed
                .windows(value.len())
                .any(|part| part == value.as_bytes())
        );
    }
    let (settings, passwords) = EncryptedBackup::open(&sealed, PASSPHRASE)?;
    assert_eq!(settings, raw);
    assert_eq!(serde_json::to_value(&passwords).unwrap(), json!([record]));
    assert!(
        SettingsBackup::from_bytes(settings.as_bytes())?
            .password_scope()
            .validates(&passwords)
    );
    assert!(EncryptedBackup::open(&sealed, "incorrect test passphrase").is_err());
    let mut modified = sealed.clone();
    let last = modified.last_mut().unwrap();
    *last ^= 0x80;
    assert!(EncryptedBackup::open(&modified, PASSPHRASE).is_err());
    assert!(EncryptedBackup::open(&sealed[..sealed.len() - 1], PASSPHRASE).is_err());
    assert!(EncryptedBackup::open(&sealed[..40], PASSPHRASE).is_err());

    let mut newer = sealed;
    let version = b"ar4yCommander encrypted backup ".len();
    newer[version] = b'2';
    assert!(EncryptedBackup::is_encrypted(&newer));
    assert!(EncryptedBackup::open(&newer, PASSPHRASE).is_err());
    Ok(())
}

#[test]
fn encrypted_backup_limits_passwords_to_transferred_favorites() -> io::Result<()> {
    let settings = source().export_backup(layout(), true)?;
    let scope = SettingsBackup::from_bytes(settings.as_bytes())?.password_scope();
    let saved = |value| serde_json::from_value(value).unwrap();
    let valid = sftp_password();
    assert!(scope.validates(&[saved(valid.clone())]));
    assert!(!scope.validates(&[saved(valid.clone()), saved(valid.clone())]));
    for (key, value) in [
        ("server", "other.example"),
        ("port", "22"),
        ("user", "other-user"),
        ("xdg:schema", "org.example.OtherApplication"),
        ("authtype", "publickey"),
        ("object", "/home/login/.ssh/id_ed25519"),
    ] {
        let mut wrong = valid.clone();
        wrong["attributes"][key] = json!(value);
        assert!(!scope.validates(&[saved(wrong)]), "{key}");
    }
    let local_only = source().export_backup(layout(), false)?;
    assert!(
        EncryptedBackup::seal(&local_only, &[saved(valid.clone())], "a long passphrase").is_err()
    );
    assert!(EncryptedBackup::seal(&settings, &[saved(valid)], "too short").is_err());
    Ok(())
}

#[test]
fn failed_import_does_not_change_live_settings() -> io::Result<()> {
    let dest = settings("[Options]\ntabs=false\n");
    let before = dest.data.to_data();
    let dir = tempfile::tempdir()?;
    let raw = source().export_backup(layout(), false)?;
    let backup = SettingsBackup::from_bytes(raw.as_bytes())?;
    // The final rename cannot replace a directory, even with a valid candidate.
    assert!(dest.import_backup_at(&backup, false, dir.path()).is_err());
    assert!(dir.path().is_dir());
    assert_eq!(dest.data.to_data(), before);
    Ok(())
}

#[test]
fn backup_files_are_private_and_cannot_overwrite_the_active_config() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let profile = dir.path().join("profile");
    fs::create_dir(&profile)?;
    let active = profile.join("settings.ini");
    fs::write(&active, "do not replace")?;
    let alias = dir.path().join("alias");
    symlink(&profile, &alias)?;
    let raw = source().export_backup(layout(), false)?;
    assert!(
        SettingsBackup::write_at(&alias.join("settings.ini"), raw.as_bytes(), &active).is_err()
    );
    assert_eq!(fs::read_to_string(&active)?, "do not replace");
    let copy = dir.path().join("settings-copy.ini");
    SettingsBackup::write_at(&copy, raw.as_bytes(), &active)?;
    assert_eq!(fs::metadata(&copy)?.permissions().mode() & 0o777, 0o600);
    assert_eq!(SettingsBackup::read_bytes(&copy)?, raw.as_bytes());
    let linked = dir.path().join("linked.ini");
    symlink(&copy, &linked)?;
    assert!(SettingsBackup::write_at(&linked, raw.as_bytes(), &active).is_err());
    assert!(SettingsBackup::read_bytes(&linked).is_err());
    assert!(SettingsBackup::read_bytes(dir.path()).is_err());
    fs::File::options()
        .write(true)
        .open(&copy)?
        .set_len(MAX_SETTINGS_BYTES as u64)?;
    assert!(SettingsBackup::read_bytes(&copy).is_err());
    Ok(())
}

#[test]
fn vault_migrates_to_clean_home_without_replacing_a_database() -> io::Result<()> {
    use crate::settings::{NetworkCredential, network_keepass as vault};
    use zeroize::Zeroizing;
    let old = tempfile::tempdir()?;
    let new = tempfile::tempdir()?;
    let database = old.path().join("passwords.kdbx");
    let master = "synthetic vault master";
    let backup_password = "synthetic backup password";
    let access = vault::DatabaseAccess::new(Zeroizing::new(master.into()), None)?;
    let profile = source();
    assert!(!profile.password_store_chosen());
    vault::create_database(&database, &access)?;
    assert!(vault::create_database(&database, &access).is_err());
    let server = profile.network_favorites().remove(0).root;
    vault::store_password(
        &database,
        &access,
        &server,
        &NetworkCredential {
            username: Some("login".into()),
            domain: None,
            password: Zeroizing::new("synthetic secret".into()),
        },
    )?;
    profile.set_keepass_database(Some(&database));
    profile.set_keepass_enabled(true);
    let sealed = EncryptedBackup::seal_vault(
        &profile.export_backup(layout(), true)?,
        &database,
        &access,
        backup_password,
    )?;
    let file = new.path().join("copy.ar4ybackup");
    SettingsBackup::write_at(&file, &sealed, &old.path().join("settings.ini"))?;
    drop(old);
    let mut sealed = SettingsBackup::read_bytes(&file)?;
    for private in [master, "nas.example", "synthetic secret"] {
        assert!(
            !sealed
                .windows(private.len())
                .any(|w| w == private.as_bytes())
        );
    }
    assert!(EncryptedBackup::open_vault(&sealed, "wrong").is_err());
    assert!(EncryptedBackup::open_vault(&sealed, master).is_err());
    let opened = EncryptedBackup::open_vault(&sealed, backup_password)?;
    *sealed.last_mut().unwrap() ^= 1;
    assert!(EncryptedBackup::open_vault(&sealed, backup_password).is_err());
    let (raw, restored_master, keyfile, bytes) = opened.into_parts();
    assert_eq!(restored_master.as_str(), master);
    assert!(keyfile.is_none());
    let backup = SettingsBackup::from_bytes(raw.as_bytes())?;
    let target = new.path().join("passwords.kdbx");
    let (path, restored_keyfile) = vault::restore_vault_with_keyfile(&target, &bytes, None)?;
    assert_eq!(path, target);
    assert!(restored_keyfile.is_none());
    assert_ne!(
        vault::restore_vault_with_keyfile(&target, b"other", None)?.0,
        target
    );
    assert_eq!(
        std::fs::metadata(&path)?.permissions().mode() & 0o777,
        0o600
    );
    backup.attach_vault(&path, None)?;
    let dest = settings("");
    let config = new.path().join("settings.ini");
    dest.import_backup_at(&backup, true, &config)?;
    let restored = settings(&fs::read_to_string(config)?);
    assert!(restored.keepass_enabled() && !restored.keepass_fallback());
    assert_eq!(restored.keepass_database(), Some(path.clone()));
    let folder = restored.network_favorites().remove(0).last;
    let accounts = vault::lookup_accounts(&path, &access, &folder)?;
    assert_eq!(accounts[0].password.as_str(), "synthetic secret");
    Ok(())
}

#[test]
fn keyfile_vault_migrates_with_an_independent_backup_password() -> io::Result<()> {
    use crate::settings::{NetworkCredential, network_keepass as vault};
    use zeroize::Zeroizing;
    let old = tempfile::tempdir()?;
    let new = tempfile::tempdir()?;
    let database = old.path().join("passwords.kdbx");
    let keyfile = old.path().join("passwords.key");
    let keyfile_bytes = b"synthetic keyfile material 0123456789";
    std::fs::write(&keyfile, keyfile_bytes)?;
    let master = "synthetic master";
    let backup_password = "another backup password";
    let access = vault::DatabaseAccess::new(Zeroizing::new(master.into()), Some(keyfile.clone()))?;
    let profile = source();
    vault::create_database(&database, &access)?;
    let server = profile.network_favorites().remove(0).root;
    vault::store_password(
        &database,
        &access,
        &server,
        &NetworkCredential {
            username: Some("login".into()),
            domain: None,
            password: Zeroizing::new("keyfile secret".into()),
        },
    )?;
    profile.set_keepass_database(Some(&database));
    profile.set_keepass_keyfile(Some(&keyfile));
    profile.set_keepass_enabled(true);
    let sealed = EncryptedBackup::seal_vault(
        &profile.export_backup(layout(), true)?,
        &database,
        &access,
        backup_password,
    )?;
    assert!(
        !sealed
            .windows(keyfile_bytes.len())
            .any(|window| window == keyfile_bytes)
    );
    let opened = EncryptedBackup::open_vault(&sealed, backup_password)?;
    let (raw, restored_master, restored_keyfile_bytes, bytes) = opened.into_parts();
    assert_eq!(restored_master.as_str(), master);
    assert_eq!(
        restored_keyfile_bytes.as_deref().map(Vec::as_slice),
        Some(keyfile_bytes.as_slice())
    );
    let backup = SettingsBackup::from_bytes(raw.as_bytes())?;
    let target = new.path().join("passwords.kdbx");
    let (path, restored_keyfile) = vault::restore_vault_with_keyfile(
        &target,
        &bytes,
        restored_keyfile_bytes.as_deref().map(Vec::as_slice),
    )?;
    assert_eq!(path, target);
    let restored_keyfile = restored_keyfile.expect("restored keyfile");
    assert_eq!(restored_keyfile, new.path().join("passwords.keyfile"));
    assert_eq!(std::fs::read(&restored_keyfile)?, keyfile_bytes);
    backup.attach_vault(&path, Some(&restored_keyfile))?;
    let dest = settings("");
    let config = new.path().join("settings.ini");
    dest.import_backup_at(&backup, true, &config)?;
    let restored = settings(&fs::read_to_string(config)?);
    assert_eq!(restored.keepass_keyfile(), Some(restored_keyfile.clone()));
    let restored_access =
        vault::DatabaseAccess::new(Zeroizing::new(master.into()), Some(restored_keyfile))?;
    let folder = restored.network_favorites().remove(0).last;
    let accounts = vault::lookup_accounts(&path, &restored_access, &folder)?;
    assert_eq!(accounts[0].password.as_str(), "keyfile secret");
    Ok(())
}

#[test]
fn automatic_installation_requires_local_consent() -> io::Result<()> {
    let source = source();
    source.set(OptionId::AutoInstall, true);
    let text = source.export_backup(layout(), true)?;
    assert!(!text.contains("auto-install-updates"));
    let forged = text.replace("[Options]", "[Options]\nauto-install-updates=true");
    let backup = SettingsBackup::from_bytes(forged.as_bytes())?;
    assert!(!backup.profile.get(OptionId::AutoInstall));
    Ok(())
}
