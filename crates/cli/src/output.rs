//! Table vs JSON output formatting.

use moatless_api_client::WithRaw;

/// A body as the server sent it, which `--json` prints unchanged.
///
/// [`emit`] takes only this, so a response cannot be printed through a CLI
/// struct that drops fields newer than the CLI: a sandbox's baked-in `moat` is
/// routinely older than the backend. A `Value` passes too, so one the CLI
/// built goes through [`emit_typed`] instead.
pub trait ServerJson {
    fn server_json(&self) -> &serde_json::Value;
}

impl<T> ServerJson for WithRaw<T> {
    fn server_json(&self) -> &serde_json::Value {
        self.raw()
    }
}

impl ServerJson for serde_json::Value {
    fn server_json(&self) -> &serde_json::Value {
        self
    }
}

/// Print any `Serialize` value as pretty JSON. A server response goes through
/// [`print_json`] instead.
pub fn print_json_typed<T: serde::Serialize + ?Sized>(value: &T) {
    if let Ok(pretty) = serde_json::to_string_pretty(value) {
        println!("{pretty}");
    }
}

/// Print a server response as pretty JSON, with every field it carried.
pub fn print_json(value: &impl ServerJson) {
    print_json_typed(value.server_json());
}

/// Print `value` as the server sent it when `json` is set, otherwise run
/// `human`.
pub fn emit(json: bool, value: &impl ServerJson, human: impl FnOnce()) {
    if json {
        print_json(value);
    } else {
        human();
    }
}

/// [`emit`] for a value the CLI built itself rather than received.
pub fn emit_typed<T: serde::Serialize>(json: bool, value: &T, human: impl FnOnce()) {
    if json {
        print_json_typed(value);
    } else {
        human();
    }
}

/// Print a simple table from a list of rows.
///
/// Each row is a Vec of column values. First row is headers.
pub fn print_table(headers: &[&str], rows: &[Vec<String>]) {
    if rows.is_empty() {
        println!("No results.");
        return;
    }

    let mut widths: Vec<usize> = headers.iter().map(|h| h.len()).collect();
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            if i < widths.len() && cell.len() > widths[i] {
                widths[i] = cell.len();
            }
        }
    }

    let header_line: Vec<String> = headers
        .iter()
        .zip(&widths)
        .map(|(h, w)| format!("{h:<width$}", width = *w))
        .collect();
    println!("{}", header_line.join("  "));

    let separator: Vec<String> = widths.iter().map(|w| "-".repeat(*w)).collect();
    println!("{}", separator.join("  "));

    for row in rows {
        let line: Vec<String> = row
            .iter()
            .zip(&widths)
            .map(|(cell, w)| format!("{cell:<width$}", width = *w))
            .collect();
        println!("{}", line.join("  "));
    }
}

/// Cut `text` to at most `width` characters, ending in `…` when anything was
/// dropped. The `…` takes the last character's place rather than following it,
/// so the result never exceeds `width`.
pub fn truncate(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        return text.to_string();
    }
    let mut out: String = text.chars().take(width.saturating_sub(1)).collect();
    out.push('…');
    out
}
