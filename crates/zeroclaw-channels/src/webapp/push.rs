//! Web Push delivery (design §6.8): VAPID key and JWT (RFC 8292),
//! `aes128gcm` payload encryption (RFC 8291), and POSTing to a push service.
//!
//! Crypto goes through `ring` only: ECDH P-256, HKDF-SHA256, AES-128-GCM and
//! ECDSA P-256. No new crypto crates, no OpenSSL (the project cross-compiles
//! to musl).

use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use ring::{
    aead,
    agreement::{self, EphemeralPrivateKey},
    hkdf,
    rand::{SecureRandom, SystemRandom},
    signature::{self, EcdsaKeyPair, KeyPair},
};

use crate::webapp::store;

/// ring's error types are not `std::error::Error`, so anyhow cannot wrap them
/// directly; attach our own message and keep ring's as the cause text.
macro_rules! ring_ctx {
    ($expr:expr, $msg:expr) => {
        $expr.map_err(|err| anyhow::Error::msg(format!("{}: {err}", $msg)))
    };
}

/// `aes128gcm` content-coding header: salt (16) || record size (4, BE) ||
/// keyid length (1) || keyid (65). RFC 8188 §2.1, RFC 8291 §4.
const HEADER_LEN: usize = 16 + 4 + 1 + 65;
const RECORD_SIZE: u32 = 4096;
/// Plaintext cap from RFC 8291 §4: 4096 - 86 (header) - 1 (padding
/// delimiter) - 16 (AEAD tag). Our payloads are far smaller.
pub const MAX_PLAINTEXT: usize = 3993;

/// HKDF output of a length that is not one of ring's built-in key types.
struct Len(usize);

impl hkdf::KeyType for Len {
    fn len(&self) -> usize {
        self.0
    }
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// The VAPID identity: an ECDSA P-256 keypair in `kv('vapid_pkcs8')`,
/// generated on first use. The 65-byte uncompressed public key, base64url
/// without padding, is what browsers get as `applicationServerKey`.
pub struct Vapid {
    pub keypair: EcdsaKeyPair,
    pub public_key_b64: String,
}

pub fn vapid(store: &mut store::Store) -> Result<Vapid> {
    const KEY: &str = "vapid_pkcs8";
    let pkcs8 = match store.get_kv(KEY)? {
        Some(bytes) => bytes,
        None => {
            let rng = SystemRandom::new();
            let doc = ring_ctx!(
                EcdsaKeyPair::generate_pkcs8(&signature::ECDSA_P256_SHA256_FIXED_SIGNING, &rng),
                "failed to generate webapp VAPID key"
            )?;
            let bytes = doc.as_ref().to_vec();
            store.set_kv(KEY, &bytes)?;
            bytes
        }
    };
    let rng = SystemRandom::new();
    let keypair = ring_ctx!(
        EcdsaKeyPair::from_pkcs8(&signature::ECDSA_P256_SHA256_FIXED_SIGNING, &pkcs8, &rng),
        "stored webapp VAPID key is not a valid P-256 PKCS#8 key"
    )?;
    // FIXED signing exposes the raw 65-byte uncompressed point.
    let point: &[u8] = keypair.public_key().as_ref();
    anyhow::ensure!(point.len() == 65, "webapp VAPID public key is not 65 bytes");
    let mut uncompressed = [0u8; 65];
    uncompressed.copy_from_slice(point);
    Ok(Vapid {
        keypair,
        public_key_b64: URL_SAFE_NO_PAD.encode(uncompressed),
    })
}

/// The endpoint's origin: `scheme://host[:port]`, port included only when
/// the endpoint spells it out.
fn origin_of(endpoint: &str) -> Result<String> {
    let url = url::Url::parse(endpoint).context("push endpoint is not a valid URL")?;
    let host = url.host_str().context("push endpoint has no host")?;
    Ok(match url.port() {
        Some(port) => format!("{}://{}:{}", url.scheme(), host, port),
        None => format!("{}://{}", url.scheme(), host),
    })
}

/// RFC 8292 VAPID JWT: `{"typ":"JWT","alg":"ES256"}` header, claims
/// `{"aud": <endpoint origin>, "exp": now + 12 h, "sub": <public_url>}`.
/// ring's FIXED signing gives the 64-byte r||s form JWT ES256 expects.
pub fn jwt(keypair: &EcdsaKeyPair, endpoint: &str, sub: &str) -> Result<String> {
    let header = serde_json::json!({"typ": "JWT", "alg": "ES256"});
    let claims = serde_json::json!({
        "aud": origin_of(endpoint)?,
        "exp": now_secs() + 12 * 3600,
        "sub": sub,
    });
    let signing_input = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(serde_json::to_string(&header)?),
        URL_SAFE_NO_PAD.encode(serde_json::to_string(&claims)?)
    );
    let rng = SystemRandom::new();
    let sig = ring_ctx!(
        keypair.sign(&rng, signing_input.as_bytes()),
        "failed to sign webapp VAPID JWT"
    )?;
    Ok(format!("{signing_input}.{}", URL_SAFE_NO_PAD.encode(sig)))
}

/// RFC 8291 §3.3-3.4 + RFC 8188 §2: everything after ECDH. Pure so the test
/// can run it against the RFC 8291 Appendix A values.
pub fn encrypt_with_secret(
    ecdh_secret: &[u8; 32],
    ua_public: &[u8; 65],
    as_public: &[u8; 65],
    auth_secret: &[u8; 16],
    salt: &[u8; 16],
    plaintext: &[u8],
) -> Result<Vec<u8>> {
    // PRK_key = HKDF-Extract(salt=auth_secret, IKM=ecdh_secret)
    let prk_key = hkdf::Salt::new(hkdf::HKDF_SHA256, auth_secret).extract(ecdh_secret);
    // IKM = HKDF-Expand(PRK_key, "WebPush: info" || 0x00 || ua_public || as_public, 32)
    let mut key_info = Vec::with_capacity(13 + 1 + 130);
    key_info.extend_from_slice(b"WebPush: info");
    key_info.push(0x00);
    key_info.extend_from_slice(ua_public);
    key_info.extend_from_slice(as_public);
    let mut ikm = [0u8; 32];
    ring_ctx!(
        prk_key.expand(&[key_info.as_slice()], Len(32)),
        "HKDF-Expand of the key-combining PRK failed"
    )?
    .fill(&mut ikm)
    .map_err(|_| anyhow::Error::msg("HKDF-Expand output too long"))?;
    // PRK = HKDF-Extract(salt, IKM)
    let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, salt).extract(&ikm);
    // CEK (16) and NONCE (12), RFC 8188 info strings with their 0x00 suffix.
    const CEK_INFO: &[u8] = b"Content-Encoding: aes128gcm\x00";
    const NONCE_INFO: &[u8] = b"Content-Encoding: nonce\x00";
    let mut cek = [0u8; 16];
    ring_ctx!(
        prk.expand(&[CEK_INFO], Len(16)),
        "HKDF-Expand of the CEK failed"
    )?
    .fill(&mut cek)
    .map_err(|_| anyhow::Error::msg("CEK output too long"))?;
    let mut nonce = [0u8; 12];
    ring_ctx!(
        prk.expand(&[NONCE_INFO], Len(12)),
        "HKDF-Expand of the nonce failed"
    )?
    .fill(&mut nonce)
    .map_err(|_| anyhow::Error::msg("nonce output too long"))?;
    // Single record: AES-128-GCM over plaintext || 0x02 (padding delimiter).
    let key = aead::LessSafeKey::new(ring_ctx!(
        aead::UnboundKey::new(&aead::AES_128_GCM, &cek),
        "bad content encryption key"
    )?);
    let nonce = ring_ctx!(
        aead::Nonce::try_assume_unique_for_key(&nonce),
        "bad nonce length"
    )?;
    let mut record = plaintext.to_vec();
    record.push(0x02);
    let tag = ring_ctx!(
        key.seal_in_place_separate_tag(nonce, aead::Aad::empty(), &mut record),
        "AES-128-GCM seal failed"
    )?;
    // Output = header || ciphertext || tag.
    let mut out = Vec::with_capacity(HEADER_LEN + record.len() + 16);
    out.extend_from_slice(salt);
    out.extend_from_slice(&RECORD_SIZE.to_be_bytes());
    out.push(65);
    out.extend_from_slice(as_public);
    out.extend_from_slice(&record);
    out.extend_from_slice(tag.as_ref());
    Ok(out)
}

/// Generates the ephemeral key with ring's ECDH P-256, derives the shared
/// secret against the subscription's public key, picks a random salt, then
/// calls [`encrypt_with_secret`].
pub fn encrypt(ua_public: &[u8; 65], auth_secret: &[u8; 16], plaintext: &[u8]) -> Result<Vec<u8>> {
    anyhow::ensure!(
        plaintext.len() <= MAX_PLAINTEXT,
        "webapp push payload exceeds {MAX_PLAINTEXT} bytes"
    );
    let rng = SystemRandom::new();
    let ephemeral = ring_ctx!(
        EphemeralPrivateKey::generate(&agreement::ECDH_P256, &rng),
        "failed to generate the ephemeral P-256 key"
    )?;
    let as_public = ring_ctx!(
        ephemeral.compute_public_key(),
        "failed to compute the ephemeral public key"
    )?;
    let mut as_uncompressed = [0u8; 65];
    let point: &[u8] = as_public.as_ref();
    anyhow::ensure!(point.len() == 65, "ephemeral public key is not 65 bytes");
    as_uncompressed.copy_from_slice(point);
    let peer = agreement::UnparsedPublicKey::new(&agreement::ECDH_P256, ua_public);
    let ecdh_secret = ring_ctx!(
        agreement::agree_ephemeral(ephemeral, &peer, |bytes| {
            // P-256 ECDH always yields exactly 32 bytes.
            <[u8; 32]>::try_from(bytes).expect("P-256 ECDH output length")
        }),
        "ECDH against the subscription key failed"
    )?;
    let mut salt = [0u8; 16];
    ring_ctx!(rng.fill(&mut salt), "failed to fill the push salt")?;
    encrypt_with_secret(
        &ecdh_secret,
        ua_public,
        &as_uncompressed,
        auth_secret,
        &salt,
        plaintext,
    )
}

/// Decodes a browser `PushSubscription.toJSON()` key pair: `p256dh` is a
/// 65-byte uncompressed point, `auth` 16 bytes, both base64url unpadded.
pub fn decode_subscription_keys(p256dh: &str, auth: &str) -> Option<([u8; 65], [u8; 16])> {
    let p256dh = URL_SAFE_NO_PAD.decode(p256dh).ok()?;
    let auth = URL_SAFE_NO_PAD.decode(auth).ok()?;
    if p256dh.len() != 65 || auth.len() != 16 {
        return None;
    }
    let mut point = [0u8; 65];
    point.copy_from_slice(&p256dh);
    let mut auth_secret = [0u8; 16];
    auth_secret.copy_from_slice(&auth);
    Some((point, auth_secret))
}

/// Outcome of one push delivery (retries included).
#[derive(Debug)]
pub enum Delivery {
    /// The push service accepted the message (2xx).
    Delivered,
    /// 404/410: the subscription is gone at the push service; delete it.
    Gone,
    /// Retries exhausted or an unrecoverable status; caller logs and moves on.
    Failed(String),
}

/// POST one encrypted payload to a push service. Retries 429/5xx (and network
/// errors) twice, waiting 1 s then 4 s. The endpoint is a capability: callers
/// must log its host only, never the full URL.
pub async fn deliver(
    client: &reqwest::Client,
    endpoint: &str,
    body: &[u8],
    authorization: String,
) -> Result<Delivery> {
    let mut last_failure = "push service kept failing".to_string();
    for attempt in 0..3 {
        match client
            .post(endpoint)
            .header(reqwest::header::CONTENT_ENCODING, "aes128gcm")
            .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
            .header("TTL", "86400")
            .header("Urgency", "high")
            .header(reqwest::header::AUTHORIZATION, &authorization)
            .body(body.to_vec())
            .send()
            .await
        {
            Ok(resp) => {
                let status = resp.status();
                if status.is_success() {
                    return Ok(Delivery::Delivered);
                }
                if status == reqwest::StatusCode::NOT_FOUND || status == reqwest::StatusCode::GONE {
                    return Ok(Delivery::Gone);
                }
                if status.as_u16() != 429 && !status.is_server_error() {
                    // Unrecoverable status: give up; the caller logs it.
                    return Ok(Delivery::Failed(format!("push service returned {status}")));
                }
                last_failure = format!("push service returned {status}");
            }
            Err(err) => {
                last_failure = format!("push request failed: {err}");
            }
        }
        if attempt < 2 {
            tokio::time::sleep(std::time::Duration::from_millis(if attempt == 0 {
                1000
            } else {
                4000
            }))
            .await;
        }
    }
    Ok(Delivery::Failed(last_failure))
}

#[cfg(test)]
mod tests {
    use ring::signature::UnparsedPublicKey;

    use super::*;

    fn b64u(s: &str) -> Vec<u8> {
        URL_SAFE_NO_PAD
            .decode(s.chars().filter(|c| !c.is_whitespace()).collect::<String>())
            .expect("valid base64url")
    }

    fn arr<const N: usize>(s: &str) -> [u8; N] {
        let bytes = b64u(s);
        assert_eq!(bytes.len(), N, "vector length");
        bytes.try_into().expect("exact length")
    }

    /// RFC 8291 §5 / Appendix A: the published example, byte for byte.
    /// Values copied from the RFC text (whitespace stripped).
    #[test]
    fn rfc8291_appendix_a_vector() {
        let ecdh_secret = arr::<32>("kyrL1jIIOHEzg3sM2ZWRHDRB62YACZhhSlknJ672kSs");
        let ua_public = arr::<65>(
            "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcx \
             aOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4",
        );
        let as_public = arr::<65>(
            "BP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIg \
             Dll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A8",
        );
        let auth_secret = arr::<16>("BTBZMqHH6r4Tts7J_aSIgg");
        let salt = arr::<16>("DGv6ra1nlYgDCS1FRnbzlw");
        let plaintext = b"When I grow up, I want to be a watermelon";
        // Section 5's final encrypted message: header || ciphertext || tag.
        let expected = b64u(
            "DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27ml \
             mlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A_yl95bQpu6cVPT \
             pK4Mqgkf1CXztLVBSt2Ks3oZwbuwXPXLWyouBWLVWGNWQexSgSxsj_Qulcy4a-fN",
        );
        assert_eq!(
            encrypt_with_secret(
                &ecdh_secret,
                &ua_public,
                &as_public,
                &auth_secret,
                &salt,
                plaintext,
            )
            .expect("encrypt"),
            expected
        );
    }

    #[test]
    fn encrypt_produces_a_well_formed_message() {
        // An ephemeral-key run must still produce a well-formed aes128gcm
        // message: 86-octet header, single record.
        let ua_public = arr::<65>(
            "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcx \
             aOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4",
        );
        let auth_secret = arr::<16>("BTBZMqHH6r4Tts7J_aSIgg");
        let out = encrypt(&ua_public, &auth_secret, b"hello").expect("encrypt");
        assert_eq!(
            out.len(),
            86 + 5 + 16 + 1,
            "header + record(5+delimiter) + tag"
        );
        // Header fields: record size 4096, idlen 65.
        assert_eq!(&out[16..20], &4096u32.to_be_bytes());
        assert_eq!(out[20], 65);
        assert_eq!(out[21], 0x04, "uncompressed point marker");
        // Over-long plaintext is refused before any crypto runs.
        let big = vec![b'x'; MAX_PLAINTEXT + 1];
        assert!(encrypt(&ua_public, &auth_secret, &big).is_err());
    }

    #[test]
    fn vapid_jwt_signs_and_carries_correct_claims() {
        let rng = SystemRandom::new();
        let doc = ring_ctx!(
            EcdsaKeyPair::generate_pkcs8(&signature::ECDSA_P256_SHA256_FIXED_SIGNING, &rng),
            "generate test key"
        )
        .expect("generate");
        let keypair = ring_ctx!(
            EcdsaKeyPair::from_pkcs8(
                &signature::ECDSA_P256_SHA256_FIXED_SIGNING,
                doc.as_ref(),
                &rng
            ),
            "parse test key"
        )
        .expect("parse");
        let token = jwt(
            &keypair,
            "https://push.example.net/abc123",
            "https://chat.example.net:8095",
        )
        .expect("jwt");
        let mut parts = token.split('.');
        let header_b64 = parts.next().expect("header");
        let claims_b64 = parts.next().expect("claims");
        let sig_b64 = parts.next().expect("signature");
        assert!(parts.next().is_none(), "exactly three JWT segments");

        let header: serde_json::Value =
            serde_json::from_slice(&b64u(header_b64)).expect("header json");
        assert_eq!(header["typ"], "JWT");
        assert_eq!(header["alg"], "ES256");

        let claims: serde_json::Value =
            serde_json::from_slice(&b64u(claims_b64)).expect("claims json");
        // aud is the endpoint origin: scheme + host, no port (none spelled).
        assert_eq!(claims["aud"], "https://push.example.net");
        assert_eq!(claims["sub"], "https://chat.example.net:8095");
        assert!(claims["exp"].as_i64().expect("exp") > now_secs());

        // The signature verifies over header.claims with the public key.
        let signing_input = format!("{header_b64}.{claims_b64}");
        let public = UnparsedPublicKey::new(
            &signature::ECDSA_P256_SHA256_FIXED,
            keypair.public_key().as_ref(),
        );
        public
            .verify(signing_input.as_bytes(), &b64u(sig_b64))
            .expect("signature verifies");
    }

    #[test]
    fn endpoint_origin_includes_explicit_port_only() {
        assert_eq!(
            origin_of("https://push.example.net:8443/x/y").expect("origin"),
            "https://push.example.net:8443"
        );
        assert_eq!(
            origin_of("https://push.example.net/x").expect("origin"),
            "https://push.example.net"
        );
    }

    #[tokio::test]
    async fn gone_and_accepted_responses_are_classified() {
        use axum::routing::post;

        async fn gone() -> (axum::http::StatusCode, &'static str) {
            (axum::http::StatusCode::GONE, "gone")
        }
        async fn ok() -> (axum::http::StatusCode, &'static str) {
            (axum::http::StatusCode::OK, "ok")
        }

        let app = axum::Router::new()
            .route("/gone", post(gone))
            .route("/ok", post(ok));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let cancel = tokio_util::sync::CancellationToken::new();
        let task_cancel = cancel.clone();
        zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    task_cancel.cancelled().await;
                })
                .await
                .ok();
        });

        let client = reqwest::Client::new();
        let gone_result = deliver(
            &client,
            &format!("http://{addr}/gone"),
            b"body",
            "vapid t=x, k=y".to_string(),
        )
        .await
        .expect("deliver");
        assert!(matches!(gone_result, Delivery::Gone), "{gone_result:?}");

        let ok_result = deliver(
            &client,
            &format!("http://{addr}/ok"),
            b"body",
            "vapid t=x, k=y".to_string(),
        )
        .await
        .expect("deliver");
        assert!(matches!(ok_result, Delivery::Delivered), "{ok_result:?}");

        drop(cancel);
    }
}
