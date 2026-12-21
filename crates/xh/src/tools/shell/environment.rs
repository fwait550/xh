//! Only client-owned variables cross the private socket. Never read the
//! service's environment when constructing a command or a startup process.
use super::{Kind, Shell};
use anyhow::{Context, Result, ensure};
use nix::unistd::{Uid, User};
use std::{
    collections::{BTreeMap, HashMap},
    ffi::{OsStr, OsString},
    os::unix::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

#[derive(PartialEq, Eq)]
pub(crate) struct Environment(pub(super) BTreeMap<OsString, OsString>);

impl Environment {
    pub(crate) fn current_bytes() -> Vec<u8> {
        let mut bytes = Vec::new();
        for (name, value) in std::env::vars_os() {
            bytes.extend_from_slice(name.as_bytes());
            bytes.push(b'=');
            bytes.extend_from_slice(value.as_bytes());
            bytes.push(0);
        }
        bytes
    }

    pub(crate) fn decode(bytes: &[u8]) -> Result<Self> {
        let mut entries = bytes.split(|&byte| byte == 0);
        ensure!(
            entries.next_back() == Some(&[][..]),
            "incomplete shell environment"
        );
        Self::from_entries(entries)
    }

    pub(super) fn from_entries<'a>(entries: impl Iterator<Item = &'a [u8]>) -> Result<Self> {
        let mut vars = BTreeMap::new();
        for entry in entries {
            let eq = entry
                .iter()
                .position(|&c| c == b'=')
                .context("invalid shell variable")?;
            ensure!(eq != 0, "empty shell variable name");
            vars.insert(
                OsString::from_vec(entry[..eq].to_vec()),
                OsString::from_vec(entry[eq + 1..].to_vec()),
            );
        }
        Ok(Self(vars))
    }

    pub(super) fn path(&self, name: &str) -> Option<&Path> {
        self.0.get(OsStr::new(name)).map(Path::new)
    }
}

pub(super) struct Login {
    pub path: PathBuf,
    pub kind: Kind,
    pub home: PathBuf,
}

fn shell_kind(path: &Path) -> Option<Kind> {
    match path.file_name()?.to_str()? {
        "zsh" => Some(Kind::Zsh),
        "bash" => Some(Kind::Bash),
        "sh" => Some(Kind::Sh),
        _ => None,
    }
}

fn executable(path: &Path) -> bool {
    path.is_absolute()
        && path.is_file()
        && rustix::fs::access(path, rustix::fs::Access::EXEC_OK).is_ok()
}

impl Login {
    pub(super) fn resolve(env: &Environment, configured: Option<&Path>) -> Result<Self> {
        let account = User::from_uid(Uid::current()).ok().flatten();
        let home = env
            .path("HOME")
            .filter(|p| !p.as_os_str().is_empty())
            .or_else(|| account.as_ref().map(|a| a.dir.as_path()))
            .filter(|p| p.is_absolute())
            .context("shell needs an absolute HOME directory")?;
        let path = if let Some(path) = configured {
            ensure!(
                executable(path),
                "shell_path must be an absolute path to an executable"
            );
            path
        } else {
            let fallback = if cfg!(target_os = "macos") {
                "/bin/zsh"
            } else {
                "/bin/bash"
            };
            [
                account.as_ref().map(|a| a.shell.as_path()),
                env.path("SHELL"),
                Some(Path::new(fallback)),
                Some(Path::new("/usr/bin/bash")),
                Some(Path::new("/bin/sh")),
            ]
            .into_iter()
            .flatten()
            .find(|p| shell_kind(p).is_some() && executable(p))
            .context("no supported shell found, set shell_path")?
        };
        let kind = shell_kind(path).context("shell_path must name bash, zsh or sh")?;
        Ok(Self {
            path: path.to_owned(),
            kind,
            home: home.to_owned(),
        })
    }
}

/// Equal clients can share a read-only snapshot. Workspace identity is also
/// checked on every use because startup files can depend on the directory.
#[derive(Clone, Default)]
pub(crate) struct Shells {
    configured: Option<PathBuf>,
    sandbox: bool,
    profile: PathBuf,
    sessions: Arc<Mutex<HashMap<String, Arc<Shell>>>>,
}

impl Shells {
    pub(crate) fn new(configured: Option<PathBuf>, sandbox: bool, profile: PathBuf) -> Self {
        Self {
            configured,
            sandbox,
            profile,
            ..Self::default()
        }
    }

    pub(crate) fn bind(&self, session: &str, env: Option<(PathBuf, Environment)>) {
        let Some((root, env)) = env else { return };
        let mut sessions = self.sessions.lock().unwrap();
        // Concurrent first submissions may both have answered the handshake.
        if sessions.contains_key(session) {
            return;
        }
        let shell = sessions
            .values()
            .find(|shell| shell.root == root && *shell.client == env)
            .cloned()
            .unwrap_or_else(|| {
                Arc::new(Shell::new(
                    root,
                    env,
                    self.configured.clone(),
                    self.sandbox,
                    self.profile.clone(),
                ))
            });
        sessions.insert(session.to_owned(), shell);
    }

    pub(crate) fn get(&self, session: &str) -> Option<Arc<Shell>> {
        self.sessions.lock().unwrap().get(session).cloned()
    }

    pub(crate) fn remove(&self, session: &str) {
        self.sessions.lock().unwrap().remove(session);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unix_environment_preserves_non_unicode_newlines_and_empty_values() -> Result<()> {
        let env = Environment::decode(b"KEY=\xff\n=a\0EMPTY=\0TOKEN=unchanged\0")?;
        assert_eq!(env.0[OsStr::new("KEY")].as_bytes(), b"\xff\n=a");
        assert!(env.0[OsStr::new("EMPTY")].is_empty());
        assert_eq!(env.0[OsStr::new("TOKEN")], "unchanged");
        assert!(Environment::decode(b"BAD\0").is_err());
        assert!(Environment::decode(b"X=y").is_err());
        Ok(())
    }
}
