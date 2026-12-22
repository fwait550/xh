//! One MCP client per configured server and turn. Requests are serialized;
//! dropping a turn closes the connection and owns the stdio process group.
use super::{
    Tool,
    process::{self, Group},
};
use anyhow::{Context, Result, bail, ensure};
use reqwest::{Url, header::HeaderValue};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    path::Path,
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{ChildStdin, ChildStdout},
    time::timeout,
};

const VERSION: &str = "2025-06-18";
const LIMIT: usize = 4 * 1024 * 1024;
const DEADLINE: Duration = Duration::from_secs(60);

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub(crate) enum Server {
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: BTreeMap<String, String>,
    },
    Http {
        url: String,
    },
}
pub(crate) type Servers = BTreeMap<String, Server>;

enum Transport {
    Stdio {
        _group: Box<Group>,
        input: ChildStdin,
        output: BufReader<ChildStdout>,
    },
    Http {
        client: reqwest::Client,
        url: Url,
        session: Option<HeaderValue>,
        version: Option<String>,
    },
}

impl Transport {
    fn new(server: &Server, root: &Path) -> Result<Self> {
        match server {
            Server::Stdio { command, args, env } => {
                ensure!(
                    !command.is_empty() && !command.contains('\0'),
                    "invalid MCP command"
                );
                let mut cmd = process::mcp_command(command, root);
                cmd.args(args)
                    .envs(env)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null());
                let mut group = Group::spawn(cmd)?;
                let input = group.child.stdin.take().context("missing MCP stdin")?;
                let output =
                    BufReader::new(group.child.stdout.take().context("missing MCP stdout")?);
                Ok(Self::Stdio {
                    _group: Box::new(group),
                    input,
                    output,
                })
            }
            Server::Http { url } => {
                let url = Url::parse(url).map_err(|_| anyhow::anyhow!("invalid MCP URL"))?;
                ensure!(
                    url.username().is_empty()
                        && url.password().is_none()
                        && url.query().is_none()
                        && url.fragment().is_none(),
                    "unexpected credentials or query in MCP URL"
                );
                ensure!(
                    url.scheme() == "https"
                        || url.scheme() == "http"
                            && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")),
                    "use HTTPS for remote MCP"
                );
                let client = reqwest::Client::builder()
                    .redirect(reqwest::redirect::Policy::none())
                    .retry(reqwest::retry::never())
                    .timeout(DEADLINE)
                    .build()?;
                Ok(Self::Http {
                    client,
                    url,
                    session: None,
                    version: None,
                })
            }
        }
    }

    async fn exchange(&mut self, message: &Value) -> Result<Value> {
        let id = message.get("id");
        match self {
            Self::Stdio { input, output, .. } => {
                send(input, message).await?;
                if id.is_none() {
                    return Ok(Value::Null);
                }
                loop {
                    let mut bytes = Vec::new();
                    (&mut *output)
                        .take((LIMIT + 1) as u64)
                        .read_until(b'\n', &mut bytes)
                        .await?;
                    ensure!(
                        bytes.len() <= LIMIT && bytes.last() == Some(&b'\n'),
                        "MCP frame incomplete or oversized"
                    );
                    let reply: Value =
                        serde_json::from_slice(&bytes).context("invalid MCP frame")?;
                    ensure!(reply["jsonrpc"] == "2.0", "invalid MCP protocol");
                    if let Some(method) = reply.get("method") {
                        if let Some(request_id) = reply.get("id") {
                            let mut response = json!({"jsonrpc":"2.0","id":request_id});
                            if method == "ping" {
                                response["result"] = json!({});
                            } else {
                                response["error"] =
                                    json!({"code":-32601,"message":"Method not supported"});
                            }
                            send(input, &response).await?;
                        }
                        continue;
                    }
                    if reply.get("id") == id {
                        return Ok(reply);
                    }
                }
            }
            Self::Http {
                client,
                url,
                session,
                version,
            } => {
                let mut request = client
                    .post(url.clone())
                    .header("Accept", "application/json, text/event-stream")
                    .json(message);
                if let Some(s) = session.as_ref() {
                    request = request.header("Mcp-Session-Id", s);
                }
                if let Some(v) = version.as_ref() {
                    request = request.header("MCP-Protocol-Version", v);
                }
                let mut response = request
                    .send()
                    .await
                    .map_err(|_| anyhow::anyhow!("MCP HTTP request failed"))?;
                ensure!(
                    response.status().is_success(),
                    "MCP HTTP request failed ({})",
                    response.status().as_u16()
                );
                if message["method"] == "initialize" {
                    *session = response.headers().get("mcp-session-id").cloned();
                }
                if id.is_none() {
                    return Ok(Value::Null);
                }
                let stream = response
                    .headers()
                    .get("content-type")
                    .and_then(|s| s.to_str().ok())
                    .is_some_and(is_event_stream);
                let mut decoder = crate::provider::sse::Decoder::default();
                let mut bytes = Vec::new();
                while let Some(chunk) = response
                    .chunk()
                    .await
                    .map_err(|_| anyhow::anyhow!("MCP HTTP stream interrupted"))?
                {
                    if stream {
                        let mut received = None;
                        decoder
                            .feed(&chunk, |event| {
                                if event.is_empty() {
                                    return Ok(());
                                }
                                let frame: Value = serde_json::from_slice(event)
                                    .map_err(|_| "invalid MCP SSE frame")?;
                                if frame.get("id") == id && frame.get("method").is_none() {
                                    received = Some(frame);
                                }
                                Ok(())
                            })
                            .map_err(anyhow::Error::msg)?;
                        if let Some(frame) = received {
                            return Ok(frame);
                        }
                    } else {
                        ensure!(bytes.len() + chunk.len() <= LIMIT, "MCP response too large");
                        bytes.extend_from_slice(&chunk);
                    }
                }
                serde_json::from_slice(&bytes).context("invalid or incomplete MCP response")
            }
        }
    }
}

async fn send(input: &mut ChildStdin, frame: &Value) -> Result<()> {
    let mut bytes = serde_json::to_vec(frame)?;
    ensure!(bytes.len() < LIMIT, "MCP frame too large");
    bytes.push(b'\n');
    input.write_all(&bytes).await?;
    Ok(())
}

fn is_event_stream(content_type: &str) -> bool {
    content_type
        .split(';')
        .next()
        .is_some_and(|media| media.trim().eq_ignore_ascii_case("text/event-stream"))
}

fn non_text_summary(kind: &str, part: &Value) -> String {
    let resource = &part["resource"];
    let source = if resource.is_object() { resource } else { part };
    let mut details = vec![kind.to_owned()];
    if let Some(mime) = source["mimeType"].as_str().filter(|s| !s.is_empty()) {
        details.push(mime.to_owned());
    }
    if let Some(uri) = source["uri"].as_str().filter(|s| !s.is_empty()) {
        details.push(uri.to_owned());
    }
    if let Some(len) = source["data"]
        .as_str()
        .or_else(|| source["blob"].as_str())
        .map(str::len)
    {
        details.push(format!("{len} encoded chars"));
    }
    format!("[non-text MCP content: {}]", details.join(", "))
}

fn format_content(part: &Value) -> String {
    match part["type"].as_str() {
        Some("text") => part["text"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| non_text_summary("text", part)),
        Some("resource") => part["resource"]["text"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| non_text_summary("resource", part)),
        Some("resource_link") => {
            let mut fields = Vec::new();
            if let Some(name) = part["name"].as_str().filter(|s| !s.is_empty()) {
                fields.push(name.to_owned());
            }
            if let Some(uri) = part["uri"].as_str().filter(|s| !s.is_empty()) {
                fields.push(format!("<{uri}>"));
            }
            if let Some(mime) = part["mimeType"].as_str().filter(|s| !s.is_empty()) {
                fields.push(format!("({mime})"));
            }
            if let Some(description) = part["description"].as_str().filter(|s| !s.is_empty()) {
                fields.push(description.to_owned());
            }
            if fields.is_empty() {
                "[MCP resource_link]".to_owned()
            } else {
                format!("[MCP resource_link: {}]", fields.join(" "))
            }
        }
        Some(kind) => non_text_summary(kind, part),
        None => part["text"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| non_text_summary("content", part)),
    }
}

fn tool_result(result: &Value) -> Result<String> {
    let mut parts = Vec::new();
    if let Some(content) = result["content"].as_array() {
        parts.extend(content.iter().map(format_content));
    }
    if let Some(structured) = result
        .get("structuredContent")
        .filter(|value| !value.is_null())
    {
        parts.push(serde_json::to_string(structured)?);
    }
    let text = if parts.is_empty() {
        serde_json::to_string(result.get("structuredContent").unwrap_or(result))?
    } else {
        parts.join("\n")
    };
    ensure!(result["isError"] != true, "MCP tool error: {text}");
    Ok(text)
}

struct Client {
    transport: Transport,
    next: u64,
}

impl Client {
    async fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        self.next += 1;
        let msg = json!({"jsonrpc":"2.0","id":self.next,"method":method,"params":params});
        let mut reply = timeout(DEADLINE, self.transport.exchange(&msg))
            .await
            .context("MCP request timed out")??;
        ensure!(
            reply["jsonrpc"] == "2.0" && reply["id"] == self.next,
            "unexpected MCP response"
        );
        if let Some(error) = reply.get("error") {
            bail!(
                "MCP {method} failed (code {})",
                error["code"].as_i64().unwrap_or_default()
            );
        }
        ensure!(reply["result"].is_object(), "MCP reply missing result");
        Ok(reply["result"].take())
    }

    async fn discover(&mut self) -> Result<Vec<Value>> {
        let init=self.request("initialize",json!({"protocolVersion":VERSION,"capabilities":{},"clientInfo":{"name":"xh","version":env!("CARGO_PKG_VERSION")}})).await?;
        let negotiated = init["protocolVersion"]
            .as_str()
            .context("MCP version missing")?;
        ensure!(
            matches!(
                negotiated,
                VERSION | "2024-11-05" | "2025-03-26" | "2025-11-25"
            ),
            "unsupported MCP protocol version"
        );
        if let Transport::Http { version, .. } = &mut self.transport {
            *version = Some(negotiated.into());
        }
        self.transport
            .exchange(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
            .await?;
        let mut params = json!({});
        let mut cursors = HashSet::new();
        let mut tools = Vec::new();
        loop {
            let page = self.request("tools/list", params).await?;
            let entries = page["tools"].as_array().context("invalid MCP tool list")?;
            ensure!(tools.len() + entries.len() <= 256, "too many MCP tools");
            tools.extend(entries.iter().cloned());
            let Some(cursor) = page["nextCursor"].as_str().filter(|s| !s.is_empty()) else {
                break;
            };
            ensure!(
                cursors.len() < 64 && cursors.insert(cursor.to_owned()),
                "invalid MCP pagination"
            );
            params = json!({"cursor":cursor});
        }
        Ok(tools)
    }
}

#[derive(Default)]
pub(crate) struct Pool {
    clients: Vec<Client>,
    names: BTreeMap<String, (usize, String)>,
}

impl Pool {
    pub async fn connect(
        servers: &Servers,
        root: &Path,
        definitions: &mut Vec<Tool>,
        allowed: impl Fn(&str) -> bool,
    ) -> Result<Self> {
        ensure!(servers.len() <= 16, "too many MCP servers");
        let mut pool = Self::default();
        for (server, config) in servers {
            if !allowed(server) {
                continue;
            }
            ensure!(
                !server.is_empty()
                    && server.len() <= 24
                    && server
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
                "invalid MCP server name"
            );
            let mut client = Client {
                transport: Transport::new(config, root)?,
                next: 0,
            };
            let tools = timeout(Duration::from_secs(20), client.discover())
                .await
                .context("MCP initialization timed out")?
                .with_context(|| format!("cannot initialize MCP server {server}"))?;
            for mut item in tools {
                let raw = item["name"]
                    .as_str()
                    .filter(|s| !s.is_empty() && s.len() <= 256)
                    .context("invalid MCP tool name")?
                    .to_owned();
                let mut name = format!(
                    "mcp__{server}__{}",
                    raw.replace(|c: char| !c.is_ascii_alphanumeric() && c != '-', "_")
                );
                if name.len() > 64 || pool.names.contains_key(&name) {
                    name.truncate(56);
                    name.push_str(&format!("_{}", pool.names.len()));
                }
                ensure!(
                    definitions.len() < 128 && !pool.names.contains_key(&name),
                    "too many or conflicting MCP tools"
                );
                let schema = item["inputSchema"].take();
                ensure!(schema.is_object(), "invalid MCP input schema");
                let description = item["description"].as_str().unwrap_or(&raw).to_owned();
                pool.names.insert(name.clone(), (pool.clients.len(), raw));
                definitions.push(Tool {
                    name,
                    description,
                    parameters: schema,
                });
            }
            pool.clients.push(client);
        }
        Ok(pool)
    }
    pub async fn call(&mut self, name: &str, args: Value) -> Result<String> {
        let (index, original) = self.names.get(name).context("unknown MCP tool")?;
        let result = self.clients[*index]
            .request("tools/call", json!({"name":original,"arguments":args}))
            .await?;
        tool_result(&result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn formats_text_and_embedded_resource_text() {
        let result = json!({"content": [
            {"type": "text", "text": "first"},
            {"type": "resource", "resource": {
                "uri": "file:///notes.txt", "mimeType": "text/plain", "text": "embedded note"
            }},
            {"type": "text", "text": "last"}
        ]});
        assert_eq!(tool_result(&result).unwrap(), "first\nembedded note\nlast");
    }

    #[test]
    fn formats_resource_link() {
        let result = json!({"content": [{
            "type": "resource_link", "uri": "file:///doc.md", "name": "design-doc",
            "mimeType": "text/markdown", "description": "Design notes"
        }]});
        let text = tool_result(&result).unwrap();
        assert_eq!(
            text,
            "[MCP resource_link: design-doc <file:///doc.md> (text/markdown) Design notes]"
        );
    }

    #[test]
    fn formats_structured_content_with_and_without_text() {
        let both = json!({
            "content": [{"type": "text", "text": "summary"}],
            "structuredContent": {"answer": 42}
        });
        assert_eq!(tool_result(&both).unwrap(), "summary\n{\"answer\":42}");
        let alone = json!({"content": [], "structuredContent": {"only": ["x", 1]}});
        assert_eq!(tool_result(&alone).unwrap(), "{\"only\":[\"x\",1]}");
        let absent_content = json!({"structuredContent": {"flag": true}});
        assert_eq!(tool_result(&absent_content).unwrap(), "{\"flag\":true}");
        let fallback = json!({"content": []});
        assert_eq!(tool_result(&fallback).unwrap(), "{\"content\":[]}");
    }

    #[test]
    fn summarizes_non_text_without_raw_base64() {
        let encoded = "c2VjcmV0LWJhc2U2NA==";
        let result = json!({"content": [
            {"type": "image", "data": encoded, "mimeType": "image/png"},
            {"type": "audio", "data": encoded, "mimeType": "audio/wav"},
            {"type": "resource", "resource": {
                "uri": "file:///blob.bin", "mimeType": "application/octet-stream", "blob": encoded
            }},
            {"type": "custom", "data": encoded}
        ]});
        let text = tool_result(&result).unwrap();
        assert!(!text.contains(encoded));
        assert!(text.contains("non-text MCP content: image, image/png"));
        assert!(text.contains("non-text MCP content: audio, audio/wav"));
        assert!(text.contains(
            "non-text MCP content: resource, application/octet-stream, file:///blob.bin"
        ));
        assert!(text.contains("non-text MCP content: custom"));
    }

    #[test]
    fn preserves_tool_error_semantics() {
        let result = json!({
            "content": [{"type": "text", "text": "bad input"}],
            "isError": true
        });
        let error = tool_result(&result).unwrap_err().to_string();
        assert!(error.contains("MCP tool error: bad input"));
    }

    #[test]
    fn detects_event_stream_media_type() {
        assert!(is_event_stream("text/event-stream"));
        assert!(is_event_stream("TEXT/EVENT-STREAM"));
        assert!(is_event_stream("Text/Event-Stream;charset=utf-8"));
        assert!(is_event_stream("text/event-stream ; charset=UTF-8"));
        assert!(is_event_stream("  text/event-stream\t;\tcharset=utf-8  "));
        assert!(!is_event_stream("application/json"));
        assert!(!is_event_stream("text/event-streaming"));
        assert!(!is_event_stream("text/event-streamx; charset=utf-8"));
    }
}
