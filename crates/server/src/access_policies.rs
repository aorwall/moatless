//! `GET /api/v1/access-policies/{name}`: each lever of one Access policy and
//! the policy it came from, for `moat policy explain`. Admin only, since a
//! policy lists the services and profiles its holders reach.

use std::sync::Arc;

use axum::Json;
use axum::extract::{FromRef, Path, State};
use axum::http::StatusCode;
use moatless_core::access_policies::AccessPolicies;
use moatless_core::http_auth::{AuthUser, UserTokenVerifier};
use serde::Serialize;
use utoipa::OpenApi;
use utoipa_axum::{router::OpenApiRouter, routes};

/// One lever of an explained policy.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, utoipa::ToSchema)]
pub struct PolicyLever {
    /// The lever's path, as Helm writes it: `profiles`, `delegate.depth`.
    pub lever: String,
    pub value: String,
    /// The policy that set it, or `unset: narrowest` / `unset: unrestricted`.
    pub source: String,
}

/// Response of `GET /api/v1/access-policies/{name}`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, utoipa::ToSchema)]
pub struct PolicyExplanation {
    pub name: String,
    /// `sealed` when every profile the policy allows is Sealed, `trusted`
    /// when none is; absent when it mixes them or allows none.
    pub isolation: Option<String>,
    pub levers: Vec<PolicyLever>,
}

/// GET /api/v1/access-policies/{name}
#[utoipa::path(
    get,
    path = "/api/v1/access-policies/{name}",
    params(("name" = String, Path, description = "A policy name, declared or compatibility")),
    responses(
        (status = 200, description = "Each lever and where it came from", body = PolicyExplanation),
        (status = 403, description = "Admin only"),
        (status = 404, description = "No policy has this name"),
    ),
    tag = "access-policies",
)]
pub async fn explain_policy(
    State(policies): State<Arc<AccessPolicies>>,
    auth: AuthUser,
    Path(name): Path<String>,
) -> Result<Json<PolicyExplanation>, StatusCode> {
    if !auth.scope_context().is_admin {
        return Err(StatusCode::FORBIDDEN);
    }
    let rows = policies.explain(&name).ok_or(StatusCode::NOT_FOUND)?;
    let isolation = policies.isolation(&name).map(|i| i.as_str().to_string());
    Ok(Json(PolicyExplanation {
        name,
        isolation,
        levers: rows
            .into_iter()
            .map(|row| PolicyLever {
                lever: row.lever.to_string(),
                value: row.value,
                source: row.source,
            })
            .collect(),
    }))
}

#[derive(OpenApi)]
#[openapi(
    paths(explain_policy),
    components(schemas(PolicyExplanation, PolicyLever))
)]
pub struct AccessPoliciesApiDoc;

pub fn access_policies_router<S>(state: S) -> (axum::Router, utoipa::openapi::OpenApi)
where
    S: Clone + Send + Sync + 'static,
    Arc<AccessPolicies>: FromRef<S>,
    Arc<dyn UserTokenVerifier>: FromRef<S>,
{
    OpenApiRouter::with_openapi(AccessPoliciesApiDoc::openapi())
        .routes(routes!(explain_policy))
        .with_state(state)
        .split_for_parts()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caller(role: &str) -> AuthUser {
        AuthUser {
            user_id: uuid::Uuid::nil(),
            login: "someone".into(),
            role: Some(role.into()),
            provider: None,
            task_id: None,
            sandbox_id: None,
            is_agent_context: false,
            clearance: moatless_types::access_control::Clearance::Unnarrowed,
        }
    }

    #[tokio::test]
    async fn a_policy_explains_every_lever_and_an_unknown_name_is_not_found() {
        let policies = Arc::new(AccessPolicies::default());
        let explain = |name: &str| {
            explain_policy(
                State(policies.clone()),
                caller("admin"),
                Path(name.to_string()),
            )
        };
        let Json(found) = explain("compatibility:role:user")
            .await
            .expect("the role policy is always defined");
        let read = found.levers.iter().find(|l| l.lever == "feedback.handle");
        assert_eq!(read.map(|l| l.source.as_str()), Some("unset: unrestricted"));

        let missing = explain("member").await;
        assert_eq!(missing.err(), Some(StatusCode::NOT_FOUND));
    }

    #[tokio::test]
    async fn only_an_admin_may_explain_a_policy() {
        let refused = explain_policy(
            State(Arc::new(AccessPolicies::default())),
            caller("user"),
            Path("compatibility:role:user".to_string()),
        )
        .await;
        assert_eq!(refused.err(), Some(StatusCode::FORBIDDEN));
    }
}
