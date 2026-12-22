use serde::Serialize;
use sha2::{Digest, Sha256};

/// SHA-256 of RFC 8785 canonical UTF-8 JSON, rendered as lowercase hexadecimal.
///
/// Definition hashes and descriptor digests are persisted, so this must stay
/// byte-identical to `kiteframe::canonical_sha256`; the compiled fixtures in
/// `tests/fixtures/dsl` pin both.
pub(crate) fn canonical_sha256<T: Serialize>(value: &T) -> Result<String, serde_json::Error> {
    let digest = Sha256::digest(serde_json_canonicalizer::to_vec(value)?);
    Ok(format!("{digest:x}"))
}
