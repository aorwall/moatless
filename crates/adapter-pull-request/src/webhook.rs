//! Webhooks of the providers whose driver reads them (`events` facet): one
//! route per host, verified against that host's connection before anything
//! in it is read, then delivered from a durable record.

use std::sync::Arc;

use moatless_adapter_model::connections::{
    ConnectionLookup, DEFAULT_BRANCH_PUSH, REPOSITORY_CHANGE,
};
use moatless_adapter_model::delivery::{
    AdapterDelivery, AdapterDeliveryFailure, AdapterDeliveryHandler, AdapterDeliveryRequest,
    DeliveryAdmission,
};
use moatless_adapter_model::error::{AdapterError, SharedAdapterError};
use moatless_adapter_model::ingress::{IngressError, Outcome};
use moatless_ports::source_control::{
    RepositoryEvent, SourceControlDriver, SourceControlError, VerifiedDelivery, WebhookRejection,
    WebhookRequest,
};
use moatless_source_control::SourceControlDrivers;
use moatless_types::access_control::Actor;
use moatless_types::adapter::AdapterConnection;
use moatless_types::source_control::{
    PullRequestRef, SourceControlProviderKind, SourceControlRepo,
};
use tracing::{info, warn};

use super::reconcile::task_reader;
use super::router::PullRequestRouter;
use super::subject::{PullRequestSubject, SUBJECT_KIND};

/// The delivery kind a verified driver webhook is admitted as.
pub const DRIVER_WEBHOOK: &str = "pull_request.driver_webhook";

/// The `transport_config` key naming the instance's bot user, whose token
/// reads what a webhook leaves out and installs the hooks.
pub const BOT_USER_ID_KEY: &str = "bot_user_id";

/// What a [`DRIVER_WEBHOOK`] record carries.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct DriverWebhookPayload {
    connection_id: String,
    provider: SourceControlProviderKind,
    host: String,
    delivery: VerifiedDelivery,
}

/// Admits a provider's webhook for one host.
pub struct DriverWebhookIngress {
    connections: Arc<dyn ConnectionLookup>,
    drivers: Arc<SourceControlDrivers>,
    admission: Arc<dyn DeliveryAdmission>,
}

impl DriverWebhookIngress {
    pub fn new(
        connections: Arc<dyn ConnectionLookup>,
        drivers: Arc<SourceControlDrivers>,
        admission: Arc<dyn DeliveryAdmission>,
    ) -> Self {
        Self {
            connections,
            drivers,
            admission,
        }
    }

    /// Verify `request` as `provider`'s webhook from `host` and admit it,
    /// keyed by the provider's delivery id so a redelivery is a duplicate.
    pub async fn receive(
        &self,
        provider: SourceControlProviderKind,
        host: &str,
        request: &WebhookRequest,
    ) -> Result<Outcome, IngressError> {
        let host = host.to_ascii_lowercase();
        let connection = self
            .connections
            .by_scope_value(provider.as_str(), &host)
            .await
            .map_err(|e| IngressError::Ingress(SharedAdapterError::from(e).into()))?
            .ok_or_else(|| {
                IngressError::Ingress(
                    SharedAdapterError::NotFound(format!("no {provider} connection for {host}"))
                        .into(),
                )
            })?;
        let secret = connection.webhook_secret.as_deref().ok_or_else(|| {
            IngressError::Ingress(
                SharedAdapterError::AccessDenied(format!(
                    "the {provider} connection for {host} has no webhook secret"
                ))
                .into(),
            )
        })?;
        let driver = self.drivers.for_host(provider, &host).await.map_err(|e| {
            IngressError::Ingress(SharedAdapterError::AdapterApi(e.to_string()).into())
        })?;
        let events = driver.events.clone().ok_or_else(|| {
            IngressError::Ingress(
                SharedAdapterError::BadRequest(format!("{provider} webhooks are not read")).into(),
            )
        })?;
        let delivery = events.verify(request, secret).map_err(|rejection| {
            let why = rejection.to_string();
            IngressError::Ingress(
                match rejection {
                    WebhookRejection::BadSignature => SharedAdapterError::AccessDenied(why),
                    WebhookRejection::MissingHeader(_)
                    | WebhookRejection::InvalidJson(_)
                    | WebhookRejection::HostMismatch { .. } => SharedAdapterError::BadRequest(why),
                }
                .into(),
            )
        })?;
        let event_type = delivery.event_type.clone();
        if let Some(event) = events.repository_event(&delivery) {
            return self.record(&connection, &event, event_type).await;
        }
        let event_id = format!("{provider}:{host}:{}", delivery.delivery_id);
        let payload = serde_json::to_value(DriverWebhookPayload {
            connection_id: connection.id.clone(),
            provider,
            host,
            delivery,
        })
        .map_err(|e| IngressError::Ingress(SharedAdapterError::Internal(e.to_string()).into()))?;
        let admission = self
            .admission
            .admit(AdapterDeliveryRequest {
                adapter: super::routing::ADAPTER_LABEL,
                kind: DRIVER_WEBHOOK,
                event_id,
                payload,
            })
            .await?;
        info!(%event_type, admission = admission.as_str(), "Driver webhook admitted");
        Ok(Outcome::Processed { event_type })
    }

    /// Record `event` on `connection` for the repository watches, as GitHub's
    /// ingress records its own; nothing is admitted.
    async fn record(
        &self,
        connection: &AdapterConnection,
        event: &RepositoryEvent,
        event_type: String,
    ) -> Result<Outcome, IngressError> {
        let (kind, repo, external_id) = match event {
            RepositoryEvent::DefaultBranchPushed { repo, head_sha } => {
                (DEFAULT_BRANCH_PUSH, repo, head_sha)
            }
            RepositoryEvent::Changed { repo, action } => (REPOSITORY_CHANGE, repo, action),
        };
        self.connections
            .record_event(
                &connection.id,
                kind,
                &format!("{}/{}", repo.owner(), repo.name()),
                external_id,
            )
            .await
            .map_err(|e| IngressError::NotAdmitted(e.into()))?;
        info!(%event_type, repository = %repo, "Driver webhook recorded");
        Ok(Outcome::Processed { event_type })
    }
}

/// `error` from reading a delivery, permanent when no later attempt can read
/// it: retrying a refused token or a deleted repository only burns the budget.
fn normalize_failure(error: SourceControlError) -> AdapterDeliveryFailure {
    match error {
        SourceControlError::Unauthorized { .. }
        | SourceControlError::RepositoryForbidden { .. }
        | SourceControlError::Unsupported { .. }
        | SourceControlError::UnsupportedVersion { .. }
        | SourceControlError::Decode { .. }
        | SourceControlError::Status { status: 404, .. } => {
            AdapterDeliveryFailure::Permanent(Box::new(error))
        }
        _ => AdapterDeliveryFailure::Retryable(Box::new(error)),
    }
}

/// Executes a [`DRIVER_WEBHOOK`] record: reads it as pull request events
/// through the driver, then delivers each.
pub struct DriverWebhookHandler {
    router: Arc<PullRequestRouter>,
    drivers: Arc<SourceControlDrivers>,
    frontend_url: String,
}

impl DriverWebhookHandler {
    pub fn new(
        router: Arc<PullRequestRouter>,
        drivers: Arc<SourceControlDrivers>,
        frontend_url: String,
    ) -> Self {
        Self {
            router,
            drivers,
            frontend_url,
        }
    }

    async fn run(&self, payload: DriverWebhookPayload) -> Result<(), AdapterDeliveryFailure> {
        let retryable = |e: AdapterError| AdapterDeliveryFailure::Retryable(Box::new(e));
        let Some(connection) = self
            .router
            .adapter_connections
            .by_id_trusted(&payload.connection_id)
            .await
            .map_err(|e| retryable(SharedAdapterError::from(e).into()))?
        else {
            return Err(AdapterDeliveryFailure::Permanent(
                format!("connection {} was deleted", payload.connection_id).into(),
            ));
        };
        let driver = self
            .drivers
            .for_host(payload.provider, &payload.host)
            .await
            .map_err(|e| AdapterDeliveryFailure::Retryable(Box::new(e)))?;
        let Some(events) = driver.events.clone() else {
            return Err(AdapterDeliveryFailure::Permanent(
                format!("{} webhooks are not read", payload.provider).into(),
            ));
        };
        let token = reader_token(&self.router, &connection, &driver, &payload.delivery).await;
        let normalized = events
            .normalize(&payload.delivery, token.as_deref())
            .await
            .map_err(normalize_failure)?;
        for event in normalized {
            self.router
                .deliver(
                    &connection,
                    &event,
                    Some(&payload.delivery.delivery_id),
                    &self.frontend_url,
                )
                .await
                .map_err(retryable)?;
        }
        Ok(())
    }
}

/// A token to read the webhook's repository with: the instance bot's where
/// the connection names one, else the bound Task's run-as user's or owner's.
/// `None` leaves a review's inline comments unread and its id unknown.
async fn reader_token(
    router: &PullRequestRouter,
    connection: &AdapterConnection,
    driver: &SourceControlDriver,
    delivery: &VerifiedDelivery,
) -> Option<String> {
    let full_name = delivery.repository.as_deref().or_else(|| {
        delivery
            .payload
            .pointer("/repository/full_name")
            .and_then(serde_json::Value::as_str)
    })?;
    let (owner, name) = full_name.split_once('/')?;
    let reader = match connection
        .transport_config
        .get(BOT_USER_ID_KEY)
        .and_then(serde_json::Value::as_str)
    {
        Some(bot) => bot.to_string(),
        None => bound_task_reader(router, driver, owner, name, &delivery.payload).await?,
    };
    let repo = SourceControlRepo::new(driver.definition.kind, &driver.host, owner, name);
    match driver.credentials.token(&Actor::of(&reader), &repo).await {
        Ok(token) => Some(token),
        Err(error) => {
            warn!(%error, connection_id = %connection.id, "No token to read this webhook's repository");
            None
        }
    }
}

/// [`task_reader`] of the Task bound to the pull request `payload` names.
async fn bound_task_reader(
    router: &PullRequestRouter,
    driver: &SourceControlDriver,
    owner: &str,
    repo: &str,
    payload: &serde_json::Value,
) -> Option<String> {
    let number = payload
        .pointer("/pull_request/number")
        .or_else(|| payload.pointer("/issue/number"))
        .and_then(serde_json::Value::as_u64)?;
    let subject = PullRequestSubject::from_ref(PullRequestRef {
        provider: driver.definition.kind,
        host: driver.host.clone(),
        owner: owner.to_string(),
        repo: repo.to_string(),
        number,
    });
    let bindings = router
        .task_bindings
        .for_subject(subject.binding_provider(), SUBJECT_KIND, &subject.key())
        .await
        .inspect_err(
            |error| warn!(%error, "Failed to find the Task a webhook's pull request is bound to"),
        )
        .ok()?;
    task_reader(router, &bindings.first()?.task_id).await
}

#[async_trait::async_trait]
impl AdapterDeliveryHandler for DriverWebhookHandler {
    async fn execute(&self, delivery: &AdapterDelivery) -> Result<(), AdapterDeliveryFailure> {
        let payload: DriverWebhookPayload = serde_json::from_value(delivery.payload.clone())
            .map_err(|e| AdapterDeliveryFailure::Permanent(Box::new(e)))?;
        self.run(payload).await
    }
}
