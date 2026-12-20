use std::{
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
};

use gtk::glib;
use keepass::{
    Database, DatabaseKey,
    db::{Entry, Group, Node, Value},
};
use rustix::fs::{Mode, OFlags};
use zeroize::Zeroizing;

use super::network_passwords::{Endpoint, NetworkCredential};
use crate::locations::RemoteUri;

const GROUP_NAME: &str = "ar4yCommander";
const TITLE: &str = "Title";
const USERNAME: &str = "UserName";
const PASSWORD: &str = "Password";
const URL: &str = "URL";
const NOTES: &str = "Notes";
const CUSTOM_ENDPOINT: &str = "ar4yCommanderEndpoint";
const CUSTOM_DOMAIN: &str = "ar4yCommanderDomain";
const CREATED_NOTE: &str = "Сетевой пароль ar4yCommander";
const MAX_KDBX_BYTES: u64 = 64 * 1024 * 1024;
const MAX_KEYFILE_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Clone)]
pub(crate) struct DatabaseAccess {
    master: Zeroizing<String>,
    keyfile: Option<PathBuf>,
}

impl DatabaseAccess {
    pub(crate) fn new(master: Zeroizing<String>, keyfile: Option<PathBuf>) -> io::Result<Self> {
        if master.len() > 1024 || (master.is_empty() && keyfile.is_none()) {
            return Err(invalid_access());
        }
        if let Some(keyfile) = &keyfile {
            let value = keyfile.to_str().ok_or_else(invalid_access)?;
            if super::valid_keepass_keyfile_path(value).is_none() {
                return Err(invalid_access());
            }
        }
        Ok(Self { master, keyfile })
    }

    pub(crate) fn master(&self) -> &str {
        &self.master
    }

    pub(crate) fn keyfile(&self) -> Option<&Path> {
        self.keyfile.as_deref()
    }
}

pub(crate) fn lookup_accounts(
    path: &Path,
    access: &DatabaseAccess,
    address: &RemoteUri,
) -> io::Result<Vec<NetworkCredential>> {
    let endpoint = Endpoint::parse(address).ok_or_else(invalid)?;
    let db = open_database(path, access)?;
    let mut matches = Vec::new();
    visit_entries(&db.root, &mut |entry| {
        if let Some(score) = entry_score(entry, &endpoint) {
            if let Ok(account) = read_account(entry) {
                matches.push((score, account));
            }
        }
    });
    matches.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
    Ok(matches.into_iter().map(|(_, account)| account).collect())
}

#[cfg(test)]
fn lookup_password(
    path: &Path,
    access: &DatabaseAccess,
    address: &RemoteUri,
) -> io::Result<Option<NetworkCredential>> {
    Ok(lookup_accounts(path, access, address)?.into_iter().next())
}

fn read_account(entry: &Entry) -> io::Result<NetworkCredential> {
    let password = entry
        .get_password()
        .filter(|value| valid_password(value))
        .ok_or_else(invalid)?;
    let username = entry
        .get_username()
        .filter(|value| valid_identity(value))
        .map(str::to_owned);
    let domain = entry
        .get(CUSTOM_DOMAIN)
        .filter(|value| valid_identity(value))
        .map(str::to_owned);
    Ok(NetworkCredential {
        username,
        domain,
        password: Zeroizing::new(password.to_owned()),
    })
}

pub(crate) fn default_path() -> PathBuf {
    glib::user_data_dir().join("ar4ycommander/passwords.kdbx")
}

pub(crate) fn validated_snapshot(path: &Path, access: &DatabaseAccess) -> io::Result<Vec<u8>> {
    let bytes = snapshot(path)?.ok_or_else(open_error)?;
    validate_bytes(&bytes, access)?;
    Ok(bytes)
}

pub(crate) fn keyfile_snapshot(path: &Path) -> io::Result<Zeroizing<Vec<u8>>> {
    read_keyfile(path)
}

pub(crate) fn validate_bytes(bytes: &[u8], access: &DatabaseAccess) -> io::Result<()> {
    let keyfile = access.keyfile().map(read_keyfile).transpose()?;
    validate_bytes_with_keyfile(
        bytes,
        access.master(),
        keyfile.as_deref().map(Vec::as_slice),
    )
}

pub(crate) fn validate_bytes_with_keyfile(
    bytes: &[u8],
    master: &str,
    keyfile: Option<&[u8]>,
) -> io::Result<()> {
    if bytes.is_empty() || bytes.len() as u64 > MAX_KDBX_BYTES {
        return Err(open_error());
    }
    decode(bytes, master, keyfile).map(drop)
}

pub(crate) fn create_database(path: &Path, access: &DatabaseAccess) -> io::Result<()> {
    if !access.master.is_empty()
        && (access.master.chars().count() < 12 || access.master.len() > 1024)
    {
        return Err(io::Error::other(crate::tr!(
            "Мастер-пароль базы должен содержать не менее 12 символов."
        )));
    }
    fs::create_dir_all(path.parent().ok_or_else(open_error)?)?;
    let db = new_database(path)?;
    let key = database_key(access.master(), access.keyfile())?;
    let mut output = Vec::new();
    db.save(&mut output, key).map_err(|_| open_error())?;
    commit_database(path, None, &output)
}

pub(crate) fn restore_vault_with_keyfile(
    path: &Path,
    bytes: &[u8],
    keyfile: Option<&[u8]>,
) -> io::Result<(PathBuf, Option<PathBuf>)> {
    let dir = path.parent().ok_or_else(open_error)?;
    fs::create_dir_all(dir)?;
    for index in 0..1000 {
        let target = if index == 0 {
            path.to_owned()
        } else {
            dir.join(format!("passwords-restored-{index}.kdbx"))
        };
        let keyfile_target = keyfile.map(|_| target.with_extension("keyfile"));
        if keyfile_target
            .as_ref()
            .is_some_and(|target| fs::symlink_metadata(target).is_ok())
        {
            continue;
        }
        match commit_database(&target, None, bytes) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
        let Some((bytes, keyfile_target)) = keyfile.zip(keyfile_target) else {
            return Ok((target, None));
        };
        if let Err(error) = write_new_private(&keyfile_target, bytes) {
            let _ = fs::remove_file(&target);
            if error.kind() == io::ErrorKind::AlreadyExists {
                continue;
            }
            return Err(error);
        }
        return Ok((target, Some(keyfile_target)));
    }
    Err(open_error())
}

pub(crate) fn validate_database(path: &Path, access: &DatabaseAccess) -> io::Result<()> {
    open_database(path, access).map(drop)
}

pub(crate) fn store_password(
    path: &Path,
    access: &DatabaseAccess,
    address: &RemoteUri,
    credential: &NetworkCredential,
) -> io::Result<()> {
    let endpoint = Endpoint::parse(address).ok_or_else(invalid)?;
    if !valid_identity_opt(credential.username.as_deref())
        || !valid_identity_opt(credential.domain.as_deref())
        || !valid_password(&credential.password)
    {
        return Err(invalid());
    }
    // Serialize writes from concurrent mounts. Detect external edits separately.
    static WRITER: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = WRITER.lock().map_err(|_| invalid())?;
    let original = snapshot(path)?;
    let mut db = match original.as_deref() {
        Some(bytes) => decode_path(bytes, access)?,
        None => new_database(path)?,
    };
    let root_url = endpoint.url(credential.username.as_deref(), true);
    let existing = db
        .root
        .groups_mut()
        .into_iter()
        .filter(|group| group.name == GROUP_NAME)
        .flat_map(|group| group.children.iter_mut())
        .find_map(|node| match node {
            Node::Entry(entry)
                if entry.get(CUSTOM_ENDPOINT) == Some(root_url.as_str())
                    && entry.get_username() == credential.username.as_deref()
                    && entry.get(CUSTOM_DOMAIN) == credential.domain.as_deref()
                    && entry.tags.iter().any(|tag| tag == GROUP_NAME) =>
            {
                Some(entry)
            }
            _ => None,
        });
    if let Some(entry) = existing {
        update_entry(entry, &root_url, credential);
    } else {
        add_entry(&mut db, &root_url, credential);
    }
    let key = database_key(access.master(), access.keyfile())?;
    let mut output = Vec::new();
    db.save(&mut output, key).map_err(|_| {
        io::Error::other(
            crate::tr!("Не удалось сохранить базу KeePass. Убедитесь, что это KDBX4 и файл не занят другим приложением."),
        )
    })?;
    if output.len() as u64 > MAX_KDBX_BYTES {
        return Err(open_error());
    }
    commit_database(path, original.as_deref(), &output)
}

fn commit_database(path: &Path, original: Option<&[u8]>, output: &[u8]) -> io::Result<()> {
    use std::io::Write;
    let mut temp = tempfile::NamedTempFile::new_in(path.parent().ok_or_else(open_error)?)?;
    temp.write_all(output)?;
    temp.as_file().sync_all()?;
    if let Some(bytes) = original {
        let check = || {
            if snapshot(path)?.as_deref() != Some(bytes) {
                return Err(io::Error::other(crate::tr!(
                    "База изменена другим приложением. Повторите сохранение."
                )));
            }
            Ok(())
        };
        check()?;
        let backup = |suffix: &str| {
            let mut name = path.as_os_str().to_owned();
            name.push(suffix);
            PathBuf::from(name)
        };
        let latest = backup(".ar4yCommander.bak");
        let previous = backup(".ar4yCommander.bak.1");
        if let Some(data) = snapshot(&previous)? {
            super::write_private(&backup(".ar4yCommander.bak.2"), &data)?;
        }
        if let Some(data) = snapshot(&latest)? {
            super::write_private(&previous, &data)?;
        }
        super::write_private(&latest, bytes)?;
        check()?;
        temp.persist(path)?;
    } else {
        temp.persist_noclobber(path)?;
    }
    Ok(())
}

fn write_new_private(path: &Path, data: &[u8]) -> io::Result<()> {
    use std::io::Write;
    let parent = path.parent().ok_or_else(open_error)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    temp.write_all(data)?;
    temp.as_file().sync_all()?;
    temp.persist_noclobber(path)?;
    Ok(())
}

fn new_database(path: &Path) -> io::Result<Database> {
    let parent = path.parent().ok_or_else(open_error)?;
    if !path.is_absolute()
        || !path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| extension.eq_ignore_ascii_case("kdbx"))
        || !fs::metadata(parent).is_ok_and(|meta| meta.is_dir())
    {
        return Err(open_error());
    }
    Ok(Database::new(Default::default()))
}

fn snapshot(path: &Path) -> io::Result<Option<Vec<u8>>> {
    if fs::symlink_metadata(path).is_err_and(|e| e.kind() == io::ErrorKind::NotFound) {
        return Ok(None);
    }
    read_regular_file(path, MAX_KDBX_BYTES)
        .map(Some)
        .map_err(|_| open_error())
}

fn read_keyfile(path: &Path) -> io::Result<Zeroizing<Vec<u8>>> {
    read_regular_file(path, MAX_KEYFILE_BYTES)
        .map(Zeroizing::new)
        .map_err(|_| keyfile_error())
}

fn read_regular_file(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    let file = fs::File::from(rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > limit {
        return Err(io::Error::other(crate::tr!("Недопустимый файл.")));
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(io::Error::other(crate::tr!("Файл слишком большой.")));
    }
    Ok(bytes)
}

fn open_database(path: &Path, access: &DatabaseAccess) -> io::Result<Database> {
    decode_path(&snapshot(path)?.ok_or_else(open_error)?, access)
}

fn decode_path(bytes: &[u8], access: &DatabaseAccess) -> io::Result<Database> {
    let keyfile = access.keyfile().map(read_keyfile).transpose()?;
    decode(
        bytes,
        access.master(),
        keyfile.as_deref().map(Vec::as_slice),
    )
}

fn decode(bytes: &[u8], master_password: &str, keyfile: Option<&[u8]>) -> io::Result<Database> {
    let mut bytes = bytes;
    Database::open(
        &mut bytes,
        database_key_from_bytes(master_password, keyfile)?,
    )
    .map_err(|_| open_error())
}

fn database_key(master_password: &str, keyfile_path: Option<&Path>) -> io::Result<DatabaseKey> {
    let keyfile = keyfile_path.map(read_keyfile).transpose()?;
    database_key_from_bytes(master_password, keyfile.as_deref().map(Vec::as_slice))
}

fn database_key_from_bytes(
    master_password: &str,
    keyfile: Option<&[u8]>,
) -> io::Result<DatabaseKey> {
    if master_password.is_empty() && keyfile.is_none() {
        return Err(open_error());
    }
    let mut key = DatabaseKey::new();
    if !master_password.is_empty() {
        key = key.with_password(master_password);
    }
    if let Some(bytes) = keyfile {
        let mut reader = bytes;
        key = key.with_keyfile(&mut reader).map_err(|_| open_error())?;
    }
    Ok(key)
}

fn visit_entries<'a>(group: &'a Group, visit: &mut impl FnMut(&'a Entry)) {
    for node in &group.children {
        match node {
            Node::Entry(entry) => visit(entry),
            Node::Group(child) => visit_entries(child, visit),
        }
    }
}

fn entry_score(entry: &Entry, endpoint: &Endpoint) -> Option<usize> {
    let custom = entry.get(CUSTOM_ENDPOINT).and_then(parse_uri);
    let url = entry.get(URL).and_then(parse_uri);
    custom
        .as_ref()
        .or(url.as_ref())
        .and_then(|uri| uri_score(uri, endpoint))
        .or_else(|| {
            let root = endpoint.url(entry.get_username(), true);
            entry
                .get(CUSTOM_ENDPOINT)
                .filter(|value| *value == root)
                .map(|_| 1)
        })
}

fn parse_uri(value: &str) -> Option<glib::Uri> {
    glib::Uri::parse(value, glib::UriFlags::ENCODED).ok()
}

fn uri_score(uri: &glib::Uri, endpoint: &Endpoint) -> Option<usize> {
    if !uri.scheme().eq_ignore_ascii_case(&endpoint.scheme) {
        return None;
    }
    let host = uri.host()?;
    if !host.eq_ignore_ascii_case(&endpoint.host) {
        return None;
    }
    let entry_port = (uri.port() > 0).then(|| uri.port().to_string());
    if entry_port.as_deref() != endpoint.port.as_deref() {
        return None;
    }
    if let Some(login) = endpoint.login.as_deref() {
        if uri.userinfo().as_deref() != Some(login) {
            return None;
        }
    }
    let entry_uri_path = uri.path();
    let entry_path = entry_uri_path.trim_matches('/');
    let target_path = endpoint.path.trim_matches('/');
    let path_score = if entry_path.is_empty() {
        0
    } else if target_path == entry_path
        || target_path
            .strip_prefix(entry_path)
            .is_some_and(|rest| rest.starts_with('/'))
    {
        entry_path.len() * 4
    } else {
        return None;
    };
    Some(path_score + usize::from(uri.userinfo().is_some()) * 2)
}

fn add_entry(db: &mut Database, root_url: &str, credential: &NetworkCredential) {
    let endpoint = parse_uri(root_url).and_then(|uri| {
        let scheme = uri.scheme();
        let host = uri.host()?;
        Some((scheme.to_string(), host.to_string()))
    });
    let title = endpoint
        .map(|(scheme, host)| format!("{}: {host}", scheme.to_uppercase()))
        .unwrap_or_else(|| crate::tr!("Сетевое подключение").into());
    let mut entry = Entry::new();
    entry.fields.insert(TITLE.into(), Value::Unprotected(title));
    entry
        .fields
        .insert(URL.into(), Value::Unprotected(root_url.into()));
    entry.fields.insert(
        PASSWORD.into(),
        Value::Protected(credential.password.as_bytes().into()),
    );
    update_entry(&mut entry, root_url, credential);
    if !db
        .root
        .groups()
        .iter()
        .any(|group| group.name == GROUP_NAME)
    {
        db.root.add_child(Group::new(GROUP_NAME));
    }
    if let Some(group) = db
        .root
        .groups_mut()
        .into_iter()
        .find(|group| group.name == GROUP_NAME)
    {
        group.add_child(entry);
    }
}

fn update_entry(entry: &mut Entry, root_url: &str, credential: &NetworkCredential) {
    entry.fields.insert(
        PASSWORD.into(),
        Value::Protected(credential.password.as_bytes().into()),
    );
    entry
        .fields
        .insert(URL.into(), Value::Unprotected(root_url.into()));
    entry
        .fields
        .insert(CUSTOM_ENDPOINT.into(), Value::Unprotected(root_url.into()));
    match credential.username.as_deref() {
        Some(username) if valid_identity(username) => {
            entry
                .fields
                .insert(USERNAME.into(), Value::Unprotected(username.into()));
        }
        _ => {
            entry.fields.remove(USERNAME);
        }
    }
    match credential.domain.as_deref() {
        Some(domain) if valid_identity(domain) => {
            entry
                .fields
                .insert(CUSTOM_DOMAIN.into(), Value::Unprotected(domain.into()));
        }
        _ => {
            entry.fields.remove(CUSTOM_DOMAIN);
        }
    }
    if entry.get(NOTES).is_none_or(str::is_empty) {
        entry
            .fields
            .insert(NOTES.into(), Value::Unprotected(CREATED_NOTE.into()));
    }
    if !entry.tags.iter().any(|tag| tag == "ar4yCommander") {
        entry.tags.push("ar4yCommander".into());
    }
}

fn valid_identity(value: &str) -> bool {
    !value.is_empty() && value.len() <= 1024 && !value.chars().any(char::is_control)
}

fn valid_identity_opt(value: Option<&str>) -> bool {
    value.is_none_or(valid_identity)
}

fn valid_password(password: &str) -> bool {
    !password.is_empty() && password.len() <= 4096 && !password.contains('\0')
}

fn open_error() -> io::Error {
    io::Error::other(crate::tr!(
        "Не удалось открыть базу KeePass. Проверьте путь, мастер-пароль, keyfile и формат KDBX."
    ))
}

fn keyfile_error() -> io::Error {
    io::Error::other(crate::tr!(
        "Не удалось прочитать keyfile KeePass. Проверьте путь и права доступа."
    ))
}

fn invalid_access() -> io::Error {
    io::Error::other(crate::tr!(
        "Укажите мастер-пароль, keyfile или оба компонента."
    ))
}

fn invalid() -> io::Error {
    io::Error::other(crate::tr!(
        "В базе KeePass не найдена корректная запись для этого подключения."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::locations::RemoteUri;

    fn access(master: &str) -> DatabaseAccess {
        DatabaseAccess::new(Zeroizing::new(master.into()), None).unwrap()
    }

    fn keyfile_access(master: &str, keyfile: &Path) -> DatabaseAccess {
        DatabaseAccess::new(Zeroizing::new(master.into()), Some(keyfile.to_path_buf())).unwrap()
    }

    fn credential(password: &str) -> NetworkCredential {
        NetworkCredential {
            username: Some("backup-user".into()),
            domain: Some("WORKGROUP".into()),
            password: Zeroizing::new(password.into()),
        }
    }

    #[test]
    fn round_trips_smb_and_sftp_credentials_and_keeps_a_backup() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("network.kdbx");
        let smb = RemoteUri::parse("smb://server/share/folder").unwrap();
        let sftp = RemoteUri::parse("sftp://backup-user@server/team/docs").unwrap();

        store_password(
            &path,
            &access("master password"),
            &smb,
            &credential("smb-secret"),
        )?;
        let found =
            lookup_password(&path, &access("master password"), &smb)?.expect("SMB credential");
        assert_eq!(found.username.as_deref(), Some("backup-user"));
        assert_eq!(found.domain.as_deref(), Some("WORKGROUP"));
        assert_eq!(found.password.as_str(), "smb-secret");

        store_password(
            &path,
            &access("master password"),
            &sftp,
            &credential("sftp-secret"),
        )?;
        let found =
            lookup_password(&path, &access("master password"), &sftp)?.expect("SFTP credential");
        assert_eq!(found.password.as_str(), "sftp-secret");
        assert!(
            path.with_file_name("network.kdbx.ar4yCommander.bak")
                .is_file()
        );
        Ok(())
    }

    #[test]
    fn reads_a_standard_keepass_entry_for_a_nested_smb_folder() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("existing.kdbx");
        let mut db = Database::new(Default::default());
        let mut entry = Entry::new();
        entry
            .fields
            .insert(TITLE.into(), Value::Unprotected("Team share".into()));
        entry
            .fields
            .insert(USERNAME.into(), Value::Unprotected("alice".into()));
        entry.fields.insert(
            PASSWORD.into(),
            Value::Protected(b"existing-secret".as_slice().into()),
        );
        entry.fields.insert(
            URL.into(),
            Value::Unprotected("smb://nas.example/team".into()),
        );
        let mut group = Group::new("Network");
        group.add_child(entry);
        db.root.add_child(group);
        let mut bytes = Vec::new();
        db.save(
            &mut bytes,
            DatabaseKey::new().with_password("master password"),
        )
        .unwrap();
        fs::write(&path, bytes)?;

        let address = RemoteUri::parse("smb://nas.example/team/projects/2026").unwrap();
        let found =
            lookup_password(&path, &access("master password"), &address)?.expect("credential");
        assert_eq!(found.username.as_deref(), Some("alice"));
        assert_eq!(found.domain, None);
        assert_eq!(found.password.as_str(), "existing-secret");
        let mut updated = credential("new");
        updated.username = Some("alice".into());
        updated.domain = None;
        store_password(&path, &access("master password"), &address, &updated)?;
        let accounts = lookup_accounts(&path, &access("master password"), &address)?;
        assert_eq!(accounts.len(), 2);
        assert!(
            accounts
                .iter()
                .any(|a| a.password.as_str() == "existing-secret")
        );
        Ok(())
    }

    #[test]
    fn updates_the_matching_entry_instead_of_duplicating_it() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("network.kdbx");
        let address = RemoteUri::parse("sftp://backup-user@server/team").unwrap();

        store_password(
            &path,
            &access("master password"),
            &address,
            &credential("first"),
        )?;
        store_password(
            &path,
            &access("master password"),
            &address,
            &credential("second"),
        )?;
        let found =
            lookup_password(&path, &access("master password"), &address)?.expect("credential");
        assert_eq!(found.password.as_str(), "second");
        Ok(())
    }

    #[test]
    fn rejects_stale_database_and_rotates_three_backups() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("vault.kdbx");
        commit_database(&path, None, b"a")?;
        assert!(commit_database(&path, None, b"x").is_err());
        assert!(commit_database(&path, Some(b"stale"), b"x").is_err());
        for pair in b"abcde".windows(2) {
            commit_database(&path, Some(&pair[..1]), &pair[1..])?;
        }
        for (suffix, data) in [
            ("", b"e"),
            (".ar4yCommander.bak", b"d"),
            (".ar4yCommander.bak.1", b"c"),
            (".ar4yCommander.bak.2", b"b"),
        ] {
            assert_eq!(
                fs::read(dir.path().join(format!("vault.kdbx{suffix}")))?,
                data
            );
        }
        Ok(())
    }

    #[test]
    fn preserves_accounts_on_shared_server() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("vault.kdbx");
        let address = RemoteUri::parse("smb://nas/share").unwrap();
        for name in ["alice", "bob"] {
            let mut account = credential(name);
            account.username = Some(name.to_string());
            store_password(&path, &access("master"), &address, &account)?;
        }
        let accounts = lookup_accounts(&path, &access("master"), &address)?;
        assert_eq!(accounts.len(), 2);
        for account in accounts {
            assert_eq!(account.username.as_deref(), Some(account.password.as_str()));
        }
        Ok(())
    }

    #[test]
    fn supports_password_and_keyfile_and_rejects_a_wrong_keyfile() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("protected.kdbx");
        let keyfile = dir.path().join("vault.key");
        let wrong = dir.path().join("wrong.key");
        fs::write(&keyfile, b"01234567890123456789012345678901")?;
        fs::write(&wrong, b"abcdefghijklmnopqrstuvwxyz123456")?;
        let address = RemoteUri::parse("smb://nas/private").unwrap();
        let good = keyfile_access("master password", &keyfile);

        create_database(&path, &good)?;
        store_password(&path, &good, &address, &credential("private-secret"))?;
        let found = lookup_password(&path, &good, &address)?.expect("credential");
        assert_eq!(found.password.as_str(), "private-secret");
        assert!(lookup_password(&path, &access("master password"), &address).is_err());
        assert!(
            lookup_password(&path, &keyfile_access("master password", &wrong), &address,).is_err()
        );
        Ok(())
    }

    #[test]
    fn supports_keyfile_only_database() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("keyfile-only.kdbx");
        let keyfile = dir.path().join("only.key");
        fs::write(&keyfile, b"01234567890123456789012345678901")?;
        let vault_access = keyfile_access("", &keyfile);
        let address = RemoteUri::parse("sftp://backup-user@server/team").unwrap();

        create_database(&path, &vault_access)?;
        store_password(
            &path,
            &vault_access,
            &address,
            &credential("keyfile-secret"),
        )?;
        let found = lookup_password(&path, &vault_access, &address)?.expect("credential");
        assert_eq!(found.password.as_str(), "keyfile-secret");
        assert!(lookup_password(&path, &access("master password"), &address).is_err());
        Ok(())
    }

    #[test]
    fn rejects_missing_and_oversized_keyfiles() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let missing = dir.path().join("missing.key");
        assert!(read_keyfile(&missing).is_err());
        let oversized = dir.path().join("oversized.key");
        let file = fs::File::create(&oversized)?;
        file.set_len(MAX_KEYFILE_BYTES + 1)?;
        assert!(read_keyfile(&oversized).is_err());
        Ok(())
    }
}
