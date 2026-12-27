//! Deployment feature-flag configuration.

use crate::env_reader::EnvReader;

/// Immutable snapshot of the deployment's reusable feature flags.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FeatureFlags {
    pub gitlab_enabled: bool,
    pub workspace_settings: bool,
}

impl FeatureFlags {
    /// Read every feature flag once through `env`.
    pub(crate) fn read(env: &EnvReader) -> Self {
        let default = Self::default();
        Self {
            gitlab_enabled: env.flag("FF_GITLAB_ENABLED", default.gitlab_enabled),
            workspace_settings: env.flag("FF_WORKSPACE_SETTINGS", default.workspace_settings),
        }
    }
}

impl Default for FeatureFlags {
    fn default() -> Self {
        Self {
            gitlab_enabled: false,
            workspace_settings: true,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    #[test]
    fn defaults_match_the_deployment_contract() {
        assert_eq!(
            FeatureFlags::default(),
            FeatureFlags {
                gitlab_enabled: false,
                workspace_settings: true,
            }
        );
    }

    #[test]
    fn parses_configured_values_without_changing_the_process_environment() {
        let values = HashMap::from([
            ("FF_GITLAB_ENABLED", "true"),
            ("FF_WORKSPACE_SETTINGS", "false"),
        ]);

        let flags = FeatureFlags::read(&EnvReader::new(move |name: &str| {
            values.get(name).map(ToString::to_string)
        }));

        assert_eq!(
            flags,
            FeatureFlags {
                gitlab_enabled: true,
                workspace_settings: false,
            }
        );
    }
}
