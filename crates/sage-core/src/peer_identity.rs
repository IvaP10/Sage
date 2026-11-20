//! Local peer signing identity backed by the configured operating-system store.
//!
//! The private seed is never written to Sage's database, logs, or debug output.
//! A peer identity is created lazily when a pairing flow explicitly requests it.

use std::sync::{Arc, Mutex};

use sage_peer::{DeviceIdentity, PeerDispatchJournal, PeerId, PublicPeerIdentity, StoredPeerTrust};
use zeroize::Zeroizing;

use crate::{CoreError, CoreResult, secrets::SecretStore};

const DEVICE_SIGNING_SEED_ACCOUNT: &str = "peer-device-signing-seed-v1";
const DISPATCH_JOURNAL_KEY_ACCOUNT: &str = "peer-dispatch-journal-hmac-v1";
const DEVICE_SIGNING_SEED_BYTES: usize = 32;
const PEER_TRUST_RECORD_BYTES: usize = 64;

/// Serializes first-use creation within one Sage Core process and keeps the
/// seed behind the platform `SecretStore` abstraction.
#[derive(Clone)]
pub(crate) struct PeerIdentityVault {
    secrets: Arc<dyn SecretStore>,
    creation_lock: Arc<Mutex<()>>,
}

impl PeerIdentityVault {
    pub(crate) fn new(secrets: Arc<dyn SecretStore>) -> Self {
        Self {
            secrets,
            creation_lock: Arc::new(Mutex::new(())),
        }
    }

    /// Load the stable device identity or create it on first explicit use.
    /// Callers must keep this blocking key-store operation off async control
    /// lanes; Sage Core's public async entry point does so.
    pub(crate) fn load_or_create(&self) -> CoreResult<DeviceIdentity> {
        let _guard = self
            .creation_lock
            .lock()
            .map_err(|_| CoreError::SecretStore("peer identity lock poisoned".into()))?;

        let seed = self.load_or_create_secret_locked(
            DEVICE_SIGNING_SEED_ACCOUNT,
            "peer identity randomness failed",
        )?;
        identity_from_seed(&seed)
    }

    /// Open the durable partition fence with its independent OS-stored HMAC
    /// key. The caller supplies a Core-owned path and retains the returned
    /// exclusive journal for the full peer-worker session.
    pub(crate) fn open_dispatch_journal(
        &self,
        path: impl AsRef<std::path::Path>,
    ) -> CoreResult<PeerDispatchJournal> {
        let _guard = self
            .creation_lock
            .lock()
            .map_err(|_| CoreError::SecretStore("peer identity lock poisoned".into()))?;
        let secret = self.load_or_create_secret_locked(
            DISPATCH_JOURNAL_KEY_ACCOUNT,
            "peer journal key randomness failed",
        )?;
        let mut key = Zeroizing::new([0_u8; DEVICE_SIGNING_SEED_BYTES]);
        key.copy_from_slice(secret.expose());
        PeerDispatchJournal::open(path, key).map_err(|error| {
            CoreError::Storage(format!(
                "peer dispatch journal could not be opened: {error}"
            ))
        })
    }

    /// Persist the authenticated peer identity and pairwise root in one
    /// platform-secret-store value keyed by its derived stable peer ID.
    pub(crate) fn store_peer_trust(
        &self,
        identity: PublicPeerIdentity,
        root_key: Zeroizing<[u8; 32]>,
    ) -> CoreResult<()> {
        let _guard = self
            .creation_lock
            .lock()
            .map_err(|_| CoreError::SecretStore("peer identity lock poisoned".into()))?;
        let checked = PublicPeerIdentity::from_verifying_key_bytes(*identity.verifying_key_bytes())
            .map_err(|_| CoreError::SecretStore("paired peer identity is invalid".into()))?;
        if checked != identity {
            return Err(CoreError::SecretStore(
                "paired peer identity does not match its verifying key".into(),
            ));
        }

        let mut record = Zeroizing::new([0_u8; PEER_TRUST_RECORD_BYTES]);
        record[..32].copy_from_slice(identity.verifying_key_bytes());
        record[32..].copy_from_slice(root_key.as_ref());
        let secret = crate::secrets::SecretBytes::new(record.to_vec());
        self.secrets
            .set(&peer_trust_account(identity.peer_id()), &secret)
    }

    pub(crate) fn load_peer_identity(
        &self,
        peer_id: PeerId,
    ) -> CoreResult<Option<PublicPeerIdentity>> {
        Ok(self.load_peer_trust(peer_id)?.map(|trust| trust.identity()))
    }

    pub(crate) fn load_peer_trust(&self, peer_id: PeerId) -> CoreResult<Option<StoredPeerTrust>> {
        let _guard = self
            .creation_lock
            .lock()
            .map_err(|_| CoreError::SecretStore("peer identity lock poisoned".into()))?;
        let Some(record) = self.secrets.get(&peer_trust_account(peer_id))? else {
            return Ok(None);
        };
        if record.expose().len() != PEER_TRUST_RECORD_BYTES {
            return Err(CoreError::SecretStore(
                "paired peer record has an invalid length".into(),
            ));
        }
        let verifying_key: [u8; 32] = record.expose()[..32]
            .try_into()
            .map_err(|_| CoreError::SecretStore("paired peer key is malformed".into()))?;
        let identity = PublicPeerIdentity::from_verifying_key_bytes(verifying_key)
            .map_err(|_| CoreError::SecretStore("paired peer key is invalid".into()))?;
        if identity.peer_id() != peer_id {
            return Err(CoreError::SecretStore(
                "paired peer record does not match its account identity".into(),
            ));
        }
        let mut root = Zeroizing::new([0_u8; 32]);
        root.copy_from_slice(&record.expose()[32..]);
        Ok(Some(StoredPeerTrust::from_protected_storage(
            identity, root,
        )))
    }

    pub(crate) fn delete_peer_trust(&self, peer_id: PeerId) -> CoreResult<()> {
        let _guard = self
            .creation_lock
            .lock()
            .map_err(|_| CoreError::SecretStore("peer identity lock poisoned".into()))?;
        self.secrets.delete(&peer_trust_account(peer_id))
    }

    fn load_or_create_secret_locked(
        &self,
        account: &str,
        randomness_error: &str,
    ) -> CoreResult<crate::secrets::SecretBytes> {
        if let Some(secret) = self.secrets.get(account)? {
            if secret.expose().len() != DEVICE_SIGNING_SEED_BYTES {
                return Err(CoreError::SecretStore(format!(
                    "OS secret `{account}` has an invalid length"
                )));
            }
            return Ok(secret);
        }

        let mut bytes = Zeroizing::new([0_u8; DEVICE_SIGNING_SEED_BYTES]);
        getrandom::fill(bytes.as_mut())
            .map_err(|error| CoreError::SecretStore(format!("{randomness_error}: {error}")))?;
        let secret = crate::secrets::SecretBytes::new(bytes.to_vec());
        self.secrets.set(account, &secret)?;
        Ok(secret)
    }
}

fn peer_trust_account(peer_id: PeerId) -> String {
    let mut account = String::with_capacity("peer-trust-v1-".len() + 64);
    account.push_str("peer-trust-v1-");
    for byte in peer_id.as_bytes() {
        use std::fmt::Write as _;
        write!(account, "{byte:02x}").expect("writing to a String cannot fail");
    }
    account
}

fn identity_from_seed(seed: &crate::secrets::SecretBytes) -> CoreResult<DeviceIdentity> {
    if seed.expose().len() != DEVICE_SIGNING_SEED_BYTES {
        return Err(CoreError::SecretStore(
            "peer signing seed has an invalid length".into(),
        ));
    }
    let mut bytes = Zeroizing::new([0_u8; DEVICE_SIGNING_SEED_BYTES]);
    bytes.copy_from_slice(seed.expose());
    Ok(DeviceIdentity::from_seed(*bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::{SecretBytes, testing::MemorySecretStore};

    #[test]
    fn identity_is_created_lazily_and_remains_stable_across_vault_reopen() {
        let secrets = Arc::new(MemorySecretStore::default());
        let first_vault = PeerIdentityVault::new(secrets.clone());
        assert!(secrets.get(DEVICE_SIGNING_SEED_ACCOUNT).unwrap().is_none());

        let first = first_vault.load_or_create().unwrap().public_identity();
        let seed = secrets
            .get(DEVICE_SIGNING_SEED_ACCOUNT)
            .unwrap()
            .expect("first explicit pairing use stores the seed");
        assert_eq!(seed.expose().len(), DEVICE_SIGNING_SEED_BYTES);

        let reopened = PeerIdentityVault::new(secrets.clone());
        let second = reopened.load_or_create().unwrap().public_identity();
        assert_eq!(first, second);
    }

    #[test]
    fn malformed_existing_seed_fails_closed_without_replacing_it() {
        let secrets = Arc::new(MemorySecretStore::default());
        secrets
            .set(DEVICE_SIGNING_SEED_ACCOUNT, &SecretBytes::new(vec![7; 31]))
            .unwrap();
        let before = secrets.get(DEVICE_SIGNING_SEED_ACCOUNT).unwrap().unwrap();

        assert!(
            PeerIdentityVault::new(secrets.clone())
                .load_or_create()
                .is_err()
        );
        let after = secrets.get(DEVICE_SIGNING_SEED_ACCOUNT).unwrap().unwrap();
        assert_eq!(before.expose(), after.expose());
    }

    #[test]
    fn dispatch_journal_key_is_separate_and_survives_journal_reopen() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("peer-dispatch.journal");
        let secrets = Arc::new(MemorySecretStore::default());
        let first_vault = PeerIdentityVault::new(secrets.clone());
        let identity = first_vault.load_or_create().unwrap().public_identity();
        let first_journal = first_vault.open_dispatch_journal(&path).unwrap();
        assert!(!first_journal.contains(&[0; 16], 0));
        drop(first_journal);

        let identity_seed = secrets.get(DEVICE_SIGNING_SEED_ACCOUNT).unwrap().unwrap();
        let journal_key = secrets.get(DISPATCH_JOURNAL_KEY_ACCOUNT).unwrap().unwrap();
        assert_eq!(identity_seed.expose().len(), DEVICE_SIGNING_SEED_BYTES);
        assert_eq!(journal_key.expose().len(), DEVICE_SIGNING_SEED_BYTES);
        assert_ne!(identity_seed.expose(), journal_key.expose());
        let journal_key_before = journal_key.expose().to_vec();

        let reopened_vault = PeerIdentityVault::new(secrets.clone());
        let reopened_identity = reopened_vault.load_or_create().unwrap().public_identity();
        assert_eq!(identity, reopened_identity);
        let reopened_journal = reopened_vault.open_dispatch_journal(&path).unwrap();
        assert!(!reopened_journal.contains(&[0; 16], 0));
        let journal_key_after = secrets.get(DISPATCH_JOURNAL_KEY_ACCOUNT).unwrap().unwrap();
        assert_eq!(journal_key_before, journal_key_after.expose());
    }

    #[test]
    fn malformed_dispatch_key_fails_closed_without_replacement() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("peer-dispatch.journal");
        let secrets = Arc::new(MemorySecretStore::default());
        secrets
            .set(DISPATCH_JOURNAL_KEY_ACCOUNT, &SecretBytes::new(vec![9; 33]))
            .unwrap();
        let before = secrets.get(DISPATCH_JOURNAL_KEY_ACCOUNT).unwrap().unwrap();

        assert!(
            PeerIdentityVault::new(secrets.clone())
                .open_dispatch_journal(&path)
                .is_err()
        );
        assert!(!path.exists());
        let after = secrets.get(DISPATCH_JOURNAL_KEY_ACCOUNT).unwrap().unwrap();
        assert_eq!(before.expose(), after.expose());
    }

    #[test]
    fn paired_peer_identity_and_root_are_bound_and_recoverable() {
        let secrets = Arc::new(MemorySecretStore::default());
        let vault = PeerIdentityVault::new(secrets.clone());
        let identity = DeviceIdentity::from_seed([0x73; 32]).public_identity();
        let peer_id = identity.peer_id();
        vault
            .store_peer_trust(identity, Zeroizing::new([0xa5; 32]))
            .unwrap();

        let reopened = PeerIdentityVault::new(secrets.clone());
        let stored_identity = reopened.load_peer_identity(peer_id).unwrap().unwrap();
        assert_eq!(stored_identity, identity);
        let stored_record = secrets.get(&peer_trust_account(peer_id)).unwrap().unwrap();
        assert_eq!(
            &stored_record.expose()[..32],
            identity.verifying_key_bytes()
        );
        assert_eq!(&stored_record.expose()[32..], &[0xa5; 32]);
        assert!(
            reopened
                .load_peer_identity(PeerId::from_bytes([0; 32]))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn peer_trust_can_be_forgotten_without_affecting_local_identity() {
        let secrets = Arc::new(MemorySecretStore::default());
        let vault = PeerIdentityVault::new(secrets);
        let identity = DeviceIdentity::from_seed([0x39; 32]).public_identity();
        let peer_id = identity.peer_id();
        vault
            .store_peer_trust(identity, Zeroizing::new([0x71; 32]))
            .unwrap();

        vault.delete_peer_trust(peer_id).unwrap();
        vault.delete_peer_trust(peer_id).unwrap();
        assert!(vault.load_peer_identity(peer_id).unwrap().is_none());
        assert!(vault.load_or_create().is_ok());
    }

    #[test]
    fn paired_peer_record_rejects_malformed_public_identity() {
        let secrets = Arc::new(MemorySecretStore::default());
        let peer_id = PeerId::from_bytes([0x39; 32]);
        secrets
            .set(
                &peer_trust_account(peer_id),
                &SecretBytes::new(vec![0xff; PEER_TRUST_RECORD_BYTES]),
            )
            .unwrap();

        assert!(
            PeerIdentityVault::new(secrets)
                .load_peer_identity(peer_id)
                .is_err()
        );
    }
}
