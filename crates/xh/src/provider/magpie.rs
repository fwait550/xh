//! Read only the named connection from fx. Its active model, project overrides,
//! permissions and other provider settings do not control an xh session.
use super::Config;
use crate::protocol::Model;
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::Value;
use std::{env, fs, os::unix::fs::MetadataExt, path::PathBuf};

pub(crate) const MODEL: &str = "group/deepseek-flash";
pub(crate) const EFFORT: &str = "persistent";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Reference {
    source: Source,
    fx_home: Option<PathBuf>,
    model: Option<String>,
}

#[derive(Deserialize)]
enum Source {
    #[serde(rename = "fx")]
    Fx,
}

impl Reference {
    pub(super) fn load(self) -> Result<(Config, Vec<Model>)> {
        let Source::Fx = self.source;
        ensure!(
            self.model.as_deref().is_none_or(|name| name == MODEL),
            "fx Magpie requires {MODEL}"
        );
        let dir = self
            .fx_home
            .or_else(|| env::var_os("FX_HOME").map(PathBuf::from))
            .or_else(|| env::home_dir().map(|h| h.join(".fx")))
            .context("set provider.fx_home to the fx profile directory")?;
        ensure!(dir.is_absolute(), "provider.fx_home must be absolute");
        let path = dir.join("settings.json");
        let meta = path
            .symlink_metadata()
            .context("cannot locate fx settings.json, check provider.fx_home")?;
        ensure!(
            meta.is_file()
                && meta.uid() == rustix::process::geteuid().as_raw()
                && meta.mode() & 0o022 == 0
                && meta.len() <= 4 * 1024 * 1024,
            "fx settings.json must be a trusted user-owned file"
        );
        let profile: Value = serde_json::from_slice(&fs::read(path)?)
            .map_err(|_| anyhow::anyhow!("invalid fx settings.json"))?;
        let provider = &profile["providers"]["magpie"];
        ensure!(
            provider["protocol"] == "openai-chat-completions",
            "configure the magpie Chat Completions provider in fx"
        );
        ensure!(
            provider["auth"]["type"] == "none",
            "expected the local Magpie gateway with auth type none"
        );
        let metadata = &provider["model_metadata"][MODEL];
        ensure!(
            metadata["reasoning_efforts"][EFFORT]["reasoning_effort"] == EFFORT,
            "fx Magpie does not advertise {MODEL} with {EFFORT} effort"
        );
        let base = provider["base_url"]
            .as_str()
            .context("missing fx Magpie base URL")?;
        let url =
            reqwest::Url::parse(base).map_err(|_| anyhow::anyhow!("invalid Magpie base URL"))?;
        ensure!(
            matches!(url.host_str(), Some("127.0.0.1" | "[::1]" | "localhost")),
            "expected a local fx Magpie gateway"
        );
        let mut models = Vec::new();
        for (id, meta) in provider["model_metadata"]
            .as_object()
            .context("missing model catalog")?
        {
            if id.is_empty()
                || id.len() > 256
                || id.chars().any(|c| c.is_whitespace() || c.is_control())
            {
                continue;
            }
            let mut efforts = Vec::new();
            for name in [
                "none",
                "minimal",
                "low",
                "medium",
                "high",
                "xhigh",
                "max",
                "ultra",
                "persistent",
            ] {
                if meta["reasoning_efforts"][name]["reasoning_effort"] == name {
                    efforts.push(name.to_owned());
                }
            }
            models.push(Model {
                id: id.clone(),
                efforts,
                context_window: meta["context_window"].as_u64(),
            });
        }
        models.sort_by_key(|m| m.id != MODEL);
        Ok((
            Config {
                base_url: base.into(),
                model: MODEL.into(),
                api_key_env: None,
                reasoning_effort: Some(EFFORT.into()),
                context_window: None,
            },
            models,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn catalog_reads_optional_context_windows() {
        let dir = tempfile::tempdir().unwrap();
        let mut metadata = serde_json::Map::new();
        let mut default = serde_json::json!({"context_window": 131072, "reasoning_efforts": {}});
        default["reasoning_efforts"][EFFORT] = serde_json::json!({"reasoning_effort": EFFORT});
        metadata.insert(MODEL.into(), default);
        let mut second = serde_json::json!({"context_window": 32768, "reasoning_efforts": {}});
        second["reasoning_efforts"]["low"] = serde_json::json!({"reasoning_effort": "low"});
        metadata.insert("group/example-2".into(), second);
        metadata.insert(
            "group/example-3".into(),
            serde_json::json!({"reasoning_efforts": {}}),
        );
        metadata.insert(
            "group/example-4".into(),
            serde_json::json!({"context_window": "unknown", "reasoning_efforts": {}}),
        );
        let profile = serde_json::json!({
            "providers": {
                "magpie": {
                    "base_url": "http://127.0.0.1:8080/v1",
                    "protocol": "openai-chat-completions",
                    "auth": {"type": "none"},
                    "model_metadata": Value::Object(metadata),
                }
            }
        });
        let path = dir.path().join("settings.json");
        fs::write(&path, profile.to_string()).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let reference = Reference {
            source: Source::Fx,
            fx_home: Some(dir.path().to_owned()),
            model: None,
        };
        let (_, models) = reference.load().unwrap();
        let context_window = |id: &str| {
            models
                .iter()
                .find(|model| model.id == id)
                .unwrap()
                .context_window
        };
        assert_eq!(context_window(MODEL), Some(131072));
        assert_eq!(context_window("group/example-2"), Some(32768));
        assert_eq!(context_window("group/example-3"), None);
        assert_eq!(context_window("group/example-4"), None);
    }
}
