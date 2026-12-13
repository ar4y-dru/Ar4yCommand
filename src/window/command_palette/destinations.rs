use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

use gtk::glib;

use super::{Commander, fold};
use crate::{files, locations::Location, settings::OptionId};

#[derive(Clone, Copy)]
pub(super) enum Source {
    Tab { pane: usize, index: usize },
    Favorite,
    History,
}

pub(super) struct Destination {
    pub(super) source: Source,
    pub(super) location: Location,
    pub(super) title: String,
    pub(super) path: String,
    search_title: String,
    search_path: String,
    search_uri: Option<String>,
}

impl Destination {
    fn new(location: Location, source: Source, name: Option<&str>) -> Self {
        let (title, path, search_uri) = match &location {
            Location::Remote(uri) => {
                let address = uri.as_str();
                let path = display_uri(address);
                let title = address
                    .split_once("://")
                    .and_then(|(_, rest)| rest.trim_end_matches('/').rsplit('/').next())
                    .filter(|name| !name.is_empty())
                    .map(display_uri);
                let search_uri = (path != address).then(|| fold(address));
                (title, path, search_uri)
            }
            _ => (None, location.label(), None),
        };
        let title = name
            .map(|name| files::display(OsStr::new(name)))
            .or(title)
            .or_else(|| {
                let name = match &location {
                    Location::Local(path) => path.file_name(),
                    Location::Archive(index, folder) => {
                        folder.file_name().or_else(|| index.path().file_name())
                    }
                    _ => None,
                };
                name.map(files::display)
            })
            .unwrap_or_else(|| path.clone());
        Self {
            source,
            location,
            search_title: fold(&title),
            search_path: fold(&path),
            search_uri,
            title,
            path,
        }
    }

    fn score(&self, query: &str, terms: &[&str]) -> Option<usize> {
        if self.search_title == query
            || self.search_path == query
            || self.search_uri.as_deref() == Some(query)
        {
            return Some(0);
        }
        terms.iter().try_fold(1, |score, &term| {
            let cost = if self.search_title.starts_with(term) {
                0
            } else if self.search_title.contains(term) {
                1
            } else if self.search_path.contains(term)
                || self
                    .search_uri
                    .as_ref()
                    .is_some_and(|uri| uri.contains(term))
            {
                2
            } else {
                return None;
            };
            Some(score + cost)
        })
    }
}

fn display_uri(uri: &str) -> String {
    glib::Uri::unescape_bytes(uri, None)
        .map(|bytes| files::display(OsStr::from_bytes(bytes.as_ref())))
        .unwrap_or_else(|_| files::display(OsStr::new(uri)))
}

pub(super) fn collect(state: &Commander) -> Vec<Destination> {
    let prefs = &state.preferences;
    let active = state.active.get();
    let panes = [active, 1 - active];
    let mut items = Vec::new();
    if prefs.settings.get(OptionId::Tabs) {
        for pane in panes {
            for (index, location) in prefs.tab_locations(pane).iter().enumerate() {
                items.push(Destination::new(
                    location.clone(),
                    Source::Tab { pane, index },
                    None,
                ));
            }
        }
    }
    if let Some(location) = crate::locations::synology_drive(&state.home) {
        items.push(Destination::new(
            location,
            Source::Favorite,
            Some("Synology Drive"),
        ));
    }
    items.extend(
        prefs
            .settings
            .favorites()
            .map(|path| Destination::new(Location::Local(path), Source::Favorite, None)),
    );
    items.extend(prefs.settings.network_favorites().into_iter().map(|item| {
        Destination::new(
            Location::Remote(item.last),
            Source::Favorite,
            Some(&item.name),
        )
    }));
    for pane in panes {
        for location in prefs.location_history(pane).iter() {
            // Preserve separate tab and favorite actions, but omit a history
            // row when the same location is already listed.
            if !matches!(location, Location::Results(_))
                && !items.iter().any(|item| item.location == *location)
            {
                items.push(Destination::new(location.clone(), Source::History, None));
            }
        }
    }
    items
}

pub(super) fn matches(items: &[Destination], query: &str) -> Vec<(usize, usize)> {
    let query = fold(query);
    let query = query.trim();
    if query.is_empty() {
        return Vec::new();
    }
    let terms: Vec<_> = query.split_whitespace().collect();
    let mut matches: Vec<_> = items
        .iter()
        .enumerate()
        .filter_map(|(index, item)| item.score(query, &terms).map(|score| (score, index)))
        .collect();
    matches.sort_by_key(|&(score, _)| score);
    matches
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::locations::RemoteUri;

    #[test]
    fn searches_names_and_parent_paths_and_ranks_exact_matches_first() {
        let items = [
            Destination::new(
                Location::Local("/home/Работа/Копия отчётов".into()),
                Source::Favorite,
                None,
            ),
            Destination::new(
                Location::Local("/home/Работа/Отчёты".into()),
                Source::History,
                None,
            ),
        ];
        assert_eq!(matches(&items, "  ОТЧЕТЫ  "), [(0, 1)]);
        assert_eq!(matches(&items, "  ОТЧЕТ  работа ")[0].1, 1);
        assert_eq!(matches(&items, "/HOME/работа/отчеты"), [(0, 1)]);
        assert!(matches(&items, " ").is_empty());
        assert!(matches(&items, "../отчеты").is_empty());
    }

    #[test]
    fn searches_network_favorite_names_and_both_forms_of_the_address() {
        let uri = RemoteUri::parse("sftp://host/Public%20Share").unwrap();
        let items = [Destination::new(
            Location::Remote(uri.clone()),
            Source::Favorite,
            Some("Сервер сборок"),
        )];
        assert_eq!(items[0].path, "sftp://host/Public Share");
        assert_eq!(items[0].location, Location::Remote(uri));
        assert_eq!(matches(&items, "СЕРВЕР СБОРОК"), [(0, 0)]);
        assert_eq!(matches(&items, "sftp://host/Public%20Share"), [(0, 0)]);
        assert_eq!(matches(&items, "sftp://host/Public Share"), [(0, 0)]);
        assert_eq!(matches(&items, "сбор host").len(), 1);
    }
}
