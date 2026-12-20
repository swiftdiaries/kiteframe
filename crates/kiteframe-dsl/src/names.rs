//! Name syntax that a definition shares with the runtime.
//!
//! Publication refuses a name that ingress would reject, so the definition
//! could never start. Both sides call these functions, so they cannot drift.

const MAX_SEMANTIC_NAME_BYTES: usize = 128;

/// A versioned event or context type, such as `github.pull_request.v1`: lowercase
/// dotted components that end in `.v<positive integer>`.
#[must_use]
pub fn semantic_name(value: &str) -> bool {
    value.len() <= MAX_SEMANTIC_NAME_BYTES
        && value.rsplit_once('.').is_some_and(|(prefix, version)| {
            !prefix.is_empty()
                && prefix.split('.').all(semantic_component)
                && version.strip_prefix('v').is_some_and(|number| {
                    !number.is_empty()
                        && !number.starts_with('0')
                        && number.bytes().all(|byte| byte.is_ascii_digit())
                        && number.parse::<u32>().is_ok_and(|number| number > 0)
                })
        })
}

fn semantic_component(value: &str) -> bool {
    let mut bytes = value.bytes();
    matches!(bytes.next(), Some(byte) if byte.is_ascii_lowercase())
        && bytes.all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_')
        })
}

/// A goal evidence type, such as `ci.checks_passed`: at least two dotted
/// segments, each a lowercase letter followed by lowercase letters, digits, or `_`.
#[must_use]
pub fn evidence_type(value: &str) -> bool {
    value.len() <= MAX_SEMANTIC_NAME_BYTES
        && value.split('.').count() >= 2
        && value.split('.').all(|segment| {
            let mut bytes = segment.bytes();
            matches!(bytes.next(), Some(b'a'..=b'z'))
                && bytes
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
        })
}
