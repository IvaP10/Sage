use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::error::{CoreError, CoreResult};

const SERVICE: &str = "com.ivanpadeliya.sage";
const IPC_SECRET_ACCOUNT: &str = "local-ipc-v2";

#[derive(Zeroize, ZeroizeOnDrop)]
pub struct SecretBytes(Vec<u8>);

impl SecretBytes {
    pub fn new(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }

    pub fn expose(&self) -> &[u8] {
        &self.0
    }
}

impl std::fmt::Debug for SecretBytes {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("SecretBytes([REDACTED])")
    }
}

pub trait SecretStore: Send + Sync {
    fn get(&self, account: &str) -> CoreResult<Option<SecretBytes>>;
    fn set(&self, account: &str, secret: &SecretBytes) -> CoreResult<()>;
    fn delete(&self, account: &str) -> CoreResult<()>;
}

#[derive(Debug, Default)]
pub struct OsSecretStore;

impl SecretStore for OsSecretStore {
    fn get(&self, account: &str) -> CoreResult<Option<SecretBytes>> {
        let entry = keyring::Entry::new(SERVICE, account)
            .map_err(|error| CoreError::SecretStore(error.to_string()))?;
        let encoded = match entry.get_password() {
            Ok(encoded) => Zeroizing::new(encoded),
            Err(keyring::Error::NoEntry) => return Ok(None),
            Err(error) => return Err(CoreError::SecretStore(error.to_string())),
        };
        let decoded = STANDARD
            .decode(encoded.as_bytes())
            .map_err(|_| CoreError::SecretStore("secure-store value was malformed".into()))?;
        Ok(Some(SecretBytes::new(decoded)))
    }

    fn set(&self, account: &str, secret: &SecretBytes) -> CoreResult<()> {
        let entry = keyring::Entry::new(SERVICE, account)
            .map_err(|error| CoreError::SecretStore(error.to_string()))?;
        let encoded = Zeroizing::new(STANDARD.encode(secret.expose()));
        entry
            .set_password(encoded.as_str())
            .map_err(|error| CoreError::SecretStore(error.to_string()))
    }

    fn delete(&self, account: &str) -> CoreResult<()> {
        let entry = keyring::Entry::new(SERVICE, account)
            .map_err(|error| CoreError::SecretStore(error.to_string()))?;
        match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(error) => Err(CoreError::SecretStore(error.to_string())),
        }
    }
}

pub fn load_or_create_ipc_secret(store: Arc<dyn SecretStore>) -> CoreResult<SecretBytes> {
    if let Some(secret) = store.get(IPC_SECRET_ACCOUNT)? {
        if secret.expose().len() != 32 {
            return Err(CoreError::SecretStore(
                "local IPC key has an invalid length".into(),
            ));
        }
        return Ok(secret);
    }

    let mut bytes = Zeroizing::new(vec![0_u8; 32]);
    getrandom::fill(bytes.as_mut_slice())
        .map_err(|error| CoreError::SecretStore(format!("secure randomness failed: {error}")))?;
    let secret = SecretBytes::new(bytes.to_vec());
    store.set(IPC_SECRET_ACCOUNT, &secret)?;
    Ok(secret)
}

/// Browser hosts receive only their role key, never the native UI credential.
pub fn install_browser_ipc_secret(
    directory: &std::path::Path,
    root: &SecretBytes,
    store: &dyn SecretStore,
) -> CoreResult<()> {
    let secret = crate::ipc::derive_browser_secret(root);
    #[cfg(windows)]
    {
        let _ = directory;
        store.set("browser-ipc-v2", &secret)?;
    }
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let _ = store;
        std::fs::create_dir_all(directory)?;
        std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700))?;
        let staged = directory.join(format!(".browser-key-{}", uuid::Uuid::new_v4()));
        let mut file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&staged)?;
        file.write_all(secret.expose())?;
        file.sync_all()?;
        std::fs::rename(staged, directory.join("browser-ipc-v2.key"))?;
    }
    Ok(())
}

pub fn load_browser_ipc_secret(
    directory: &std::path::Path,
    store: &dyn SecretStore,
) -> CoreResult<SecretBytes> {
    #[cfg(windows)]
    {
        let _ = directory;
        return store
            .get("browser-ipc-v2")?
            .ok_or(CoreError::AuthenticationFailed);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let _ = store;
        let path = directory.join("browser-ipc-v2.key");
        let metadata = std::fs::symlink_metadata(&path)?;
        if !metadata.is_file()
            || metadata.mode() & 0o077 != 0
            || metadata.nlink() != 1
            || metadata.uid() != std::fs::metadata(directory)?.uid()
        {
            return Err(CoreError::AuthenticationFailed);
        }
        let bytes = crate::execution::files::PinnedPath::open(&path.canonicalize()?)?.read(32)?;
        if bytes.len() != 32 {
            return Err(CoreError::AuthenticationFailed);
        }
        Ok(SecretBytes::new(bytes))
    }
}

#[cfg(test)]
pub mod testing {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use super::*;

    #[derive(Default)]
    pub struct MemorySecretStore {
        values: Mutex<HashMap<String, Vec<u8>>>,
    }

    impl SecretStore for MemorySecretStore {
        fn get(&self, account: &str) -> CoreResult<Option<SecretBytes>> {
            Ok(self
                .values
                .lock()
                .map_err(|_| CoreError::SecretStore("secret-store lock poisoned".into()))?
                .get(account)
                .cloned()
                .map(SecretBytes::new))
        }

        fn set(&self, account: &str, secret: &SecretBytes) -> CoreResult<()> {
            self.values
                .lock()
                .map_err(|_| CoreError::SecretStore("secret-store lock poisoned".into()))?
                .insert(account.into(), secret.expose().to_vec());
            Ok(())
        }

        fn delete(&self, account: &str) -> CoreResult<()> {
            self.values
                .lock()
                .map_err(|_| CoreError::SecretStore("secret-store lock poisoned".into()))?
                .remove(account);
            Ok(())
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn ipc_secret_is_stable_and_existing_malformed_values_fail_closed() {
            let store = Arc::new(MemorySecretStore::default());
            let first = load_or_create_ipc_secret(store.clone()).unwrap();
            assert_eq!(first.expose().len(), 32);
            let second = load_or_create_ipc_secret(store.clone()).unwrap();
            assert_eq!(first.expose(), second.expose());

            let malformed_store = Arc::new(MemorySecretStore::default());
            malformed_store
                .set(IPC_SECRET_ACCOUNT, &SecretBytes::new(vec![0x57; 31]))
                .unwrap();
            let before = malformed_store.get(IPC_SECRET_ACCOUNT).unwrap().unwrap();
            assert!(load_or_create_ipc_secret(malformed_store.clone()).is_err());
            let after = malformed_store.get(IPC_SECRET_ACCOUNT).unwrap().unwrap();
            assert_eq!(before.expose(), after.expose());
        }

        #[test]
        fn secret_bytes_debug_never_reveals_material() {
            let secret = SecretBytes::new(b"not-for-logs".to_vec());
            let formatted = format!("{secret:?}");
            assert!(formatted.contains("REDACTED"));
            assert!(!formatted.contains("not-for-logs"));
        }
    }
}
