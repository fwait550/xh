//! Strict subagent model resolution with no silent fallbacks.
//! Precedence: explicit call arguments > role profile header > project `.xh/settings.json`
//! > global `settings.json` > inherit the main agent's active provider, model and effort.
use super::{Remote, registry::Definition};
use crate::protocol::{ApprovalPolicy, Choice, ReportPolicy};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Subagent {
    pub provider: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub report: ReportPolicy,
    pub approval: ApprovalPolicy,
    pub quiet_seconds: u64,
}

impl Default for Subagent {
    fn default() -> Self {
        Self {
            provider: None,
            model: None,
            effort: None,
            report: ReportPolicy::Final,
            approval: ApprovalPolicy::Auto,
            quiet_seconds: 120,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct ProjectSubagent {
    pub provider: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub report: Option<ReportPolicy>,
    pub approval: Option<ApprovalPolicy>,
    pub quiet_seconds: Option<u64>,
}

fn resolve_explicit_choice<'a>(
    source: &str,
    provider: Option<&str>,
    model: Option<&str>,
    effort: Option<&str>,
    get_def: impl Fn(&str) -> Result<&'a Definition>,
) -> Result<Option<Choice>> {
    if provider.is_none() && model.is_none() && effort.is_none() {
        return Ok(None);
    }
    let provider = provider.with_context(|| {
        format!(
            "incomplete {source}: specify provider, model and effort together (missing provider)"
        )
    })?;
    let model = model.with_context(|| {
        format!("incomplete {source}: specify provider, model and effort together (missing model)")
    })?;
    let def = get_def(provider)?;
    let meta = def
        .metadata(model)
        .with_context(|| format!("Model '{model}' unavailable on provider '{provider}'"))?;
    let levels = meta.levels();
    let effort = if levels.is_empty() {
        if let Some(level) = effort {
            bail!(
                "Unsupported thinking level '{level}' for model '{model}' on provider '{provider}' (model does not support thinking levels)"
            );
        }
        None
    } else {
        let level = effort.with_context(|| {
            format!(
                "incomplete {source}: effort is required for model '{model}' on provider '{provider}' (available: {})",
                levels.join(", ")
            )
        })?;
        ensure!(
            meta.effort_fields(level).is_some(),
            "Unsupported thinking level '{level}' for model '{model}' on provider '{provider}' (available: {})",
            levels.join(", ")
        );
        Some(level.to_owned())
    };
    Ok(Some(Choice {
        provider: Some(provider.to_owned()),
        model: model.to_owned(),
        effort,
    }))
}

impl Subagent {
    pub(super) fn validate_for_registry(
        &self,
        providers: &BTreeMap<String, Definition>,
    ) -> Result<Option<Choice>> {
        resolve_explicit_choice(
            "settings.json subagent settings",
            self.provider.as_deref(),
            self.model.as_deref(),
            self.effort.as_deref(),
            |name| {
                providers
                    .get(name)
                    .with_context(|| format!("unknown subagent.provider '{name}'"))
            },
        )
    }
}

impl Remote {
    pub(super) fn worker_for_role(
        &self,
        provider: Option<&str>,
        model: Option<&str>,
        effort: Option<&str>,
        role: &crate::tools::Access,
        project: Option<&ProjectSubagent>,
    ) -> Result<Choice> {
        let get_def = |name: &str| -> Result<&Definition> {
            let conn = self
                .connections
                .get(name)
                .with_context(|| format!("Unknown provider '{name}'"))?;
            ensure!(
                conn.headers.is_some() || conn.definition.auth_provider.is_some(),
                "Provider '{name}' credentials unavailable; sign in with /login or set the configured key and restart xh"
            );
            Ok(&conn.definition)
        };

        if let Some(choice) =
            resolve_explicit_choice("subagent parameters", provider, model, effort, get_def)?
        {
            return Ok(choice);
        }

        if let Some(choice) = resolve_explicit_choice(
            "agent profile model settings",
            role.provider.as_deref(),
            role.model.as_deref(),
            role.effort.as_deref(),
            get_def,
        )? {
            return Ok(choice);
        }

        if let Some(project) = project
            && let Some(choice) = resolve_explicit_choice(
                "project .xh/settings.json subagent settings",
                project.provider.as_deref(),
                project.model.as_deref(),
                project.effort.as_deref(),
                get_def,
            )?
        {
            return Ok(choice);
        }

        if let Some(choice) = resolve_explicit_choice(
            "global settings.json subagent settings",
            self.subagent.provider.as_deref(),
            self.subagent.model.as_deref(),
            self.subagent.effort.as_deref(),
            get_def,
        )? {
            return Ok(choice);
        }

        // Neither tool arguments, role profile, project settings nor global settings
        // configured a subagent model: inherit the main agent's active provider, model and effort.
        let def = get_def(&self.route.provider)?;
        let meta = def.metadata(&self.route.model).with_context(|| {
            format!(
                "Model '{}' unavailable on provider '{}'",
                self.route.model, self.route.provider
            )
        })?;
        if let Some(level) = self.effort.as_deref() {
            ensure!(
                meta.effort_fields(level).is_some(),
                "Unsupported thinking level '{level}' for model '{}' on provider '{}'",
                self.route.model,
                self.route.provider
            );
        }
        Ok(Choice {
            provider: Some(self.route.provider.clone()),
            model: self.route.model.clone(),
            effort: self.effort.clone(),
        })
    }

    pub(super) fn worker_remote(
        &self,
        choice: &Choice,
        binding: Option<&crate::protocol::Route>,
    ) -> Result<Self> {
        let provider = choice
            .provider
            .as_deref()
            .or_else(|| binding.map(|saved| saved.provider.as_str()))
            .unwrap_or(&self.route.provider);
        let remote = self.select(provider, choice)?;
        ensure!(
            binding.is_none_or(|saved| saved == &remote.route),
            "worker provider changed. Restore its connection or create a new worker"
        );
        Ok(remote)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn defaults_do_not_assume_any_provider_or_model() {
        let defaults: Subagent = serde_json::from_str("{}").unwrap();
        assert_eq!(defaults.report, ReportPolicy::Final);
        assert_eq!(defaults.approval, ApprovalPolicy::Auto);
        assert_eq!(defaults.quiet_seconds, 120);
        assert!(
            defaults.provider.is_none() && defaults.model.is_none() && defaults.effort.is_none()
        );
    }
}
