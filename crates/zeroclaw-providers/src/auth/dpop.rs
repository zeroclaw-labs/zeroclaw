//! RFC 9449 Demonstrating Proof-of-Possession (DPoP) key management and proof signing.
//!
//! Uses ES256 (ECDSA over P-256 with SHA-256) backed by `ring` so OAuth 2.0
//! access and refresh tokens (such as Google's `generative-language.peruserquota`
//! pilot) can be cryptographically bound to a local asymmetric key pair without
//! introducing additional crypto dependencies.

use anyhow::{Context, Result};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ring::rand::SystemRandom;
use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use std::sync::Arc;

/// HTTP header carrying a signed RFC 9449 DPoP proof JWT.
pub const DPOP_HEADER: &str = "DPoP";
/// HTTP response header used by authorization/resource servers to issue a fresh DPoP nonce.
pub const DPOP_NONCE_HEADER: &str = "dpop-nonce";

/// ES256 (P-256) key pair for RFC 9449 DPoP token binding.
///
/// Stores the PKCS#8 DER bytes internally so the key pair can be persisted
/// through `AuthProfilesStore`'s encrypted `SecretStore` and reloaded across
/// restarts. Custom `Debug` omits all private key material.
#[derive(Clone)]
pub struct DpopKeyPair {
    pkcs8_der: Vec<u8>,
    key_pair: Arc<EcdsaKeyPair>,
    x_b64: String,
    y_b64: String,
    jkt: String,
}

impl std::fmt::Debug for DpopKeyPair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DpopKeyPair")
            .field("crv", &"P-256")
            .field("jkt", &self.jkt)
            .finish_non_exhaustive()
    }
}

impl DpopKeyPair {
    /// Generate a fresh P-256 key pair using the OS CSPRNG.
    pub fn generate() -> Result<Self> {
        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng)
            .map_err(|_| anyhow::Error::msg("Failed to generate ES256 DPoP key pair"))?;
        Self::from_pkcs8_der(pkcs8.as_ref().to_vec())
    }

    /// Reconstruct a key pair from base64url-encoded (no-pad) PKCS#8 DER bytes.
    pub fn from_pkcs8_b64(encoded: &str) -> Result<Self> {
        let der = URL_SAFE_NO_PAD
            .decode(encoded.trim())
            .context("Failed to decode DPoP PKCS#8 key material")?;
        Self::from_pkcs8_der(der)
    }

    /// Reconstruct a key pair from raw PKCS#8 DER bytes.
    pub fn from_pkcs8_der(pkcs8_der: Vec<u8>) -> Result<Self> {
        let rng = SystemRandom::new();
        let key_pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &pkcs8_der, &rng)
            .map_err(|_| anyhow::Error::msg("Invalid ES256 PKCS#8 DPoP key material"))?;
        let public_bytes = key_pair.public_key().as_ref();
        if public_bytes.len() != 65 || public_bytes[0] != 0x04 {
            anyhow::bail!("Unexpected P-256 uncompressed public key encoding");
        }
        let x_b64 = URL_SAFE_NO_PAD.encode(&public_bytes[1..33]);
        let y_b64 = URL_SAFE_NO_PAD.encode(&public_bytes[33..65]);
        let jkt = compute_jwk_thumbprint(&x_b64, &y_b64);
        Ok(Self {
            pkcs8_der,
            key_pair: Arc::new(key_pair),
            x_b64,
            y_b64,
            jkt,
        })
    }

    /// Export PKCS#8 DER bytes encoded as unpadded base64url for encrypted storage.
    pub fn to_pkcs8_b64(&self) -> String {
        URL_SAFE_NO_PAD.encode(&self.pkcs8_der)
    }

    /// RFC 7638 JWK SHA-256 thumbprint (`dpop_jkt`).
    pub fn jkt(&self) -> &str {
        &self.jkt
    }

    /// Public JWK object for the DPoP proof header.
    pub fn public_jwk(&self) -> Value {
        json!({
            "crv": "P-256",
            "kty": "EC",
            "x": self.x_b64,
            "y": self.y_b64,
        })
    }

    /// Sign an RFC 9449 DPoP proof JWT for an HTTP request.
    ///
    /// - `method`: HTTP method (uppercased, e.g. `"POST"`).
    /// - `url`: target request URI (query and fragment are stripped per RFC 9449 §4.2).
    /// - `access_token`: when `Some`, includes the `ath` claim (required on resource server calls).
    /// - `nonce`: optional server-provided `DPoP-Nonce` value.
    pub fn create_proof(
        &self,
        method: &str,
        url: &str,
        access_token: Option<&str>,
        nonce: Option<&str>,
    ) -> Result<String> {
        let htm = method.trim().to_ascii_uppercase();
        if htm.is_empty() {
            anyhow::bail!("DPoP proof requires a non-empty HTTP method");
        }
        let htu = normalize_htu(url)?;
        let iat = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .context("System clock before UNIX_EPOCH")?
            .as_secs();
        let jti = uuid::Uuid::new_v4().to_string();

        let header = json!({
            "alg": "ES256",
            "jwk": self.public_jwk(),
            "typ": "dpop+jwt",
        });

        let mut payload = serde_json::Map::new();
        payload.insert("htm".into(), json!(htm));
        payload.insert("htu".into(), json!(htu));
        payload.insert("iat".into(), json!(iat));
        payload.insert("jti".into(), json!(jti));
        if let Some(token) = access_token.filter(|t| !t.trim().is_empty()) {
            let ath = URL_SAFE_NO_PAD.encode(Sha256::digest(token.as_bytes()));
            payload.insert("ath".into(), json!(ath));
        }
        if let Some(n) = nonce.map(str::trim).filter(|n| !n.is_empty()) {
            payload.insert("nonce".into(), json!(n));
        }

        let header_b64 = URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(&header).context("Failed to serialize DPoP header")?);
        let payload_b64 = URL_SAFE_NO_PAD.encode(
            serde_json::to_vec(&Value::Object(payload))
                .context("Failed to serialize DPoP payload")?,
        );
        let signing_input = format!("{header_b64}.{payload_b64}");

        let rng = SystemRandom::new();
        let signature = self
            .key_pair
            .sign(&rng, signing_input.as_bytes())
            .map_err(|_| anyhow::Error::msg("Failed to sign DPoP proof"))?;
        let sig_b64 = URL_SAFE_NO_PAD.encode(signature.as_ref());

        Ok(format!("{signing_input}.{sig_b64}"))
    }
}

/// Normalize an HTTP URI for the RFC 9449 `htu` claim by stripping query and fragment.
pub fn normalize_htu(url: &str) -> Result<String> {
    let mut parsed = reqwest::Url::parse(url.trim())
        .with_context(|| format!("Invalid DPoP target URI: {url}"))?;
    parsed.set_query(None);
    parsed.set_fragment(None);
    Ok(parsed.to_string())
}

/// Extract a non-empty `DPoP-Nonce` header value from a response header map.
pub fn extract_dpop_nonce(headers: &reqwest::header::HeaderMap) -> Option<String> {
    headers
        .get(DPOP_NONCE_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(ToString::to_string)
}

/// Compute the RFC 7638 JWK SHA-256 thumbprint for a P-256 EC public key.
/// Members MUST be in lexicographical order with no whitespace:
/// `{"crv":"P-256","kty":"EC","x":"...","y":"..."}`.
fn compute_jwk_thumbprint(x_b64: &str, y_b64: &str) -> String {
    let canonical = format!(r#"{{"crv":"P-256","kty":"EC","x":"{x_b64}","y":"{y_b64}"}}"#);
    URL_SAFE_NO_PAD.encode(Sha256::digest(canonical.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::{ECDSA_P256_SHA256_FIXED, UnparsedPublicKey};

    #[test]
    fn generated_keypair_roundtrips_pkcs8_and_jkt() {
        let kp = DpopKeyPair::generate().expect("generate P-256 key pair");
        let b64 = kp.to_pkcs8_b64();
        let reloaded = DpopKeyPair::from_pkcs8_b64(&b64).expect("reload from pkcs8");

        assert_eq!(kp.jkt(), reloaded.jkt());
        assert_eq!(kp.public_jwk(), reloaded.public_jwk());
        assert!(!kp.jkt().is_empty());
        // Debug must never leak private key material.
        let dbg = format!("{kp:?}");
        assert!(!dbg.contains(&b64));
        assert!(dbg.contains(kp.jkt()));
    }

    #[test]
    fn proof_jwt_verifies_cryptographically_and_contains_rfc9449_claims() {
        let kp = DpopKeyPair::generate().expect("generate key pair");
        let token = "test-access-token";
        let proof = kp
            .create_proof(
                "post",
                "https://generativelanguage.googleapis.com/v1beta/interactions:createPerUserQuota?alt=sse#frag",
                Some(token),
                Some("server-nonce-42"),
            )
            .expect("create proof");

        let parts: Vec<&str> = proof.split('.').collect();
        assert_eq!(parts.len(), 3);

        let header: Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[0]).unwrap()).unwrap();
        let payload: Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[1]).unwrap()).unwrap();
        let signature = URL_SAFE_NO_PAD.decode(parts[2]).unwrap();
        assert_eq!(
            signature.len(),
            64,
            "ES256 fixed signature must be 64 bytes"
        );

        assert_eq!(header["alg"], "ES256");
        assert_eq!(header["typ"], "dpop+jwt");
        assert_eq!(header["jwk"], kp.public_jwk());

        assert_eq!(payload["htm"], "POST");
        assert_eq!(
            payload["htu"],
            "https://generativelanguage.googleapis.com/v1beta/interactions:createPerUserQuota"
        );
        assert!(payload["iat"].as_u64().is_some());
        assert!(payload["jti"].as_str().is_some_and(|s| !s.is_empty()));
        assert_eq!(payload["nonce"], "server-nonce-42");

        let expected_ath = URL_SAFE_NO_PAD.encode(Sha256::digest(token.as_bytes()));
        assert_eq!(payload["ath"], expected_ath);

        // Cryptographically verify the ES256 signature against the embedded public JWK.
        let x = URL_SAFE_NO_PAD
            .decode(header["jwk"]["x"].as_str().unwrap())
            .unwrap();
        let y = URL_SAFE_NO_PAD
            .decode(header["jwk"]["y"].as_str().unwrap())
            .unwrap();
        let mut uncompressed = Vec::with_capacity(65);
        uncompressed.push(0x04);
        uncompressed.extend_from_slice(&x);
        uncompressed.extend_from_slice(&y);

        let verifier = UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, &uncompressed);
        let signing_input = format!("{}.{}", parts[0], parts[1]);
        verifier
            .verify(signing_input.as_bytes(), &signature)
            .expect("DPoP ES256 signature must verify");
    }

    #[test]
    fn token_endpoint_proof_omits_ath_and_nonce_when_absent() {
        let kp = DpopKeyPair::generate().unwrap();
        let proof = kp
            .create_proof("POST", "https://oauth2.googleapis.com/token", None, None)
            .unwrap();
        let parts: Vec<&str> = proof.split('.').collect();
        let payload: Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[1]).unwrap()).unwrap();
        assert!(payload.get("ath").is_none());
        assert!(payload.get("nonce").is_none());
    }

    #[test]
    fn normalize_htu_strips_query_and_fragment() {
        assert_eq!(
            normalize_htu("https://example.test/v1/foo?bar=1#baz").unwrap(),
            "https://example.test/v1/foo"
        );
    }
}
