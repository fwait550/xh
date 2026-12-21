//! A user may explicitly choose a separate connection for workers. Model calls
//! and project roles can only select models from that connection's catalog.
use super::Remote;
use crate::protocol::{ApprovalPolicy, Choice, ReportPolicy};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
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

impl Subagent {
    pub(super) fn model_for<'a>(
        &'a self,
        route: &'a crate::protocol::Route,
        target: &'a super::registry::Definition,
    ) -> Result<&'a str> {
        if let Some(model) = &self.model {
            return Ok(model);
        }
        if self
            .provider
            .as_deref()
            .is_none_or(|name| name == route.provider)
        {
            return Ok(&route.model);
        }
        target.model_id(None)
    }
}

impl Remote {
    fn worker_provider(&self) -> &str {
        self.subagent
            .provider
            .as_deref()
            .unwrap_or(&self.route.provider)
    }

    pub(super) fn worker_for_role(
        &self,
        model: Option<&str>,
        effort: Option<&str>,
        role: &crate::tools::Access,
    ) -> Result<Choice> {
        let name = self.worker_provider();
        let def = &self
            .connections
            .get(name)
            .context("unknown subagent provider")?
            .definition;
        let target = match model.or(role.model.as_deref()) {
            Some(model) => model,
            None => self.subagent.model_for(&self.route, def)?,
        };
        let meta = def.metadata(target)?;
        let supported = |level: &&str| meta.effort_fields(level).is_some();
        let role_level = role.effort.as_deref().filter(|level| {
            model.is_none() || role.model.as_deref() == Some(target) || supported(level)
        });
        let inherited = self
            .subagent
            .effort
            .as_deref()
            .filter(supported)
            .or_else(|| {
                (name == self.route.provider && target == self.route.model)
                    .then_some(self.effort.as_deref())
                    .flatten()
            });
        def.choose(target, effort.or(role_level).or(inherited))
    }

    pub(super) fn worker_remote(
        &self,
        choice: &Choice,
        binding: Option<&crate::protocol::Route>,
    ) -> Result<Self> {
        let remote = self.select(self.worker_provider(), choice)?;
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
