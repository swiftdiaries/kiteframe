use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

use crate::{ConnectorId, canonical_json, canonical_sha256};

const MAX_PROVIDER_DELIVERY_ID_BYTES: usize = 512;
const MAX_EVENT_TYPE_BYTES: usize = 128;

/// One normalized external delivery proposed by an authenticated Channel role.
///
/// The authenticated ACP connection supplies the source principal; this value
/// deliberately has no principal or provider timestamp field.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReceiveConnectorEvent {
    pub connector_id: ConnectorId,
    pub configuration_version: u64,
    pub binding_id: String,
    pub provider_delivery_id: String,
    pub event_type: String,
    pub data: Value,
}

impl ReceiveConnectorEvent {
    pub fn request_digest(&self) -> Result<String, EventIngressError> {
        canonical_sha256(&EventDigestInput {
            connector_id: &self.connector_id,
            configuration_version: self.configuration_version,
            binding_id: &self.binding_id,
            provider_delivery_id: &self.provider_delivery_id,
            event_type: &self.event_type,
            data: &self.data,
        })
        .map_err(|error| EventIngressError::Canonicalization(error.to_string()))
    }

    pub fn event_digest(&self) -> Result<String, EventIngressError> {
        canonical_sha256(&self.data)
            .map_err(|error| EventIngressError::Canonicalization(error.to_string()))
    }

    pub fn normalized_event_bytes(&self) -> Result<u64, EventIngressError> {
        u64::try_from(
            canonical_json(&self.data)
                .map_err(|error| EventIngressError::Canonicalization(error.to_string()))?
                .len(),
        )
        .map_err(|_| EventIngressError::Invalid("normalized event is too large".to_owned()))
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct EventDigestInput<'a> {
    connector_id: &'a ConnectorId,
    configuration_version: u64,
    binding_id: &'a str,
    provider_delivery_id: &'a str,
    event_type: &'a str,
    data: &'a Value,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ConnectorEventReceipt {
    Accepted(AcceptedSemanticEvent),
    Rejected(RejectedSemanticEvent),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AcceptedSemanticEvent {
    pub connector_id: ConnectorId,
    pub configuration_version: u64,
    pub binding_id: String,
    pub provider_delivery_id: String,
    pub cursor: u64,
    pub event_digest: String,
}

impl AcceptedSemanticEvent {
    /// Stable source identity for a single accepted provider delivery.
    ///
    /// This deliberately excludes normalized payload content and cursor so a
    /// provider delivery is the transition source across normal dispatch and
    /// recovery from its durable audit record.
    #[must_use]
    pub fn semantic_event_id(&self) -> String {
        format!(
            "semantic-event:{}",
            canonical_sha256(&SemanticEventIdentityInput {
                connector_id: &self.connector_id,
                configuration_version: self.configuration_version,
                binding_id: &self.binding_id,
                provider_delivery_id: &self.provider_delivery_id,
            })
            .expect("semantic event identity input is always serializable")
        )
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SemanticEventIdentityInput<'a> {
    connector_id: &'a ConnectorId,
    configuration_version: u64,
    binding_id: &'a str,
    provider_delivery_id: &'a str,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RejectedSemanticEvent {
    pub connector_id: ConnectorId,
    pub configuration_version: u64,
    pub binding_id: String,
    pub provider_delivery_id: String,
    pub rejection_code: &'static str,
}

#[derive(Debug, Error)]
pub enum EventIngressError {
    #[error("semantic event is invalid: {0}")]
    Invalid(String),
    #[error("semantic event cannot be canonicalized: {0}")]
    Canonicalization(String),
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ReceiveConnectorEventWire {
    connector_id: String,
    configuration_version: u64,
    binding_id: String,
    provider_delivery_id: String,
    event_type: String,
    data: Value,
    #[serde(default, rename = "_meta")]
    _meta: Option<serde_json::Map<String, Value>>,
}

pub fn parse_connector_event(params: Value) -> Result<ReceiveConnectorEvent, EventIngressError> {
    let wire: ReceiveConnectorEventWire = serde_json::from_value(params)
        .map_err(|error| EventIngressError::Invalid(error.to_string()))?;
    if wire.configuration_version == 0 {
        return Err(EventIngressError::Invalid(
            "configurationVersion must be positive".to_owned(),
        ));
    }
    validate_binding_id(&wire.binding_id)?;
    validate_provider_delivery_id(&wire.provider_delivery_id)?;
    validate_event_type(&wire.event_type)?;
    Ok(ReceiveConnectorEvent {
        connector_id: ConnectorId::new(wire.connector_id)
            .map_err(|error| EventIngressError::Invalid(error.to_string()))?,
        configuration_version: wire.configuration_version,
        binding_id: wire.binding_id,
        provider_delivery_id: wire.provider_delivery_id,
        event_type: wire.event_type,
        data: wire.data,
    })
}

fn validate_binding_id(value: &str) -> Result<(), EventIngressError> {
    if value.is_empty()
        || value.len() > MAX_EVENT_TYPE_BYTES
        || !value.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_')
        })
        || !value.as_bytes()[0].is_ascii_lowercase()
    {
        return Err(EventIngressError::Invalid(
            "bindingId must start with a lowercase letter and contain only lowercase letters, digits, hyphens, or underscores"
                .to_owned(),
        ));
    }
    Ok(())
}

fn validate_provider_delivery_id(value: &str) -> Result<(), EventIngressError> {
    if value.trim().is_empty() || value.len() > MAX_PROVIDER_DELIVERY_ID_BYTES {
        return Err(EventIngressError::Invalid(format!(
            "providerDeliveryId must contain between 1 and {MAX_PROVIDER_DELIVERY_ID_BYTES} bytes"
        )));
    }
    Ok(())
}

fn validate_event_type(value: &str) -> Result<(), EventIngressError> {
    if !crate::ingress::valid_semantic_name(value) {
        return Err(EventIngressError::Invalid(
            "eventType must be a lowercase dotted semantic name ending in .v<positive integer>"
                .to_owned(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{AcceptedSemanticEvent, parse_connector_event};
    use crate::ConnectorId;

    fn payload(data: serde_json::Value) -> serde_json::Value {
        json!({
            "connectorId": "review-ingress",
            "configurationVersion": 1,
            "bindingId": "review-change",
            "providerDeliveryId": "delivery-42",
            "eventType": "review.pull_request.changed.v1",
            "data": data,
        })
    }

    #[test]
    fn canonical_digest_treats_equivalent_normalized_event_objects_as_one_delivery() {
        let first = parse_connector_event(payload(
            json!({"repository": "acme/payments", "pullRequest": 42}),
        ))
        .expect("first event parses");
        let replay = parse_connector_event(payload(
            json!({"pullRequest": 42, "repository": "acme/payments"}),
        ))
        .expect("equivalent replay parses");

        assert_eq!(
            first.request_digest().unwrap(),
            replay.request_digest().unwrap()
        );
        assert_eq!(
            first.event_digest().unwrap(),
            replay.event_digest().unwrap()
        );
    }

    #[test]
    fn semantic_event_identity_is_the_accepted_provider_delivery_tuple() {
        let first = AcceptedSemanticEvent {
            connector_id: ConnectorId::new("review-ingress").unwrap(),
            configuration_version: 1,
            binding_id: "review-change".to_owned(),
            provider_delivery_id: "delivery-42".to_owned(),
            cursor: 7,
            event_digest: "first-normalized-payload".to_owned(),
        };
        let recovery_copy = AcceptedSemanticEvent {
            cursor: 99,
            event_digest: "different-normalized-payload".to_owned(),
            ..first.clone()
        };
        let distinct_connector = AcceptedSemanticEvent {
            connector_id: ConnectorId::new("review-ingress-alt").unwrap(),
            ..first.clone()
        };
        let distinct_configuration = AcceptedSemanticEvent {
            configuration_version: 2,
            ..first.clone()
        };
        let distinct_binding = AcceptedSemanticEvent {
            binding_id: "review-change-alt".to_owned(),
            ..first.clone()
        };
        let distinct_delivery = AcceptedSemanticEvent {
            provider_delivery_id: "delivery-43".to_owned(),
            ..first.clone()
        };

        let identity = first.semantic_event_id();
        assert_eq!(identity, recovery_copy.semantic_event_id());
        for changed in [
            distinct_connector,
            distinct_configuration,
            distinct_binding,
            distinct_delivery,
        ] {
            assert_ne!(identity, changed.semantic_event_id());
        }
        assert_eq!(identity.len(), 79);
        assert_eq!(&identity[.."semantic-event:".len()], "semantic-event:");
        assert!(
            identity["semantic-event:".len()..]
                .bytes()
                .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
        );
    }

    #[test]
    fn wire_payload_cannot_supply_principal_or_provider_timestamp() {
        for forbidden in [
            ("principal", json!("spoofed-principal")),
            ("providerTimestamp", json!("2026-08-24T00:00:00Z")),
        ] {
            let mut candidate = payload(json!({"repository": "acme/payments", "pullRequest": 42}));
            candidate[forbidden.0] = forbidden.1;
            assert!(parse_connector_event(candidate).is_err());
        }
    }

    #[test]
    fn connector_event_types_agree_with_the_shared_semantic_name_validator() {
        for event_type in ["github.pull-request.v1", "a.v1"] {
            let mut candidate = payload(json!({}));
            candidate["eventType"] = json!(event_type);
            assert!(crate::ingress::valid_semantic_name(event_type));
            assert!(
                parse_connector_event(candidate).is_ok(),
                "valid: {event_type}"
            );
        }
        for event_type in [".v1", "a..v1", "a.v01", "a.v4294967296"] {
            let mut candidate = payload(json!({}));
            candidate["eventType"] = json!(event_type);
            assert!(!crate::ingress::valid_semantic_name(event_type));
            assert!(
                parse_connector_event(candidate).is_err(),
                "invalid: {event_type}"
            );
        }
    }
}
