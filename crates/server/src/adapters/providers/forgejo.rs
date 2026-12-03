//! The webhook route of each Forgejo instance.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use tracing::warn;

use moatless_adapter_model::error::{AdapterError, SharedAdapterError};
use moatless_adapter_model::ingress::{IngressError, Outcome};
use moatless_adapter_model::metrics::record_webhook;
use moatless_adapter_pull_request::webhook::DriverWebhookIngress;
use moatless_ports::source_control::WebhookRequest;
use moatless_types::source_control::SourceControlProviderKind;

/// Answers a refused delivery with its error rather than `200`, deliberately:
/// Forgejo shows the status in the hook's delivery log, where an operator
/// finds a wrong secret.
#[utoipa::path(
    post,
    path = "/api/v1/adapters/forgejo/{host}/webhook",
    tag = "adapters",
    params(("host" = String, Path, description = "The Forgejo instance's host, with a non-default port")),
    request_body(content = String),
    responses((status = 200, description = "Webhook admitted"))
)]
pub async fn forgejo_webhook(
    State(ingress): State<Option<Arc<DriverWebhookIngress>>>,
    Path(host): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<StatusCode, AdapterError> {
    let ingress =
        ingress.ok_or_else(|| SharedAdapterError::AdapterNotConfigured("forgejo".into()))?;
    let request = WebhookRequest {
        headers: headers
            .iter()
            .filter_map(|(name, value)| {
                Some((
                    name.as_str().to_ascii_lowercase(),
                    value.to_str().ok()?.to_string(),
                ))
            })
            .collect::<BTreeMap<_, _>>(),
        body: body.to_vec(),
    };
    let event_type = request
        .header("x-forgejo-event-type")
        .unwrap_or_default()
        .to_string();
    match ingress
        .receive(SourceControlProviderKind::Forgejo, &host, &request)
        .await
    {
        Ok(Outcome::Processed { event_type }) => {
            record_webhook("forgejo", "success", "", &event_type, "", "");
            Ok(StatusCode::OK)
        }
        Ok(Outcome::Ignored {
            event_type, reason, ..
        }) => {
            record_webhook("forgejo", "ignored", reason, &event_type, "", "");
            Ok(StatusCode::OK)
        }
        Err(IngressError::NotAdmitted(e)) => {
            record_webhook("forgejo", "error", "not_admitted", &event_type, "", "");
            warn!(error = %e, %host, "Forgejo webhook was not admitted");
            Err(e.into())
        }
        Err(IngressError::Unidentifiable(missing)) => {
            record_webhook("forgejo", "error", "unidentifiable", &event_type, "", "");
            Err(SharedAdapterError::BadRequest(missing).into())
        }
        Err(IngressError::Ingress(e)) => {
            record_webhook("forgejo", "error", "rejected", &event_type, "", "");
            warn!(error = %e, %host, "Forgejo webhook refused");
            Err(e)
        }
    }
}
