//! Access policy commands (`moat policy ...`).

use std::fmt::Write as _;

use clap::Subcommand;

use crate::client::{ClientError, MoatClient};
use crate::output;

#[derive(Subcommand)]
pub enum PolicyAction {
    /// Show each lever of a policy and the policy it came from
    Explain {
        /// A policy under Helm's `accessPolicies.policies`, or a generated
        /// one such as `compatibility:workspace:<key>`
        name: String,
    },
}

pub async fn run(client: &MoatClient, action: PolicyAction, json: bool) -> Result<(), ClientError> {
    match action {
        PolicyAction::Explain { name } => {
            let path = format!("/api/v1/access-policies/{}", urlencoding::encode(&name));
            let resp = client.raw_get(&path).await?;
            output::emit(json, &resp, || print!("{}", render(&resp)));
        }
    }
    Ok(())
}

/// One line per lever: its path, its setting and where it came from.
fn render(resp: &serde_json::Value) -> String {
    let field = |lever: &serde_json::Value, key: &str| {
        lever
            .get(key)
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let levers = resp
        .get("levers")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default();
    let width = levers
        .iter()
        .map(|l| field(l, "value").len())
        .max()
        .unwrap_or(0);
    let mut out = String::new();
    for l in &levers {
        let _ = writeln!(
            out,
            "{:<28} {:<width$}  {}",
            field(l, "lever"),
            field(l, "value"),
            field(l, "source")
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_lever_is_one_aligned_line_ending_in_its_source() {
        let resp = serde_json::json!({"name": "member", "levers": [
            {"lever": "services", "value": "grafana", "source": "member"},
            {"lever": "tasks.read", "value": "task", "source": "unset: narrowest"},
        ]});
        assert_eq!(
            render(&resp),
            "services                     grafana  member\n\
             tasks.read                   task     unset: narrowest\n"
        );
    }
}
