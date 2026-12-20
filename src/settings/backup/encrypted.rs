use std::io;

use argon2::{Algorithm, Argon2, Params, Version};
use chacha20poly1305::{
    KeyInit, XChaCha20Poly1305, XNonce,
    aead::{AeadInPlace, OsRng, rand_core::RngCore},
};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use super::{SettingsBackup, check_file_size, check_size, invalid};
use crate::settings::SavedPassword;

pub(super) const MAX_ENCRYPTED_BYTES: usize = 2 * 1024 * 1024;
pub(super) const VAULT_LIMIT: usize = 84 * 1024 * 1024;
const VAULT_V3: &[u8] = b"ar4yCommander encrypted backup 3\n";
const VAULT_V2: &[u8] = b"ar4yCommander encrypted backup 2\n";
const FAMILY: &[u8] = b"ar4yCommander encrypted backup ";
const MAGIC: &[u8] = b"ar4yCommander encrypted backup 1\n";
const SALT_BYTES: usize = 16;
const NONCE_BYTES: usize = 24;
const TAG_BYTES: usize = 16;
const MAX_MASTER_BYTES: usize = 1024;
const MAX_KEYFILE_BYTES: usize = 16 * 1024 * 1024;

pub struct EncryptedBackup;

pub struct OpenedVault {
    settings: String,
    master: Zeroizing<String>,
    keyfile: Option<Zeroizing<Vec<u8>>>,
    vault: Vec<u8>,
}

impl OpenedVault {
    #[allow(clippy::type_complexity)]
    pub fn into_parts(
        self,
    ) -> (
        String,
        Zeroizing<String>,
        Option<Zeroizing<Vec<u8>>>,
        Vec<u8>,
    ) {
        (self.settings, self.master, self.keyfile, self.vault)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Payload<S, P> {
    settings: S,
    passwords: P,
}

impl EncryptedBackup {
    pub fn is_encrypted(data: &[u8]) -> bool {
        data.starts_with(FAMILY)
    }

    pub fn seal(
        settings: &str,
        passwords: &[SavedPassword],
        passphrase: &str,
    ) -> io::Result<Vec<u8>> {
        check_passphrase(passphrase, true)?;
        check_size(settings.len())?;
        if !SettingsBackup::from_bytes(settings.as_bytes())?
            .password_scope()
            .validates(passwords)
        {
            return Err(invalid());
        }
        let mut payload = Zeroizing::new(Vec::new());
        serde_json::to_writer(
            &mut *payload,
            &Payload {
                settings,
                passwords,
            },
        )
        .map_err(|_| invalid())?;
        Self::encrypt(payload, passphrase, MAGIC)
    }

    pub fn has_vault(bytes: &[u8]) -> bool {
        bytes.starts_with(VAULT_V3) || bytes.starts_with(VAULT_V2)
    }

    pub fn seal_vault(
        settings: &str,
        path: &std::path::Path,
        access: &crate::settings::network_keepass::DatabaseAccess,
        passphrase: &str,
    ) -> io::Result<Vec<u8>> {
        check_passphrase(passphrase, true)?;
        if !SettingsBackup::from_bytes(settings.as_bytes())?.includes_network() {
            return Err(invalid());
        }
        let vault = crate::settings::network_keepass::validated_snapshot(path, access)?;
        let keyfile = access
            .keyfile()
            .map(crate::settings::network_keepass::keyfile_snapshot)
            .transpose()?;
        if access.master().len() > MAX_MASTER_BYTES
            || keyfile
                .as_ref()
                .is_some_and(|bytes| bytes.len() > MAX_KEYFILE_BYTES)
        {
            return Err(invalid());
        }
        let mut payload = Zeroizing::new(Vec::new());
        payload.extend_from_slice(&(settings.len() as u32).to_le_bytes());
        payload.extend_from_slice(settings.as_bytes());
        payload.extend_from_slice(&(access.master().len() as u32).to_le_bytes());
        payload.extend_from_slice(access.master().as_bytes());
        let keyfile_len = keyfile.as_ref().map_or(0, |bytes| bytes.len());
        payload.extend_from_slice(&(keyfile_len as u32).to_le_bytes());
        if let Some(bytes) = keyfile {
            payload.extend_from_slice(&bytes);
        }
        payload.extend_from_slice(&vault);
        Self::encrypt(payload, passphrase, VAULT_V3)
    }

    pub fn open_vault(data: &[u8], passphrase: &str) -> io::Result<OpenedVault> {
        if data.starts_with(VAULT_V3) {
            Self::open_vault_v3(data, passphrase)
        } else if data.starts_with(VAULT_V2) {
            Self::open_vault_v2(data, passphrase)
        } else {
            Err(io::Error::other(crate::tr!(
                "Версия зашифрованной копии не поддерживается."
            )))
        }
    }

    fn open_vault_v3(data: &[u8], passphrase: &str) -> io::Result<OpenedVault> {
        let payload = Self::decrypt(data, passphrase, VAULT_V3)?;
        let payload = &payload[..];
        let settings_len = read_u32(payload, 0)?;
        check_size(settings_len)?;
        let mut offset = 4;
        let settings = take_slice(payload, &mut offset, settings_len)?;
        let settings = std::str::from_utf8(settings).map_err(|_| invalid())?;
        if !SettingsBackup::from_bytes(settings.as_bytes())?.includes_network() {
            return Err(invalid());
        }
        let master_len = read_u32(payload, offset)?;
        offset = offset.checked_add(4).ok_or_else(invalid)?;
        if master_len > MAX_MASTER_BYTES {
            return Err(invalid());
        }
        let master = take_slice(payload, &mut offset, master_len)?;
        let keyfile_len = read_u32(payload, offset)?;
        offset = offset.checked_add(4).ok_or_else(invalid)?;
        if keyfile_len > MAX_KEYFILE_BYTES {
            return Err(invalid());
        }
        let keyfile = (keyfile_len > 0)
            .then(|| take_slice(payload, &mut offset, keyfile_len))
            .transpose()?;
        let vault = payload.get(offset..).ok_or_else(invalid)?;
        if vault.is_empty() {
            return Err(invalid());
        }
        let master = std::str::from_utf8(master).map_err(|_| invalid())?;
        crate::settings::network_keepass::validate_bytes_with_keyfile(vault, master, keyfile)?;
        Ok(OpenedVault {
            settings: settings.to_owned(),
            master: Zeroizing::new(master.to_owned()),
            keyfile: keyfile.map(|bytes| Zeroizing::new(bytes.to_vec())),
            vault: vault.to_vec(),
        })
    }

    fn open_vault_v2(data: &[u8], master: &str) -> io::Result<OpenedVault> {
        let payload = Self::decrypt(data, master, VAULT_V2)?;
        let size = read_u32(&payload, 0)?;
        check_size(size)?;
        let mut offset = 4;
        let settings = take_slice(&payload, &mut offset, size)?;
        let settings = std::str::from_utf8(settings).map_err(|_| invalid())?;
        if !SettingsBackup::from_bytes(settings.as_bytes())?.includes_network() {
            return Err(invalid());
        }
        let vault = payload.get(offset..).ok_or_else(invalid)?;
        crate::settings::network_keepass::validate_bytes_with_keyfile(vault, master, None)?;
        Ok(OpenedVault {
            settings: settings.to_owned(),
            master: Zeroizing::new(master.to_owned()),
            keyfile: None,
            vault: vault.to_vec(),
        })
    }

    fn encrypt(
        mut payload: Zeroizing<Vec<u8>>,
        passphrase: &str,
        magic: &[u8],
    ) -> io::Result<Vec<u8>> {
        let mut salt = [0u8; SALT_BYTES];
        let mut nonce = [0u8; NONCE_BYTES];
        OsRng.try_fill_bytes(&mut salt).map_err(|_| unavailable())?;
        OsRng
            .try_fill_bytes(&mut nonce)
            .map_err(|_| unavailable())?;
        let mut header = magic.to_vec();
        header.extend_from_slice(&salt);
        header.extend_from_slice(&nonce);

        Self::check_length(header.len() + payload.len() + TAG_BYTES, magic)?;
        cipher(passphrase, &salt)?
            .encrypt_in_place(XNonce::from_slice(&nonce), &header, &mut *payload)
            .map_err(|_| unavailable())?;
        header.extend_from_slice(&payload);
        Ok(header)
    }

    // This half can run off the GTK thread. KeyFile parsing and credential
    // scope validation are performed before offering the Import button.
    pub fn open(data: &[u8], passphrase: &str) -> io::Result<(String, Vec<SavedPassword>)> {
        let ciphertext = Self::decrypt(data, passphrase, MAGIC)?;
        let decoded: Payload<String, Vec<SavedPassword>> =
            serde_json::from_slice(&ciphertext).map_err(|_| invalid())?;
        check_size(decoded.settings.len())?;
        Ok((decoded.settings, decoded.passwords))
    }

    fn check_length(size: usize, magic: &[u8]) -> io::Result<()> {
        if is_vault_magic(magic) {
            if size >= VAULT_LIMIT {
                return Err(invalid());
            }
            Ok(())
        } else {
            check_file_size(size, true)
        }
    }

    fn decrypt(data: &[u8], passphrase: &str, magic: &[u8]) -> io::Result<Zeroizing<Vec<u8>>> {
        Self::check_length(data.len(), magic)?;
        if !data.starts_with(magic) {
            return Err(io::Error::other(crate::tr!(
                "Версия зашифрованной копии не поддерживается."
            )));
        }
        let header_bytes = magic.len() + SALT_BYTES + NONCE_BYTES;
        if data.len() < header_bytes + TAG_BYTES {
            return Err(invalid());
        }
        let (header, body) = data.split_at(header_bytes);
        let (salt, nonce) = header[magic.len()..].split_at(SALT_BYTES);
        let mut payload = Zeroizing::new(body.to_vec());
        // Use the detached API so the unused tag does not truncate the
        // zeroizing buffer and leave plaintext beyond its length.
        let (ciphertext, tag) = payload.split_at_mut(body.len() - TAG_BYTES);
        cipher(passphrase, salt)?
            .decrypt_in_place_detached(
                XNonce::from_slice(nonce),
                header,
                ciphertext,
                tag[..].into(),
            )
            .map_err(|_| io::Error::other(crate::tr!("Неверный пароль или копия повреждена.")))?;
        payload.truncate(body.len() - TAG_BYTES);
        Ok(payload)
    }
}

fn is_vault_magic(magic: &[u8]) -> bool {
    magic == VAULT_V3 || magic == VAULT_V2
}

fn read_u32(bytes: &[u8], offset: usize) -> io::Result<usize> {
    let raw = bytes
        .get(offset..offset.checked_add(4).ok_or_else(invalid)?)
        .ok_or_else(invalid)?;
    Ok(u32::from_le_bytes(raw.try_into().unwrap()) as usize)
}

fn take_slice<'a>(bytes: &'a [u8], offset: &mut usize, len: usize) -> io::Result<&'a [u8]> {
    let end = offset.checked_add(len).ok_or_else(invalid)?;
    let value = bytes.get(*offset..end).ok_or_else(invalid)?;
    *offset = end;
    Ok(value)
}

fn check_passphrase(passphrase: &str, saving: bool) -> io::Result<()> {
    if (saving && passphrase.chars().take(12).count() < 12) || passphrase.len() > 1024 {
        return Err(io::Error::other(crate::tr!(
            "Недопустимая длина пароля копии."
        )));
    }
    Ok(())
}

fn cipher(passphrase: &str, salt: &[u8]) -> io::Result<XChaCha20Poly1305> {
    if passphrase.is_empty() || passphrase.len() > 1024 {
        return Err(io::Error::other(crate::tr!(
            "Недопустимая длина пароля копии."
        )));
    }
    // Argon2id v1.3, 64 MiB, 3 passes and a single lane. Parameters are fixed
    // by the file version, never read from an untrusted file.
    let params = Params::new(64 * 1024, 3, 1, Some(32)).expect("valid backup KDF parameters");
    let mut key = Zeroizing::new([0u8; 32]);
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into(passphrase.as_bytes(), salt, key.as_mut())
        .map_err(|_| unavailable())?;
    Ok(XChaCha20Poly1305::new((&*key).into()))
}

fn unavailable() -> io::Error {
    io::Error::other(crate::tr!(
        "Не удалось зашифровать или расшифровать копию настроек."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{
        Settings, WindowLayout,
        network_keepass::{self, DatabaseAccess},
    };

    #[test]
    fn opens_legacy_v2_vault_with_the_database_master_password() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let database = dir.path().join("legacy.kdbx");
        let master = "legacy database master";
        let access = DatabaseAccess::new(Zeroizing::new(master.into()), None)?;
        network_keepass::create_database(&database, &access)?;
        let vault = network_keepass::validated_snapshot(&database, &access)?;
        let settings = Settings {
            data: gtk::glib::KeyFile::new(),
        };
        let settings = settings.export_backup(
            WindowLayout {
                width: 918,
                height: 510,
                divider: Some(380),
                maximized: false,
                compact: [false, true],
            },
            true,
        )?;
        let mut payload = Zeroizing::new(Vec::new());
        payload.extend_from_slice(&(settings.len() as u32).to_le_bytes());
        payload.extend_from_slice(settings.as_bytes());
        payload.extend_from_slice(&vault);
        let legacy = EncryptedBackup::encrypt(payload, master, VAULT_V2)?;
        assert!(EncryptedBackup::has_vault(&legacy));

        let opened = EncryptedBackup::open_vault(&legacy, master)?;
        let (settings, restored_master, keyfile, bytes) = opened.into_parts();
        assert_eq!(restored_master.as_str(), master);
        assert!(keyfile.is_none());
        assert!(SettingsBackup::from_bytes(settings.as_bytes())?.includes_network());
        network_keepass::validate_bytes_with_keyfile(&bytes, &restored_master, None)?;
        Ok(())
    }
}
