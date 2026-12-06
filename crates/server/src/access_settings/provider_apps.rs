//! One listing over every provider that holds deployment-wide app
//! credentials.
//!
//! Forgejo, the one provider in [`SPECS`], is read from Helm's `connections`;
//! a save or remove is refused.

use std::collections::BTreeMap;
use std::sync::Arc;

use moatless_api_schemas::provider_apps::{ProviderAppField, ProviderAppSpec, ProviderAppSummary};
use moatless_identity::adapter_apps::administration::require_admin;
use moatless_identity::forgejo::{ForgejoInstances, RegisteredForgejoInstance, callback_url};
use moatless_types::access_control::ScopeContext;
use moatless_types::source_control::SourceControlProviderKind;

use crate::access_settings::error::AccessSettingsError;

/// Where each provider's apps are read, and the origin its Forgejo redirect
/// URI ([`callback_url`]) is derived from.
///
/// Extracted as `State<ProviderApps>` via the `FromRef` impl in `crate::state`.
pub struct ProviderApps {
    pub forgejo_instances: Arc<ForgejoInstances>,
    pub frontend_url: String,
}

pub const FORGEJO: &str = SourceControlProviderKind::Forgejo.as_str();

/// A [`ProviderAppSpec`] before the deployment's own URLs are filled into it.
struct SpecEntry {
    provider: &'static str,
    display_name: &'static str,
    key_label: &'static str,
    key_description: &'static str,
    fields: &'static [FieldEntry],
}

struct FieldEntry {
    name: &'static str,
    /// The name the provider's own store writes this field under.
    ///
    /// [`rekey`] maps it back to [`FieldEntry::name`] on every read, so a name
    /// [`ProviderAppSummary`] returns is one [`save`] accepts back.
    stored_as: &'static str,
    label: &'static str,
    description: &'static str,
    secret: bool,
    required: bool,
}

/// Forgejo's own entry, named so the read paths that build a Forgejo summary
/// without an adapter row still take its display name and its field names from
/// [`SPECS`].
const FORGEJO_SPEC: SpecEntry = SpecEntry {
    provider: FORGEJO,
    display_name: "Forgejo",
    key_label: "host",
    key_description: "The instance's hostname, as it appears in a repository's clone URL.",
    fields: &[
        FieldEntry {
            name: "clientId",
            stored_as: "client_id",
            label: "Client ID",
            description: "The OAuth2 application's client ID.",
            secret: false,
            required: true,
        },
        FieldEntry {
            name: "clientSecret",
            stored_as: "client_secret",
            label: "Client secret",
            description: "Shown once by Forgejo when the application is created.",
            secret: true,
            required: true,
        },
        FieldEntry {
            name: "caBundle",
            stored_as: "ca_bundle_pem",
            label: "CA bundle",
            description: "PEM certificates to trust for an instance behind a private CA.",
            secret: false,
            required: false,
        },
    ],
};

/// Every provider this endpoint registers.
///
/// GitHub, Slack and Linear are absent deliberately: their apps are declared in
/// Helm's `connections`.
const SPECS: &[SpecEntry] = &[FORGEJO_SPEC];

/// Every provider spec, with this deployment's own callback URLs filled in.
pub fn specs(frontend_url: &str) -> Vec<ProviderAppSpec> {
    SPECS
        .iter()
        .map(|entry| spec_of(entry, frontend_url))
        .collect()
}

fn spec_of(entry: &SpecEntry, frontend_url: &str) -> ProviderAppSpec {
    ProviderAppSpec {
        provider: entry.provider.to_string(),
        display_name: entry.display_name.to_string(),
        key_label: entry.key_label.to_string(),
        key_description: entry.key_description.to_string(),
        callback_url: (entry.provider == FORGEJO).then(|| callback_url(frontend_url)),
        fields: entry
            .fields
            .iter()
            .map(|field| ProviderAppField {
                name: field.name.to_string(),
                label: field.label.to_string(),
                description: field.description.to_string(),
                secret: field.secret,
                required: field.required,
            })
            .collect(),
    }
}

fn entry(provider: &str) -> Option<&'static SpecEntry> {
    SPECS.iter().find(|entry| entry.provider == provider)
}

fn registered(provider: &str) -> Result<&'static SpecEntry, AccessSettingsError> {
    entry(provider).ok_or_else(|| {
        let known = SPECS
            .iter()
            .map(|entry| entry.provider)
            .collect::<Vec<_>>()
            .join(", ");
        AccessSettingsError::NotFound(format!(
            "'{provider}' is not a provider this deployment registers apps for. Known: {known}"
        ))
    })
}

/// `stored` keyed by [`FieldEntry::name`] rather than
/// [`FieldEntry::stored_as`].
///
/// A key no field claims is returned unchanged, so an unpublished stored name
/// still reaches the reader.
fn rekey(entry: &SpecEntry, stored: BTreeMap<String, String>) -> BTreeMap<String, String> {
    stored
        .into_iter()
        .map(
            |(name, value)| match entry.fields.iter().find(|field| field.stored_as == name) {
                Some(field) => (field.name.to_string(), value),
                None => (name, value),
            },
        )
        .collect()
}

/// Every app registered under any provider in [`SPECS`].
pub fn list(
    apps_state: &ProviderApps,
    ctx: &ScopeContext,
) -> Result<Vec<ProviderAppSummary>, AccessSettingsError> {
    require_admin(ctx, "read")?;
    let mut apps = Vec::new();
    for instance in apps_state.forgejo_instances.list() {
        apps.push(forgejo_summary(instance));
    }
    Ok(apps)
}

/// Refused for every provider: each is declared in Helm's `connections`.
pub fn save(
    _apps_state: &ProviderApps,
    ctx: &ScopeContext,
    provider: &str,
    _key: &str,
    _fields: BTreeMap<String, String>,
) -> Result<ProviderAppSummary, AccessSettingsError> {
    require_admin(ctx, "save")?;
    Err(declared(registered(provider)?))
}

/// Refused for every provider, like [`save`].
pub fn remove(
    _apps_state: &ProviderApps,
    ctx: &ScopeContext,
    provider: &str,
    _key: &str,
) -> Result<bool, AccessSettingsError> {
    require_admin(ctx, "delete")?;
    Err(declared(registered(provider)?))
}

fn declared(entry: &SpecEntry) -> AccessSettingsError {
    AccessSettingsError::BadRequest(format!(
        "The {} app is declared in Helm's `connections`; this deployment reads it only from there",
        entry.display_name
    ))
}

/// A Forgejo registration as a summary. `forgejo_instances` returns the column
/// names, so [`rekey`] carries them to the names [`FORGEJO_SPEC`] publishes.
/// The CA bundle is in `config`, since it is not secret and a form that
/// shows it saves it back.
fn forgejo_summary(instance: RegisteredForgejoInstance) -> ProviderAppSummary {
    let mut config = BTreeMap::new();
    if let Some(client_id) = instance.client_id {
        config.insert("client_id".to_string(), client_id);
    }
    if let Some(pem) = instance.ca_bundle_pem {
        config.insert("ca_bundle_pem".to_string(), pem);
    }
    ProviderAppSummary {
        provider: FORGEJO.to_string(),
        key: instance.host,
        display_name: FORGEJO_SPEC.display_name.to_string(),
        config: rekey(&FORGEJO_SPEC, config),
        // `forgejo_instances` stores no digest of the client secret.
        secret_fingerprints: BTreeMap::new(),
        updated_at: instance.updated_at.to_rfc3339(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    fn spec_for(provider: &str) -> ProviderAppSpec {
        let entry = registered(provider).expect("a registered provider");
        spec_of(entry, "https://app.example")
    }

    #[test]
    fn a_stored_value_reads_back_under_the_name_the_spec_publishes() {
        // A summary a client cannot feed back to `save` is a form it cannot
        // pre-fill, so every stored name maps onto a field the spec names.
        for entry in SPECS {
            let stored = entry
                .fields
                .iter()
                .map(|field| (field.stored_as.to_string(), "kept".to_string()))
                .collect();
            let read = rekey(entry, stored);
            let spec = spec_for(entry.provider);
            for name in read.keys() {
                assert!(
                    spec.field(name).is_some(),
                    "{} returns '{name}', which is not one of its fields",
                    entry.provider
                );
            }
            assert_eq!(read.len(), entry.fields.len(), "{}", entry.provider);
        }

        let summary = forgejo_summary(RegisteredForgejoInstance {
            host: "git.acme.dev".to_string(),
            client_id: Some("Iv1.abc".to_string()),
            ca_bundle_pem: Some("pem".to_string()),
            updated_at: Utc::now(),
        });
        assert_eq!(summary.config.get("clientId"), Some(&"Iv1.abc".to_string()));
        assert_eq!(summary.config.get("caBundle"), Some(&"pem".to_string()));
    }
}
