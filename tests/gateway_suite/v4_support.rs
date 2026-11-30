//! Shared fixtures for v4 end-to-end integration test suites.

use axum::{
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode, header::AUTHORIZATION},
};
use octoroute::gateway::{
    env::Environment,
    fabric::{FabricConfig, ProviderRuntimeConfig},
};
use reqwest::Url;
use secrecy::SecretString;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use tower::ServiceExt;

#[derive(Clone)]
pub struct EnvMap(BTreeMap<String, String>);

impl EnvMap {
    pub fn standard() -> Self {
        Self(BTreeMap::from([
            ("WORKER_KEY".to_string(), "worker-secret".to_string()),
            ("ORCH_KEY".to_string(), "orch-secret".to_string()),
            ("ADMIN_KEY".to_string(), "admin-secret".to_string()),
            ("KIMI_API_KEY".to_string(), "kimi-upstream-key".to_string()),
            ("ZAI_API_KEY".to_string(), "zai-upstream-key".to_string()),
            (
                "OPENAI_API_KEY".to_string(),
                "openai-upstream-key".to_string(),
            ),
        ]))
    }
}

impl Environment for EnvMap {
    fn get(&self, name: &str) -> Option<SecretString> {
        self.0.get(name).cloned().map(SecretString::from)
    }
}

pub fn v4_config(
    kimi_uri: &str,
    zai_uri: &str,
    local_uri: &str,
    responses_uri: &str,
) -> FabricConfig {
    let toml = format!(
        r#"
config_version = 4

[server]
host = "127.0.0.1"
port = 8081
state_db = ":memory:"
default_lease_ttl_s = 1800

[[server.clients]]
name = "oxygen-worker"
api_key_env = "WORKER_KEY"
role = "inference"
allowed_routes = ["oxygen-worker", "strata-local", "anthropic-direct", "responses-direct"]

[[server.clients]]
name = "factory-orch"
api_key_env = "ORCH_KEY"
role = "orchestrator"

[[server.clients]]
name = "operator"
api_key_env = "ADMIN_KEY"
role = "admin"

[fabric]

[[fabric.resource_groups]]
name = "studio"
max_in_flight = 1
max_active_sessions = 2
prefer_loaded_model = true

[[fabric.local_pools]]
name = "strata-pool"
probe_mode = "strata"
health_path = "health"
status_path = "v1/status"
context_admission = "estimate"
model = "qwen3-coder"
model_revision = "rev-1"
context_window = 65536
context_safety_tokens = 1024
default_max_output_tokens = 4096
capabilities = ["chat", "stream", "tools", "reasoning"]

[[fabric.local_pools.members]]
name = "studio-0"
base_url = "{local_uri}"
resource_group = "studio"
max_in_flight = 1
max_active_sessions = 2

[[fabric.providers]]
name = "kimi"
kind = "http"
endpoint = "https://api.kimi.com/coding/v1"
protocol = "anthropic"
model = "k3"
api_key_env = "KIMI_API_KEY"
max_in_flight = 2
max_active_sessions = 2
max_tokens = 16384
on_stale = "fail_open"

[[fabric.providers.windows]]
name = "weekly"
admit_cap_pct = 65.0
hard_cap_pct = 75.0
squeeze = [
  {{ before_reset_hours = 6.0, admit_cap_pct = 92.0, hard_cap_pct = 98.0 }},
]

[[fabric.providers]]
name = "zai"
kind = "http"
endpoint = "https://api.z.ai/api/coding/paas/v4"
protocol = "open_ai"
model = "glm-5.3"
api_key_env = "ZAI_API_KEY"
max_in_flight = 2
max_active_sessions = 2

[[fabric.providers.windows]]
name = "weekly"
admit_cap_pct = 80.0
hard_cap_pct = 90.0

[[fabric.providers]]
name = "openai-resp"
kind = "http"
endpoint = "https://api.openai.com/v1"
protocol = "open_ai_responses"
model = "gpt-5.6-sol"
api_key_env = "OPENAI_API_KEY"
max_in_flight = 2
max_active_sessions = 2

[[fabric.providers]]
name = "codex-native"
kind = "external_managed"
model = "gpt-5.6-sol"
max_active_sessions = 2

[routing]
default_model = "oxygen-worker"

[[routing.routes]]
model = "oxygen-worker"
privacy = "cloud_only"
pin_policy = "strict"
priority = "normal"

[[routing.routes.tiers]]
strategy = "most_headroom"
targets = ["provider:kimi", "provider:zai"]

[[routing.routes]]
model = "hybrid-factory"
privacy = "cloud_only"
pin_policy = "strict"

[[routing.routes.tiers]]
strategy = "ordered"
targets = ["provider:codex-native", "provider:kimi", "provider:zai"]

[[routing.routes]]
model = "strata-local"
privacy = "local_only"
pin_policy = "strict"

[[routing.routes.tiers]]
strategy = "ordered"
targets = ["pool:strata-pool"]

[[routing.routes]]
model = "anthropic-direct"
privacy = "cloud_only"
pin_policy = "strict"

[[routing.routes.tiers]]
strategy = "ordered"
targets = ["provider:kimi"]

[[routing.routes]]
model = "responses-direct"
privacy = "cloud_only"
pin_policy = "strict"

[[routing.routes.tiers]]
strategy = "ordered"
targets = ["provider:openai-resp"]
"#
    );
    let mut cfg = FabricConfig::from_toml(&toml).expect("valid v4 config");
    repoint(&mut cfg, "kimi", kimi_uri);
    repoint(&mut cfg, "zai", zai_uri);
    repoint(&mut cfg, "openai-resp", responses_uri);
    cfg
}

fn repoint(cfg: &mut FabricConfig, provider: &str, uri: &str) {
    let url = Url::parse(&format!("{uri}/")).expect("mock url");
    let runtime = &mut cfg.providers.get_mut(provider).expect("provider").runtime;
    if let ProviderRuntimeConfig::Http {
        protocol,
        credential,
        ..
    } = runtime
    {
        *runtime = ProviderRuntimeConfig::Http {
            endpoint: url,
            protocol: *protocol,
            credential: credential.clone(),
        };
    }
}

pub async fn send_json(
    app: &axum::Router,
    method: Method,
    uri: &str,
    bearer: &str,
    extra_headers: &[(&str, &str)],
    body: Option<Value>,
) -> (StatusCode, Value, axum::http::HeaderMap) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(AUTHORIZATION, format!("Bearer {bearer}"));
    for (k, v) in extra_headers {
        builder = builder.header(*k, *v);
    }
    let body = match body {
        Some(v) => {
            builder = builder.header("content-type", "application/json");
            Body::from(serde_json::to_vec(&v).expect("json"))
        }
        None => Body::empty(),
    };
    let response = app
        .clone()
        .oneshot(builder.body(body).expect("request"))
        .await
        .expect("response");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("body");
    let json = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| json!({"raw": String::from_utf8_lossy(&bytes)}));
    (status, json, headers)
}
