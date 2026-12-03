//! Token and cost totals summed from the metrics each Turn recorded.

use moatless_core::db::DbPool;
use moatless_types::access_control::ScopeContext;
use moatless_types::agent::AgentProfile;

/// The days a usage read covers, already validated.
#[derive(Debug, Clone, PartialEq)]
pub struct UsageWindow {
    pub since_day: String,
    pub until_day: String,
    /// IANA zone the days are bucketed in. An offset would be wrong for any
    /// window crossing a DST boundary.
    pub time_zone: String,
    /// Bucket by hour instead of by day.
    pub hourly: bool,
}

/// One `(day, agent profile, model)` cell of usage, already aggregated.
///
/// Token fields are disjoint: `uncached_input_tokens`, `cached_input_tokens`
/// and `cache_creation_tokens` sum to the total input; `reasoning_tokens` is a
/// subset of `output_tokens`, never added on top.
#[derive(Debug, Clone, PartialEq)]
pub struct UsageBucket {
    /// `YYYY-MM-DD` in the window's time zone.
    pub day: String,
    /// RFC3339 start of the hour, present only for an hourly window.
    pub hour_start: Option<String>,
    /// The Task's agent profile.
    pub agent_profile: AgentProfile,
    pub model: String,
    pub uncached_input_tokens: i64,
    pub cached_input_tokens: i64,
    pub cache_creation_tokens: i64,
    pub output_tokens: i64,
    pub reasoning_tokens: i64,
    /// What the provider itself reported for these tokens, summed.
    pub cost_usd: f64,
    /// Turns that contributed.
    pub records: i64,
    /// Turns whose tokens are counted and whose cost the provider never
    /// reported.
    pub unpriced_records: i64,
    /// Distinct Tasks.
    pub sessions: i64,
}

/// What one Turn's stored metrics say it cost, in USD: the per-model costs
/// when `modelUsage` has them, else `totalCostUsd`. The same rule as
/// `usage_dao::buckets`; an unpriced Turn costs 0.
pub fn turn_cost_usd(metrics: &serde_json::Value) -> f64 {
    if let Some(models) = metrics.get("modelUsage").and_then(|m| m.as_object()) {
        return models
            .values()
            .filter_map(|model| model.get("costUSD").and_then(serde_json::Value::as_f64))
            .sum();
    }
    metrics
        .get("totalCostUsd")
        .and_then(serde_json::Value::as_f64)
        .unwrap_or(0.0)
}

/// Per-model usage over the Turns a viewer may read.
///
/// The agent runs in a Sandbox pod that gets deleted, so the totals it
/// reported, kept in `task_turns.metrics`, are the only lasting record.
pub struct TurnUsage {
    pool: DbPool,
}

impl TurnUsage {
    pub(crate) fn new(pool: DbPool) -> Self {
        Self { pool }
    }

    /// The buckets for `window`, ordered by day, agent profile and model.
    pub async fn buckets(
        &self,
        viewer: &ScopeContext,
        window: &UsageWindow,
    ) -> Result<Vec<UsageBucket>, sqlx::Error> {
        super::usage_dao::buckets(&self.pool, viewer, window).await
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::turn_cost_usd;

    #[test]
    fn a_turn_costs_its_models_else_its_total() {
        let per_model = json!({
            "totalCostUsd": 9.0,
            "modelUsage": {"opus": {"costUSD": 1.5}, "haiku": {"costUSD": 0.25}, "unpriced": {}}
        });
        assert!((turn_cost_usd(&per_model) - 1.75).abs() < f64::EPSILON);
        assert!((turn_cost_usd(&json!({"totalCostUsd": 0.5})) - 0.5).abs() < f64::EPSILON);
        assert!(turn_cost_usd(&json!({"usage": {}})).abs() < f64::EPSILON);
    }
}
