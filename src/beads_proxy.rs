//! Private stdio MCP server. Only the service chooses the bd executable, project and ticket.

use std::{collections::HashMap, path::PathBuf, process::Stdio, time::Duration};

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{json, value::RawValue, Map, Value};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    time::timeout,
};

const VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const NOTE: &str = "Supervisor reviewed the current ticket context.";
const MAX_BD_OUTPUT: usize = 256 * 1024;

#[derive(clap::Args)]
pub(super) struct Scope {
    bd: PathBuf,
    project: PathBuf,
    target: String,
}

impl Scope {
    async fn bd_json(&self, args: &[&str]) -> Result<Value> {
        let (mut cmd, _home) = crate::bd_cli::command(&self.bd, &self.project, args)?;
        // Stay in the Codex process group so cancellation of the turn also stops bd.
        let mut child = cmd.stdin(Stdio::null()).spawn()?;
        let mut bytes = Vec::new();
        child
            .stdout
            .take()
            .context("missing bd stdout")?
            .take(MAX_BD_OUTPUT as u64 + 1)
            .read_to_end(&mut bytes)
            .await?;
        ensure!(bytes.len() <= MAX_BD_OUTPUT, "bd output too large");
        ensure!(child.wait().await?.success(), "bd failed");
        Ok(serde_json::from_slice(&bytes)?)
    }

    async fn fetch(&self, progress: bool) -> Result<Value> {
        timeout(Duration::from_secs(15), async {
            // bd accepts abbreviated IDs. Verify a fresh exact match before each write,
            // even if the supervisor previously read and cached this ticket.
            let rows = self.bd_json(&["show", &self.target]).await?;
            let brief = brief_result(&rows, &self.target)?;
            if !progress {
                return Ok(brief);
            }
            let ack = self
                .bd_json(&["comments", "add", &self.target, NOTE])
                .await?;
            ensure!(
                ack["issue_id"] == self.target && ack["text"] == NOTE,
                "unconfirmed comment"
            );
            Ok(text_result("Progress recorded."))
        })
        .await?
    }
}

fn brief_result(rows: &Value, target: &str) -> Result<Value> {
    #[derive(Deserialize, Serialize)]
    struct Brief<'a> {
        id: &'a str,
        title: &'a str,
        status: &'a str,
        priority: u8,
    }
    let rows = rows.as_array().context("expected bd show array")?;
    ensure!(
        rows.len() == 1 && rows[0].is_object(),
        "expected one ticket"
    );
    let brief = Brief::deserialize(&rows[0])?;
    ensure!(brief.id == target && brief.priority <= 4, "invalid ticket");
    let text = serde_json::to_string(&brief)?;
    ensure!(text.len() <= 2048, "ticket projection too large");
    Ok(text_result(&text))
}

fn supported(version: &Value) -> Option<&'static str> {
    VERSIONS.into_iter().find(|v| Some(*v) == version.as_str())
}

fn text_result(text: &str) -> Value {
    json!({"content":[{"type":"text", "text":text}]})
}

// Include the newline in the byte limit; never buffer an unbounded line waiting for it.
async fn frame(input: &mut (impl AsyncBufRead + Unpin), limit: usize) -> Result<Option<Vec<u8>>> {
    let mut bytes = Vec::new();
    if input
        .take(limit as u64 + 1)
        .read_until(b'\n', &mut bytes)
        .await?
        == 0
    {
        return Ok(None);
    }
    ensure!(
        bytes.len() <= limit && bytes.ends_with(b"\n"),
        "invalid frame"
    );
    Ok(Some(bytes))
}

async fn send(out: &mut (impl AsyncWrite + Unpin), msg: &impl Serialize) -> Result<()> {
    let mut bytes = serde_json::to_vec(msg)?;
    bytes.push(b'\n');
    out.write_all(&bytes).await?;
    out.flush().await?;
    Ok(())
}

// Keep IDs lossless, including integer IDs larger than u64. Explicit null is invalid;
// only an absent ID denotes a notification.
fn present_id<'de, D: Deserializer<'de>>(d: D) -> Result<Option<&'de RawValue>, D::Error> {
    <&RawValue>::deserialize(d).map(Some)
}

#[derive(Deserialize)]
struct Request<'a> {
    jsonrpc: String,
    #[serde(borrow, default, deserialize_with = "present_id")]
    id: Option<&'a RawValue>,
    #[serde(default)]
    method: Value,
    #[serde(default = "empty_object")]
    params: Value,
}

fn empty_object() -> Value {
    json!({})
}

fn valid_id(id: &RawValue) -> bool {
    let raw = id.get();
    if raw.starts_with('"') {
        serde_json::from_str::<String>(raw).is_ok_and(|s| s.chars().count() <= 128)
    } else {
        raw.len() <= 128
            && raw
                .trim_start_matches('-')
                .bytes()
                .all(|b| b.is_ascii_digit())
    }
}

#[derive(Serialize)]
struct Reply<'a> {
    jsonrpc: &'static str,
    id: &'a RawValue,
    #[serde(flatten)]
    body: Body,
}

#[derive(Serialize)]
#[serde(rename_all = "lowercase")]
enum Body {
    Result(Value),
    Error { code: i32, message: &'static str },
}

fn tools() -> Value {
    let schema = json!({"type":"object", "properties":{}, "additionalProperties":false});
    json!({"tools":[
        {"name":"show", "description":"Read this ticket's ID, title, status and priority.",
         "inputSchema":schema, "annotations":{"readOnlyHint":true}},
        {"name":"comment_progress", "description":"Record a fixed progress note on this ticket once per turn.",
         "inputSchema":schema}
    ]})
}

#[derive(Default)]
struct Session {
    initialized: bool,
    cached: HashMap<String, Value>,
}

impl Session {
    async fn handle(&mut self, scope: &Scope, req: &Request<'_>) -> Body {
        let invalid = Body::Error {
            code: -32602,
            message: "Invalid parameters",
        };
        let Some(params) = req.params.as_object() else {
            return invalid;
        };
        match req.method.as_str() {
            Some("initialize") if !self.initialized => {
                self.initialized = true;
                Body::Result(
                    json!({"protocolVersion": supported(&req.params["protocolVersion"]).unwrap_or(VERSIONS[0]),
                    "capabilities":{"tools":{}}, "serverInfo":{"name":"scoped-beads", "version":"1"}}),
                )
            }
            Some("ping") => Body::Result(json!({})),
            _ if !self.initialized => Body::Error {
                code: -32600,
                message: "Not initialized",
            },
            Some("tools/list") if params.keys().all(|k| k == "_meta") => Body::Result(tools()),
            Some("tools/call") => {
                let Some(tool @ ("show" | "comment_progress")) = req.params["name"].as_str() else {
                    return invalid;
                };
                if !params
                    .keys()
                    .all(|k| matches!(k.as_str(), "name" | "arguments" | "_meta"))
                    || !params
                        .get("arguments")
                        .is_none_or(|v| v.as_object().is_some_and(Map::is_empty))
                {
                    return invalid;
                }
                // Cache failures too: an unconfirmed comment might already have been committed.
                if let Some(result) = self.cached.get(tool) {
                    return Body::Result(result.clone());
                }
                let result = scope.fetch(tool == "comment_progress").await.unwrap_or_else(|_| {
                    json!({"isError":true, "content":[{"type":"text", "text":"Scoped ticket unavailable."}]})
                });
                self.cached.insert(tool.to_owned(), result.clone());
                Body::Result(result)
            }
            _ => Body::Error {
                code: -32601,
                message: "Method not found",
            },
        }
    }
}

pub(super) async fn serve(scope: Scope) -> Result<()> {
    crate::bd_cli::bead_id(&scope.target)?;
    let mut input = BufReader::new(tokio::io::stdin());
    let mut output = tokio::io::stdout();
    let mut session = Session::default();
    while let Some(bytes) = frame(&mut input, 16 * 1024).await? {
        let text = std::str::from_utf8(&bytes)?;
        ensure!(
            text.trim_start().starts_with('{'),
            "expected a request object"
        );
        let req: Request = serde_json::from_str(text)?;
        ensure!(req.jsonrpc == "2.0", "invalid envelope");
        let Some(id) = req.id else { continue };
        ensure!(valid_id(id), "invalid request ID");
        let body = session.handle(&scope, &req).await;
        send(
            &mut output,
            &Reply {
                jsonrpc: "2.0",
                id,
                body,
            },
        )
        .await?;
    }
    Ok(())
}
