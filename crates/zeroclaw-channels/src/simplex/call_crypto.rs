//! SimpleX WebRTC media-frame encryption.
//!
//! This mirrors `callCryptoFunction()` from the pinned official `call.js`
//! (`sha256 0f17cb0609f54c6713be0efd741934d2037b814357ae58fe1ed1809f5cd8b4f8`).
//! The wire layout is:
//!
//! `unencrypted prefix || ciphertext-and-tag || 12-byte IV`
//!
//! The prefix is one Opus TOC byte for audio, ten VP8 bytes for a keyframe,
//! three VP8 bytes for a delta frame, or one byte for an empty video frame.
//! AES-256-GCM uses a 128-bit tag. The official implementation deliberately
//! leaves the prefix outside authentication so WebRTC can inspect it. It also
//! omits both ciphertext and tag when there are no bytes after the prefix. A
//! completely empty encoded frame becomes only the IV in `call.js`; that
//! outbound form is preserved, while this decoder safely returns an empty frame
//! instead of repeating the JavaScript decoder's prefix-overlap bug.

use anyhow::{Error, Result, bail, ensure};
use base64::{
    Engine as _,
    engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD},
};
use ring::{
    aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey},
    rand::{SecureRandom as _, SystemRandom},
};

const KEY_LEN: usize = 32;
const IV_LEN: usize = 12;
const TAG_LEN: usize = 16;

/// The media semantics determine how many leading encoded bytes stay visible.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum FrameKind {
    /// Opus always exposes the TOC byte.
    Audio,
    /// VP8 keyframes expose the ten-byte keyframe header.
    #[cfg(test)]
    VideoKey,
    /// VP8 delta frames expose the three-byte interframe header.
    #[cfg(test)]
    VideoDelta,
    /// Empty video frames use the JavaScript implementation's one-byte default.
    #[cfg(test)]
    VideoEmpty,
}

impl FrameKind {
    const fn prefix_len(self) -> usize {
        match self {
            Self::Audio => 1,
            #[cfg(test)]
            Self::VideoKey => 10,
            #[cfg(test)]
            Self::VideoDelta => 3,
            #[cfg(test)]
            Self::VideoEmpty => 1,
        }
    }
}

/// AES-256-GCM state for one SimpleX call.
///
/// The key value is intentionally not exposed or formatted. Callers should
/// share one immutable value for the lifetime of a call.
pub(super) struct CallCipher {
    key: LessSafeKey,
}

impl CallCipher {
    /// Decode the 256-bit base64url `aesKey` carried by SimpleX call signaling.
    ///
    /// The JavaScript encoder emits padding, but decoding accepts both padded
    /// and unpadded spellings because some clients omit the trailing `=`.
    pub(super) fn from_base64url(encoded: &str) -> Result<Self> {
        let mut key = URL_SAFE
            .decode(encoded)
            .or_else(|_| URL_SAFE_NO_PAD.decode(encoded))
            .map_err(|_| Error::msg("simplex_call_key_encoding"))?;
        if key.len() != KEY_LEN {
            key.fill(0);
            bail!("simplex_call_key_length");
        }
        let key_result =
            UnboundKey::new(&AES_256_GCM, &key).map_err(|_| Error::msg("simplex_call_key_invalid"));
        key.fill(0);
        Ok(Self {
            key: LessSafeKey::new(key_result?),
        })
    }

    /// Encrypt one encoded media frame with a fresh 96-bit IV.
    pub(super) fn encrypt_frame(&self, kind: FrameKind, frame: &[u8]) -> Result<Vec<u8>> {
        let mut iv = [0_u8; IV_LEN];
        SystemRandom::new()
            .fill(&mut iv)
            .map_err(|_| Error::msg("simplex_call_iv_entropy"))?;
        self.encrypt_frame_with_iv(kind, frame, &iv)
    }

    /// Decrypt one frame from the SimpleX media peer.
    ///
    /// A non-empty payload must contain a complete GCM tag. An empty payload is
    /// represented by the prefix followed directly by the IV, matching
    /// `call.js`.
    pub(super) fn decrypt_frame(&self, kind: FrameKind, wire: &[u8]) -> Result<Vec<u8>> {
        if wire.len() == IV_LEN {
            return Ok(Vec::new());
        }
        let prefix_len = kind.prefix_len();
        ensure!(
            wire.len() >= prefix_len + IV_LEN,
            "simplex_call_frame_too_short"
        );
        let iv_offset = wire.len() - IV_LEN;
        let prefix = &wire[..prefix_len];
        let ciphertext = &wire[prefix_len..iv_offset];
        ensure!(
            ciphertext.is_empty() || ciphertext.len() >= TAG_LEN,
            "simplex_call_frame_tag_missing"
        );

        let plaintext = if ciphertext.is_empty() {
            Vec::new()
        } else {
            let mut encrypted = ciphertext.to_vec();
            let nonce = Nonce::assume_unique_for_key(
                wire[iv_offset..]
                    .try_into()
                    .map_err(|_| Error::msg("simplex_call_iv_length"))?,
            );
            self.key
                .open_in_place(nonce, Aad::empty(), &mut encrypted)
                .map_err(|_| Error::msg("simplex_call_frame_authentication_failed"))?
                .to_vec()
        };

        let mut frame = Vec::with_capacity(prefix_len + plaintext.len());
        frame.extend_from_slice(prefix);
        frame.extend_from_slice(&plaintext);
        Ok(frame)
    }

    fn encrypt_frame_with_iv(
        &self,
        kind: FrameKind,
        frame: &[u8],
        iv: &[u8; IV_LEN],
    ) -> Result<Vec<u8>> {
        if frame.is_empty() {
            return Ok(iv.to_vec());
        }
        let prefix_len = kind.prefix_len();
        ensure!(
            frame.len() >= prefix_len,
            "simplex_call_frame_header_missing"
        );
        let prefix = &frame[..prefix_len];
        let payload = &frame[prefix_len..];
        let mut encrypted = payload.to_vec();
        if !encrypted.is_empty() {
            let nonce = Nonce::assume_unique_for_key(*iv);
            self.key
                .seal_in_place_append_tag(nonce, Aad::empty(), &mut encrypted)
                .map_err(|_| Error::msg("simplex_call_frame_encryption_failed"))?;
        }

        let mut wire = Vec::with_capacity(prefix_len + encrypted.len() + IV_LEN);
        wire.extend_from_slice(prefix);
        wire.extend_from_slice(&encrypted);
        wire.extend_from_slice(iv);
        Ok(wire)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8";
    const IV: [u8; IV_LEN] = [
        0xa0, 0xa1, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7, 0xa8, 0xa9, 0xaa, 0xab,
    ];

    fn cipher() -> CallCipher {
        CallCipher::from_base64url(KEY).expect("test key is valid")
    }

    #[test]
    fn matches_pinned_webcrypto_audio_vector() {
        let frame = [
            0x78, b'o', b'p', b'u', b's', b'-', b'p', b'a', b'y', b'l', b'o', b'a', b'd',
        ];
        let expected = hex::decode(
            "788968095e68bb63c60e0ae6b7d66788c74092912cdca0cf5925dae212a0a1a2a3a4a5a6a7a8a9aaab",
        )
        .expect("golden vector is hex");

        let wire = cipher()
            .encrypt_frame_with_iv(FrameKind::Audio, &frame, &IV)
            .expect("frame encrypts");

        assert_eq!(wire, expected);
        assert_eq!(
            cipher()
                .decrypt_frame(FrameKind::Audio, &wire)
                .expect("frame decrypts"),
            frame
        );
    }

    #[test]
    fn empty_payload_matches_pinned_webcrypto_opus_header_vector() {
        let frame = [0x78];
        let expected = hex::decode("78a0a1a2a3a4a5a6a7a8a9aaab").expect("golden vector is hex");

        let wire = cipher()
            .encrypt_frame_with_iv(FrameKind::Audio, &frame, &IV)
            .expect("header-only frame encrypts");

        assert_eq!(wire, expected);
        assert_eq!(wire.len(), FrameKind::Audio.prefix_len() + IV_LEN);
        assert_eq!(
            cipher()
                .decrypt_frame(FrameKind::Audio, &wire)
                .expect("header-only frame decrypts"),
            frame
        );

        let empty_video = [0_u8];
        let wire = cipher()
            .encrypt_frame_with_iv(FrameKind::VideoEmpty, &empty_video, &IV)
            .expect("empty video frame encrypts");
        assert_eq!(wire[..1], empty_video);
        assert_eq!(wire[1..], IV);

        let wire = cipher()
            .encrypt_frame_with_iv(FrameKind::Audio, &[], &IV)
            .expect("zero-byte frame encrypts");
        assert_eq!(wire, IV);
        assert_eq!(
            cipher()
                .decrypt_frame(FrameKind::Audio, &wire)
                .expect("zero-byte frame decrypts"),
            [0_u8; 0]
        );
    }

    #[test]
    fn applies_the_official_video_prefix_lengths() {
        let long_frame = (0_u8..64).collect::<Vec<_>>();
        for (kind, prefix_len) in [
            (FrameKind::VideoKey, 10),
            (FrameKind::VideoDelta, 3),
            (FrameKind::VideoEmpty, 1),
            (FrameKind::Audio, 1),
        ] {
            let wire = cipher()
                .encrypt_frame_with_iv(kind, &long_frame, &IV)
                .expect("frame encrypts");
            assert_eq!(&wire[..prefix_len], &long_frame[..prefix_len]);
            assert_eq!(
                cipher().decrypt_frame(kind, &wire).expect("frame decrypts"),
                long_frame
            );
        }
    }

    #[test]
    fn encrypted_frame_uses_a_random_iv_and_round_trips() {
        let frame = [0x78, 1, 2, 3, 4];
        let first = cipher()
            .encrypt_frame(FrameKind::Audio, &frame)
            .expect("frame encrypts");
        let second = cipher()
            .encrypt_frame(FrameKind::Audio, &frame)
            .expect("frame encrypts");

        assert_ne!(first, second);
        assert_eq!(
            cipher()
                .decrypt_frame(FrameKind::Audio, &first)
                .expect("frame decrypts"),
            frame
        );
        assert_eq!(
            cipher()
                .decrypt_frame(FrameKind::Audio, &second)
                .expect("frame decrypts"),
            frame
        );
    }

    #[test]
    fn rejects_authentication_failure_and_malformed_lengths() {
        let frame = [0x78, 1, 2, 3, 4];
        let mut wire = cipher()
            .encrypt_frame_with_iv(FrameKind::Audio, &frame, &IV)
            .expect("frame encrypts");
        wire[1] ^= 1;
        assert!(cipher().decrypt_frame(FrameKind::Audio, &wire).is_err());

        assert!(
            cipher()
                .decrypt_frame(FrameKind::Audio, &[0x78; IV_LEN - 1])
                .is_err()
        );
    }

    #[test]
    fn accepts_padded_and_unpadded_base64url_keys() {
        assert!(CallCipher::from_base64url(KEY).is_ok());
        assert!(CallCipher::from_base64url(&format!("{KEY}=")).is_ok());
        assert!(CallCipher::from_base64url("AAECAw").is_err());
    }
}
