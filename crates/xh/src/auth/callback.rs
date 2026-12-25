//! One-shot loopback HTTP callback server for browser OAuth flows.
use crate::auth::pkce::parse_query_pairs;
use anyhow::{Context, Result, anyhow};
use std::time::Duration;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::oneshot,
    task::JoinHandle,
    time::timeout,
};

const MAX_REQUEST_BYTES: usize = 16 * 1024;
const CONNECTION_IO_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CallbackPayload {
    pub code: String,
    pub state: Option<String>,
    pub client_id: Option<String>,
}

pub(crate) struct CallbackOptions {
    pub host: String,
    pub port: u16,
    pub fallback_ephemeral: bool,
    pub path: String,
    pub redirect_host: String,
    pub expected_state: Option<String>,
    pub require_client_id: bool,
    pub provider_name: String,
}

pub(crate) struct CallbackServer {
    pub redirect_uri: String,
    task: Option<JoinHandle<()>>,
}

impl CallbackServer {
    pub(crate) async fn bind(
        opts: CallbackOptions,
    ) -> Result<(Self, oneshot::Receiver<Result<CallbackPayload>>)> {
        let listener = match TcpListener::bind((opts.host.as_str(), opts.port)).await {
            Ok(listener) => listener,
            Err(err) if opts.fallback_ephemeral && opts.port != 0 => {
                TcpListener::bind((opts.host.as_str(), 0))
                    .await
                    .with_context(|| {
                        format!(
                            "cannot bind loopback OAuth callback server (port {} error: {err})",
                            opts.port
                        )
                    })?
            }
            Err(err) => {
                return Err(err).with_context(|| {
                    format!(
                        "cannot bind loopback OAuth callback server on {}:{}",
                        opts.host, opts.port
                    )
                });
            }
        };
        let actual_port = listener.local_addr()?.port();
        let host_part = if opts.redirect_host.contains(':') && !opts.redirect_host.starts_with('[')
        {
            format!("[{}]", opts.redirect_host)
        } else {
            opts.redirect_host.clone()
        };
        let redirect_uri = format!("http://{host_part}:{actual_port}{}", opts.path);
        let (tx, rx) = oneshot::channel();

        let task = tokio::spawn(async move {
            run_accept_loop(listener, opts, tx).await;
        });

        Ok((
            Self {
                redirect_uri,
                task: Some(task),
            },
            rx,
        ))
    }

    pub(crate) fn close(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

impl Drop for CallbackServer {
    fn drop(&mut self) {
        self.close();
    }
}

async fn run_accept_loop(
    listener: TcpListener,
    opts: CallbackOptions,
    tx: oneshot::Sender<Result<CallbackPayload>>,
) {
    let mut tx = Some(tx);
    loop {
        let (mut stream, _) = match listener.accept().await {
            Ok(conn) => conn,
            Err(_) => break,
        };
        let Some(request_line) = read_request_line(&mut stream).await else {
            let _ = write_html(&mut stream, 400, "Bad Request", "Malformed OAuth callback.").await;
            continue;
        };
        let mut parts = request_line.split_ascii_whitespace();
        let method = parts.next().unwrap_or_default();
        let target = parts.next().unwrap_or_default();
        let (path, query) = target.split_once('?').unwrap_or((target, ""));

        if method != "GET" || path != opts.path {
            let _ = write_html(&mut stream, 404, "Not Found", "Callback route not found.").await;
            continue;
        }

        let params = parse_query_pairs(query);
        let get_param = |name: &str| -> Option<String> {
            params
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.clone())
                .filter(|v| !v.is_empty())
        };

        let state = get_param("state");
        if let Some(expected) = opts.expected_state.as_deref()
            && state.as_deref() != Some(expected)
        {
            let _ = write_html(
                &mut stream,
                400,
                "State Mismatch",
                "State mismatch. Please return to xh and use the latest sign-in link.",
            )
            .await;
            // Ignore stale/unrelated callbacks without aborting the active sign-in.
            continue;
        }

        if let Some(error) = get_param("error") {
            let detail = get_param("error_description").unwrap_or_else(|| error.clone());
            let body = format!(
                "{} authorization failed: {}",
                html_escape(&opts.provider_name),
                html_escape(&detail)
            );
            let _ = write_html(&mut stream, 400, "Sign-In Failed", &body).await;
            if let Some(sender) = tx.take() {
                let _ = sender.send(Err(anyhow!(
                    "{} authorization failed: {detail}",
                    opts.provider_name
                )));
            }
            break;
        }

        let Some(code) = get_param("code") else {
            let _ = write_html(
                &mut stream,
                400,
                "Missing Code",
                "Missing authorization code in callback.",
            )
            .await;
            continue;
        };

        let client_id = get_param("client_id");
        if opts.require_client_id && client_id.is_none() {
            let _ = write_html(
                &mut stream,
                400,
                "Missing Client ID",
                "Callback did not include an issued client_id.",
            )
            .await;
            continue;
        }

        let body = format!(
            "Signed in to {}. You may now close this window and return to xh.",
            html_escape(&opts.provider_name)
        );
        let _ = write_html(&mut stream, 200, "Signed In", &body).await;
        if let Some(sender) = tx.take() {
            let _ = sender.send(Ok(CallbackPayload {
                code,
                state,
                client_id,
            }));
        }
        break;
    }
}

async fn read_request_line(stream: &mut TcpStream) -> Option<String> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    let read_res = timeout(CONNECTION_IO_TIMEOUT, async {
        loop {
            let n = stream.read(&mut chunk).await.ok()?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            if buf.windows(4).any(|w| w == b"\r\n\r\n")
                || buf.windows(2).any(|w| w == b"\n\n")
                || buf.len() >= MAX_REQUEST_BYTES
            {
                break;
            }
        }
        Some(())
    })
    .await
    .ok()
    .flatten();
    read_res?;
    let text = String::from_utf8_lossy(&buf);
    text.lines().next().map(str::to_owned)
}

async fn write_html(stream: &mut TcpStream, status: u16, title: &str, message: &str) -> Result<()> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        _ => "Error",
    };
    let html = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>{title} — xh</title>\
         <style>body{{font-family:system-ui,-apple-system,sans-serif;max-width:520px;margin:4rem auto;padding:0 1.5rem;line-height:1.5;color:#111;}}\
         h1{{font-size:1.25rem;margin-bottom:.5rem;}}p{{color:#444;}}</style></head>\
         <body><h1>{title}</h1><p>{message}</p></body></html>"
    );
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: text/html; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         Connection: close\r\n\r\n\
         {html}",
        html.len()
    );
    let _ = timeout(CONNECTION_IO_TIMEOUT, async {
        stream.write_all(response.as_bytes()).await?;
        stream.shutdown().await
    })
    .await;
    Ok(())
}

fn html_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn callback_server_ignores_wrong_path_and_state_then_accepts_valid_code() {
        let (server, rx) = CallbackServer::bind(CallbackOptions {
            host: "127.0.0.1".into(),
            port: 0,
            fallback_ephemeral: true,
            path: "/callback".into(),
            redirect_host: "127.0.0.1".into(),
            expected_state: Some("expected-state".into()),
            require_client_id: false,
            provider_name: "Anthropic".into(),
        })
        .await
        .unwrap();

        let client = reqwest::Client::new();
        let base = server.redirect_uri.trim_end_matches("/callback");

        // 1. Unrelated path returns 404 without terminating server
        let r1 = client
            .get(format!("{base}/favicon.ico"))
            .send()
            .await
            .unwrap();
        assert_eq!(r1.status(), 404);

        // 2. Wrong state returns 400 without terminating server
        let r2 = client
            .get(format!("{base}/callback?code=stale&state=wrong"))
            .send()
            .await
            .unwrap();
        assert_eq!(r2.status(), 400);

        // 3. Valid state + code succeeds
        let r3 = client
            .get(format!(
                "{base}/callback?code=good-code-123&state=expected-state"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(r3.status(), 200);
        let body = r3.text().await.unwrap();
        assert!(body.contains("Signed in to Anthropic"));

        let payload = rx.await.unwrap().unwrap();
        assert_eq!(payload.code, "good-code-123");
        assert_eq!(payload.state.as_deref(), Some("expected-state"));
    }
}
