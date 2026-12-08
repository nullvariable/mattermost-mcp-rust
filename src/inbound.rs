use crate::client::Post;
use chrono::{DateTime, SecondsFormat};
use regex::Regex;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::LazyLock,
};

pub fn suppressed(kind: &str, spec: &str) -> bool {
    let kind = kind.trim().to_lowercase();
    let spec = spec.trim().to_lowercase();
    kind.starts_with("system_") && spec != "all" && !spec.split(',').any(|s| s.trim() == kind)
}
pub fn prefix(message: &str, prefix: &str) -> String {
    if prefix.trim().is_empty() {
        message.into()
    } else {
        format!("{}\n\n{message}", prefix.trim())
    }
}
pub fn allowed(path: &Path, user: &str) -> bool {
    let value: Value = std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or(Value::Null);
    value["policy"] != "allowlist"
        || value["allowFrom"]
            .as_array()
            .is_some_and(|ids| ids.iter().any(|id| id == user))
}
pub fn verdict(message: &str) -> Option<Value> {
    static RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^\s*((?i-u:y|yes|n|no))\s+((?i-u:[a-km-z]{5}))\s*$").unwrap()
    });
    let c = RE.captures(message)?;
    Some(
        json!({"request_id": c[2].to_lowercase(), "behavior": if c[1].to_lowercase().starts_with('y') { "allow" } else { "deny" }}),
    )
}
pub fn iso(ms: i64) -> String {
    DateTime::from_timestamp_millis(ms)
        .unwrap_or_default()
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}
pub fn format_posts(posts: &[Post], names: &HashMap<String, String>) -> String {
    static NEWLINES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s*\n\s*").unwrap());
    if posts.is_empty() {
        return "(no messages found)".into();
    }
    let mut posts: Vec<_> = posts.iter().collect();
    posts.sort_by_key(|p| p.create_at);
    posts
        .into_iter()
        .map(|p| {
            let fallback = format!("user:{}", p.user_id.chars().take(8).collect::<String>());
            let name = names
                .get(&p.user_id)
                .filter(|s| !s.is_empty())
                .unwrap_or(&fallback);
            let when = iso(p.create_at).replace('T', " ");
            let text = NEWLINES.replace_all(&p.message, " ");
            let text = if text.trim().is_empty() {
                "(no text / attachment)"
            } else {
                text.trim()
            };
            format!("[{}] {name}: {text}", &when[..16])
        })
        .collect::<Vec<_>>()
        .join("\n")
}
pub fn user_ids(posts: &[Post]) -> Vec<String> {
    posts
        .iter()
        .map(|p| p.user_id.clone())
        .filter(|s| !s.is_empty())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect()
}
