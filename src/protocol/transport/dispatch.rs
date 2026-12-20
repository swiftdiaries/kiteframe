use serde_json::Value;

use super::ProtocolConnection;

pub(super) struct DispatchOutcome {
    pub(super) value: Value,
}

pub(super) async fn dispatch_application(
    application: &crate::Application,
    connection: &ProtocolConnection,
    method: &str,
    params: Value,
) -> Result<DispatchOutcome, crate::ProtocolError> {
    if params.as_object().is_some_and(|params| {
        params
            .keys()
            .any(|key| key == "principal" || key == "principalId")
    }) {
        return Err(crate::ProtocolError::InvalidPayload(
            "connection principal is supplied only by authenticated transport context".to_owned(),
        ));
    }
    if method == "initialize" {
        return connection
            .initialize(params)
            .map(|value| DispatchOutcome { value });
    }
    let is_session_method = method.starts_with("session/");
    let command = if is_session_method {
        connection.decode_session(method, params)
    } else {
        connection.decode_extension(method, params)
    }?;
    let closing_session = match &command {
        crate::ApplicationCommand::CloseSession(close) => Some(close.session_id.clone()),
        _ => None,
    };
    let result = application
        .dispatch(&connection.application_context(), command)
        .await?;
    if let crate::ApplicationResult::Session(session) = &result {
        connection.bind_session(session.view.id.clone());
    }
    if let Some(session_id) = closing_session {
        connection.clear_session(&session_id);
    }
    let value = if is_session_method {
        connection.encode_session_result(method, result)
    } else {
        connection.encode_extension_result(method, result)
    }?;
    Ok(DispatchOutcome { value })
}
