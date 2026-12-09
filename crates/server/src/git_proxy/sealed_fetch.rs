//! Which branches a fetch wants, for the Sealed fetch check: the wanted object
//! ids in an `upload-pack` request, matched against the host's advertisement.
//!
//! The default branch is the one the advertisement's `symref=HEAD:` names,
//! deliberately rather than branch protection: that needs a provider API call
//! per fetch, and Forgejo answers it only to a repository admin.

use std::collections::BTreeSet;

/// A host's v0 `info/refs?service=git-upload-pack` answer, read for its refs.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Advertisement {
    /// The ref `HEAD` points at, e.g. `refs/heads/main`.
    pub head: Option<String>,
    /// `(object id, ref name)`, as advertised.
    pub refs: Vec<(String, String)>,
}

/// What one `upload-pack` request asks for.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Wants {
    /// `want <oid>` lines, v0 and v2.
    pub oids: Vec<String>,
    /// v2 `want-ref <ref>` lines.
    pub refs: Vec<String>,
}

impl Wants {
    /// The same for every negotiation round of one fetch, which each repeat
    /// every want, however the fetch ends. `fetcher` names the sandbox and the
    /// repository: a `want-ref` names a ref, which any repository may have.
    pub(crate) fn key(&self, fetcher: &str) -> String {
        let mut wanted: Vec<&str> = self
            .oids
            .iter()
            .chain(&self.refs)
            .map(String::as_str)
            .collect();
        wanted.sort_unstable();
        wanted.dedup();
        format!("{fetcher} {}", wanted.join(" "))
    }
}

/// One wanted ref and how the Sealed check sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Fetched {
    /// The ref name, or the bare object id when no advertised ref has it.
    pub name: String,
    pub default: bool,
    pub own: bool,
}

/// The pkt-line payloads of `body` up to its end, skipping flush, delim and
/// response-end packets. `None` when a length does not parse or overruns.
fn payloads(body: &[u8]) -> Option<Vec<&[u8]>> {
    let mut out = Vec::new();
    let mut at = 0;
    while at < body.len() {
        let len = std::str::from_utf8(body.get(at..at + 4)?).ok()?;
        let len = usize::from_str_radix(len, 16).ok()?;
        if len < 4 {
            at += 4;
            continue;
        }
        out.push(body.get(at + 4..at + len)?);
        at += len;
    }
    Some(out)
}

/// Reads a v0 advertisement; `None` when it is not pkt-lines.
pub(crate) fn advertisement(body: &[u8]) -> Option<Advertisement> {
    let mut advert = Advertisement::default();
    for line in payloads(body)? {
        let line = String::from_utf8_lossy(line);
        let line = line.trim_end_matches('\n');
        if line.starts_with('#') {
            continue;
        }
        let (named, capabilities) = line.split_once('\0').unwrap_or((line, ""));
        if let Some(target) = capabilities
            .split(' ')
            .find_map(|c| c.strip_prefix("symref=HEAD:"))
        {
            advert.head = Some(target.to_string());
        }
        if let Some((oid, name)) = named.split_once(' ') {
            advert.refs.push((oid.to_string(), name.to_string()));
        }
    }
    Some(advert)
}

/// Reads the wants of an uncompressed `upload-pack` request, v0 or v2.
pub(crate) fn wants(body: &[u8]) -> Option<Wants> {
    let mut wants = Wants::default();
    for line in payloads(body)? {
        let line = String::from_utf8_lossy(line);
        let line = line.trim_end_matches('\n');
        if let Some(name) = line.strip_prefix("want-ref ") {
            wants.refs.push(name.to_string());
        } else if let Some(rest) = line.strip_prefix("want ") {
            let oid = rest.split(' ').next().unwrap_or(rest);
            wants.oids.push(oid.to_string());
        }
    }
    Some(wants)
}

/// Each ref `wants` fetches from `advert`; `own` says whether the caller's
/// task pushed an object id. A ref the advertisement names under several
/// names counts as the default branch when any of them is.
pub(crate) fn classify(
    advert: &Advertisement,
    wants: &Wants,
    own: impl Fn(&str) -> bool,
) -> Vec<Fetched> {
    let head = advert.head.as_deref();
    let is_default = |name: &str| name == "HEAD" || Some(name) == head;
    let is_branch = |name: &str| name.starts_with("refs/heads/");
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for oid in &wants.oids {
        if !seen.insert(oid.as_str()) {
            continue;
        }
        let names: Vec<&str> = advert
            .refs
            .iter()
            .filter(|(id, _)| id == oid)
            .map(|(_, name)| name.as_str())
            .collect();
        let default = names.iter().any(|n| is_default(n));
        let branch = names.iter().find(|n| is_branch(n));
        out.push(Fetched {
            name: branch
                .or(names.first())
                .map_or_else(|| oid.clone(), |n| (*n).to_string()),
            default,
            own: !default && branch.is_some() && own(oid),
        });
    }
    for name in &wants.refs {
        let oid = advert
            .refs
            .iter()
            .find(|(_, n)| n == name)
            .map(|(id, _)| id.as_str());
        out.push(Fetched {
            name: name.clone(),
            default: is_default(name),
            own: is_branch(name) && oid.is_some_and(&own),
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAIN: &str = "1111111111111111111111111111111111111111";
    const OTHER: &str = "2222222222222222222222222222222222222222";
    const MINE: &str = "3333333333333333333333333333333333333333";

    fn pkt(line: &str) -> String {
        format!("{:04x}{line}", line.len() + 4)
    }

    fn advertised() -> Advertisement {
        let body = [
            pkt("# service=git-upload-pack\n"),
            "0000".to_string(),
            pkt(&format!(
                "{MAIN} HEAD\0multi_ack symref=HEAD:refs/heads/main agent=git/github\n"
            )),
            pkt(&format!("{MAIN} refs/heads/main\n")),
            pkt(&format!("{OTHER} refs/heads/someone-else\n")),
            pkt(&format!("{MINE} refs/heads/fix/mine\n")),
            "0000".to_string(),
        ]
        .concat();
        advertisement(body.as_bytes()).expect("an advertisement")
    }

    fn fetch(lines: &[String]) -> Wants {
        let body = [lines.concat(), "0000".to_string()].concat();
        wants(body.as_bytes()).expect("a request")
    }

    fn mine(oid: &str) -> bool {
        oid == MINE
    }

    #[test]
    fn the_advertisement_names_head_and_every_ref() {
        let advert = advertised();
        assert_eq!(advert.head.as_deref(), Some("refs/heads/main"));
        assert_eq!(advert.refs.len(), 4);
    }

    #[test]
    fn a_fetch_of_main_is_the_default_branch() {
        let wants = fetch(&[pkt(&format!("want {MAIN} side-band-64k ofs-delta\n"))]);
        let got = classify(&advertised(), &wants, mine);
        assert_eq!(
            got,
            vec![Fetched {
                name: "refs/heads/main".into(),
                default: true,
                own: false
            }]
        );
    }

    #[test]
    fn a_fetch_of_another_branch_is_neither_default_nor_own() {
        let wants = fetch(&[pkt(&format!("want {OTHER}\n"))]);
        let got = classify(&advertised(), &wants, mine);
        assert_eq!(
            got,
            vec![Fetched {
                name: "refs/heads/someone-else".into(),
                default: false,
                own: false
            }]
        );
    }

    #[test]
    fn a_fetch_of_a_branch_whose_tip_the_task_pushed_is_its_own() {
        let v2 = fetch(&[
            pkt("command=fetch\n"),
            "0001".to_string(),
            pkt(&format!("want {MINE}\n")),
            pkt("want-ref refs/heads/fix/mine\n"),
            pkt("want-ref refs/heads/someone-else\n"),
        ]);
        let got = classify(&advertised(), &v2, mine);
        let own: Vec<(&str, bool)> = got.iter().map(|f| (f.name.as_str(), f.own)).collect();
        assert_eq!(
            own,
            vec![
                ("refs/heads/fix/mine", true),
                ("refs/heads/fix/mine", true),
                ("refs/heads/someone-else", false),
            ]
        );
    }

    #[test]
    fn an_object_no_ref_advertises_is_named_by_its_id_and_is_not_own() {
        let wants = fetch(&[pkt("want 4444444444444444444444444444444444444444\n")]);
        let got = classify(&advertised(), &wants, |_| true);
        assert_eq!(got[0].name, "4444444444444444444444444444444444444444");
        assert!(!got[0].default && !got[0].own);
    }

    #[test]
    fn every_round_of_one_fetch_has_one_key_however_it_ends() {
        let first = fetch(&[
            pkt(&format!("want {MINE}\n")),
            pkt(&format!("want {MAIN}\n")),
        ]);
        let v2_ready = fetch(&[
            pkt("command=fetch\n"),
            "0001".to_string(),
            pkt(&format!("want {MAIN}\n")),
            pkt(&format!("want {MINE}\n")),
            pkt(&format!("have {OTHER}\n")),
        ]);
        assert_eq!(first.key("sb-1"), v2_ready.key("sb-1"));
        assert_ne!(first.key("sb-1"), first.key("sb-2"));
    }

    #[test]
    fn an_ls_refs_request_wants_nothing() {
        let ls = fetch(&[
            pkt("command=ls-refs\n"),
            "0001".to_string(),
            pkt("ref-prefix refs/heads/\n"),
        ]);
        assert_eq!(ls, Wants::default());
    }

    #[test]
    fn a_body_that_is_not_pkt_lines_does_not_read() {
        assert_eq!(wants(b"\x1f\x8b\x08 gzip"), None);
    }
}
