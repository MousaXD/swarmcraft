//! Core identity, durable paths, signatures, and world genesis helpers.

use directories::BaseDirs;
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use getrandom::{rand_core::UnwrapErr, SysRng};
use rand_core::{OsRng, RngCore};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
};
use swarm_protocol::{
    peer_id_from_public_key, AuthorityLeaseGrantV1, AuthorityTransferV1, Hash32, InviteV1, MembershipRecordV1,
    PeerHelloV1, PeerId, SnapshotManifestV1, WorldGenesisV1, WorldId, PROTOCOL_VERSION,
};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum CoreError {
    #[error("could not determine the operating system data directory")]
    DataDirectoryUnavailable,
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid private identity key length: expected 32 bytes, got {0}")]
    InvalidIdentityKey(usize),
    #[error("peer identity mismatch")]
    PeerIdentityMismatch,
    #[error("signature verification failed")]
    SignatureInvalid,
    #[error(transparent)]
    Protocol(#[from] swarm_protocol::ProtocolError),
}

fn io_error(path: impl Into<PathBuf>, source: std::io::Error) -> CoreError {
    StorageErrorMarker::map(path, source)
}

struct StorageErrorMarker;

impl StorageErrorMarker {
    fn map(path: impl Into<PathBuf>, source: std::io::Error) -> CoreError {
        CoreError::Io { path: path.into(), source }
    }
}

#[derive(Debug, Clone)]
pub struct DataPaths {
    pub root: PathBuf,
}

impl DataPaths {
    pub fn discover() -> Result<Self, CoreError> {
        // The packaged Desktop launches CLI sidecars with this same override.
        // Canonical GUI commands use DataPaths directly, so both paths must
        // resolve to one identity and world store (including isolated CI data).
        Self::discover_with_override(std::env::var_os("SWARMCRAFT_DATA_DIR"))
    }

    fn discover_with_override(override_root: Option<std::ffi::OsString>) -> Result<Self, CoreError> {
        if let Some(root) = override_root {
            if root.is_empty() {
                return Err(CoreError::DataDirectoryUnavailable);
            }
            return Ok(Self::from_root(PathBuf::from(root)));
        }
        let base = BaseDirs::new().ok_or(CoreError::DataDirectoryUnavailable)?;
        Ok(Self { root: base.data_local_dir().join("swarmcraft") })
    }

    pub fn from_root(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn identity_dir(&self) -> PathBuf {
        self.root.join("identity")
    }

    pub fn identity_key(&self) -> PathBuf {
        self.identity_dir().join("peer.key")
    }

    pub fn transport_key(&self) -> PathBuf {
        self.identity_dir().join("transport.key")
    }

    pub fn worlds_dir(&self) -> PathBuf {
        self.root.join("worlds")
    }

    pub fn ensure(&self) -> Result<(), CoreError> {
        for path in [self.identity_dir(), self.worlds_dir()] {
            create_private_dir_all(&path).map_err(|e| io_error(path, e))?;
        }
        Ok(())
    }
}

/// Create new machine-local directories privately, regardless of the user's
/// umask. Never silently change permissions on existing directories.
pub fn create_private_dir_all(path: &Path) -> std::io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}

pub struct PeerIdentity {
    signing_key: SigningKey,
}

impl std::fmt::Debug for PeerIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PeerIdentity").field("peer_id", &self.peer_id()).finish_non_exhaustive()
    }
}

impl PeerIdentity {
    pub fn generate() -> Self {
        Self { signing_key: SigningKey::generate(&mut UnwrapErr(SysRng)) }
    }

    pub fn from_secret_bytes(secret: [u8; 32]) -> Self {
        Self { signing_key: SigningKey::from_bytes(&secret) }
    }

    /// Inspect an existing identity without creating or repairing local keys.
    pub fn load_existing(paths: &DataPaths) -> Result<Self, CoreError> {
        let key_path = paths.identity_key();
        let bytes = fs::read(&key_path).map_err(|e| io_error(&key_path, e))?;
        let secret: [u8; 32] = bytes.as_slice().try_into().map_err(|_| CoreError::InvalidIdentityKey(bytes.len()))?;
        Ok(Self::from_secret_bytes(secret))
    }

    pub fn load_or_create(paths: &DataPaths) -> Result<Self, CoreError> {
        paths.ensure()?;
        let key_path = paths.identity_key();
        if key_path.exists() {
            return Self::load_existing(paths);
        }

        let identity = Self::generate();
        atomic_write_private(&key_path, &identity.signing_key.to_bytes())?;
        Ok(identity)
    }

    pub fn public_key(&self) -> [u8; 32] {
        self.signing_key.verifying_key().to_bytes()
    }

    pub fn peer_id(&self) -> PeerId {
        peer_id_from_public_key(&self.public_key())
    }

    pub fn sign(&self, bytes: &[u8]) -> Vec<u8> {
        self.signing_key.sign(bytes).to_bytes().to_vec()
    }

    /// Clone the in-process application signing key for connection-bound
    /// network authentication. Networking never persists or serializes it.
    pub fn network_signing_key(&self) -> SigningKey {
        self.signing_key.clone()
    }

    pub fn sign_snapshot(&self, manifest: &mut SnapshotManifestV1) -> Result<(), CoreError> {
        manifest.authority_public_key = self.public_key();
        manifest.authority_peer_id = self.peer_id();
        manifest.validate_semantics()?;
        manifest.signature.clear();
        manifest.signature = self.sign(&manifest.signing_bytes()?);
        Ok(())
    }

    pub fn sign_membership(&self, record: &mut MembershipRecordV1) -> Result<(), CoreError> {
        record.authority_public_key = self.public_key();
        record.authority_peer_id = self.peer_id();
        record.validate_semantics()?;
        record.signature.clear();
        record.signature = self.sign(&record.signing_bytes()?);
        Ok(())
    }

    pub fn sign_invite(&self, invite: &mut InviteV1) -> Result<(), CoreError> {
        invite.inviter_public_key = self.public_key();
        invite.inviter_peer_id = self.peer_id();
        invite.validate_semantics()?;
        invite.signature.clear();
        invite.signature = self.sign(&invite.signing_bytes()?);
        Ok(())
    }

    pub fn sign_transfer(&self, transfer: &mut AuthorityTransferV1) -> Result<(), CoreError> {
        transfer.signer_public_key = self.public_key();
        transfer.signer_peer_id = self.peer_id();
        transfer.validate_semantics()?;
        transfer.signature.clear();
        transfer.signature = self.sign(&transfer.signing_bytes()?);
        Ok(())
    }

    pub fn sign_lease(&self, lease: &mut AuthorityLeaseGrantV1) -> Result<(), CoreError> {
        lease.authority_public_key = self.public_key();
        lease.authority_peer_id = self.peer_id();
        lease.validate_semantics()?;
        lease.signature.clear();
        lease.signature = self.sign(&lease.signing_bytes()?);
        Ok(())
    }

    pub fn signed_peer_hello(&self, capabilities: Vec<String>) -> Result<PeerHelloV1, CoreError> {
        let mut hello = PeerHelloV1 {
            peer_id: self.peer_id(),
            public_key: self.public_key(),
            protocol_versions: vec![PROTOCOL_VERSION],
            capabilities,
            nonce: random_nonce(),
            signature: Vec::new(),
        };
        hello.signature = self.sign(&hello.signing_bytes()?);
        Ok(hello)
    }
}

pub fn random_nonce() -> [u8; 32] {
    let mut nonce = [0u8; 32];
    OsRng.fill_bytes(&mut nonce);
    nonce
}

pub fn verify_signature(
    expected_peer: PeerId,
    public_key: [u8; 32],
    message: &[u8],
    signature: &[u8],
) -> Result<(), CoreError> {
    if peer_id_from_public_key(&public_key) != expected_peer {
        return Err(CoreError::PeerIdentityMismatch);
    }
    let verifying_key = VerifyingKey::from_bytes(&public_key).map_err(|_| CoreError::SignatureInvalid)?;
    let signature = Signature::from_slice(signature).map_err(|_| CoreError::SignatureInvalid)?;
    verifying_key.verify(message, &signature).map_err(|_| CoreError::SignatureInvalid)
}

pub fn verify_snapshot_signature(manifest: &SnapshotManifestV1) -> Result<(), CoreError> {
    manifest.validate_semantics()?;
    verify_signature(
        manifest.authority_peer_id,
        manifest.authority_public_key,
        &manifest.signing_bytes()?,
        &manifest.signature,
    )
}

pub fn verify_membership_signature(record: &MembershipRecordV1) -> Result<(), CoreError> {
    record.validate_semantics()?;
    verify_signature(record.authority_peer_id, record.authority_public_key, &record.signing_bytes()?, &record.signature)
}

pub fn verify_invite_signature(invite: &InviteV1) -> Result<(), CoreError> {
    invite.validate_semantics()?;
    verify_signature(invite.inviter_peer_id, invite.inviter_public_key, &invite.signing_bytes()?, &invite.signature)
}

pub fn verify_transfer_signature(transfer: &AuthorityTransferV1) -> Result<(), CoreError> {
    transfer.validate_semantics()?;
    verify_signature(
        transfer.signer_peer_id,
        transfer.signer_public_key,
        &transfer.signing_bytes()?,
        &transfer.signature,
    )
}

pub fn verify_lease_signature(lease: &AuthorityLeaseGrantV1) -> Result<(), CoreError> {
    lease.validate_semantics()?;
    verify_signature(lease.authority_peer_id, lease.authority_public_key, &lease.signing_bytes()?, &lease.signature)
}

pub fn create_world_genesis(
    identity: &PeerIdentity,
    minecraft_version: String,
    fabric_loader_version: String,
    compatibility_material: &[u8],
) -> Result<(WorldId, WorldGenesisV1), CoreError> {
    let compatibility_fingerprint = Hash32(*blake3::hash(compatibility_material).as_bytes());
    let genesis = WorldGenesisV1 {
        protocol_version: PROTOCOL_VERSION,
        minecraft_version,
        fabric_loader_version,
        compatibility_fingerprint,
        creation_nonce: random_nonce(),
        creator_public_key: identity.public_key(),
        initial_membership: vec![identity.peer_id()],
    };
    genesis.validate_semantics()?;
    let world_id = genesis.world_id()?;
    Ok((world_id, genesis))
}

fn atomic_write_private(path: &Path, bytes: &[u8]) -> Result<(), CoreError> {
    let parent = path.parent().ok_or(CoreError::DataDirectoryUnavailable)?;
    fs::create_dir_all(parent).map_err(|e| io_error(parent, e))?;
    let tmp = path.with_extension("tmp");

    #[cfg(unix)]
    let mut file = {
        use std::os::unix::fs::OpenOptionsExt;
        OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| io_error(&tmp, e))?
    };

    #[cfg(not(unix))]
    let mut file =
        OpenOptions::new().create(true).write(true).truncate(true).open(&tmp).map_err(|e| io_error(&tmp, e))?;

    file.write_all(bytes).map_err(|e| io_error(&tmp, e))?;
    file.sync_all().map_err(|e| io_error(&tmp, e))?;
    drop(file);
    fs::rename(&tmp, path).map_err(|e| io_error(path, e))?;
    sync_parent(parent)?;
    Ok(())
}

fn sync_parent(_parent: &Path) -> Result<(), CoreError> {
    #[cfg(unix)]
    {
        let file = fs::File::open(_parent).map_err(|e| io_error(_parent, e))?;
        file.sync_all().map_err(|e| io_error(_parent, e))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_paths_discovery_uses_the_same_override_as_cli_sidecars() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("desktop-isolated-worlds");
        let paths = DataPaths::discover_with_override(Some(root.as_os_str().to_os_string())).unwrap();
        assert_eq!(paths.root, root);
        paths.ensure().unwrap();
        assert!(paths.worlds_dir().is_dir());
        assert!(paths.identity_dir().is_dir());
        // An explicitly empty override must never silently write elsewhere.
        assert!(DataPaths::discover_with_override(Some(std::ffi::OsString::new())).is_err());
    }

    #[test]
    fn identity_persists() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = DataPaths::from_root(tmp.path());
        let first = PeerIdentity::load_or_create(&paths).unwrap();
        let second = PeerIdentity::load_or_create(&paths).unwrap();
        assert_eq!(first.peer_id(), second.peer_id());
        assert_eq!(fs::metadata(paths.identity_key()).unwrap().len(), 32);
    }

    #[test]
    fn persisted_seed_and_signature_match_rfc8032_test_vector() {
        // RFC 8032 section 7.1, TEST 1: public test seed, empty message.
        // Pin the existing 32-byte on-disk identity and 64-byte signature
        // behavior across the dependency major version change.
        let seed = [
            0x9d, 0x61, 0xb1, 0x9d, 0xef, 0xfd, 0x5a, 0x60, 0xba, 0x84, 0x4a, 0xf4, 0x92, 0xec, 0x2c, 0xc4, 0x44, 0x49,
            0xc5, 0x69, 0x7b, 0x32, 0x69, 0x19, 0x70, 0x3b, 0xac, 0x03, 0x1c, 0xae, 0x7f, 0x60,
        ];
        let expected_public = [
            0xd7, 0x5a, 0x98, 0x01, 0x82, 0xb1, 0x0a, 0xb7, 0xd5, 0x4b, 0xfe, 0xd3, 0xc9, 0x64, 0x07, 0x3a, 0x0e, 0xe1,
            0x72, 0xf3, 0xda, 0xa6, 0x23, 0x25, 0xaf, 0x02, 0x1a, 0x68, 0xf7, 0x07, 0x51, 0x1a,
        ];
        let expected_signature = [
            0xe5, 0x56, 0x43, 0x00, 0xc3, 0x60, 0xac, 0x72, 0x90, 0x86, 0xe2, 0xcc, 0x80, 0x6e, 0x82, 0x8a, 0x84, 0x87,
            0x7f, 0x1e, 0xb8, 0xe5, 0xd9, 0x74, 0xd8, 0x73, 0xe0, 0x65, 0x22, 0x49, 0x01, 0x55, 0x5f, 0xb8, 0x82, 0x15,
            0x90, 0xa3, 0x3b, 0xac, 0xc6, 0x1e, 0x39, 0x70, 0x1c, 0xf9, 0xb4, 0x6b, 0xd2, 0x5b, 0xf5, 0xf0, 0x59, 0x5b,
            0xbe, 0x24, 0x65, 0x51, 0x41, 0x43, 0x8e, 0x7a, 0x10, 0x0b,
        ];
        let tmp = tempfile::tempdir().unwrap();
        let paths = DataPaths::from_root(tmp.path());
        paths.ensure().unwrap();
        atomic_write_private(&paths.identity_key(), &seed).unwrap();
        let identity = PeerIdentity::load_existing(&paths).unwrap();
        assert_eq!(identity.public_key(), expected_public);
        assert_eq!(identity.peer_id(), peer_id_from_public_key(&expected_public));
        assert_eq!(identity.sign(b""), expected_signature);
        assert!(verify_signature(identity.peer_id(), expected_public, b"", &expected_signature).is_ok());
        assert!(verify_signature(identity.peer_id(), expected_public, b"changed", &expected_signature).is_err());
        let mut modified = expected_signature;
        modified[0] ^= 1;
        assert!(verify_signature(identity.peer_id(), expected_public, b"", &modified).is_err());
        assert_eq!(fs::read(paths.identity_key()).unwrap(), seed);
    }

    #[test]
    fn signatures_reject_wrong_peer() {
        let a = PeerIdentity::generate();
        let b = PeerIdentity::generate();
        let msg = b"hello";
        let sig = a.sign(msg);
        assert!(verify_signature(a.peer_id(), a.public_key(), msg, &sig).is_ok());
        assert!(verify_signature(b.peer_id(), a.public_key(), msg, &sig).is_err());
    }

    #[test]
    fn signed_peer_hello_verifies() {
        let identity = PeerIdentity::generate();
        let hello = identity.signed_peer_hello(vec!["snapshot-replication-v1".into()]).unwrap();
        verify_signature(hello.peer_id, hello.public_key, &hello.signing_bytes().unwrap(), &hello.signature).unwrap();
    }
}
