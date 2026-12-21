//! Native Windows shell selection and environment transport.
use super::{Args, Profile, Shell, run_command};
use crate::{protocol::Workspace, store::feed::Run};
use anyhow::{Context, Result, bail, ensure};
use base64::prelude::{BASE64_STANDARD, Engine as _};
use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
};
use tokio::process::Command;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    PowerShell,
    Cmd,
}

#[derive(PartialEq, Eq)]
pub(crate) struct Environment(BTreeMap<OsString, OsString>);

impl Environment {
    // Match the native Windows environment block, including unpaired UTF-16 units.
    pub(crate) fn current_bytes() -> Vec<u8> {
        let mut block = Vec::new();
        for (key, value) in std::env::vars_os() {
            block.extend(
                key.encode_wide()
                    .chain([61])
                    .chain(value.encode_wide())
                    .chain([0])
                    .flat_map(u16::to_le_bytes),
            );
        }
        block
    }
    pub(crate) fn decode(bytes: &[u8]) -> Result<Self> {
        let (pairs, tail) = bytes.as_chunks::<2>();
        ensure!(tail.is_empty(), "incomplete Windows environment");
        let units: Vec<_> = pairs.iter().copied().map(u16::from_le_bytes).collect();
        let mut entries = units.split(|&unit| unit == 0);
        ensure!(
            entries.next_back() == Some(&[][..]),
            "incomplete Windows environment"
        );
        let mut vars = BTreeMap::new();
        for entry in entries {
            let split = entry
                .iter()
                .position(|&u| u == 61)
                .context("invalid shell variable")?;
            // The per-drive pseudo-variables (=C:) are not valid Command keys.
            if split == 0 {
                continue;
            }
            vars.insert(
                OsString::from_wide(&entry[..split]),
                OsString::from_wide(&entry[split + 1..]),
            );
        }
        Ok(Self(vars))
    }
    pub(super) fn path(&self, name: &str) -> Option<&Path> {
        self.get(name).map(Path::new)
    }

    fn get(&self, name: &str) -> Option<&OsString> {
        self.0.get(OsStr::new(name)).or_else(|| {
            self.0.iter().find_map(|(key, value)| {
                key.to_str()
                    .is_some_and(|key| key.eq_ignore_ascii_case(name))
                    .then_some(value)
            })
        })
    }
}

struct Login {
    path: PathBuf,
    kind: Kind,
}

fn shell_kind(path: &Path) -> Option<Kind> {
    let name = path.file_name()?.to_str()?.to_ascii_lowercase();
    match name.strip_suffix(".exe").unwrap_or(&name) {
        "pwsh" | "powershell" => Some(Kind::PowerShell),
        "cmd" => Some(Kind::Cmd),
        _ => None,
    }
}

fn exe_name(name: &str) -> String {
    if name.to_ascii_lowercase().ends_with(".exe") {
        name.to_owned()
    } else {
        format!("{name}.exe")
    }
}

fn absolute_var(env: &Environment, name: &str) -> Option<PathBuf> {
    env.path(name)
        .filter(|path| path.is_absolute())
        .map(Path::to_owned)
}

fn system_root(env: &Environment) -> PathBuf {
    absolute_var(env, "SystemRoot")
        .or_else(|| absolute_var(env, "windir"))
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
}

fn find_in_path(env: &Environment, name: &str) -> Option<PathBuf> {
    let path = env.path("PATH")?;
    std::env::split_paths(path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

fn known_location(env: &Environment, kind: Kind, name: &str) -> Option<PathBuf> {
    let path = match kind {
        Kind::PowerShell if name.eq_ignore_ascii_case("pwsh.exe") => {
            let dir =
                absolute_var(env, "ProgramFiles").or_else(|| absolute_var(env, "ProgramW6432"))?;
            dir.join("PowerShell").join("7").join(name)
        }
        Kind::PowerShell => system_root(env)
            .join("System32")
            .join("WindowsPowerShell")
            .join("v1.0")
            .join(name),
        Kind::Cmd => system_root(env).join("System32").join(name),
    };
    path.is_file().then_some(path)
}

impl Login {
    fn resolve(env: &Environment, configured: Option<&Path>) -> Result<Self> {
        let Some(path) = configured else {
            if let Some(path) = find_in_path(env, "pwsh.exe")
                .or_else(|| known_location(env, Kind::PowerShell, "pwsh.exe"))
            {
                return Ok(Self {
                    path,
                    kind: Kind::PowerShell,
                });
            }
            let path = system_root(env)
                .join("System32")
                .join("WindowsPowerShell")
                .join("v1.0")
                .join("powershell.exe");
            let path = if path.is_file() {
                path
            } else {
                find_in_path(env, "powershell.exe")
                    .context("no supported shell found, set shell_path")?
            };
            return Ok(Self {
                path,
                kind: Kind::PowerShell,
            });
        };
        let kind =
            shell_kind(path).context("shell_path must name powershell.exe, pwsh.exe or cmd.exe")?;
        let resolved = if path.is_absolute() {
            path.to_owned()
        } else if path
            .parent()
            .is_none_or(|parent| parent.as_os_str().is_empty())
        {
            let name = path
                .file_name()
                .and_then(OsStr::to_str)
                .context("shell_path must name powershell.exe, pwsh.exe or cmd.exe")?;
            let name = exe_name(name);
            find_in_path(env, &name)
                .or_else(|| known_location(env, kind, &name))
                .with_context(|| format!("shell_path executable not found: {}", path.display()))?
        } else {
            bail!("shell_path must be an absolute path to an executable");
        };
        ensure!(
            resolved.is_file(),
            "shell_path must be an absolute path to an executable"
        );
        Ok(Self {
            path: resolved,
            kind,
        })
    }

    fn command(&self, env: &Environment, root: &Path) -> Command {
        let mut cmd = Command::new(&self.path);
        // Build from the unfiltered client environment, never from the service.
        cmd.current_dir(root)
            .env_clear()
            .envs(&env.0)
            .env("PWD", root);
        cmd
    }
}

fn powershell_script(command: &str) -> String {
    format!(
        "try {{ [Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false); $OutputEncoding = [Console]::OutputEncoding }} catch {{}}\n\
         $global:LASTEXITCODE = 0\n\
         try {{\n\
         {command}\n\
         $ok = $?\n\
         }} catch {{\n\
         Write-Error $_ -ErrorAction Continue\n\
         exit 1\n\
         }}\n\
         if ($LASTEXITCODE) {{ exit $LASTEXITCODE }}\n\
         if (-not $ok) {{ exit 1 }}\n\
         exit 0\n"
    )
}

fn encoded_script(script: &str) -> String {
    let bytes: Vec<u8> = script
        .encode_utf16()
        .flat_map(|unit| unit.to_le_bytes())
        .collect();
    BASE64_STANDARD.encode(bytes)
}

impl Shell {
    pub(super) async fn run(
        &self,
        ws: &Workspace,
        args: &Args,
        view: Option<Arc<Run>>,
    ) -> Result<String> {
        ws.verify()?;
        ensure!(
            !self.sandbox,
            "shell sandbox requires Linux with /usr/bin/bwrap"
        );
        let login = Login::resolve(&self.client, self.configured.as_deref())?;
        let clean = args.profile == Profile::Clean;
        let mut cmd = login.command(self.client.as_ref(), &ws.root);
        match login.kind {
            Kind::PowerShell => {
                cmd.arg("-NoLogo").arg("-NonInteractive");
                if clean {
                    cmd.arg("-NoProfile");
                }
                cmd.arg("-EncodedCommand")
                    .arg(encoded_script(&powershell_script(&args.command)));
            }
            Kind::Cmd => {
                cmd.arg("/Q");
                if clean {
                    cmd.arg("/D");
                }
                cmd.arg("/C").raw_arg(&args.command);
            }
        }
        // PowerShell and cmd load their profiles for each fresh invocation, so
        // reload is accepted without a cached snapshot to invalidate.
        cmd.stdin(Stdio::null());
        run_command(cmd, &[], view).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::ToolMode;
    #[test]
    fn windows_environment_round_trips_wide_units() -> Result<()> {
        let value = OsString::from_wide(&[0xd800, 0x6587, 0xdc00]);
        let block: Vec<u8> = "=C:=C:\\work\0KEY="
            .encode_utf16()
            .chain(value.encode_wide())
            .chain([0])
            .flat_map(u16::to_le_bytes)
            .collect();
        let env = Environment::decode(&block)?;
        assert!(env.get("=C:").is_none());
        assert_eq!(env.get("Key"), Some(&value));
        assert!(Environment::decode(&block[..block.len() - 1]).is_err());
        assert!(Environment::decode(&block[..block.len() - 2]).is_err());
        Ok(())
    }
    #[tokio::test]
    async fn powershell_propagates_exit_codes_and_last_failure() -> Result<()> {
        let root = tempfile::tempdir()?;
        let ws = Workspace::at(root.path().canonicalize()?, ToolMode::Full)?;
        let client = Environment::decode(&Environment::current_bytes())?;
        let shell = Shell::new(
            ws.root.clone(),
            client,
            None,
            false,
            root.path().join("profile"),
        );
        for (command, expected) in [
            ("exit 7", "exit code: 7"),
            ("cmd /c exit 5", "exit code: 5"),
            ("Write-Error boom", "exit code: 1"),
        ] {
            let error = shell
                .execute(
                    &ws,
                    serde_json::json!({"command": command, "profile": "clean"}),
                    None,
                )
                .await
                .unwrap_err()
                .to_string();
            assert!(error.contains(expected), "{command}: {error}");
        }
        Ok(())
    }
}
