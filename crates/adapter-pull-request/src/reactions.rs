//! The reactions a pull request comment accepts.

use moatless_adapter_model::error::{AdapterError, SharedAdapterError};

/// The reaction content a user-supplied emoji name stands for: GitHub's and
/// Forgejo's shared names, plus a few common aliases.
pub fn reaction_content(emoji: &str) -> Result<&'static str, AdapterError> {
    let normalized = emoji.trim().trim_matches(':').to_ascii_lowercase();
    let mapped = match normalized.as_str() {
        "+1" | "thumbsup" | "thumbs_up" => "+1",
        "-1" | "thumbsdown" | "thumbs_down" => "-1",
        "laugh" | "laughing" | "smile" => "laugh",
        "confused" | "thinking" | "thinking_face" => "confused",
        "heart" | "love" | "red_heart" => "heart",
        "hooray" | "tada" | "party" => "hooray",
        "rocket" => "rocket",
        "eyes" | "looking" => "eyes",
        other => {
            return Err(SharedAdapterError::BadRequest(format!(
                "Pull requests do not accept emoji `{other}` (allowed: +1, -1, laugh, confused, heart, hooray, rocket, eyes)"
            )).into());
        }
    };
    Ok(mapped)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_accepts_canonical_and_aliases() {
        assert_eq!(reaction_content("+1").unwrap(), "+1");
        assert_eq!(reaction_content("thumbsup").unwrap(), "+1");
        assert_eq!(reaction_content(":thumbsup:").unwrap(), "+1");
        assert_eq!(reaction_content("THUMBSDOWN").unwrap(), "-1");
        assert_eq!(reaction_content("rocket").unwrap(), "rocket");
        assert_eq!(reaction_content("tada").unwrap(), "hooray");
        assert_eq!(reaction_content("eyes").unwrap(), "eyes");
    }

    #[test]
    fn content_rejects_unknown_names() {
        let err = reaction_content("celebration").unwrap_err();
        assert!(matches!(
            err,
            AdapterError::Shared(SharedAdapterError::BadRequest(_))
        ));
    }
}
