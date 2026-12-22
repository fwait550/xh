//! Device authentication and one-time pairing for the local web gateway.
//!
//! Only hashes of device tokens and pairing secrets are persisted. Pairing
//! codes are single use, expire after two minutes, and are discarded after a
//! bounded number of failed attempts. Paired devices expire after 30 days.
use anyhow::{Context, Result, anyhow, bail, ensure};
use aws_lc_rs::rand::{SecureRandom, SystemRandom};
use base64::prelude::{BASE64_URL_SAFE_NO_PAD, Engine as _};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Value, json};
use std::{
    io::Read,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

const AUTH_FILE: &str = "devices.json";
const DEVICE_TTL: u64 = 30 * 24 * 60 * 60;
const PAIR_TTL: u64 = 2 * 60;
const MAX_DEVICES: usize = 32;
const MAX_PENDING: usize = 16;
const MAX_ATTEMPTS: u8 = 5;
const MAX_CODE_BYTES: usize = 256;
const MAX_TOKEN_BYTES: usize = 128;
const MAX_NAME_CHARS: usize = 64;
const MAX_NAME_BYTES: usize = 256;
const MAX_FILE_BYTES: u64 = 256 * 1024;
// 12 random bytes encode to 16 URL-safe characters without padding.
const ID_BYTES: usize = 12;
const ID_CHARS: usize = 16;
const SECRET_BYTES: usize = 32;

const PAIR_DOMAIN: &[u8] = b"xh pairing code v1";
const TOKEN_DOMAIN: &[u8] = b"xh device token v1";

#[derive(Clone)]
pub(super) struct Device {
    pub id: String,
    pub name: String,
    pub view: bool,
}

pub(super) struct Auth {
    dir: PathBuf,
    state: State,
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct State {
    #[serde(default)]
    devices: Vec<DeviceRecord>,
    #[serde(default)]
    pairings: Vec<PairingRecord>,
}

#[derive(Clone, Serialize, Deserialize)]
struct DeviceRecord {
    id: String,
    name: String,
    view: bool,
    token_hash: Hash,
    created_at: u64,
    expires_at: u64,
}

#[derive(Clone, Serialize, Deserialize)]
struct PairingRecord {
    id: String,
    code_hash: Hash,
    view: bool,
    expires_at: u64,
    attempts: u8,
}

// The serialized form is the URL-safe base64 digest, never an array of
// numbers and never the credential itself.
#[derive(Clone)]
struct Hash([u8; 32]);

impl Hash {
    fn matches(&self, other: &Self) -> bool {
        let mut difference = 0u8;
        for (left, right) in self.0.iter().zip(other.0.iter()) {
            difference |= left ^ right;
        }
        difference == 0
    }
}

impl Serialize for Hash {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&BASE64_URL_SAFE_NO_PAD.encode(self.0))
    }
}

impl<'de> Deserialize<'de> for Hash {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let text = String::deserialize(deserializer)?;
        let bytes = BASE64_URL_SAFE_NO_PAD
            .decode(text.as_bytes())
            .map_err(|_| serde::de::Error::custom("invalid device auth hash"))?;
        let bytes = <[u8; 32]>::try_from(bytes)
            .map_err(|_| serde::de::Error::custom("invalid device auth hash length"))?;
        Ok(Self(bytes))
    }
}

fn credential_hash(domain: &[u8], secret: &str) -> Hash {
    let mut context = aws_lc_rs::digest::Context::new(&aws_lc_rs::digest::SHA256);
    context.update(domain);
    context.update(&[0]);
    context.update(secret.as_bytes());
    let digest = context.finish();
    let mut bytes = [0u8; 32];
    bytes.copy_from_slice(digest.as_ref());
    Hash(bytes)
}

fn random_bytes<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0u8; N];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| anyhow!("cannot generate device authentication secret"))?;
    Ok(bytes)
}

fn random_secret() -> Result<String> {
    Ok(BASE64_URL_SAFE_NO_PAD.encode(random_bytes::<SECRET_BYTES>()?))
}

fn random_id() -> Result<String> {
    let id = BASE64_URL_SAFE_NO_PAD.encode(random_bytes::<ID_BYTES>()?);
    debug_assert_eq!(id.len(), ID_CHARS);
    Ok(id)
}

fn unique_device_id(state: &State) -> Result<String> {
    for _ in 0..8 {
        let id = random_id()?;
        if state.devices.iter().all(|device| device.id != id) {
            return Ok(id);
        }
    }
    bail!("cannot generate a unique device identifier")
}

fn unique_pairing_id(state: &State) -> Result<String> {
    for _ in 0..8 {
        let id = random_id()?;
        if state.pairings.iter().all(|pairing| pairing.id != id) {
            return Ok(id);
        }
    }
    bail!("cannot generate a unique pairing identifier")
}

fn unix_now() -> Result<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .map_err(|_| anyhow!("system clock is before the Unix epoch"))
}

fn valid_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn device_name(name: &str) -> Result<String> {
    let name = name.trim();
    ensure!(!name.is_empty(), "device name is required");
    ensure!(
        name.chars().count() <= MAX_NAME_CHARS && name.len() <= MAX_NAME_BYTES,
        "device name is too long"
    );
    ensure!(
        !name.chars().any(char::is_control),
        "device name contains control characters"
    );
    Ok(name.to_owned())
}

impl State {
    fn prune(&mut self, now: u64) {
        self.devices.retain(|device| device.expires_at > now);
        self.pairings.retain(|pairing| pairing.expires_at > now);
    }

    fn validate(&self) -> Result<()> {
        ensure!(
            self.devices.len() <= MAX_DEVICES,
            "too many devices in device auth file"
        );
        ensure!(
            self.pairings.len() <= MAX_PENDING,
            "too many pairing codes in device auth file"
        );
        for (index, device) in self.devices.iter().enumerate() {
            ensure!(valid_id(&device.id), "invalid device identifier");
            ensure!(
                self.devices[..index]
                    .iter()
                    .all(|prior| prior.id != device.id),
                "duplicate device identifier"
            );
            let name = device_name(&device.name)?;
            ensure!(name == device.name, "non-canonical device name");
        }
        for (index, pairing) in self.pairings.iter().enumerate() {
            ensure!(valid_id(&pairing.id), "invalid pairing identifier");
            ensure!(
                self.pairings[..index]
                    .iter()
                    .all(|prior| prior.id != pairing.id),
                "duplicate pairing identifier"
            );
            ensure!(
                pairing.attempts <= MAX_ATTEMPTS,
                "invalid pairing attempt count"
            );
        }
        Ok(())
    }
}

impl Auth {
    pub(super) fn load(dir: &Path) -> Result<Self> {
        #[cfg(not(windows))]
        let path = dir.join(AUTH_FILE);
        #[cfg(unix)]
        let file = {
            use std::{
                io::ErrorKind,
                os::unix::fs::{MetadataExt, OpenOptionsExt},
            };
            let mut options = std::fs::File::options();
            options.read(true).custom_flags(
                (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32,
            );
            match options.open(&path) {
                Ok(file) => {
                    let meta = file.metadata().context("cannot inspect device auth file")?;
                    ensure!(
                        meta.is_file()
                            && meta.nlink() == 1
                            && meta.mode() & 0o077 == 0
                            && meta.uid() == rustix::process::geteuid().as_raw(),
                        "device auth file must be private and owned by you (mode 0600)"
                    );
                    Some(file)
                }
                Err(err) if err.kind() == ErrorKind::NotFound => None,
                Err(err) => return Err(err).context("cannot open device auth file"),
            }
        };
        #[cfg(windows)]
        let file = {
            let parent = crate::winfs::open_dir(dir)?;
            match crate::winfs::open_child(&parent, AUTH_FILE, false) {
                Ok(file) => Some(file),
                Err(err) if crate::winfs::missing(&err) => None,
                Err(err) => return Err(err).context("cannot open device auth file"),
            }
        };

        let state = match file {
            Some(file) => {
                let mut data = Vec::new();
                file.take(MAX_FILE_BYTES + 1)
                    .read_to_end(&mut data)
                    .context("cannot read device auth file")?;
                ensure!(
                    data.len() as u64 <= MAX_FILE_BYTES,
                    "oversized device auth file"
                );
                let state: State =
                    serde_json::from_slice(&data).context("invalid device auth file")?;
                state.validate().context("invalid device auth file")?;
                state
            }
            None => State::default(),
        };

        let mut auth = Self {
            dir: dir.to_path_buf(),
            state,
        };
        auth.state.prune(unix_now()?);
        Ok(auth)
    }

    pub(super) fn manage(&mut self, action: &str, id: Option<&str>) -> Result<Value> {
        let now = unix_now()?;
        match action {
            "pair" | "pair_view" => {
                let view = action == "pair_view";
                let mut next = self.state.clone();
                next.prune(now);
                ensure!(
                    next.pairings.len() < MAX_PENDING,
                    "too many active pairing codes"
                );
                let pair_id = unique_pairing_id(&next)?;
                let secret = random_secret()?;
                let code = format!("{pair_id}{secret}");
                let expires_at = now
                    .checked_add(PAIR_TTL)
                    .context("system clock is out of range")?;
                next.pairings.push(PairingRecord {
                    id: pair_id,
                    code_hash: credential_hash(PAIR_DOMAIN, &secret),
                    view,
                    expires_at,
                    attempts: 0,
                });
                self.update(next)?;
                Ok(json!({"code": code, "expires_in": PAIR_TTL}))
            }
            "devices" => {
                let devices: Vec<Value> = self
                    .state
                    .devices
                    .iter()
                    .filter(|device| device.expires_at > now)
                    .map(|device| {
                        json!({
                            "id": device.id,
                            "name": device.name,
                            "view": device.view,
                            "created_at": device.created_at,
                            "expires_at": device.expires_at,
                        })
                    })
                    .collect();
                Ok(json!({"devices": devices}))
            }
            "revoke" => {
                let id = id
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                    .context("revoke requires a device id")?;
                let mut next = self.state.clone();
                next.prune(now);
                let before = next.devices.len();
                next.devices.retain(|device| device.id != id);
                ensure!(next.devices.len() != before, "device not found");
                self.update(next)?;
                Ok(json!({"revoked": id}))
            }
            _ => bail!("unknown auth action: {action}"),
        }
    }

    pub(super) fn pair(&mut self, code: &str, name: &str) -> Result<String> {
        let name = device_name(name)?;
        ensure!(
            !code.is_empty() && code.len() <= MAX_CODE_BYTES,
            "invalid or expired pairing code"
        );
        let Some(pair_id) = code.get(..ID_CHARS).filter(|id| valid_id(id)) else {
            bail!("invalid or expired pairing code");
        };
        let secret = &code[ID_CHARS..];
        let now = unix_now()?;
        let mut next = self.state.clone();
        next.prune(now);
        let Some(index) = next
            .pairings
            .iter()
            .position(|pairing| pairing.id == pair_id)
        else {
            bail!("invalid or expired pairing code");
        };

        let candidate = credential_hash(PAIR_DOMAIN, secret);
        if !next.pairings[index].code_hash.matches(&candidate) {
            let attempts = next.pairings[index].attempts.saturating_add(1);
            if attempts >= MAX_ATTEMPTS {
                next.pairings.remove(index);
            } else {
                next.pairings[index].attempts = attempts;
            }
            self.update(next)?;
            bail!("invalid or expired pairing code");
        }

        ensure!(next.devices.len() < MAX_DEVICES, "device limit reached");
        let device_id = unique_device_id(&next)?;
        let token = random_secret()?;
        let expires_at = now
            .checked_add(DEVICE_TTL)
            .context("system clock is out of range")?;
        let view = next.pairings.remove(index).view;
        next.devices.push(DeviceRecord {
            id: device_id,
            name,
            view,
            token_hash: credential_hash(TOKEN_DOMAIN, &token),
            created_at: now,
            expires_at,
        });
        self.update(next)?;
        Ok(token)
    }

    pub(super) fn verify(&self, token: &str) -> Option<Device> {
        if token.is_empty() || token.len() > MAX_TOKEN_BYTES {
            return None;
        }
        let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
        let candidate = credential_hash(TOKEN_DOMAIN, token);
        let mut matched = None;
        for device in &self.state.devices {
            if device.expires_at > now && device.token_hash.matches(&candidate) {
                matched = Some(Device {
                    id: device.id.clone(),
                    name: device.name.clone(),
                    view: device.view,
                });
            }
        }
        matched
    }

    fn update(&mut self, state: State) -> Result<()> {
        self.save(&state)?;
        self.state = state;
        Ok(())
    }

    fn save(&self, state: &State) -> Result<()> {
        let path = self.dir.join(AUTH_FILE);
        let mut temp = tempfile::NamedTempFile::new_in(&self.dir)
            .context("cannot create device auth temporary file")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            temp.as_file()
                .set_permissions(std::fs::Permissions::from_mode(0o600))
                .context("cannot secure device auth file")?;
        }
        serde_json::to_writer(temp.as_file_mut(), state).context("cannot write device auth")?;
        temp.as_file()
            .sync_all()
            .context("cannot sync device auth")?;
        temp.persist(&path)
            .map_err(|err| err.error)
            .context("cannot replace device auth")?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn load_after_pair(
        temp: &tempfile::TempDir,
        action: &str,
        name: &str,
    ) -> (Auth, String, String) {
        let mut auth = Auth::load(temp.path()).unwrap();
        let managed = auth.manage(action, None).unwrap();
        assert_eq!(managed["expires_in"], PAIR_TTL);
        let code = managed["code"].as_str().unwrap().to_owned();
        let token = auth.pair(&code, name).unwrap();
        (auth, code, token)
    }

    #[test]
    fn pairing_persists_only_hashes_and_authenticates_devices() {
        let temp = tempfile::tempdir().unwrap();
        let (auth, code, token) = load_after_pair(&temp, "pair", "Laptop");
        let raw = fs::read_to_string(temp.path().join(AUTH_FILE)).unwrap();
        assert!(!raw.contains(&token));
        assert!(!raw.contains(&code));
        let secret = &code[ID_CHARS..];
        assert!(!raw.contains(secret));

        let verified = auth.verify(&token).unwrap();
        assert_eq!(verified.name, "Laptop");
        assert!(!verified.view);
        assert!(valid_id(&verified.id));
        assert!(auth.verify("not-a-token").is_none());

        let mut reloaded = Auth::load(temp.path()).unwrap();
        let devices = view_devices(&mut reloaded);
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0]["id"], verified.id);
        assert_eq!(devices[0]["name"], "Laptop");
        assert_eq!(devices[0]["view"], false);
        assert_eq!(
            devices[0]["expires_at"].as_u64().unwrap() - devices[0]["created_at"].as_u64().unwrap(),
            DEVICE_TTL
        );

        let revoked = reloaded.manage("revoke", Some(&verified.id)).unwrap();
        assert_eq!(revoked["revoked"], verified.id);
        assert!(reloaded.verify(&token).is_none());
        assert!(reloaded.manage("revoke", Some(&verified.id)).is_err());
        assert!(Auth::load(temp.path()).unwrap().verify(&token).is_none());

        let raw = fs::read_to_string(temp.path().join(AUTH_FILE)).unwrap();
        assert!(!raw.contains(&token));
    }

    #[test]
    fn pairing_codes_are_single_use_and_can_be_view_only() {
        let temp = tempfile::tempdir().unwrap();
        let mut auth = Auth::load(temp.path()).unwrap();
        let managed = auth.manage("pair_view", None).unwrap();
        let code = managed["code"].as_str().unwrap();
        assert!(
            code.bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        );
        assert_eq!(code.len(), ID_CHARS + 43);
        let token = auth.pair(code, "  Phone  ").unwrap();
        let device = auth.verify(&token).unwrap();
        assert_eq!(device.name, "Phone");
        assert!(device.view);
        assert!(auth.pair(code, "Again").is_err());
        assert!(
            Auth::load(temp.path())
                .unwrap()
                .verify(&token)
                .unwrap()
                .view
        );
    }

    #[test]
    fn pairing_codes_expire_after_two_minutes() {
        let temp = tempfile::tempdir().unwrap();
        let mut auth = Auth::load(temp.path()).unwrap();
        let code = auth.manage("pair", None).unwrap()["code"]
            .as_str()
            .unwrap()
            .to_owned();
        auth.state.pairings[0].expires_at = unix_now().unwrap() - 1;
        auth.update(auth.state.clone()).unwrap();
        assert!(auth.pair(&code, "Late").is_err());
        let mut expired = Auth::load(temp.path()).unwrap();
        assert!(expired.state.pairings.is_empty());
        assert!(expired.pair(&code, "StillLate").is_err());

        let fresh_code = expired.manage("pair", None).unwrap()["code"]
            .as_str()
            .unwrap()
            .to_owned();
        let token = expired.pair(&fresh_code, "OnTime").unwrap();
        assert!(expired.verify(&token).is_some());
    }

    #[test]
    fn wrong_codes_are_attempt_bounded_and_persisted() {
        let temp = tempfile::tempdir().unwrap();
        let mut auth = Auth::load(temp.path()).unwrap();
        let code = auth.manage("pair", None).unwrap()["code"]
            .as_str()
            .unwrap()
            .to_owned();
        let id = &code[..ID_CHARS];
        let mut wrong = code.clone();
        let replacement = if code.ends_with('A') { 'B' } else { 'A' };
        wrong.pop();
        wrong.push(replacement);

        for attempt in 1..MAX_ATTEMPTS {
            let mut fresh = Auth::load(temp.path()).unwrap();
            assert!(fresh.pair(&wrong, "Intruder").is_err());
            let reloaded = Auth::load(temp.path()).unwrap();
            assert_eq!(reloaded.state.pairings[0].attempts, attempt);
        }
        let mut fresh = Auth::load(temp.path()).unwrap();
        assert!(fresh.pair(&wrong, "Intruder").is_err());
        assert!(Auth::load(temp.path()).unwrap().state.pairings.is_empty());
        assert!(fresh.pair(&code, "LockedOut").is_err());
        assert!(fresh.pair(&format!("{id}short"), "Short").is_err());
        assert!(fresh.verify("").is_none());
    }

    #[test]
    fn failed_attempts_below_limit_still_allow_the_code() {
        let temp = tempfile::tempdir().unwrap();
        let mut auth = Auth::load(temp.path()).unwrap();
        let code = auth.manage("pair", None).unwrap()["code"]
            .as_str()
            .unwrap()
            .to_owned();
        let mut wrong = code.clone();
        let replacement = if code.ends_with('A') { 'B' } else { 'A' };
        wrong.pop();
        wrong.push(replacement);
        for _ in 0..(MAX_ATTEMPTS - 1) {
            assert!(auth.pair(&wrong, "Intruder").is_err());
        }
        assert!(auth.pair(&code, "Owner").is_ok());
    }

    #[test]
    fn devices_expire_and_are_bounded_until_revoked() {
        let temp = tempfile::tempdir().unwrap();
        let mut auth = Auth::load(temp.path()).unwrap();
        let mut tokens = Vec::new();
        for index in 0..MAX_DEVICES {
            let code = auth.manage("pair", None).unwrap()["code"]
                .as_str()
                .unwrap()
                .to_owned();
            let token = auth.pair(&code, &format!("Device {index}")).unwrap();
            tokens.push(token);
        }

        let blocked = auth.manage("pair", None).unwrap()["code"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(auth.pair(&blocked, "Overflow").is_err());
        assert_eq!(auth.state.devices.len(), MAX_DEVICES);
        assert_eq!(view_devices(&mut auth).len(), MAX_DEVICES);

        let first = auth.verify(&tokens[0]).unwrap();
        auth.manage("revoke", Some(&first.id)).unwrap();
        assert!(auth.verify(&tokens[0]).is_none());
        // The rejected code was not consumed by the device-limit error.
        auth.pair(&blocked, "Replacement").unwrap();
        assert_eq!(auth.state.devices.len(), MAX_DEVICES);

        // tokens[1] moved to the front when tokens[0]'s device was revoked.
        auth.state.devices[0].expires_at = unix_now().unwrap() - 1;
        auth.update(auth.state.clone()).unwrap();
        let expired_id = auth.state.devices[0].id.clone();
        assert!(auth.verify(&tokens[1]).is_none());
        assert!(auth.manage("revoke", Some(&expired_id)).is_err());
        assert_eq!(view_devices(&mut auth).len(), MAX_DEVICES - 1);
        let mut reloaded = Auth::load(temp.path()).unwrap();
        assert_eq!(view_devices(&mut reloaded).len(), MAX_DEVICES - 1);
        // The expired record is gone, so a new device is allowed.
        let code = reloaded.manage("pair", None).unwrap()["code"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(reloaded.pair(&code, "Fresh").is_ok());
    }

    #[test]
    fn pending_pairings_and_names_are_bounded() {
        let temp = tempfile::tempdir().unwrap();
        let mut auth = Auth::load(temp.path()).unwrap();
        let mut last = String::new();
        for _ in 0..MAX_PENDING {
            last = auth.manage("pair", None).unwrap()["code"]
                .as_str()
                .unwrap()
                .to_owned();
        }
        assert!(auth.manage("pair", None).is_err());
        assert!(auth.manage("pair_view", None).is_err());
        assert!(auth.pair(&last, "").is_err());
        assert!(auth.pair(&last, "   ").is_err());
        assert!(auth.pair(&last, "a\nb").is_err());
        assert!(auth.pair(&last, &"x".repeat(MAX_NAME_CHARS + 1)).is_err());
        assert!(auth.state.devices.is_empty());
        auth.pair(&last, "Valid").unwrap();
        assert_eq!(auth.state.devices.len(), 1);
        assert!(auth.pair(&last, "Reused").is_err());
    }

    #[test]
    fn rejects_unknown_actions_and_bad_revocations() {
        let temp = tempfile::tempdir().unwrap();
        let mut auth = Auth::load(temp.path()).unwrap();
        assert!(auth.manage("disconnect", None).is_err());
        assert!(auth.manage("revoke", None).is_err());
        assert!(auth.manage("revoke", Some("  ")).is_err());
        assert!(auth.manage("revoke", Some("missing")).is_err());
    }

    #[test]
    fn corrupt_or_oversized_state_is_rejected() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(AUTH_FILE);
        fs::write(&path, b"{not json").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        assert!(Auth::load(temp.path()).is_err());

        let mut state = State::default();
        let device = DeviceRecord {
            id: "device".into(),
            name: "One".into(),
            view: false,
            token_hash: credential_hash(TOKEN_DOMAIN, "token"),
            created_at: 1,
            expires_at: u64::MAX,
        };
        state.devices.push(device.clone());
        state.devices.push(device);
        fs::write(&path, serde_json::to_vec(&state).unwrap()).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        assert!(Auth::load(temp.path()).is_err());

        fs::write(&path, vec![b' '; (MAX_FILE_BYTES + 1) as usize]).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        assert!(Auth::load(temp.path()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn persisted_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let (_, _, _) = load_after_pair(&temp, "pair", "Laptop");
        let mode = fs::metadata(temp.path().join(AUTH_FILE))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    fn view_devices(auth: &mut Auth) -> Vec<Value> {
        auth.manage("devices", None).unwrap()["devices"]
            .as_array()
            .unwrap()
            .clone()
    }
}
