use std::path::{Component, PathBuf};

use gtk::{gio, glib, prelude::*};
use serde_json::{Value, json};

use crate::locations::{Location, RemoteUri};

pub const MAX_TABS: usize = 32;
pub const MAX_SETS: usize = 32;
pub const MAX_NAME: usize = 80;

/// Persistent workspaces and linked navigation only use browsable folders,
/// never a search result, an archive, or a network discovery view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Folder {
    Local(PathBuf),
    Remote(RemoteUri),
}

impl Folder {
    pub fn from_location(location: &Location) -> Option<Self> {
        match location {
            Location::Local(path) if path.is_absolute() => Some(Self::Local(path.clone())),
            Location::Remote(uri) if location.is_transfer_remote() => {
                Some(Self::Remote(uri.clone()))
            }
            _ => None,
        }
    }

    pub fn location(&self) -> Location {
        match self {
            Self::Local(path) => Location::Local(path.clone()),
            Self::Remote(uri) => Location::Remote(uri.clone()),
        }
    }

    fn uri(&self) -> String {
        match self {
            Self::Local(path) => gio::File::for_path(path).uri().to_string(),
            Self::Remote(uri) => uri.as_str().into(),
        }
    }

    pub(crate) fn from_uri(value: &str) -> Option<Self> {
        if value.chars().any(char::is_control) {
            return None;
        }
        if value.starts_with("file:///") {
            // A URI round-trip preserves even filenames that are not UTF-8.
            let (path, host) = glib::filename_from_uri(value).ok()?;
            return (host.is_none() && path.is_absolute()).then_some(Self::Local(path));
        }
        Self::from_location(&Location::Remote(RemoteUri::parse(value)?))
    }

    /// Map the source location under its anchor to the corresponding relative
    /// folder under the other anchor; never propagate an upward escape.
    pub fn counterpart(&self, current: &Self, peer: &Self) -> Option<Self> {
        let relative = match (self, current) {
            (Self::Local(root), Self::Local(path)) => path.strip_prefix(root).ok()?.to_owned(),
            (Self::Remote(root), Self::Remote(path)) => {
                let (root, path) = (root.file(), path.file());
                if root.equal(&path) {
                    PathBuf::new()
                } else {
                    root.relative_path(&path)?
                }
            }
            _ => return None,
        };
        if relative.as_os_str().is_empty() {
            return Some(peer.clone());
        }
        if !relative
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
        {
            return None;
        }
        match peer {
            Self::Local(root) => Some(Self::Local(root.join(relative))),
            Self::Remote(root) => {
                let root = root.file();
                let file = root.resolve_relative_path(&relative);
                if root.relative_path(&file).as_deref() != Some(relative.as_path()) {
                    return None;
                }
                Self::from_uri(&file.uri())
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedPane {
    pub tabs: Vec<Folder>,
    pub selected: usize,
}

impl SavedPane {
    pub fn capture(tabs: &[Location], active: usize) -> Option<Self> {
        Folder::from_location(tabs.get(active)?)?;
        let selected = tabs[..active]
            .iter()
            .filter_map(Folder::from_location)
            .count();
        Some(Self {
            tabs: tabs.iter().filter_map(Folder::from_location).collect(),
            selected,
        })
    }

    pub fn current(&self) -> &Folder {
        &self.tabs[self.selected]
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Workspace {
    pub name: String,
    pub panes: [SavedPane; 2],
    pub active: usize,
}

pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.trim() == name
        && name.chars().count() <= MAX_NAME
        && !name.chars().any(char::is_control)
}

pub fn encode(sets: &[Workspace]) -> String {
    Value::Array(
        sets.iter()
            .map(|set| {
                json!({
                    "name": set.name,
                    "active": set.active,
                    "panes": set.panes.each_ref().map(|pane| json!({
                        "tabs": pane.tabs.iter().map(Folder::uri).collect::<Vec<_>>(),
                        "selected": pane.selected,
                    })),
                })
            })
            .collect(),
    )
    .to_string()
}

pub fn decode(raw: &str) -> Vec<Workspace> {
    serde_json::from_str::<Vec<Value>>(raw)
        .map(|records| decode_records(&records))
        .unwrap_or_default()
}

pub fn decode_backup(raw: &str) -> Option<Vec<Workspace>> {
    let records: Vec<Value> = serde_json::from_str(raw).ok()?;
    let sets = decode_records(&records);
    (sets.len() == records.len()).then_some(sets)
}

fn decode_records(records: &[Value]) -> Vec<Workspace> {
    fn record(value: &Value) -> Option<Workspace> {
        fn pane(value: &Value) -> Option<SavedPane> {
            let tabs = value.get("tabs")?.as_array()?;
            if tabs.is_empty() || tabs.len() > MAX_TABS {
                return None;
            }
            let selected = usize::try_from(value.get("selected")?.as_u64()?).ok()?;
            if selected >= tabs.len() {
                return None;
            }
            let tabs = tabs
                .iter()
                .map(|tab| Folder::from_uri(tab.as_str()?))
                .collect::<Option<Vec<_>>>()?;
            Some(SavedPane { tabs, selected })
        }

        let name = value.get("name")?.as_str()?.to_owned();
        let active = usize::try_from(value.get("active")?.as_u64()?).ok()?;
        let [left, right] = value.get("panes")?.as_array()?.as_slice() else {
            return None;
        };
        (valid_name(&name) && active < 2).then_some(())?;
        Some(Workspace {
            name,
            panes: [pane(left)?, pane(right)?],
            active,
        })
    }
    let mut sets: Vec<Workspace> = Vec::new();
    for set in records.iter().take(MAX_SETS).filter_map(record) {
        if !sets
            .iter()
            .any(|existing| existing.name.to_lowercase() == set.name.to_lowercase())
        {
            sets.push(set);
        }
    }
    sets
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt, path::Path, sync::Arc};

    fn folder(uri: &str) -> Folder {
        Folder::from_uri(uri).unwrap()
    }

    #[test]
    fn settings_round_trip_preserves_tab_order_focus_and_path_bytes() {
        let weird = Folder::Local(Path::new("/tmp").join(OsStr::from_bytes(b"dir-\xff%")));
        let sample = Workspace {
            name: "Проект & сервер".into(),
            active: 1,
            panes: [
                SavedPane {
                    tabs: vec![weird, folder("file:///tmp/other")],
                    selected: 1,
                },
                SavedPane {
                    tabs: vec![
                        folder("sftp://login@host/team/sub"),
                        folder("smb://host/share"),
                    ],
                    selected: 0,
                },
            ],
        };
        let data = encode(std::slice::from_ref(&sample));
        assert_eq!(decode(&data), [sample]);
    }

    #[test]
    fn skips_bad_records_and_does_not_store_credentials_or_discovery_urls() {
        for uri in [
            "file://other-host/tmp",
            "file:///tmp/%00",
            "network:///",
            "smb://host/",
            "sftp://user:password@host/project",
            "sftp://host/path?token=abc",
            "https://example.invalid",
        ] {
            assert!(Folder::from_uri(uri).is_none(), "{uri}");
        }
        let pane = json!({"tabs": ["file:///tmp"], "selected": 0});
        let valid = json!({"name": "Local", "active": 1, "panes": [pane, pane]});
        let mut wrong = valid.clone();
        wrong["panes"][0]["selected"] = json!(1);
        let data = json!([wrong, valid, valid]);
        assert_eq!(decode(&data.to_string()).len(), 1);
        assert!(!valid_name("bad\nname"));
    }

    #[test]
    fn filters_ephemeral_tabs_without_shifting_the_selected_folder() {
        let result = Location::Results(Arc::new(crate::locations::SearchResults {
            root: "/tmp".into(),
            paths: Vec::new(),
        }));
        let saved = SavedPane::capture(
            &[
                result.clone(),
                folder("file:///tmp/first").location(),
                folder("sftp://login@host/selected").location(),
                result.clone(),
            ],
            2,
        )
        .unwrap();
        assert_eq!(saved.selected, 1);
        assert_eq!(saved.current(), &folder("sftp://login@host/selected"));
        assert!(SavedPane::capture(&[result], 0).is_none());
    }

    #[test]
    fn counterparts_follow_relative_paths_in_both_directions() {
        let left = folder("file:///project");
        let right = folder("file:///backup");
        assert_eq!(
            left.counterpart(&folder("file:///project/docs/nested"), &right),
            Some(folder("file:///backup/docs/nested")),
        );
        assert_eq!(
            right.counterpart(&folder("file:///backup/docs"), &left),
            Some(folder("file:///project/docs")),
        );
        assert_eq!(right.counterpart(&right, &left), Some(left.clone()));
        assert!(
            left.counterpart(&folder("file:///project-old/docs"), &right)
                .is_none()
        );
        assert!(
            left.counterpart(&Folder::Local("/project/../elsewhere".into()), &right)
                .is_none()
        );
    }

    #[test]
    fn counterparts_support_escaped_network_folder_names() {
        let left = folder("file:///project");
        let right = folder("sftp://user@host/team");
        let source = folder("file:///project/space%20%231/%25");
        let remote = left.counterpart(&source, &right).unwrap();
        assert_eq!(right.counterpart(&remote, &left), Some(source));
        assert!(
            right
                .counterpart(&folder("sftp://user@other/team/a"), &left)
                .is_none()
        );
        assert!(
            right
                .counterpart(&folder("sftp://user@host/team-other/a"), &left)
                .is_none()
        );
    }
}
