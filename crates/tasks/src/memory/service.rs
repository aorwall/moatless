//! Memory operations: which scopes a Task reaches, the access check, and the
//! validation every entry point shares.

use chrono::{DateTime, Utc};

use super::error::MemoryError;
use super::models::{
    AdminListFilter, AdminMemoryRow, ClaimOutcome, Deleter, ListFilter, MemoryEntryRow,
    MemoryEventRow, PutEntry, PutOutcome, ScopeRef, TtlChange, Writer, decode_op, decode_scope,
};
use super::operations::Memories;
use super::schemas::{
    AdminMemoryEntryResponse, AppendMemoryRequest, ClaimMemoryRequest, MAX_BODY_BYTES,
    MAX_MEMORY_KEY_LEN, MAX_SUMMARY_CHARS, MemoryEntryResponse, MemoryEventResponse,
    MemoryLogResponse, MemorySummaryResponse, PutMemoryRequest,
};
use crate::record_access::label_write;
use crate::scope_reach::{ScopeOwners, check_scope_write, scope_ref};
use crate::task::models::Task;
use crate::task::operations::TaskCommands;
use moatless_types::access_control::ScopeContext;
use moatless_types::memory::{MemoryScope, is_valid_key};

const MAX_TAGS: usize = 20;
const MAX_TAG_LEN: usize = 64;
const MAX_CITATIONS: usize = 20;
const MAX_CITATION_LEN: usize = 500;
const MAX_APPEND_BYTES: usize = 4 * 1024;
/// Ten years: anything longer is a typo for `noExpiry`.
const MAX_SECONDS: i64 = 10 * 365 * 24 * 60 * 60;
const DEFAULT_LIST_LIMIT: i64 = 100;
const MAX_LIST_LIMIT: i64 = 500;
const DEFAULT_SEARCH_LIMIT: i64 = 20;
const MAX_SEARCH_LIMIT: i64 = 100;
const DEFAULT_LOG_LIMIT: i64 = 20;
const MAX_LOG_LIMIT: i64 = 200;
/// Most entries one `prefix*` get returns.
const MAX_PREFIX_GET: i64 = 50;

/// The scope a write lands in, after its write check.
async fn write_scope(
    memories: &Memories,
    ctx: &ScopeContext,
    task: &Task,
    requested: Option<MemoryScope>,
) -> Result<ScopeRef, MemoryError> {
    let scope = scope_ref(ctx, task, requested, "memory")?;
    let owners = ScopeOwners {
        workspaces: memories.workspaces.as_ref(),
        repositories: memories.repositories.as_ref(),
    };
    check_scope_write(owners, ctx, task, &scope, "memory").await?;
    Ok(scope)
}

/// The Task, when `ctx` can read it.
async fn readable_task(
    tasks: &TaskCommands,
    ctx: &ScopeContext,
    task_id: &str,
) -> Result<Task, MemoryError> {
    tasks
        .find_by_id(task_id, ctx)
        .await?
        .ok_or_else(|| MemoryError::TaskNotFound(task_id.to_string()))
}

/// The Task and its writer, when `ctx` can change the Task.
async fn writable_task(
    tasks: &TaskCommands,
    ctx: &ScopeContext,
    task_id: &str,
) -> Result<(Task, Writer), MemoryError> {
    let task = readable_task(tasks, ctx, task_id).await?;
    if !ctx.can_write(&task.scoped_resource(), Some(task.visibility)) {
        return Err(MemoryError::Forbidden(format!(
            "cannot write memory for task {task_id}"
        )));
    }
    let writer = Writer {
        task_id: task.task_id.clone(),
        loop_id: task.loop_id.clone(),
        user_id: ctx.user_id.clone(),
        label: crate::record_access::StoredLabel::unresolved(),
    };
    Ok((task, writer))
}

/// Create or update an entry. A put that changes nothing only renews its
/// expiry.
pub async fn put(
    tasks: &TaskCommands,
    memories: &Memories,
    ctx: &ScopeContext,
    task_id: &str,
    req: PutMemoryRequest,
) -> Result<MemoryEntryResponse, MemoryError> {
    // A summary that repeats the key tells a reader of `list` nothing.
    if req.summary.as_deref().is_some_and(|s| s.trim() == req.key) {
        return Err(MemoryError::BadRequest(format!(
            "the summary of {} repeats its key: say what the entry holds",
            req.key
        )));
    }
    put_entry(tasks, memories, ctx, task_id, req).await
}

/// [`put`] without its summary check, for the entry a claim or append
/// creates under its key.
async fn put_entry(
    tasks: &TaskCommands,
    memories: &Memories,
    ctx: &ScopeContext,
    task_id: &str,
    req: PutMemoryRequest,
) -> Result<MemoryEntryResponse, MemoryError> {
    validate_key(&req.key)?;
    let summary = req.summary.as_deref().map(validate_summary).transpose()?;
    if let Some(body) = &req.body {
        check_size("body", body.len())?;
    }
    if let Some(data) = &req.data {
        check_size("data", data.to_string().len())?;
    }
    let tags = req.tags.map(validate_tags).transpose()?;
    let citations = req.citations.map(validate_citations).transpose()?;
    let ttl = match (req.ttl_seconds, req.no_expiry) {
        (Some(_), true) => {
            return Err(MemoryError::BadRequest(
                "ttlSeconds and noExpiry cannot both be set".to_string(),
            ));
        }
        (Some(seconds), false) => TtlChange::Set(validate_seconds("ttlSeconds", seconds)?),
        (None, true) => TtlChange::NoExpiry,
        (None, false) => TtlChange::Keep,
    };
    let stale_after_seconds = req
        .stale_after_seconds
        .map(|s| validate_seconds("staleAfterSeconds", s))
        .transpose()?;
    if req.if_version.is_some_and(|v| v < 0) {
        return Err(MemoryError::BadRequest(
            "ifVersion must be 0 or more".to_string(),
        ));
    }

    let (task, mut writer) = writable_task(tasks, ctx, task_id).await?;
    let scope = write_scope(memories, ctx, &task, req.scope).await?;
    writer.label = label_write(tasks, ctx, task_id, Some(scope.scope)).await;
    let key = req.key;
    // An upsert returns the fields it keeps and relabels the entry, so an
    // entry this caller may not read is one it may not overwrite either.
    let existing = memories
        .store
        .find(std::slice::from_ref(&scope), &key)
        .await?;
    if !existing.is_empty() && cleared(ctx, existing).is_empty() {
        return Err(MemoryError::NotFound(key));
    }
    let entry = PutEntry {
        scope,
        key: key.clone(),
        summary,
        body: req.body,
        data: req.data,
        tags,
        citations,
        ttl,
        stale_after_seconds,
        if_version: req.if_version,
        writer,
    };
    match memories.store.put(&entry).await? {
        PutOutcome::Written(row) => Ok(entry_response(&row)),
        PutOutcome::VersionMismatch { current: Some(v) } => Err(MemoryError::Conflict(format!(
            "{key} is at version {v}, not {}",
            entry.if_version.unwrap_or_default()
        ))),
        PutOutcome::VersionMismatch { current: None } => Err(MemoryError::Conflict(format!(
            "{key} does not exist, so it is not at version {}",
            entry.if_version.unwrap_or_default()
        ))),
        PutOutcome::SummaryRequired => Err(MemoryError::BadRequest(format!(
            "{key} is a new entry and needs a summary"
        ))),
        PutOutcome::SealedElsewhere => Err(sealed_elsewhere(&key)),
    }
}

/// Whole entries for `key`, or for every key starting with it when it ends
/// in `*`, and record that the Task read them.
pub async fn get(
    tasks: &TaskCommands,
    memories: &Memories,
    ctx: &ScopeContext,
    task_id: &str,
    key: &str,
    scope: Option<MemoryScope>,
) -> Result<Vec<MemoryEntryResponse>, MemoryError> {
    let task = readable_task(tasks, ctx, task_id).await?;
    let scopes = [scope_ref(ctx, &task, scope, "memory")?];
    let rows = if let Some(prefix) = key.strip_suffix('*') {
        if !prefix.is_empty() {
            validate_key(prefix)?;
        }
        let filter = ListFilter {
            prefix: Some(prefix.to_string()).filter(|p| !p.is_empty()),
            limit: MAX_PREFIX_GET,
            ..ListFilter::default()
        };
        memories
            .store
            .list(&scopes, &filter, &ctx.clearance)
            .await?
    } else {
        validate_key(key)?;
        memories.store.find(&scopes, key).await?
    };
    let rows = cleared(ctx, rows);
    if rows.is_empty() {
        return Err(MemoryError::NotFound(key.to_string()));
    }
    let reads: Vec<(String, i32)> = rows
        .iter()
        .map(|r| (r.entry_id.clone(), r.version))
        .collect();
    // A failed read log must not cost the agent the entry it asked for.
    if let Err(e) = memories.store.record_reads(task_id, &reads).await {
        tracing::warn!(error = %e, task_id, "Failed to record memory reads");
    }
    Ok(rows.iter().map(entry_response).collect())
}

/// A write over the entry `key` refused, since it is Sealed on another
/// profile than the writer.
fn sealed_elsewhere(key: &str) -> MemoryError {
    MemoryError::Conflict(format!("{key} is sealed on another profile"))
}

/// The rows `ctx`'s clearance reads. A listing's SQL already narrowed to
/// them, but `MemoryDao::find` is not narrowed in SQL: this filter is what
/// hides `get`'s rows once the gate enforces.
pub(crate) fn cleared(ctx: &ScopeContext, rows: Vec<MemoryEntryRow>) -> Vec<MemoryEntryRow> {
    let mut gate = moatless_core::clearance::RecordGate::new(ctx, "memory");
    rows.into_iter()
        .filter(|row| gate.admits(&row.entry_id, row.label.get()))
        .collect()
}

/// What a listing is narrowed by.
#[derive(Debug, Clone, Default)]
pub struct ListParams {
    pub scope: Option<MemoryScope>,
    pub prefix: Option<String>,
    pub tag: Option<String>,
    pub updated_since_seconds: Option<i64>,
    pub limit: Option<i64>,
}

/// Summaries of the entries the Task reaches, newest first.
pub async fn list(
    tasks: &TaskCommands,
    memories: &Memories,
    ctx: &ScopeContext,
    task_id: &str,
    params: ListParams,
) -> Result<Vec<MemorySummaryResponse>, MemoryError> {
    let task = readable_task(tasks, ctx, task_id).await?;
    let scopes = [scope_ref(ctx, &task, params.scope, "memory")?];
    let updated_since = params
        .updated_since_seconds
        .map(|s| validate_seconds("updatedSinceSeconds", s).map(|s| since(Utc::now(), s)))
        .transpose()?;
    let filter = ListFilter {
        prefix: params.prefix.filter(|p| !p.is_empty()),
        tag: params
            .tag
            .map(|t| t.trim().to_lowercase())
            .filter(|t| !t.is_empty()),
        updated_since,
        limit: clamp_limit(params.limit, DEFAULT_LIST_LIMIT, MAX_LIST_LIMIT),
    };
    let rows = memories
        .store
        .list(&scopes, &filter, &ctx.clearance)
        .await?;
    let rows = cleared(ctx, rows);
    record_listings(memories, task_id, &rows).await;
    Ok(rows.iter().map(summary_response).collect())
}

/// What the admin listing is narrowed by.
#[derive(Debug, Clone, Default)]
pub struct AdminListParams {
    pub scope: Option<MemoryScope>,
    pub scope_id: Option<String>,
    pub prefix: Option<String>,
    pub tag: Option<String>,
    pub updated_since_seconds: Option<i64>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

/// Whole entries across every scope, newest first, for an admin.
///
/// Records no read, deliberately: `memory_reads` counts what Tasks read, and
/// an admin's survey would inflate the counts it reports.
pub async fn list_all(
    memories: &Memories,
    ctx: &ScopeContext,
    params: AdminListParams,
) -> Result<Vec<AdminMemoryEntryResponse>, MemoryError> {
    if !ctx.is_admin {
        return Err(MemoryError::Forbidden(
            "only an admin lists every scope's memory".to_string(),
        ));
    }
    let scope_id = params.scope_id.filter(|id| !id.is_empty());
    if scope_id.is_some() && params.scope.is_none() {
        return Err(MemoryError::BadRequest(
            "scopeId needs scope: one id means different things in different scopes".to_string(),
        ));
    }
    let offset = params.offset.unwrap_or(0);
    if offset < 0 {
        return Err(MemoryError::BadRequest(
            "offset must be 0 or more".to_string(),
        ));
    }
    let updated_since = params
        .updated_since_seconds
        .map(|s| validate_seconds("updatedSinceSeconds", s).map(|s| since(Utc::now(), s)))
        .transpose()?;
    let filter = AdminListFilter {
        scope: params.scope,
        scope_id,
        list: ListFilter {
            prefix: params.prefix.filter(|p| !p.is_empty()),
            tag: params
                .tag
                .map(|t| t.trim().to_lowercase())
                .filter(|t| !t.is_empty()),
            updated_since,
            limit: clamp_limit(params.limit, DEFAULT_LIST_LIMIT, MAX_LIST_LIMIT),
        },
        offset,
    };
    let rows = memories.store.list_all(&filter, &ctx.clearance).await?;
    let mut gate = moatless_core::clearance::RecordGate::new(ctx, "memory");
    Ok(rows
        .iter()
        .filter(|row| gate.admits(&row.entry.entry_id, row.entry.label.get()))
        .map(admin_entry_response)
        .collect())
}

/// Summaries of the entries matching `query`, best match first.
pub async fn search(
    tasks: &TaskCommands,
    memories: &Memories,
    ctx: &ScopeContext,
    task_id: &str,
    query: &str,
    scope: Option<MemoryScope>,
    limit: Option<i64>,
) -> Result<Vec<MemorySummaryResponse>, MemoryError> {
    let query = query.trim();
    if query.is_empty() {
        return Err(MemoryError::BadRequest("q must not be empty".to_string()));
    }
    let task = readable_task(tasks, ctx, task_id).await?;
    let scopes = [scope_ref(ctx, &task, scope, "memory")?];
    let limit = clamp_limit(limit, DEFAULT_SEARCH_LIMIT, MAX_SEARCH_LIMIT);
    let rows = cleared(
        ctx,
        memories
            .store
            .search(&scopes, query, limit, &ctx.clearance)
            .await?,
    );
    record_listings(memories, task_id, &rows).await;
    Ok(rows.iter().map(summary_response).collect())
}

/// Record that `task_id` saw `rows`' summaries. A failure is logged: it must
/// not cost the agent the listing.
pub(crate) async fn record_listings(memories: &Memories, task_id: &str, rows: &[MemoryEntryRow]) {
    if rows.is_empty() {
        return;
    }
    let ids: Vec<String> = rows.iter().map(|r| r.entry_id.clone()).collect();
    if let Err(e) = memories.store.record_listings(task_id, &ids).await {
        tracing::warn!(error = %e, task_id, "Failed to record memory listings");
    }
}

/// The entry `key` names for a write, after the write access check.
async fn writable_entry(
    tasks: &TaskCommands,
    memories: &Memories,
    ctx: &ScopeContext,
    task_id: &str,
    key: &str,
    scope: Option<MemoryScope>,
) -> Result<(MemoryEntryRow, Writer), MemoryError> {
    validate_key(key)?;
    let (task, mut writer) = writable_task(tasks, ctx, task_id).await?;
    let scopes = [write_scope(memories, ctx, &task, scope).await?];
    writer.label = label_write(tasks, ctx, task_id, Some(scopes[0].scope)).await;
    let row = memories.store.find(&scopes, key).await?;
    let row = cleared(ctx, row)
        .into_iter()
        .next()
        .ok_or_else(|| MemoryError::NotFound(key.to_string()))?;
    Ok((row, writer))
}

/// The entry `key` names for a write, first creating it with `summary`, or
/// the key cut to a summary's length, when the scope it resolves to has none.
async fn writable_entry_or_create(
    tasks: &TaskCommands,
    memories: &Memories,
    ctx: &ScopeContext,
    task_id: &str,
    key: &str,
    scope: Option<MemoryScope>,
    summary: Option<String>,
) -> Result<(MemoryEntryRow, Writer), MemoryError> {
    match writable_entry(tasks, memories, ctx, task_id, key, scope).await {
        Err(MemoryError::NotFound(_)) => {}
        found => return found,
    }
    let create = PutMemoryRequest {
        key: key.to_string(),
        scope,
        summary: Some(summary.unwrap_or_else(|| {
            // A key may be longer than a summary may be.
            key.chars().take(MAX_SUMMARY_CHARS).collect()
        })),
        if_version: Some(0),
        ..PutMemoryRequest::default()
    };
    match put_entry(tasks, memories, ctx, task_id, create).await {
        // A concurrent writer created it first.
        Ok(_) | Err(MemoryError::Conflict(_)) => {}
        Err(e) => return Err(e),
    }
    writable_entry(tasks, memories, ctx, task_id, key, scope).await
}

/// Add a dated line to an entry's history, creating the entry as
/// [`writable_entry_or_create`] does.
pub async fn append(
    tasks: &TaskCommands,
    memories: &Memories,
    ctx: &ScopeContext,
    task_id: &str,
    req: AppendMemoryRequest,
) -> Result<MemoryEntryResponse, MemoryError> {
    let text = req.text.trim();
    if text.is_empty() || text.len() > MAX_APPEND_BYTES {
        return Err(MemoryError::BadRequest(format!(
            "text must be 1-{MAX_APPEND_BYTES} bytes"
        )));
    }
    let (row, writer) = writable_entry_or_create(
        tasks,
        memories,
        ctx,
        task_id,
        &req.key,
        req.scope,
        req.summary.clone(),
    )
    .await?;
    if row.label.narrowed(&writer.label).is_none() {
        return Err(sealed_elsewhere(&req.key));
    }
    let row = memories
        .store
        .append(&row.entry_id, text, &writer)
        .await?
        .ok_or_else(|| MemoryError::NotFound(req.key.clone()))?;
    Ok(entry_response(&row))
}

/// Record that the entry's citations still hold, renewing its expiry.
pub async fn verify(
    tasks: &TaskCommands,
    memories: &Memories,
    ctx: &ScopeContext,
    task_id: &str,
    key: &str,
    scope: Option<MemoryScope>,
) -> Result<MemoryEntryResponse, MemoryError> {
    let (row, writer) = writable_entry(tasks, memories, ctx, task_id, key, scope).await?;
    let row = memories
        .store
        .verify(&row.entry_id, &writer)
        .await?
        .ok_or_else(|| MemoryError::NotFound(key.to_string()))?;
    Ok(entry_response(&row))
}

/// Claim the entry for the Task, creating it as [`writable_entry_or_create`]
/// does so an item can be claimed before anything is written about it; 409
/// while another open Task holds it.
pub async fn claim(
    tasks: &TaskCommands,
    memories: &Memories,
    ctx: &ScopeContext,
    task_id: &str,
    req: ClaimMemoryRequest,
) -> Result<MemoryEntryResponse, MemoryError> {
    let ttl = validate_seconds("ttlSeconds", req.ttl_seconds)?;
    let (row, writer) =
        writable_entry_or_create(tasks, memories, ctx, task_id, &req.key, req.scope, None).await?;
    match memories.store.claim(&row.entry_id, ttl, &writer).await? {
        Some(ClaimOutcome::Claimed(row)) => Ok(entry_response(&row)),
        Some(ClaimOutcome::HeldBy(holder)) => Err(MemoryError::Conflict(format!(
            "{} is claimed by task {holder}",
            req.key
        ))),
        None => Err(MemoryError::NotFound(req.key)),
    }
}

/// Drop the Task's claim on the entry.
pub async fn release(
    tasks: &TaskCommands,
    memories: &Memories,
    ctx: &ScopeContext,
    task_id: &str,
    key: &str,
    scope: Option<MemoryScope>,
) -> Result<(), MemoryError> {
    let (row, writer) = writable_entry(tasks, memories, ctx, task_id, key, scope).await?;
    if memories.store.release(&row.entry_id, &writer).await? {
        Ok(())
    } else {
        Err(MemoryError::Conflict(format!(
            "task {task_id} holds no claim on {key}"
        )))
    }
}

/// Delete the entry and its history.
pub async fn delete(
    tasks: &TaskCommands,
    memories: &Memories,
    ctx: &ScopeContext,
    task_id: &str,
    key: &str,
    scope: Option<MemoryScope>,
) -> Result<(), MemoryError> {
    let (row, _) = writable_entry(tasks, memories, ctx, task_id, key, scope).await?;
    if memories.store.delete(&row.entry_id).await? {
        Ok(())
    } else {
        Err(MemoryError::NotFound(key.to_string()))
    }
}

/// Delete the entry `entry_id` names in any scope, for an admin, leaving a
/// `delete` event naming the admin and `task_id`, the Task acted from.
pub async fn admin_delete(
    tasks: &TaskCommands,
    memories: &Memories,
    ctx: &ScopeContext,
    entry_id: &str,
    task_id: Option<&str>,
) -> Result<(), MemoryError> {
    if !ctx.is_admin {
        return Err(MemoryError::Forbidden(
            "only an admin deletes memory by entry id".to_string(),
        ));
    }
    if let Some(task_id) = task_id {
        readable_task(tasks, ctx, task_id).await?;
    }
    let row = memories.store.find_by_id(entry_id).await?;
    let row = cleared(ctx, row.into_iter().collect())
        .into_iter()
        .next()
        .ok_or_else(|| MemoryError::NotFound(entry_id.to_string()))?;
    let by = Deleter {
        user_id: ctx.user_id.clone(),
        task_id: task_id.map(str::to_string),
    };
    if !memories.store.delete_by_admin(entry_id, &by).await? {
        return Err(MemoryError::NotFound(entry_id.to_string()));
    }
    tracing::info!(
        entry_id,
        scope = %row.scope_kind,
        scope_id = %row.scope_id,
        key = %row.key,
        user_id = %by.user_id,
        task_id = ?by.task_id,
        "Admin deleted memory entry"
    );
    Ok(())
}

/// The entry's history, newest first.
pub async fn log(
    tasks: &TaskCommands,
    memories: &Memories,
    ctx: &ScopeContext,
    task_id: &str,
    key: &str,
    scope: Option<MemoryScope>,
    limit: Option<i64>,
) -> Result<MemoryLogResponse, MemoryError> {
    validate_key(key)?;
    let task = readable_task(tasks, ctx, task_id).await?;
    let scopes = [scope_ref(ctx, &task, scope, "memory")?];
    let row = memories.store.find(&scopes, key).await?;
    let row = cleared(ctx, row)
        .into_iter()
        .next()
        .ok_or_else(|| MemoryError::NotFound(key.to_string()))?;
    let limit = clamp_limit(limit, DEFAULT_LOG_LIMIT, MAX_LOG_LIMIT);
    let events = memories.store.log(&row.entry_id, limit).await?;
    Ok(MemoryLogResponse {
        key: row.key.clone(),
        scope: decode_scope(&row).unwrap_or(MemoryScope::Global),
        items: events.iter().filter_map(event_response).collect(),
    })
}

fn since(now: DateTime<Utc>, seconds: i64) -> DateTime<Utc> {
    now - chrono::Duration::seconds(seconds)
}

fn clamp_limit(limit: Option<i64>, default: i64, max: i64) -> i64 {
    limit.unwrap_or(default).clamp(1, max)
}

/// ASCII letters, digits and `:._/-`, starting with a letter or digit, at
/// most [`MAX_MEMORY_KEY_LEN`] bytes. `*` is excluded because it marks a prefix.
pub(crate) fn validate_key(key: &str) -> Result<(), MemoryError> {
    if is_valid_key(key) {
        Ok(())
    } else {
        Err(MemoryError::BadRequest(format!(
            "key {key:?} must be ASCII letters, digits and ':._/-', starting with a letter or \
             digit, at most {MAX_MEMORY_KEY_LEN} bytes"
        )))
    }
}

fn validate_summary(summary: &str) -> Result<String, MemoryError> {
    let summary = summary.trim();
    if summary.is_empty() || summary.chars().count() > MAX_SUMMARY_CHARS || summary.contains('\n') {
        return Err(MemoryError::BadRequest(format!(
            "summary must be one line of 1-{MAX_SUMMARY_CHARS} characters"
        )));
    }
    Ok(summary.to_string())
}

fn check_size(field: &str, len: usize) -> Result<(), MemoryError> {
    if len > MAX_BODY_BYTES {
        return Err(MemoryError::BadRequest(format!(
            "{field} exceeds {MAX_BODY_BYTES} bytes"
        )));
    }
    Ok(())
}

fn validate_tags(tags: Vec<String>) -> Result<Vec<String>, MemoryError> {
    if tags.len() > MAX_TAGS
        || tags
            .iter()
            .any(|t| t.trim().is_empty() || t.len() > MAX_TAG_LEN)
    {
        return Err(MemoryError::BadRequest(format!(
            "at most {MAX_TAGS} tags of 1-{MAX_TAG_LEN} bytes"
        )));
    }
    // Lowercased because search matches tags as stored lexemes, while
    // `websearch_to_tsquery` lowercases the query.
    Ok(tags.into_iter().map(|t| t.trim().to_lowercase()).collect())
}

fn validate_citations(citations: Vec<String>) -> Result<Vec<String>, MemoryError> {
    if citations.len() > MAX_CITATIONS
        || citations
            .iter()
            .any(|c| c.trim().is_empty() || c.len() > MAX_CITATION_LEN)
    {
        return Err(MemoryError::BadRequest(format!(
            "at most {MAX_CITATIONS} citations of 1-{MAX_CITATION_LEN} bytes"
        )));
    }
    Ok(citations
        .into_iter()
        .map(|c| c.trim().to_string())
        .collect())
}

fn validate_seconds(field: &str, seconds: i64) -> Result<i64, MemoryError> {
    if seconds <= 0 || seconds > MAX_SECONDS {
        return Err(MemoryError::BadRequest(format!(
            "{field} must be 1-{MAX_SECONDS} seconds"
        )));
    }
    Ok(seconds)
}

fn rfc3339(at: DateTime<Utc>) -> String {
    at.to_rfc3339()
}

pub(crate) fn entry_response(row: &MemoryEntryRow) -> MemoryEntryResponse {
    MemoryEntryResponse {
        key: row.key.clone(),
        scope: decode_scope(row).unwrap_or(MemoryScope::Global),
        summary: row.summary.clone(),
        body: row.body.clone(),
        data: row.data.clone(),
        tags: row.tags.clone(),
        citations: row.citations.clone(),
        version: row.version,
        stale: row.stale,
        expires_at: row.expires_at.map(rfc3339),
        verified_at: row.verified_at.map(rfc3339),
        claim_expires_at: row
            .claimed_by_task_id
            .as_ref()
            .and(row.claim_expires_at)
            .map(rfc3339),
        claimed_by_task_id: row.claimed_by_task_id.clone(),
        updated_by_task_id: row.updated_by_task_id.clone(),
        created_by_task_id: row.created_by_task_id.clone(),
        created_by_loop_id: row.created_by_loop_id.clone(),
        created_by_user_id: row.created_by_user_id.clone(),
        created_at: rfc3339(row.created_at),
        updated_at: rfc3339(row.updated_at),
    }
}

fn admin_entry_response(row: &AdminMemoryRow) -> AdminMemoryEntryResponse {
    AdminMemoryEntryResponse {
        entry_id: row.entry.entry_id.clone(),
        scope_id: row.entry.scope_id.clone(),
        reads: row.reads,
        last_read_at: row.last_read_at.map(rfc3339),
        listings: row.listings,
        last_listed_at: row.last_listed_at.map(rfc3339),
        entry: entry_response(&row.entry),
    }
}

pub(crate) fn summary_response(row: &MemoryEntryRow) -> MemorySummaryResponse {
    MemorySummaryResponse {
        key: row.key.clone(),
        scope: decode_scope(row).unwrap_or(MemoryScope::Global),
        summary: row.summary.clone(),
        tags: row.tags.clone(),
        version: row.version,
        stale: row.stale,
        expires_at: row.expires_at.map(rfc3339),
        claimed_by_task_id: row.claimed_by_task_id.clone(),
        updated_at: rfc3339(row.updated_at),
    }
}

fn event_response(row: &MemoryEventRow) -> Option<MemoryEventResponse> {
    Some(MemoryEventResponse {
        op: decode_op(row)?,
        version: row.version,
        text: row.text.clone(),
        task_id: row.task_id.clone(),
        created_at: rfc3339(row.created_at),
    })
}

#[cfg(test)]
#[path = "service_tests.rs"]
mod tests;
