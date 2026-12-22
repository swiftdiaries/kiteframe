use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use kiteframe_ai::{ModelClient, ModelRequest};

const MODEL_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const MODEL_PROBE_INTERVAL: Duration = Duration::from_secs(30);

/// Re-probes the model provider every `MODEL_PROBE_INTERVAL` and stores the
/// result in the readiness flag the remote service reports. Dropping it stops
/// the probes.
pub(super) struct ModelHealthMonitor {
    task: tokio::task::JoinHandle<()>,
}

impl ModelHealthMonitor {
    pub(super) fn start(model: Arc<dyn ModelClient>, ready: Arc<AtomicBool>) -> Self {
        let task = tokio::spawn(async move {
            loop {
                tokio::time::sleep(MODEL_PROBE_INTERVAL).await;
                update_model_health(model.as_ref(), &ready).await;
            }
        });
        Self { task }
    }
}

impl Drop for ModelHealthMonitor {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Sends one readiness probe. An error or a timeout marks the model not
/// ready; only a response marks it ready.
pub(super) async fn update_model_health(model: &dyn ModelClient, ready: &AtomicBool) {
    let request = ModelRequest {
        instructions: "Kiteframe readiness probe. Return a short text response.".to_owned(),
        input: vec![serde_json::json!({
            "type": "message",
            "role": "user",
            "content": [{"type": "input_text", "text": "Reply with ready."}]
        })],
        tools: Vec::new(),
    };
    let healthy = matches!(
        tokio::time::timeout(MODEL_PROBE_TIMEOUT, model.respond(request)).await,
        Ok(Ok(_))
    );
    ready.store(healthy, Ordering::Release);
    if !healthy {
        tracing::warn!("model provider readiness probe failed");
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use async_trait::async_trait;
    use kiteframe_ai::{ModelError, ModelResponse};

    use super::*;

    struct RecoveringModel(AtomicUsize);

    #[async_trait]
    impl ModelClient for RecoveringModel {
        async fn respond(&self, _request: ModelRequest) -> Result<ModelResponse, ModelError> {
            if self.0.fetch_add(1, Ordering::AcqRel) == 0 {
                Err(ModelError::Unavailable("probe unavailable".to_owned()))
            } else {
                Ok(ModelResponse {
                    items: vec![serde_json::json!({
                        "type": "message",
                        "role": "assistant",
                        "content": [{"type": "output_text", "text": "ready"}]
                    })],
                })
            }
        }
    }

    #[tokio::test]
    async fn model_readiness_recovers_from_an_independent_probe() {
        let model = RecoveringModel(AtomicUsize::new(0));
        let ready = AtomicBool::new(true);

        update_model_health(&model, &ready).await;
        assert!(!ready.load(Ordering::Acquire));

        update_model_health(&model, &ready).await;
        assert!(ready.load(Ordering::Acquire));
    }
}
