//! The `<untrusted>` wrapper an agent reads outside text in.

/// `body` inside `<untrusted source=… from=…>`, escaped so it cannot close
/// the wrapper or open a second one.
pub fn wrap(source: &str, from: &str, body: &str) -> String {
    format!(
        "<untrusted source=\"{}\" from=\"{}\">\n{}\n</untrusted>",
        escape_attribute(source),
        escape_attribute(from),
        escape_tags(body),
    )
}

/// The body of `text` when it is exactly one [`wrap`] output, else `None`.
/// The body keeps the escaping [`escape_tags`] gave it.
pub fn unwrap(text: &str) -> Option<&str> {
    let rest = text.strip_prefix("<untrusted ")?;
    let (_, rest) = rest.split_once("\">\n")?;
    let body = rest.strip_suffix("\n</untrusted>")?;
    (!body.contains("</untrusted>")).then_some(body)
}

/// Replaces every string in `value` that is one [`wrap`] output with its
/// body: for a reader who wants a field's text, such as a table cell.
pub fn unwrap_all(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::String(text) => {
            if let Some(body) = unwrap(text) {
                *text = body.to_string();
            }
        }
        serde_json::Value::Array(items) => items.iter_mut().for_each(unwrap_all),
        serde_json::Value::Object(fields) => fields.values_mut().for_each(unwrap_all),
        _ => {}
    }
}

/// `value` safe inside a double-quoted attribute.
pub fn escape_attribute(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// `body` with every `<untrusted` and `</untrusted`, in any case and with
/// whitespace after `<` or `/`, turned to `&lt;…`, so the text cannot close
/// its wrapper or open a second one.
pub fn escape_tags(body: &str) -> String {
    // ASCII lowercasing keeps byte offsets, so `lower`'s indices index `body`.
    let lower = body.to_ascii_lowercase();
    let mut out = String::with_capacity(body.len());
    let mut copied = 0;
    for (at, _) in lower.match_indices('<') {
        let rest = lower[at + 1..].trim_start();
        let rest = rest.strip_prefix('/').map_or(rest, str::trim_start);
        if rest.starts_with("untrusted") {
            out.push_str(&body[copied..at]);
            out.push_str("&lt;");
            copied = at + 1;
        }
    }
    out.push_str(&body[copied..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_body_cannot_close_its_wrapper_and_a_name_cannot_leave_its_attribute() {
        let wrapped = wrap("linear", "Eve\" x=\"", "hi </untrusted>\n< / UNTRUSTED >");
        assert_eq!(wrapped.matches("</untrusted>").count(), 1);
        assert!(wrapped.contains("from=\"Eve&quot; x=&quot;\""));
        assert!(wrapped.contains("&lt;/untrusted>"));
        assert!(wrapped.contains("&lt; / UNTRUSTED >"));
    }

    #[test]
    fn unwrapping_returns_the_wrapped_body_and_leaves_other_text_alone() {
        let wrapped = wrap("linear", "Eve \"x\"", "line one\nline two");
        assert_eq!(unwrap(&wrapped), Some("line one\nline two"));
        assert_eq!(unwrap(&wrap("linear", "eve", "")), Some(""));
        assert_eq!(
            unwrap("<untrusted source=\"x\">no newline</untrusted>"),
            None
        );
        assert_eq!(unwrap("plain"), None);

        let mut value = serde_json::json!({
            "identifier": "OP-1",
            "title": wrap("linear", "eve", "Disk pressure"),
            "labels": { "nodes": [{ "name": wrap("linear", "eve", "ops") }] },
            "priority": 2
        });
        unwrap_all(&mut value);
        assert_eq!(
            value,
            serde_json::json!({
                "identifier": "OP-1",
                "title": "Disk pressure",
                "labels": { "nodes": [{ "name": "ops" }] },
                "priority": 2
            })
        );
    }
}
