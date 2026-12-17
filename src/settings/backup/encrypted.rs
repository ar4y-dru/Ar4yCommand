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
pub(super) const VAULT_LIMIT: usize = 66 * 1024 * 1024;
const VAULT: &[u8] = b"ar4yCommander encrypted backup 2\n";
const FAMILY: &[u8] = b"ar4yCommander encrypted backup ";
const MAGIC: &[u8] = b"ar4yCommander encrypted backup 1\n";
const SALT_BYTES: usize = 16;
const NONCE_BYTES: usize = 24;
const TAG_BYTES: usize = 16;
const HEADER_BYTES: usize = MAGIC.len() + SALT_BYTES + NONCE_BYTES;

pub struct EncryptedBackup;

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
        if passphrase.chars().take(12).count() < 12 || passphrase.len() > 1024 {
            return Err(io::Error::other("Недопустимая длина пароля копии."));
        }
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
        bytes.starts_with(VAULT)
    }

    pub fn seal_vault(settings: &str, path: &std::path::Path, master: &str) -> io::Result<Vec<u8>> {
        if !SettingsBackup::from_bytes(settings.as_bytes())?.includes_network() {
            return Err(invalid());
        }
        let vault = crate::settings::network_keepass::validated_snapshot(path, master)?;
        let mut payload = Zeroizing::new(Vec::new());
        payload.extend_from_slice(&(settings.len() as u32).to_le_bytes());
        payload.extend_from_slice(settings.as_bytes());
        payload.extend_from_slice(&vault);
        Self::encrypt(payload, master, VAULT)
    }

    pub fn open_vault(data: &[u8], master: &str) -> io::Result<(String, Vec<u8>)> {
        let payload = Self::decrypt(data, master, VAULT)?;
        let size =
            u32::from_le_bytes(payload.get(..4).ok_or_else(invalid)?.try_into().unwrap()) as usize;
        check_size(size)?;
        let settings = std::str::from_utf8(payload.get(4..4 + size).ok_or_else(invalid)?)
            .map_err(|_| invalid())?;
        if !SettingsBackup::from_bytes(settings.as_bytes())?.includes_network() {
            return Err(invalid());
        }
        let vault = &payload[4 + size..];
        crate::settings::network_keepass::validate_bytes(vault, master)?;
        Ok((settings.to_owned(), vault.to_vec()))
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
        if magic == VAULT {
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
            return Err(io::Error::other(
                "Версия зашифрованной копии не поддерживается.",
            ));
        }
        if data.len() < HEADER_BYTES + TAG_BYTES {
            return Err(invalid());
        }
        let (header, body) = data.split_at(HEADER_BYTES);
        let (salt, nonce) = header[MAGIC.len()..].split_at(SALT_BYTES);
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
            .map_err(|_| io::Error::other("Неверный пароль или копия повреждена."))?;
        payload.truncate(body.len() - TAG_BYTES);
        Ok(payload)
    }
}

fn cipher(passphrase: &str, salt: &[u8]) -> io::Result<XChaCha20Poly1305> {
    if passphrase.is_empty() || passphrase.len() > 1024 {
        return Err(io::Error::other("Недопустимая длина пароля копии."));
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
    io::Error::other("Не удалось зашифровать или расшифровать копию настроек.")
}
