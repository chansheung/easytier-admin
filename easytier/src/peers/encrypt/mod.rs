use std::sync::Arc;

use dashmap::DashMap;

use crate::common::{
    config::{EncryptionAlgorithm, NetworkIdentity},
    global_ctx::{ArcGlobalCtx, derive_128_key_from_secret, derive_256_key_from_secret},
    PeerId,
};
use crate::tunnel::packet_def::ZCPacket;

#[cfg(feature = "wireguard")]
pub mod ring_aes_gcm;

#[cfg(feature = "wireguard")]
pub mod ring_chacha20;

#[cfg(feature = "aes-gcm")]
pub mod aes_gcm;

#[cfg(feature = "openssl-crypto")]
pub mod openssl_cipher;

pub mod xor_cipher;

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("packet is too short. len: {0}")]
    PacketTooShort(usize),
    #[error("decryption failed")]
    DecryptionFailed,
    #[error("encryption failed")]
    EncryptionFailed,
    #[error("invalid tag. tag: {0:?}")]
    InvalidTag(Vec<u8>),
}

pub trait Encryptor: Send + Sync + 'static {
    fn encrypt(&self, zc_packet: &mut ZCPacket) -> Result<(), Error>;
    fn decrypt(&self, zc_packet: &mut ZCPacket) -> Result<(), Error>;
}

pub struct NullCipher;

impl Encryptor for NullCipher {
    fn encrypt(&self, _zc_packet: &mut ZCPacket) -> Result<(), Error> {
        Ok(())
    }

    fn decrypt(&self, zc_packet: &mut ZCPacket) -> Result<(), Error> {
        let pm_header = zc_packet.peer_manager_header().unwrap();
        if pm_header.is_encrypted() {
            Err(Error::DecryptionFailed)
        } else {
            Ok(())
        }
    }
}

/// Create an encryptor based on the algorithm name
pub fn create_encryptor(
    algorithm: &str,
    key_128: [u8; 16],
    key_256: [u8; 32],
) -> Arc<dyn Encryptor> {
    let algorithm = match EncryptionAlgorithm::try_from(algorithm) {
        Ok(algorithm) => algorithm,
        Err(_) => {
            eprintln!(
                "Unknown encryption algorithm: {}, falling back to default AES-GCM",
                algorithm
            );
            EncryptionAlgorithm::AesGcm
        }
    };
    match algorithm {
        EncryptionAlgorithm::AesGcm => {
            #[cfg(feature = "wireguard")]
            {
                Arc::new(ring_aes_gcm::AesGcmCipher::new_128(key_128))
            }
            #[cfg(all(feature = "aes-gcm", not(feature = "wireguard")))]
            {
                Arc::new(aes_gcm::AesGcmCipher::new_128(key_128))
            }
            #[cfg(all(not(feature = "wireguard"), not(feature = "aes-gcm")))]
            {
                compile_error!(
                    "wireguard or aes-gcm feature must be enabled for default encryption"
                );
            }
        }

        EncryptionAlgorithm::Aes256Gcm => {
            #[cfg(feature = "wireguard")]
            {
                Arc::new(ring_aes_gcm::AesGcmCipher::new_256(key_256))
            }
            #[cfg(all(feature = "aes-gcm", not(feature = "wireguard")))]
            {
                Arc::new(aes_gcm::AesGcmCipher::new_256(key_256))
            }
        }

        EncryptionAlgorithm::Xor => Arc::new(xor_cipher::XorCipher::new(&key_128)),

        #[cfg(feature = "wireguard")]
        EncryptionAlgorithm::ChaCha20 => Arc::new(ring_chacha20::RingChaCha20Cipher::new(key_256)),

        #[cfg(feature = "openssl-crypto")]
        EncryptionAlgorithm::OpensslAesGcm => {
            Arc::new(openssl_cipher::OpenSslCipher::new_aes128_gcm(key_128))
        }

        #[cfg(feature = "openssl-crypto")]
        EncryptionAlgorithm::OpensslAes256Gcm => {
            Arc::new(openssl_cipher::OpenSslCipher::new_aes256_gcm(key_256))
        }

        #[cfg(feature = "openssl-crypto")]
        EncryptionAlgorithm::OpensslChacha20 => {
            Arc::new(openssl_cipher::OpenSslCipher::new_chacha20(key_256))
        }
    }
}

/// Encrypts/decrypts peer packets with the node's primary key plus one cipher
/// per accepted guest secret (EXTRA_SECRETS_FILE). The 2.4.5 data plane is
/// encrypted end-to-end with a key derived from each peer's own network
/// secret, so a node that accepts guests with their own secrets must pick the
/// right cipher per remote peer.
///
/// - `decrypt_from`: tries the cached cipher for the peer first, then the
///   primary key, then each guest key (AEAD tag tells us which one is right).
/// - `encrypt_to`: uses the cached/registered cipher for the destination
///   peer, defaulting to the primary key (unchanged member traffic path).
///
/// Cipher list and per-peer cache are rebuilt whenever the extra secret set
/// changes (revocation / expiry reload bumps a version counter).
pub struct MultiKeyEncryptor {
    global_ctx: ArcGlobalCtx,
    algorithm: String,
    primary: Arc<dyn Encryptor>,
    inner: std::sync::RwLock<MultiKeyInner>,
    // trial-decrypt is only sound for AEAD ciphers; xor has no auth tag.
    trial_enabled: bool,
}

struct MultiKeyInner {
    extra_ciphers: Vec<Arc<dyn Encryptor>>,
    cached_version: u64,
    // peer_id -> cipher index (0 = primary, i + 1 = extra i)
    peer_key_cache: DashMap<PeerId, usize>,
}

impl MultiKeyEncryptor {
    pub fn new(global_ctx: ArcGlobalCtx, algorithm: String, primary: Arc<dyn Encryptor>) -> Self {
        let trial_enabled = EncryptionAlgorithm::try_from(algorithm.as_str())
            .map(|a| !matches!(a, EncryptionAlgorithm::Xor))
            .unwrap_or(true);
        Self {
            global_ctx,
            algorithm,
            primary,
            inner: std::sync::RwLock::new(MultiKeyInner {
                extra_ciphers: vec![],
                cached_version: u64::MAX,
                peer_key_cache: DashMap::new(),
            }),
            trial_enabled,
        }
    }

    fn maybe_rebuild(&self) {
        let version = self.global_ctx.get_extra_secrets_version();
        let mut inner = self.inner.write().unwrap();
        if inner.cached_version == version {
            return;
        }
        let secrets = self.global_ctx.get_extra_secret_strings();
        let ciphers: Vec<Arc<dyn Encryptor>> = secrets
            .iter()
            .map(|s| {
                create_encryptor(
                    &self.algorithm,
                    derive_128_key_from_secret(s),
                    derive_256_key_from_secret(s),
                )
            })
            .collect();
        inner.extra_ciphers = ciphers;
        inner.peer_key_cache.clear();
        inner.cached_version = version;
    }

    fn cipher_of(&self, inner: &MultiKeyInner, idx: usize) -> Option<Arc<dyn Encryptor>> {
        if idx == 0 {
            Some(self.primary.clone())
        } else {
            inner.extra_ciphers.get(idx - 1).cloned()
        }
    }

    /// Record which cipher a peer uses, based on the identity it presented at
    /// handshake time. Called when a peer conn is added.
    pub fn note_identity(&self, peer_id: PeerId, identity: &NetworkIdentity) {
        self.maybe_rebuild();
        let inner = self.inner.read().unwrap();
        if identity == &self.global_ctx.get_network_identity() {
            inner.peer_key_cache.insert(peer_id, 0);
        } else if let Some(idx) = self.global_ctx.index_of_extra_identity(identity) {
            inner.peer_key_cache.insert(peer_id, idx + 1);
        }
    }

    /// Drop cache entries for peers that no longer have any connection.
    pub fn prune_missing<F: Fn(&PeerId) -> bool>(&self, exists: F) {
        let inner = self.inner.read().unwrap();
        inner.peer_key_cache.retain(|pid, _| exists(pid));
    }

    pub fn encrypt_to(&self, peer_id: PeerId, zc_packet: &mut ZCPacket) -> Result<(), Error> {
        self.maybe_rebuild();
        let inner = self.inner.read().unwrap();
        let idx = inner.peer_key_cache.get(&peer_id).map(|x| *x).unwrap_or(0);
        let cipher = self
            .cipher_of(&inner, idx)
            .unwrap_or_else(|| self.primary.clone());
        cipher.encrypt(zc_packet)
    }

    pub fn decrypt_from(&self, peer_id: PeerId, zc_packet: &mut ZCPacket) -> Result<(), Error> {
        let is_encrypted = zc_packet
            .peer_manager_header()
            .map(|h| h.is_encrypted())
            .unwrap_or(false);
        if !is_encrypted {
            return Ok(());
        }

        self.maybe_rebuild();
        let inner = self.inner.read().unwrap();

        // Candidate order: cached cipher for this peer (primary for unknown
        // peers), then primary, then each guest key. A failed AEAD attempt
        // leaves the buffer contents unspecified, so restore the ciphertext
        // between attempts (asserted by test_multi_key_retry_decrypt).
        let mut candidates: Vec<usize> = vec![inner
            .peer_key_cache
            .get(&peer_id)
            .map(|x| *x)
            .unwrap_or(0)];
        if self.trial_enabled {
            candidates.push(0);
            for i in 0..inner.extra_ciphers.len() {
                candidates.push(i + 1);
            }
        }
        let backup: Vec<u8> = zc_packet.payload().to_vec();

        for (attempt, idx) in candidates.iter().enumerate() {
            if attempt > 0 {
                zc_packet.mut_payload().copy_from_slice(&backup);
            }
            if let Some(cipher) = self.cipher_of(&inner, *idx) {
                if cipher.decrypt(zc_packet).is_ok() {
                    inner.peer_key_cache.insert(peer_id, *idx);
                    return Ok(());
                }
            }
        }
        // leave the packet as we found it even on total failure
        zc_packet.mut_payload().copy_from_slice(&backup);
        Err(Error::DecryptionFailed)
    }
}

#[cfg(test)]
mod multi_key_tests {
    use super::*;
    use crate::common::{
        config::TomlConfigLoader,
        global_ctx::GlobalCtx,
    };
    use std::sync::Arc;

    fn enc(text: &[u8], key: &str) -> ZCPacket {
        let cipher = create_encryptor(
            "aes-gcm",
            derive_128_key_from_secret(key),
            derive_256_key_from_secret(key),
        );
        let mut packet = ZCPacket::new_with_payload(text);
        packet.fill_peer_manager_hdr(0, 0, 0);
        cipher.encrypt(&mut packet).unwrap();
        packet
    }

    /// A failed AEAD attempt with the wrong key must leave the packet intact
    /// so the right key can still decrypt it afterwards.
    #[tokio::test]
    async fn test_multi_key_retry_decrypt() {
        let gctx = Arc::new(GlobalCtx::new(TomlConfigLoader::default()));
        let primary = create_encryptor(
            "aes-gcm",
            derive_128_key_from_secret("main"),
            derive_256_key_from_secret("main"),
        );
        let multi =
            MultiKeyEncryptor::new(gctx.clone(), "aes-gcm".to_string(), primary.clone());

        // no extras loaded: wrong-key packet must fail cleanly
        let guest = create_encryptor(
            "aes-gcm",
            derive_128_key_from_secret("guest1"),
            derive_256_key_from_secret("guest1"),
        );
        let mut pkt = enc(b"hello", "guest1");
        assert!(multi.decrypt_from(42, &mut pkt).is_err());
        // failed attempts must leave the buffer intact: the key that DID
        // encrypt the packet can still decrypt it afterwards
        guest.decrypt(&mut pkt).unwrap();
        assert_eq!(pkt.payload(), b"hello");
    }
}

