use std::sync::Mutex;

use serde_json::Value;

use super::AuthenticatedConnection;
#[cfg(feature = "acp-v2")]
use crate::protocol::V2Adapter;
use crate::protocol::{NegotiatedProtocol, ProtocolAdapter, ProtocolNegotiation, V1Adapter};

#[derive(Debug)]
pub struct ProtocolConnection {
    pub(super) authenticated: AuthenticatedConnection,
    negotiation: Mutex<ProtocolNegotiation>,
    session_id: Mutex<Option<crate::SessionId>>,
    _v2_runtime_enabled: bool,
}

impl ProtocolConnection {
    #[must_use]
    pub fn new(authenticated: AuthenticatedConnection, v2_runtime_enabled: bool) -> Self {
        Self {
            authenticated,
            negotiation: Mutex::new(ProtocolNegotiation::new(v2_runtime_enabled)),
            session_id: Mutex::new(None),
            _v2_runtime_enabled: v2_runtime_enabled,
        }
    }

    pub fn initialize(&self, params: Value) -> Result<Value, crate::ProtocolError> {
        let version = params
            .get("protocolVersion")
            .and_then(Value::as_u64)
            .and_then(|value| u16::try_from(value).ok())
            .ok_or_else(|| {
                crate::ProtocolError::InvalidPayload(
                    "initialize protocolVersion must be an unsigned integer".to_owned(),
                )
            })?;
        let mut negotiation = self.negotiation.lock().expect("protocol lock poisoned");
        if negotiation.selected().is_some() {
            return Err(crate::ProtocolError::AlreadyNegotiated);
        }
        match version {
            1 => {
                let response = V1Adapter.initialize(params)?;
                negotiation.select_v1()?;
                Ok(response)
            }
            #[cfg(feature = "acp-v2")]
            2 => {
                let response = V2Adapter::new(self._v2_runtime_enabled).initialize(params)?;
                negotiation.select_v2()?;
                Ok(response)
            }
            other => Err(crate::ProtocolError::UnsupportedVersion(other)),
        }
    }

    #[must_use]
    pub fn negotiated_protocol(&self) -> Option<NegotiatedProtocol> {
        self.negotiation
            .lock()
            .expect("protocol lock poisoned")
            .selected()
    }

    pub fn decode_session(
        &self,
        method: &str,
        params: Value,
    ) -> Result<crate::ApplicationCommand, crate::ProtocolError> {
        match self.selected()? {
            NegotiatedProtocol::V1 => V1Adapter.decode_session(method, params),
            #[cfg(feature = "acp-v2")]
            NegotiatedProtocol::V2 => {
                V2Adapter::new(self._v2_runtime_enabled).decode_session(method, params)
            }
        }
    }

    pub fn decode_extension(
        &self,
        method: &str,
        params: Value,
    ) -> Result<crate::ApplicationCommand, crate::ProtocolError> {
        match self.selected()? {
            NegotiatedProtocol::V1 => V1Adapter.decode_extension(method, params),
            #[cfg(feature = "acp-v2")]
            NegotiatedProtocol::V2 => {
                V2Adapter::new(self._v2_runtime_enabled).decode_extension(method, params)
            }
        }
    }

    pub fn decode_permission_response(
        &self,
        result: Value,
        context: crate::PermissionResponseContext,
    ) -> Result<crate::ApplicationCommand, crate::ProtocolError> {
        match self.selected()? {
            NegotiatedProtocol::V1 => V1Adapter.decode_permission_response(result, context),
            #[cfg(feature = "acp-v2")]
            NegotiatedProtocol::V2 => {
                V2Adapter::new(self._v2_runtime_enabled).decode_permission_response(result, context)
            }
        }
    }

    pub fn encode_session_result(
        &self,
        method: &str,
        result: crate::ApplicationResult,
    ) -> Result<Value, crate::ProtocolError> {
        match self.selected()? {
            NegotiatedProtocol::V1 => V1Adapter.encode_session_result(method, result),
            #[cfg(feature = "acp-v2")]
            NegotiatedProtocol::V2 => {
                V2Adapter::new(self._v2_runtime_enabled).encode_session_result(method, result)
            }
        }
    }

    pub fn encode_result(
        &self,
        result: crate::ApplicationResult,
    ) -> Result<Value, crate::ProtocolError> {
        match self.selected()? {
            NegotiatedProtocol::V1 => V1Adapter.encode_result(result),
            #[cfg(feature = "acp-v2")]
            NegotiatedProtocol::V2 => {
                V2Adapter::new(self._v2_runtime_enabled).encode_result(result)
            }
        }
    }

    pub fn encode_extension_result(
        &self,
        method: &str,
        result: crate::ApplicationResult,
    ) -> Result<Value, crate::ProtocolError> {
        match self.selected()? {
            NegotiatedProtocol::V1 => V1Adapter.encode_extension_result(method, result),
            #[cfg(feature = "acp-v2")]
            NegotiatedProtocol::V2 => {
                V2Adapter::new(self._v2_runtime_enabled).encode_extension_result(method, result)
            }
        }
    }

    pub(super) fn selected(&self) -> Result<NegotiatedProtocol, crate::ProtocolError> {
        self.negotiated_protocol()
            .ok_or(crate::ProtocolError::NotNegotiated)
    }

    pub(super) fn application_context(&self) -> crate::ApplicationContext {
        crate::ApplicationContext {
            connection_principal: self.authenticated.principal.clone(),
            session_id: self
                .session_id
                .lock()
                .expect("session lock poisoned")
                .clone(),
        }
    }

    pub(super) fn bind_session(&self, session_id: crate::SessionId) {
        *self.session_id.lock().expect("session lock poisoned") = Some(session_id);
    }

    pub(super) fn clear_session(&self, session_id: &crate::SessionId) {
        let mut bound = self.session_id.lock().expect("session lock poisoned");
        if bound.as_ref() == Some(session_id) {
            *bound = None;
        }
    }

    pub(super) fn bound_session(&self) -> Option<crate::SessionId> {
        self.session_id
            .lock()
            .expect("session lock poisoned")
            .clone()
    }
}
