//! Thin async REST client for the TUI. One method per screen need; every
//! call returns parsed JSON or a single-line human error (rendered into
//! the status bar — the TUI never panics on a bad response).

use serde_json::{json, Value};
use vctx_client_config::Connection;

use crate::app::DiffContent;

#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    base: String,
    connection: Connection,
}

impl Client {
    pub fn new(connection: Connection) -> Self {
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(20))
            .build()
            .expect("reqwest client");
        Self {
            http,
            base: connection.server.trim_end_matches('/').to_string(),
            connection,
        }
    }

    fn req(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        self.http.request(method, format!("{}{}", self.base, path))
    }

    async fn send(&self, r: reqwest::RequestBuilder) -> Result<Value, String> {
        let request = self
            .connection
            .authorize(r)
            .await
            .map_err(|e| err_line(&e.to_string()))?;
        let resp = request.send().await.map_err(|e| err_line(&e.to_string()))?;
        let status = resp.status();
        let body: Value = resp.json().await.unwrap_or_else(|_| json!({}));
        if status.is_success() {
            return Ok(body);
        }
        let msg = body
            .pointer("/error/message")
            .and_then(|v| v.as_str())
            .unwrap_or("request failed");
        Err(err_line(&format!("{} {}", status.as_u16(), msg)))
    }

    pub async fn me(&self) -> Result<Value, String> {
        self.send(self.req(reqwest::Method::GET, "/v1/me")).await
    }

    /// One directory level: {path, children: [{id, kind, name, version, protected}]}.
    pub async fn tree(&self, path: &str) -> Result<Value, String> {
        let q = if path.is_empty() {
            "/v1/tree".to_string()
        } else {
            format!("/v1/tree?path={}", urlenc(path))
        };
        self.send(self.req(reqwest::Method::GET, &q)).await
    }

    /// Node metadata + full live content.
    pub async fn open(&self, id: &str) -> Result<Value, String> {
        self.send(self.req(reqwest::Method::GET, &format!("/v1/files/{id}")))
            .await
    }

    pub async fn diff(&self, edit: &Value) -> Result<DiffContent, String> {
        let proposed = edit["proposedBody"].as_str();
        let kind = edit["kind"].as_str().unwrap_or_default();
        let after = match kind {
            "create" | "replace" => proposed.ok_or("This edit has no proposed content.")?,
            "delete" => "",
            _ => return Err("This edit type has no diff preview.".to_owned()),
        };
        if kind == "create" {
            return Ok(unified_diff("", after, "New file".to_owned()));
        }

        let current = match edit["nodeId"].as_str() {
            Some(id) => self.open(id).await,
            None => Err("The edit has no file ID.".to_owned()),
        };
        let file = match current {
            Ok(file) if file["content"].is_string() => file,
            Ok(_) => return proposed_preview(proposed, "The file response had no content."),
            Err(error) => return proposed_preview(proposed, &error),
        };
        let before = file["content"].as_str().expect("checked above");
        let mut summary = "Current content → proposed content".to_owned();
        if let Some(version) = file["node"]["version"].as_i64() {
            summary = format!("Current v{version} → proposed content");
            if let Some(base) = edit["baseVersion"].as_i64().filter(|base| *base != version) {
                summary.push_str(&format!(" (proposal based on v{base})"));
            }
        }
        Ok(unified_diff(before, after, summary))
    }

    pub async fn history(&self, id: &str) -> Result<Vec<Value>, String> {
        Ok(self
            .send(self.req(reqwest::Method::GET, &format!("/v1/files/{id}/history")))
            .await?["versions"]
            .as_array()
            .cloned()
            .unwrap_or_default())
    }

    pub async fn save(&self, id: &str, body: &str, base_version: i64) -> Result<Value, String> {
        self.send(
            self.req(reqwest::Method::PUT, &format!("/v1/files/{id}/content"))
                .json(&json!({ "body": body, "baseVersion": base_version })),
        )
        .await
    }

    pub async fn create(&self, path: &str, body: &str) -> Result<Value, String> {
        self.send(
            self.req(reqwest::Method::POST, "/v1/files")
                .json(&json!({ "path": path, "content": body })),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn search(
        &self,
        query: &str,
        mode: &str,
        limit: usize,
        expand: Option<bool>,
    ) -> Result<Vec<Value>, String> {
        let mut body = json!({ "query": query, "mode": mode, "limit": limit });
        if let Some(e) = expand {
            body["expand"] = json!(e);
        }
        Ok(self
            .send(self.req(reqwest::Method::POST, "/v1/search").json(&body))
            .await?["results"]
            .as_array()
            .cloned()
            .unwrap_or_default())
    }

    pub async fn changes(&self, status: Option<&str>) -> Result<Vec<Value>, String> {
        let q = match status {
            Some(s) => format!("/v1/changes?status={s}"),
            None => "/v1/changes".to_string(),
        };
        Ok(
            self.send(self.req(reqwest::Method::GET, &q)).await?["changes"]
                .as_array()
                .cloned()
                .unwrap_or_default(),
        )
    }

    pub async fn change(&self, id: &str) -> Result<(Value, Vec<Value>), String> {
        let v = self
            .send(self.req(reqwest::Method::GET, &format!("/v1/changes/{id}")))
            .await?;
        let edits = v["edits"].as_array().cloned().unwrap_or_default();
        Ok((v["change"].clone(), edits))
    }

    pub async fn accept(&self, id: &str) -> Result<Value, String> {
        self.send(
            self.req(reqwest::Method::POST, &format!("/v1/changes/{id}/accept"))
                .json(&json!({})),
        )
        .await
    }

    pub async fn reject(&self, id: &str, reason: &str) -> Result<Value, String> {
        self.send(
            self.req(reqwest::Method::POST, &format!("/v1/changes/{id}/reject"))
                .json(&json!({ "reason": reason })),
        )
        .await
    }

    pub async fn resolve(
        &self,
        id: &str,
        accept: &[String],
        reject: &[String],
        reason: &str,
    ) -> Result<Value, String> {
        self.send(
            self.req(reqwest::Method::POST, &format!("/v1/changes/{id}/resolve"))
                .json(&json!({ "accept": accept, "reject": reject, "reason": reason })),
        )
        .await
    }

    pub async fn members(&self) -> Result<Vec<Value>, String> {
        Ok(self
            .send(self.req(reqwest::Method::GET, "/v1/members"))
            .await?["members"]
            .as_array()
            .cloned()
            .unwrap_or_default())
    }

    pub async fn groups(&self) -> Result<Vec<Value>, String> {
        Ok(self
            .send(self.req(reqwest::Method::GET, "/v1/groups"))
            .await?["groups"]
            .as_array()
            .cloned()
            .unwrap_or_default())
    }
}

fn unified_diff(before: &str, after: &str, summary: String) -> DiffContent {
    let patch = diffy::create_patch(before, after);
    let body = if patch.hunks().is_empty() {
        "No text differences.".to_owned()
    } else {
        // The view already names the file and explains the comparison.
        patch
            .to_string()
            .lines()
            .skip(2)
            .collect::<Vec<_>>()
            .join("\n")
    };
    DiffContent {
        summary,
        body,
        unified: true,
    }
}

fn proposed_preview(proposed: Option<&str>, error: &str) -> Result<DiffContent, String> {
    let body = proposed.ok_or_else(|| format!("Cannot load current content: {error}"))?;
    Ok(DiffContent {
        summary: format!("Proposed content only. Cannot load current content: {error}"),
        body: body.to_owned(),
        unified: false,
    })
}

/// One-line, terminal-safe error text.
fn err_line(s: &str) -> String {
    s.chars()
        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
        .take(200)
        .collect()
}

fn urlenc(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'.' | b'-' | b'_' | b'~' | b'/' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diff_includes_all_new_lines_and_marks_replacements() {
        let body = (0..100).map(|i| format!("line {i}\n")).collect::<String>();
        let added = unified_diff("", &body, "new".into());
        assert_eq!(
            added
                .body
                .lines()
                .filter(|line| line.starts_with('+'))
                .count(),
            100
        );
        assert!(added.body.ends_with("+line 99"));
        let replaced = unified_diff("old\n", "new\n", "replace".into());
        assert!(replaced.body.contains("\n-old\n+new"));
        let deleted = unified_diff("old\n", "", "delete".into());
        assert!(deleted.body.ends_with("-old"));
    }

    #[test]
    fn unavailable_base_never_pretends_a_replacement_is_an_addition() {
        let preview = proposed_preview(Some("new body"), "file not found").unwrap();
        assert!(!preview.unified);
        assert_eq!(preview.body, "new body");
        assert!(proposed_preview(None, "file not found").is_err());
    }
}
