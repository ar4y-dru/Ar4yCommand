use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    time::{Duration, UNIX_EPOCH},
};

use gtk::{gio, glib, prelude::*};

use crate::files;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Location {
    Local(PathBuf),
    Remote(RemoteUri),
}

impl Location {
    pub fn file(&self) -> gio::File {
        match self {
            Self::Local(path) => gio::File::for_path(path),
            Self::Remote(uri) => uri.file(),
        }
    }

    pub fn is_transfer_remote(&self) -> bool {
        let Self::Remote(uri) = self else {
            return false;
        };
        uri.0.starts_with("sftp://")
            || uri
                .0
                .strip_prefix("smb://")
                .and_then(|address| address.split('/').nth(1))
                .is_some_and(|share| !share.is_empty())
    }

    pub fn label(&self) -> String {
        match self {
            Self::Local(path) => files::display(path.as_os_str()),
            Self::Remote(uri) => files::display(OsStr::new(&uri.0)),
        }
    }

    pub fn local_path(&self) -> Option<&Path> {
        match self {
            Self::Local(path) => Some(path),
            Self::Remote(_) => None,
        }
    }

    pub fn parent(&self) -> Option<Self> {
        match self {
            Self::Local(path) => path.parent().map(|parent| Self::Local(parent.to_owned())),
            Self::Remote(uri) if uri.is_network_root() => None,
            Self::Remote(uri) => Some(Self::Remote(
                uri.file()
                    .parent()
                    .and_then(|file| RemoteUri::parse(&file.uri()))
                    .unwrap_or_else(RemoteUri::network),
            )),
        }
    }

    pub fn is_network_root(&self) -> bool {
        matches!(self, Self::Remote(uri) if uri.is_network_root())
    }
}

const NETWORK_URI: &str = "network:///";

#[derive(Clone, Debug, PartialEq, Eq)]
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
        if !matches!(text.split_once("://")?.0, "smb" | "sftp" | "dns-sd")
            || text.chars().any(char::is_control)
        {
            return None;
        }
        let uri = glib::Uri::parse(text, glib::UriFlags::ENCODED).ok()?;
        // Accept only browsable network locations, not arbitrary launcher targets or inline secrets.
        if uri.host().is_none_or(|host| host.is_empty())
            || uri.userinfo().is_some()
            || uri.query().is_some()
            || uri.fragment().is_some()
        {
            return None;
        }
        Some(Self(uri.to_str().to_string()))
    }

    pub fn file(&self) -> gio::File {
        gio::File::for_uri(&self.0)
    }

    fn is_network_root(&self) -> bool {
        self.0 == NETWORK_URI
    }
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
            Self::Home => "Домашняя папка",
            Self::Downloads => "Загрузки",
            Self::Root => "Корень файловой системы",
            Self::Documents => "Документы",
            Self::Music => "Музыка",
            Self::Network => "Сеть",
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

#[derive(Clone)]
pub struct Entry {
    pub location: Location,
    pub name: String,
    pub kind: Kind,
    pub size: Option<u64>,
    pub modified: Option<std::time::SystemTime>,
    pub identity: Option<files::FileIdentity>,
}

pub struct Listing {
    pub location: Location,
    pub entries: Vec<Entry>,
    pub vanished: usize,
}

pub async fn scan_remote(
    uri: RemoteUri,
    show_hidden: bool,
    window: glib::WeakRef<gtk::ApplicationWindow>,
) -> Result<Listing, glib::Error> {
    let file = uri.file();
    let enumerate = || {
        file.enumerate_children_future(
        "standard::name,standard::display-name,standard::type,standard::is-hidden,standard::target-uri,standard::size,time::modified",
        gio::FileQueryInfoFlags::NONE, glib::Priority::DEFAULT,
    )
    };
    let enumerator = match enumerate().await {
        Err(error) if error.matches(gio::IOErrorEnum::NotMounted) && !uri.is_network_root() => {
            let mount = gtk::MountOperation::new(window.upgrade().as_ref());
            match file
                .mount_enclosing_volume_future(gio::MountMountFlags::NONE, Some(&mount))
                .await
            {
                Ok(()) => (),
                Err(error) if error.matches(gio::IOErrorEnum::AlreadyMounted) => (),
                Err(error) => return Err(error),
            }
            enumerate().await?
        }
        result => result?,
    };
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
            let (target, kind) = match info.file_type() {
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
            rows.push((
                name.to_lowercase(),
                Entry {
                    location: Location::Remote(target),
                    name,
                    kind,
                    size,
                    modified,
                    identity: None,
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
        location: Location::Remote(uri),
        entries: rows.into_iter().map(|(_, row)| row).collect(),
        vanished: 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn accepts_browsable_uris_without_launcher_targets_or_credentials() {
        for valid in [
            "network:///",
            "smb:///",
            "smb://server/Public%20Share",
            "sftp://[::1]:2222/",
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
            "smb://host/share#part",
            "smb://host/share\n",
        ] {
            assert!(RemoteUri::parse(invalid).is_none(), "{invalid:?}");
        }
    }
}
