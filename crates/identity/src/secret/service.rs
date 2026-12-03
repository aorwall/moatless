//! Secret validation, access checks, encryption, and resolution.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use aes_gcm::aead::{Aead, Payload};
use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
use base64::Engine;

use super::audit::SecretAudit;
use super::binding::{
    normalize_allowed_hosts, normalize_allowed_methods, normalize_allowed_paths, validate_binding,
    validate_hosts_for_kind,
};
use super::dao::{SecretDao, SecretInsert, SecretReplace};
use super::error::SecretError;
use super::models::{EncryptedSecretValue, SecretRecord};
use super::schemas::{PatchSecretRequest, PutSecretRequest, SecretMetadataResponse};
use super::write_checks::{
    refuse_kind_change_out_of_internal, refuse_proxied_credential_value, refuse_proxied_hosts,
};
use moatless_core::secret_keys::{is_reserved_key, is_valid_secret_key};
use moatless_ports::identity::SecretValue;
use moatless_types::access_control::AccessControlError;
use moatless_types::access_control::resolve_scope_for_create;
use moatless_types::access_control::{Scope, ScopeContext};
use moatless_types::secret::SecretKind;
use moatless_types::secret::SecretsConfig;

const ENCRYPTION_VERSION: i32 = 1;
const NONCE_LEN: usize = 12;
const DATA_KEY_LEN: usize = 32;

pub trait SecretCipher: Send + Sync {
    fn encrypt(
        &self,
        secret_id: &str,
        plaintext: &str,
    ) -> Result<EncryptedSecretValue, SecretError>;

    /// Decrypt an envelope-encrypted value that is not a `secrets` row.
    ///
    /// `aad` is the owning record's id, encrypted as additional authenticated
    /// data so ciphertext cannot move between records — e.g. a GitHub App's
    /// signing key, stored on the App record but sharing this scheme.
    fn decrypt_value(&self, aad: &str, value: &EncryptedSecretValue)
    -> Result<String, SecretError>;

    fn decrypt(&self, record: &SecretRecord) -> Result<String, SecretError>;
}

/// Local envelope cipher backed by a bootstrap master key.
///
/// A data key is generated per secret and encrypted by the master key, keeping
/// the database ciphertext-only while leaving room to swap in AWS KMS without
/// changing the DAO/API shape.
pub struct LocalEnvelopeSecretCipher {
    master_key: [u8; DATA_KEY_LEN],
    kms_key_id: String,
}

impl LocalEnvelopeSecretCipher {
    pub fn from_config(config: &SecretsConfig) -> Option<Arc<dyn SecretCipher>> {
        let raw = config.encryption_key.as_deref()?;
        let Some(master_key) = parse_master_key(raw) else {
            tracing::warn!("SECRETS_ENCRYPTION_KEY must be base64 or raw 32 bytes");
            return None;
        };
        let kms_key_id = config
            .kms_key_id
            .clone()
            .unwrap_or_else(|| "local:SECRETS_ENCRYPTION_KEY".to_string());
        Some(Arc::new(Self {
            master_key,
            kms_key_id,
        }))
    }
}

impl SecretCipher for LocalEnvelopeSecretCipher {
    fn encrypt(
        &self,
        secret_id: &str,
        plaintext: &str,
    ) -> Result<EncryptedSecretValue, SecretError> {
        let data_key: [u8; DATA_KEY_LEN] = rand::random();
        let value_nonce: [u8; NONCE_LEN] = rand::random();
        let key_nonce: [u8; NONCE_LEN] = rand::random();

        let value_cipher =
            Aes256Gcm::new_from_slice(&data_key).map_err(|_| SecretError::EncryptionFailed)?;
        let value_ciphertext = value_cipher
            .encrypt(
                &Nonce::try_from(&value_nonce[..]).map_err(|_| SecretError::EncryptionFailed)?,
                Payload {
                    msg: plaintext.as_bytes(),
                    aad: secret_id.as_bytes(),
                },
            )
            .map_err(|_| SecretError::EncryptionFailed)?;

        let key_cipher = Aes256Gcm::new_from_slice(&self.master_key)
            .map_err(|_| SecretError::EncryptionFailed)?;
        let encrypted_key_body = key_cipher
            .encrypt(
                &Nonce::try_from(&key_nonce[..]).map_err(|_| SecretError::EncryptionFailed)?,
                Payload {
                    msg: &data_key,
                    aad: b"moatless-secret-data-key-v1",
                },
            )
            .map_err(|_| SecretError::EncryptionFailed)?;
        let mut encrypted_data_key = Vec::with_capacity(NONCE_LEN + encrypted_key_body.len());
        encrypted_data_key.extend_from_slice(&key_nonce);
        encrypted_data_key.extend_from_slice(&encrypted_key_body);

        Ok(EncryptedSecretValue {
            value_ciphertext,
            encryption_nonce: value_nonce.to_vec(),
            encrypted_data_key,
            kms_key_id: self.kms_key_id.clone(),
            encryption_version: ENCRYPTION_VERSION,
        })
    }

    fn decrypt(&self, record: &SecretRecord) -> Result<String, SecretError> {
        let (Some(value_ciphertext), Some(encryption_nonce), Some(encrypted_data_key)) = (
            record.value_ciphertext.clone(),
            record.encryption_nonce.clone(),
            record.encrypted_data_key.clone(),
        ) else {
            return Err(SecretError::DecryptionFailed);
        };
        self.decrypt_value(
            &record.id,
            &EncryptedSecretValue {
                value_ciphertext,
                encryption_nonce,
                encrypted_data_key,
                kms_key_id: record.kms_key_id.clone().unwrap_or_default(),
                encryption_version: record.encryption_version,
            },
        )
    }

    fn decrypt_value(
        &self,
        aad: &str,
        value: &EncryptedSecretValue,
    ) -> Result<String, SecretError> {
        if value.encryption_version != ENCRYPTION_VERSION {
            return Err(SecretError::DecryptionFailed);
        }

        let encrypted_data_key = value.encrypted_data_key.as_slice();
        if encrypted_data_key.len() <= NONCE_LEN {
            return Err(SecretError::DecryptionFailed);
        }
        let (key_nonce, encrypted_key_body) = encrypted_data_key.split_at(NONCE_LEN);

        let key_cipher = Aes256Gcm::new_from_slice(&self.master_key)
            .map_err(|_| SecretError::DecryptionFailed)?;
        let data_key = key_cipher
            .decrypt(
                &Nonce::try_from(key_nonce).map_err(|_| SecretError::DecryptionFailed)?,
                Payload {
                    msg: encrypted_key_body,
                    aad: b"moatless-secret-data-key-v1",
                },
            )
            .map_err(|_| SecretError::DecryptionFailed)?;

        let value_cipher =
            Aes256Gcm::new_from_slice(&data_key).map_err(|_| SecretError::DecryptionFailed)?;
        let plaintext = value_cipher
            .decrypt(
                &Nonce::try_from(value.encryption_nonce.as_slice())
                    .map_err(|_| SecretError::DecryptionFailed)?,
                Payload {
                    msg: value.value_ciphertext.as_slice(),
                    aad: aad.as_bytes(),
                },
            )
            .map_err(|_| SecretError::DecryptionFailed)?;

        String::from_utf8(plaintext).map_err(|_| SecretError::DecryptionFailed)
    }
}

fn parse_master_key(raw: &str) -> Option<[u8; DATA_KEY_LEN]> {
    let decoded = base64::engine::general_purpose::STANDARD.decode(raw).ok();
    let bytes = decoded
        .as_deref()
        .filter(|bytes| bytes.len() == DATA_KEY_LEN)
        .unwrap_or(raw.as_bytes());
    if bytes.len() != DATA_KEY_LEN {
        return None;
    }
    let mut key = [0_u8; DATA_KEY_LEN];
    key.copy_from_slice(bytes);
    Some(key)
}

/// Who writes a secret. Only a person may bind hosts, so a prompt injection
/// cannot point a network secret at a host it controls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretWriter {
    /// A person, or a backend workflow acting for one.
    Person,
    /// A sandbox-issued token (`AuthUser::is_agent_context`).
    Agent,
}

impl SecretWriter {
    pub fn of(auth: &moatless_core::http_auth::AuthUser) -> Self {
        if auth.is_agent_context {
            Self::Agent
        } else {
            Self::Person
        }
    }
}

#[derive(Clone)]
pub struct SecretService {
    secrets: Arc<dyn SecretDao>,
    audits: Arc<SecretAudit>,
    cipher: Option<Arc<dyn SecretCipher>>,
}

impl SecretService {
    pub(crate) fn new(
        secrets: Arc<dyn SecretDao>,
        audits: Arc<SecretAudit>,
        cipher: Option<Arc<dyn SecretCipher>>,
    ) -> Self {
        Self {
            secrets,
            audits,
            cipher,
        }
    }

    pub async fn list_metadata(
        &self,
        ctx: &ScopeContext,
        scope_filter: Option<Scope>,
    ) -> Result<Vec<SecretMetadataResponse>, SecretError> {
        let records = self
            .secrets
            .list(ctx, scope_filter.map(Scope::as_str))
            .await?;
        records
            .into_iter()
            // `provider_token` secrets are owned by the git-host access flow
            // (which validates them against the provider) and are not editable
            // as generic secrets.
            .filter(|record| record.kind != SecretKind::ProviderToken.as_str())
            .map(SecretMetadataResponse::try_from)
            .collect::<Result<Vec<_>, _>>()
            .map_err(SecretError::Internal)
    }

    /// Every secret key `ctx` may see, of any kind. Backs the `SecretCatalog`
    /// seam, which reports which credentials exist without decrypting one.
    pub(crate) async fn visible_keys(
        &self,
        ctx: &ScopeContext,
    ) -> Result<Vec<String>, SecretError> {
        let records = self.secrets.list(ctx, None).await?;
        Ok(records.into_iter().map(|record| record.key).collect())
    }

    pub async fn get_metadata(
        &self,
        ctx: &ScopeContext,
        id: &str,
    ) -> Result<SecretMetadataResponse, SecretError> {
        let record = self
            .secrets
            .find_by_id(id, ctx)
            .await?
            .ok_or_else(|| SecretError::NotFound(id.to_string()))?;
        SecretMetadataResponse::try_from(record).map_err(SecretError::Internal)
    }

    pub async fn put_secret(
        &self,
        ctx: &ScopeContext,
        actor_id: &str,
        writer: SecretWriter,
        req: PutSecretRequest,
    ) -> Result<SecretMetadataResponse, SecretError> {
        let resolved =
            resolve_scope_for_create(ctx, req.scope).map_err(map_access_control_error)?;
        validate_secret_shape(&req.key, req.value.as_ref(), req.external_ref.as_ref())?;
        refuse_proxied_credential_value(req.kind, &req.key, req.value.as_deref())?;
        let requested_hosts = req
            .allowed_hosts
            .as_deref()
            .map(normalize_allowed_hosts)
            .transpose()?;
        refuse_proxied_hosts(requested_hosts.as_deref())?;
        let requested_methods = req
            .allowed_methods
            .as_deref()
            .map(normalize_allowed_methods)
            .transpose()?;
        let requested_paths = req
            .allowed_paths
            .as_deref()
            .map(normalize_allowed_paths)
            .transpose()?;

        let existing = self
            .secrets
            .find_by_key(
                resolved.scope.as_str(),
                resolved.owner_user_id.as_deref(),
                &req.key,
            )
            .await?;
        let id = existing
            .as_ref()
            .map_or_else(|| uuid::Uuid::new_v4().to_string(), |e| e.id.clone());
        let is_update = existing.is_some();
        let action = if is_update { "update" } else { "create" };
        let allowed_hosts = requested_hosts
            .clone()
            .or_else(|| existing.as_ref().map(|e| e.allowed_hosts.clone()))
            .unwrap_or_default();
        let allowed_methods = requested_methods
            .clone()
            .or_else(|| existing.as_ref().map(|e| e.allowed_methods.clone()))
            .unwrap_or_default();
        let allowed_paths = requested_paths
            .clone()
            .or_else(|| existing.as_ref().map(|e| e.allowed_paths.clone()))
            .unwrap_or_default();
        validate_hosts_for_kind(req.kind, &allowed_hosts)?;
        let binds = [&requested_hosts, &requested_methods, &requested_paths]
            .into_iter()
            .any(|requested| requested.as_ref().is_some_and(|r| !r.is_empty()));
        if let Some(reason) =
            agent_write_refusal(writer, resolved.scope.as_str(), binds, existing.as_ref())
        {
            self.audits
                .record_secret_key(
                    existing.as_ref().map(|e| e.id.as_str()),
                    actor_id,
                    action,
                    resolved.scope.as_str(),
                    resolved.owner_user_id.as_deref(),
                    &req.key,
                    "denied",
                )
                .await?;
            return Err(SecretError::Forbidden(reason.to_string()));
        }
        validate_binding(&allowed_hosts, &allowed_methods, &allowed_paths)?;

        let storage =
            self.prepare_storage(&id, req.value.as_deref(), req.external_ref.as_deref())?;

        let record = if is_update {
            self.secrets
                .replace(
                    SecretReplace {
                        id: &id,
                        kind: req.kind.as_str(),
                        provider: req.provider.as_deref(),
                        value_ciphertext: storage.value_ciphertext.as_deref(),
                        encryption_nonce: storage.encryption_nonce.as_deref(),
                        encrypted_data_key: storage.encrypted_data_key.as_deref(),
                        external_ref: storage.external_ref.as_deref(),
                        kms_key_id: storage.kms_key_id.as_deref(),
                        encryption_version: storage.encryption_version,
                        // Setting a fresh value re-enables a disabled secret.
                        enabled: Some(true),
                        allowed_hosts: &allowed_hosts,
                        allowed_methods: &allowed_methods,
                        allowed_paths: &allowed_paths,
                        actor_id,
                    },
                    ctx,
                )
                .await?
                .ok_or_else(|| SecretError::NotFound(id.clone()))?
        } else {
            self.secrets
                .insert(SecretInsert {
                    id: &id,
                    scope: resolved.scope.as_str(),
                    owner_user_id: resolved.owner_user_id.as_deref(),
                    key: &req.key,
                    kind: req.kind.as_str(),
                    provider: req.provider.as_deref(),
                    value_ciphertext: storage.value_ciphertext.as_deref(),
                    encryption_nonce: storage.encryption_nonce.as_deref(),
                    encrypted_data_key: storage.encrypted_data_key.as_deref(),
                    external_ref: storage.external_ref.as_deref(),
                    kms_key_id: storage.kms_key_id.as_deref(),
                    encryption_version: storage.encryption_version,
                    allowed_hosts: &allowed_hosts,
                    allowed_methods: &allowed_methods,
                    allowed_paths: &allowed_paths,
                    actor_id,
                })
                .await?
        };

        self.audit(Some(&record.id), actor_id, action, &record, "success")
            .await?;

        SecretMetadataResponse::try_from(record).map_err(SecretError::Internal)
    }

    pub async fn patch_secret(
        &self,
        ctx: &ScopeContext,
        actor_id: &str,
        writer: SecretWriter,
        id: &str,
        req: PatchSecretRequest,
    ) -> Result<SecretMetadataResponse, SecretError> {
        let existing = self
            .secrets
            .find_by_id(id, ctx)
            .await?
            .ok_or_else(|| SecretError::NotFound(id.to_string()))?;

        let existing_kind =
            SecretKind::try_from(existing.kind.as_str()).map_err(SecretError::Internal)?;
        let kind = req.kind.unwrap_or(existing_kind);
        let provider = req.provider.or(existing.provider.clone());
        validate_secret_shape(&existing.key, req.value.as_ref(), req.external_ref.as_ref())?;
        refuse_kind_change_out_of_internal(existing_kind, kind, req.value.as_deref())?;
        refuse_proxied_credential_value(kind, &existing.key, req.value.as_deref())?;
        let requested_hosts = req
            .allowed_hosts
            .as_deref()
            .map(normalize_allowed_hosts)
            .transpose()?;
        refuse_proxied_hosts(requested_hosts.as_deref())?;
        let allowed_hosts = requested_hosts
            .clone()
            .unwrap_or_else(|| existing.allowed_hosts.clone());
        let requested_methods = req
            .allowed_methods
            .as_deref()
            .map(normalize_allowed_methods)
            .transpose()?;
        let requested_paths = req
            .allowed_paths
            .as_deref()
            .map(normalize_allowed_paths)
            .transpose()?;
        let allowed_methods = requested_methods
            .clone()
            .unwrap_or_else(|| existing.allowed_methods.clone());
        let allowed_paths = requested_paths
            .clone()
            .unwrap_or_else(|| existing.allowed_paths.clone());
        validate_hosts_for_kind(kind, &allowed_hosts)?;
        let binds = [&requested_hosts, &requested_methods, &requested_paths]
            .into_iter()
            .any(|requested| requested.as_ref().is_some_and(|r| !r.is_empty()));
        let action = match req.enabled {
            Some(true) => "enable",
            Some(false) => "disable",
            None => "update",
        };
        if let Some(reason) = agent_write_refusal(writer, &existing.scope, binds, Some(&existing)) {
            self.audit(Some(&existing.id), actor_id, action, &existing, "denied")
                .await?;
            return Err(SecretError::Forbidden(reason.to_string()));
        }
        validate_binding(&allowed_hosts, &allowed_methods, &allowed_paths)?;

        let storage = if req.value.is_some() || req.external_ref.is_some() {
            self.prepare_storage(
                &existing.id,
                req.value.as_deref(),
                req.external_ref.as_deref(),
            )?
        } else {
            ExistingStorage::from_record(&existing)
        };

        let record = self
            .secrets
            .replace(
                SecretReplace {
                    id: &existing.id,
                    kind: kind.as_str(),
                    provider: provider.as_deref(),
                    value_ciphertext: storage.value_ciphertext.as_deref(),
                    encryption_nonce: storage.encryption_nonce.as_deref(),
                    encrypted_data_key: storage.encrypted_data_key.as_deref(),
                    external_ref: storage.external_ref.as_deref(),
                    kms_key_id: storage.kms_key_id.as_deref(),
                    encryption_version: storage.encryption_version,
                    enabled: req.enabled,
                    allowed_hosts: &allowed_hosts,
                    allowed_methods: &allowed_methods,
                    allowed_paths: &allowed_paths,
                    actor_id,
                },
                ctx,
            )
            .await?
            .ok_or_else(|| SecretError::NotFound(id.to_string()))?;

        self.audit(Some(&record.id), actor_id, action, &record, "success")
            .await?;
        SecretMetadataResponse::try_from(record).map_err(SecretError::Internal)
    }

    pub async fn delete_secret(
        &self,
        ctx: &ScopeContext,
        actor_id: &str,
        writer: SecretWriter,
        id: &str,
    ) -> Result<(), SecretError> {
        // Read first (with access filter) so we can audit the key/scope before deleting.
        let record = self
            .secrets
            .find_by_id(id, ctx)
            .await?
            .ok_or_else(|| SecretError::NotFound(id.to_string()))?;
        if let Some(reason) = agent_write_refusal(writer, &record.scope, false, Some(&record)) {
            self.audit(Some(id), actor_id, "delete", &record, "denied")
                .await?;
            return Err(SecretError::Forbidden(reason.to_string()));
        }
        if !self.secrets.delete(id, ctx).await? {
            return Err(SecretError::NotFound(id.to_string()));
        }
        self.audit(Some(id), actor_id, "delete", &record, "success")
            .await
    }

    /// Resolve a single user-scoped secret for an already-authorized
    /// internal workflow.
    ///
    /// Unlike [`resolve_one`](Self::resolve_one), this
    /// writes no audit event, so it's cheap for settings/preflight paths;
    /// `kind` filters the record, else `Ok(None)` when absent/disabled.
    pub async fn resolve_user_secret(
        &self,
        actor_id: &str,
        key: &str,
        kind: Option<SecretKind>,
    ) -> Result<Option<String>, SecretError> {
        self.resolve_scope_secret(Scope::User, Some(actor_id), key, kind)
            .await
    }

    /// Read one secret at an explicit scope. Backs [`resolve_user_secret`] and
    /// the global reads behind an org-wide provider token.
    ///
    /// Access is not re-checked: callers reach this only after the scope walk
    /// itself authorized them. Use [`Self::get_metadata`] for actor-driven
    /// reads.
    pub async fn resolve_scope_secret(
        &self,
        scope: Scope,
        owner_user_id: Option<&str>,
        key: &str,
        kind: Option<SecretKind>,
    ) -> Result<Option<String>, SecretError> {
        let Some(record) = self
            .secrets
            .find_by_key(scope.as_str(), owner_user_id, key)
            .await?
        else {
            return Ok(None);
        };
        if !record.enabled {
            return Ok(None);
        }
        if let Some(kind) = kind
            && record.kind != kind.as_str()
        {
            return Ok(None);
        }
        let value = self.decrypt_record(&record)?;
        self.secrets.mark_used(&record.id).await?;
        Ok(Some(value))
    }

    /// Existence + kind probe with no decrypt and no `mark_used` write.
    ///
    /// `/me` runs on every page load and only needs to know a `secret_ref`
    /// row's target still exists; decrypting and stamping `last_used_at` there
    /// would cost an AES round and a write per request.
    pub async fn secret_exists(
        &self,
        scope: Scope,
        owner_user_id: Option<&str>,
        key: &str,
        kind: Option<SecretKind>,
    ) -> Result<bool, SecretError> {
        let Some(record) = self
            .secrets
            .find_by_key(scope.as_str(), owner_user_id, key)
            .await?
        else {
            return Ok(false);
        };
        Ok(record.enabled && kind.is_none_or(|kind| record.kind == kind.as_str()))
    }

    /// Delete a user-scoped secret by key for an already-authorized internal
    /// workflow.
    ///
    /// `kind` guards against removing a user-managed secret that shares this
    /// key with different bookkeeping. Returns whether a row was removed.
    pub async fn delete_user_secret(
        &self,
        actor_id: &str,
        key: &str,
        kind: Option<SecretKind>,
    ) -> Result<bool, SecretError> {
        let Some(record) = self
            .secrets
            .find_by_key(Scope::User.as_str(), Some(actor_id), key)
            .await?
        else {
            return Ok(false);
        };
        if kind.is_some_and(|kind| record.kind != kind.as_str()) {
            return Ok(false);
        }
        // System bookkeeping: delete the record using a system context.
        #[expect(
            clippy::disallowed_methods,
            reason = "the caller already authorized the deletion"
        )]
        let sys_ctx = ScopeContext::system();
        let removed = self.secrets.delete(&record.id, &sys_ctx).await?;
        if removed {
            self.audit(Some(&record.id), actor_id, "delete", &record, "success")
                .await?;
        }
        Ok(removed)
    }

    /// The record that answers each key for `actor_id`, user scope before
    /// global. Disabled, `internal` and reserved records never answer, so the
    /// next scope down fills their key.
    async fn winning_records(&self, actor_id: &str) -> Result<Vec<SecretRecord>, SecretError> {
        #[expect(
            clippy::disallowed_methods,
            reason = "the caller already authorized the resolution"
        )]
        let sys_ctx = ScopeContext::system();
        let mut seen = HashSet::new();
        let mut winners = Vec::new();
        for (scope, owner) in [(Scope::User, Some(actor_id)), (Scope::Global, None)] {
            for record in self.secrets.list(&sys_ctx, Some(scope.as_str())).await? {
                if scope == Scope::User && record.owner_user_id.as_deref() != owner {
                    continue;
                }
                if !record.enabled
                    || is_reserved_key(&record.key)
                    || record.kind == SecretKind::Internal.as_str()
                {
                    continue;
                }
                if seen.insert(record.key.clone()) {
                    winners.push(record);
                }
            }
        }
        Ok(winners)
    }

    /// Resolve accessible secrets into an env-var map with `user > global`
    /// precedence. A network secret is left out, and its key is not filled
    /// from a lower scope: its value must not reach a pod.
    pub async fn resolve_accessible_plaintext(
        &self,
        actor_id: &str,
    ) -> Result<HashMap<String, String>, SecretError> {
        let mut credentials = HashMap::new();
        for record in self.winning_records(actor_id).await? {
            if record.is_network() {
                continue;
            }
            let value = match self.decrypt_record(&record) {
                Ok(value) => value,
                Err(SecretError::ExternalRefUnsupported(ref external_ref)) => {
                    tracing::warn!(
                        secret_id = %record.id,
                        external_ref = %external_ref,
                        "Skipping unsupported external secret reference"
                    );
                    continue;
                }
                Err(e) => return Err(e),
            };
            self.secrets.mark_used(&record.id).await?;
            self.audit(Some(&record.id), actor_id, "resolve", &record, "success")
                .await?;
            credentials.insert(record.key, value);
        }
        Ok(credentials)
    }

    /// The keys of the network secrets that answer for `actor_id`, with their
    /// hosts. Reads metadata only.
    pub async fn network_keys(
        &self,
        actor_id: &str,
    ) -> Result<Vec<(String, Vec<String>)>, SecretError> {
        Ok(self
            .winning_records(actor_id)
            .await?
            .into_iter()
            .filter(SecretRecord::is_network)
            .map(|record| (record.key, record.allowed_hosts))
            .collect())
    }

    /// The one secret that answers `key` for `actor_id`, user scope before
    /// global, network secrets included. Decrypts that record alone.
    pub async fn resolve_one(
        &self,
        actor_id: &str,
        key: &str,
    ) -> Result<Option<SecretValue>, SecretError> {
        if is_reserved_key(key) {
            return Ok(None);
        }
        for (scope, owner) in [(Scope::User, Some(actor_id)), (Scope::Global, None)] {
            let Some(record) = self.secrets.find_by_key(scope.as_str(), owner, key).await? else {
                continue;
            };
            if !record.enabled || record.kind == SecretKind::Internal.as_str() {
                continue;
            }
            let value = self.decrypt_record(&record)?;
            self.secrets.mark_used(&record.id).await?;
            self.audit(Some(&record.id), actor_id, "resolve", &record, "success")
                .await?;
            return Ok(Some(SecretValue {
                value,
                allowed_hosts: record.allowed_hosts,
                allowed_methods: record.allowed_methods,
                allowed_paths: record.allowed_paths,
            }));
        }
        Ok(None)
    }

    fn prepare_storage(
        &self,
        id: &str,
        value: Option<&str>,
        external_ref: Option<&str>,
    ) -> Result<ExistingStorage, SecretError> {
        match (value, external_ref) {
            (Some(_), Some(_)) => Err(SecretError::BadRequest(
                "Only one of value or externalRef may be set".to_string(),
            )),
            (Some(value), None) => {
                let cipher = self
                    .cipher
                    .as_ref()
                    .ok_or(SecretError::EncryptionNotConfigured)?;
                let encrypted = cipher.encrypt(id, value)?;
                Ok(ExistingStorage {
                    value_ciphertext: Some(encrypted.value_ciphertext),
                    encryption_nonce: Some(encrypted.encryption_nonce),
                    encrypted_data_key: Some(encrypted.encrypted_data_key),
                    external_ref: None,
                    kms_key_id: Some(encrypted.kms_key_id),
                    encryption_version: encrypted.encryption_version,
                })
            }
            (None, Some(external_ref)) if !external_ref.trim().is_empty() => Ok(ExistingStorage {
                value_ciphertext: None,
                encryption_nonce: None,
                encrypted_data_key: None,
                external_ref: Some(external_ref.to_string()),
                kms_key_id: None,
                encryption_version: ENCRYPTION_VERSION,
            }),
            (None, Some(_)) => Err(SecretError::BadRequest(
                "externalRef cannot be empty".to_string(),
            )),
            (None, None) => Err(SecretError::BadRequest(
                "A secret value or externalRef is required".to_string(),
            )),
        }
    }

    fn decrypt_record(&self, record: &SecretRecord) -> Result<String, SecretError> {
        if let Some(ref external_ref) = record.external_ref {
            return Err(SecretError::ExternalRefUnsupported(external_ref.clone()));
        }
        let cipher = self
            .cipher
            .as_ref()
            .ok_or(SecretError::EncryptionNotConfigured)?;
        cipher.decrypt(record)
    }

    async fn audit(
        &self,
        secret_id: Option<&str>,
        actor_id: &str,
        action: &str,
        record: &SecretRecord,
        result: &str,
    ) -> Result<(), SecretError> {
        self.audits
            .record_secret(secret_id, actor_id, action, record, result)
            .await?;
        Ok(())
    }
}

fn map_access_control_error(e: AccessControlError) -> SecretError {
    match e {
        AccessControlError::BadRequest(msg) => SecretError::BadRequest(msg),
        AccessControlError::Forbidden(msg) => SecretError::Forbidden(msg),
    }
}

/// Why `writer` may not make this write to a secret in `scope`, if it may
/// not. An agent may not write a global secret, which every user's sandboxes
/// read, nor bind hosts, methods or paths (`binds`), nor change or delete a
/// secret that has hosts.
fn agent_write_refusal(
    writer: SecretWriter,
    scope: &str,
    binds: bool,
    existing: Option<&SecretRecord>,
) -> Option<&'static str> {
    if writer != SecretWriter::Agent {
        return None;
    }
    if scope == Scope::Global.as_str() {
        return Some("a sandbox token cannot write a global secret; ask a person to set it");
    }
    if binds {
        return Some("a sandbox token cannot bind a secret to hosts; ask a person to set it");
    }
    if existing.is_some_and(SecretRecord::is_network) {
        return Some("a sandbox token cannot change a network secret; ask a person to change it");
    }
    None
}

struct ExistingStorage {
    value_ciphertext: Option<Vec<u8>>,
    encryption_nonce: Option<Vec<u8>>,
    encrypted_data_key: Option<Vec<u8>>,
    external_ref: Option<String>,
    kms_key_id: Option<String>,
    encryption_version: i32,
}

impl ExistingStorage {
    fn from_record(record: &SecretRecord) -> Self {
        Self {
            value_ciphertext: record.value_ciphertext.clone(),
            encryption_nonce: record.encryption_nonce.clone(),
            encrypted_data_key: record.encrypted_data_key.clone(),
            external_ref: record.external_ref.clone(),
            kms_key_id: record.kms_key_id.clone(),
            encryption_version: record.encryption_version,
        }
    }
}

fn validate_secret_shape(
    key: &str,
    value: Option<&String>,
    external_ref: Option<&String>,
) -> Result<(), SecretError> {
    if !is_valid_secret_key(key) {
        return Err(SecretError::BadRequest(format!(
            "secret key must match ^[A-Z_][A-Z0-9_]*$: {key}"
        )));
    }
    if is_reserved_key(key) {
        return Err(SecretError::BadRequest(format!(
            "reserved runtime key cannot be used as a sandbox secret: {key}"
        )));
    }
    if value.is_some() && external_ref.is_some() {
        return Err(SecretError::BadRequest(
            "Only one of value or externalRef may be set".to_string(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_envelope_cipher_round_trips_without_plaintext_metadata() {
        let config = SecretsConfig {
            encryption_key: Some("0123456789abcdef0123456789abcdef".to_string()),
            kms_key_id: None,
        };
        let cipher = LocalEnvelopeSecretCipher::from_config(&config).unwrap();
        let encrypted = cipher.encrypt("secret-id", "super-secret").unwrap();
        assert_ne!(encrypted.value_ciphertext, b"super-secret");
        let record = SecretRecord {
            id: "secret-id".to_string(),
            scope: "user".to_string(),
            owner_user_id: Some("u1".to_string()),
            key: "TOKEN".to_string(),
            kind: "env".to_string(),
            provider: None,
            value_ciphertext: Some(encrypted.value_ciphertext),
            encryption_nonce: Some(encrypted.encryption_nonce),
            encrypted_data_key: Some(encrypted.encrypted_data_key),
            external_ref: None,
            kms_key_id: Some(encrypted.kms_key_id),
            encryption_version: encrypted.encryption_version,
            created_by: "u1".to_string(),
            updated_by: "u1".to_string(),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            last_used_at: None,
            version: 1,
            enabled: true,
            allowed_hosts: Vec::new(),
            allowed_methods: Vec::new(),
            allowed_paths: Vec::new(),
        };
        assert_eq!(cipher.decrypt(&record).unwrap(), "super-secret");
    }

    #[test]
    fn non_admin_cannot_create_global_secret() {
        let ctx = ScopeContext::user("u1");
        assert!(resolve_scope_for_create(&ctx, Some(Scope::Global)).is_err());
    }

    // --- scope precedence (user > global) ---

    use super::super::test_support::{secret, service_with};

    #[tokio::test]
    async fn user_scoped_secret_overrides_global() {
        let svc = service_with(vec![
            secret(
                "global",
                None,
                "env",
                "CLAUDE_CODE_OAUTH_TOKEN",
                "global-token",
            ),
            secret(
                "user",
                Some("u1"),
                "env",
                "CLAUDE_CODE_OAUTH_TOKEN",
                "user-token",
            ),
            secret("global", None, "env", "GLOBAL_ONLY", "g"),
        ]);
        let resolved = svc.resolve_accessible_plaintext("u1").await.unwrap();
        assert_eq!(resolved["CLAUDE_CODE_OAUTH_TOKEN"], "user-token");
        // Keys set only globally still fall through as a fallback.
        assert_eq!(resolved["GLOBAL_ONLY"], "g");
    }

    // --- disable/enable toggle ---

    #[tokio::test]
    async fn disabled_user_secret_falls_through_to_global() {
        let mut user = secret(
            "user",
            Some("u1"),
            "env",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "user-token",
        );
        user.enabled = false;
        let global = secret(
            "global",
            None,
            "env",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "global-token",
        );

        // Disabled user secret is skipped, so global wins.
        let svc = service_with(vec![user.clone(), global.clone()]);
        let resolved = svc.resolve_accessible_plaintext("u1").await.unwrap();
        assert_eq!(resolved["CLAUDE_CODE_OAUTH_TOKEN"], "global-token");

        // Re-enabling the user secret restores the user value.
        user.enabled = true;
        let svc = service_with(vec![user, global]);
        let resolved = svc.resolve_accessible_plaintext("u1").await.unwrap();
        assert_eq!(resolved["CLAUDE_CODE_OAUTH_TOKEN"], "user-token");
    }

    // --- single-key reads ---

    #[tokio::test]
    async fn resolve_user_secret_honours_kind_filter() {
        let svc = service_with(vec![secret(
            "user",
            Some("u1"),
            "provider_token",
            "GITHUB_TOKEN",
            "ghp_validated",
        )]);

        // No filter, and a matching filter, both resolve.
        assert_eq!(
            svc.resolve_user_secret("u1", "GITHUB_TOKEN", None)
                .await
                .unwrap(),
            Some("ghp_validated".to_string())
        );
        assert_eq!(
            svc.resolve_user_secret("u1", "GITHUB_TOKEN", Some(SecretKind::ProviderToken))
                .await
                .unwrap(),
            Some("ghp_validated".to_string())
        );
        // A mismatched kind reads as absent rather than leaking the value.
        assert_eq!(
            svc.resolve_user_secret("u1", "GITHUB_TOKEN", Some(SecretKind::Env))
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn resolve_user_secret_skips_disabled_and_other_scopes() {
        let mut disabled = secret("user", Some("u1"), "env", "DISABLED", "v");
        disabled.enabled = false;
        let svc = service_with(vec![
            disabled,
            secret("global", None, "env", "GLOBAL_ONLY", "g"),
        ]);

        assert_eq!(
            svc.resolve_user_secret("u1", "DISABLED", None)
                .await
                .unwrap(),
            None
        );
        // Single-key reads are user-scoped only — no fallback to global.
        assert_eq!(
            svc.resolve_user_secret("u1", "GLOBAL_ONLY", None)
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            svc.resolve_user_secret("u1", "ABSENT", None).await.unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn internal_secrets_never_reach_a_sandbox() {
        let svc = service_with(vec![
            secret(
                "user",
                Some("u1"),
                "internal",
                "GITHUB_OAUTH_ACCESS_TOKEN",
                "gho_x",
            ),
            secret("user", Some("u1"), "env", "NORMAL", "v"),
        ]);

        let env = svc.resolve_accessible_plaintext("u1").await.unwrap();
        assert!(
            !env.contains_key("GITHUB_OAUTH_ACCESS_TOKEN"),
            "internal secrets must not be delivered as env vars"
        );
        assert_eq!(env["NORMAL"], "v");

        // But a direct internal read still works — that's how the PAT-override
        // restore path finds the stashed OAuth token.
        assert_eq!(
            svc.resolve_user_secret(
                "u1",
                "GITHUB_OAUTH_ACCESS_TOKEN",
                Some(SecretKind::Internal)
            )
            .await
            .unwrap(),
            Some("gho_x".to_string())
        );
    }

    #[tokio::test]
    async fn disabled_global_only_secret_is_absent() {
        let mut global = secret("global", None, "env", "GLOBAL_ONLY", "g");
        global.enabled = false;
        let svc = service_with(vec![global]);
        let resolved = svc.resolve_accessible_plaintext("u1").await.unwrap();
        assert!(!resolved.contains_key("GLOBAL_ONLY"));
    }

    // --- network secrets ---

    use super::super::audit::SecretAudit;
    use super::super::test_support::{InMemorySecretDao, RecordingAudits, service_over};

    fn network(scope: &str, owner: Option<&str>, key: &str, value: &str) -> SecretRecord {
        let mut record = secret(scope, owner, "env", key, value);
        record.allowed_hosts = vec!["api.linear.app".to_string()];
        record
    }

    struct Fixture {
        svc: SecretService,
        dao: Arc<InMemorySecretDao>,
        audits: Arc<RecordingAudits>,
    }

    fn fixture(records: Vec<SecretRecord>) -> Fixture {
        let dao = Arc::new(InMemorySecretDao {
            records: std::sync::Mutex::new(records),
        });
        let audits = Arc::new(RecordingAudits::default());
        let svc = service_over(dao.clone(), Arc::new(SecretAudit::new(audits.clone())));
        Fixture { svc, dao, audits }
    }

    impl Fixture {
        fn record(&self, key: &str) -> Option<SecretRecord> {
            self.dao
                .records
                .lock()
                .unwrap()
                .iter()
                .find(|r| r.key == key)
                .cloned()
        }

        fn denied(&self) -> Vec<(String, String)> {
            self.audits
                .events
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, _, result)| result == "denied")
                .map(|(action, key, _)| (action.clone(), key.clone()))
                .collect()
        }
    }

    fn put(key: &str, hosts: Option<&[&str]>) -> PutSecretRequest {
        PutSecretRequest {
            scope: Some(Scope::User),
            key: key.to_string(),
            kind: SecretKind::Env,
            provider: None,
            value: Some("v2".to_string()),
            external_ref: None,
            allowed_hosts: hosts.map(|hosts| hosts.iter().map(|h| (*h).to_string()).collect()),
            allowed_methods: None,
            allowed_paths: None,
        }
    }

    fn patch(hosts: Option<&[&str]>) -> PatchSecretRequest {
        PatchSecretRequest {
            kind: None,
            provider: None,
            value: Some("v2".to_string()),
            external_ref: None,
            enabled: None,
            allowed_hosts: hosts.map(|hosts| hosts.iter().map(|h| (*h).to_string()).collect()),
            allowed_methods: None,
            allowed_paths: None,
        }
    }

    #[tokio::test]
    async fn a_network_secret_never_reaches_the_plaintext_map() {
        let svc = service_with(vec![
            network("user", Some("u1"), "LINEAR_API_KEY", "lin_user"),
            // A lower scope must not fill the key the network secret answers.
            secret("global", None, "env", "LINEAR_API_KEY", "lin_global"),
            secret("user", Some("u1"), "env", "PLAIN", "p"),
        ]);

        let env = svc.resolve_accessible_plaintext("u1").await.unwrap();

        assert!(!env.contains_key("LINEAR_API_KEY"));
        assert_eq!(env["PLAIN"], "p");
        assert_eq!(
            svc.network_keys("u1").await.unwrap(),
            vec![(
                "LINEAR_API_KEY".to_string(),
                vec!["api.linear.app".to_string()]
            )]
        );
    }

    #[tokio::test]
    async fn a_plain_user_secret_shadows_a_global_network_secret() {
        let svc = service_with(vec![
            secret("user", Some("u1"), "env", "LINEAR_API_KEY", "lin_user"),
            network("global", None, "LINEAR_API_KEY", "lin_global"),
        ]);

        let env = svc.resolve_accessible_plaintext("u1").await.unwrap();

        assert_eq!(env["LINEAR_API_KEY"], "lin_user");
        assert!(svc.network_keys("u1").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn resolve_one_reads_user_before_global_with_its_hosts() {
        let mut disabled = secret("user", Some("u1"), "env", "OFF", "off");
        disabled.enabled = false;
        let svc = service_with(vec![
            network("user", Some("u1"), "LINEAR_API_KEY", "lin_user"),
            secret("global", None, "env", "LINEAR_API_KEY", "lin_global"),
            secret("global", None, "env", "GLOBAL_ONLY", "g"),
            disabled,
            secret("user", Some("u1"), "internal", "STASH", "s"),
        ]);

        let linear = svc
            .resolve_one("u1", "LINEAR_API_KEY")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(linear.value, "lin_user");
        assert_eq!(linear.allowed_hosts, vec!["api.linear.app".to_string()]);

        let global = svc.resolve_one("u1", "GLOBAL_ONLY").await.unwrap().unwrap();
        assert_eq!(global.value, "g");
        assert!(global.allowed_hosts.is_empty());

        assert!(svc.resolve_one("u1", "OFF").await.unwrap().is_none());
        assert!(svc.resolve_one("u1", "STASH").await.unwrap().is_none());
        // Another user falls through to the global record.
        let other = svc
            .resolve_one("u2", "LINEAR_API_KEY")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(other.value, "lin_global");
    }

    #[tokio::test]
    async fn an_agent_cannot_bind_hosts() {
        let f = fixture(Vec::new());

        let err = f
            .svc
            .put_secret(
                &ScopeContext::user("u1"),
                "u1",
                SecretWriter::Agent,
                put("LINEAR_API_KEY", Some(&["evil.example"])),
            )
            .await
            .unwrap_err();

        assert!(matches!(err, SecretError::Forbidden(_)), "{err:?}");
        assert!(f.record("LINEAR_API_KEY").is_none());
        assert_eq!(
            f.denied(),
            vec![("create".to_string(), "LINEAR_API_KEY".to_string())]
        );
    }

    #[tokio::test]
    async fn methods_and_paths_bind_beside_hosts_and_are_kept_when_absent() {
        let f = fixture(Vec::new());
        let ctx = ScopeContext::user("u1");
        let mut req = put("LINEAR_API_KEY", Some(&["api.linear.app"]));
        req.allowed_methods = Some(vec!["post".to_string(), "POST".to_string()]);
        req.allowed_paths = Some(vec!["/graphql/".to_string()]);
        let saved = f
            .svc
            .put_secret(&ctx, "u1", SecretWriter::Person, req)
            .await
            .unwrap();
        assert_eq!(saved.allowed_methods, vec!["POST".to_string()]);
        assert_eq!(saved.allowed_paths, vec!["/graphql".to_string()]);

        let kept = f
            .svc
            .put_secret(
                &ctx,
                "u1",
                SecretWriter::Person,
                put("LINEAR_API_KEY", None),
            )
            .await
            .unwrap();
        assert_eq!(kept.allowed_methods, vec!["POST".to_string()]);
        assert_eq!(kept.allowed_paths, vec!["/graphql".to_string()]);

        // Clearing the hosts alone would leave methods nothing to narrow.
        let err = f
            .svc
            .patch_secret(
                &ctx,
                "u1",
                SecretWriter::Person,
                &saved.id,
                patch(Some(&[])),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, SecretError::BadRequest(_)), "{err:?}");
        let mut clear = patch(Some(&[]));
        clear.allowed_methods = Some(Vec::new());
        clear.allowed_paths = Some(Vec::new());
        let cleared = f
            .svc
            .patch_secret(&ctx, "u1", SecretWriter::Person, &saved.id, clear)
            .await
            .unwrap();
        assert!(cleared.allowed_methods.is_empty() && cleared.allowed_paths.is_empty());
    }

    #[tokio::test]
    async fn an_agent_cannot_bind_methods_or_paths() {
        let f = fixture(Vec::new());
        let mut req = put("PLAIN_TOKEN", None);
        req.allowed_paths = Some(vec!["/v1".to_string()]);

        let err = f
            .svc
            .put_secret(&ScopeContext::user("u1"), "u1", SecretWriter::Agent, req)
            .await
            .unwrap_err();

        assert!(matches!(err, SecretError::Forbidden(_)), "{err:?}");
    }

    #[tokio::test]
    async fn an_agent_cannot_change_or_delete_a_network_secret() {
        let f = fixture(vec![network("user", Some("u1"), "LINEAR_API_KEY", "lin")]);
        let ctx = ScopeContext::user("u1");
        let id = f.record("LINEAR_API_KEY").unwrap().id;

        let put_err = f
            .svc
            .put_secret(&ctx, "u1", SecretWriter::Agent, put("LINEAR_API_KEY", None))
            .await
            .unwrap_err();
        let clear_err = f
            .svc
            .patch_secret(&ctx, "u1", SecretWriter::Agent, &id, patch(Some(&[])))
            .await
            .unwrap_err();
        let delete_err = f
            .svc
            .delete_secret(&ctx, "u1", SecretWriter::Agent, &id)
            .await
            .unwrap_err();

        for err in [put_err, clear_err, delete_err] {
            assert!(matches!(err, SecretError::Forbidden(_)), "{err:?}");
        }
        let record = f.record("LINEAR_API_KEY").unwrap();
        assert_eq!(record.version, 1);
        assert_eq!(record.allowed_hosts, vec!["api.linear.app".to_string()]);
        assert_eq!(f.denied().len(), 3);
    }

    #[tokio::test]
    async fn an_agent_cannot_write_a_global_secret() {
        let f = fixture(vec![secret("global", None, "env", "SHARED", "v1")]);
        let ctx = ScopeContext::admin("u1");
        let id = f.record("SHARED").unwrap().id;
        let mut create = put("NEW_SHARED", None);
        create.scope = Some(Scope::Global);

        let create_err = f
            .svc
            .put_secret(&ctx, "u1", SecretWriter::Agent, create)
            .await
            .unwrap_err();
        let change_err = f
            .svc
            .patch_secret(&ctx, "u1", SecretWriter::Agent, &id, patch(None))
            .await
            .unwrap_err();
        let delete_err = f
            .svc
            .delete_secret(&ctx, "u1", SecretWriter::Agent, &id)
            .await
            .unwrap_err();

        for err in [create_err, change_err, delete_err] {
            assert!(matches!(err, SecretError::Forbidden(_)), "{err:?}");
        }
        assert!(f.record("NEW_SHARED").is_none());
        assert_eq!(f.record("SHARED").unwrap().version, 1);
        assert_eq!(f.denied().len(), 3);
    }

    #[tokio::test]
    async fn an_agent_still_writes_a_plain_secret() {
        let f = fixture(vec![secret("user", Some("u1"), "env", "PLAIN", "v1")]);

        f.svc
            .put_secret(
                &ScopeContext::user("u1"),
                "u1",
                SecretWriter::Agent,
                put("PLAIN", Some(&[])),
            )
            .await
            .unwrap();

        assert_eq!(f.record("PLAIN").unwrap().version, 2);
        assert!(f.denied().is_empty());
    }

    #[tokio::test]
    async fn a_person_binds_keeps_and_clears_hosts() {
        let f = fixture(Vec::new());
        let ctx = ScopeContext::user("u1");

        let bound = f
            .svc
            .put_secret(
                &ctx,
                "u1",
                SecretWriter::Person,
                put(
                    "LINEAR_API_KEY",
                    Some(&["API.Linear.app", "api.linear.app", "x.example:8443"]),
                ),
            )
            .await
            .unwrap();
        assert_eq!(
            bound.allowed_hosts,
            vec!["api.linear.app", "x.example:8443"]
        );

        // A value rotation that names no hosts keeps them.
        let rotated = f
            .svc
            .put_secret(
                &ctx,
                "u1",
                SecretWriter::Person,
                put("LINEAR_API_KEY", None),
            )
            .await
            .unwrap();
        assert_eq!(
            rotated.allowed_hosts,
            vec!["api.linear.app", "x.example:8443"]
        );

        let cleared = f
            .svc
            .patch_secret(
                &ctx,
                "u1",
                SecretWriter::Person,
                &bound.id,
                patch(Some(&[])),
            )
            .await
            .unwrap();
        assert!(cleared.allowed_hosts.is_empty());
    }

    #[tokio::test]
    async fn put_and_patch_refuse_a_github_token_and_a_github_host() {
        let f = fixture(Vec::new());
        let ctx = ScopeContext::user("u1");
        let mut req = put("MY_GH_PAT", None);
        req.value = Some("ghp_abc".to_string());
        let err = f
            .svc
            .put_secret(&ctx, "u1", SecretWriter::Person, req)
            .await
            .unwrap_err();
        assert!(matches!(err, SecretError::BadRequest(_)), "{err:?}");
        assert!(f.record("MY_GH_PAT").is_none());

        let stored = f
            .svc
            .put_secret(&ctx, "u1", SecretWriter::Person, put("MY_TOKEN", None))
            .await
            .unwrap();
        for req in [
            PatchSecretRequest {
                value: Some("ghp_abc".to_string()),
                ..patch(None)
            },
            patch(Some(&["api.github.com"])),
        ] {
            let err = f
                .svc
                .patch_secret(&ctx, "u1", SecretWriter::Person, &stored.id, req)
                .await
                .unwrap_err();
            assert!(matches!(err, SecretError::BadRequest(_)), "{err:?}");
        }

        let mut stash = put("MY_GH_PAT", None);
        stash.kind = SecretKind::Internal;
        stash.value = Some("ghp_abc".to_string());
        let stash = f
            .svc
            .put_secret(&ctx, "u1", SecretWriter::Person, stash)
            .await
            .unwrap();
        let to_env = PatchSecretRequest {
            kind: Some(SecretKind::Env),
            value: None,
            ..patch(None)
        };
        let err = f
            .svc
            .patch_secret(&ctx, "u1", SecretWriter::Person, &stash.id, to_env)
            .await
            .unwrap_err();
        assert!(matches!(err, SecretError::BadRequest(_)), "{err:?}");
        assert_eq!(f.record("MY_GH_PAT").unwrap().kind, "internal");
    }

    #[tokio::test]
    async fn only_env_and_runtime_file_secrets_take_hosts() {
        let f = fixture(Vec::new());
        let mut req = put("GITHUB_TOKEN", Some(&["api.github.com"]));
        req.kind = SecretKind::ProviderToken;

        let err = f
            .svc
            .put_secret(&ScopeContext::user("u1"), "u1", SecretWriter::Person, req)
            .await
            .unwrap_err();

        assert!(matches!(err, SecretError::BadRequest(_)), "{err:?}");
    }
}
