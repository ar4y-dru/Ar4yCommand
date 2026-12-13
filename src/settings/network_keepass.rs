use std::{
    fs,
    io::{self, Read},
    path::Path,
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

pub(crate) fn lookup_password(
    path: &Path,
    master_password: &str,
    address: &RemoteUri,
) -> io::Result<Option<NetworkCredential>> {
    let endpoint = Endpoint::parse(address).ok_or_else(invalid)?;
    let db = open_database(path, master_password)?;
    let Some(entry) = best_entry(&db.root, &endpoint) else {
        return Ok(None);
    };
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
    Ok(Some(NetworkCredential {
        username,
        domain,
        password: Zeroizing::new(password.to_owned()),
    }))
}

pub(crate) fn validate_database(path: &Path, master_password: &str) -> io::Result<()> {
    open_database(path, master_password).map(drop)
}

pub(crate) fn store_password(
    path: &Path,
    master_password: &str,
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
    let mut db = open_or_create_database(path, master_password)?;
    let root_url = endpoint.url(credential.username.as_deref(), true);
    let existing_uuid = best_entry(&db.root, &endpoint).map(|entry| entry.uuid.to_string());
    if let Some(uuid) = existing_uuid {
        if let Some(entry) = find_entry_mut(&mut db.root, &uuid) {
            update_entry(entry, &root_url, credential);
        } else {
            add_entry(&mut db, &root_url, credential);
        }
    } else {
        add_entry(&mut db, &root_url, credential);
    }
    let key = DatabaseKey::new().with_password(master_password);
    let mut output = Vec::new();
    db.save(&mut output, key).map_err(|_| {
        io::Error::other(
            "Не удалось сохранить базу KeePass. Убедитесь, что это KDBX4 и файл не занят другим приложением.",
        )
    })?;
    if fs::symlink_metadata(path).is_ok() {
        backup_database(path)?;
    }
    super::write_private(path, &output)
}

fn open_or_create_database(path: &Path, master_password: &str) -> io::Result<Database> {
    match fs::symlink_metadata(path) {
        Ok(_) => open_database(path, master_password),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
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
        Err(_) => Err(open_error()),
    }
}

fn backup_database(path: &Path) -> io::Result<()> {
    let name = path.file_name().ok_or_else(open_error)?;
    let backup = path.with_file_name(format!("{}.ar4yCommander.bak", name.to_string_lossy()));
    let file = fs::File::from(
        rustix::fs::open(
            path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|_| open_error())?,
    );
    let meta = file.metadata().map_err(|_| open_error())?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_KDBX_BYTES {
        return Err(open_error());
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_KDBX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| open_error())?;
    if bytes.len() as u64 > MAX_KDBX_BYTES {
        return Err(open_error());
    }
    super::write_private(&backup, &bytes)
}

fn open_database(path: &Path, master_password: &str) -> io::Result<Database> {
    let meta = fs::symlink_metadata(path).map_err(|_| open_error())?;
    if !meta.file_type().is_file() || meta.len() == 0 || meta.len() > MAX_KDBX_BYTES {
        return Err(open_error());
    }
    let file = fs::File::from(
        rustix::fs::open(
            path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|_| open_error())?,
    );
    let mut reader = file.take(MAX_KDBX_BYTES + 1);
    Database::open(
        &mut reader,
        DatabaseKey::new().with_password(master_password),
    )
    .map_err(|_| open_error())
}

fn best_entry<'a>(group: &'a Group, endpoint: &Endpoint) -> Option<&'a Entry> {
    let mut best = None;
    visit_entries(group, &mut |entry| {
        if let Some(score) = entry_score(entry, endpoint) {
            if best
                .as_ref()
                .is_none_or(|(best_score, _)| score > *best_score)
            {
                best = Some((score, entry));
            }
        }
    });
    best.map(|(_, entry)| entry)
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

fn find_entry_mut<'a>(group: &'a mut Group, uuid: &str) -> Option<&'a mut Entry> {
    for node in &mut group.children {
        match node {
            Node::Entry(entry) if entry.uuid.to_string() == uuid => return Some(entry),
            Node::Group(child) => {
                if let Some(entry) = find_entry_mut(child, uuid) {
                    return Some(entry);
                }
            }
            _ => {}
        }
    }
    None
}

fn add_entry(db: &mut Database, root_url: &str, credential: &NetworkCredential) {
    let endpoint = parse_uri(root_url).and_then(|uri| {
        let scheme = uri.scheme();
        let host = uri.host()?;
        Some((scheme.to_string(), host.to_string()))
    });
    let title = endpoint
        .map(|(scheme, host)| format!("{}: {host}", scheme.to_uppercase()))
        .unwrap_or_else(|| "Сетевое подключение".into());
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
    io::Error::other(
        "Не удалось открыть базу KeePass. Проверьте путь, мастер-пароль и формат KDBX.",
    )
}

fn invalid() -> io::Error {
    io::Error::other("В базе KeePass не найдена корректная запись для этого подключения.")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::locations::RemoteUri;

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

        store_password(&path, "master password", &smb, &credential("smb-secret"))?;
        let found = lookup_password(&path, "master password", &smb)?.expect("SMB credential");
        assert_eq!(found.username.as_deref(), Some("backup-user"));
        assert_eq!(found.domain.as_deref(), Some("WORKGROUP"));
        assert_eq!(found.password.as_str(), "smb-secret");

        store_password(&path, "master password", &sftp, &credential("sftp-secret"))?;
        let found = lookup_password(&path, "master password", &sftp)?.expect("SFTP credential");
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
        let found = lookup_password(&path, "master password", &address)?.expect("credential");
        assert_eq!(found.username.as_deref(), Some("alice"));
        assert_eq!(found.domain, None);
        assert_eq!(found.password.as_str(), "existing-secret");
        Ok(())
    }

    #[test]
    fn updates_the_matching_entry_instead_of_duplicating_it() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("network.kdbx");
        let address = RemoteUri::parse("sftp://backup-user@server/team").unwrap();

        store_password(&path, "master password", &address, &credential("first"))?;
        store_password(&path, "master password", &address, &credential("second"))?;
        let found = lookup_password(&path, "master password", &address)?.expect("credential");
        assert_eq!(found.password.as_str(), "second");
        Ok(())
    }
}
