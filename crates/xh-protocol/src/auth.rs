//! Shared OAuth and API key authentication wire types.
use crate::protocol::validate_id;
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::fmt;

pub const MAX_AUTH_DOMAIN_BYTES: usize = 256;
pub const MAX_AUTH_INPUT_BYTES: usize = 8192;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AuthOp {
    Status,
    Start {
        provider: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        method: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        domain: Option<String>,
    },
    Poll {
        flow_id: String,
    },
    Input {
        flow_id: String,
        input: String,
    },
    Cancel {
        flow_id: String,
    },
    Logout {
        provider: String,
    },
}

impl fmt::Debug for AuthOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Status => f.write_str("Status"),
            Self::Start {
                provider,
                method,
                domain,
            } => f
                .debug_struct("Start")
                .field("provider", provider)
                .field("method", method)
                .field("domain", domain)
                .finish(),
            Self::Poll { flow_id } => f.debug_struct("Poll").field("flow_id", flow_id).finish(),
            Self::Input { flow_id, .. } => f
                .debug_struct("Input")
                .field("flow_id", flow_id)
                .field("input", &"<redacted>")
                .finish(),
            Self::Cancel { flow_id } => f.debug_struct("Cancel").field("flow_id", flow_id).finish(),
            Self::Logout { provider } => f
                .debug_struct("Logout")
                .field("provider", provider)
                .finish(),
        }
    }
}

fn validate_provider_id(provider: &str) -> Result<()> {
    ensure!(
        (1..=64).contains(&provider.len())
            && provider
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
        "provider must contain 1 to 64 ASCII letters, digits, '-' or '_'"
    );
    Ok(())
}

impl AuthOp {
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Status => Ok(()),
            Self::Start {
                provider,
                method,
                domain,
            } => {
                validate_provider_id(provider)?;
                if let Some(method) = method {
                    validate_id(method)?;
                }
                if let Some(domain) = domain {
                    ensure!(
                        domain.len() <= MAX_AUTH_DOMAIN_BYTES
                            && !domain.chars().any(|c| c.is_control() || c.is_whitespace()),
                        "domain must be at most {MAX_AUTH_DOMAIN_BYTES} bytes without whitespace or control characters"
                    );
                }
                Ok(())
            }
            Self::Poll { flow_id } | Self::Cancel { flow_id } => validate_id(flow_id),
            Self::Input { flow_id, input } => {
                validate_id(flow_id)?;
                ensure!(
                    input.len() <= MAX_AUTH_INPUT_BYTES && !input.contains('\0'),
                    "auth input must be at most {MAX_AUTH_INPUT_BYTES} bytes without NUL"
                );
                Ok(())
            }
            Self::Logout { provider } => validate_provider_id(provider),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthMethodInfo {
    pub id: String,
    pub label: String,
    pub description: String,
    /// "browser_oauth" | "copy_code_oauth" | "device_code" | "api_key"
    pub kind: String,
    pub available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthProviderInfo {
    pub id: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    pub name: String,
    pub description: String,
    /// "pi" or "fx"
    pub auth_source: String,
    pub signed_in: bool,
    /// "oauth" | "api_key"
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_kind: Option<String>,
    /// Safe account display hint (email, account_id prefix, domain — NEVER a token!)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    pub configured_in_models_json: bool,
    pub methods: Vec<AuthMethodInfo>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthFlowPhase {
    ChooseMethod,
    PromptText,
    PromptSecret,
    Browser,
    DeviceCode,
    Exchanging,
    Completed,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthFlowView {
    pub flow_id: String,
    pub provider: String,
    pub provider_name: String,
    pub method: String,
    pub phase: AuthFlowPhase,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub methods: Vec<AuthMethodInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_placeholder: Option<String>,
    #[serde(default)]
    pub secret_input: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_provider: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub available_providers: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AuthReply {
    Status {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        active_provider: Option<String>,
        available_providers: Vec<String>,
        providers: Vec<AuthProviderInfo>,
    },
    Flow {
        flow: Box<AuthFlowView>,
    },
    LoggedOut {
        provider: String,
        removed: bool,
        revoked: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        active_provider: Option<String>,
        available_providers: Vec<String>,
    },
    Cancelled {
        flow_id: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auth_op_debug_redacts_input_secret() {
        let secret = "sk-ant-super-secret-value-12345";
        let op = AuthOp::Input {
            flow_id: "flow-1".into(),
            input: secret.into(),
        };
        let debug = format!("{op:?}");
        assert!(!debug.contains(secret));
        assert!(debug.contains("<redacted>"));
        assert!(debug.contains("flow-1"));
    }

    #[test]
    fn auth_op_round_trips_and_validates() {
        let start = AuthOp::Start {
            provider: "github-copilot".into(),
            method: Some("enterprise".into()),
            domain: Some("company.ghe.com".into()),
        };
        start.validate().unwrap();
        let json = serde_json::to_value(&start).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "kind": "start",
                "provider": "github-copilot",
                "method": "enterprise",
                "domain": "company.ghe.com"
            })
        );
        assert_eq!(serde_json::from_value::<AuthOp>(json).unwrap(), start);

        let minimal_start: AuthOp =
            serde_json::from_str(r#"{"kind":"start","provider":"anthropic"}"#).unwrap();
        minimal_start.validate().unwrap();
        let encoded = serde_json::to_value(&minimal_start).unwrap();
        assert!(encoded.get("method").is_none());
        assert!(encoded.get("domain").is_none());

        assert!(
            serde_json::from_str::<AuthOp>(
                r#"{"kind":"start","provider":"anthropic","extra":true}"#
            )
            .is_err()
        );

        assert!(
            AuthOp::Start {
                provider: "".into(),
                method: None,
                domain: None,
            }
            .validate()
            .is_err()
        );
        assert!(
            AuthOp::Start {
                provider: "a".repeat(65),
                method: None,
                domain: None,
            }
            .validate()
            .is_err()
        );
        assert!(
            AuthOp::Start {
                provider: "../bad".into(),
                method: None,
                domain: None,
            }
            .validate()
            .is_err()
        );
        assert!(
            AuthOp::Start {
                provider: "anthropic".into(),
                method: Some("bad method".into()),
                domain: None,
            }
            .validate()
            .is_err()
        );
        assert!(
            AuthOp::Start {
                provider: "github-copilot".into(),
                method: None,
                domain: Some("bad host".into()),
            }
            .validate()
            .is_err()
        );
        assert!(
            AuthOp::Start {
                provider: "github-copilot".into(),
                method: None,
                domain: Some("a".repeat(MAX_AUTH_DOMAIN_BYTES + 1)),
            }
            .validate()
            .is_err()
        );
        assert!(
            AuthOp::Input {
                flow_id: "flow-1".into(),
                input: "abc\0def".into(),
            }
            .validate()
            .is_err()
        );
        assert!(
            AuthOp::Input {
                flow_id: "flow-1".into(),
                input: "x".repeat(MAX_AUTH_INPUT_BYTES + 1),
            }
            .validate()
            .is_err()
        );
        AuthOp::Input {
            flow_id: "flow-1".into(),
            input: "x".repeat(MAX_AUTH_INPUT_BYTES),
        }
        .validate()
        .unwrap();
        assert!(
            AuthOp::Logout {
                provider: "bad/provider".into(),
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn auth_reply_variants_round_trip() {
        let status = AuthReply::Status {
            active_provider: Some("anthropic".into()),
            available_providers: vec!["anthropic".into(), "openai-codex".into()],
            providers: vec![AuthProviderInfo {
                id: "anthropic".into(),
                aliases: vec!["claude".into()],
                name: "Anthropic (Claude Pro/Max)".into(),
                description: "Claude Pro/Max OAuth or API key".into(),
                auth_source: "pi".into(),
                signed_in: true,
                credential_kind: Some("oauth".into()),
                account: None,
                configured_in_models_json: false,
                methods: vec![AuthMethodInfo {
                    id: "browser".into(),
                    label: "Claude Pro/Max (Browser)".into(),
                    description: "Sign in with browser".into(),
                    kind: "browser_oauth".into(),
                    available: true,
                    unavailable_reason: None,
                }],
            }],
        };
        let encoded = serde_json::to_value(&status).unwrap();
        assert_eq!(encoded["kind"], "status");
        assert_eq!(
            serde_json::from_value::<AuthReply>(encoded).unwrap(),
            status
        );

        let flow = AuthReply::Flow {
            flow: Box::new(AuthFlowView {
                flow_id: "f1".into(),
                provider: "openai-codex".into(),
                provider_name: "OpenAI Codex (ChatGPT Plus/Pro)".into(),
                method: "device".into(),
                phase: AuthFlowPhase::DeviceCode,
                methods: vec![],
                auth_url: Some("https://auth.openai.com/codex/device".into()),
                user_code: Some("ABCD-EFGH".into()),
                instructions: Some("Enter the code in your browser".into()),
                prompt_label: None,
                prompt_placeholder: None,
                secret_input: false,
                error: None,
                account: None,
                active_provider: None,
                available_providers: vec![],
            }),
        };
        let encoded = serde_json::to_value(&flow).unwrap();
        assert_eq!(encoded["kind"], "flow");
        assert_eq!(encoded["flow"]["phase"], "device_code");
        assert_eq!(serde_json::from_value::<AuthReply>(encoded).unwrap(), flow);
    }
}
