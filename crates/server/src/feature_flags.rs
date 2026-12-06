//! Feature-flag HTTP presentation and OpenAPI registration.

use axum::{Json, extract::State};
use moatless_core::feature_flags::FeatureFlags;
use serde::Serialize;
use utoipa::OpenApi;
use utoipa_axum::{router::OpenApiRouter, routes};

/// Response shape for GET /api/v1/feature-flags.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, utoipa::ToSchema)]
pub struct FeatureFlagsResponse {
    pub gitlab_enabled: bool,
    /// Whether Helm's `connections` declares a Forgejo instance.
    pub forgejo_enabled: bool,
    /// Whether a T3 project's settings page edits the Workspace behind it.
    ///
    /// On, the page gains the Workspace description, repositories, image and
    /// defaults, and drops `defaultThreadEnvMode`, auto-pull, and agent browser
    /// access.
    pub workspace_settings: bool,
    /// Whether the settings dialog offers to pair a device.
    ///
    /// Not an `FF_*` variable of its own: pairing is the bootstrap half of the
    /// T3 compatibility routes, so it reports whether those routes are mounted.
    pub device_pairing: bool,
}

impl FeatureFlagsResponse {
    fn new(flags: FeatureFlags, forgejo_declared: bool, device_pairing: bool) -> Self {
        Self {
            gitlab_enabled: flags.gitlab_enabled,
            forgejo_enabled: forgejo_declared,
            workspace_settings: flags.workspace_settings,
            device_pairing,
        }
    }
}

/// GET /api/v1/feature-flags
///
/// Returns all feature flags and their current values, controlled by `FF_*`
/// environment variables and, for `forgejo_enabled`, by `connections`.
#[utoipa::path(
    get,
    path = "/api/v1/feature-flags",
    responses(
        (status = 200, description = "Feature flags", body = FeatureFlagsResponse),
    ),
    tag = "feature-flags",
)]
pub async fn get_feature_flags(
    State(response): State<FeatureFlagsResponse>,
) -> Json<FeatureFlagsResponse> {
    Json(response)
}

#[derive(OpenApi)]
#[openapi(paths(get_feature_flags), components(schemas(FeatureFlagsResponse)))]
pub struct FeatureFlagsApiDoc;

/// Build the feature-flags router from the deployment snapshot and
/// capabilities.
pub fn feature_flags_router(
    flags: FeatureFlags,
    forgejo_declared: bool,
    device_pairing: bool,
) -> (axum::Router, utoipa::openapi::OpenApi) {
    let response = FeatureFlagsResponse::new(flags, forgejo_declared, device_pairing);
    OpenApiRouter::with_openapi(FeatureFlagsApiDoc::openapi())
        .routes(routes!(get_feature_flags))
        .with_state(response)
        .split_for_parts()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flags() -> FeatureFlags {
        FeatureFlags {
            gitlab_enabled: true,
            workspace_settings: true,
        }
    }

    #[test]
    fn response_contains_the_snapshot() {
        let response = FeatureFlagsResponse::new(flags(), true, false);

        assert_eq!(
            response,
            FeatureFlagsResponse {
                gitlab_enabled: true,
                forgejo_enabled: true,
                workspace_settings: true,
                device_pairing: false,
            }
        );
    }

    #[test]
    fn response_reports_mounted_device_pairing() {
        let response = FeatureFlagsResponse::new(flags(), true, true);

        assert!(response.device_pairing);
    }
}
