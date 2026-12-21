//! Run shell startup and commands inside bubblewrap when enabled. Every path
//! exposed to the sandbox is explicit; unavailable or unsafe setups fail.
use super::{Environment, Login};
use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    fs,
    io::ErrorKind,
    path::{Component, Path, PathBuf},
};
use tokio::process::Command;

const BWRAP: &str = "/usr/bin/bwrap";
const SANDBOX_HOME: &str = "/tmp/home";
const SAFE_PATH: &str = "/usr/bin:/bin";
const UNSAFE_ROOTS: &[&str] = &[
    "/usr", "/bin", "/sbin", "/lib", "/lib64", "/lib32", "/libx32", "/etc", "/proc", "/sys",
    "/dev", "/run", "/boot", "/root",
];
const SYSTEM_DIRS: &[&str] = &["/bin", "/sbin", "/lib", "/lib64", "/lib32", "/libx32"];
const ETC_FILES: &[&str] = &[
    "/etc/passwd",
    "/etc/group",
    "/etc/ld.so.cache",
    "/etc/localtime",
    "/etc/nsswitch.conf",
];
const PROTECTED: &[&str] = &[".git", ".xh", ".fx"];

pub(super) struct Sandbox {
    root: PathBuf,
    protected: Vec<PathBuf>,
}

pub(super) fn available() -> Result<()> {
    ensure!(
        cfg!(target_os = "linux"),
        "shell sandbox requires Linux with /usr/bin/bwrap"
    );
    let metadata = fs::metadata(BWRAP).context("shell sandbox requires /usr/bin/bwrap")?;
    ensure!(
        metadata.is_file(),
        "shell sandbox requires /usr/bin/bwrap to be a regular file"
    );
    ensure!(
        rustix::fs::access(BWRAP, rustix::fs::Access::EXEC_OK).is_ok(),
        "shell sandbox requires an executable /usr/bin/bwrap"
    );
    Ok(())
}

fn blocked(name: &OsStr) -> bool {
    matches!(
        name.to_str(),
        Some(
            "BASH_ENV"
                | "ENV"
                | "ZDOTDIR"
                | "SHELLOPTS"
                | "BASHOPTS"
                | "CDPATH"
                | "PROMPT_COMMAND"
                | "LD_PRELOAD"
                | "LD_LIBRARY_PATH"
                | "LD_AUDIT"
                | "LD_DEBUG"
                | "OLDPWD"
                | "SHLVL"
                | "USER"
                | "LOGNAME"
                | "HOSTNAME"
                | "_"
        )
    )
}

fn validate_shell(login: &Login) -> Result<()> {
    let path = &login.path;
    ensure!(
        path.is_absolute(),
        "shell sandbox requires an absolute shell path"
    );
    ensure!(
        !path
            .components()
            .any(|component| matches!(component, Component::CurDir | Component::ParentDir)),
        "shell sandbox refuses unsafe shell path {}",
        path.display()
    );
    let canonical = path
        .canonicalize()
        .with_context(|| format!("cannot resolve shell path {}", path.display()))?;
    ensure!(
        canonical.starts_with("/usr")
            || canonical.starts_with("/bin")
            || canonical.starts_with("/sbin"),
        "shell sandbox only permits shells from read-only system paths"
    );
    let metadata = canonical
        .metadata()
        .with_context(|| format!("cannot inspect shell path {}", path.display()))?;
    ensure!(
        metadata.is_file(),
        "shell sandbox requires an executable shell"
    );
    ensure!(
        rustix::fs::access(&canonical, rustix::fs::Access::EXEC_OK).is_ok(),
        "shell sandbox requires an executable shell"
    );
    Ok(())
}

impl Sandbox {
    pub(super) fn prepare(root: &Path, client_home: Option<&Path>, profile: &Path) -> Result<Self> {
        available()?;
        ensure!(
            root.is_absolute() && root.to_str().is_some(),
            "shell sandbox requires an absolute UTF-8 workspace path"
        );
        ensure!(
            !root
                .components()
                .any(|component| matches!(component, Component::CurDir | Component::ParentDir)),
            "shell sandbox refuses unsafe workspace path"
        );
        let canonical = root.canonicalize().context("workspace unavailable")?;
        ensure!(
            root != Path::new("/") && canonical.as_os_str() == root.as_os_str(),
            "shell sandbox requires a canonical workspace path"
        );
        for blocked in UNSAFE_ROOTS.iter().copied() {
            ensure!(
                !root.starts_with(blocked),
                "shell sandbox refuses workspace inside {blocked}"
            );
        }
        ensure!(
            root != Path::new("/tmp") && root != Path::new("/home"),
            "shell sandbox refuses to expose a shared top-level directory as the workspace"
        );
        if let Some(home) = client_home.filter(|home| home.is_absolute()) {
            ensure!(
                root != home && !home.starts_with(root),
                "shell sandbox refuses to expose the client HOME directory"
            );
        }
        if profile.is_absolute() {
            let profile = profile
                .canonicalize()
                .unwrap_or_else(|_| profile.to_owned());
            ensure!(
                root != profile.as_path()
                    && !profile.starts_with(root)
                    && !root.starts_with(profile.as_path()),
                "shell sandbox refuses a workspace overlapping the xh profile directory"
            );
        }
        let mut protected = Vec::new();
        for name in PROTECTED.iter().copied() {
            let path = root.join(name);
            match fs::symlink_metadata(&path) {
                Ok(metadata) => {
                    ensure!(
                        !metadata.file_type().is_symlink(),
                        "shell sandbox refuses symlinked workspace {name}"
                    );
                    ensure!(
                        metadata.is_dir() || metadata.is_file(),
                        "shell sandbox refuses special workspace {name}"
                    );
                    protected.push(path);
                }
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(error).with_context(|| format!("cannot inspect workspace {name}"));
                }
            }
        }
        Ok(Self {
            root: root.to_owned(),
            protected,
        })
    }

    /// The login snapshot is captured by a shell already running in the
    /// sandbox with a fixed environment. Client variables are never passed in.
    pub(super) fn environment(&self, snapshot: Option<&Environment>) -> Environment {
        let mut vars = BTreeMap::new();
        if let Some(snapshot) = snapshot {
            for (name, value) in &snapshot.0 {
                if !blocked(name) {
                    vars.insert(name.clone(), value.clone());
                }
            }
        }
        vars.insert(OsString::from("HOME"), OsString::from(SANDBOX_HOME));
        vars.insert(OsString::from("PATH"), OsString::from(SAFE_PATH));
        vars.insert(OsString::from("PWD"), self.root.as_os_str().to_owned());
        vars.insert(OsString::from("LANG"), OsString::from("C.UTF-8"));
        vars.insert(OsString::from("TERM"), OsString::from("dumb"));
        Environment(vars)
    }

    pub(super) fn command(&self, login: &Login, env: &Environment) -> Result<Command> {
        validate_shell(login)?;
        let mut cmd = Command::new(BWRAP);
        cmd.current_dir(&self.root);
        cmd.env_clear();
        cmd.args([
            "--die-with-parent",
            "--new-session",
            "--unshare-pid",
            "--unshare-net",
            "--unshare-ipc",
            "--unshare-uts",
        ]);
        cmd.args(["--hostname", "xh-sandbox"]);
        cmd.args(["--proc", "/proc", "--dev", "/dev"]);
        cmd.arg("--tmpfs").arg("/tmp");
        cmd.args(["--perms", "0700", "--dir", SANDBOX_HOME]);
        self.system_mounts(&mut cmd)?;
        cmd.arg("--bind").arg(&self.root).arg(&self.root);
        for path in &self.protected {
            cmd.arg("--ro-bind").arg(path).arg(path);
        }
        cmd.arg("--chdir").arg(&self.root);
        cmd.arg("--clearenv");
        for (name, value) in &env.0 {
            cmd.arg("--setenv").arg(name).arg(value);
        }
        cmd.arg("--").arg(&login.path);
        Ok(cmd)
    }

    fn system_mounts(&self, cmd: &mut Command) -> Result<()> {
        let usr = Path::new("/usr");
        ensure!(
            fs::symlink_metadata(usr).is_ok_and(|metadata| metadata.is_dir()),
            "shell sandbox requires /usr as a directory"
        );
        cmd.arg("--ro-bind").arg(usr).arg(usr);
        for path in SYSTEM_DIRS.iter().copied() {
            let path = Path::new(path);
            let metadata = match fs::symlink_metadata(path) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("cannot inspect {}", path.display()));
                }
            };
            if metadata.file_type().is_symlink() {
                let target = fs::read_link(path)?;
                let resolved = fs::canonicalize(path)
                    .with_context(|| format!("invalid system symlink {}", path.display()))?;
                ensure!(
                    resolved.starts_with(usr),
                    "shell sandbox refuses system symlink {} outside /usr",
                    path.display()
                );
                cmd.arg("--symlink").arg(&target).arg(path);
            } else if metadata.is_dir() {
                cmd.arg("--ro-bind").arg(path).arg(path);
            } else {
                bail!(
                    "shell sandbox refuses special system path {}",
                    path.display()
                );
            }
        }
        let etc = Path::new("/etc");
        cmd.arg("--dir").arg(etc);
        for path in ETC_FILES.iter().copied() {
            let path = Path::new(path);
            let metadata = match fs::metadata(path) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("cannot inspect {}", path.display()));
                }
            };
            if !metadata.is_file() {
                continue;
            }
            let source = fs::canonicalize(path)
                .with_context(|| format!("invalid system file {}", path.display()))?;
            ensure!(
                source.starts_with(usr)
                    || source.starts_with(etc)
                    || source.starts_with("/bin")
                    || source.starts_with("/sbin"),
                "shell sandbox refuses system file {} outside read-only paths",
                path.display()
            );
            cmd.arg("--ro-bind").arg(source).arg(path);
        }
        Ok(())
    }
}
