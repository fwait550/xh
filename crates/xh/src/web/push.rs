use std::{
    collections::HashSet,
    fs,
    io::Write,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use base64::prelude::{BASE64_URL_SAFE_NO_PAD, Engine as _};
use reqwest::{StatusCode, Url};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use web_push_native::{
    WebPushBuilder,
    jwt_simple::algorithms::ES256KeyPair,
    p256::{PublicKey, elliptic_curve::sec1::ToSec1Point},
};

use super::auth::Auth;

const PUSH_FILE: &str = "push.json";
const VERSION: u8 = 1;
const MAX_FILE_BYTES: usize = 512 * 1024;
const MAX_SUBSCRIPTIONS: usize = 64;
const MAX_DEVICE_BYTES: usize = 256;
const MAX_ENDPOINT_BYTES: usize = 2048;
const MAX_KEY_BYTES: usize = 256;
const MAX_TOKEN_BYTES: usize = 1536;
const VAPID_CONTACT: &str = "https://github.com/fwait550/xh";
const PAYLOAD: &[u8] = br#"{"type":"task","state":"completed"}"#;

static LOCK: Mutex<()> = Mutex::new(());

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Store {
    version: u8,
    vapid: String,
    subscriptions: Vec<Subscription>,
}

impl Store {
    fn new() -> Self {
        Self {
            version: VERSION,
            vapid: String::new(),
            subscriptions: Vec::new(),
        }
    }

    fn validate(&self) -> Result<()> {
        ensure!(self.version == VERSION, "unsupported push settings version");
        ensure!(
            self.subscriptions.len() <= MAX_SUBSCRIPTIONS,
            "too many push subscriptions"
        );
        if !self.vapid.is_empty() {
            decode_key(&self.vapid, 32, MAX_KEY_BYTES).context("invalid push signing key")?;
        }
        for subscription in &self.subscriptions {
            subscription
                .validate_structure()
                .context("invalid push subscription entry")?;
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Subscription {
    device: String,
    endpoint: String,
    p256dh: String,
    auth: String,
}

impl Subscription {
    fn validate_structure(&self) -> Result<()> {
        ensure!(valid_device(&self.device), "invalid push device id");
        ensure!(
            !self.endpoint.is_empty()
                && self.endpoint.len() <= MAX_ENDPOINT_BYTES
                && !self.endpoint.bytes().any(|byte| byte.is_ascii_control()),
            "invalid push endpoint"
        );
        decode_key(&self.p256dh, 65, MAX_KEY_BYTES).context("invalid push public key")?;
        decode_key(&self.auth, 16, MAX_KEY_BYTES).context("invalid push auth secret")?;
        Ok(())
    }

    fn validate_recipient(&self) -> Result<()> {
        self.validate_structure()?;
        parse_endpoint(&self.endpoint)?;
        let bytes = decode_key(&self.p256dh, 65, MAX_KEY_BYTES)?;
        ensure!(bytes.first() == Some(&0x04), "invalid push public key");
        PublicKey::from_sec1_bytes(&bytes).map_err(|_| anyhow!("invalid push public key"))?;
        Ok(())
    }
}

#[derive(Deserialize)]
struct SubscriptionInput {
    endpoint: String,
    keys: SubscriptionKeys,
}

#[derive(Deserialize)]
struct SubscriptionKeys {
    p256dh: String,
    auth: String,
}

fn action_of(body: &Value) -> Result<&str> {
    if let Some(action) = body.get("action").and_then(Value::as_str) {
        return match action {
            "key" | "subscribe" | "unsubscribe" => Ok(action),
            _ => bail!("invalid push action"),
        };
    }
    if requested(body.get("key")) {
        return Ok("key");
    }
    if requested(body.get("unsubscribe")) {
        return Ok("unsubscribe");
    }
    if body.get("endpoint").is_some() {
        return Ok("subscribe");
    }
    bail!("invalid push action")
}

fn requested(value: Option<&Value>) -> bool {
    match value {
        Some(Value::Bool(true)) => true,
        Some(Value::String(value)) => value == "1" || value == "true",
        _ => false,
    }
}

/// Handles the authenticated `/api/v1/push` actions for one device.
///
/// `body` is `{"action":"key"}`, `{"action":"subscribe","subscription":{...}}`,
/// or `{"action":"unsubscribe"}`. The key action returns `{"key":"<base64url>"}`;
/// the other actions return `{"ok":true}`.
pub(super) async fn configure(dir: &Path, device: &str, body: Value) -> Result<Value> {
    ensure!(dir.is_dir(), "push profile directory is missing");
    ensure!(valid_device(device), "invalid push device");
    match action_of(&body)? {
        "key" => configure_key(dir),
        "subscribe" => configure_subscribe(dir, device, &body),
        "unsubscribe" => configure_unsubscribe(dir, device),
        _ => bail!("invalid push action"),
    }
}

fn configure_key(dir: &Path) -> Result<Value> {
    let _guard = lock();
    let mut store = read_store(dir)?.unwrap_or_else(Store::new);
    let generated = ensure_vapid(&mut store)?;
    if generated {
        write_store(dir, &store)?;
    }
    Ok(json!({ "key": public_key(&store.vapid)? }))
}

fn configure_subscribe(dir: &Path, device: &str, body: &Value) -> Result<Value> {
    let value = body.get("subscription").unwrap_or(body);
    let input: SubscriptionInput =
        serde_json::from_value(value.clone()).map_err(|_| anyhow!("invalid push subscription"))?;
    let subscription = Subscription {
        device: device.to_owned(),
        endpoint: input.endpoint,
        p256dh: input.keys.p256dh,
        auth: input.keys.auth,
    };
    subscription
        .validate_recipient()
        .context("invalid push subscription")?;

    let _guard = lock();
    let mut store = read_store(dir)?.unwrap_or_else(Store::new);
    ensure_vapid(&mut store)?;
    if let Some(existing) = store
        .subscriptions
        .iter_mut()
        .find(|entry| entry.device == device)
    {
        *existing = subscription;
    } else {
        ensure!(
            store.subscriptions.len() < MAX_SUBSCRIPTIONS,
            "too many push subscriptions"
        );
        store.subscriptions.push(subscription);
    }
    write_store(dir, &store)?;
    Ok(json!({ "ok": true }))
}

fn configure_unsubscribe(dir: &Path, device: &str) -> Result<Value> {
    let _guard = lock();
    if let Some(mut store) = read_store(dir)? {
        let before = store.subscriptions.len();
        store.subscriptions.retain(|entry| entry.device != device);
        if store.subscriptions.len() != before {
            write_store(dir, &store)?;
        }
    }
    Ok(json!({ "ok": true }))
}

/// Removes all push subscriptions for a revoked device. Best effort.
pub(crate) fn revoke(dir: &Path, device: &str) {
    if !valid_device(device) {
        return;
    }
    let _guard = lock();
    let Ok(Some(mut store)) = read_store(dir) else {
        return;
    };
    let before = store.subscriptions.len();
    store.subscriptions.retain(|entry| entry.device != device);
    if store.subscriptions.len() != before {
        let _ = write_store(dir, &store);
    }
}

/// Sends a fixed, generic task-completed notification to active devices.
///
/// Delivery is best effort: errors are ignored and dead subscriptions are
/// removed. The payload never contains session, profile, or device details.
pub(crate) async fn notify(dir: &Path) {
    let Some((vapid, subscriptions)) = active_recipients(dir) else {
        return;
    };
    let Ok(client) = push_client() else {
        return;
    };
    let vapid = Arc::new(vapid);
    let mut tasks = tokio::task::JoinSet::new();
    for subscription in subscriptions {
        let client = client.clone();
        let vapid = Arc::clone(&vapid);
        tasks.spawn(async move {
            let status = deliver(&client, &vapid, &subscription).await;
            (subscription, status)
        });
    }
    while let Some(result) = tasks.join_next().await {
        let Ok((subscription, Ok(status))) = result else {
            continue;
        };
        if matches!(status, StatusCode::NOT_FOUND | StatusCode::GONE) {
            remove_dead(dir, &subscription.device, &subscription.endpoint);
        }
    }
}

fn active_recipients(dir: &Path) -> Option<(Vec<u8>, Vec<Subscription>)> {
    let store = read_store(dir).ok().flatten()?;
    if store.vapid.is_empty() || store.subscriptions.is_empty() {
        return None;
    }
    let vapid = decode_key(&store.vapid, 32, MAX_KEY_BYTES).ok()?;
    let mut auth = Auth::load(dir).ok()?;
    let devices = auth.manage("devices", None).ok()?;
    let ids: HashSet<&str> = devices
        .get("devices")?
        .as_array()?
        .iter()
        .filter_map(|device| device.get("id")?.as_str())
        .collect();
    let subscriptions: Vec<Subscription> = store
        .subscriptions
        .into_iter()
        .filter(|subscription| {
            ids.contains(subscription.device.as_str()) && subscription.validate_recipient().is_ok()
        })
        .collect();
    if subscriptions.is_empty() {
        None
    } else {
        Some((vapid, subscriptions))
    }
}

fn remove_dead(dir: &Path, device: &str, endpoint: &str) {
    let _guard = lock();
    let Ok(Some(mut store)) = read_store(dir) else {
        return;
    };
    let before = store.subscriptions.len();
    store
        .subscriptions
        .retain(|entry| !(entry.device == device && entry.endpoint == endpoint));
    if store.subscriptions.len() != before {
        let _ = write_store(dir, &store);
    }
}

fn push_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .https_only(true)
        .no_proxy()
        .connect_timeout(Duration::from_secs(4))
        .timeout(Duration::from_secs(8))
        .user_agent(concat!("xh/", env!("CARGO_PKG_VERSION")))
        .build()
        .context("cannot create push client")
}

async fn deliver(
    client: &reqwest::Client,
    vapid: &[u8],
    subscription: &Subscription,
) -> Result<StatusCode> {
    let (url, request) = build_push_request(vapid, subscription)?;
    let mut builder = client.post(url);
    for (name, value) in request.headers() {
        if name.as_str() == "content-length" {
            continue;
        }
        builder = builder.header(name.as_str(), value.as_bytes());
    }
    let response = builder
        .body(request.into_body())
        .send()
        .await
        .map_err(|_| anyhow!("push delivery failed"))?;
    Ok(response.status())
}

fn build_push_request(
    vapid: &[u8],
    subscription: &Subscription,
) -> Result<(Url, axum::http::Request<Vec<u8>>)> {
    subscription.validate_recipient()?;
    let url = parse_endpoint(&subscription.endpoint)?;
    let uri: axum::http::Uri = url
        .as_str()
        .parse()
        .map_err(|_| anyhow!("invalid push endpoint"))?;
    let public_key = decode_key(&subscription.p256dh, 65, MAX_KEY_BYTES)?;
    let public_key =
        PublicKey::from_sec1_bytes(&public_key).map_err(|_| anyhow!("invalid push public key"))?;
    let auth_bytes = decode_key(&subscription.auth, 16, MAX_KEY_BYTES)?;
    let mut auth = [0u8; 16];
    auth.copy_from_slice(&auth_bytes);
    let key = parse_vapid(vapid)?;
    let request = WebPushBuilder::new(uri, public_key, auth)
        .with_valid_duration(Duration::from_secs(12 * 60 * 60))
        .with_vapid(&key, VAPID_CONTACT)
        .build(PAYLOAD.to_vec())
        .map_err(|_| anyhow!("cannot build push message"))?;
    Ok((url, request))
}

fn parse_endpoint(endpoint: &str) -> Result<Url> {
    ensure!(
        !endpoint.is_empty()
            && endpoint.len() <= MAX_ENDPOINT_BYTES
            && !endpoint
                .bytes()
                .any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace()),
        "invalid push endpoint"
    );
    let url = Url::parse(endpoint).map_err(|_| anyhow!("invalid push endpoint"))?;
    ensure!(url.scheme() == "https", "push endpoint must use HTTPS");
    ensure!(
        url.username().is_empty() && url.password().is_none(),
        "push endpoint must not contain credentials"
    );
    ensure!(
        url.port().is_none_or(|port| port == 443),
        "push endpoint must use the default HTTPS port"
    );
    ensure!(
        url.fragment().is_none(),
        "push endpoint must not use a fragment"
    );
    let host = url
        .host_str()
        .filter(|host| !host.is_empty() && !host.ends_with('.'))
        .ok_or_else(|| anyhow!("invalid push endpoint"))?;
    let path = url.path();
    let allowed = match host {
        "updates.push.services.mozilla.com" => {
            url.query().is_none()
                && ["/wpush/v1/", "/wpush/v2/"]
                    .iter()
                    .any(|prefix| path.strip_prefix(prefix).is_some_and(valid_token))
        }
        "web.push.apple.com" => {
            url.query().is_none()
                && path
                    .strip_prefix('/')
                    .is_some_and(|token| !token.contains('/') && valid_token(token))
        }
        "fcm.googleapis.com" => {
            url.query().is_none()
                && path
                    .strip_prefix("/fcm/send/")
                    .is_some_and(|token| !token.contains('/') && valid_token(token))
        }
        "android.googleapis.com" => {
            url.query().is_none()
                && path
                    .strip_prefix("/gcm/send/")
                    .is_some_and(|token| !token.contains('/') && valid_token(token))
        }
        _ if host == "notify.windows.com" || host.ends_with(".notify.windows.com") => {
            path == "/w/"
                && url.query_pairs().any(|(name, value)| {
                    name == "token" && !value.is_empty() && value.len() <= MAX_TOKEN_BYTES
                })
        }
        _ => false,
    };
    ensure!(allowed, "unsupported push endpoint");
    Ok(url)
}

fn valid_token(token: &str) -> bool {
    !token.is_empty()
        && token.len() <= MAX_TOKEN_BYTES
        && token.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(byte, b'-' | b'_' | b'.' | b'~' | b'%' | b'=' | b':')
        })
}

fn valid_device(device: &str) -> bool {
    !device.is_empty()
        && device.len() <= MAX_DEVICE_BYTES
        && device.bytes().all(|byte| byte.is_ascii_graphic())
}

fn decode_key(raw: &str, expected: usize, max: usize) -> Result<Vec<u8>> {
    let unpadded = raw.trim_end_matches('=');
    let padding = raw.len() - unpadded.len();
    let needed = (4 - (unpadded.len() % 4)) % 4;
    ensure!(
        (padding == 0 || padding == needed)
            && !unpadded.is_empty()
            && unpadded.len() <= max
            && unpadded
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')),
        "invalid key encoding"
    );
    let bytes = BASE64_URL_SAFE_NO_PAD
        .decode(unpadded)
        .map_err(|_| anyhow!("invalid key encoding"))?;
    ensure!(bytes.len() == expected, "invalid key length");
    Ok(bytes)
}

fn ensure_vapid(store: &mut Store) -> Result<bool> {
    if store.vapid.is_empty() {
        let key = ES256KeyPair::generate();
        store.vapid = BASE64_URL_SAFE_NO_PAD.encode(key.to_bytes());
        return Ok(true);
    }
    parse_vapid(&decode_key(&store.vapid, 32, MAX_KEY_BYTES)?)?;
    Ok(false)
}

fn parse_vapid(bytes: &[u8]) -> Result<ES256KeyPair> {
    ensure!(bytes.len() == 32, "invalid push signing key");
    ES256KeyPair::from_bytes(bytes).map_err(|_| anyhow!("invalid push signing key"))
}

fn public_key(vapid: &str) -> Result<String> {
    let bytes = decode_key(vapid, 32, MAX_KEY_BYTES)?;
    let key = parse_vapid(&bytes)?;
    let compressed = key.public_key().to_bytes();
    let public =
        PublicKey::from_sec1_bytes(&compressed).map_err(|_| anyhow!("invalid push signing key"))?;
    let public = public.to_sec1_point(false);
    let public = public.as_bytes();
    ensure!(
        public.len() == 65 && public[0] == 0x04,
        "invalid push signing key"
    );
    Ok(BASE64_URL_SAFE_NO_PAD.encode(public))
}

fn lock() -> std::sync::MutexGuard<'static, ()> {
    LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn read_store(dir: &Path) -> Result<Option<Store>> {
    let path = dir.join(PUSH_FILE);
    let metadata = match fs::metadata(&path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).context("cannot inspect push settings"),
    };
    ensure!(
        metadata.is_file() && metadata.len() <= MAX_FILE_BYTES as u64,
        "invalid push settings file"
    );
    let data = fs::read(&path).context("cannot read push settings")?;
    ensure!(data.len() <= MAX_FILE_BYTES, "oversized push settings file");
    let store: Store = serde_json::from_slice(&data).context("invalid push settings file")?;
    store.validate().context("invalid push settings file")?;
    Ok(Some(store))
}

fn write_store(dir: &Path, store: &Store) -> Result<()> {
    let data = serde_json::to_vec(store).context("cannot encode push settings")?;
    ensure!(data.len() <= MAX_FILE_BYTES, "oversized push settings file");
    let mut temp = tempfile::NamedTempFile::new_in(dir)
        .context("cannot create push settings temporary file")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))
            .context("cannot secure push settings")?;
    }
    temp.write_all(&data)
        .context("cannot write push settings")?;
    temp.as_file()
        .sync_all()
        .context("cannot sync push settings")?;
    temp.persist(dir.join(PUSH_FILE))
        .map_err(|err| err.error)
        .context("cannot replace push settings")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const P256DH: &str =
        "BLn9b-VR0ca83knDNZ32dCHGyjJp-1riX9ZTN40MqV8K_LpQmLqxC_DoHvqvFXO_nGdAB4W9dogZb_sM-uV4JbY";
    const AUTH: &str = "_ordMnz7uTCmrpBTeUV4Bw";
    const MOZILLA: &str = "https://updates.push.services.mozilla.com/wpush/v2/gAAAAAB-test_token";
    const APPLE: &str = "https://web.push.apple.com/Q-test_token";
    const GOOGLE: &str = "https://fcm.googleapis.com/fcm/send/test_token:APA91b";
    const MICROSOFT: &str = "https://wns2-par02p.notify.windows.com/w/?token=Ag-test_token";

    fn subscription(endpoint: &str) -> Value {
        json!({
            "action": "subscribe",
            "subscription": {
                "endpoint": endpoint,
                "expirationTime": null,
                "keys": { "p256dh": P256DH, "auth": AUTH }
            }
        })
    }

    fn pair(dir: &Path, name: &str) -> String {
        let mut auth = Auth::load(dir).unwrap();
        let code = auth.manage("pair", None).unwrap()["code"]
            .as_str()
            .unwrap()
            .to_owned();
        let token = auth.pair(&code, name).unwrap();
        auth.verify(&token).unwrap().id
    }

    #[test]
    fn accepts_only_known_provider_endpoints() {
        for endpoint in [MOZILLA, APPLE, GOOGLE, MICROSOFT] {
            parse_endpoint(endpoint).unwrap();
        }
        for endpoint in [
            "http://updates.push.services.mozilla.com/wpush/v2/token",
            "https://evil.example/wpush/v2/token",
            "https://fcm.googleapis.com.evil.example/fcm/send/token",
            "https://evil.example/fcm.googleapis.com/fcm/send/token",
            "https://fcm.googleapis.com@evil.example/fcm/send/token",
            "https://user@fcm.googleapis.com/fcm/send/token",
            "https://fcm.googleapis.com:8443/fcm/send/token",
            "https://fcm.googleapis.com/fcm/send/",
            "https://fcm.googleapis.com/fcm/send/a/b",
            "https://fcm.googleapis.com/fcm/send/token?x=1",
            "https://fcm.googleapis.com/fcm/send/token#fragment",
            "https://updates.push.services.mozilla.com/wpush/v3/token",
            "https://web.push.apple.com/a/b",
            "https://notify.windows.com.evil.example/w/?token=abc",
            "https://wns.notify.windows.com/w/?other=abc",
            "https://wns.notify.windows.com/other/?token=abc",
            "https://updates.push.services.mozilla.com./wpush/v2/token",
        ] {
            assert!(parse_endpoint(endpoint).is_err(), "accepted {endpoint}");
        }
    }

    #[tokio::test]
    async fn key_is_stable_and_file_is_private() {
        let dir = tempfile::tempdir().unwrap();
        let first = configure(dir.path(), "device-1", json!({"action": "key"}))
            .await
            .unwrap();
        let second = configure(dir.path(), "device-1", json!({"key": true}))
            .await
            .unwrap();
        assert_eq!(first, second);
        let key = first["key"].as_str().unwrap();
        let bytes = decode_key(key, 65, MAX_KEY_BYTES).unwrap();
        assert_eq!(bytes[0], 0x04);
        assert!(dir.path().join(PUSH_FILE).is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(dir.path().join(PUSH_FILE))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn rejects_malformed_keys() {
        assert!(decode_key("not valid!", 16, 64).is_err());
        assert!(decode_key("AAAA", 16, 64).is_err());
        assert!(decode_key("", 16, 64).is_err());
        assert!(decode_key(&"A".repeat(512), 32, 256).is_err());
        assert!(decode_key(AUTH, 16, MAX_KEY_BYTES).is_ok());
        assert!(decode_key(&format!("{AUTH}=="), 16, MAX_KEY_BYTES).is_ok());
        assert!(decode_key(&format!("{AUTH}="), 16, MAX_KEY_BYTES).is_err());
        assert!(decode_key(&format!("{AUTH}==="), 16, MAX_KEY_BYTES).is_err());
    }

    #[tokio::test]
    async fn subscriptions_are_per_device_and_removed_independently() {
        let dir = tempfile::tempdir().unwrap();
        configure(dir.path(), "device-1", subscription(GOOGLE))
            .await
            .unwrap();
        configure(dir.path(), "device-2", subscription(APPLE))
            .await
            .unwrap();
        configure(dir.path(), "device-1", subscription(MOZILLA))
            .await
            .unwrap();
        let store = read_store(dir.path()).unwrap().unwrap();
        assert_eq!(store.subscriptions.len(), 2);
        assert_eq!(
            store
                .subscriptions
                .iter()
                .find(|entry| entry.device == "device-1")
                .unwrap()
                .endpoint,
            MOZILLA
        );
        configure(dir.path(), "device-1", json!({"action": "unsubscribe"}))
            .await
            .unwrap();
        let store = read_store(dir.path()).unwrap().unwrap();
        assert_eq!(store.subscriptions.len(), 1);
        assert_eq!(store.subscriptions[0].device, "device-2");
    }

    #[tokio::test]
    async fn invalid_subscriptions_do_not_persist_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let foreign = subscription("https://evil.example/push");
        assert!(configure(dir.path(), "device-1", foreign).await.is_err());
        let mut bad_key = subscription(GOOGLE);
        bad_key["subscription"]["keys"]["p256dh"] = json!("AAAA");
        assert!(configure(dir.path(), "device-1", bad_key).await.is_err());
        assert!(read_store(dir.path()).unwrap().is_none());
    }

    #[tokio::test]
    async fn notify_filters_revoked_devices_without_network() {
        let dir = tempfile::tempdir().unwrap();
        let first = pair(dir.path(), "First");
        let second = pair(dir.path(), "Second");
        configure(dir.path(), &first, subscription(GOOGLE))
            .await
            .unwrap();
        configure(dir.path(), &second, subscription(APPLE))
            .await
            .unwrap();
        let (_, active) = active_recipients(dir.path()).unwrap();
        assert_eq!(active.len(), 2);

        let mut auth = Auth::load(dir.path()).unwrap();
        auth.manage("revoke", Some(&first)).unwrap();
        drop(auth);
        let (_, active) = active_recipients(dir.path()).unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].device, second);
    }

    #[test]
    fn revoke_is_idempotent_and_removes_only_target() {
        let dir = tempfile::tempdir().unwrap();
        write_store(
            dir.path(),
            &Store {
                version: VERSION,
                vapid: BASE64_URL_SAFE_NO_PAD.encode([7u8; 32]),
                subscriptions: vec![
                    Subscription {
                        device: "one".into(),
                        endpoint: GOOGLE.into(),
                        p256dh: P256DH.into(),
                        auth: AUTH.into(),
                    },
                    Subscription {
                        device: "two".into(),
                        endpoint: APPLE.into(),
                        p256dh: P256DH.into(),
                        auth: AUTH.into(),
                    },
                ],
            },
        )
        .unwrap();
        revoke(dir.path(), "one");
        revoke(dir.path(), "one");
        let store = read_store(dir.path()).unwrap().unwrap();
        assert_eq!(store.subscriptions.len(), 1);
        assert_eq!(store.subscriptions[0].device, "two");
    }

    #[test]
    fn builds_encrypted_request_with_vapid() {
        let subscription = Subscription {
            device: "device-1".into(),
            endpoint: GOOGLE.into(),
            p256dh: P256DH.into(),
            auth: AUTH.into(),
        };
        let (url, request) = build_push_request(&[7u8; 32], &subscription).unwrap();
        assert_eq!(url.scheme(), "https");
        assert_eq!(
            request.uri().to_string(),
            "https://fcm.googleapis.com/fcm/send/test_token:APA91b"
        );
        let headers = request.headers();
        assert!(
            headers
                .get("authorization")
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("vapid t=")
        );
        assert!(headers.get("ttl").is_some());
        assert_eq!(headers.get("content-encoding").unwrap(), "aes128gcm");
        assert!(headers.get("content-type").is_some());
        assert!(!request.body().is_empty());
        assert!(
            !request
                .body()
                .windows(PAYLOAD.len())
                .any(|window| window == PAYLOAD)
        );
    }

    #[test]
    fn payload_is_fixed_generic_state() {
        let payload: Value = serde_json::from_slice(PAYLOAD).unwrap();
        assert_eq!(payload, json!({"type": "task", "state": "completed"}));
    }
}
