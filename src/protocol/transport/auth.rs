use std::{collections::HashSet, fmt};

use http::{HeaderMap, header::AUTHORIZATION};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use thiserror::Error;

use crate::{PrincipalId, Secret};

pub trait ConnectionAuthenticator: Send + Sync {
    fn authenticate(&self, headers: &HeaderMap) -> Result<PrincipalId, AuthError>;
}

#[derive(Clone)]
struct HashedBearerBinding {
    digest: [u8; 32],
    principal: PrincipalId,
}

#[derive(Clone)]
pub struct BearerAuthenticator {
    bindings: Vec<HashedBearerBinding>,
}

impl BearerAuthenticator {
    pub fn new(
        bindings: impl IntoIterator<Item = (Secret, PrincipalId)>,
    ) -> Result<Self, AuthError> {
        let mut digests = HashSet::new();
        let bindings = bindings
            .into_iter()
            .map(|(secret, principal)| {
                let digest: [u8; 32] = Sha256::digest(secret.expose().as_bytes()).into();
                if !digests.insert(digest) {
                    return Err(AuthError::DuplicateBinding);
                }
                Ok(HashedBearerBinding { digest, principal })
            })
            .collect::<Result<Vec<_>, _>>()?;
        if bindings.is_empty() {
            return Err(AuthError::NoBindings);
        }
        Ok(Self { bindings })
    }
}

impl fmt::Debug for BearerAuthenticator {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("BearerAuthenticator")
            .field("binding_count", &self.bindings.len())
            .finish()
    }
}

impl ConnectionAuthenticator for BearerAuthenticator {
    fn authenticate(&self, headers: &HeaderMap) -> Result<PrincipalId, AuthError> {
        let value = headers
            .get(AUTHORIZATION)
            .ok_or(AuthError::MissingAuthorization)?
            .to_str()
            .map_err(|_| AuthError::InvalidAuthorization)?;
        let (_, token) = value
            .split_once(' ')
            .filter(|(scheme, token)| scheme.eq_ignore_ascii_case("bearer") && !token.is_empty())
            .ok_or(AuthError::InvalidAuthorization)?;
        let candidate: [u8; 32] = Sha256::digest(token.as_bytes()).into();
        let mut principal = None;
        for binding in &self.bindings {
            if binding.digest.ct_eq(&candidate).unwrap_u8() == 1 {
                principal = Some(binding.principal.clone());
            }
        }
        principal.ok_or(AuthError::Unauthorized)
    }
}

#[derive(Clone, Debug)]
pub struct StaticBearerAuthenticator {
    inner: BearerAuthenticator,
}

impl StaticBearerAuthenticator {
    #[must_use]
    pub fn new(token: String, principal: PrincipalId) -> Self {
        Self {
            inner: BearerAuthenticator::new([(Secret::new(token), principal)])
                .expect("a single bearer binding is valid"),
        }
    }
}

impl ConnectionAuthenticator for StaticBearerAuthenticator {
    fn authenticate(&self, headers: &HeaderMap) -> Result<PrincipalId, AuthError> {
        self.inner.authenticate(headers)
    }
}

#[derive(Debug, Error)]
pub enum AuthError {
    #[error("authorization header is required")]
    MissingAuthorization,
    #[error("authorization header must use Bearer authentication")]
    InvalidAuthorization,
    #[error("authorization is not accepted")]
    Unauthorized,
    #[error("at least one bearer binding is required")]
    NoBindings,
    #[error("bearer secrets must be unique")]
    DuplicateBinding,
}

#[cfg(test)]
mod tests {
    use http::{HeaderMap, HeaderValue, header::AUTHORIZATION};

    use super::{BearerAuthenticator, ConnectionAuthenticator, StaticBearerAuthenticator};
    use crate::{PrincipalId, Secret};

    #[test]
    fn static_bearer_authenticator_accepts_only_the_configured_token() {
        let auth =
            StaticBearerAuthenticator::new("token".to_owned(), PrincipalId::new("alice").unwrap());
        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer token"));
        assert_eq!(auth.authenticate(&headers).unwrap().as_str(), "alice");
        headers.insert(AUTHORIZATION, HeaderValue::from_static("bearer token"));
        assert_eq!(auth.authenticate(&headers).unwrap().as_str(), "alice");
        headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer wrong"));
        assert!(auth.authenticate(&headers).is_err());
    }

    #[test]
    fn bearer_binding_set_selects_the_authenticated_principal_without_debug_leakage() {
        let auth = BearerAuthenticator::new([
            (
                Secret::new("first-secret"),
                PrincipalId::new("alice").unwrap(),
            ),
            (
                Secret::new("second-secret"),
                PrincipalId::new("bob").unwrap(),
            ),
        ])
        .unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(
            AUTHORIZATION,
            HeaderValue::from_static("Bearer second-secret"),
        );
        assert_eq!(auth.authenticate(&headers).unwrap().as_str(), "bob");
        let debug = format!("{auth:?}");
        assert!(!debug.contains("first-secret"));
        assert!(!debug.contains("second-secret"));
    }
}
