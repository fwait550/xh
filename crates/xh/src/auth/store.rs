//! Private, lock-protected persistent credential store (`$XH_HOME/auth.json`).
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
#[cfg(unix)]
use std::io::ErrorKind;
use std::{
    collections::BTreeMap,
    fmt,
    fs::{self, File},
    io::Read,
    path::Path,
};

pub(crate) const AUTH_FILE: &str = "auth.json";
const AUTH_LOCK_FILE: &str = "auth.lock";
const MAX_AUTH_FILE_BYTES: u64 = 256 * 1024;

#[allow(clippy::large_enum_variant)]
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum StoredCredential {
    Oauth {
        access: String,
        refresh: String,
        /// Unix timestamp in milliseconds when `access` expires.
        expires: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        email: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        enterprise_domain: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        issuer: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base_url: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dpop_key: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dpop_nonce: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        available_models: Vec<String>,
    },
    ApiKey {
        key: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        env: BTreeMap<String, String>,
    },
}

impl fmt::Debug for StoredCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Oauth {
                expires,
                account_id,
                email,
                client_id,
                enterprise_domain,
                issuer,
                base_url,
                dpop_key,
                dpop_nonce,
                available_models,
                ..
            } => f
                .debug_struct("Oauth")
                .field("access", &"<redacted>")
                .field("refresh", &"<redacted>")
                .field("expires", expires)
                .field("account_id", account_id)
                .field("email", email)
                .field("client_id", client_id)
                .field("enterprise_domain", enterprise_domain)
                .field("issuer", issuer)
                .field("base_url", base_url)
                .field("dpop_key", &dpop_key.as_ref().map(|_| "<redacted>"))
                .field("dpop_nonce", &dpop_nonce.as_ref().map(|_| "<redacted>"))
                .field("available_models_len", &available_models.len())
                .finish(),
            Self::ApiKey { env, .. } => {
                let mut dbg = f.debug_struct("ApiKey");
                dbg.field("key", &"<redacted>");
                if !env.is_empty() {
                    let env_keys: Vec<&str> = env.keys().map(String::as_str).collect();
                    dbg.field("env_keys", &env_keys);
                }
                dbg.finish()
            }
        }
    }
}

impl StoredCredential {
    pub(crate) fn credential_kind(&self) -> &'static str {
        match self {
            Self::Oauth { .. } => "oauth",
            Self::ApiKey { .. } => "api_key",
        }
    }

    pub(crate) fn env_value(&self, name: &str) -> Option<&str> {
        match self {
            Self::ApiKey { env, .. } => env
                .get(name)
                .map(String::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty()),
            Self::Oauth { .. } => None,
        }
    }

    /// Safe display hint for UI/status output. NEVER returns any part of
    /// `access`, `refresh`, `dpop_key`, `dpop_nonce`, or `key`.
    pub(crate) fn account_hint(&self) -> Option<String> {
        match self {
            Self::Oauth {
                email,
                enterprise_domain,
                account_id,
                ..
            } => {
                if let Some(email) = email.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    return Some(email.to_owned());
                }
                if let Some(domain) = enterprise_domain
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    return Some(domain.to_owned());
                }
                if let Some(id) = account_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let label: String = if id.chars().count() <= 16 {
                        id.to_owned()
                    } else {
                        let prefix: String = id.chars().take(12).collect();
                        format!("{prefix}...")
                    };
                    return Some(label);
                }
                None
            }
            Self::ApiKey { .. } => None,
        }
    }
}

pub(crate) struct AuthStore;

impl AuthStore {
    pub(crate) fn read(dir: &Path) -> Result<BTreeMap<String, StoredCredential>> {
        read_unlocked(dir)
    }

    pub(crate) fn mutate<T>(
        dir: &Path,
        f: impl FnOnce(&mut BTreeMap<String, StoredCredential>) -> Result<T>,
    ) -> Result<T> {
        ensure_private_dir(dir)?;
        let lock_file = open_lock_file(dir)?;
        lock_file.lock().context("cannot acquire auth.lock")?;
        let mut map = read_unlocked(dir)?;
        let before = map.clone();
        let output = f(&mut map)?;
        if map != before {
            write_atomic_private(dir, &map)?;
        }
        // Lock is released when `lock_file` drops.
        drop(lock_file);
        Ok(output)
    }
}

fn ensure_private_dir(dir: &Path) -> Result<()> {
    if !dir.exists() {
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder
            .recursive(true)
            .create(dir)
            .context("cannot create auth profile directory")?;
    }
    Ok(())
}

fn open_lock_file(dir: &Path) -> Result<File> {
    let lock_path = dir.join(AUTH_LOCK_FILE);
    let mut options = File::options();
    options.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        options
            .mode(0o600)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
        let file = options.open(&lock_path).context("cannot open auth.lock")?;
        let meta = file.metadata().context("cannot inspect auth.lock")?;
        ensure!(
            meta.is_file()
                && meta.nlink() == 1
                && meta.mode() & 0o077 == 0
                && meta.uid() == rustix::process::geteuid().as_raw(),
            "auth.lock must be private and owned by you (mode 0600)"
        );
        Ok(file)
    }
    #[cfg(windows)]
    {
        let _parent = crate::winfs::open_dir(dir)?;
        options.open(&lock_path).context("cannot open auth.lock")
    }
    #[cfg(not(any(unix, windows)))]
    {
        options.open(&lock_path).context("cannot open auth.lock")
    }
}

fn read_unlocked(dir: &Path) -> Result<BTreeMap<String, StoredCredential>> {
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        let path = dir.join(AUTH_FILE);
        let mut options = File::options();
        options.read(true).custom_flags(
            (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32,
        );
        match options.open(&path) {
            Ok(file) => {
                let meta = file.metadata().context("cannot inspect auth.json")?;
                ensure!(
                    meta.is_file()
                        && meta.nlink() == 1
                        && meta.mode() & 0o077 == 0
                        && meta.uid() == rustix::process::geteuid().as_raw(),
                    "auth.json must be private and owned by you (mode 0600)"
                );
                Some(file)
            }
            Err(err) if err.kind() == ErrorKind::NotFound => None,
            Err(err) => return Err(err).context("cannot open auth.json"),
        }
    };
    #[cfg(windows)]
    let file = {
        match crate::winfs::open_dir(dir) {
            Ok(parent) => match crate::winfs::open_child(&parent, AUTH_FILE, false) {
                Ok(file) => Some(file),
                Err(err) if crate::winfs::missing(&err) => None,
                Err(err) => return Err(err).context("cannot open auth.json"),
            },
            Err(err) if crate::winfs::missing(&err) => None,
            Err(err) => return Err(err).context("cannot open auth profile directory"),
        }
    };
    #[cfg(not(any(unix, windows)))]
    let file = match File::open(dir.join(AUTH_FILE)) {
        Ok(file) => Some(file),
        Err(err) if err.kind() == ErrorKind::NotFound => None,
        Err(err) => return Err(err).context("cannot open auth.json"),
    };

    let Some(file) = file else {
        return Ok(BTreeMap::new());
    };
    let mut data = Vec::new();
    file.take(MAX_AUTH_FILE_BYTES + 1)
        .read_to_end(&mut data)
        .context("cannot read auth.json")?;
    ensure!(
        data.len() as u64 <= MAX_AUTH_FILE_BYTES,
        "auth.json exceeds 256 KiB"
    );
    if data.is_empty() {
        return Ok(BTreeMap::new());
    }
    serde_json::from_slice(&data).context("invalid auth.json")
}

fn write_atomic_private(dir: &Path, map: &BTreeMap<String, StoredCredential>) -> Result<()> {
    let encoded = serde_json::to_vec_pretty(map).context("cannot serialize auth.json")?;
    ensure!(
        encoded.len() as u64 <= MAX_AUTH_FILE_BYTES,
        "auth.json exceeds 256 KiB"
    );
    let path = dir.join(AUTH_FILE);
    let mut temp = tempfile::NamedTempFile::new_in(dir)
        .context("cannot create temporary file for auth.json")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))
            .context("cannot set 0600 permissions on auth.json")?;
    }
    std::io::Write::write_all(temp.as_file_mut(), &encoded).context("cannot write auth.json")?;
    temp.as_file().sync_all().context("cannot sync auth.json")?;
    temp.persist(&path)
        .map_err(|err| err.error)
        .context("cannot replace auth.json")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_oauth() -> StoredCredential {
        StoredCredential::Oauth {
            access: "secret-access-token-123".into(),
            refresh: "secret-refresh-token-456".into(),
            expires: 1_900_000_000_000,
            account_id: Some("acct_1234567890abcdef".into()),
            email: Some("user@example.com".into()),
            client_id: Some("client-1".into()),
            enterprise_domain: None,
            issuer: None,
            base_url: None,
            dpop_key: Some("secret-pkcs8-key".into()),
            dpop_nonce: Some("secret-nonce".into()),
            available_models: vec!["gpt-6.3-astra".into()],
        }
    }

    #[test]
    fn debug_redacts_all_secrets_and_account_hint_never_leaks_tokens() {
        let oauth = sample_oauth();
        let debug = format!("{oauth:?}");
        assert!(!debug.contains("secret-access-token-123"));
        assert!(!debug.contains("secret-refresh-token-456"));
        assert!(!debug.contains("secret-pkcs8-key"));
        assert!(!debug.contains("secret-nonce"));
        assert!(debug.contains("<redacted>"));
        assert_eq!(oauth.account_hint().as_deref(), Some("user@example.com"));

        let api_key = StoredCredential::ApiKey {
            key: "sk-live-secret-key".into(),
            env: BTreeMap::from([(
                "AZURE_OPENAI_BASE_URL".into(),
                "https://secret-res.openai.azure.com/openai/v1".into(),
            )]),
        };
        let key_debug = format!("{api_key:?}");
        assert!(!key_debug.contains("sk-live-secret-key"));
        assert!(!key_debug.contains("secret-res"));
        assert!(key_debug.contains("<redacted>"));
        assert!(key_debug.contains("AZURE_OPENAI_BASE_URL"));
        assert_eq!(api_key.account_hint(), None);
        assert_eq!(
            api_key.env_value("AZURE_OPENAI_BASE_URL"),
            Some("https://secret-res.openai.azure.com/openai/v1")
        );

        let legacy: StoredCredential =
            serde_json::from_str(r#"{"type":"api_key","key":"sk-legacy"}"#).unwrap();
        assert_eq!(
            legacy,
            StoredCredential::ApiKey {
                key: "sk-legacy".into(),
                env: BTreeMap::new(),
            }
        );
        let serialized_legacy = serde_json::to_string(&legacy).unwrap();
        assert!(!serialized_legacy.contains("\"env\""));

        let id_only = StoredCredential::Oauth {
            access: "tok-access".into(),
            refresh: "tok-refresh".into(),
            expires: 100,
            account_id: Some("1234567890abcdefghij".into()),
            email: None,
            client_id: None,
            enterprise_domain: None,
            issuer: None,
            base_url: None,
            dpop_key: None,
            dpop_nonce: None,
            available_models: vec![],
        };
        assert_eq!(id_only.account_hint().as_deref(), Some("1234567890ab..."));
    }

    #[test]
    fn store_read_mutate_atomic_and_private() {
        let temp = tempfile::tempdir().unwrap();
        assert!(AuthStore::read(temp.path()).unwrap().is_empty());

        AuthStore::mutate(temp.path(), |map| {
            map.insert("anthropic".into(), sample_oauth());
            Ok(())
        })
        .unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(temp.path().join(AUTH_FILE))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
            let lock_mode = fs::metadata(temp.path().join(AUTH_LOCK_FILE))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(lock_mode, 0o600);
        }

        let loaded = AuthStore::read(temp.path()).unwrap();
        assert_eq!(loaded.get("anthropic"), Some(&sample_oauth()));

        // Reject world-readable auth.json on Unix
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(
                temp.path().join(AUTH_FILE),
                fs::Permissions::from_mode(0o644),
            )
            .unwrap();
            assert!(AuthStore::read(temp.path()).is_err());
            fs::set_permissions(
                temp.path().join(AUTH_FILE),
                fs::Permissions::from_mode(0o600),
            )
            .unwrap();
        }

        // Remove entry
        let removed =
            AuthStore::mutate(temp.path(), |map| Ok(map.remove("anthropic").is_some())).unwrap();
        assert!(removed);
        assert!(AuthStore::read(temp.path()).unwrap().is_empty());
    }
}
