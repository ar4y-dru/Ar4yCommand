use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet, HashMap},
    io,
};

use gtk::{gio, glib, prelude::*};
use libsecret::{
    Collection, CollectionCreateFlags, CollectionFlags, Item, ItemCreateFlags, SearchFlags,
    Service, ServiceFlags, Value, prelude::*,
};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use super::NetworkFavorite;
use crate::locations::RemoteUri;

// These are the compatibility attributes used by the GVfs SMB/SFTP
// backends. Do not enumerate the keyring or load credentials by host alone.
const SCHEMA_KEY: &str = "xdg:schema";
const SCHEMA: &str = "org.gnome.keyring.NetworkPassword";
const MAX_PASSWORDS: usize = 128;
const MAX_PASSWORD_BYTES: usize = 4096;

type Attributes = BTreeMap<String, String>;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SavedPassword {
    attributes: Attributes,
    password: Zeroizing<String>,
}

#[derive(Clone)]
pub struct NetworkCredential {
    pub username: Option<String>,
    pub domain: Option<String>,
    pub password: Zeroizing<String>,
}

#[derive(Clone, Eq, Ord, PartialEq, PartialOrd)]
pub(super) struct Endpoint {
    pub(super) scheme: String,
    pub(super) host: String,
    pub(super) port: Option<String>,
    pub(super) login: Option<String>,
    pub(super) path: String,
}

impl Endpoint {
    pub(super) fn parse(address: &RemoteUri) -> Option<Self> {
        let uri = glib::Uri::parse(address.as_str(), glib::UriFlags::ENCODED).ok()?;
        let scheme = uri.scheme();
        if !matches!(scheme.as_str(), "smb" | "sftp") {
            return None;
        }
        let host = uri.host()?;
        Some(Self {
            scheme: scheme.to_string(),
            host: if scheme == "smb" {
                host.to_lowercase()
            } else {
                host.to_string()
            },
            port: (uri.port() > 0).then(|| uri.port().to_string()),
            login: uri.userinfo().map(|value| value.to_string()),
            path: uri.path().to_string(),
        })
    }

    fn query(&self) -> HashMap<&str, &str> {
        self.query_with(None, None)
    }

    fn query_with<'a>(
        &'a self,
        username: Option<&'a str>,
        domain: Option<&'a str>,
    ) -> HashMap<&'a str, &'a str> {
        let mut query = [
            (SCHEMA_KEY, SCHEMA),
            ("server", self.host.as_str()),
            ("protocol", self.scheme.as_str()),
        ]
        .into_iter()
        .collect::<HashMap<_, _>>();
        if let Some(port) = self.port.as_deref() {
            query.insert("port", port);
        }
        if let Some(login) = username.or(self.login.as_deref()) {
            query.insert("user", login);
        }
        if let Some(domain) = domain {
            query.insert("domain", domain);
        }
        if self.scheme == "sftp" {
            query.insert("authtype", "password");
        }
        query
    }

    pub(super) fn display_host(&self) -> String {
        match self.port.as_deref() {
            Some(port) => format!("{}:{port}", self.host),
            None => self.host.clone(),
        }
    }

    pub(super) fn url(&self, username: Option<&str>, root: bool) -> String {
        let login = username
            .filter(|value| !value.is_empty())
            .map(|value| format!("{value}@"))
            .unwrap_or_default();
        let port = self
            .port
            .as_deref()
            .map(|value| format!(":{value}"))
            .unwrap_or_default();
        let path = if root {
            if self.scheme == "smb" {
                self.path
                    .split('/')
                    .find(|part| !part.is_empty())
                    .map(|share| format!("/{share}"))
                    .unwrap_or_default()
            } else {
                String::new()
            }
        } else {
            self.path.trim_end_matches('/').to_string()
        };
        format!("{}://{login}{}{port}{path}", self.scheme, self.host)
    }

    fn matches(&self, attributes: &Attributes) -> bool {
        let get = |key| attributes.get(key).map(String::as_str);
        get("port") == self.port.as_deref()
            && self
                .query()
                .into_iter()
                .all(|(key, value)| get(key) == Some(value))
            && match self.scheme.as_str() {
                // No SSH private-key passphrases, SSH key paths or unrelated
                // libsecret schemas can be copied/restored.
                "sftp" => get("domain").is_none(),
                "smb" => get("authtype").is_none(),
                _ => false,
            }
    }
}

pub struct PasswordScope(BTreeSet<Endpoint>);

impl PasswordScope {
    pub fn new(favorites: &[NetworkFavorite]) -> Self {
        Self(
            favorites
                .iter()
                .flat_map(|item| [&item.root, &item.last])
                .filter_map(Endpoint::parse)
                .collect(),
        )
    }

    fn matches(&self, attributes: &Attributes) -> bool {
        attributes.iter().all(|(key, value)| {
            matches!(
                key.as_str(),
                SCHEMA_KEY | "server" | "protocol" | "port" | "user" | "domain" | "authtype"
            ) && value.len() <= 1024
                && !value.chars().any(char::is_control)
        }) && self.0.iter().any(|endpoint| endpoint.matches(attributes))
    }

    pub fn validates(&self, passwords: &[SavedPassword]) -> bool {
        let mut unique = BTreeSet::new();
        !passwords.is_empty()
            && passwords.len() <= MAX_PASSWORDS
            && passwords.iter().all(|record| {
                self.matches(&record.attributes)
                    && valid_password(&record.password)
                    && unique.insert(&record.attributes)
            })
    }

    pub async fn load(&self) -> io::Result<Vec<SavedPassword>> {
        if self.0.is_empty() {
            return Err(io::Error::other(crate::tr!(
                "Сначала добавьте нужные подключения SMB/SFTP в избранное."
            )));
        }
        let service = open_service().await?;
        let Some(collection) = default_collection(&service).await? else {
            return Ok(Vec::new());
        };
        let mut matches = BTreeMap::<Attributes, Item>::new();
        for endpoint in &self.0 {
            let mut items = collection
                .search_future(None, endpoint.query(), SearchFlags::ALL)
                .await
                .map_err(|_| read_error())?;
            items.sort_by_key(|item| Reverse(item.modified()));
            for item in items {
                let attributes = item.attributes().into_iter().collect::<Attributes>();
                if self.matches(&attributes) {
                    matches.entry(attributes).or_insert(item);
                    if matches.len() > MAX_PASSWORDS {
                        return Err(io::Error::other(crate::tr!(
                            "Слишком много сохранённых паролей для одной копии."
                        )));
                    }
                }
            }
        }
        if matches.is_empty() {
            return Ok(Vec::new());
        }
        // Ask the desktop to unlock only the permanent default collection,
        // and fetch secrets only after checking the returned attributes.
        unlock(&service, &collection).await?;
        let mut records = Vec::with_capacity(matches.len());
        for (attributes, item) in matches {
            item.load_secret_future().await.map_err(|_| read_error())?;
            let secret = item.secret().ok_or_else(read_error)?;
            let bytes = Zeroizing::new(secret.get());
            let password = std::str::from_utf8(&bytes)
                .ok()
                .filter(|password| valid_password(password))
                .ok_or_else(read_error)?;
            records.push(SavedPassword {
                attributes,
                password: Zeroizing::new(password.to_owned()),
            });
        }
        Ok(records)
    }
}

pub async fn lookup_system_password(address: &RemoteUri) -> io::Result<Option<NetworkCredential>> {
    let Some(endpoint) = Endpoint::parse(address) else {
        return Ok(None);
    };
    let service = open_service().await?;
    let Some(collection) = default_collection(&service).await? else {
        return Ok(None);
    };
    let mut items = collection
        .search_future(None, endpoint.query(), SearchFlags::ALL)
        .await
        .map_err(|_| read_error())?;
    items.sort_by_key(|item| Reverse(item.modified()));
    let item = items.into_iter().find(|item| {
        let attributes = item.attributes().into_iter().collect::<Attributes>();
        endpoint.matches(&attributes)
    });
    let Some(item) = item else {
        return Ok(None);
    };
    unlock(&service, &collection).await?;
    item.load_secret_future().await.map_err(|_| read_error())?;
    let secret = item.secret().ok_or_else(read_error)?;
    let bytes = Zeroizing::new(secret.get());
    let password = std::str::from_utf8(&bytes)
        .ok()
        .filter(|password| valid_password(password))
        .ok_or_else(read_error)?;
    let attributes = item.attributes().into_iter().collect::<Attributes>();
    let username = attributes
        .get("user")
        .filter(|value| valid_identity(value))
        .cloned();
    let domain = attributes
        .get("domain")
        .filter(|value| valid_identity(value))
        .cloned();
    Ok(Some(NetworkCredential {
        username,
        domain,
        password: Zeroizing::new(password.to_owned()),
    }))
}

pub async fn store_system_password(
    address: &RemoteUri,
    credential: &NetworkCredential,
) -> io::Result<()> {
    let endpoint = Endpoint::parse(address).ok_or_else(read_error)?;
    if !valid_identity_opt(credential.username.as_deref())
        || !valid_identity_opt(credential.domain.as_deref())
        || !valid_password(&credential.password)
    {
        return Err(read_error());
    }
    let service = open_service().await?;
    let collection = match default_collection(&service).await? {
        Some(collection) => collection,
        None => Collection::create_future(
            Some(&service),
            "ar4yCommander",
            Some("default"),
            CollectionCreateFlags::NONE,
        )
        .await
        .map_err(|_| unavailable())?,
    };
    unlock(&service, &collection).await?;
    let attributes = credential_attributes(&endpoint, credential);
    let query = attributes
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect::<HashMap<_, _>>();
    let existing = collection
        .search_future(None, query, SearchFlags::ALL)
        .await
        .map_err(|_| unavailable())?
        .into_iter()
        .find(|item| {
            item.attributes()
                .into_iter()
                .collect::<Attributes>()
                .iter()
                .all(|(key, value)| attributes.get(key) == Some(value))
        });
    let secret = Value::new(&credential.password, "text/plain");
    if let Some(item) = existing {
        return item
            .set_secret_future(&secret)
            .await
            .map_err(|_| unavailable());
    }
    let label = format!(
        "ar4yCommander — {}://{}",
        endpoint.scheme,
        endpoint.display_host()
    );
    Item::create_future(
        &collection,
        None,
        attributes
            .iter()
            .map(|(key, value)| (key.clone(), value.as_str()))
            .collect(),
        &label,
        &secret,
        ItemCreateFlags::NONE,
    )
    .await
    .map(|_| ())
    .map_err(|_| unavailable())
}

fn credential_attributes(endpoint: &Endpoint, credential: &NetworkCredential) -> Attributes {
    let mut attributes = endpoint
        .query_with(credential.username.as_deref(), credential.domain.as_deref())
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect::<Attributes>();
    attributes.insert(SCHEMA_KEY.into(), SCHEMA.into());
    attributes
}

fn valid_identity(value: &str) -> bool {
    !value.is_empty() && value.len() <= 1024 && !value.chars().any(char::is_control)
}

fn valid_identity_opt(value: Option<&str>) -> bool {
    value.is_none_or(valid_identity)
}

#[derive(Default)]
pub struct RestoreReport {
    pub added: usize,
    pub existing: usize,
    pub failed: usize,
}

// Call only after confirmation, validation against the backup's imported
// favorites, and successful commit of the application's settings.
pub async fn restore_passwords(records: Vec<SavedPassword>) -> io::Result<RestoreReport> {
    let service = open_service().await?;
    let mut report = RestoreReport::default();
    let mut dest = None;
    for record in records {
        let query = record
            .attributes
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
            .collect::<HashMap<_, _>>();
        // Search metadata across all collections (including locked ones). Do
        // not read or replace credentials already on the destination system.
        match service.search_future(None, query, SearchFlags::ALL).await {
            Ok(existing)
                if existing.iter().any(|item| {
                    item.attributes().iter().collect::<BTreeMap<_, _>>()
                        == record.attributes.iter().collect()
                }) =>
            {
                report.existing += 1;
                continue;
            }
            Err(_) => {
                report.failed += 1;
                continue;
            }
            _ => {}
        }
        let collection = match &dest {
            Some(collection) => collection,
            None => {
                let collection = match default_collection(&service).await {
                    Ok(Some(collection)) => Ok(collection),
                    Ok(None) => Collection::create_future(
                        Some(&service),
                        "ar4yCommander",
                        Some("default"),
                        CollectionCreateFlags::NONE,
                    )
                    .await
                    .map_err(|_| unavailable()),
                    Err(error) => Err(error),
                };
                let Ok(collection) = collection else {
                    return Err(unavailable());
                };
                unlock(&service, &collection).await?;
                dest.insert(collection)
            }
        };
        let label = format!(
            "ar4yCommander — {}://{}",
            record.attributes["protocol"], record.attributes["server"],
        );
        let secret = Value::new(&record.password, "text/plain");
        let attributes = record
            .attributes
            .iter()
            .map(|(key, value)| (key.clone(), value.as_str()))
            .collect();
        if Item::create_future(
            collection,
            None,
            attributes,
            &label,
            &secret,
            ItemCreateFlags::NONE,
        )
        .await
        .is_ok()
        {
            report.added += 1;
        } else {
            report.failed += 1;
        }
    }
    Ok(report)
}

fn valid_password(password: &str) -> bool {
    !password.is_empty() && password.len() <= MAX_PASSWORD_BYTES && !password.contains('\0')
}

async fn open_service() -> io::Result<Service> {
    Service::get_future(ServiceFlags::NONE)
        .await
        .map_err(|_| unavailable())
}

async fn default_collection(service: &Service) -> io::Result<Option<Collection>> {
    Collection::for_alias_future(Some(service), "default", CollectionFlags::NONE)
        .await
        .map_err(|_| unavailable())
}

async fn unlock(service: &Service, collection: &Collection) -> io::Result<()> {
    if collection.is_locked()
        && service
            .unlock_future(&[collection.clone().upcast::<gio::DBusProxy>()])
            .await
            .map_err(|_| unavailable())?
            .is_empty()
    {
        return Err(unavailable());
    }
    Ok(())
}

fn unavailable() -> io::Error {
    io::Error::other(crate::tr!(
        "Хранилище паролей недоступно. Проверьте службу Secret Service и разблокируйте связку ключей."
    ))
}

fn read_error() -> io::Error {
    io::Error::other(crate::tr!(
        "Не удалось прочитать сохранённые пароли сетевых подключений."
    ))
}
