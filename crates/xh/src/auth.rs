//! Built-in OAuth & API-key authentication engine for `xh`.
pub(crate) mod callback;
pub(crate) mod catalog;
pub(crate) mod dpop;
pub(crate) mod flow;
pub(crate) mod models;
pub(crate) mod pkce;
pub(crate) mod store;
pub(crate) mod usage;

pub(crate) use catalog::PROVIDERS;
pub(crate) use flow::AuthManager;
pub(crate) use models::{
    BuiltinModelSpec, BuiltinProtocol, BuiltinProviderRuntime, build_request_headers_for_protocol,
    builtin_runtime_for,
};
pub(crate) use store::{AuthStore, StoredCredential};
