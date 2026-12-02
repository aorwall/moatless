//! HTTP handlers for `moat tasks resize` and `moat tasks resources`.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use tracing::info;

use moatless_api_schemas::sandbox::{
    ResizeCeiling as CeilingBody, ResizeCeilingBound as CeilingBoundBody, ResizeErrorBody,
    ResizeRequest as ResizeRequestBody, ResizeResponse, ResourcesResponse,
    SandboxSize as SandboxSizeBody,
};
use moatless_core::http_auth::OptionalScope;
use moatless_sandbox_runtime::error::SandboxError;
use moatless_workspace_types::workspace::{CeilingBound, EffectiveCeiling};

use super::access::{authorize_task_read, authorize_task_write, require_lifecycle};
use super::state::SandboxApiState;
use crate::lifecycle::{ResizeError, ResizeRequest};
use crate::sizing::{ResourceOverride, SandboxSize};

/// A refused resize carries a [`ResizeErrorBody`]; anything else answers as
/// every sandbox route does.
pub enum ResizeHttpError {
    Refused(StatusCode, Box<ResizeErrorBody>),
    Sandbox(SandboxError),
}

impl From<SandboxError> for ResizeHttpError {
    fn from(value: SandboxError) -> Self {
        Self::Sandbox(value)
    }
}

impl IntoResponse for ResizeHttpError {
    fn into_response(self) -> Response {
        match self {
            Self::Refused(status, body) => (status, Json(*body)).into_response(),
            Self::Sandbox(error) => error.into_response(),
        }
    }
}

impl From<ResizeError> for ResizeHttpError {
    fn from(value: ResizeError) -> Self {
        let refused = |status, code: &str, error: String| {
            Self::Refused(
                status,
                Box::new(ResizeErrorBody {
                    error,
                    code: code.to_string(),
                    field: None,
                    value: None,
                    limit: None,
                    source: None,
                }),
            )
        };
        match value {
            ResizeError::CeilingExceeded(exceeded) => Self::Refused(
                StatusCode::FORBIDDEN,
                Box::new(ResizeErrorBody {
                    error: exceeded.to_string(),
                    code: "ceiling_exceeded".to_string(),
                    field: Some(exceeded.field.to_string()),
                    value: Some(exceeded.value),
                    limit: exceeded.limit,
                    source: exceeded.set_by.map(|s| s.as_str().to_string()),
                }),
            ),
            ResizeError::StorageNotResizable => refused(
                StatusCode::CONFLICT,
                "storage_not_resizable",
                ResizeError::StorageNotResizable.to_string(),
            ),
            ResizeError::Infeasible => refused(
                StatusCode::CONFLICT,
                "infeasible",
                ResizeError::Infeasible.to_string(),
            ),
            ResizeError::ResizePending => refused(
                StatusCode::CONFLICT,
                "resize_pending",
                ResizeError::ResizePending.to_string(),
            ),
            ResizeError::InPlaceUnavailable(reason) => refused(
                StatusCode::CONFLICT,
                "in_place_unavailable",
                reason.to_string(),
            ),
            ResizeError::Lifecycle(error) => Self::Sandbox(error.into()),
        }
    }
}

/// Parse one wire quantity, naming the field in the 400.
fn quantity<T: std::str::FromStr>(
    raw: Option<String>,
    field: &str,
) -> Result<Option<T>, SandboxError>
where
    T::Err: std::fmt::Display,
{
    raw.map(|value| {
        value
            .parse()
            .map_err(|e| SandboxError::BadRequest(format!("{field}: {e}")))
    })
    .transpose()
}

fn size_body(size: SandboxSize) -> SandboxSizeBody {
    SandboxSizeBody {
        cpu_request: size.cpu_request.map(|q| q.to_string()),
        cpu_limit: size.cpu_limit.map(|q| q.to_string()),
        memory_request: size.memory_request.map(|q| q.to_string()),
        memory_limit: size.memory_limit.map(|q| q.to_string()),
        storage: size.storage.map(|q| q.to_string()),
        docker_access: size.docker_access,
    }
}

fn ceiling_body(ceiling: EffectiveCeiling) -> CeilingBody {
    fn bound<T: std::fmt::Display>(bound: Option<CeilingBound<T>>) -> Option<CeilingBoundBody> {
        bound.map(|b| CeilingBoundBody {
            value: b.value.to_string(),
            source: b.source,
        })
    }
    CeilingBody {
        cpu: bound(ceiling.cpu),
        memory: bound(ceiling.memory),
        storage: bound(ceiling.storage),
        docker: bound(ceiling.docker),
    }
}

/// Resize a task's sandbox within its ceiling.
///
/// Applies in place when the pod can take the change. Otherwise it rebuilds
/// the pod when `allowRebuild` is true, which ends the running turn, and
/// refuses with `in_place_unavailable` when it is false.
#[utoipa::path(
    post,
    path = "/api/sandbox/v1/tasks/{task_id}/resize",
    tag = "sandbox",
    params(
        ("task_id" = String, Path, description = "Task identifier")
    ),
    request_body = ResizeRequestBody,
    responses(
        (status = 200, description = "Sandbox resized", body = ResizeResponse),
        (status = 400, description = "Task is Closed, or a quantity does not parse", body = moatless_api_schemas::error::ErrorBody),
        (status = 403, description = "A value is above the ceiling", body = ResizeErrorBody),
        (status = 409, description = "Storage is a PVC, the node cannot fit the size, the change needs a rebuild, the pod keeps a resize it cannot apply yet, or another operation runs", body = ResizeErrorBody),
        (status = 500, description = "Resize failed", body = moatless_api_schemas::error::ErrorBody)
    )
)]
#[tracing::instrument(skip_all, fields(task_id = %task_id))]
pub async fn resize_handler(
    State(state): State<SandboxApiState>,
    OptionalScope(scope): OptionalScope,
    Path(task_id): Path<String>,
    Json(body): Json<ResizeRequestBody>,
) -> Result<Json<ResizeResponse>, ResizeHttpError> {
    authorize_task_write(&state, &scope, &task_id).await?;
    let request = ResizeRequest {
        resources: ResourceOverride {
            cpu: quantity(body.cpu, "cpu")?,
            memory: quantity(body.memory, "memory")?,
            storage: quantity(body.storage, "storage")?,
            docker_access: body.docker,
        },
        allow_rebuild: body.allow_rebuild,
    };
    if request.resources.is_empty() {
        return Err(SandboxError::BadRequest(
            "name at least one of cpu, memory, storage or docker".into(),
        )
        .into());
    }
    let outcome = require_lifecycle(&state)?.resize(&task_id, request).await?;
    info!(task_id = %task_id, method = outcome.method.as_str(), "Resize succeeded");
    Ok(Json(ResizeResponse {
        method: outcome.method.as_str().to_string(),
        current: size_body(outcome.current),
        ceiling: ceiling_body(outcome.ceiling),
    }))
}

/// A task sandbox's size, its Workspace default and its resize ceiling.
#[utoipa::path(
    get,
    path = "/api/sandbox/v1/tasks/{task_id}/resources",
    tag = "sandbox",
    params(
        ("task_id" = String, Path, description = "Task identifier")
    ),
    responses(
        (status = 200, description = "Sandbox resources", body = ResourcesResponse),
        (status = 404, description = "Task not found", body = moatless_api_schemas::error::ErrorBody),
        (status = 500, description = "Internal error", body = moatless_api_schemas::error::ErrorBody)
    )
)]
#[tracing::instrument(skip_all, fields(task_id = %task_id))]
pub async fn resources_handler(
    State(state): State<SandboxApiState>,
    OptionalScope(scope): OptionalScope,
    Path(task_id): Path<String>,
) -> Result<Json<ResourcesResponse>, SandboxError> {
    authorize_task_read(&state, &scope, &task_id).await?;
    let resources = require_lifecycle(&state)?.resources(&task_id).await?;
    Ok(Json(ResourcesResponse {
        current: size_body(resources.current),
        workspace_default: size_body(resources.workspace_default),
        ceiling: ceiling_body(resources.ceiling),
        uses_pvc: resources.uses_pvc,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sizing::CeilingExceeded;
    use moatless_workspace_types::workspace::CeilingSource;

    fn status_and_body(error: ResizeError) -> (StatusCode, Option<ResizeErrorBody>) {
        match ResizeHttpError::from(error) {
            ResizeHttpError::Refused(status, body) => (status, Some(*body)),
            ResizeHttpError::Sandbox(error) => (error.into_response().status(), None),
        }
    }

    #[test]
    fn a_ceiling_refusal_is_a_403_naming_the_source() {
        let (status, body) = status_and_body(ResizeError::CeilingExceeded(CeilingExceeded {
            field: "memory",
            value: "64Gi".into(),
            limit: Some("32Gi".into()),
            set_by: Some(CeilingSource::Deployment),
        }));
        let body = body.expect("refusal body");
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body.code, "ceiling_exceeded");
        assert_eq!(body.source.as_deref(), Some("deployment"));
        assert_eq!(body.limit.as_deref(), Some("32Gi"));
    }

    #[test]
    fn the_other_refusals_are_409s_with_their_code() {
        for (error, code) in [
            (ResizeError::StorageNotResizable, "storage_not_resizable"),
            (ResizeError::Infeasible, "infeasible"),
            (ResizeError::ResizePending, "resize_pending"),
            (
                ResizeError::InPlaceUnavailable("needs a rebuild"),
                "in_place_unavailable",
            ),
        ] {
            let (status, body) = status_and_body(error);
            assert_eq!(status, StatusCode::CONFLICT);
            assert_eq!(body.expect("refusal body").code, code);
        }
    }
}
