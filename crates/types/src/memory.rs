//! Memory vocabulary: the scopes an entry can belong to and what was done to it.

crate::string_enum!(
    /// Which Tasks share a memory entry. The scope's id is never named by a
    /// caller: it comes from the Task the request is made for.
    MemoryScope [Hash] {
        /// The calling Task only.
        Task => "task",
        /// Every Task the calling Task's Loop fires.
        Loop => "loop",
        /// Every Task in the calling Task's Workspace.
        Workspace => "workspace",
        /// Every Task against the calling Task's repository.
        Repository => "repository",
        /// Every Task of the calling Task's owner.
        User => "user",
        /// Every Task.
        Global => "global",
    }
);

crate::string_enum!(
    /// A write recorded in a memory entry's history.
    MemoryOp {
        Put => "put",
        Append => "append",
        Verify => "verify",
        Claim => "claim",
        Release => "release",
        /// An admin's delete: the only event that outlives its entry.
        Delete => "delete",
    }
);

/// Longest memory key, in bytes.
pub const MAX_MEMORY_KEY_LEN: usize = 200;

/// Whether `key` is a memory key: ASCII letters, digits and `:._/-`, starting
/// with a letter or digit, at most [`MAX_MEMORY_KEY_LEN`] bytes.
pub fn is_valid_key(key: &str) -> bool {
    key.len() <= MAX_MEMORY_KEY_LEN
        && key
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric())
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, ':' | '.' | '_' | '/' | '-'))
}

/// The scope a `memory.preload` pattern reads, and its key pattern there.
///
/// `@workspace:<pattern>` and `@repository:<pattern>` name a shared scope,
/// anything else is the Loop's own. `None` for an `@` naming any other
/// scope: `user`, `task` and `global` are never preloaded, deliberately, as
/// a preload puts their text in a prompt nobody asked for it in.
pub fn preload_scope(pattern: &str) -> Option<(MemoryScope, &str)> {
    let Some(scoped) = pattern.strip_prefix('@') else {
        return Some((MemoryScope::Loop, pattern));
    };
    let (scope, rest) = scoped.split_once(':')?;
    match scope.parse().ok()? {
        scope @ (MemoryScope::Loop | MemoryScope::Workspace | MemoryScope::Repository) => {
            Some((scope, rest))
        }
        _ => None,
    }
}

/// Why a LOOP.md `memory.preload` pattern is unusable, if it is.
///
/// A pattern is an exact key or a key prefix ending in `*`, optionally under
/// a [`preload_scope`]. A bare `*` is refused because it would preload every
/// visible entry.
pub fn preload_pattern_error(pattern: &str) -> Option<String> {
    let Some((_, within)) = preload_scope(pattern) else {
        return Some(format!(
            "memory.preload pattern {pattern:?} may name only `@workspace:`, `@repository:` \
             or `@loop:`"
        ));
    };
    let key = within.strip_suffix('*').unwrap_or(within);
    (!is_valid_key(key)).then(|| {
        format!(
            "memory.preload pattern {pattern:?} must be a key or a key prefix ending in `*`: \
             ASCII letters, digits and ':._/-', starting with a letter or digit"
        )
    })
}

/// `patterns` unchanged, or why the first unusable one is unusable.
pub fn checked_preload(patterns: Vec<String>) -> Result<Vec<String>, String> {
    match patterns.iter().find_map(|p| preload_pattern_error(p)) {
        Some(e) => Err(e),
        None => Ok(patterns),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_ascii_words_and_separators() {
        assert!(is_valid_key("triage:SP-123"));
        assert!(is_valid_key("repo/ci_flaky.v2"));
        assert!(!is_valid_key(""));
        assert!(!is_valid_key(":leading"));
        assert!(!is_valid_key("has space"));
        assert!(!is_valid_key(&"k".repeat(MAX_MEMORY_KEY_LEN + 1)));
    }

    #[test]
    fn a_preload_pattern_is_a_key_or_a_prefix_but_never_everything() {
        assert!(preload_pattern_error("ci:flaky").is_none());
        assert!(preload_pattern_error("triage:*").is_none());
        assert!(preload_pattern_error("*").is_some());
        assert!(preload_pattern_error("").is_some());
        assert!(preload_pattern_error("bad key*").is_some());
    }

    #[test]
    fn a_preload_pattern_may_name_a_shared_scope_but_not_a_private_one() {
        assert_eq!(
            preload_scope("@repository:deploy:*"),
            Some((MemoryScope::Repository, "deploy:*"))
        );
        assert_eq!(
            preload_scope("ci:flaky"),
            Some((MemoryScope::Loop, "ci:flaky"))
        );
        assert!(preload_pattern_error("@workspace:conventions:*").is_none());
        assert!(preload_pattern_error("@global:x").is_some());
        assert!(preload_pattern_error("@user:x").is_some());
        assert!(preload_pattern_error("@workspace:*").is_some());
    }
}
