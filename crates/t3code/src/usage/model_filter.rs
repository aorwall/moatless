//! `UsageSummaryInput.modelFilter`: which models a usage summary keeps.
//!
//! Ports `keepsUsageRecord` and `canonicalModelFilter` from T3's
//! `apps/server/src/usage/usageAggregation.ts`.

use serde::{Deserialize, Serialize};

/// Matches a provider's model ID; a selector without a provider matches any.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UsageModelSelector {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    provider: Option<String>,
    model: String,
}

impl UsageModelSelector {
    fn matches(&self, provider: &str, model: &str) -> bool {
        self.model == model.trim() && self.provider.as_deref().is_none_or(|p| p == provider)
    }

    /// The key T3 sorts and dedupes by, so both servers echo one form.
    fn key(&self) -> String {
        serde_json::json!([self.provider, self.model]).to_string()
    }
}

/// Keeps buckets matching `include` (all when absent) and not matching
/// `exclude`. An empty `include` keeps nothing; an empty `exclude` drops
/// nothing.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UsageModelFilter {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    include: Option<Vec<UsageModelSelector>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    exclude: Option<Vec<UsageModelSelector>>,
}

impl UsageModelFilter {
    /// The form the summary echoes, or `None` when the filter keeps every
    /// bucket and so reads as unfiltered.
    pub(crate) fn canonical(self) -> Option<Self> {
        let exclude = self
            .exclude
            .filter(|e| !e.is_empty())
            .map(canonical_selectors);
        let include = self.include.map(canonical_selectors);
        if include.is_none() && exclude.is_none() {
            return None;
        }
        Some(Self { include, exclude })
    }

    /// `provider` is the usage kind a bucket reports under, `model` its
    /// original model ID.
    pub(crate) fn keeps(&self, provider: &str, model: &str) -> bool {
        let matches = |selectors: &Option<Vec<UsageModelSelector>>| {
            selectors
                .as_ref()
                .map(|all| all.iter().any(|s| s.matches(provider, model)))
        };
        matches(&self.include).unwrap_or(true) && !matches(&self.exclude).unwrap_or(false)
    }
}

/// Deduped and sorted by [`UsageModelSelector::key`] in code-unit order, which
/// is byte order for the UTF-8 these keys are.
fn canonical_selectors(selectors: Vec<UsageModelSelector>) -> Vec<UsageModelSelector> {
    let mut keyed: Vec<(String, UsageModelSelector)> =
        selectors.into_iter().map(|s| (s.key(), s)).collect();
    keyed.sort_by(|(a, _), (b, _)| a.cmp(b));
    keyed.dedup_by(|(a, _), (b, _)| a == b);
    keyed.into_iter().map(|(_, s)| s).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn filter(value: Value) -> UsageModelFilter {
        serde_json::from_value(value).expect("a UsageModelFilter")
    }

    #[test]
    fn an_empty_exclude_and_no_include_reads_as_unfiltered() {
        assert_eq!(filter(json!({"exclude": []})).canonical(), None);
        assert_eq!(filter(json!({})).canonical(), None);
    }

    #[test]
    fn an_empty_include_keeps_nothing() {
        let keep_nothing = filter(json!({"include": []}))
            .canonical()
            .expect("filtered");
        assert!(!keep_nothing.keeps("claude", "claude-opus-4-8"));
    }

    #[test]
    fn a_selector_without_a_provider_matches_every_provider() {
        let any = filter(json!({"include": [{"model": "m"}]}));
        assert!(any.keeps("claude", "m"));
        assert!(any.keeps("codex", " m "));
        assert!(!any.keeps("codex", "n"));
    }

    #[test]
    fn a_provider_selector_matches_only_that_provider() {
        let claude = filter(json!({"exclude": [{"provider": "claude", "model": "m"}]}));
        assert!(!claude.keeps("claude", "m"));
        assert!(claude.keeps("codex", "m"));
    }

    /// The order T3's own server echoes: `"` sorts before `n`, so selectors
    /// with a provider come before those without.
    #[test]
    fn the_echoed_form_is_deduped_and_sorted_as_t3_sorts_it() {
        let canonical = filter(json!({"include": [
            {"model": "orbit-2"},
            {"provider": "codex", "model": "drift-9"},
            {"provider": "claude", "model": "orbit-1"},
            {"model": "orbit-2"},
        ]}))
        .canonical();
        assert_eq!(
            serde_json::to_value(canonical).expect("json"),
            json!({"include": [
                {"provider": "claude", "model": "orbit-1"},
                {"provider": "codex", "model": "drift-9"},
                {"model": "orbit-2"},
            ]})
        );
    }
}
