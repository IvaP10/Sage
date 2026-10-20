use std::sync::Arc;

use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::error::{CoreError, CoreResult};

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
    /// Backends with persistent files override this to publish atomically.
    fn get_or_create(&self, account: &str, length: usize) -> CoreResult<SecretBytes> {
        if !(1..=16 * 1024).contains(&length) {
            return Err(CoreError::SecretStore(
                "Local credential length is invalid".into(),
            ));
        }
        if let Some(value) = self.get(account)? {
            if value.expose().len() != length {
                return Err(CoreError::SecretStore(
                    "Local credential has an invalid length".into(),
                ));
            }
            return Ok(value);
        }
        let value = random_secret(length)?;
        self.set(account, &value)?;
        Ok(value)
    }
}

pub(crate) fn random_secret(length: usize) -> CoreResult<SecretBytes> {
    if !(1..=16 * 1024).contains(&length) {
        return Err(CoreError::SecretStore(
            "Local credential length is invalid".into(),
        ));
    }
    let mut bytes = Zeroizing::new(vec![0; length]);
    getrandom::fill(bytes.as_mut_slice())
        .map_err(|_| CoreError::SecretStore("Secure randomness unavailable".into()))?;
    Ok(SecretBytes::new(std::mem::take(&mut *bytes)))
}

pub fn load_or_create_ipc_secret(store: Arc<dyn SecretStore>) -> CoreResult<SecretBytes> {
    store.get_or_create(IPC_SECRET_ACCOUNT, 32)
}

/// Browser hosts receive only their role key, never the native UI credential.
pub fn install_browser_ipc_secret(
    directory: &std::path::Path,
    root: &SecretBytes,
) -> CoreResult<()> {
    let secret = crate::ipc::derive_browser_secret(root);
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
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

pub fn load_browser_ipc_secret(directory: &std::path::Path) -> CoreResult<SecretBytes> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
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
