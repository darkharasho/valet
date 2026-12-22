//! Plain-text rendering of daemon results, shared by the CLI and the MCP server.

use serde_json::Value;

fn s(v: &Value) -> &str {
    v.as_str().unwrap_or("")
}

/// `<tab>  <url>  <title>`
pub fn tab_line(t: &Value) -> String {
    format!("{}  {}  {}", s(&t["tab"]), s(&t["url"]), s(&t["title"]))
}

/// One line per tab.
pub fn tabs_lines(r: &Value) -> Vec<String> {
    r.as_array().into_iter().flatten().map(tab_line).collect()
}

/// The snapshot text of a `snapshot` or `navigate` result.
pub fn snapshot_text(r: &Value) -> &str {
    s(&r["text"])
}

/// Output lines of an `act` result: the diff, then any dialog and opened tabs.
pub fn act_lines(r: &Value) -> Vec<String> {
    let mut lines = vec![s(&r["diff"]).to_owned()];
    if let Some(d) = r["dialog"].as_object() {
        let msg = d.get("message").map(s).unwrap_or("");
        let kind = d.get("kind").map(s).unwrap_or("");
        let verdict = if d.get("accepted").and_then(Value::as_bool) == Some(true) { "accepted" } else { "dismissed" };
        lines.push(format!("dialog: {kind} \"{msg}\" ({verdict})"));
    }
    for t in r["opened_tabs"].as_array().into_iter().flatten() {
        lines.push(format!("opened: {}", t.as_str().map(str::to_owned).unwrap_or_else(|| s(&t["tab"]).to_owned())));
    }
    lines
}
