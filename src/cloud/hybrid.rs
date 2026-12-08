//! The opt-in hybrid agent key (`quome connect --hybrid-key`): Ed25519 and ML-DSA-65 together,
//! so an actor assertion holds as long as either algorithm does.
//!
//! The format is fixed, and is the one the sign-in service verifies:
//!
//! * Seed: 64 bytes, the Ed25519 secret key (RFC 8032) then the ML-DSA-65 seed xi (FIPS 204
//!   ML-DSA.KeyGen_internal). Both halves are derived from it, so it is the only secret stored.
//! * Public key: the Ed25519 public key (32 bytes) then the ML-DSA-65 public key (1,952
//!   bytes), 1,984 bytes, published as `{"kty":"AKP","alg":"QC1-Ed25519-MLDSA65","pub"}`.
//! * Signature: Ed25519 (64 bytes) then ML-DSA-65 (3,309 bytes) over the same message, ML-DSA
//!   with the empty context (pure ML-DSA, not HashML-DSA), 3,373 bytes. A verifier requires
//!   both halves.
//! * The key's name (`kid`): SHA-256 over `{"alg","kty","pub"}` in that order, base64url. The
//!   sign-in service derives the same name when it registers the key.
//!
//! ML-DSA signing is hedged (FIPS 204 Algorithm 2 with 32 fresh bytes from the OS). The
//! deterministic variant (`rnd` all zeros) exists only for the shared test vectors.
use crate::errors::QuomeError;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use ed25519_dalek::Signer as _;
use ml_dsa::{MlDsa65, B32};
use rand_core::RngCore;
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

/// The JWS `alg` of a hybrid assertion, and the `alg` of a hybrid public key.
pub const ALG: &str = "QC1-Ed25519-MLDSA65";
/// Length of the stored seed.
pub const SEED_LEN: usize = 64;
/// Length of a hybrid public key.
pub const PUBLIC_KEY_LEN: usize = 32 + 1952;
/// Length of a hybrid signature.
pub const SIGNATURE_LEN: usize = 64 + 3309;

/// A hybrid signing key. No `Clone`; `Debug` prints no key bytes; the seed is wiped on drop.
pub struct HybridKey {
    seed: Zeroizing<[u8; SEED_LEN]>,
    ed: ed25519_dalek::SigningKey,
    pq: Box<ml_dsa::SigningKey<MlDsa65>>,
    public: Vec<u8>,
}

impl std::fmt::Debug for HybridKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HybridKey(<redacted>)")
    }
}

impl HybridKey {
    /// A fresh key from the operating system's randomness.
    pub fn generate() -> Result<HybridKey, QuomeError> {
        let mut seed = Zeroizing::new([0u8; SEED_LEN]);
        rand_core::OsRng
            .try_fill_bytes(&mut seed[..])
            .map_err(|_| QuomeError::CloudKey("no randomness for the hybrid key".into()))?;
        Ok(HybridKey::from_seed(&seed))
    }

    /// The key a 64-byte seed derives.
    pub fn from_seed(seed: &[u8; SEED_LEN]) -> HybridKey {
        let own = Zeroizing::new(*seed);
        let mut ed_secret = Zeroizing::new([0u8; 32]);
        ed_secret.copy_from_slice(&own[..32]);
        let ed = ed25519_dalek::SigningKey::from_bytes(&ed_secret);
        let mut xi = Zeroizing::new(B32::default());
        xi.copy_from_slice(&own[32..]);
        let pq = Box::new(ml_dsa::SigningKey::<MlDsa65>::from_seed(&xi));
        let mut public = Vec::with_capacity(PUBLIC_KEY_LEN);
        public.extend_from_slice(ed.verifying_key().as_bytes());
        public.extend_from_slice(&ml_dsa::signature::Keypair::verifying_key(&*pq).encode());
        HybridKey {
            seed: own,
            ed,
            pq,
            public,
        }
    }

    /// The seed, base64url, as it is stored beside the Ed25519 key.
    pub fn seed_b64(&self) -> Zeroizing<String> {
        Zeroizing::new(URL_SAFE_NO_PAD.encode(&self.seed[..]))
    }

    /// The 1,984-byte public key.
    pub fn public_key(&self) -> &[u8] {
        &self.public
    }

    /// The public key, base64url without padding (2,646 characters).
    pub fn public_b64(&self) -> String {
        URL_SAFE_NO_PAD.encode(&self.public)
    }

    /// The key's name: SHA-256 over `{"alg","kty","pub"}`, base64url.
    pub fn kid(&self) -> String {
        let canon = format!(
            r#"{{"alg":"{ALG}","kty":"AKP","pub":"{}"}}"#,
            self.public_b64()
        );
        URL_SAFE_NO_PAD.encode(Sha256::digest(canon.as_bytes()))
    }

    /// Ed25519, then hedged ML-DSA-65 (empty context), over `message`.
    pub fn sign(&self, message: &[u8]) -> Result<Vec<u8>, QuomeError> {
        let mut rnd = Zeroizing::new(B32::default());
        rand_core::OsRng
            .try_fill_bytes(&mut rnd[..])
            .map_err(|_| QuomeError::CloudKey("no randomness for the hybrid signature".into()))?;
        Ok(self.sign_with_rnd(message, &rnd))
    }

    /// The deterministic variant (`rnd` all zeros): only for known answers.
    #[cfg(test)]
    pub fn sign_deterministic(&self, message: &[u8]) -> Vec<u8> {
        self.sign_with_rnd(message, &B32::default())
    }

    /// ML-DSA.Sign_internal over `M' = 0x00 || 0x00 (context length) || message`.
    fn sign_with_rnd(&self, message: &[u8], rnd: &B32) -> Vec<u8> {
        let mut out = Vec::with_capacity(SIGNATURE_LEN);
        out.extend_from_slice(&self.ed.sign(message).to_bytes());
        let pq = self
            .pq
            .expanded_key()
            .sign_internal(&[&[0u8, 0u8], message], rnd);
        out.extend_from_slice(&pq.encode());
        out
    }
}

/// A compact JWS signed with `key`: the header `{"alg","typ":"JWT","kid"}`, `claims`, and the
/// hybrid signature over the signing input as it appears in the token.
pub fn sign_jwt(key: &HybridKey, claims: &serde_json::Value) -> Result<String, QuomeError> {
    let signing_input = signing_input(key, claims);
    let sig = key.sign(signing_input.as_bytes())?;
    Ok(format!("{signing_input}.{}", URL_SAFE_NO_PAD.encode(sig)))
}

fn signing_input(key: &HybridKey, claims: &serde_json::Value) -> String {
    let header = serde_json::json!({"alg": ALG, "typ": "JWT", "kid": key.kid()});
    format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(header.to_string()),
        URL_SAFE_NO_PAD.encode(claims.to_string())
    )
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use ml_dsa::signature::Verifier as _;

    /// Splits a hybrid signature and checks both halves with the libraries directly.
    pub(crate) fn verify(public: &[u8], message: &[u8], sig: &[u8]) -> bool {
        if public.len() != PUBLIC_KEY_LEN || sig.len() != SIGNATURE_LEN {
            return false;
        }
        let ed_ok = ed25519_dalek::VerifyingKey::from_bytes(public[..32].try_into().unwrap())
            .and_then(|vk| {
                vk.verify_strict(
                    message,
                    &ed25519_dalek::Signature::from_bytes(sig[..64].try_into().unwrap()),
                )
            })
            .is_ok();
        let enc = ml_dsa::EncodedVerifyingKey::<MlDsa65>::try_from(&public[32..]).unwrap();
        let vk = ml_dsa::VerifyingKey::<MlDsa65>::decode(&enc);
        let pq_ok = ml_dsa::EncodedSignature::<MlDsa65>::try_from(&sig[64..])
            .ok()
            .and_then(|e| ml_dsa::Signature::<MlDsa65>::decode(&e))
            .is_some_and(|s| vk.verify(message, &s).is_ok());
        ed_ok && pq_ok
    }

    fn fixed() -> HybridKey {
        let mut seed = [0u8; SEED_LEN];
        for (i, b) in seed.iter_mut().enumerate() {
            *b = i as u8;
        }
        HybridKey::from_seed(&seed)
    }

    #[test]
    fn a_key_round_trips_through_its_seed_and_has_the_fixed_lengths() {
        let k = HybridKey::generate().unwrap();
        let seed: [u8; SEED_LEN] = URL_SAFE_NO_PAD
            .decode(k.seed_b64().as_str())
            .unwrap()
            .try_into()
            .unwrap();
        let k2 = HybridKey::from_seed(&seed);
        assert_eq!(k.public_key(), k2.public_key());
        assert_eq!(k.public_key().len(), PUBLIC_KEY_LEN);
        assert_eq!(k.public_b64().len(), 2646);
        assert_eq!(k.kid(), k2.kid());
        assert_ne!(k.kid(), HybridKey::generate().unwrap().kid());
        assert_eq!(format!("{k:?}"), "HybridKey(<redacted>)");
    }

    #[test]
    fn the_kid_is_the_thumbprint_over_alg_kty_pub() {
        let k = fixed();
        let canon = format!(
            "{{\"alg\":\"QC1-Ed25519-MLDSA65\",\"kty\":\"AKP\",\"pub\":\"{}\"}}",
            k.public_b64()
        );
        assert_eq!(
            k.kid(),
            URL_SAFE_NO_PAD.encode(Sha256::digest(canon.as_bytes()))
        );
    }

    #[test]
    fn both_halves_verify_and_neither_alone_is_enough() {
        let k = HybridKey::generate().unwrap();
        let sig = k.sign(b"hello").unwrap();
        assert_eq!(sig.len(), SIGNATURE_LEN);
        assert!(verify(k.public_key(), b"hello", &sig));
        assert!(!verify(k.public_key(), b"hellp", &sig));
        let mut bad_ed = sig.clone();
        bad_ed[0] ^= 1;
        assert!(!verify(k.public_key(), b"hello", &bad_ed));
        let mut bad_pq = sig.clone();
        bad_pq[100] ^= 1;
        assert!(!verify(k.public_key(), b"hello", &bad_pq));
        // Hedged: two signatures differ, both verify; the deterministic one too.
        let again = k.sign(b"hello").unwrap();
        assert_ne!(sig, again);
        assert!(verify(k.public_key(), b"hello", &again));
        assert!(verify(
            k.public_key(),
            b"hello",
            &k.sign_deterministic(b"hello")
        ));
        assert_eq!(
            k.sign_deterministic(b"hello"),
            k.sign_deterministic(b"hello")
        );
    }

    const VECTOR_PATH: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/vectors/hybrid-actor-assertion-v1.json"
    );

    /// The shared vector: an actor assertion as this command signs it, from a fixed test
    /// seed with the deterministic ML-DSA variant, for the sign-in service's own test to
    /// verify. Regenerate with `QUOME_WRITE_HYBRID_VECTOR=1`; otherwise the checked-in file
    /// must be exactly what this code produces.
    fn vector() -> String {
        let k = fixed();
        let claims = serde_json::json!({
            "iss": "agent:vector",
            "sub": "agent:vector",
            "aud": "https://issuer.example/oauth/token",
            "iat": 4_102_444_680u64,
            "exp": 4_102_444_800u64,
            "jti": "00000000-0000-4000-8000-000000000001",
        });
        let input = signing_input(&k, &claims);
        let sig = k.sign_deterministic(input.as_bytes());
        let doc = serde_json::json!({
            "description": "A QC1-Ed25519-MLDSA65 actor assertion signed by the quome CLI. \
                Test key only: seed = bytes 0..63; ML-DSA-65 signed with rnd = 32 zero bytes \
                (FIPS 204 deterministic variant), empty context.",
            "alg": ALG,
            "test_seed_b64url": URL_SAFE_NO_PAD.encode(&k.seed[..]),
            "public_key_b64url": k.public_b64(),
            "kid": k.kid(),
            "subject": "agent:vector",
            "token_endpoint": "https://issuer.example/oauth/token",
            "claims": claims,
            "assertion": format!("{input}.{}", URL_SAFE_NO_PAD.encode(&sig)),
        });
        format!("{}\n", serde_json::to_string_pretty(&doc).unwrap())
    }

    #[test]
    fn the_shared_vector_is_what_this_code_signs_and_it_verifies() {
        let want = vector();
        if std::env::var_os("QUOME_WRITE_HYBRID_VECTOR").is_some() {
            std::fs::write(VECTOR_PATH, &want).unwrap();
        }
        let have = std::fs::read_to_string(VECTOR_PATH).unwrap();
        assert_eq!(have, want, "regenerate with QUOME_WRITE_HYBRID_VECTOR=1");
        let v: serde_json::Value = serde_json::from_str(&have).unwrap();
        let jws = v["assertion"].as_str().unwrap();
        let (input, sig) = jws.rsplit_once('.').unwrap();
        let public = URL_SAFE_NO_PAD
            .decode(v["public_key_b64url"].as_str().unwrap())
            .unwrap();
        assert!(verify(
            &public,
            input.as_bytes(),
            &URL_SAFE_NO_PAD.decode(sig).unwrap()
        ));
    }
}
