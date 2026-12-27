//! Searching the workspace's file contents, by running ripgrep over it.
//!
//! ripgrep rather than a walk here: the sandbox image ships it, and it already
//! applies each repository's ignore rules the way an agent's own search does.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use ignore::WalkBuilder;
use sandbox_proto::UNBROWSABLE_DIRS;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::Command;
use tracing::warn;

use super::binary::starts_binary;
use super::links::linked_file;

const DEFAULT_MAX_RESULTS: usize = 100;
const HARD_MAX_RESULTS: usize = 500;

/// How long a search runs before it answers with what it has, truncated.
const SEARCH_DEADLINE: Duration = Duration::from_secs(15);

/// The most matching lines one file contributes, so one generated file cannot
/// fill the page. ripgrep is asked for one more, to tell when some are left out.
const MAX_MATCHES_PER_FILE: usize = 20;

/// Larger files are skipped: they are generated or data, not code to read.
const MAX_FILE_BYTES: u64 = 1024 * 1024;

/// The most characters of a matching line carried; ranges past the cut drop.
const MAX_LINE_CHARS: usize = 500;

/// How long [`unwalked_links`] looks for links before the search goes without.
const LINKS_DEADLINE: Duration = Duration::from_secs(2);

/// The most links one search reads, which bounds ripgrep's argument list.
const MAX_LINKS: usize = 1_000;

/// One content search, as the client asked for it.
#[derive(Debug)]
pub struct ContentQuery<'a> {
    /// Searched as written; whitespace is significant.
    pub query: &'a str,
    pub case_sensitive: bool,
    pub whole_word: bool,
    pub use_regex: bool,
    /// 0 asks for the default.
    pub max_results: i32,
}

/// One matching line.
#[derive(Debug, PartialEq, Eq)]
pub struct ContentMatch {
    /// Workspace-relative.
    pub path: String,
    pub line_number: u32,
    pub line_content: String,
    /// UTF-16 code-unit offsets into `line_content`, end exclusive.
    pub ranges: Vec<(u32, u32)>,
}

#[derive(Debug, Default)]
pub struct ContentSearch {
    pub matches: Vec<ContentMatch>,
    pub truncated: bool,
    /// Why the query is not a valid pattern; the search then ran it literally.
    pub regex_error: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum ContentSearchError {
    #[error("ripgrep is not installed in this sandbox")]
    NotInstalled,
    #[error("ripgrep failed: {0}")]
    Failed(String),
}

/// Up to `query.max_results` matching lines in `workspace_dir`.
///
/// An invalid pattern is searched as a literal instead, and says why in
/// [`ContentSearch::regex_error`], as the reference server does.
pub async fn search_contents(
    workspace_dir: &str,
    query: &ContentQuery<'_>,
) -> Result<ContentSearch, ContentSearchError> {
    if query.query.is_empty() {
        return Ok(ContentSearch::default());
    }
    let max = match query.max_results {
        n if n <= 0 => DEFAULT_MAX_RESULTS,
        n => usize::try_from(n).map_or(HARD_MAX_RESULTS, |n| n.min(HARD_MAX_RESULTS)),
    };
    let workspace = PathBuf::from(workspace_dir);
    let links = tokio::task::spawn_blocking(move || unwalked_links(&workspace))
        .await
        .map_err(|error| ContentSearchError::Failed(error.to_string()))?;

    let mut search = match ripgrep(workspace_dir, query, query.use_regex, &links.paths, max).await?
    {
        Outcome::Searched(search) => search,
        Outcome::BadPattern(reason) => {
            match ripgrep(workspace_dir, query, false, &links.paths, max).await? {
                Outcome::Searched(search) => ContentSearch {
                    regex_error: Some(reason),
                    ..search
                },
                Outcome::BadPattern(reason) => return Err(ContentSearchError::Failed(reason)),
            }
        }
    };
    search.truncated |= links.truncated;
    Ok(search)
}

/// Whether the regex `pattern` spells out a carriage return: as itself, `\r`,
/// or a hex escape such as `\x0D`, `\u000D` or `\x{D}`.
fn names_carriage_return(pattern: &str) -> bool {
    let mut rest = pattern;
    while let Some(at) = rest.find(['\r', '\\']) {
        let mut escape = rest[at..].chars();
        if escape.next() == Some('\r') {
            return true;
        }
        let digits = match escape.next() {
            Some('r') => return true,
            Some('x') => 2,
            Some('u') => 4,
            Some('U') => 8,
            _ => 0,
        };
        rest = escape.as_str();
        let hex = match rest.strip_prefix('{').and_then(|rest| rest.split_once('}')) {
            Some((braced, _)) if digits > 0 => Some(braced),
            _ => rest.get(..digits),
        };
        if hex.is_some_and(|hex| u32::from_str_radix(hex, 16) == Ok(0xD)) {
            return true;
        }
    }
    false
}

#[derive(Default)]
struct Links {
    /// Workspace-relative.
    paths: Vec<PathBuf>,
    truncated: bool,
}

/// Links to files the walk does not reach on its own, one for each, as
/// [`linked_file`] allows them. A link to a walked file would report each of its
/// lines twice.
fn unwalked_links(workspace: &Path) -> Links {
    let deadline = Instant::now() + LINKS_DEADLINE;
    let Ok(workspace) = workspace.canonicalize() else {
        return Links::default();
    };
    // The files ripgrep walks, by the rules it applies.
    let walk = || {
        WalkBuilder::new(&workspace)
            .hidden(false)
            .add_custom_ignore_filename(".rgignore")
            .filter_entry(|entry| !UNBROWSABLE_DIRS.iter().any(|dir| entry.file_name() == *dir))
            .sort_by_file_name(Ord::cmp)
            .build()
            .flatten()
    };

    let out_of_time = Links {
        paths: Vec::new(),
        truncated: true,
    };

    let mut links = BTreeMap::new();
    for entry in walk() {
        if Instant::now() > deadline {
            return out_of_time;
        }
        if entry.file_type().is_some_and(|kind| kind.is_symlink())
            && let Some(target) = linked_file(&workspace, entry.path())
        {
            links.entry(target).or_insert_with(|| entry.into_path());
        }
    }
    if !links.is_empty() {
        for entry in walk() {
            if Instant::now() > deadline {
                return out_of_time;
            }
            links.remove(entry.path());
        }
    }
    // ripgrep reads a file it is named whatever its size, and past a NUL.
    links.retain(|target, _| {
        target
            .metadata()
            .is_ok_and(|metadata| metadata.len() <= MAX_FILE_BYTES)
            && !starts_binary(target)
    });
    let truncated = links.len() > MAX_LINKS;
    let paths = links
        .into_values()
        .take(MAX_LINKS)
        .filter_map(|link| link.strip_prefix(&workspace).ok().map(Path::to_path_buf))
        .collect();
    Links { paths, truncated }
}

enum Outcome {
    Searched(ContentSearch),
    BadPattern(String),
}

async fn ripgrep(
    workspace_dir: &str,
    query: &ContentQuery<'_>,
    regex: bool,
    links: &[PathBuf],
    max: usize,
) -> Result<Outcome, ContentSearchError> {
    let mut command = Command::new("rg");
    command
        .current_dir(workspace_dir)
        .args(["--json", "--no-config", "--hidden"])
        .args(["--max-count", &(MAX_MATCHES_PER_FILE + 1).to_string()])
        .args(["--max-filesize", &MAX_FILE_BYTES.to_string()])
        .arg(if query.case_sensitive {
            "--case-sensitive"
        } else {
            "--ignore-case"
        });
    for dir in UNBROWSABLE_DIRS {
        command.arg("--glob").arg(format!("!{dir}"));
    }
    if query.whole_word {
        command.arg("--word-regexp");
    }
    if !regex {
        command.arg("--fixed-strings");
    } else if !names_carriage_return(query.query) {
        // Lets `$` match before `\r\n`. A pattern that names the return handles
        // those lines itself, and with this flag `foo\r?$` finds nothing in them.
        command.arg("--crlf");
    }
    // An explicit path: given none and a non-terminal stdin, ripgrep searches
    // stdin instead of the directory.
    command
        .arg("--regexp")
        .arg(query.query)
        .args(["--", "."])
        .args(links)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = command.spawn().map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => ContentSearchError::NotInstalled,
        _ => ContentSearchError::Failed(error.to_string()),
    })?;
    let (Some(stdout), Some(mut stderr)) = (child.stdout.take(), child.stderr.take()) else {
        return Err(ContentSearchError::Failed("no output pipes".into()));
    };
    // Drained beside stdout: a child blocked writing a full stderr pipe would
    // never close stdout.
    let stderr = tokio::spawn(async move {
        let mut text = String::new();
        let _ = stderr.read_to_string(&mut text).await;
        text
    });

    let mut lines = BufReader::new(stdout).lines();
    let mut matches = Vec::new();
    let mut truncated = false;
    let mut stopped = false;
    // ripgrep prints one file's matches together.
    let mut in_file = 0;
    let mut last_path = String::new();
    let deadline = tokio::time::sleep(SEARCH_DEADLINE);
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            line = lines.next_line() => match line {
                Ok(Some(line)) => {
                    let Some(found) = parse_match(&line) else { continue };
                    if found.path != last_path {
                        last_path.clone_from(&found.path);
                        in_file = 0;
                    }
                    in_file += 1;
                    if in_file > MAX_MATCHES_PER_FILE {
                        truncated = true;
                        continue;
                    }
                    if matches.len() == max {
                        stopped = true;
                        break;
                    }
                    matches.push(found);
                }
                Ok(None) => break,
                Err(error) => return Err(ContentSearchError::Failed(error.to_string())),
            },
            () = &mut deadline => {
                stopped = true;
                break;
            }
        }
    }
    if stopped {
        let _ = child.kill().await;
        stderr.abort();
        return Ok(Outcome::Searched(ContentSearch {
            matches,
            truncated: true,
            regex_error: None,
        }));
    }

    let status = child
        .wait()
        .await
        .map_err(|error| ContentSearchError::Failed(error.to_string()))?;
    let stderr = stderr.await.unwrap_or_default();
    // Exit 2 is any error, including an unreadable file met beside matches;
    // only a pattern ripgrep could not parse makes the search itself wrong.
    if status.code() == Some(2) {
        if stderr.contains("regex parse error") {
            return Ok(Outcome::BadPattern(stderr.trim().to_string()));
        }
        warn!(stderr = %stderr.trim(), "ripgrep reported errors during a content search");
    }
    Ok(Outcome::Searched(ContentSearch {
        matches,
        truncated,
        regex_error: None,
    }))
}

/// One `match` message of ripgrep's JSON output. A path that is not UTF-8
/// arrives as base64 `bytes` and is skipped; such a line is read lossily.
fn parse_match(line: &str) -> Option<ContentMatch> {
    let message: Value = serde_json::from_str(line).ok()?;
    if message.get("type")?.as_str()? != "match" {
        return None;
    }
    let data = message.get("data")?;
    let path = data.pointer("/path/text")?.as_str()?;
    let path = path.strip_prefix("./").unwrap_or(path);
    let lines = data.get("lines")?;
    let line: Cow<'_, [u8]> = match lines.get("text").and_then(Value::as_str) {
        Some(text) => text.as_bytes().into(),
        None => BASE64_STANDARD
            .decode(lines.get("bytes")?.as_str()?)
            .ok()?
            .into(),
    };
    let line = line
        .strip_suffix(b"\n")
        .map_or(&*line, |line| line.strip_suffix(b"\r").unwrap_or(line));
    // No character is longer than four bytes, so this holds all that is kept.
    let line = &line[..line.len().min(MAX_LINE_CHARS * 4)];
    let line_number = u32::try_from(data.get("line_number")?.as_u64()?).ok()?;

    let line_content: String = String::from_utf8_lossy(line)
        .chars()
        .take(MAX_LINE_CHARS)
        .collect();
    let length = utf16_length(&line_content);
    let offset = |submatch: &Value, end: &str| {
        let byte = usize::try_from(submatch.get(end)?.as_u64()?).ok()?;
        let before = String::from_utf8_lossy(&line[..byte.min(line.len())]);
        Some(utf16_length(&before).min(length))
    };
    let ranges = data
        .get("submatches")?
        .as_array()?
        .iter()
        // They come in order, and a minified line may hold tens of thousands.
        .take_while(|submatch| {
            let start = submatch.get("start").and_then(Value::as_u64);
            start.is_some_and(|start| start < line.len() as u64)
        })
        .filter_map(|submatch| {
            let (start, end) = (offset(submatch, "start")?, offset(submatch, "end")?);
            (start < end).then_some((start, end))
        })
        .collect();
    Some(ContentMatch {
        path: path.to_string(),
        line_number,
        line_content,
        ranges,
    })
}

/// `text`'s length in the units the client indexes its strings by.
fn utf16_length(text: &str) -> u32 {
    u32::try_from(text.encode_utf16().count()).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn query(text: &str) -> ContentQuery<'_> {
        ContentQuery {
            query: text,
            case_sensitive: false,
            whole_word: false,
            use_regex: false,
            max_results: 0,
        }
    }

    #[test]
    fn a_match_s_ranges_count_utf16_units_not_bytes() {
        let line = r#"{"type":"match","data":{"path":{"text":"./src/a.ts"},"lines":{"text":"const 計画 = plan;\n"},"line_number":3,"submatches":[{"match":{"text":"plan"},"start":15,"end":19}]}}"#;
        assert_eq!(
            parse_match(line),
            Some(ContentMatch {
                path: "src/a.ts".into(),
                line_number: 3,
                line_content: "const 計画 = plan;".into(),
                ranges: vec![(11, 15)],
            })
        );
    }

    #[test]
    fn a_line_past_the_cap_is_cut_and_keeps_only_ranges_inside_it() {
        let text = format!("{}needle", "x".repeat(MAX_LINE_CHARS));
        let line = serde_json::json!({
            "type": "match",
            "data": {
                "path": {"text": "./long.txt"},
                "lines": {"text": text},
                "line_number": 1,
                "submatches": [{"start": MAX_LINE_CHARS, "end": MAX_LINE_CHARS + 6}],
            }
        })
        .to_string();
        let found = parse_match(&line).expect("a match");
        assert_eq!(found.line_content.chars().count(), MAX_LINE_CHARS);
        assert!(found.ranges.is_empty());
    }

    #[test]
    fn a_carriage_return_is_recognized_however_it_is_spelled() {
        for pattern in [
            r"foo\r?$",
            r"\\\r",
            "a\rb",
            r"\x0d$",
            r"\x0D",
            r"\u000D",
            r"\U0000000D",
            r"\x{d}",
            r"\u{00D}",
        ] {
            assert!(names_carriage_return(pattern), "{pattern}");
        }
        for pattern in [
            "foo$",
            r"C:\\repo$",
            r"\x0a",
            r"\x",
            r"\",
            r"\d{13}",
            r"\é",
            "0D",
        ] {
            assert!(!names_carriage_return(pattern), "{pattern}");
        }
    }

    /// Against a real ripgrep, because what is under test is which files it
    /// reads and what it prints.
    mod against_ripgrep {
        use super::*;

        fn workspace() -> TempDir {
            let workspace = TempDir::new().expect("a temp dir");
            let repo = workspace.path().join("repo");
            std::fs::create_dir_all(repo.join(".git")).expect("a repository marker");
            std::fs::write(repo.join(".gitignore"), "build/\n").expect("ignore rules");
            std::fs::create_dir_all(repo.join("build")).expect("an ignored dir");
            std::fs::write(repo.join("build/out.js"), "let needle = 1;\n").expect("ignored");
            std::fs::write(
                repo.join("main.rs"),
                "fn main() {\n    let needle = 1;\n    let needles = 2;\n}\n",
            )
            .expect("a source file");
            workspace
        }

        fn root(workspace: &TempDir) -> &str {
            workspace.path().to_str().expect("a utf-8 temp path")
        }

        #[tokio::test]
        async fn matches_are_workspace_relative_and_skip_ignored_files() {
            let workspace = workspace();
            let found = search_contents(root(&workspace), &query("needle"))
                .await
                .expect("ripgrep ran");
            let lines: Vec<(&str, u32)> = found
                .matches
                .iter()
                .map(|found| (found.path.as_str(), found.line_number))
                .collect();
            assert_eq!(lines, vec![("repo/main.rs", 2), ("repo/main.rs", 3)]);
            assert_eq!(found.matches[0].ranges, vec![(8, 14)]);
            assert!(!found.truncated);
        }

        #[tokio::test]
        async fn a_whole_word_query_skips_a_longer_word() {
            let workspace = workspace();
            let found = search_contents(
                root(&workspace),
                &ContentQuery {
                    whole_word: true,
                    ..query("needle")
                },
            )
            .await
            .expect("ripgrep ran");
            assert_eq!(found.matches.len(), 1);
            assert_eq!(found.matches[0].line_number, 2);
        }

        #[tokio::test]
        async fn the_cap_truncates() {
            let workspace = workspace();
            let found = search_contents(
                root(&workspace),
                &ContentQuery {
                    max_results: 1,
                    ..query("needle")
                },
            )
            .await
            .expect("ripgrep ran");
            assert_eq!(found.matches.len(), 1);
            assert!(found.truncated);
        }

        #[tokio::test]
        async fn an_invalid_pattern_is_searched_literally_and_says_why() {
            let workspace = workspace();
            std::fs::write(workspace.path().join("repo/odd.txt"), "call(needle\n")
                .expect("a file holding the literal");
            let found = search_contents(
                root(&workspace),
                &ContentQuery {
                    use_regex: true,
                    ..query("(needle")
                },
            )
            .await
            .expect("ripgrep ran");
            assert!(found.regex_error.is_some());
            assert_eq!(found.matches.len(), 1);
            assert_eq!(found.matches[0].path, "repo/odd.txt");
        }

        async fn regex_lines(workspace: &TempDir, pattern: &str) -> Vec<String> {
            search_contents(
                root(workspace),
                &ContentQuery {
                    use_regex: true,
                    ..query(pattern)
                },
            )
            .await
            .expect("ripgrep ran")
            .matches
            .into_iter()
            .map(|found| found.line_content)
            .collect()
        }

        #[tokio::test]
        async fn a_line_end_matches_before_either_line_ending() {
            let workspace = workspace();
            std::fs::write(workspace.path().join("dos.txt"), "a foo\r\nfoo b\r\n").unwrap();
            std::fs::write(workspace.path().join("unix.txt"), "a foo\nfoo b\n").unwrap();
            for pattern in ["foo$", r"foo\r?$"] {
                assert_eq!(
                    regex_lines(&workspace, pattern).await,
                    ["a foo", "a foo"],
                    "{pattern}"
                );
            }
            // A pattern that spells the return out still finds it.
            for pattern in [r"foo\r$", r"foo\x0d$"] {
                assert_eq!(
                    regex_lines(&workspace, pattern).await,
                    ["a foo"],
                    "{pattern}"
                );
            }
            std::fs::write(workspace.path().join("dos.txt"), "cd C:\\repo\r\n").unwrap();
            assert_eq!(regex_lines(&workspace, r"C:\\repo$").await, [r"cd C:\repo"]);
        }

        #[tokio::test]
        async fn a_line_that_is_not_utf_8_is_found() {
            let workspace = workspace();
            std::fs::write(workspace.path().join("latin1.txt"), b"caf\xe9 needle\r\n").unwrap();
            let found = search_contents(root(&workspace), &query("needle"))
                .await
                .expect("ripgrep ran");
            let line = found
                .matches
                .iter()
                .find(|found| found.path == "latin1.txt")
                .expect("the Latin-1 line");
            assert_eq!(line.line_content, "caf\u{fffd} needle");
            assert_eq!(line.ranges, vec![(5, 11)]);
        }

        #[tokio::test]
        async fn a_file_past_its_share_truncates_and_the_rest_are_still_searched() {
            let workspace = workspace();
            let write = |count: usize| {
                std::fs::write(workspace.path().join("many.txt"), "needle\n".repeat(count))
                    .unwrap();
            };
            for (lines, truncated) in [(20, false), (21, true)] {
                write(lines);
                let found = search_contents(root(&workspace), &query("needle"))
                    .await
                    .expect("ripgrep ran");
                let in_file = |path: &str| found.matches.iter().filter(|m| m.path == path).count();
                assert_eq!(in_file("many.txt"), 20, "{lines}");
                assert_eq!(in_file("repo/main.rs"), 2, "{lines}");
                assert_eq!(found.truncated, truncated, "{lines}");
            }
        }

        #[tokio::test]
        async fn a_link_is_searched_once_and_only_inside_the_workspace() {
            let outside = TempDir::new().unwrap();
            std::fs::write(outside.path().join("secret.txt"), "needle\n").unwrap();
            let workspace = workspace();
            let at = |name: &str| workspace.path().join(name);
            std::fs::write(at("repo/.git/config"), "needle\n").unwrap();
            std::fs::write(at("repo/build/large.js"), "needle\n".repeat(200_000)).unwrap();
            std::fs::write(at("repo/build/data.bin"), b"\0needle\n").unwrap();
            for (target, name) in [
                ("repo/build/out.js", "generated.js"),
                ("repo/build/out.js", "generated-again.js"),
                ("repo/main.rs", "main-link.rs"),
                ("repo/.git/config", "config-link"),
                ("repo/build/large.js", "large-link.js"),
                ("repo/build/data.bin", "data-link"),
                ("repo", "dir-link"),
                (".", "loop"),
                ("self", "self"),
            ] {
                std::os::unix::fs::symlink(target, at(name)).unwrap();
            }
            std::os::unix::fs::symlink(outside.path(), at("outside-dir")).unwrap();
            std::os::unix::fs::symlink(outside.path().join("secret.txt"), at("outside")).unwrap();

            let found = search_contents(root(&workspace), &query("needle"))
                .await
                .expect("ripgrep ran");
            let mut paths: Vec<&str> = found.matches.iter().map(|m| m.path.as_str()).collect();
            paths.sort_unstable();
            assert_eq!(
                paths,
                ["generated-again.js", "repo/main.rs", "repo/main.rs"]
            );
        }
    }
}
