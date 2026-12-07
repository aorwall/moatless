//! A comment a `moat gh api` POST creates ends with the task's footer.
//!
//! The typed proxy footers what it posts on the backend; a raw `gh api` body
//! reaches GitHub as written, so a review posted this way linked to no task.
//! [`with_footer`] appends the footer to every body the call sends.

use std::io::{Read as _, Write as _};

use moatless_types::adapter::FOOTER_MARKER;

/// GitHub's cap on a comment body, in characters.
const MAX_COMMENT_CHARS: usize = 65_536;

/// The argv to hand `gh`, and the files it names.
pub(super) struct Footered {
    pub(super) args: Vec<String>,
    /// Held until `gh` has run; dropping one deletes the file `args` names.
    _files: Vec<tempfile::NamedTempFile>,
}

/// `args` (starting at `api`) with `footer` appended to the comment bodies it
/// sends: a `body` field, and an `--input` payload's `body` and each of its
/// `comments[].body`.
///
/// A rewritten body goes to `gh` through a file, since one argv string is
/// capped at 128 KiB and a body read from stdin is consumed here.
pub(super) fn with_footer(
    args: Vec<String>,
    footer: &str,
) -> Result<Footered, Box<dyn std::error::Error>> {
    let mut out = Vec::with_capacity(args.len());
    let mut files = Vec::new();
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        let (flag, attached) = split_flag(&arg);
        match flag {
            Some(Flag::Input) => {
                let Some(path) = attached.or_else(|| iter.next()) else {
                    out.push(arg);
                    continue;
                };
                let payload = footered_payload(&read_source(&path)?, footer);
                out.push("--input".to_string());
                out.push(write_temp(&payload, &mut files)?);
            }
            Some(field @ (Flag::Raw | Flag::Typed)) => {
                let Some(pair) = attached.or_else(|| iter.next()) else {
                    out.push(arg);
                    continue;
                };
                if let Some(value) = pair.strip_prefix("body=") {
                    let body = match (field, value.strip_prefix('@')) {
                        (Flag::Typed, Some(path)) => read_source(path)?,
                        _ => value.to_string(),
                    };
                    let path = write_temp(&footered(&body, footer), &mut files)?;
                    out.push("-F".to_string());
                    out.push(format!("body=@{path}"));
                } else {
                    out.push(field.spelling().to_string());
                    out.push(pair);
                }
            }
            None => out.push(arg),
        }
    }
    Ok(Footered {
        args: out,
        _files: files,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Flag {
    /// `-f`/`--raw-field`: the value is sent as written.
    Raw,
    /// `-F`/`--field`: a value starting with `@` names a file, `@-` stdin.
    Typed,
    Input,
}

impl Flag {
    fn spelling(self) -> &'static str {
        match self {
            Self::Raw => "-f",
            Self::Typed => "-F",
            Self::Input => "--input",
        }
    }
}

/// The body-carrying flag `arg` is, and the value attached to it (`-fbody=x`,
/// `--raw-field=body=x`).
fn split_flag(arg: &str) -> (Option<Flag>, Option<String>) {
    for (name, flag) in [
        ("--raw-field", Flag::Raw),
        ("--field", Flag::Typed),
        ("--input", Flag::Input),
    ] {
        if arg == name {
            return (Some(flag), None);
        }
        if let Some(value) = arg.strip_prefix(name).and_then(|r| r.strip_prefix('=')) {
            return (Some(flag), Some(value.to_string()));
        }
    }
    for (name, flag) in [("-f", Flag::Raw), ("-F", Flag::Typed)] {
        if arg == name {
            return (Some(flag), None);
        }
        if let Some(value) = arg.strip_prefix(name) {
            return (Some(flag), Some(value.to_string()));
        }
    }
    (None, None)
}

/// `payload` with the footer on its `body` and each `comments[].body`; left as
/// sent when it is not a JSON object.
fn footered_payload(payload: &str, footer: &str) -> String {
    let Ok(serde_json::Value::Object(mut object)) = serde_json::from_str(payload) else {
        return payload.to_string();
    };
    footer_field(&mut object, footer);
    if let Some(serde_json::Value::Array(comments)) = object.get_mut("comments") {
        for comment in comments {
            if let serde_json::Value::Object(comment) = comment {
                footer_field(comment, footer);
            }
        }
    }
    serde_json::Value::Object(object).to_string()
}

fn footer_field(object: &mut serde_json::Map<String, serde_json::Value>, footer: &str) {
    if let Some(serde_json::Value::String(body)) = object.get_mut("body") {
        *body = footered(body, footer);
    }
}

/// `body` with `footer` appended, unless it is blank (an approval with no
/// text), already carries one, or would pass GitHub's cap with it.
pub(super) fn footered(body: &str, footer: &str) -> String {
    let fits = body.chars().count() + footer.chars().count() <= MAX_COMMENT_CHARS;
    if body.trim().is_empty() || body.contains(FOOTER_MARKER) || !fits {
        return body.to_string();
    }
    format!("{}{footer}", body.trim_end())
}

/// The contents of `path`, or stdin for `-`.
fn read_source(path: &str) -> Result<String, Box<dyn std::error::Error>> {
    if path == "-" {
        let mut text = String::new();
        std::io::stdin().read_to_string(&mut text)?;
        return Ok(text);
    }
    std::fs::read_to_string(path).map_err(|e| format!("failed to read {path}: {e}").into())
}

fn write_temp(
    text: &str,
    files: &mut Vec<tempfile::NamedTempFile>,
) -> Result<String, Box<dyn std::error::Error>> {
    let mut file = tempfile::NamedTempFile::new()?;
    file.write_all(text.as_bytes())?;
    let path = file.path().to_string_lossy().into_owned();
    files.push(file);
    Ok(path)
}

#[cfg(test)]
mod tests;
