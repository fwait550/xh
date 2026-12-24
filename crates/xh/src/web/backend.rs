use super::{
    api,
    auth::{Auth, Device},
    directories, drafts,
};
use crate::{
    protocol::{Reply, Request},
    server::Service,
    transport::Profile,
};
use anyhow::{Context, Result, ensure};
use axum::{
    Json, Router,
    extract::{
        DefaultBodyLimit, Query, State, WebSocketUpgrade,
        ws::{CloseFrame, Message, WebSocket},
    },
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{env, net::Ipv4Addr, sync::Arc, time::Duration};
use tokio::{
    net::TcpListener,
    sync::{Mutex, watch},
    task::JoinHandle,
    time::{interval, timeout},
};

type Shared = Arc<Web>;
struct Web {
    profile: Profile,
    service: Service,
    origin: String,
    auth: Mutex<Auth>,
    changes: watch::Sender<bool>,
}
struct Running {
    web: Shared,
    task: JoinHandle<()>,
    pinned: bool,
}
pub(crate) struct Gateway {
    profile: Profile,
    running: Option<Running>,
    failed: Option<String>,
}
impl Gateway {
    pub(crate) fn new(profile: Profile) -> Self {
        Self {
            profile,
            running: None,
            failed: None,
        }
    }
    pub(crate) fn pinned(&self) -> bool {
        self.running.as_ref().is_some_and(|r| r.pinned)
    }
    pub(crate) async fn autostart(&mut self, service: Service) {
        if env::var("XH_WEB_DISABLE").as_deref() != Ok("1")
            && let Err(e) = self.start(service).await
        {
            self.failed = Some(e.to_string());
        }
    }
    async fn start(&mut self, service: Service) -> Result<()> {
        if self.running.is_some() {
            return Ok(());
        }
        let port = env::var("XH_WEB_PORT")
            .unwrap_or_else(|_| "0".into())
            .parse::<u16>()
            .context("invalid XH_WEB_PORT")?;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port))
            .await
            .context("cannot bind xh Web port")?;
        let addr = listener.local_addr()?;
        let origin = match env::var("XH_WEB_ORIGIN") {
            Ok(value) => {
                let url = reqwest::Url::parse(&value)?;
                ensure!(
                    url.scheme() == "https" && url.origin().ascii_serialization() == value,
                    "set XH_WEB_ORIGIN to an HTTPS origin without a path"
                );
                value
            }
            Err(_) => format!("http://{addr}"),
        };
        let web = Arc::new(Web {
            profile: self.profile.clone(),
            service,
            origin,
            auth: Mutex::new(Auth::load(&self.profile.dir)?),
            changes: watch::channel(false).0,
        });
        let app = Router::new()
            .route("/api/v1/pair", post(pair))
            .route("/api/v1/logout", post(logout))
            .route("/api/v1/me", get(me))
            .route("/api/v1/hosts", get(hosts))
            .route("/api/v1/directories", get(directories::list))
            .route("/api/v1/push", post(push))
            .route("/api/v1/rpc", post(rpc))
            .route("/api/v1/ws", get(ws))
            .route("/api/v1/archive", get(archive))
            .route("/api/v1/drafts", get(get_drafts).post(save_draft))
            .fallback(asset)
            .layer(DefaultBodyLimit::max(12 * 1024 * 1024))
            .layer(middleware::from_fn_with_state(web.clone(), guard))
            .with_state(web.clone());
        let mut halt = web.changes.subscribe();
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = halt.wait_for(|v| *v).await;
                })
                .await;
        });
        self.running = Some(Running {
            web,
            task,
            pinned: port != 0,
        });
        self.failed = None;
        Ok(())
    }
    pub(crate) async fn stop(&mut self) {
        if let Some(mut r) = self.running.take() {
            r.web.changes.send_replace(true);
            if timeout(Duration::from_secs(1), &mut r.task).await.is_err() {
                r.task.abort();
            }
        }
    }
    pub(crate) async fn manage(
        &mut self,
        service: &Service,
        action: &str,
        id: Option<&str>,
    ) -> Result<Value> {
        match action {
            "stop" => self.stop().await,
            "start" | "pair" | "pair_view" => {
                self.start(service.clone()).await?;
                if let Some(r) = &mut self.running {
                    r.pinned = true;
                }
            }
            _ => {}
        }
        let Some(r) = &self.running else {
            if matches!(action, "devices" | "revoke") {
                return Auth::load(&self.profile.dir)?.manage(action, id);
            }
            return Ok(json!({"running":false,"error":self.failed}));
        };
        let mut data = match action {
            "status" | "start" => json!({}),
            _ => r.web.auth.lock().await.manage(action, id)?,
        };
        if action == "revoke" {
            r.web.changes.send_modify(|_| {});
            if let Some(id) = id {
                super::push::revoke(&self.profile.dir, id);
            }
        }
        data["url"] = json!(r.web.origin);
        data["running"] = json!(true);
        Ok(data)
    }
}

fn error(status: StatusCode, message: impl ToString) -> Response {
    (status, Json(json!({"message":message.to_string()}))).into_response()
}
fn failed(e: anyhow::Error) -> Response {
    error(StatusCode::BAD_REQUEST, e)
}
fn token(headers: &HeaderMap) -> &str {
    headers
        .get(header::COOKIE)
        .and_then(|s| s.to_str().ok())
        .and_then(|s| s.split(';').find_map(|v| v.trim().strip_prefix("xh=")))
        .unwrap_or("")
}
async fn guard(State(web): State<Shared>, mut req: axum::extract::Request, next: Next) -> Response {
    let headers = req.headers();
    let path = req.uri().path();
    let expected = web.origin.split_once("://").unwrap().1;
    let origin = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok());
    let write = req.method() == "POST";
    if headers.get(header::HOST).and_then(|h| h.to_str().ok()) != Some(expected)
        || (write || path == "/api/v1/ws" || origin.is_some()) && origin != Some(&web.origin)
        || write && !headers.get("x-xh").is_some_and(|v| v == "1")
        || *web.changes.borrow()
    {
        return error(StatusCode::FORBIDDEN, "invalid Web origin or request");
    }
    if path.starts_with("/api/") && path != "/api/v1/pair" {
        let Some(device) = web.auth.lock().await.verify(token(headers)) else {
            return error(StatusCode::UNAUTHORIZED, "Pair this device to continue");
        };
        req.extensions_mut().insert(device);
    }
    let mut res = next.run(req).await;
    let h = res.headers_mut();
    h.insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    h.insert(header::CONTENT_SECURITY_POLICY,"default-src 'self'; object-src 'none'; frame-ancestors 'none'; base-uri 'none'; img-src 'self' data: blob:; style-src 'self' 'unsafe-inline'; form-action 'self'".parse().unwrap());
    h.insert(header::REFERRER_POLICY, "no-referrer".parse().unwrap());
    h.insert(header::X_CONTENT_TYPE_OPTIONS, "nosniff".parse().unwrap());
    res
}
async fn asset(uri: axum::http::Uri) -> Response {
    macro_rules! file {
        ($name:literal,$mime:literal) => {
            (
                [(header::CONTENT_TYPE, $mime)],
                include_bytes!(concat!(env!("OUT_DIR"), "/", $name)).as_slice(),
            )
                .into_response()
        };
    }
    match uri.path() {
        "/" => file!("index.html", "text/html; charset=utf-8"),
        "/app.js" => file!("app.js", "text/javascript"),
        "/app.css" => file!("app.css", "text/css"),
        "/icon.svg" => file!("icon.svg", "image/svg+xml"),
        "/manifest.webmanifest" => file!("manifest.webmanifest", "application/manifest+json"),
        "/sw.js" => file!("sw.js", "text/javascript"),
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}
#[derive(Deserialize)]
struct Pair {
    code: String,
    name: String,
}
fn cookie(web: &Web, value: &str, age: u32) -> String {
    format!(
        "xh={value}; Max-Age={age}; Path=/api/v1; HttpOnly; SameSite=Strict{}",
        if web.origin.starts_with("https:") {
            "; Secure"
        } else {
            ""
        }
    )
}
async fn pair(
    State(web): State<Shared>,
    body: Result<Json<Pair>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let Ok(Json(p)) = body else {
        return error(StatusCode::BAD_REQUEST, "invalid device");
    };
    match web.auth.lock().await.pair(&p.code, &p.name) {
        Ok(key) => (
            [(header::SET_COOKIE, cookie(&web, &key, 30 * 86400))],
            Json(json!({"paired":true})),
        )
            .into_response(),
        Err(_) => error(
            StatusCode::FORBIDDEN,
            "Pairing failed. Check the device name and use a fresh code.",
        ),
    }
}
async fn logout(
    State(web): State<Shared>,
    axum::Extension(device): axum::Extension<Device>,
) -> Response {
    if let Err(e) = web.auth.lock().await.manage("revoke", Some(&device.id)) {
        return failed(e);
    }
    super::push::revoke(&web.profile.dir, &device.id);
    web.changes.send_modify(|_| {});
    ([(header::SET_COOKIE, cookie(&web, "", 0))], Json(json!({}))).into_response()
}
async fn push(
    State(web): State<Shared>,
    axum::Extension(d): axum::Extension<Device>,
    Json(body): Json<Value>,
) -> Response {
    match super::push::configure(&web.profile.dir, &d.id, body).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => failed(e),
    }
}
async fn hosts(State(web): State<Shared>, axum::Extension(d): axum::Extension<Device>) -> Response {
    if d.view || env::var("XH_WEB_HOSTS").as_deref() != Ok("1") {
        return error(StatusCode::FORBIDDEN, "Host sharing disabled");
    }
    match crate::remote::overview(&web.profile).await {
        Ok(rows) => Json(
            rows.into_iter()
                .map(|(name, url, result)| json!({"name":name,"url":url,"sessions":result.ok()}))
                .collect::<Vec<_>>(),
        )
        .into_response(),
        Err(e) => failed(e),
    }
}
async fn me(State(web): State<Shared>, axum::Extension(d): axum::Extension<Device>) -> Json<Value> {
    let theme = crate::provider::display_settings(&web.profile.dir)
        .map(|s| s.theme)
        .unwrap_or_default()
        .web_theme();
    Json(json!({
        "id": d.id,
        "name": d.name,
        "view": d.view,
        "hosts": !d.view && env::var("XH_WEB_HOSTS").as_deref() == Ok("1"),
        "version": env!("CARGO_PKG_VERSION"),
        "theme": theme,
    }))
}
async fn rpc(
    State(web): State<Shared>,
    axum::Extension(d): axum::Extension<Device>,
    Json(input): Json<Value>,
) -> Response {
    let request = match api::request(&web.profile, input, d.view).await {
        Ok(r) => r,
        Err(e) => return failed(e),
    };
    let env = match web.service.environment_root(&request).await {
        Ok(Some(root)) => match crate::tools::shell::Environment::decode(
            &crate::tools::shell::Environment::current_bytes(),
        ) {
            Ok(env) => Some((root, env)),
            Err(e) => return failed(e),
        },
        Ok(None) => None,
        Err(e) => return failed(e),
    };
    match web.service.rpc(request, env).await {
        Ok(reply) => Json(reply).into_response(),
        Err(e) => failed(e),
    }
}
#[derive(Deserialize)]
struct Item {
    session: String,
    id: Option<String>,
}
async fn archive(State(web): State<Shared>, Query(q): Query<Item>) -> Response {
    use crate::store::archive;
    match if let Some(id) = q.id {
        archive::item(&web.profile.dir, &q.session, &id).await
    } else {
        archive::get(&web.profile.dir, &q.session).await
    } {
        Ok(v) => Json(v).into_response(),
        Err(e) => failed(e),
    }
}
async fn get_drafts(
    State(web): State<Shared>,
    axum::Extension(d): axum::Extension<Device>,
    Query(q): Query<Item>,
) -> Response {
    if d.view {
        return error(StatusCode::FORBIDDEN, "Read only");
    }
    match drafts::access(web.service.store(), d, q.session, None).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => failed(e),
    }
}
async fn save_draft(
    State(web): State<Shared>,
    axum::Extension(d): axum::Extension<Device>,
    Json(body): Json<drafts::Draft>,
) -> Response {
    if d.view {
        return error(StatusCode::FORBIDDEN, "Read only");
    }
    match drafts::access(web.service.store(), d, body.session.clone(), Some(body)).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => failed(e),
    }
}
#[derive(Deserialize)]
struct Subscription {
    session: Option<String>,
    agent: Option<String>,
    after: Option<u64>,
}
async fn ws(
    State(web): State<Shared>,
    headers: HeaderMap,
    Query(q): Query<Subscription>,
    upgrade: WebSocketUpgrade,
) -> Response {
    let key = token(&headers).to_owned();
    let req = match (q.session, q.agent) {
        (Some(session), Some(name)) => Request::Observe { session, name },
        (Some(session), None) => Request::Watch {
            // Interactive watches include tool detail and agent state. All
            // mutations go through the separately authorized RPC endpoint.
            interactive: true,
            session,
            after: q.after,
        },
        _ => Request::Browse,
    };
    upgrade
        .max_message_size(256)
        .max_frame_size(256)
        .on_upgrade(move |socket| async move {
            let _ = stream(web, req, key, socket).await;
        })
}
async fn stream(web: Shared, req: Request, key: String, mut socket: WebSocket) -> Result<()> {
    req.validate()?;
    let mut changes = web.changes.subscribe();
    let mut replies = match web.service.stream(req).await {
        Ok(replies) => replies,
        Err(e) => {
            if !*changes.borrow() && web.auth.lock().await.verify(&key).is_some() {
                let text = serde_json::to_string(&Reply::Error {
                    message: e.to_string(),
                })?;
                let _ = timeout(
                    Duration::from_secs(10),
                    socket.send(Message::Text(text.into())),
                )
                .await;
            }
            return Ok(());
        }
    };
    let mut check = interval(Duration::from_secs(20));
    let mut last_seen = tokio::time::Instant::now();
    let result: Result<()> = async {
        loop {
            let msg = tokio::select! {
                _ = check.tick() => {
                    if last_seen.elapsed() > Duration::from_secs(60) {
                        return Ok(());
                    }
                    Some(Message::Ping(Default::default()))
                }
                _ = changes.changed() => None,
                frame = socket.recv() => {
                    last_seen = tokio::time::Instant::now();
                    match frame {
                        Some(Ok(Message::Text(s))) if s == "ping" => Some(Message::Text("pong".into())),
                        Some(Ok(Message::Pong(_) | Message::Ping(_))) => None,
                        _ => return Ok(()),
                    }
                }
                reply = replies.next() => {
                    let Some(reply) = reply? else {
                        return Ok(());
                    };
                    if *changes.borrow() || web.auth.lock().await.verify(&key).is_none() {
                        return Ok(());
                    }
                    let text = serde_json::to_string(&reply)?;
                    timeout(Duration::from_secs(10), socket.send(Message::Text(text.into()))).await??;
                    if matches!(reply, Reply::Error { .. } | Reply::Closing) {
                        return Ok(());
                    }
                    continue;
                }
            };
            if *changes.borrow() {
                return Ok(());
            }
            if web.auth.lock().await.verify(&key).is_none() {
                socket
                    .send(Message::Close(Some(CloseFrame {
                        code: 4401,
                        reason: "Device revoked".into(),
                    })))
                    .await?;
                return Ok(());
            }
            if let Some(msg) = msg {
                timeout(Duration::from_secs(10), socket.send(msg)).await??;
            }
        }
    }
    .await;
    replies.close().await;
    result
}
