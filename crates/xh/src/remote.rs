//! Client for xh's optional HTTPS gateway. Credentials stay in the private
//! profile directory and are only ever sent to the paired origin.

#[cfg(unix)]
use std::fs;
use std::{
    collections::BTreeMap,
    io::{self, IsTerminal, Read, Write},
    path::PathBuf,
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use clap::{Args as ClapArgs, Subcommand};
use futures_util::{SinkExt, StreamExt};
use reqwest::{StatusCode, Url};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::time::timeout;
use tokio_tungstenite::{
    connect_async,
    tungstenite::{Message, client::IntoClientRequest},
};
use uuid::Uuid;

use crate::{
    protocol::{Reply, Request, Turn, safe_text, validate_id, validate_prompt},
    transport::Profile,
};

const REMOTE_FILE: &str = "remote.json";
const MAX_REMOTE_FILE: u64 = 256 * 1024;
const MAX_HOSTS: usize = 64;
const MAX_NAME_CHARS: usize = 64;
const MAX_NAME_BYTES: usize = 256;
const MAX_TOKEN_BYTES: usize = 512;
const MAX_PAIR_RESPONSE: usize = 64 * 1024;
const MAX_RPC_RESPONSE: usize = 32 * 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const HTTP_TIMEOUT: Duration = Duration::from_secs(60);

/// Connect to a paired xh web gateway.
#[derive(Debug, ClapArgs)]
pub(crate) struct Args {
    /// Gateway base URL (https, or http://127.0.0.1 for local testing).
    #[arg(long, global = true, conflicts_with = "host")]
    url: Option<String>,
    /// Saved host name from a previous pairing.
    #[arg(long, global = true, conflicts_with = "url")]
    host: Option<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Pair this machine using a one-time code read from stdin.
    Pair {
        /// Device name shown on the server; also the saved host name.
        #[arg(long)]
        name: Option<String>,
    },
    /// List sessions on the paired server.
    List,
    /// Follow a session's replies over WebSocket.
    Watch {
        session: String,
        /// Replay changes after this sequence number.
        #[arg(long)]
        after: Option<u64>,
    },
    /// Submit a prompt to a session.
    Send {
        session: String,
        prompt: String,
        /// Explicit turn id (defaults to a generated id).
        #[arg(long)]
        request_id: Option<String>,
    },
    /// Cancel a running or queued turn.
    Cancel {
        session: String,
        /// Turn id (defaults to the session's running or latest queued turn).
        turn: Option<String>,
    },
    /// Show active and queued sessions across all paired hosts.
    Overview,
    /// Copy completed text history to a new session on a second paired host.
    Transfer {
        session: String,
        #[arg(long)]
        to: String,
        #[arg(long)]
        directory: String,
        #[arg(long)]
        title: Option<String>,
    },
    /// List saved hosts without printing their credentials.
    Hosts,
    /// Remove one saved host credential.
    Forget { host: String },
}

/// Run a remote gateway command against the local profile's saved hosts.
pub(crate) async fn run(profile: &Profile, args: Args, json: bool) -> Result<()> {
    let Args { url, host, command } = args;
    match command {
        Command::Pair { name } => {
            ensure!(
                host.is_none(),
                "--host cannot be used with pair; pair with --url and a code on stdin"
            );
            let raw = url.context("pair needs --url <https://...>")?;
            let base = BaseUrl::parse(&raw)?;
            let name = match name {
                Some(name) => name.trim().to_owned(),
                None => base.default_name(),
            };
            validate_name(&name)?;
            if io::stdin().is_terminal() {
                eprint!("Pairing code: ");
                io::stderr().flush()?;
            }
            let code = if io::stdin().is_terminal() {
                let mut line = String::new();
                io::stdin().read_line(&mut line)?;
                read_code(line.as_bytes())?
            } else {
                read_code(io::stdin())?
            };
            let token = request_pair(&base, &code, &name).await?;
            save_paired_host(profile, &name, &base.origin, &token)?;
            let mut out = io::stdout();
            print_pair(&mut out, json, &name, &base.origin)?;
        }
        Command::Overview => {
            let mut results = BTreeMap::new();
            for (name, _, sessions) in overview(profile).await? {
                if !json {
                    match &sessions {
                        Ok(rows) => {
                            println!("{} · {} active sessions", safe_text(&name), rows.len());
                            for s in rows {
                                println!(
                                    "  {}  {}  {} queued",
                                    safe_text(&s.id),
                                    safe_text(&s.title),
                                    s.queued
                                );
                            }
                        }
                        Err(e) => println!("{} · {}", safe_text(&name), safe_text(&e.to_string())),
                    }
                }
                results.insert(
                    name,
                    match sessions {
                        Ok(rows) => json!({"sessions":rows}),
                        Err(e) => json!({"error":e.to_string()}),
                    },
                );
            }
            if json {
                println!("{}", serde_json::to_string(&results)?);
            }
        }
        Command::Transfer {
            session,
            to,
            directory,
            title,
        } => {
            let source = connection(profile, url.as_deref(), host.as_deref())?;
            let destination = connection(profile, None, Some(&to))?;
            let Reply::Exported { data } = rpc(&source, &Request::Export { session }).await? else {
                bail!("expected text history")
            };
            let req = json!({"op":"import","target":{"directory":directory,"title":title,"mode":"read"},"data":data});
            let reply = rpc_json(&destination, &req).await?;
            crate::print_reply(&reply, json, false)?;
        }
        Command::Hosts => {
            let hosts = load_hosts(profile)?;
            let mut out = io::stdout();
            print_hosts(&mut out, json, &hosts)?;
        }
        Command::Forget { host } => {
            forget_host(profile, &host)?;
            let mut out = io::stdout();
            if json {
                writeln!(out, "{}", json!({ "forgot": host }))?;
            } else {
                writeln!(out, "forgot {}", safe_text(&host))?;
            }
            out.flush()?;
        }
        Command::List => {
            let conn = connection(profile, url.as_deref(), host.as_deref())?;
            let reply = rpc(&conn, &Request::List).await?;
            crate::print_reply(&reply, json, false)?;
        }
        Command::Watch { session, after } => {
            let conn = connection(profile, url.as_deref(), host.as_deref())?;
            let mut out = io::stdout();
            watch(&conn, &session, after, json, &mut out).await?;
        }
        Command::Send {
            session,
            prompt,
            request_id,
        } => {
            let conn = connection(profile, url.as_deref(), host.as_deref())?;
            let reply = send(&conn, &session, &prompt, request_id).await?;
            crate::print_reply(&reply, json, false)?;
        }
        Command::Cancel { session, turn } => {
            let conn = connection(profile, url.as_deref(), host.as_deref())?;
            let reply = cancel(&conn, &session, turn).await?;
            crate::print_reply(&reply, json, false)?;
        }
    }
    Ok(())
}

fn read_code<R: Read>(mut input: R) -> Result<String> {
    let mut bytes = Vec::new();
    input
        .by_ref()
        .take(4097)
        .read_to_end(&mut bytes)
        .context("cannot read pairing code from stdin")?;
    ensure!(
        bytes.len() <= 4096,
        "pairing code on stdin is too long (max 4096 bytes)"
    );
    let text = String::from_utf8(bytes).context("pairing code on stdin must be UTF-8")?;
    let code = text.trim();
    ensure!(!code.is_empty(), "pairing code is required on stdin");
    ensure!(
        !code.chars().any(char::is_whitespace) && !code.chars().any(char::is_control),
        "pairing code must be a single token without whitespace"
    );
    Ok(code.to_owned())
}

fn validate_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty() && name.trim() == name,
        "host name must not be empty or padded with whitespace"
    );
    ensure!(
        name.chars().count() <= MAX_NAME_CHARS && name.len() <= MAX_NAME_BYTES,
        "host name is too long (max {MAX_NAME_CHARS} characters)"
    );
    ensure!(
        !name.chars().any(char::is_control),
        "host name must not contain control characters"
    );
    Ok(())
}

fn validate_token(token: &str) -> Result<()> {
    ensure!(
        !token.is_empty() && token.len() <= MAX_TOKEN_BYTES,
        "invalid saved device credential"
    );
    ensure!(
        token
            .bytes()
            .all(|b| b.is_ascii_graphic() && !matches!(b, b';' | b',' | b'"' | b'\\')),
        "invalid saved device credential"
    );
    Ok(())
}

type ActiveHost = (String, String, Result<Vec<crate::protocol::Summary>>);

pub(crate) async fn overview(profile: &Profile) -> Result<Vec<ActiveHost>> {
    let hosts = load_hosts(profile)?;
    let mut tasks = tokio::task::JoinSet::new();
    for (name, record) in hosts.hosts {
        let base = BaseUrl::parse(&record.url)?;
        let origin = base.origin.clone();
        tasks.spawn(async move {
            let result = async {
                let conn = Connection::new(base, record.token)?;
                let Reply::Sessions { sessions } = rpc(&conn, &Request::List).await? else {
                    bail!("expected sessions")
                };
                Ok(sessions
                    .into_iter()
                    .filter(|s| s.running.is_some() || s.queued > 0)
                    .collect())
            }
            .await;
            (name, origin, result)
        });
    }
    let mut active = vec![];
    while let Some(result) = tasks.join_next().await {
        active.push(result?);
    }
    active.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(active)
}

#[derive(Debug)]
struct BaseUrl {
    url: Url,
    origin: String,
}

impl BaseUrl {
    fn parse(raw: &str) -> Result<Self> {
        let raw = raw.trim();
        ensure!(
            !raw.chars().any(|c| c.is_control() || c.is_whitespace()),
            "invalid remote URL"
        );
        let url = Url::parse(raw).context("invalid remote URL")?;
        ensure!(
            url.username().is_empty() && url.password().is_none(),
            "remote URL must not contain credentials"
        );
        ensure!(
            url.query().is_none() && url.fragment().is_none(),
            "remote URL must not contain a query or fragment"
        );
        ensure!(
            url.path() == "/" || url.path().is_empty(),
            "remote URL must be an origin without a path"
        );
        ensure!(url.port() != Some(0), "remote URL must not use port zero");
        let host = url.host_str().context("remote URL needs a host")?;
        match url.scheme() {
            "https" => {}
            "http" => ensure!(
                host == "127.0.0.1",
                "plain HTTP is only allowed for http://127.0.0.1"
            ),
            scheme => bail!(
                "remote URL must use https (or http://127.0.0.1 for local testing), not {scheme}"
            ),
        }
        let origin = url.origin().ascii_serialization();
        ensure!(
            origin.starts_with("https://") || origin.starts_with("http://127.0.0.1"),
            "remote URL must use https (or http://127.0.0.1 for local testing)"
        );
        Ok(Self { url, origin })
    }

    fn default_name(&self) -> String {
        let host = self.url.host_str().unwrap_or("remote");
        match self.url.port() {
            Some(port) => format!("{host}:{port}"),
            None => host.to_owned(),
        }
    }

    fn endpoint(&self, path: &str) -> String {
        format!("{}{path}", self.origin)
    }

    fn ws_url(&self, session: &str, after: Option<u64>) -> Result<Url> {
        let mut url = self.url.clone();
        url.set_path("/api/v1/ws");
        url.set_query(None);
        {
            let mut query = url.query_pairs_mut();
            query.append_pair("session", session);
            if let Some(after) = after {
                query.append_pair("after", &after.to_string());
            }
        }
        let scheme = if self.url.scheme() == "https" {
            "wss"
        } else {
            "ws"
        };
        url.set_scheme(scheme)
            .map_err(|_| anyhow!("cannot build remote watch URL"))?;
        Ok(url)
    }
}

#[derive(Debug, Serialize, Deserialize, Default)]
struct HostsFile {
    #[serde(default)]
    hosts: BTreeMap<String, HostRecord>,
}

#[derive(Debug, Serialize, Deserialize)]
struct HostRecord {
    url: String,
    token: String,
}

#[derive(Debug)]
struct Connection {
    base: BaseUrl,
    token: String,
    http: reqwest::Client,
}

impl Connection {
    fn new(base: BaseUrl, token: String) -> Result<Self> {
        validate_token(&token)?;
        let http = http_client()?;
        Ok(Self { base, token, http })
    }
}

fn http_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(HTTP_TIMEOUT)
        .user_agent(concat!("xh/", env!("CARGO_PKG_VERSION")))
        .build()
        .context("cannot initialize remote HTTP client")
}

fn connection(profile: &Profile, url: Option<&str>, host: Option<&str>) -> Result<Connection> {
    let hosts = load_hosts(profile)?;
    let (base, token) = match (url, host) {
        (Some(raw), None) => {
            let base = BaseUrl::parse(raw)?;
            let record = hosts
                .hosts
                .iter()
                .find_map(|(_, record)| (record.url == base.origin).then_some(record))
                .with_context(|| {
                    format!(
                        "no saved credentials for {}; pair with `xh remote --url {} pair`",
                        base.origin, base.origin
                    )
                })?;
            (base, record.token.clone())
        }
        (None, Some(name)) => {
            let record = hosts
                .hosts
                .get(name)
                .with_context(|| format!("unknown saved host {:?}", safe_text(name)))?;
            let base = BaseUrl::parse(&record.url)?;
            (base, record.token.clone())
        }
        (Some(_), Some(_)) => bail!("pass only one of --url or --host"),
        (None, None) => bail!("pass --url <https://...> or --host <name>"),
    };
    Connection::new(base, token)
}

fn hosts_path(profile: &Profile) -> PathBuf {
    profile.dir.join(REMOTE_FILE)
}

fn load_hosts(profile: &Profile) -> Result<HostsFile> {
    if !profile.prepare(false)? {
        return Ok(HostsFile::default());
    }
    #[cfg(unix)]
    let file = {
        let path = hosts_path(profile);
        use std::io::ErrorKind;
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        let mut options = fs::File::options();
        options.read(true).custom_flags(
            (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32,
        );
        match options.open(&path) {
            Ok(file) => {
                let meta = file.metadata().context("cannot inspect remote host file")?;
                ensure!(
                    meta.is_file()
                        && meta.nlink() == 1
                        && meta.mode() & 0o077 == 0
                        && meta.uid() == rustix::process::geteuid().as_raw(),
                    "remote host file must be private and owned by you (mode 0600)"
                );
                Some(file)
            }
            Err(err) if err.kind() == ErrorKind::NotFound => None,
            Err(err) => return Err(err).context("cannot open remote host file"),
        }
    };
    #[cfg(windows)]
    let file = {
        let parent = crate::winfs::open_dir(&profile.dir)?;
        match crate::winfs::open_child(&parent, REMOTE_FILE, false) {
            Ok(file) => Some(file),
            Err(err) if crate::winfs::missing(&err) => None,
            Err(err) => return Err(err).context("cannot open remote host file"),
        }
    };
    let Some(file) = file else {
        return Ok(HostsFile::default());
    };
    let mut data = Vec::new();
    file.take(MAX_REMOTE_FILE + 1)
        .read_to_end(&mut data)
        .context("cannot read remote host file")?;
    ensure!(
        data.len() as u64 <= MAX_REMOTE_FILE,
        "remote host file is too large"
    );
    let hosts: HostsFile = serde_json::from_slice(&data).context("invalid remote host file")?;
    ensure!(
        hosts.hosts.len() <= MAX_HOSTS,
        "too many saved remote hosts (max {MAX_HOSTS})"
    );
    for (name, record) in &hosts.hosts {
        validate_name(name).context("invalid host name in remote host file")?;
        validate_record(record).context("invalid saved host in remote host file")?;
    }
    Ok(hosts)
}

fn validate_record(record: &HostRecord) -> Result<()> {
    let base = BaseUrl::parse(&record.url)?;
    ensure!(
        base.origin == record.url,
        "saved host URL is not a canonical origin"
    );
    validate_token(&record.token)
}

fn save_hosts(profile: &Profile, hosts: &HostsFile) -> Result<()> {
    profile.prepare(true)?;
    let path = hosts_path(profile);
    let mut temp = tempfile::NamedTempFile::new_in(&profile.dir)
        .context("cannot create temporary remote host file")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))
            .context("cannot secure remote host file")?;
    }
    serde_json::to_writer(temp.as_file_mut(), hosts).context("cannot write remote host file")?;
    temp.as_file_mut()
        .write_all(b"\n")
        .context("cannot write remote host file")?;
    temp.as_file()
        .sync_all()
        .context("cannot sync remote host file")?;
    temp.persist(&path)
        .map_err(|err| err.error)
        .context("cannot replace remote host file")?;
    Ok(())
}

fn save_paired_host(profile: &Profile, name: &str, origin: &str, token: &str) -> Result<()> {
    validate_name(name)?;
    validate_token(token)?;
    let mut hosts = load_hosts(profile)?;
    if let Some(previous) = hosts.hosts.get(name) {
        ensure!(
            previous.url == origin,
            "saved host {:?} already points to {}; choose another --name or forget it",
            safe_text(name),
            previous.url
        );
    }
    hosts.hosts.retain(|_, record| record.url != origin);
    ensure!(
        hosts.hosts.len() < MAX_HOSTS,
        "too many saved remote hosts (max {MAX_HOSTS})"
    );
    hosts.hosts.insert(
        name.to_owned(),
        HostRecord {
            url: origin.to_owned(),
            token: token.to_owned(),
        },
    );
    save_hosts(profile, &hosts)
}

fn forget_host(profile: &Profile, name: &str) -> Result<()> {
    let mut hosts = load_hosts(profile)?;
    ensure!(
        hosts.hosts.remove(name).is_some(),
        "unknown saved host {:?}",
        safe_text(name)
    );
    save_hosts(profile, &hosts)
}

fn print_pair<W: Write>(out: &mut W, json: bool, name: &str, origin: &str) -> Result<()> {
    if json {
        writeln!(out, "{}", json!({ "host": name, "url": origin }))?;
    } else {
        writeln!(out, "paired {} with {}", safe_text(name), safe_text(origin))?;
    }
    out.flush()?;
    Ok(())
}

fn print_hosts<W: Write>(out: &mut W, json: bool, hosts: &HostsFile) -> Result<()> {
    if json {
        let list: Vec<_> = hosts
            .hosts
            .iter()
            .map(|(name, record)| json!({ "name": name, "url": record.url }))
            .collect();
        writeln!(out, "{}", json!({ "hosts": list }))?;
    } else if hosts.hosts.is_empty() {
        writeln!(out, "no saved remote hosts")?;
    } else {
        for (name, record) in &hosts.hosts {
            writeln!(out, "{}\t{}", safe_text(name), safe_text(&record.url))?;
        }
    }
    out.flush()?;
    Ok(())
}

#[derive(Serialize)]
struct PairBody<'a> {
    code: &'a str,
    name: &'a str,
}

async fn request_pair(base: &BaseUrl, code: &str, name: &str) -> Result<String> {
    let client = http_client()?;
    let response = client
        .post(base.endpoint("/api/v1/pair"))
        .header("Origin", &base.origin)
        .header("X-XH", "1")
        .header("Accept", "application/json")
        .json(&PairBody { code, name })
        .send()
        .await
        .context("cannot reach remote server")?;
    let status = response.status();
    if !status.is_success() {
        return Err(http_error(response, Some(code), false).await);
    }
    parse_xh_cookie(response.headers())
}

fn parse_xh_cookie(headers: &reqwest::header::HeaderMap) -> Result<String> {
    let mut token: Option<String> = None;
    for value in headers.get_all("set-cookie") {
        let Ok(text) = value.to_str() else {
            continue;
        };
        let Some(pair) = text.split(';').next() else {
            continue;
        };
        let Some((name, value)) = pair.split_once('=') else {
            continue;
        };
        if name.trim() != "xh" {
            continue;
        }
        let value = value.trim();
        ensure!(
            !value.is_empty() && value.len() <= MAX_TOKEN_BYTES,
            "remote server returned an invalid xh cookie"
        );
        ensure!(
            value
                .bytes()
                .all(|b| b.is_ascii_graphic() && !matches!(b, b';' | b',' | b'"' | b'\\')),
            "remote server returned an invalid xh cookie"
        );
        if let Some(previous) = &token {
            ensure!(
                previous == value,
                "remote server returned conflicting xh cookies"
            );
        }
        token = Some(value.to_owned());
    }
    token.context("remote server did not set the xh device cookie")
}

async fn read_limited(response: reqwest::Response, limit: usize) -> Result<Vec<u8>> {
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        bail!("remote response is too large");
    }
    let mut response = response;
    let mut data = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .context("cannot read remote response")?
    {
        ensure!(
            data.len().saturating_add(chunk.len()) <= limit,
            "remote response is too large"
        );
        data.extend_from_slice(&chunk);
    }
    Ok(data)
}

fn sanitize_detail(body: &[u8], secret: Option<&str>) -> String {
    let text = String::from_utf8_lossy(body);
    let trimmed = text.trim();
    let raw = serde_json::from_str::<serde_json::Value>(trimmed)
        .ok()
        .and_then(|value| {
            value
                .get("message")
                .or_else(|| value.get("error"))
                .and_then(|field| field.as_str())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| trimmed.to_owned());
    let redacted = match secret.filter(|secret| !secret.is_empty()) {
        Some(secret) => raw.replace(secret, "[redacted]"),
        None => raw,
    };
    let flat = safe_text(&redacted)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if flat.chars().count() > 300 {
        let mut clipped: String = flat.chars().take(300).collect();
        clipped.push('…');
        clipped
    } else {
        flat
    }
}

async fn http_error(
    response: reqwest::Response,
    secret: Option<&str>,
    auth: bool,
) -> anyhow::Error {
    let status = response.status();
    if status.is_redirection() {
        return anyhow!(
            "remote server returned a redirect (HTTP {}); redirects are not followed",
            status.as_u16()
        );
    }
    let detail = match read_limited(response, MAX_PAIR_RESPONSE).await {
        Ok(body) => sanitize_detail(&body, secret),
        Err(_) => String::new(),
    };
    let suffix = if detail.is_empty() {
        String::new()
    } else {
        format!(": {detail}")
    };
    if auth && matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
        anyhow!(
            "remote server rejected the saved credential (HTTP {}){suffix}; pair again with `xh remote --url <url> pair`",
            status.as_u16()
        )
    } else {
        anyhow!("remote server returned HTTP {}{suffix}", status.as_u16())
    }
}

async fn rpc(conn: &Connection, request: &Request) -> Result<Reply> {
    request.validate()?;
    rpc_json(conn, request).await
}

async fn rpc_json(conn: &Connection, request: &impl Serialize) -> Result<Reply> {
    let response = conn
        .http
        .post(conn.base.endpoint("/api/v1/rpc"))
        .header("Origin", &conn.base.origin)
        .header("X-XH", "1")
        .header("Cookie", format!("xh={}", conn.token))
        .header("Accept", "application/json")
        .json(request)
        .send()
        .await
        .context("cannot reach remote server")?;
    if !response.status().is_success() {
        return Err(http_error(response, Some(&conn.token), true).await);
    }
    let body = read_limited(response, MAX_RPC_RESPONSE).await?;
    let reply: Reply = serde_json::from_slice(&body).context("invalid reply from remote server")?;
    match reply {
        Reply::Error { message } => bail!("{}", safe_text(&message)),
        reply => Ok(reply),
    }
}

async fn send(
    conn: &Connection,
    session: &str,
    prompt: &str,
    request_id: Option<String>,
) -> Result<Reply> {
    validate_id(session)?;
    validate_prompt(prompt)?;
    let id = match request_id {
        Some(id) => id.trim().to_owned(),
        None => Uuid::new_v4().simple().to_string(),
    };
    validate_id(&id)?;
    rpc(
        conn,
        &Request::Submit {
            route: None,
            session: session.to_owned(),
            id,
            prompt: prompt.to_owned(),
            images: Vec::new(),
            max_requests: None,
        },
    )
    .await
}

async fn cancel(conn: &Connection, session: &str, turn: Option<String>) -> Result<Reply> {
    validate_id(session)?;
    let id = match turn {
        Some(id) => {
            let id = id.trim().to_owned();
            validate_id(&id)?;
            id
        }
        None => {
            let reply = rpc(
                conn,
                &Request::History {
                    session: session.to_owned(),
                    before: None,
                },
            )
            .await?;
            let Reply::History { turns, .. } = reply else {
                bail!("unexpected reply while finding the active turn");
            };
            turns
                .iter()
                .rev()
                .find(|turn| turn.status == crate::protocol::Status::Running)
                .or_else(|| {
                    turns
                        .iter()
                        .rev()
                        .find(|turn| turn.status == crate::protocol::Status::Queued)
                })
                .map(|turn| turn.id.clone())
                .context("session has no running or queued turn to cancel")?
        }
    };
    rpc(
        conn,
        &Request::Cancel {
            session: session.to_owned(),
            id,
        },
    )
    .await
}

async fn watch<W: Write>(
    conn: &Connection,
    session: &str,
    after: Option<u64>,
    json: bool,
    out: &mut W,
) -> Result<()> {
    validate_id(session)?;
    let url = conn.base.ws_url(session, after)?;
    let mut request = url
        .as_str()
        .into_client_request()
        .context("cannot build remote watch request")?;
    request.headers_mut().insert(
        "Origin",
        conn.base
            .origin
            .parse()
            .context("invalid remote origin header")?,
    );
    request.headers_mut().insert(
        "Cookie",
        format!("xh={}", conn.token)
            .parse()
            .context("invalid remote cookie header")?,
    );
    let (mut socket, _response) = match timeout(CONNECT_TIMEOUT, connect_async(request)).await {
        Err(_) => bail!("timed out connecting to remote watch"),
        Ok(Err(tokio_tungstenite::tungstenite::Error::Http(response))) => {
            let status = response.status();
            if status.is_redirection() {
                bail!(
                    "remote server returned a redirect (HTTP {}); redirects are not followed",
                    status.as_u16()
                );
            }
            if matches!(status.as_u16(), 401 | 403) {
                bail!(
                    "remote server rejected the saved credential (HTTP {}); pair again with `xh remote --url <url> pair`",
                    status.as_u16()
                );
            }
            bail!(
                "remote server refused remote watch (HTTP {})",
                status.as_u16()
            );
        }
        Ok(Err(err)) => return Err(err).context("cannot open remote watch"),
        Ok(Ok(pair)) => pair,
    };
    let mut line_start = true;
    while let Some(message) = socket.next().await {
        match message.context("remote watch failed")? {
            Message::Text(text) => {
                let reply: Reply = serde_json::from_str(text.as_str())
                    .context("invalid reply from remote server")?;
                if let Reply::Error { message } = &reply {
                    bail!("{}", safe_text(message));
                }
                write_watch_reply(out, json, &reply, &mut line_start)?;
                if matches!(reply, Reply::Closing) {
                    break;
                }
            }
            Message::Ping(_) => {
                // tungstenite queues the matching pong; flushing sends it.
                socket.flush().await.context("remote watch failed")?;
            }
            Message::Pong(_) | Message::Frame(_) => {}
            Message::Close(_) => break,
            Message::Binary(_) => bail!("unexpected binary message from remote watch"),
        }
    }
    Ok(())
}

fn write_watch_reply<W: Write>(
    out: &mut W,
    json: bool,
    reply: &Reply,
    line_start: &mut bool,
) -> Result<()> {
    if json {
        writeln!(out, "{}", serde_json::to_string(reply)?)?;
        out.flush()?;
        return Ok(());
    }
    match reply {
        Reply::Snapshot { session } => {
            for turn in &session.turns {
                write_turn(out, turn, line_start)?;
            }
        }
        Reply::History { turns, .. } => {
            for turn in turns {
                write_turn(out, turn, line_start)?;
            }
        }
        Reply::Turn { turn, .. } => write_turn(out, turn, line_start)?,
        Reply::Event { event, .. } => {
            write_change(out, &event.change, line_start)?;
        }
        Reply::Error { .. } | Reply::Closing | Reply::Ready { .. } | Reply::Web { .. } => {}
        other => {
            if !*line_start {
                writeln!(out)?;
                *line_start = true;
            }
            writeln!(out, "{}", serde_json::to_string(other)?)?;
        }
    }
    out.flush()?;
    Ok(())
}

fn ensure_line_start<W: Write>(out: &mut W, line_start: &mut bool) -> Result<()> {
    if !*line_start {
        writeln!(out)?;
        *line_start = true;
    }
    Ok(())
}

fn write_turn<W: Write>(out: &mut W, turn: &Turn, line_start: &mut bool) -> Result<()> {
    ensure_line_start(out, line_start)?;
    writeln!(out, "> {}", safe_text(&turn.prompt))?;
    let transcript = safe_text(&turn.transcript());
    write!(out, "{transcript}")?;
    *line_start = transcript.ends_with('\n');
    if turn.status != crate::protocol::Status::Completed || turn.error.is_some() {
        ensure_line_start(out, line_start)?;
        writeln!(out, "[{} {}]", safe_text(&turn.id), turn.outcome())?;
    } else if !*line_start {
        writeln!(out)?;
        *line_start = true;
    }
    Ok(())
}

fn write_change<W: Write>(
    out: &mut W,
    change: &crate::protocol::Change,
    line_start: &mut bool,
) -> Result<()> {
    use crate::protocol::Change;
    match change {
        Change::Queued { id, prompt, .. } => {
            ensure_line_start(out, line_start)?;
            writeln!(
                out,
                "queued {}: {}",
                safe_text(id),
                safe_text(prompt)
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
            )?;
        }
        Change::Guided { id, input } => {
            ensure_line_start(out, line_start)?;
            writeln!(out, "guide {}: {}", safe_text(id), safe_text(&input.prompt))?;
        }
        Change::Started { id } => {
            ensure_line_start(out, line_start)?;
            write!(out, "[{}] ", safe_text(id))?;
            *line_start = false;
        }
        Change::Delta { text, .. } => {
            let text = safe_text(text);
            if !text.is_empty() {
                write!(out, "{text}")?;
                *line_start = text.ends_with('\n');
            }
        }
        Change::Withdrawn { id, operation } => {
            ensure_line_start(out, line_start)?;
            writeln!(out, "withdrawn {}: {}", safe_text(id), safe_text(operation))?;
        }
        Change::Finished {
            id, status, error, ..
        } => {
            ensure_line_start(out, line_start)?;
            writeln!(
                out,
                "[{} {}]",
                safe_text(id),
                crate::protocol::format_outcome(*status, error.as_deref())
            )?;
        }
        Change::ToolsChanged { .. }
        | Change::Selected { .. }
        | Change::Usage { .. }
        | Change::Tool { .. } => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    use axum::{
        Router,
        extract::{
            State,
            ws::{Message as WsMessage, WebSocket, WebSocketUpgrade},
        },
        http::HeaderMap,
        response::IntoResponse,
        routing::{get, post},
    };
    use serde_json::Value;
    use tokio::net::TcpListener;

    #[derive(Default)]
    struct Captured {
        pair: Vec<Value>,
        rpc: Vec<Value>,
        ws_query: Vec<String>,
        headers: Vec<(String, String)>,
    }

    struct Mock {
        url: String,
        captured: Arc<Mutex<Captured>>,
        task: tokio::task::JoinHandle<()>,
    }

    type MockState = (
        String,
        Arc<Mutex<Captured>>,
        fn(&Value) -> Reply,
        StatusCode,
    );

    impl Drop for Mock {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    async fn start_mock(reply_for: fn(&Value) -> Reply, status: StatusCode) -> Mock {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let origin = format!("http://{addr}");
        let captured = Arc::new(Mutex::new(Captured::default()));
        let state = (origin.clone(), captured.clone(), reply_for, status);
        let app = Router::new()
            .route("/api/v1/pair", post(mock_pair))
            .route("/api/v1/rpc", post(mock_rpc))
            .route("/api/v1/ws", get(mock_ws))
            .with_state(state);
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Mock {
            url: origin,
            captured,
            task,
        }
    }

    async fn mock_pair(
        State((origin, captured, _, _)): State<MockState>,
        headers: HeaderMap,
        axum::Json(body): axum::Json<Value>,
    ) -> impl IntoResponse {
        assert_eq!(headers.get("origin").unwrap(), origin.as_str());
        assert_eq!(headers.get("x-xh").unwrap(), "1");
        assert!(headers.get("cookie").is_none());
        captured.lock().unwrap().pair.push(body);
        (
            StatusCode::OK,
            [(
                "set-cookie",
                "xh=secret-token; Path=/api/v1; HttpOnly; SameSite=Strict",
            )],
            axum::Json(json!({ "paired": true })),
        )
    }

    async fn mock_rpc(
        State((origin, captured, reply_for, status)): State<MockState>,
        headers: HeaderMap,
        axum::Json(body): axum::Json<Value>,
    ) -> impl IntoResponse {
        assert_eq!(headers.get("origin").unwrap(), origin.as_str());
        assert_eq!(headers.get("x-xh").unwrap(), "1");
        let token = headers.get("cookie").unwrap().to_str().unwrap();
        captured
            .lock()
            .unwrap()
            .headers
            .push(("cookie".to_owned(), token.to_owned()));
        let op = body["op"].as_str().unwrap().to_owned();
        captured.lock().unwrap().rpc.push(body.clone());
        if op == "history" {
            let turn = turn("t1", crate::protocol::Status::Running, "working");
            return axum::Json(Reply::History {
                session: "s1".to_owned(),
                turns: vec![turn],
            })
            .into_response();
        }
        if status != StatusCode::OK {
            return (
                status,
                axum::Json(json!({ "message": format!("bad {}", token) })),
            )
                .into_response();
        }
        axum::Json(reply_for(&body)).into_response()
    }

    async fn mock_ws(
        State((origin, captured, _, _)): State<MockState>,
        headers: HeaderMap,
        axum::extract::Query(query): axum::extract::Query<
            std::collections::HashMap<String, String>,
        >,
        upgrade: WebSocketUpgrade,
    ) -> impl IntoResponse {
        assert_eq!(headers.get("origin").unwrap(), origin.as_str());
        assert_eq!(headers.get("cookie").unwrap(), "xh=secret-token");
        let mut query: Vec<_> = query.into_iter().collect();
        query.sort();
        captured.lock().unwrap().ws_query.push(format!("{query:?}"));
        upgrade.on_upgrade(mock_socket)
    }

    async fn mock_socket(mut socket: WebSocket) {
        socket
            .send(WsMessage::Ping(vec![1, 2, 3].into()))
            .await
            .unwrap();
        loop {
            match timeout(Duration::from_secs(2), socket.recv()).await {
                Ok(Some(Ok(WsMessage::Pong(payload)))) => {
                    assert_eq!(payload.as_ref(), [1, 2, 3]);
                    break;
                }
                Ok(Some(Ok(WsMessage::Close(_)))) | Ok(None) => return,
                Ok(Some(Ok(_))) => {}
                Ok(Some(Err(_))) | Err(_) => panic!("watch client did not answer ping"),
            }
        }
        let snapshot = Reply::Snapshot {
            session: crate::protocol::Snapshot {
                choice: None,
                id: "s1".to_owned(),
                title: "demo".to_owned(),
                seq: 1,
                turns: vec![turn("t1", crate::protocol::Status::Completed, "hello\n")],
            },
        };
        for reply in [
            snapshot,
            Reply::Event {
                session: "s1".to_owned(),
                event: crate::protocol::Event {
                    seq: 2,
                    change: crate::protocol::Change::Delta {
                        id: "t2".to_owned(),
                        text: "next ".to_owned(),
                    },
                },
            },
            Reply::Closing,
        ] {
            socket
                .send(WsMessage::Text(
                    serde_json::to_string(&reply).unwrap().into(),
                ))
                .await
                .unwrap();
        }
        let _ = socket.close().await;
    }

    fn turn(id: &str, status: crate::protocol::Status, output: &str) -> Turn {
        Turn {
            guidance: Vec::new(),
            context_tokens: None,
            boundary: None,
            choice: None,
            max_requests: None,
            stats: None,
            id: id.to_owned(),
            prompt: "prompt".to_owned(),
            output: output.to_owned(),
            status,
            steering: false,
            tools: Vec::new(),
            error: None,
        }
    }

    fn temp_profile() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        }
        dir
    }

    fn test_profile(dir: &tempfile::TempDir) -> Profile {
        Profile {
            dir: dir.path().to_path_buf(),
        }
    }

    #[test]
    fn url_rules_require_https_except_loopback_v4() {
        assert_eq!(
            BaseUrl::parse("https://example.com").unwrap().origin,
            "https://example.com"
        );
        assert_eq!(
            BaseUrl::parse("https://example.com:8443/").unwrap().origin,
            "https://example.com:8443"
        );
        assert_eq!(
            BaseUrl::parse("http://127.0.0.1:8080").unwrap().origin,
            "http://127.0.0.1:8080"
        );
        for bad in [
            "http://example.com",
            "http://localhost:8080",
            "http://127.0.0.2:8080",
            "http://[::1]:8080",
            "ftp://example.com",
            "https://user:pass@example.com",
            "https://example.com/path",
            "https://example.com/?x=1",
            "https://example.com/#x",
            "not a url",
        ] {
            assert!(BaseUrl::parse(bad).is_err(), "should reject {bad}");
        }
    }

    #[test]
    fn code_from_stdin_is_trimmed_and_validated() {
        assert_eq!(read_code("  abc-123\r\n".as_bytes()).unwrap(), "abc-123");
        assert!(read_code(&b""[..]).is_err());
        assert!(read_code("   \n".as_bytes()).is_err());
        assert!(read_code(&b"abc def"[..]).is_err());
        assert!(read_code(&b"abc\ndef"[..]).is_err());
        assert!(read_code(&[b'x'; 4097][..]).is_err());
    }

    #[test]
    fn saved_hosts_are_private_and_have_no_token_in_views() {
        let dir = temp_profile();
        let profile = test_profile(&dir);
        let base = BaseUrl::parse("https://example.com").unwrap();
        save_paired_host(&profile, "Laptop", &base.origin, "secret-token").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let path = dir.path().join(REMOTE_FILE);
            assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        }
        let hosts = load_hosts(&profile).unwrap();
        assert_eq!(hosts.hosts["Laptop"].token, "secret-token");
        let mut output = Vec::new();
        print_hosts(&mut output, false, &hosts).unwrap();
        let text = String::from_utf8(output).unwrap();
        assert!(text.contains("Laptop") && text.contains("https://example.com"));
        assert!(!text.contains("secret-token"));
        let mut json_output = Vec::new();
        print_hosts(&mut json_output, true, &hosts).unwrap();
        let text = String::from_utf8(json_output).unwrap();
        assert!(!text.contains("secret-token"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let path = dir.path().join(REMOTE_FILE);
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        }
        #[cfg(unix)]
        assert!(load_hosts(&profile).is_err());

        let mut output = Vec::new();
        print_pair(
            &mut output,
            false,
            "Laptop",
            &BaseUrl::parse("https://example.com").unwrap().origin,
        )
        .unwrap();
        let text = String::from_utf8(output).unwrap();
        assert!(text.contains("paired Laptop"));
        assert!(!text.contains("secret-token"));
    }

    #[tokio::test]
    async fn pair_list_send_cancel_and_host_lookup() {
        let mock = start_mock(
            |body| match body["op"].as_str().unwrap() {
                "list" => Reply::Sessions {
                    sessions: vec![crate::protocol::Summary {
                        directory: None,
                        id: "s1".to_owned(),
                        title: "demo".to_owned(),
                        seq: 1,
                        running: None,
                        queued: 0,
                        connected: 0,
                    }],
                },
                "submit" => Reply::Turn {
                    session: "s1".to_owned(),
                    turn: turn("t1", crate::protocol::Status::Queued, ""),
                },
                "cancel" => Reply::Turn {
                    session: "s1".to_owned(),
                    turn: turn("t1", crate::protocol::Status::Cancelled, ""),
                },
                op => panic!("unexpected op {op}"),
            },
            StatusCode::OK,
        )
        .await;
        let dir = temp_profile();
        let profile = test_profile(&dir);
        let base = BaseUrl::parse(&mock.url).unwrap();
        let token = request_pair(&base, "code-1", "Laptop").await.unwrap();
        assert_eq!(token, "secret-token");
        save_paired_host(&profile, "Laptop", &base.origin, &token).unwrap();
        let pair_body = mock.captured.lock().unwrap().pair[0].clone();
        assert_eq!(pair_body, json!({ "code": "code-1", "name": "Laptop" }));

        let by_url = connection(&profile, Some(&mock.url), None).unwrap();
        let by_host = connection(&profile, None, Some("Laptop")).unwrap();
        assert_eq!(by_url.base.origin, by_host.base.origin);

        let reply = rpc(&by_host, &Request::List).await.unwrap();
        assert!(matches!(reply, Reply::Sessions { sessions } if sessions.len() == 1));

        let reply = send(&by_url, "s1", "hello", Some("t1".to_owned()))
            .await
            .unwrap();
        assert!(matches!(reply, Reply::Turn { ref turn, .. } if turn.id == "t1"));
        {
            let captured = mock.captured.lock().unwrap();
            assert_eq!(captured.headers[0].0, "cookie");
            assert_eq!(captured.headers[0].1, "xh=secret-token");
            let submit = captured.rpc.iter().find(|b| b["op"] == "submit").unwrap();
            assert_eq!(submit["session"], "s1");
            assert_eq!(submit["id"], "t1");
            assert_eq!(submit["prompt"], "hello");
            assert!(submit.get("route").is_none());
            assert!(submit.get("images").is_none());
        }

        let reply = cancel(&by_host, "s1", None).await.unwrap();
        assert!(
            matches!(reply, Reply::Turn { ref turn, .. } if turn.status == crate::protocol::Status::Cancelled)
        );
        {
            let captured = mock.captured.lock().unwrap();
            let cancel_req = captured.rpc.iter().find(|b| b["op"] == "cancel").unwrap();
            assert_eq!(cancel_req["id"], "t1");
            assert!(captured.rpc.iter().any(|b| b["op"] == "history"));
        }

        let unknown = BaseUrl::parse("https://unknown.example").unwrap();
        let err = connection(&profile, Some(&unknown.origin), None).unwrap_err();
        assert!(err.to_string().contains("no saved credentials"));
        assert!(connection(&profile, None, Some("missing")).is_err());

        forget_host(&profile, "Laptop").unwrap();
        assert!(connection(&profile, Some(&mock.url), None).is_err());
    }

    #[tokio::test]
    async fn watch_streams_json_and_human_and_answers_ping() {
        let mock = start_mock(|_| panic!("no rpc expected"), StatusCode::OK).await;
        let dir = temp_profile();
        let profile = test_profile(&dir);
        let base = BaseUrl::parse(&mock.url).unwrap();
        let req = Request::Watch {
            interactive: false,
            session: "s1".to_owned(),
            after: Some(3),
        };
        // Capture origin/cookie path through a saved host plus direct watch.
        save_paired_host(&profile, "Laptop", &base.origin, "secret-token").unwrap();
        let conn = connection(&profile, None, Some("Laptop")).unwrap();
        let _ = req;

        let mut json_out = Vec::new();
        watch(&conn, "s1", Some(3), true, &mut json_out)
            .await
            .unwrap();
        let text = String::from_utf8(json_out).unwrap();
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(
            serde_json::from_str::<Value>(lines[0]).unwrap(),
            serde_json::to_value(Reply::Snapshot {
                session: crate::protocol::Snapshot {
                    choice: None,
                    id: "s1".to_owned(),
                    title: "demo".to_owned(),
                    seq: 1,
                    turns: vec![turn("t1", crate::protocol::Status::Completed, "hello\n")],
                }
            })
            .unwrap()
        );
        assert!(lines[1].contains("\"delta\""));
        assert!(lines[2].contains("\"closing\""));
        assert!(!text.contains("secret-token"));
        assert_eq!(
            mock.captured.lock().unwrap().ws_query,
            vec!["[(\"after\", \"3\"), (\"session\", \"s1\")]".to_owned()]
        );

        let mut human_out = Vec::new();
        watch(&conn, "s1", None, false, &mut human_out)
            .await
            .unwrap();
        let text = String::from_utf8(human_out).unwrap();
        assert!(text.contains("> prompt"));
        assert!(text.contains("hello"));
        assert!(text.contains("next"));
    }

    #[tokio::test]
    async fn redirects_errors_and_redirect_status_are_rejected() {
        let mock = start_mock(
            |_| Reply::Sessions {
                sessions: Vec::new(),
            },
            StatusCode::UNAUTHORIZED,
        )
        .await;
        let dir = temp_profile();
        let profile = test_profile(&dir);
        let base = BaseUrl::parse(&mock.url).unwrap();
        let token = request_pair(&base, "code-1", "Laptop").await.unwrap();
        save_paired_host(&profile, "Laptop", &base.origin, &token).unwrap();
        let conn = connection(&profile, Some(&mock.url), None).unwrap();
        let err = rpc(&conn, &Request::List).await.unwrap_err();
        let text = err.to_string();
        assert!(text.contains("rejected the saved credential"));
        assert!(!text.contains("secret-token"));

        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let redirect_task = tokio::spawn(async move {
            let app = Router::new()
                .route(
                    "/api/v1/rpc",
                    post(|| async {
                        (
                            StatusCode::FOUND,
                            [("location", "http://127.0.0.1:1/api/v1/rpc")],
                        )
                    }),
                )
                .route(
                    "/api/v1/pair",
                    post(|| async { (StatusCode::OK, [("set-cookie", "xh=token")]) }),
                );
            let _ = axum::serve(listener, app).await;
        });
        let base = BaseUrl::parse(&format!("http://{addr}")).unwrap();
        let conn = Connection::new(base, "token".to_owned()).unwrap();
        let err = rpc(&conn, &Request::List).await.unwrap_err();
        assert!(err.to_string().contains("redirect"));
        redirect_task.abort();
    }

    #[tokio::test]
    async fn pair_requires_xh_cookie() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let app =
                Router::new().route("/api/v1/pair", post(|| async { (StatusCode::OK, "{}") }));
            let _ = axum::serve(listener, app).await;
        });
        let base = BaseUrl::parse(&format!("http://{addr}")).unwrap();
        let err = request_pair(&base, "code-1", "Laptop").await.unwrap_err();
        assert!(err.to_string().contains("did not set the xh device cookie"));
        task.abort();
    }
}
