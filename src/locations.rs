use std::{
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, UNIX_EPOCH},
};

use gtk::{gio, glib, prelude::*};

use crate::files;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Location {
    Local(PathBuf),
    Remote(RemoteUri),
    Results(Arc<SearchResults>),
    Archive(Arc<crate::archive::Index>, PathBuf),
    Wfx(WfxLocation),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct WfxLocation {
    pub plugin: PathBuf,
    pub id: String,
    pub path: String,
    pub capabilities: crate::wfx::Capabilities,
}

impl WfxLocation {
    pub fn root(plugin: PathBuf, id: String) -> Self {
        Self {
            plugin,
            id,
            path: "/".into(),
            capabilities: Default::default(),
        }
    }

    pub fn normalize(path: &str) -> Option<String> {
        if path.contains(['\0', '\\']) || path.len() >= 32_768 {
            return None;
        }
        let mut components = Vec::new();
        for component in path.split('/') {
            match component {
                "" | "." => {}
                ".." => {
                    components.pop();
                }
                value if crate::wfx::valid_name(value) => components.push(value),
                _ => return None,
            }
        }
        if components.is_empty() {
            Some("/".into())
        } else {
            Some(format!("/{}", components.join("/")))
        }
    }

    pub fn resolve(&self, value: &str) -> Option<Self> {
        let raw = if value.starts_with('/') {
            value.to_owned()
        } else if self.path == "/" {
            format!("/{value}")
        } else {
            format!("{}/{}", self.path, value)
        };
        Some(Self {
            path: Self::normalize(&raw)?,
            ..self.clone()
        })
    }

    pub fn child(&self, name: &str) -> Option<Self> {
        if !crate::wfx::valid_name(name) {
            return None;
        }
        self.resolve(name)
    }

    pub fn parent(&self) -> Option<Self> {
        if self.path == "/" {
            return None;
        }
        let parent = self
            .path
            .rsplit_once('/')
            .map(|(parent, _)| if parent.is_empty() { "/" } else { parent })
            .unwrap_or("/");
        Some(Self {
            path: parent.into(),
            ..self.clone()
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct SearchResults {
    pub root: PathBuf,
    pub paths: Vec<PathBuf>,
}

impl Location {
    pub fn is_local_source(&self) -> bool {
        matches!(self, Self::Local(_) | Self::Results(_))
    }

    /// Return a real GIO file for locations backed by GIO. WFX paths are
    /// virtual and must never be turned into fabricated `file://` objects.
    pub fn file(&self) -> Option<gio::File> {
        match self {
            Self::Local(path) => Some(gio::File::for_path(path)),
            Self::Remote(uri) => Some(uri.file()),
            Self::Results(results) => Some(gio::File::for_path(&results.root)),
            Self::Archive(index, _) => Some(gio::File::for_path(index.path())),
            Self::Wfx(_) => None,
        }
    }

    pub fn is_transfer_remote(&self) -> bool {
        let Self::Remote(uri) = self else {
            return false;
        };
        let Some((scheme, rest)) = uri.0.split_once("://") else {
            return false;
        };
        if matches!(
            scheme,
            "sftp" | "ftp" | "ftps" | "dav" | "davs" | "nfs" | "afp"
        ) {
            return true;
        }
        scheme == "smb"
            && rest
                .split('/')
                .nth(1)
                .is_some_and(|share| !share.is_empty())
    }

    /// Network locations that can be stored in the bookmark list. Unlike a
    /// transfer location, this also accepts an SMB server root so the user can
    /// save `smb://nas/` and let GVfs discover the shared folders after login.
    pub fn is_bookmarkable_remote(&self) -> bool {
        matches!(self, Self::Remote(uri) if uri.is_bookmarkable())
    }

    pub fn label(&self) -> String {
        match self {
            Self::Local(path) => files::display(path.as_os_str()),
            Self::Remote(uri) => files::display(OsStr::new(&uri.0)),
            Self::Results(results) => crate::trf!(
                "Найденные файлы — {} ({})",
                files::display(results.root.as_os_str()),
                results.paths.len()
            ),
            Self::Archive(index, path) => format!(
                "{}! /{}",
                files::display(index.path().as_os_str()),
                files::display(path.as_os_str()),
            ),
            Self::Wfx(location) => {
                let path = glib::uri_escape_string(&location.path, Some("/"), true);
                format!("wfx://{}{path}", location.id)
            }
        }
    }

    pub fn local_path(&self) -> Option<&Path> {
        match self {
            Self::Local(path) => Some(path),
            _ => None,
        }
    }

    pub fn wfx(&self) -> Option<&WfxLocation> {
        match self {
            Self::Wfx(location) => Some(location),
            _ => None,
        }
    }

    pub fn has_parent(&self) -> bool {
        // Going up from a plugin root returns the pane to its previous folder.
        matches!(self, Self::Wfx(_)) || self.parent().is_some()
    }

    pub fn parent(&self) -> Option<Self> {
        match self {
            Self::Local(path) => path.parent().map(|parent| Self::Local(parent.to_owned())),
            Self::Results(results) => Some(Self::Local(results.root.clone())),
            Self::Archive(index, path) => match path.parent() {
                Some(folder) => Some(Self::Archive(Arc::clone(index), folder.to_owned())),
                None => index
                    .path()
                    .parent()
                    .map(|path| Self::Local(path.to_owned())),
            },
            Self::Remote(uri) if uri.is_network_root() => None,
            Self::Remote(uri) => Some(Self::Remote(
                uri.file()
                    .parent()
                    .and_then(|file| RemoteUri::parse(&file.uri()))
                    .unwrap_or_else(RemoteUri::network),
            )),
            Self::Wfx(location) => location.parent().map(Self::Wfx),
        }
    }

    pub fn is_network_root(&self) -> bool {
        matches!(self, Self::Remote(uri) if uri.is_network_root())
    }
}

const NETWORK_URI: &str = "network:///";

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RemoteUri(String);

impl RemoteUri {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn network() -> Self {
        Self(NETWORK_URI.into())
    }

    pub fn parse(text: &str) -> Option<Self> {
        if text == NETWORK_URI || text == "smb:///" {
            return Some(Self(text.into()));
        }
        let (scheme, _) = text.split_once("://")?;
        if !matches!(
            scheme,
            "smb" | "sftp" | "ftp" | "ftps" | "dav" | "davs" | "nfs" | "afp" | "dns-sd"
        ) || text.chars().any(char::is_control)
        {
            return None;
        }
        let uri = glib::Uri::parse(text, glib::UriFlags::ENCODED).ok()?;
        // Accept only browsable network locations, not arbitrary launcher targets or inline secrets.
        if uri.host().is_none_or(|host| host.is_empty())
            || uri.query().is_some()
            || uri.fragment().is_some()
        {
            return None;
        }
        // GIO includes the login when it returns child URIs for an authenticated
        // SFTP mount. Accept a bare login, never passwords or auth parameters.
        if let Some(login) = uri.userinfo() {
            if !matches!(scheme, "sftp" | "ftp" | "ftps" | "dav" | "davs" | "afp")
                || login.is_empty()
                || login.starts_with('-')
                || !login
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
            {
                return None;
            }
        }
        Some(Self(uri.to_str().to_string()))
    }

    pub fn file(&self) -> gio::File {
        gio::File::for_uri(&self.0)
    }

    pub(crate) fn is_network_root(&self) -> bool {
        self.0 == NETWORK_URI
    }

    fn is_bookmarkable(&self) -> bool {
        if self.is_network_root() || self.0 == "smb:///" {
            return false;
        }
        let Some((scheme, _)) = self.0.split_once("://") else {
            return false;
        };
        matches!(
            scheme,
            "smb" | "sftp" | "ftp" | "ftps" | "dav" | "davs" | "nfs" | "afp"
        )
    }
}

pub fn synology_drive(home: &Path) -> Option<Location> {
    let path = home.join("SynologyDrive");
    path.is_dir().then_some(Location::Local(path))
}

#[derive(Clone, Copy)]

pub enum Place {
    Home,
    Downloads,
    Root,
    Documents,
    Music,
    Network,
}

impl Place {
    pub const ALL: [Self; 6] = [
        Self::Home,
        Self::Downloads,
        Self::Root,
        Self::Documents,
        Self::Music,
        Self::Network,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Home => crate::tr!("Домашняя папка"),
            Self::Downloads => crate::tr!("Загрузки"),
            Self::Root => crate::tr!("Корень файловой системы"),
            Self::Documents => crate::tr!("Документы"),
            Self::Music => crate::tr!("Музыка"),
            Self::Network => crate::tr!("Сеть"),
        }
    }

    pub fn icon(self) -> (&'static str, &'static str) {
        match self {
            Self::Home => ("user-home", "user-home-symbolic"),
            Self::Downloads => ("folder-download", "folder-download-symbolic"),
            Self::Root => ("drive-harddisk", "drive-harddisk-symbolic"),
            Self::Documents => ("folder-documents", "folder-documents-symbolic"),
            Self::Music => ("folder-music", "folder-music-symbolic"),
            Self::Network => ("network-workgroup", "network-workgroup-symbolic"),
        }
    }

    pub fn location(self, home: &Path) -> Location {
        self.resolve(home, glib::user_special_dir)
    }

    fn resolve(
        self,
        home: &Path,
        special: impl Fn(glib::UserDirectory) -> Option<PathBuf>,
    ) -> Location {
        let (kind, fallback) = match self {
            Self::Home => return Location::Local(home.into()),
            Self::Root => return Location::Local(PathBuf::from("/")),
            Self::Network => return Location::Remote(RemoteUri::network()),
            Self::Downloads => (glib::UserDirectory::Downloads, "Downloads"),
            Self::Documents => (glib::UserDirectory::Documents, "Documents"),
            Self::Music => (glib::UserDirectory::Music, "Music"),
        };
        Location::Local(special(kind).unwrap_or_else(|| home.join(fallback)))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Directory,
    File,
    Link,
    Network,
    Other,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Entry {
    pub location: Location,
    pub name: String,
    pub kind: Kind,
    pub size: Option<u64>,
    pub modified: Option<std::time::SystemTime>,
    pub identity: Option<files::FileIdentity>,
    pub remote_identity: Option<RemoteIdentity>,
    pub label: Option<String>,
}

const REMOTE_QUERY_FLAGS: gio::FileQueryInfoFlags = gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS;
pub(crate) const REMOTE_IDENTITY_ATTRIBUTES: &str = concat!(
    "standard::type,standard::is-symlink,standard::symlink-target,standard::size,",
    "etag::value,id::file,id::filesystem,unix::device,unix::inode,",
    "time::modified,time::modified-usec,time::modified-nsec,",
    "time::changed,time::changed-usec,time::changed-nsec,",
    "time::created,time::created-usec,time::created-nsec",
);

// Store plain metadata, not a GIO object: the job verifies it on a worker thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteIdentity(Arc<RemoteSnapshot>);

#[derive(Debug, PartialEq, Eq)]
struct RemoteSnapshot {
    kind: gio::FileType,
    file_id: Option<String>,
    filesystem_id: Option<String>,
    etag: Option<String>,
    inode: Option<u64>,
    device: Option<u32>,
    size: Option<u64>,
    modified: Option<RemoteTime>,
    changed: Option<RemoteTime>,
    created: Option<RemoteTime>,
    link_target: Option<OsString>,
}

#[derive(Debug, PartialEq, Eq)]
struct RemoteTime {
    seconds: u64,
    usecs: Option<u32>,
    nsecs: Option<u32>,
}

// A backend may return additional attributes for a single-file query. However,
// a recorded attribute must still be available and equal at verification time.
fn matches_recorded<T: PartialEq>(recorded: &Option<T>, current: &Option<T>) -> bool {
    recorded
        .as_ref()
        .is_none_or(|value| current.as_ref() == Some(value))
}

fn matches_time(recorded: &Option<RemoteTime>, current: &Option<RemoteTime>) -> bool {
    recorded.as_ref().is_none_or(|time| {
        current.as_ref().is_some_and(|now| {
            time.seconds == now.seconds
                && matches_recorded(&time.usecs, &now.usecs)
                && matches_recorded(&time.nsecs, &now.nsecs)
        })
    })
}

pub(crate) fn remote_file_type(info: &gio::FileInfo) -> gio::FileType {
    if info.attribute_type("standard::type") != gio::FileAttributeType::Uint32 {
        return gio::FileType::Unknown;
    }
    match info.file_type() {
        gio::FileType::Regular | gio::FileType::Directory
            if info.attribute_type("standard::is-symlink") == gio::FileAttributeType::Boolean
                && info.is_symlink() =>
        {
            gio::FileType::SymbolicLink
        }
        kind => kind,
    }
}

impl RemoteSnapshot {
    fn read(info: &gio::FileInfo) -> Self {
        use gio::FileAttributeType::{ByteString, Uint32, Uint64};

        let text = |key| {
            (info.attribute_type(key) == gio::FileAttributeType::String)
                .then(|| info.attribute_string(key))
                .flatten()
                .filter(|value| !value.is_empty())
                .map(|value| value.to_string())
        };
        let uint = |key| (info.attribute_type(key) == Uint64).then(|| info.attribute_uint64(key));
        let small = |key| (info.attribute_type(key) == Uint32).then(|| info.attribute_uint32(key));
        let time = |seconds, usecs, nsecs| {
            uint(seconds).map(|seconds| RemoteTime {
                seconds,
                usecs: small(usecs),
                nsecs: small(nsecs),
            })
        };
        let kind = remote_file_type(info);
        Self {
            kind,
            file_id: text("id::file"),
            filesystem_id: text("id::filesystem"),
            etag: text("etag::value"),
            inode: uint("unix::inode").filter(|&value| value != 0),
            device: small("unix::device"),
            size: uint("standard::size"),
            modified: time(
                "time::modified",
                "time::modified-usec",
                "time::modified-nsec",
            ),
            changed: time("time::changed", "time::changed-usec", "time::changed-nsec"),
            created: time("time::created", "time::created-usec", "time::created-nsec"),
            link_target: (kind == gio::FileType::SymbolicLink
                && info.attribute_type("standard::symlink-target") == ByteString)
                .then(|| info.symlink_target())
                .flatten()
                .map(PathBuf::into_os_string)
                .filter(|target| !target.is_empty()),
        }
    }
}

impl RemoteIdentity {
    pub(crate) fn capture(info: &gio::FileInfo) -> Option<Self> {
        Self::from_snapshot(RemoteSnapshot::read(info))
    }

    fn capture_listed(uri: &RemoteUri, info: &gio::FileInfo) -> Option<Self> {
        let mut snapshot = RemoteSnapshot::read(info);
        if uri.as_str().starts_with("smb://") {
            // GVfs/libsmbclient can synthesize a different inode for a listed
            // SMB entry than for stat of the same path. Compare the remaining
            // version metadata here; stat-to-stat comparisons keep UNIX IDs.
            snapshot.inode = None;
            snapshot.device = None;
        }
        Self::from_snapshot(snapshot)
    }

    fn from_snapshot(snapshot: RemoteSnapshot) -> Option<Self> {
        let supported = matches!(
            snapshot.kind,
            gio::FileType::Regular | gio::FileType::Directory | gio::FileType::SymbolicLink
        );
        // SFTP may have no inode or file ID; use its type/mtime/size (or link
        // target) as a fallback. Name, type and filesystem ID alone aren't enough.
        let meaningful = snapshot.file_id.is_some()
            || snapshot.inode.is_some()
            || snapshot.etag.is_some()
            || (snapshot.modified.is_some()
                && (snapshot.size.is_some() || snapshot.link_target.is_some()));
        (supported && meaningful).then(|| Self(Arc::new(snapshot)))
    }

    fn matches(&self, info: &gio::FileInfo) -> bool {
        let old = &self.0;
        let now = RemoteSnapshot::read(info);
        old.kind == now.kind
            && matches_recorded(&old.file_id, &now.file_id)
            && matches_recorded(&old.filesystem_id, &now.filesystem_id)
            && matches_recorded(&old.etag, &now.etag)
            && matches_recorded(&old.inode, &now.inode)
            && matches_recorded(&old.device, &now.device)
            && matches_recorded(&old.size, &now.size)
            && matches_time(&old.modified, &now.modified)
            && matches_time(&old.changed, &now.changed)
            && matches_time(&old.created, &now.created)
            && matches_recorded(&old.link_target, &now.link_target)
    }

    const STALE: &str =
        "Объект на сервере изменился или исчез. Обновите панель и выберите его заново.";

    pub(crate) fn verify_info(&self, info: &gio::FileInfo) -> Result<(), String> {
        self.matches(info)
            .then_some(())
            .ok_or_else(|| crate::tr!(Self::STALE).into())
    }

    pub(crate) fn verify(&self, file: &gio::File, cancel: &gio::Cancellable) -> Result<(), String> {
        let info = file
            .query_info(REMOTE_IDENTITY_ATTRIBUTES, REMOTE_QUERY_FLAGS, Some(cancel))
            .map_err(|error| {
                if error.matches(gio::IOErrorEnum::NotFound) {
                    crate::tr!(Self::STALE).into()
                } else {
                    crate::trf!(
                        "Не удалось проверить выбранный сетевой объект: {error}",
                        error = error
                    )
                }
            })?;
        self.verify_info(&info)?;
        // Best effort only: GVFS mutations still operate on paths, not snapshots.
        cancel
            .set_error_if_cancelled()
            .map_err(|error| error.to_string())
    }
}

pub struct Listing {
    pub location: Location,
    pub entries: Vec<Entry>,
    pub vanished: usize,
}

pub async fn scan_remote(uri: RemoteUri, show_hidden: bool) -> Result<Listing, glib::Error> {
    let file = uri.file();
    let attributes = format!(
        "{REMOTE_IDENTITY_ATTRIBUTES},standard::name,standard::display-name,standard::is-hidden,standard::target-uri"
    );
    let enumerate =
        || file.enumerate_children_future(&attributes, REMOTE_QUERY_FLAGS, glib::Priority::DEFAULT);
    let enumerator = enumerate().await?;
    let location = Location::Remote(uri);
    let guard_entries = location.is_transfer_remote();
    let mut rows = Vec::new();
    loop {
        let batch = enumerator
            .next_files_future(128, glib::Priority::DEFAULT)
            .await?;
        if batch.is_empty() {
            break;
        }
        for info in batch {
            let hidden = info.name().as_os_str().as_encoded_bytes().starts_with(b".")
                || (info.has_attribute("standard::is-hidden") && info.is_hidden());
            if !show_hidden && hidden {
                continue;
            }
            let (target, kind) = match remote_file_type(&info) {
                gio::FileType::Shortcut | gio::FileType::Mountable => {
                    let Some(target) = info
                        .attribute_string("standard::target-uri")
                        .and_then(|uri| RemoteUri::parse(&uri))
                    else {
                        continue;
                    };
                    (target, Kind::Network)
                }
                ty => {
                    let Some(target) = RemoteUri::parse(&enumerator.child(&info).uri()) else {
                        continue;
                    };
                    let kind = match ty {
                        gio::FileType::Directory => Kind::Directory,
                        gio::FileType::Regular => Kind::File,
                        gio::FileType::SymbolicLink => Kind::Link,
                        _ => Kind::Other,
                    };
                    (target, kind)
                }
            };
            let name = files::display(OsStr::new(info.display_name().as_str()));
            let modified = info
                .has_attribute("time::modified")
                .then(|| {
                    UNIX_EPOCH
                        .checked_add(Duration::from_secs(info.attribute_uint64("time::modified")))
                })
                .flatten();
            let size = if kind == Kind::File && info.has_attribute("standard::size") {
                u64::try_from(info.size()).ok()
            } else {
                None
            };
            let remote_identity = if guard_entries && kind != Kind::Network {
                RemoteIdentity::capture_listed(&target, &info)
            } else {
                None
            };
            rows.push((
                name.to_lowercase(),
                Entry {
                    location: Location::Remote(target),
                    name,
                    kind,
                    size,
                    modified,
                    identity: None,
                    remote_identity,
                    label: None,
                },
            ));
        }
    }
    rows.sort_unstable_by(|(a_key, a), (b_key, b)| {
        (a.kind == Kind::File)
            .cmp(&(b.kind == Kind::File))
            .then_with(|| a_key.cmp(b_key))
    });
    Ok(Listing {
        location,
        entries: rows.into_iter().map(|(_, row)| row).collect(),
        vanished: 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sftp_file_info() -> gio::FileInfo {
        let info = gio::FileInfo::new();
        info.set_file_type(gio::FileType::Regular);
        info.set_attribute_uint64("time::modified", 1234);
        info.set_attribute_uint64("standard::size", 0);
        info
    }

    #[test]
    fn remote_snapshot_requires_a_supported_type_and_meaningful_metadata() {
        let info = gio::FileInfo::new();
        assert!(RemoteIdentity::capture(&info).is_none());
        info.set_file_type(gio::FileType::Directory);
        info.set_attribute_string("id::filesystem", "share");
        info.set_attribute_string("etag::value", "");
        info.set_attribute_uint64("unix::inode", 0);
        info.set_attribute_uint64("standard::size", 0);
        assert!(RemoteIdentity::capture(&info).is_none());

        info.set_attribute_string("id::file", "server-id");
        assert!(RemoteIdentity::capture(&info).is_some());
        info.set_file_type(gio::FileType::Mountable);
        assert!(RemoteIdentity::capture(&info).is_none());
        assert!(RemoteIdentity::capture(&sftp_file_info()).is_some());
    }

    #[test]
    fn remote_snapshot_rejects_changes_and_missing_fields_but_allows_extra_fields() {
        let listed = sftp_file_info();
        listed.set_attribute_uint32("time::modified-usec", 5000);
        let snapshot = RemoteIdentity::capture(&listed).unwrap();

        let queried = listed.dup();
        queried.set_attribute_string("id::file", "available-on-query");
        queried.set_attribute_uint32("time::modified-nsec", 5_000_000);
        assert!(snapshot.matches(&queried));

        for name in [
            "standard::type",
            "standard::size",
            "time::modified",
            "time::modified-usec",
        ] {
            let queried = listed.dup();
            queried.remove_attribute(name);
            assert!(!snapshot.matches(&queried), "{name} disappeared");
        }
        let queried = listed.dup();
        queried.set_attribute_uint32("time::modified-usec", 5001);
        assert!(!snapshot.matches(&queried));
        queried.set_attribute_uint32("time::modified-usec", 5000);
        queried.set_attribute_uint64("standard::size", 1);
        assert!(!snapshot.matches(&queried));
        queried.set_attribute_uint64("standard::size", 0);
        queried.set_file_type(gio::FileType::Directory);
        assert!(!snapshot.matches(&queried));
    }

    #[test]
    fn remote_snapshot_checks_server_identity_even_when_size_and_mtime_match() {
        let listed = sftp_file_info();
        listed.set_attribute_string("etag::value", "original");
        listed.set_attribute_uint64("unix::inode", 112);
        let snapshot = RemoteIdentity::capture(&listed).unwrap();

        let queried = listed.dup();
        assert!(snapshot.matches(&queried));
        queried.set_attribute_uint64("unix::inode", 113);
        assert!(!snapshot.matches(&queried));
        queried.set_attribute_uint64("unix::inode", 112);
        queried.set_attribute_string("etag::value", "replacement");
        assert!(!snapshot.matches(&queried));
    }

    #[test]
    fn listed_smb_inode_is_not_compared_to_a_stat_inode() {
        let uri = RemoteUri::parse("smb://server/share/report").unwrap();
        let listed = sftp_file_info();
        listed.set_attribute_uint64("unix::inode", 422);
        let selected = RemoteIdentity::capture_listed(&uri, &listed).unwrap();
        let queried = listed.dup();
        queried.set_attribute_uint64("unix::inode", 915);
        assert!(selected.matches(&queried));
        let transferring = RemoteIdentity::capture(&queried).unwrap();
        queried.set_attribute_uint64("unix::inode", 916);
        assert!(!transferring.matches(&queried));
        queried.set_attribute_uint64("standard::size", 20);
        assert!(!selected.matches(&queried));
        listed.remove_attribute("time::modified");
        assert!(RemoteIdentity::capture_listed(&uri, &listed).is_none());
    }

    #[test]
    fn remote_verification_fails_on_replacement_disappearance_and_cancellation() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("selected");
        let replacement = tmp.path().join("replacement");
        std::fs::write(&path, "original").unwrap();
        let file = gio::File::for_path(&path);
        let cancel = gio::Cancellable::new();
        let info = file
            .query_info(
                REMOTE_IDENTITY_ATTRIBUTES,
                REMOTE_QUERY_FLAGS,
                Some(&cancel),
            )
            .unwrap();
        let snapshot = RemoteIdentity::capture(&info).unwrap();
        assert!(snapshot.verify(&file, &cancel).is_ok());

        let stopped = gio::Cancellable::new();
        stopped.cancel();
        assert!(snapshot.verify(&file, &stopped).is_err());

        std::fs::write(&replacement, "different file").unwrap();
        std::fs::rename(replacement, &path).unwrap();
        let error = snapshot.verify(&file, &cancel).unwrap_err();
        assert!(error.contains("выберите его заново"));
        std::fs::remove_file(path).unwrap();
        assert_eq!(snapshot.verify(&file, &cancel), Err(error));
    }

    #[test]
    fn remote_verification_inspects_the_symlink_not_its_target() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target");
        let link = tmp.path().join("link");
        let file = gio::File::for_path(&link);
        let cancel = gio::Cancellable::new();
        std::fs::write(&target, "target").unwrap();
        std::os::unix::fs::symlink("target", &link).unwrap();
        let info = file
            .query_info(
                REMOTE_IDENTITY_ATTRIBUTES,
                REMOTE_QUERY_FLAGS,
                Some(&cancel),
            )
            .unwrap();
        assert_eq!(remote_file_type(&info), gio::FileType::SymbolicLink);
        let snapshot = RemoteIdentity::capture(&info).unwrap();
        let other_link = info.dup();
        // A trailing slash matters for a symlink to a regular file, even
        // though Path's component-wise equality ignores it.
        other_link.set_attribute_byte_string("standard::symlink-target", "target/");
        assert!(!snapshot.matches(&other_link));

        std::fs::remove_file(target).unwrap();
        assert!(snapshot.verify(&file, &cancel).is_ok());
    }

    #[test]
    fn place_prefers_custom_xdg_path_and_falls_back_to_home_subdir() {
        let home = Path::new("/home/example");
        assert_eq!(
            Place::Downloads.resolve(home, |kind| {
                assert_eq!(kind, glib::UserDirectory::Downloads);
                Some(home.join("Загрузки"))
            }),
            Location::Local(home.join("Загрузки"))
        );
        assert_eq!(
            Place::Documents.resolve(home, |_| None),
            Location::Local(home.join("Documents"))
        );
        assert_eq!(
            Place::Music.resolve(home, |_| None),
            Location::Local(home.join("Music"))
        );
        assert_eq!(
            Place::Home.resolve(home, |_| None),
            Location::Local(home.into())
        );
        assert_eq!(
            Place::Root.resolve(home, |_| None),
            Location::Local(PathBuf::from("/"))
        );
        assert!(Place::Network.resolve(home, |_| None).is_network_root());
    }

    #[test]
    fn detects_the_synology_drive_sync_folder() {
        let temp = tempfile::tempdir().unwrap();
        assert_eq!(synology_drive(temp.path()), None);
        let path = temp.path().join("SynologyDrive");
        std::fs::create_dir(&path).unwrap();
        assert_eq!(synology_drive(temp.path()), Some(Location::Local(path)));
    }

    #[test]
    fn allows_bookmarking_smb_server_roots_but_not_discovery_targets() {
        for valid in [
            "smb://server/",
            "smb://server/Public",
            "sftp://user@server/home/user",
            "ftp://server/pub",
            "ftps://user@server/pub",
            "dav://user@server/remote.php/dav/files/user/",
            "davs://server/",
            "nfs://server/export",
            "afp://user@server/volume",
        ] {
            let location = Location::Remote(RemoteUri::parse(valid).unwrap());
            assert!(location.is_bookmarkable_remote(), "{valid}");
        }
        for invalid in ["network:///", "smb:///", "dns-sd://local/"] {
            let location = Location::Remote(RemoteUri::parse(invalid).unwrap());
            assert!(!location.is_bookmarkable_remote(), "{invalid}");
        }
    }

    #[test]
    fn accepts_browsable_uris_without_launcher_targets_or_inline_secrets() {
        for valid in [
            "network:///",
            "smb:///",
            "smb://server/Public%20Share",
            "sftp://[::1]:2222/",
            "sftp://build_user-3@server:2222/home/build_user-3",
            "ftp://server/pub",
            "ftps://user@server/pub",
            "dav://user@server/remote.php/dav/files/user/",
            "davs://server/",
            "nfs://server/export",
            "afp://user@server/volume",
            "dns-sd://local/",
        ] {
            assert!(RemoteUri::parse(valid).is_some(), "{valid}");
        }
        for invalid in [
            "file:///etc",
            "https://server/",
            "smb:server",
            "sftp://",
            "smb://user:secret@server/share",
            "smb://user@server/share",
            "sftp://user:secret@server/",
            "sftp://user%3asecret@server/",
            "sftp://user;value@server/",
            "sftp://-user@server/",
            "sftp://@server/",
            "ftp://user:secret@server/",
            "dav://user:secret@server/",
            "smb://host/share#part",
            "smb://host/share\n",
        ] {
            assert!(RemoteUri::parse(invalid).is_none(), "{invalid:?}");
        }
    }
}
