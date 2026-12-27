//! The inbound message buffer windows, parsed from `ADAPTER_MESSAGE_BUFFER_SECONDS`
//! and its `_<KIND>` variants.

use moatless_types::adapter::MessageBufferConfig;

use crate::env_reader::EnvReader;

const MESSAGE_BUFFER_ENV: &str = "ADAPTER_MESSAGE_BUFFER_SECONDS";

/// Reads each window named in `keys`, every env var's name, through `env`.
pub(crate) fn parse(keys: impl Iterator<Item = String>, env: &EnvReader) -> MessageBufferConfig {
    let seconds = |key: &str| {
        env.parsed(key, "a number of seconds, zero or more", |raw| {
            raw.parse::<i32>().ok().filter(|seconds| *seconds >= 0)
        })
    };
    let mut config = MessageBufferConfig {
        global_seconds: seconds(MESSAGE_BUFFER_ENV),
        ..MessageBufferConfig::default()
    };
    for key in keys {
        if let Some(kind) = key
            .strip_prefix(MESSAGE_BUFFER_ENV)
            .and_then(|k| k.strip_prefix('_'))
            && let Some(value) = seconds(&key)
        {
            config.per_kind_seconds.insert(kind.to_string(), value);
        }
    }
    config
}
