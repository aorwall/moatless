//! The browser's open tabs, followed through target discovery.

use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};

use super::cdp::{Cdp, CdpError, Event};

const CLOSE_ATTEMPTS: usize = 50;
const CLOSE_RETRY: Duration = Duration::from_millis(20);

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Tab {
    /// Chromium's target id.
    pub(crate) id: String,
    pub(crate) url: String,
    pub(crate) title: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TargetInfo {
    target_id: String,
    #[serde(rename = "type")]
    kind: String,
    title: String,
    url: String,
}

impl From<TargetInfo> for Tab {
    fn from(target: TargetInfo) -> Self {
        Self {
            id: target.target_id,
            url: target.url,
            title: target.title,
        }
    }
}

/// The pages open now.
pub(super) async fn list(cdp: &Cdp) -> Result<Vec<Tab>, CdpError> {
    let targets = cdp.request(None, "Target.getTargets", json!({})).await?;
    let targets = Vec::<TargetInfo>::deserialize(&targets["targetInfos"]).unwrap_or_default();
    let pages = targets.into_iter().filter(|target| target.kind == "page");
    Ok(pages.map(Tab::from).collect())
}

/// Report every target from here on, starting with those already open.
pub(super) async fn discover(cdp: &Cdp) -> Result<(), CdpError> {
    cdp.request(
        None,
        "Target.setDiscoverTargets",
        json!({ "discover": true }),
    )
    .await
    .map(drop)
}

/// Close the blank page Chromium opens with, which belongs to no session and
/// would be listed as a tab. Chromium answers a close before the page is gone,
/// so this asks again until none is left.
pub(super) async fn close_startup_page(cdp: &Cdp) -> Result<(), CdpError> {
    for _ in 0..CLOSE_ATTEMPTS {
        let pages = list(cdp).await?;
        if pages.is_empty() {
            break;
        }
        for page in pages {
            let params = json!({ "targetId": page.id });
            // Refused for a page an earlier round already closed.
            let _ = cdp.request(None, "Target.closeTarget", params).await;
        }
        tokio::time::sleep(CLOSE_RETRY).await;
    }
    Ok(())
}

/// How many CLI sessions are connected: each holds one browser context, which
/// Chromium disposes when the session disconnects.
pub(super) async fn session_count(cdp: &Cdp) -> Result<usize, CdpError> {
    let contexts = cdp
        .request(None, "Target.getBrowserContexts", json!({}))
        .await?;
    Ok(contexts["browserContextIds"].as_array().map_or(0, Vec::len))
}

/// Apply `event` to `tabs`, answering whether it changed them.
pub(super) fn apply(tabs: &mut Vec<Tab>, event: &Event) -> bool {
    match event.method.as_str() {
        "Target.targetCreated" | "Target.targetInfoChanged" => {
            let Ok(target) = TargetInfo::deserialize(&event.params["targetInfo"]) else {
                return false;
            };
            if target.kind != "page" {
                return false;
            }
            let tab = Tab::from(target);
            match tabs.iter_mut().find(|open| open.id == tab.id) {
                Some(open) if *open == tab => false,
                Some(open) => {
                    *open = tab;
                    true
                }
                None => {
                    tabs.push(tab);
                    true
                }
            }
        }
        "Target.targetDestroyed" => {
            let closed = event.params.get("targetId").and_then(Value::as_str);
            let before = tabs.len();
            tabs.retain(|open| Some(open.id.as_str()) != closed);
            tabs.len() != before
        }
        _ => false,
    }
}

/// Take the titles in `pages`, answering whether one changed. A tab the events
/// have since closed or moved to another page is left as they said.
pub(super) fn apply_titles(tabs: &mut [Tab], pages: Vec<Tab>) -> bool {
    let mut changed = false;
    for page in pages {
        let open = tabs
            .iter_mut()
            .find(|open| open.id == page.id && open.url == page.url && open.title != page.title);
        if let Some(open) = open {
            open.title = page.title;
            changed = true;
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(method: &str, id: &str, kind: &str, url: &str) -> Event {
        Event {
            session: None,
            method: method.to_string(),
            params: json!({ "targetInfo": {
                "targetId": id, "type": kind, "url": url, "title": "", "attached": false,
            }}),
        }
    }

    #[test]
    fn a_title_is_taken_only_for_the_page_it_was_read_from() {
        let tab = |id: &str, url: &str, title: &str| Tab {
            id: id.to_string(),
            url: url.to_string(),
            title: title.to_string(),
        };
        let mut tabs = vec![tab("a", "http://one/", "one"), tab("b", "http://two/", "")];
        let read = vec![
            tab("a", "http://one/", "Home"),
            tab("b", "http://before/", "Before"),
            tab("closed", "http://three/", "Three"),
        ];

        assert!(apply_titles(&mut tabs, read.clone()));
        assert_eq!(
            tabs,
            [tab("a", "http://one/", "Home"), tab("b", "http://two/", "")]
        );
        assert!(!apply_titles(&mut tabs, read));
    }

    #[test]
    fn follows_pages_and_nothing_else() {
        let mut tabs = Vec::new();
        assert!(apply(
            &mut tabs,
            &info("Target.targetCreated", "a", "page", "http://one/")
        ));
        assert!(!apply(
            &mut tabs,
            &info(
                "Target.targetCreated",
                "w",
                "service_worker",
                "http://one/sw"
            )
        ));
        assert!(apply(
            &mut tabs,
            &info("Target.targetInfoChanged", "a", "page", "http://two/")
        ));
        // An attach or a detach reports the same page again.
        assert!(!apply(
            &mut tabs,
            &info("Target.targetInfoChanged", "a", "page", "http://two/")
        ));
        assert_eq!(tabs.len(), 1);
        assert_eq!(tabs[0].url, "http://two/");

        let closed = Event {
            session: None,
            method: "Target.targetDestroyed".to_string(),
            params: json!({ "targetId": "a" }),
        };
        assert!(apply(&mut tabs, &closed));
        assert!(!apply(&mut tabs, &closed));
        assert!(tabs.is_empty());
    }
}
