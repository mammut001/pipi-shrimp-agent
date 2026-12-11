//! Detached minisign signature verification for plugin packages.
//!
//! This is a standalone building block: it knows nothing about the registry
//! index or the installer. The download path calls [`SignaturePolicy::evaluate`]
//! (in memory) or [`SignaturePolicy::evaluate_file`] (streaming) once, after the
//! sha256 check and before unpacking. See "Signatures (building block)" in
//! `docs/design/plugins.md`.
//!
//! Verification is offline and pure Rust (`minisign-verify`). Signatures are
//! the standard `.minisig` text produced by `minisign -S` (prehashed mode).

use std::fmt;
use std::io::Read;
use std::path::Path;

use minisign_verify::{PublicKey, Signature};
use serde::{Deserialize, Serialize};

/// Maximum accepted size of a `.minisig` text (they are ~350 bytes).
pub const MAX_SIGNATURE_BYTES: usize = 4 * 1024;

/// Policy used when the config does not say otherwise.
pub const DEFAULT_POLICY: SignaturePolicy = SignaturePolicy::IfPresent;

/// Longest accepted key id in a trusted-keys entry.
const MAX_KEY_ID_LEN: usize = 64;

const EMBEDDED_KEYS_JSON: &str = include_str!("../data/trusted-keys.json");

/// One trusted minisign public key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustedKey {
    /// Short human label reported on success (e.g. `pipishrimp-release`).
    pub id: String,
    /// Base64 public key: the second line of a minisign `.pub` file.
    #[serde(alias = "public_key")]
    pub public_key_base64: String,
    #[serde(default)]
    pub comment: Option<String>,
}

/// Successful verification result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verified {
    /// `TrustedKey::id` of the key that matched.
    pub key_id: String,
    /// The signed ("trusted") comment from the signature.
    pub trusted_comment: String,
}

#[derive(Debug)]
pub enum SignatureError {
    /// Signature text (or a trusted-key entry) is not valid.
    Malformed(String),
    /// No trusted keys are configured, so nothing can be verified.
    NoTrustedKeys,
    /// The signature was made by a key that is not trusted.
    NoMatchingKey,
    /// A trusted key matched but the signature does not match the data.
    BadSignature,
    /// A signature is required but none was provided.
    Missing,
    Io(std::io::Error),
}

impl fmt::Display for SignatureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Malformed(why) => write!(f, "the signature is malformed: {why}"),
            Self::NoTrustedKeys => write!(
                f,
                "no trusted signing keys are configured, so the signature cannot be verified \
                 (add one under [plugins] trusted_keys)"
            ),
            Self::NoMatchingKey => write!(
                f,
                "the package is signed by a key you do not trust; refusing to install"
            ),
            Self::BadSignature => write!(
                f,
                "the signature does not match the package (it was modified or corrupted); \
                 refusing to install"
            ),
            Self::Missing => write!(
                f,
                "this package has no signature but signatures are required by your configuration"
            ),
            Self::Io(e) => write!(
                f,
                "could not read the package for signature verification: {e}"
            ),
        }
    }
}

impl std::error::Error for SignatureError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<std::io::Error> for SignatureError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

/// Set of keys a signature may be verified against.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrustStore {
    keys: Vec<TrustedKey>,
}

impl TrustStore {
    /// Empty store (nothing is trusted).
    pub fn empty() -> Self {
        Self::default()
    }

    /// Keys compiled into the binary from `data/trusted-keys.json`.
    /// Never fails: an unreadable embedded list yields an empty store
    /// (a unit test guarantees the shipped file parses).
    pub fn embedded() -> Self {
        parse_embedded().unwrap_or_default()
    }

    /// Embedded keys plus user keys; a user key with an already-present id
    /// replaces the earlier one.
    pub fn with_extra(keys: impl IntoIterator<Item = TrustedKey>) -> Self {
        let mut store = Self::embedded();
        store.extend(keys);
        store
    }

    /// Store holding exactly `keys` (no embedded keys).
    pub fn from_keys(keys: impl IntoIterator<Item = TrustedKey>) -> Self {
        let mut store = Self::empty();
        store.extend(keys);
        store
    }

    fn extend(&mut self, keys: impl IntoIterator<Item = TrustedKey>) {
        for key in keys {
            self.keys.retain(|k| k.id != key.id);
            self.keys.push(key);
        }
    }

    pub fn keys(&self) -> &[TrustedKey] {
        &self.keys
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }
}

fn parse_embedded() -> Result<TrustStore, SignatureError> {
    #[derive(Deserialize)]
    struct File {
        #[serde(default)]
        keys: Vec<TrustedKey>,
    }
    let file: File = serde_json::from_str(EMBEDDED_KEYS_JSON)
        .map_err(|e| SignatureError::Malformed(format!("embedded trusted keys: {e}")))?;
    validate_keys(&file.keys)?;
    Ok(TrustStore::from_keys(file.keys))
}

fn validate_keys(keys: &[TrustedKey]) -> Result<(), SignatureError> {
    for (i, key) in keys.iter().enumerate() {
        let id = key.id.trim();
        if id.is_empty() || id.len() > MAX_KEY_ID_LEN || id.chars().any(char::is_control) {
            return Err(SignatureError::Malformed(format!(
                "trusted key #{}: invalid id",
                i + 1
            )));
        }
        PublicKey::from_base64(key.public_key_base64.trim()).map_err(|e| {
            SignatureError::Malformed(format!("trusted key '{id}': invalid public key ({e})"))
        })?;
        if keys[..i].iter().any(|k| k.id == key.id) {
            return Err(SignatureError::Malformed(format!(
                "trusted key '{id}' is listed twice"
            )));
        }
    }
    Ok(())
}

/// Parse trusted keys from user config text (TOML or JSON).
///
/// Accepted shapes: a bare array of key tables/objects; a table/object with a
/// `keys` or `trusted_keys` array; or the full config shape
/// `[plugins] trusted_keys = [...]`. Every key is validated.
pub fn parse_trusted_keys(text: &str) -> Result<Vec<TrustedKey>, SignatureError> {
    // A leading '[' may be a JSON array or a TOML table header: try JSON
    // first, then TOML.
    let value: serde_json::Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(json_err) => match toml::from_str::<toml::Value>(text) {
            Ok(t) => {
                serde_json::to_value(t).map_err(|e| SignatureError::Malformed(e.to_string()))?
            }
            Err(toml_err) => {
                let looks_json = matches!(text.trim_start().chars().next(), Some('{'));
                let why = if looks_json {
                    json_err.to_string()
                } else {
                    toml_err.to_string()
                };
                return Err(SignatureError::Malformed(why));
            }
        },
    };
    let list = find_key_list(&value)
        .ok_or_else(|| SignatureError::Malformed("no trusted key list found".into()))?;
    let mut keys = Vec::with_capacity(list.len());
    for (i, item) in list.iter().enumerate() {
        let key: TrustedKey = serde_json::from_value(item.clone())
            .map_err(|e| SignatureError::Malformed(format!("trusted key #{}: {e}", i + 1)))?;
        keys.push(key);
    }
    validate_keys(&keys)?;
    Ok(keys)
}

fn find_key_list(value: &serde_json::Value) -> Option<&Vec<serde_json::Value>> {
    match value {
        serde_json::Value::Array(a) => Some(a),
        serde_json::Value::Object(o) => o
            .get("trusted_keys")
            .or_else(|| o.get("keys"))
            .or_else(|| o.get("plugins").and_then(|p| p.get("trusted_keys")))
            .and_then(|v| v.as_array()),
        _ => None,
    }
}

fn parse_signature(signature_text: &str) -> Result<Signature, SignatureError> {
    if signature_text.len() > MAX_SIGNATURE_BYTES {
        return Err(SignatureError::Malformed(format!(
            "signature is larger than {MAX_SIGNATURE_BYTES} bytes"
        )));
    }
    Signature::decode(signature_text).map_err(|e| SignatureError::Malformed(e.to_string()))
}

fn verified(key: &TrustedKey, sig: &Signature) -> Verified {
    Verified {
        key_id: key.id.clone(),
        trusted_comment: sig.trusted_comment().to_string(),
    }
}

/// Verify `data` against `signature_text` using every key in `store`.
/// Accepts if any key verifies. Never panics on malformed input.
pub fn verify_detached(
    data: &[u8],
    signature_text: &str,
    store: &TrustStore,
) -> Result<Verified, SignatureError> {
    if store.is_empty() {
        return Err(SignatureError::NoTrustedKeys);
    }
    let sig = parse_signature(signature_text)?;
    let mut key_matched = false;
    for key in store.keys() {
        let Ok(pk) = PublicKey::from_base64(key.public_key_base64.trim()) else {
            continue;
        };
        match pk.verify(data, &sig, false) {
            Ok(()) => return Ok(verified(key, &sig)),
            Err(minisign_verify::Error::UnexpectedKeyId) => {}
            Err(minisign_verify::Error::InvalidSignature) => key_matched = true,
            Err(e) => return Err(SignatureError::Malformed(e.to_string())),
        }
    }
    Err(if key_matched {
        SignatureError::BadSignature
    } else {
        SignatureError::NoMatchingKey
    })
}

/// Like [`verify_detached`] but streams the file in 64 KiB chunks (bounded
/// memory). Files over [`crate::MAX_PACKAGE_BYTES`] are rejected.
pub fn verify_file(
    path: &Path,
    signature_text: &str,
    store: &TrustStore,
) -> Result<Verified, SignatureError> {
    if store.is_empty() {
        return Err(SignatureError::NoTrustedKeys);
    }
    let sig = parse_signature(signature_text)?;
    let mut candidates = Vec::new();
    for key in store.keys() {
        if let Ok(pk) = PublicKey::from_base64(key.public_key_base64.trim()) {
            candidates.push((key, pk));
        }
    }
    let mut verifiers = Vec::new();
    for (key, pk) in &candidates {
        match pk.verify_stream(&sig) {
            Ok(v) => verifiers.push((*key, v)),
            Err(minisign_verify::Error::UnexpectedKeyId) => {}
            Err(e) => return Err(SignatureError::Malformed(e.to_string())),
        }
    }
    if verifiers.is_empty() {
        return Err(SignatureError::NoMatchingKey);
    }

    let mut file = std::fs::File::open(path)?;
    let mut buf = vec![0u8; 64 * 1024];
    let mut total: u64 = 0;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        total += n as u64;
        if total > crate::MAX_PACKAGE_BYTES {
            return Err(SignatureError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "package exceeds the maximum allowed size",
            )));
        }
        for (_, v) in verifiers.iter_mut() {
            v.update(&buf[..n]);
        }
    }
    for (key, v) in verifiers.iter_mut() {
        if v.finalize().is_ok() {
            return Ok(verified(key, &sig));
        }
    }
    Err(SignatureError::BadSignature)
}

/// URL of the detached signature for a package URL: `.minisig` added to the path, before any
/// query or fragment (`https://b.s3/p.tar.gz?X-Amz-...` -> `https://b.s3/p.tar.gz.minisig?X-Amz-...`).
pub fn signature_url_for(package_url: &str) -> String {
    let cut = package_url.find(['?', '#']).unwrap_or(package_url.len());
    format!("{}.minisig{}", &package_url[..cut], &package_url[cut..])
}

/// Check that `signature_text` is a well-formed `.minisig` (size and syntax only; nothing is
/// verified). Used by `plugin pack --signature` and by index validation.
pub fn validate_signature_text(signature_text: &str) -> Result<(), SignatureError> {
    parse_signature(signature_text).map(|_| ())
}

/// Short fingerprint of a trusted key for display: the first 16 hex digits of the sha256 of the
/// base64 key text. Never the key itself.
pub fn key_fingerprint(key: &TrustedKey) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(key.public_key_base64.trim().as_bytes())
        .iter()
        .take(8)
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Signature settings in effect for one run: the policy plus the keys it checks against.
#[derive(Debug, Clone)]
pub struct SignatureConfig {
    pub policy: SignaturePolicy,
    pub store: TrustStore,
}

impl Default for SignatureConfig {
    fn default() -> Self {
        Self {
            policy: DEFAULT_POLICY,
            store: TrustStore::embedded(),
        }
    }
}

impl SignatureConfig {
    /// `policy` with the embedded keys plus `extra` user keys.
    pub fn new(policy: SignaturePolicy, extra: impl IntoIterator<Item = TrustedKey>) -> Self {
        Self {
            policy,
            store: TrustStore::with_extra(extra),
        }
    }

    /// Apply the policy to downloaded package bytes.
    pub fn evaluate(
        &self,
        signature: Option<&str>,
        data: &[u8],
    ) -> Result<SignatureReport, SignatureError> {
        Ok(SignatureReport {
            policy: self.policy,
            decision: self.policy.evaluate(signature, &self.store, data)?,
        })
    }
}

/// What a signature evaluation concluded, with the policy it was made under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignatureReport {
    pub policy: SignaturePolicy,
    pub decision: Decision,
}

fn clean_comment(s: &str) -> String {
    let t: String = s.chars().filter(|c| !c.is_control()).take(120).collect();
    t.trim().to_string()
}

impl SignatureReport {
    /// The consent-summary line.
    pub fn line(&self) -> String {
        match (&self.decision, self.policy) {
            (Decision::Verified(v), _) => {
                let c = clean_comment(&v.trusted_comment);
                if c.is_empty() {
                    format!("signature: verified (key {})", clean_comment(&v.key_id))
                } else {
                    format!(
                        "signature: verified (key {}, {c})",
                        clean_comment(&v.key_id)
                    )
                }
            }
            (Decision::Unsigned, _) => "signature: none (this package is not signed)".into(),
            (Decision::Skipped, SignaturePolicy::Off) => {
                "signature: not checked (signature checking is off)".into()
            }
            (Decision::Skipped, _) => {
                "signature: present but no trusted key is configured, not verified".into()
            }
        }
    }

    /// Id of the key that verified the package, if any.
    pub fn verified_by(&self) -> Option<&str> {
        match &self.decision {
            Decision::Verified(v) => Some(&v.key_id),
            _ => None,
        }
    }
}

/// How strictly signatures are enforced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignaturePolicy {
    /// Ignore signatures entirely (never parsed).
    Off,
    /// A present signature must verify; a missing one is allowed with a notice.
    #[default]
    IfPresent,
    /// A valid signature from a trusted key is mandatory.
    Required,
}

/// Outcome of a policy evaluation that did not fail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Signature verified; tell the user which key signed.
    Verified(Verified),
    /// No signature was provided and the policy allows that: show a notice.
    Unsigned,
    /// Nothing was checked (policy `Off`, or `IfPresent` with no trusted keys
    /// configured, which leaves nothing to verify against).
    Skipped,
}

impl SignaturePolicy {
    /// Parse `off` / `if_present` / `required` (also `if-present`, case-insensitive).
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().replace('-', "_").as_str() {
            "off" => Some(Self::Off),
            "if_present" | "ifpresent" => Some(Self::IfPresent),
            "required" => Some(Self::Required),
            _ => None,
        }
    }

    /// Apply the policy to in-memory package bytes.
    pub fn evaluate(
        self,
        signature: Option<&str>,
        store: &TrustStore,
        data: &[u8],
    ) -> Result<Decision, SignatureError> {
        self.decide(signature, store, |sig| verify_detached(data, sig, store))
    }

    /// Apply the policy to a downloaded file (streaming hash).
    pub fn evaluate_file(
        self,
        signature: Option<&str>,
        store: &TrustStore,
        path: &Path,
    ) -> Result<Decision, SignatureError> {
        self.decide(signature, store, |sig| verify_file(path, sig, store))
    }

    fn decide(
        self,
        signature: Option<&str>,
        store: &TrustStore,
        verify: impl FnOnce(&str) -> Result<Verified, SignatureError>,
    ) -> Result<Decision, SignatureError> {
        match (self, signature) {
            (Self::Off, _) => Ok(Decision::Skipped),
            (Self::Required, None) => Err(SignatureError::Missing),
            (Self::IfPresent, None) => Ok(Decision::Unsigned),
            (Self::IfPresent, Some(_)) if store.is_empty() => Ok(Decision::Skipped),
            (_, Some(sig)) => verify(sig).map(Decision::Verified),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    struct Signer {
        pk: minisign::PublicKey,
        sk: minisign::SecretKey,
    }

    fn signer() -> Signer {
        let kp = minisign::KeyPair::generate_unencrypted_keypair().unwrap();
        Signer {
            pk: kp.pk,
            sk: kp.sk,
        }
    }

    impl Signer {
        fn trusted(&self, id: &str) -> TrustedKey {
            TrustedKey {
                id: id.into(),
                public_key_base64: self.pk.to_base64(),
                comment: None,
            }
        }
        fn sign(&self, data: &[u8]) -> String {
            minisign::sign(
                Some(&self.pk),
                &self.sk,
                Cursor::new(data),
                Some("timestamp:1 file:pkg.tar.gz"),
                Some("test"),
            )
            .unwrap()
            .to_string()
        }
    }

    const DATA: &[u8] = b"plugin package bytes";

    fn store_of(s: &Signer) -> TrustStore {
        TrustStore::from_keys([s.trusted("k1")])
    }

    #[test]
    fn verifies_ok() {
        let s = signer();
        let sig = s.sign(DATA);
        let v = verify_detached(DATA, &sig, &store_of(&s)).unwrap();
        assert_eq!(v.key_id, "k1");
        assert_eq!(v.trusted_comment, "timestamp:1 file:pkg.tar.gz");
    }

    #[test]
    fn wrong_key_is_no_matching_key() {
        let (a, b) = (signer(), signer());
        let sig = a.sign(DATA);
        let err = verify_detached(DATA, &sig, &store_of(&b)).unwrap_err();
        assert!(matches!(err, SignatureError::NoMatchingKey), "{err}");
    }

    #[test]
    fn tampered_data_is_bad_signature() {
        let s = signer();
        let sig = s.sign(DATA);
        let err = verify_detached(b"plugin package bytez", &sig, &store_of(&s)).unwrap_err();
        assert!(matches!(err, SignatureError::BadSignature), "{err}");
    }

    #[test]
    fn garbage_and_truncated_signatures_are_malformed() {
        let s = signer();
        let store = store_of(&s);
        let sig = s.sign(DATA);
        for bad in [
            "",
            "garbage",
            "\0\u{ffff}\n\n\n",
            &sig[..sig.len() / 2],
            &sig[..20],
        ] {
            let err = verify_detached(DATA, bad, &store).unwrap_err();
            assert!(
                matches!(err, SignatureError::Malformed(_)),
                "{bad:?}: {err}"
            );
        }
    }

    #[test]
    fn empty_store_is_no_trusted_keys() {
        let s = signer();
        let err = verify_detached(DATA, &s.sign(DATA), &TrustStore::empty()).unwrap_err();
        assert!(matches!(err, SignatureError::NoTrustedKeys));
    }

    #[test]
    fn only_second_key_matches() {
        let (a, b) = (signer(), signer());
        let store = TrustStore::from_keys([a.trusted("first"), b.trusted("second")]);
        let v = verify_detached(DATA, &b.sign(DATA), &store).unwrap();
        assert_eq!(v.key_id, "second");
    }

    #[test]
    fn huge_signature_rejected() {
        let s = signer();
        let huge = "a".repeat(MAX_SIGNATURE_BYTES + 1);
        let err = verify_detached(DATA, &huge, &store_of(&s)).unwrap_err();
        assert!(matches!(err, SignatureError::Malformed(_)));
    }

    #[test]
    fn file_verification() {
        let s = signer();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pkg.tar.gz");
        let data = vec![7u8; 300 * 1024];
        std::fs::write(&path, &data).unwrap();
        let sig = s.sign(&data);
        let v = verify_file(&path, &sig, &store_of(&s)).unwrap();
        assert_eq!(v.key_id, "k1");

        std::fs::write(&path, vec![8u8; 300 * 1024]).unwrap();
        let err = verify_file(&path, &sig, &store_of(&s)).unwrap_err();
        assert!(matches!(err, SignatureError::BadSignature));

        let other = signer();
        let err = verify_file(&path, &sig, &store_of(&other)).unwrap_err();
        assert!(matches!(err, SignatureError::NoMatchingKey));

        let err = verify_file(&dir.path().join("nope"), &sig, &store_of(&s)).unwrap_err();
        assert!(matches!(err, SignatureError::Io(_)));
    }

    #[test]
    fn policy_matrix() {
        use SignaturePolicy::*;
        let s = signer();
        let store = store_of(&s);
        let good = s.sign(DATA);
        let bad = s.sign(b"something else");

        // Off: never parsed, so garbage is fine.
        for sig in [None, Some(good.as_str()), Some("garbage")] {
            assert_eq!(Off.evaluate(sig, &store, DATA).unwrap(), Decision::Skipped);
        }
        // IfPresent
        assert_eq!(
            IfPresent.evaluate(None, &store, DATA).unwrap(),
            Decision::Unsigned
        );
        assert!(matches!(
            IfPresent.evaluate(Some(&good), &store, DATA).unwrap(),
            Decision::Verified(_)
        ));
        assert!(matches!(
            IfPresent.evaluate(Some(&bad), &store, DATA),
            Err(SignatureError::BadSignature)
        ));
        assert!(matches!(
            IfPresent.evaluate(Some("garbage"), &store, DATA),
            Err(SignatureError::Malformed(_))
        ));
        // IfPresent with nothing trusted cannot verify: skipped.
        assert_eq!(
            IfPresent
                .evaluate(Some(&good), &TrustStore::empty(), DATA)
                .unwrap(),
            Decision::Skipped
        );
        // Required
        assert!(matches!(
            Required.evaluate(None, &store, DATA),
            Err(SignatureError::Missing)
        ));
        assert!(matches!(
            Required.evaluate(Some(&good), &store, DATA).unwrap(),
            Decision::Verified(_)
        ));
        assert!(matches!(
            Required.evaluate(Some(&bad), &store, DATA),
            Err(SignatureError::BadSignature)
        ));
        assert!(matches!(
            Required.evaluate(Some(&good), &TrustStore::empty(), DATA),
            Err(SignatureError::NoTrustedKeys)
        ));
    }

    #[test]
    fn policy_file_variant_and_defaults() {
        let s = signer();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p");
        std::fs::write(&path, DATA).unwrap();
        let d = SignaturePolicy::Required
            .evaluate_file(Some(&s.sign(DATA)), &store_of(&s), &path)
            .unwrap();
        assert!(matches!(d, Decision::Verified(_)));
        assert_eq!(DEFAULT_POLICY, SignaturePolicy::IfPresent);
        assert_eq!(SignaturePolicy::parse("If-Present"), Some(DEFAULT_POLICY));
        assert_eq!(SignaturePolicy::parse("nope"), None);
    }

    #[test]
    fn embedded_store_parses_and_is_empty() {
        assert!(parse_embedded().unwrap().is_empty());
        assert!(TrustStore::embedded().is_empty());
    }

    #[test]
    fn signature_url() {
        assert_eq!(
            signature_url_for("https://x.test/a-1.0.0.tar.gz"),
            "https://x.test/a-1.0.0.tar.gz.minisig"
        );
        assert_eq!(
            signature_url_for("https://b.test/p-1.0.0.tar.gz?X-Amz-Signature=abc&x=1"),
            "https://b.test/p-1.0.0.tar.gz.minisig?X-Amz-Signature=abc&x=1"
        );
        assert_eq!(
            signature_url_for("https://g.test/raw/p.tgz#frag"),
            "https://g.test/raw/p.tgz.minisig#frag"
        );
    }

    #[test]
    fn parse_keys_happy_paths() {
        let s = signer();
        let b64 = s.pk.to_base64();
        let toml_plugins = format!(
            "[plugins]\ntrusted_keys = [{{ id = \"me\", public_key = \"{b64}\", comment = \"mine\" }}]\n"
        );
        let toml_flat =
            format!("trusted_keys = [{{ id = \"me\", public_key_base64 = \"{b64}\" }}]");
        let json = format!("{{\"keys\":[{{\"id\":\"me\",\"public_key_base64\":\"{b64}\"}}]}}");
        let json_arr = format!("[{{\"id\":\"me\",\"public_key\":\"{b64}\"}}]");
        for text in [toml_plugins, toml_flat, json, json_arr] {
            let keys = parse_trusted_keys(&text).unwrap();
            assert_eq!(keys.len(), 1);
            assert_eq!(keys[0].id, "me");
            let store = TrustStore::with_extra(keys);
            assert!(verify_detached(DATA, &s.sign(DATA), &store).is_ok());
        }
    }

    #[test]
    fn parse_keys_malformed() {
        let s = signer();
        let b64 = s.pk.to_base64();
        let dup = format!(
            "[{{\"id\":\"a\",\"public_key\":\"{b64}\"}},{{\"id\":\"a\",\"public_key\":\"{b64}\"}}]"
        );
        for text in [
            "",
            "not toml or json ===",
            "{\"keys\": 5}",
            "{\"keys\": [{\"id\": \"x\"}]}",
            "{\"keys\": [{\"id\": \"\", \"public_key\": \"AAAA\"}]}",
            "{\"keys\": [{\"id\": \"x\", \"public_key\": \"not base64!!\"}]}",
            dup.as_str(),
        ] {
            let err = parse_trusted_keys(text).unwrap_err();
            assert!(matches!(err, SignatureError::Malformed(_)), "{text}: {err}");
        }
    }

    #[test]
    fn report_lines_fingerprint_and_text_validation() {
        let s = signer();
        let sig = s.sign(b"x");
        validate_signature_text(&sig).unwrap();
        assert!(validate_signature_text("junk").is_err());
        assert!(validate_signature_text(&"a".repeat(5000)).is_err());
        let key = s.trusted("team");
        let fp = key_fingerprint(&key);
        assert_eq!(fp.len(), 16);
        assert!(!key.public_key_base64.contains(&fp));
        let cfg = SignatureConfig::new(SignaturePolicy::Required, [key]);
        let r = cfg.evaluate(Some(&sig), b"x").unwrap();
        assert_eq!(r.verified_by(), Some("team"));
        assert_eq!(
            r.line(),
            "signature: verified (key team, timestamp:1 file:pkg.tar.gz)"
        );
        let unsigned = SignatureReport {
            policy: SignaturePolicy::IfPresent,
            decision: Decision::Unsigned,
        };
        assert_eq!(
            unsigned.line(),
            "signature: none (this package is not signed)"
        );
        let skipped = SignatureReport {
            policy: SignaturePolicy::IfPresent,
            decision: Decision::Skipped,
        };
        assert_eq!(
            skipped.line(),
            "signature: present but no trusted key is configured, not verified"
        );
        let off = SignatureReport {
            policy: SignaturePolicy::Off,
            decision: Decision::Skipped,
        };
        assert!(off.line().starts_with("signature: not checked"));
        // hostile trusted comments cannot inject control characters
        let v = SignatureReport {
            policy: SignaturePolicy::IfPresent,
            decision: Decision::Verified(Verified {
                key_id: "k".into(),
                trusted_comment: "a\u{1b}[31mred\nline".into(),
            }),
        };
        assert!(!v.line().chars().any(char::is_control), "{:?}", v.line());
    }
}
