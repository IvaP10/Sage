use std::{
    fs::{File, OpenOptions, symlink_metadata},
    io::{self, Read, Seek, SeekFrom, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

use cap_fs_ext::DirExt;
use cap_std::{
    ambient_authority,
    fs::{Dir, DirBuilder, DirBuilderExt, PermissionsExt as _},
};
use sage_companion::{
    CompanionInbox, ContentKind, InboxPolicy, ReceivedItem, SharedInbox, TransferControl,
};
use sage_peer::{PairingOutcome, PeerId, PublicPeerIdentity, StoredPeerTrust};
use sha2::{Digest, Sha256};
use tempfile::{NamedTempFile, TempDir};
use zeroize::Zeroizing;

use crate::{
    Error, Result,
    wire::{KnownPeer, digest, hex},
};

const TRUST_RECORD_VERSION: &[u8; 6] = b"SGCT01";
const EXPORT_PREFIX: &str = "export-";
const IDENTITY_SEED: &str = "identity-seed";
const TRUST_RECORD_BYTES: usize = TRUST_RECORD_VERSION.len() + 3 * 32;
const MAX_KNOWN_PEERS: usize = 128;

pub(crate) struct Storage {
    trust: PathBuf,
    exports: PathBuf,
}

impl Storage {
    pub(crate) fn identity(path: &Path) -> Result<sage_peer::DeviceIdentity> {
        require_private_root(path)?;
        let target = path.join(IDENTITY_SEED);
        let file = match open_private(&target) {
            Ok(existing) => existing,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let mut prepared = NamedTempFile::new_in(path)?;
                let mut seed = Zeroizing::new([0_u8; 32]);
                getrandom::fill(seed.as_mut())
                    .map_err(|_| sage_peer::PeerError::RandomnessUnavailable)?;
                prepared.write_all(&*seed)?;
                prepared.as_file().sync_all()?;
                match prepared.persist_noclobber(&target) {
                    Ok(_) => File::open(path)?.sync_all()?,
                    Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(error.error.into()),
                }
                open_private(&target)?
            }
            Err(error) => return Err(error.into()),
        };
        let mut seed = Zeroizing::new([0_u8; 32]);
        read_private_record(file, seed.as_mut())?;
        Ok(sage_peer::DeviceIdentity::from_seed(*seed))
    }

    pub(crate) fn open(path: &Path, local: PeerId) -> Result<(Self, SharedInbox)> {
        require_private_root(path)?;
        let root = Dir::open_ambient_dir(path, ambient_authority())?;
        let inbox = SharedInbox::new(CompanionInbox::open(
            private_subdir(&root, "inbox")?,
            local,
            InboxPolicy::default(),
        )?);
        private_subdir(&root, "trust")?;
        let export_dir = private_subdir(&root, "exports")?;
        // Only this app creates entries here. The inbox lock above makes
        // startup cleanup mutually exclusive with another client owner.
        for entry in export_dir.entries()? {
            let entry = entry?;
            let name = entry.file_name();
            if !name
                .to_str()
                .is_some_and(|name| name.starts_with(EXPORT_PREFIX))
                || !entry.file_type()?.is_dir()
            {
                return Err(Error::Storage);
            }
            export_dir.remove_dir_all(name)?;
        }
        Ok((
            Self {
                trust: path.join("trust"),
                exports: path.join("exports"),
            },
            inbox,
        ))
    }

    /// Each replacement requires a fresh native fingerprint and code
    /// confirmation. Persist and read back the trust before opening a session.
    /// This record does not enable a reconnect or authorize a transfer.
    pub(crate) fn persist_trust(&self, outcome: &PairingOutcome) -> Result<()> {
        let mut record = Zeroizing::new(Vec::with_capacity(TRUST_RECORD_BYTES));
        record.extend_from_slice(TRUST_RECORD_VERSION);
        record.extend_from_slice(outcome.local_peer_id.as_bytes());
        record.extend_from_slice(outcome.trusted_peer.verifying_key_bytes());
        record.extend_from_slice(outcome.trust_material.copy_for_key_store().as_ref());
        let name = hex(outcome.trusted_peer.peer_id().as_bytes());
        let mut prepared = NamedTempFile::new_in(&self.trust)?;
        prepared.write_all(&record)?;
        prepared.as_file().sync_all()?;
        prepared
            .persist(self.trust.join(&name))
            .map_err(|error| error.error)?;
        File::open(&self.trust)?.sync_all()?;
        let mut bytes = Zeroizing::new(vec![0; record.len()]);
        read_private_record(open_private(&self.trust.join(name))?, &mut bytes)?;
        if *bytes != *record {
            return Err(Error::Storage);
        }
        Ok(())
    }

    pub(crate) fn export_root(&self) -> PathBuf {
        self.exports.clone()
    }

    pub(crate) fn load_trust(&self, local: PeerId, peer: PeerId) -> Result<StoredPeerTrust> {
        let file = open_private(&self.trust.join(hex(peer.as_bytes())))?;
        let mut bytes = Zeroizing::new([0; TRUST_RECORD_BYTES]);
        read_private_record(file, bytes.as_mut())?;
        let start = TRUST_RECORD_VERSION.len();
        if local == peer
            || !bytes.starts_with(TRUST_RECORD_VERSION)
            || &bytes[start..start + 32] != local.as_bytes()
        {
            return Err(Error::Storage);
        }
        let key = bytes[start + 32..start + 64]
            .try_into()
            .map_err(|_| Error::Storage)?;
        let identity = PublicPeerIdentity::from_verifying_key_bytes(key)?;
        if identity.peer_id() != peer {
            return Err(Error::Storage);
        }
        let mut root = Zeroizing::new([0; 32]);
        root.copy_from_slice(&bytes[start + 64..]);
        Ok(StoredPeerTrust::from_protected_storage(identity, root))
    }

    pub(crate) fn known_peers(&self, local: PeerId) -> Result<Vec<KnownPeer>> {
        let mut peers = Vec::new();
        for entry in std::fs::read_dir(&self.trust)? {
            let file_name = entry?.file_name();
            let Some(name) = file_name.to_str() else {
                continue;
            };
            // Temporary files left by an interrupted write have no peer ID.
            let Ok(bytes) = digest(name) else {
                continue;
            };
            let id = PeerId::from_bytes(bytes);
            self.load_trust(local, id)?;
            if peers.len() == MAX_KNOWN_PEERS {
                return Err(Error::Storage);
            }
            peers.push(KnownPeer {
                fingerprint: name.to_owned(),
                service_name: sage_companion::companion_service_name(id),
            });
        }
        peers.sort_unstable_by(|a, b| a.fingerprint.cmp(&b.fingerprint));
        Ok(peers)
    }
}

fn require_private_root(path: &Path) -> Result<()> {
    let metadata = symlink_metadata(path)?;
    if !path.is_absolute() || !metadata.is_dir() || metadata.permissions().mode() & 0o077 != 0 {
        return Err(Error::Storage);
    }
    Ok(())
}

fn open_private(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(crate::NOFOLLOW_NONBLOCK)
        .open(path)
}

fn read_private_record(mut file: File, bytes: &mut [u8]) -> Result<()> {
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.permissions().mode() & 0o077 != 0
        || metadata.len() != bytes.len() as u64
    {
        return Err(Error::Storage);
    }
    file.read_exact(bytes)?;
    Ok(())
}

fn private_subdir(parent: &Dir, name: &str) -> Result<Dir> {
    let mut options = DirBuilder::new();
    options.mode(0o700);
    match parent.create_dir_with(name, &options) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    let dir = parent.open_dir_nofollow(name)?;
    if dir.dir_metadata()?.permissions().mode() & 0o077 != 0 {
        return Err(Error::Storage);
    }
    Ok(dir)
}

pub(crate) struct Export {
    _private: TempDir,
    pub(crate) path: String,
}

impl Export {
    pub(crate) fn stage(
        root: &Path,
        received: ReceivedItem,
        cancelled: &TransferControl,
    ) -> Result<Self> {
        let offer = received.offer();
        if offer.kind() != ContentKind::File {
            return Err(Error::InvalidReview);
        }
        let size = offer.size_bytes();
        let digest = *offer.content_digest();
        // The shared protocol has already rejected separators, dots and
        // control characters in file labels. Check the path boundary again.
        let name = Path::new(offer.display_name());
        if name.file_name() != Some(name.as_os_str()) {
            return Err(Error::InvalidReview);
        }
        let stage = tempfile::Builder::new()
            .prefix(EXPORT_PREFIX)
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in(root)?;
        let path = stage.path().join(name);
        let mut output = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        let mut source = received.into_file();
        copy_checked(&mut source, &mut output, size, digest, cancelled)?;
        output.sync_all()?;
        output.seek(SeekFrom::Start(0))?;
        copy_checked(&mut output, &mut io::sink(), size, digest, cancelled)?;
        Ok(Self {
            _private: stage,
            path: path.to_str().ok_or(Error::Storage)?.to_owned(),
        })
    }
}

fn copy_checked(
    source: &mut File,
    output: &mut impl Write,
    size: u64,
    digest: [u8; 32],
    cancelled: &TransferControl,
) -> Result<()> {
    let mut hash = Sha256::new();
    let mut buffer = Zeroizing::new(vec![0; sage_companion::MAX_CHUNK_BYTES]);
    let mut copied = 0_u64;
    loop {
        if cancelled.stop_requested() {
            return Err(Error::Stopped);
        }
        let read = source.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        copied += read as u64;
        if copied > size {
            return Err(Error::Content);
        }
        hash.update(&buffer[..read]);
        output.write_all(&buffer[..read])?;
    }
    let observed: [u8; 32] = hash.finalize().into();
    if copied != size || observed != digest {
        return Err(Error::Content);
    }
    Ok(())
}
