//! Thin HTTP operator client backing Octoroute's CLI control subcommands.

use crate::cli::{Command, CooldownCommand, LeaseCommand, OverrideCommand, QuotaCommand};
use crate::gateway::{
    env::{DotenvEnvironment, Environment, ProcessEnvironment},
    fabric::FabricConfig,
};
use reqwest::{Client, Method, Url, redirect::Policy};
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Value, json};
use std::{net::IpAddr, path::Path, time::Duration};

const CLIENT_TIMEOUT: Duration = Duration::from_secs(30);

/// Execute a non-server CLI control subcommand against a running Octoroute daemon.
pub async fn run_control_command(
    config_path: &Path,
    url_override: Option<&str>,
    api_key_env_override: Option<&str>,
    json_output: bool,
    command: Command,
) -> Result<(), Box<dyn std::error::Error>> {
    let base_url = resolve_base_url(config_path, url_override)?;
    let api_key = resolve_client_secret(config_path, api_key_env_override)?;
    let client = Client::builder()
        .no_proxy()
        .redirect(Policy::none())
        .timeout(CLIENT_TIMEOUT)
        .build()?;

    let (method, segments, query, body) = match command {
        Command::Budget => (
            Method::GET,
            vec!["v1".to_string(), "budget".to_string()],
            Vec::new(),
            None,
        ),
        Command::Reload => (
            Method::POST,
            vec!["v1".to_string(), "admin".to_string(), "reload".to_string()],
            Vec::new(),
            None,
        ),
        Command::Lease { action } => match action {
            LeaseCommand::Acquire {
                route,
                privacy,
                protocol,
                mode,
                exclude_targets,
                job,
                ttl,
                lease_id,
            } => {
                let mut payload = json!({
                    "route": route,
                    "exclude_targets": exclude_targets,
                });
                if let Some(p) = privacy {
                    payload["privacy"] = json!(p.replace('-', "_"));
                }
                if let Some(proto) = protocol {
                    payload["protocol"] = json!(proto.replace('-', "_"));
                }
                if let Some(m) = mode {
                    payload["mode"] = json!(m.replace('-', "_"));
                }
                if let Some(j) = job {
                    payload["job_id"] = json!(j);
                }
                if let Some(t) = ttl {
                    payload["ttl_s"] = json!(t);
                }
                if let Some(id) = lease_id {
                    payload["lease_id"] = json!(id);
                }
                (
                    Method::POST,
                    vec!["v1".to_string(), "leases".to_string()],
                    Vec::new(),
                    Some(payload),
                )
            }
            LeaseCommand::Heartbeat { lease_id, ttl } => {
                validate_segment("lease_id", &lease_id)?;
                let payload = ttl.map(|t| json!({ "ttl_s": t }));
                (
                    Method::POST,
                    vec![
                        "v1".to_string(),
                        "leases".to_string(),
                        lease_id,
                        "heartbeat".to_string(),
                    ],
                    Vec::new(),
                    payload,
                )
            }
            LeaseCommand::Release {
                lease_id,
                outcome,
                input_tokens,
                output_tokens,
                cache_read_tokens,
                cache_write_tokens,
            } => {
                validate_segment("lease_id", &lease_id)?;
                let mut payload = json!({});
                if let Some(o) = outcome {
                    payload["outcome"] = json!(o);
                }
                if input_tokens > 0
                    || output_tokens > 0
                    || cache_read_tokens > 0
                    || cache_write_tokens > 0
                {
                    payload["usage"] = json!({
                        "input_tokens": input_tokens,
                        "output_tokens": output_tokens,
                        "cache_read_tokens": cache_read_tokens,
                        "cache_write_tokens": cache_write_tokens,
                    });
                }
                (
                    Method::DELETE,
                    vec!["v1".to_string(), "leases".to_string(), lease_id],
                    Vec::new(),
                    Some(payload),
                )
            }
            LeaseCommand::List => (
                Method::GET,
                vec!["v1".to_string(), "leases".to_string()],
                Vec::new(),
                None,
            ),
            LeaseCommand::Get { lease_id } => {
                validate_segment("lease_id", &lease_id)?;
                (
                    Method::GET,
                    vec!["v1".to_string(), "leases".to_string(), lease_id],
                    Vec::new(),
                    None,
                )
            }
        },
        Command::Quota { action } => match action {
            QuotaCommand::Push {
                provider,
                window,
                used_pct,
                resets_at,
                source,
            } => {
                validate_segment("provider", &provider)?;
                let mut win = json!({
                    "name": window,
                    "used_pct": used_pct,
                });
                if let Some(r) = resets_at {
                    win["resets_at"] = json!(r);
                }
                let mut payload = json!({ "windows": [win] });
                if let Some(s) = source {
                    payload["source"] = json!(s);
                }
                (
                    Method::PUT,
                    vec![
                        "v1".to_string(),
                        "providers".to_string(),
                        provider,
                        "quota".to_string(),
                    ],
                    Vec::new(),
                    Some(payload),
                )
            }
        },
        Command::Override { action } => match action {
            OverrideCommand::Set {
                provider,
                drain,
                admit_cap,
                hard_cap,
                ttl,
                until_reset,
                reason,
            } => {
                validate_segment("provider", &provider)?;
                let mut payload = json!({
                    "drained": drain,
                    "until_reset": until_reset,
                });
                if let Some(a) = admit_cap {
                    payload["admit_cap_pct"] = json!(a);
                }
                if let Some(h) = hard_cap {
                    payload["hard_cap_pct"] = json!(h);
                }
                if let Some(t) = ttl {
                    payload["ttl_s"] = json!(t);
                }
                if let Some(r) = reason {
                    payload["reason"] = json!(r);
                }
                (
                    Method::PUT,
                    vec![
                        "v1".to_string(),
                        "providers".to_string(),
                        provider,
                        "override".to_string(),
                    ],
                    Vec::new(),
                    Some(payload),
                )
            }
            OverrideCommand::Clear { provider } => {
                validate_segment("provider", &provider)?;
                (
                    Method::DELETE,
                    vec![
                        "v1".to_string(),
                        "providers".to_string(),
                        provider,
                        "override".to_string(),
                    ],
                    Vec::new(),
                    None,
                )
            }
        },
        Command::Cooldown { action } => match action {
            CooldownCommand::Clear { provider } => {
                validate_segment("provider", &provider)?;
                (
                    Method::DELETE,
                    vec![
                        "v1".to_string(),
                        "providers".to_string(),
                        provider,
                        "cooldown".to_string(),
                    ],
                    Vec::new(),
                    None,
                )
            }
        },
        Command::Usage {
            client: filter_client,
            route,
            job,
            lease,
            target,
            since,
            until,
        } => {
            let mut params = Vec::new();
            if let Some(c) = filter_client {
                params.push(("client", c));
            }
            if let Some(r) = route {
                params.push(("route", r));
            }
            if let Some(j) = job {
                params.push(("job_id", j));
            }
            if let Some(l) = lease {
                params.push(("lease_id", l));
            }
            if let Some(t) = target {
                params.push(("target", t));
            }
            if let Some(s) = since {
                params.push(("since", s));
            }
            if let Some(u) = until {
                params.push(("until", u));
            }
            (
                Method::GET,
                vec!["v1".to_string(), "usage".to_string()],
                params,
                None,
            )
        }
        Command::Config { .. } | Command::Check => {
            unreachable!("local subcommand is handled directly")
        }
    };

    let target_url = build_endpoint_url(&base_url, &segments, &query)?;

    let mut req = client
        .request(method, target_url)
        .bearer_auth(api_key.expose_secret());
    if let Some(body) = body {
        req = req
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(serde_json::to_vec(&body)?);
    }

    let resp = req.send().await?;
    let status = resp.status();
    let text = resp.text().await?;
    if !status.is_success() {
        if json_output {
            println!("{text}");
        }
        return Err(format!("daemon returned HTTP {}: {text}", status.as_u16()).into());
    }

    if json_output {
        println!("{text}");
    } else if let Ok(value) = serde_json::from_str::<Value>(&text) {
        println!("{}", serde_json::to_string_pretty(&value)?);
    } else {
        println!("{text}");
    }
    Ok(())
}

fn validate_segment(label: &str, value: &str) -> Result<(), Box<dyn std::error::Error>> {
    if !crate::gateway::fabric::is_bounded_identifier(value) {
        return Err(format!(
            "`{label}` must be 1..=128 ASCII letters, digits, dots, underscores, or hyphens"
        )
        .into());
    }
    Ok(())
}

fn build_endpoint_url(
    base_url: &Url,
    segments: &[String],
    query: &[(&str, String)],
) -> Result<Url, Box<dyn std::error::Error>> {
    let mut url = base_url.clone();
    {
        let mut path_segments = url
            .path_segments_mut()
            .map_err(|_| "base URL cannot accept path segments")?;
        path_segments.pop_if_empty();
        for segment in segments {
            path_segments.push(segment);
        }
    }
    if !query.is_empty() {
        let mut pairs = url.query_pairs_mut();
        for (k, v) in query {
            pairs.append_pair(k, v);
        }
    }
    Ok(url)
}

fn resolve_base_url(
    config_path: &Path,
    url_override: Option<&str>,
) -> Result<Url, Box<dyn std::error::Error>> {
    let env_url = std::env::var("OCTOROUTE_URL").ok();
    resolve_base_url_with_env(config_path, url_override, env_url.as_deref())
}

fn resolve_base_url_with_env(
    config_path: &Path,
    url_override: Option<&str>,
    env_url: Option<&str>,
) -> Result<Url, Box<dyn std::error::Error>> {
    let raw = if let Some(url) = url_override {
        url.to_string()
    } else if let Some(env_url) = env_url
        && !env_url.trim().is_empty()
    {
        env_url.to_string()
    } else if let Ok(input) = std::fs::read_to_string(config_path)
        && let Ok(config) = FabricConfig::from_toml(&input)
    {
        let host = match config.server.host {
            IpAddr::V4(v4) if v4.is_unspecified() => "127.0.0.1".to_string(),
            IpAddr::V6(v6) if v6.is_unspecified() => "[::1]".to_string(),
            IpAddr::V4(v4) => v4.to_string(),
            IpAddr::V6(v6) => format!("[{v6}]"),
        };
        format!("http://{host}:{}/", config.server.port)
    } else {
        "http://127.0.0.1:8081/".to_string()
    };
    let mut url = Url::parse(&raw)?;
    if !url.path().ends_with('/') {
        let normalized = format!("{}/", url.path());
        url.set_path(&normalized);
    }
    Ok(url)
}

fn resolve_client_secret(
    config_path: &Path,
    api_key_env_override: Option<&str>,
) -> Result<SecretString, Box<dyn std::error::Error>> {
    let dotenv_path = config_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(".env");
    let env = DotenvEnvironment::from_optional_path(&dotenv_path, ProcessEnvironment)?;
    resolve_client_secret_with_env(config_path, api_key_env_override, &env)
}

fn resolve_client_secret_with_env(
    config_path: &Path,
    api_key_env_override: Option<&str>,
    env: &dyn Environment,
) -> Result<SecretString, Box<dyn std::error::Error>> {
    if let Some(name) = api_key_env_override {
        return env
            .get(name)
            .filter(|v| !v.expose_secret().trim().is_empty())
            .ok_or_else(|| format!("environment variable `{name}` is missing or empty").into());
    }

    let mut candidates = vec![
        "OCTOROUTE_ADMIN_KEY".to_string(),
        "OCTOROUTE_ORCHESTRATOR_KEY".to_string(),
        "OCTOROUTE_API_KEY".to_string(),
    ];
    if let Ok(input) = std::fs::read_to_string(config_path)
        && let Ok(config) = FabricConfig::from_toml(&input)
    {
        for client in &config.server.clients {
            if !candidates.contains(&client.api_key_env) {
                candidates.push(client.api_key_env.clone());
            }
        }
    }
    for name in &candidates {
        if let Some(secret) = env
            .get(name)
            .filter(|v| !v.expose_secret().trim().is_empty())
        {
            return Ok(secret);
        }
    }
    Err("no Octoroute API key found in environment or `.env` (pass --api-key-env)".into())
}

#[cfg(test)]
#[path = "client_tests.rs"]
mod tests;
