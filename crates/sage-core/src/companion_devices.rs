//! Explicit device preferences in the encrypted local store. Names and routes
//! resolve references, not authority. A companion route must be reauthenticated
//! when used; an AirDrop display name is only a chooser hint, never a peer key.
use std::collections::BTreeSet;

use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{CoreError, CoreResult, storage::LocalStore};

const KEY: &str = "companion_device_directory_v1";
pub const MAX_DEVICES: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceKind {
    Iphone,
    Ipad,
    Mac,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ShareRoute {
    Airdrop { recipient_hint: String },
    Companion { peer_id: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum CompanionRecipient {
    Default { device_kind: DeviceKind },
    Saved { id: Uuid },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum CompanionContent {
    File { path: std::path::PathBuf },
    HttpsLink { url: String },
    CurrentItem { source: ShareReferenceKind },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShareReferenceKind {
    Foreground,
    File,
    HttpsLink,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShareMethod {
    SavedRoute,
    Companion,
    Airdrop,
}

/// The exact live target and bytes presented in one sender approval.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompanionShareReview {
    pub profile_id: Uuid,
    pub name: String,
    pub peer_id: String,
    pub session_id: Uuid,
    pub directory_revision: u64,
    pub bytes: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceProfile {
    pub id: Uuid,
    pub device_kind: DeviceKind,
    pub name: String,
    pub route: ShareRoute,
    pub default_for_sharing: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceProfileInput {
    pub id: Option<Uuid>,
    pub device_kind: DeviceKind,
    pub name: String,
    pub route: ShareRoute,
    pub default_for_sharing: bool,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceDirectory {
    pub revision: u64,
    pub devices: Vec<DeviceProfile>,
}

fn invalid(message: &str) -> CoreError {
    CoreError::InvalidAction(message.into())
}
pub(crate) fn valid_device_label(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value.trim() == value
        && !value.chars().any(char::is_control)
        && crate::redaction::redact_for_persistence(value) == value
}

pub fn parse_peer_id(value: &str) -> CoreResult<sage_peer::PeerId> {
    if !crate::features::valid_lower_hex_digest(value) {
        return Err(invalid("Use the exact paired device fingerprint"));
    }
    let mut bytes = [0; 32];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&value[index * 2..index * 2 + 2], 16)
            .map_err(|_| invalid("Invalid paired device fingerprint"))?;
    }
    Ok(sage_peer::PeerId::from_bytes(bytes))
}

impl DeviceProfileInput {
    pub fn validate(&self) -> CoreResult<()> {
        if self.id.is_some_and(|id| id.is_nil()) || !valid_device_label(&self.name) {
            return Err(invalid(
                "Device name must be 1–128 characters without control characters",
            ));
        }
        match &self.route {
            ShareRoute::Airdrop { recipient_hint } if valid_device_label(recipient_hint) => Ok(()),
            ShareRoute::Companion { peer_id } => parse_peer_id(peer_id).map(|_| ()),
            _ => Err(invalid(
                "Enter the exact AirDrop display name for this device",
            )),
        }
    }
}

impl DeviceDirectory {
    pub fn digest(&self) -> CoreResult<String> {
        self.validate()?;
        Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(self)?)))
    }

    pub fn default_for(&self, kind: DeviceKind) -> Option<&DeviceProfile> {
        self.devices
            .iter()
            .find(|device| device.device_kind == kind && device.default_for_sharing)
    }

    pub(crate) fn resolve(&self, recipient: &CompanionRecipient) -> CoreResult<&DeviceProfile> {
        match recipient {
            CompanionRecipient::Default { device_kind } => self.default_for(*device_kind),
            CompanionRecipient::Saved { id } => self.devices.iter().find(|device| device.id == *id),
        }
        .ok_or_else(|| {
            CoreError::InvalidAction(match recipient {
                CompanionRecipient::Default { .. } => {
                    "Choose a saved device or set a sharing default for that device type".into()
                }
                CompanionRecipient::Saved { .. } => {
                    "The selected device preference is unavailable".into()
                }
            })
        })
    }

    pub(crate) fn resolve_companion(
        &self,
        recipient: &CompanionRecipient,
    ) -> CoreResult<(&DeviceProfile, sage_peer::PeerId)> {
        let device = self.resolve(recipient)?;
        let ShareRoute::Companion { peer_id } = &device.route else {
            return Err(CoreError::ExecutorUnavailable(
                "This device uses AirDrop. Choose its recipient in the system AirDrop picker."
                    .into(),
            ));
        };
        Ok((device, parse_peer_id(peer_id)?))
    }

    pub(crate) fn validate(&self) -> CoreResult<()> {
        if self.devices.len() > MAX_DEVICES || (self.revision == 0 && !self.devices.is_empty()) {
            return Err(invalid(
                "Device directory exceeds its bound or has no revision",
            ));
        }
        let mut ids = BTreeSet::new();
        let mut defaults = BTreeSet::new();
        for device in &self.devices {
            DeviceProfileInput {
                id: Some(device.id),
                device_kind: device.device_kind,
                name: device.name.clone(),
                route: device.route.clone(),
                default_for_sharing: device.default_for_sharing,
            }
            .validate()?;
            if !ids.insert(device.id)
                || (device.default_for_sharing && !defaults.insert(device.device_kind))
            {
                return Err(invalid(
                    "Device directory contains duplicate identities or defaults",
                ));
            }
        }
        Ok(())
    }
}

pub(crate) enum DeviceChange {
    Save {
        input: DeviceProfileInput,
        new_id: Uuid,
    },
    Forget {
        id: Uuid,
    },
}

impl DeviceChange {
    pub(crate) fn apply(&self, before: &DeviceDirectory) -> CoreResult<DeviceDirectory> {
        before.validate()?;
        let mut directory = before.clone();
        match self {
            Self::Save { input, new_id } => {
                input.validate()?;
                let id = match input.id {
                    Some(id) if directory.devices.iter().any(|device| device.id == id) => id,
                    Some(_) => return Err(invalid("The selected device no longer exists")),
                    None if new_id.is_nil()
                        || directory.devices.iter().any(|device| device.id == *new_id) =>
                    {
                        return Err(invalid("New device identity is invalid or already used"));
                    }
                    None if directory.devices.len() < MAX_DEVICES => *new_id,
                    None => return Err(invalid("The device directory is full")),
                };
                if input.default_for_sharing {
                    for device in &mut directory.devices {
                        if device.device_kind == input.device_kind {
                            device.default_for_sharing = false;
                        }
                    }
                }
                let profile = DeviceProfile {
                    id,
                    device_kind: input.device_kind,
                    name: input.name.clone(),
                    route: input.route.clone(),
                    default_for_sharing: input.default_for_sharing,
                };
                if let Some(stored) = directory.devices.iter_mut().find(|device| device.id == id) {
                    *stored = profile;
                } else {
                    directory.devices.push(profile);
                }
            }
            Self::Forget { id } => {
                let index = directory
                    .devices
                    .iter()
                    .position(|device| device.id == *id)
                    .ok_or_else(|| invalid("The selected device no longer exists"))?;
                directory.devices.remove(index);
            }
        }
        directory.revision = directory
            .revision
            .checked_add(1)
            .ok_or_else(|| invalid("Device preference revision is exhausted"))?;
        directory.validate()?;
        Ok(directory)
    }
}

fn read(db: &rusqlite::Connection) -> CoreResult<DeviceDirectory> {
    let text: Option<String> = db
        .query_row(
            "SELECT value_json FROM settings WHERE key=?1",
            [KEY],
            |row| row.get(0),
        )
        .optional()?;
    let directory = match text {
        Some(text) if text.len() <= 64 * 1024 => serde_json::from_str(&text)?,
        Some(_) => return Err(invalid("Stored device directory exceeds its bound")),
        None => DeviceDirectory::default(),
    };
    directory.validate()?;
    Ok(directory)
}

pub(crate) fn inventory_count(db: &rusqlite::Connection) -> CoreResult<u64> {
    Ok(read(db)?.devices.len() as u64)
}

impl LocalStore {
    pub fn device_directory(&self) -> CoreResult<DeviceDirectory> {
        self.with_connection(|db| Ok(read(db)?))
    }

    /// Native preference writes use compare-and-swap over the whole directory.
    /// No observed or model-generated name can silently replace a default.
    pub(crate) fn save_device_profile(
        &self,
        expected_revision: u64,
        input: DeviceProfileInput,
    ) -> CoreResult<DeviceDirectory> {
        self.change_device_directory(
            expected_revision,
            None,
            DeviceChange::Save {
                input,
                new_id: Uuid::new_v4(),
            },
            || Ok(()),
        )
    }

    /// Model-facing changes compare the reviewed whole-directory digest inside
    /// the same transaction as the update. The caller's final Stop/expiry check
    /// runs after acquiring storage and before any write.
    pub(crate) fn change_device_directory(
        &self,
        expected_revision: u64,
        expected_digest: Option<&str>,
        change: DeviceChange,
        before_write: impl FnOnce() -> CoreResult<()>,
    ) -> CoreResult<DeviceDirectory> {
        self.with_connection(|db| {
            let transaction=db.transaction()?;
            let before=read(&transaction)?;
            let digest_matches = match expected_digest { Some(digest) => before.digest()? == digest, None => true };
            if before.revision != expected_revision || !digest_matches {
                return Err(invalid("Device preferences changed. Reload and review them before saving.").into());
            }
            let directory=change.apply(&before)?;
            let encoded=serde_json::to_string(&directory)?;
            before_write()?;
            transaction.execute("INSERT INTO settings(key,value_json,updated_at) VALUES(?1,?2,?3) ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json,updated_at=excluded.updated_at",params![KEY,encoded,chrono::Utc::now().to_rfc3339()])?;
            transaction.commit()?;
            let verified=read(db)?;
            if verified!=directory {return Err(invalid("Device preferences could not be read back").into())}
            Ok(verified)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::SecretBytes;

    fn input(name: &str, kind: DeviceKind) -> DeviceProfileInput {
        DeviceProfileInput {
            id: None,
            device_kind: kind,
            name: name.into(),
            route: ShareRoute::Airdrop {
                recipient_hint: name.into(),
            },
            default_for_sharing: true,
        }
    }

    #[test]
    fn explicit_defaults_survive_reopen_and_stale_writes_never_change_them() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("devices.db");
        let store = LocalStore::open_encrypted(&path, &SecretBytes::new(vec![7; 32])).unwrap();
        let first = store
            .save_device_profile(0, input("First phone", DeviceKind::Iphone))
            .unwrap();
        assert_eq!(first.revision, 1);
        assert!(
            store
                .save_device_profile(0, input("Unreviewed", DeviceKind::Iphone))
                .is_err()
        );
        assert_eq!(store.device_directory().unwrap(), first);
        let second = store
            .save_device_profile(1, input("Other phone", DeviceKind::Iphone))
            .unwrap();
        assert_eq!(second.devices.len(), 2);
        assert_eq!(
            second.default_for(DeviceKind::Iphone).unwrap().name,
            "Other phone"
        );
        let third = store
            .save_device_profile(2, input("Desk Mac", DeviceKind::Mac))
            .unwrap();
        assert_eq!(
            third.default_for(DeviceKind::Iphone).unwrap().name,
            "Other phone"
        );
        drop(store);
        let reopened = LocalStore::open_encrypted(&path, &SecretBytes::new(vec![7; 32])).unwrap();
        assert_eq!(reopened.device_directory().unwrap(), third);
        assert!(
            !std::fs::read(path)
                .unwrap()
                .windows(11)
                .any(|bytes| bytes == b"Other phone")
        );
    }

    #[test]
    fn profile_inputs_and_stored_defaults_fail_closed_when_ambiguous_or_unbounded() {
        for name in ["", " bad", "bad\nname"] {
            assert!(input(name, DeviceKind::Iphone).validate().is_err())
        }
        let mut profile = input("Phone", DeviceKind::Iphone);
        profile.route = ShareRoute::Companion {
            peer_id: "Phone".into(),
        };
        assert!(profile.validate().is_err());
        assert!(serde_json::from_value::<DeviceProfileInput>(serde_json::json!({"device_kind":"iphone","name":"Phone","route":{"kind":"airdrop","recipient_hint":"Phone","grant":"all"},"default_for_sharing":true})).is_err());
        let record = DeviceProfile {
            id: Uuid::new_v4(),
            device_kind: DeviceKind::Iphone,
            name: "Phone".into(),
            route: ShareRoute::Airdrop {
                recipient_hint: "Phone".into(),
            },
            default_for_sharing: true,
        };
        let mut duplicate = record.clone();
        duplicate.id = Uuid::new_v4();
        assert!(
            DeviceDirectory {
                revision: 1,
                devices: vec![record, duplicate]
            }
            .validate()
            .is_err()
        );
    }
}
