//! Quota evaluation, squeeze curves, staleness handling, and sandboxed `quota_command` execution.

use super::{
    ProviderConfig, QuotaStalePolicy, QuotaWindowConfig,
    codex::ChildEnvironment,
    process_group::{self, ProcessGroup},
    state::{CooldownRecord, OverrideRecord, QuotaWindowRecord, StateStore},
    time_util::{format_rfc3339_utc, now_epoch_secs, parse_rfc3339_utc},
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, process::Stdio, time::Duration};
use tokio::io::AsyncReadExt;

const QUOTA_COMMAND_TIMEOUT: Duration = Duration::from_secs(5);
const QUOTA_COMMAND_MAX_BYTES: usize = 16_384; // 16 KiB

/// Effective evaluated state for one configured quota window.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct EvaluatedWindow {
    pub(crate) name: String,
    pub(crate) used_pct: Option<f64>,
    pub(crate) admit_cap_pct: f64,
    pub(crate) hard_cap_pct: f64,
    pub(crate) headroom_pct: Option<f64>,
    pub(crate) resets_at: Option<String>,
    pub(crate) observed_at: Option<String>,
    pub(crate) source: Option<String>,
    pub(crate) stale: bool,
    pub(crate) squeeze_active: bool,
    pub(crate) admit_blocked: bool,
    pub(crate) hard_blocked: bool,
}

/// Decision for whether a provider can accept a new admission or pinned turn right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BudgetDecision {
    Allowed,
    /// Blocked by an active 429 cooldown until `until_ts`.
    Cooldown {
        until_ts: i64,
    },
    /// Blocked by a quota cap, fail-closed staleness, or operator drain override.
    BudgetExhausted {
        reset_at: Option<i64>,
    },
}

/// Zero-allocation routing decision and headroom summary for one provider.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ProviderRoutingBudget {
    pub(crate) any_stale: bool,
    pub(crate) new_admission: BudgetDecision,
    pub(crate) pinned_turn: BudgetDecision,
    pub(crate) min_headroom_pct: f64,
    pub(crate) soonest_reset_score: f64,
}

/// Complete budget snapshot for one provider used by routing and `GET /v1/budget`.
#[derive(Debug, Clone)]
pub(crate) struct ProviderBudgetStatus {
    pub(crate) provider: String,
    pub(crate) windows: Vec<EvaluatedWindow>,
    pub(crate) any_stale: bool,
    pub(crate) cooldown: Option<CooldownRecord>,
    pub(crate) active_override: Option<OverrideRecord>,
    pub(crate) new_admission: BudgetDecision,
    pub(crate) pinned_turn: BudgetDecision,
    /// Minimum remaining admit headroom across configured windows (`0.0..=100.0`).
    pub(crate) min_headroom_pct: f64,
}

#[derive(Clone, Copy)]
struct WindowFacts {
    admit_cap_pct: f64,
    hard_cap_pct: f64,
    headroom_pct: Option<f64>,
    resets_at_ts: Option<i64>,
    stale: bool,
    squeeze_active: bool,
    admit_blocked: bool,
    hard_blocked: bool,
}

fn evaluate_window_facts(
    cfg: &QuotaWindowConfig,
    obs: Option<&QuotaWindowRecord>,
    active_override: Option<&OverrideRecord>,
    stale_after_s: u64,
    now_secs: i64,
) -> WindowFacts {
    let stale_limit = i64::try_from(stale_after_s).unwrap_or(i64::MAX);
    let stale = match obs {
        None => true,
        Some(record) => {
            now_secs.saturating_sub(record.observed_at) > stale_limit
                || record.resets_at.is_some_and(|reset| reset <= now_secs)
        }
    };

    let mut admit_cap = cfg.admit_cap_pct;
    let mut hard_cap = cfg.hard_cap_pct;
    let mut squeeze_active = false;

    if let Some(resets_at) = obs.and_then(|record| record.resets_at)
        && resets_at > now_secs
    {
        let remaining_hours = ((resets_at - now_secs) as f64) / 3_600.0;
        if let Some(step) = cfg
            .squeeze
            .iter()
            .find(|step| remaining_hours <= step.before_reset_hours)
        {
            admit_cap = step.admit_cap_pct;
            hard_cap = step.hard_cap_pct;
            squeeze_active = true;
        }
    }

    if let Some(ov) = active_override {
        if let Some(override_admit) = ov.admit_cap_pct {
            admit_cap = override_admit;
            hard_cap = hard_cap.max(admit_cap);
        }
        if let Some(override_hard) = ov.hard_cap_pct {
            hard_cap = override_hard.max(admit_cap);
        }
    }

    let used_pct = obs.filter(|_| !stale).map(|record| record.used_pct);
    WindowFacts {
        admit_cap_pct: admit_cap,
        hard_cap_pct: hard_cap,
        headroom_pct: used_pct.map(|used| (admit_cap - used).max(0.0)),
        resets_at_ts: obs.and_then(|r| r.resets_at),
        stale,
        squeeze_active,
        admit_blocked: used_pct.is_some_and(|used| used >= admit_cap),
        hard_blocked: used_pct.is_some_and(|used| used >= hard_cap),
    }
}

/// Zero-allocation routing evaluation used on the inference, tier-ordering, and lease hot paths.
pub(crate) fn evaluate_provider_decision(
    config: &ProviderConfig,
    observed: &[QuotaWindowRecord],
    cooldown: Option<&CooldownRecord>,
    active_override: Option<&OverrideRecord>,
    now_secs: i64,
) -> ProviderRoutingBudget {
    let mut any_stale = false;
    let mut admit_blocked = false;
    let mut hard_blocked = false;
    let mut admit_reset_at: Option<i64> = None;
    let mut hard_reset_at: Option<i64> = None;
    let mut min_headroom_pct: f64 = 100.0;
    let mut best_urgency: f64 = 0.0;
    let mut saw_window = false;

    for win_cfg in &config.quota.windows {
        saw_window = true;
        // `observed` has at most 16 entries, so linear scan avoids any BTreeMap allocation.
        let obs = observed.iter().find(|rec| rec.window_name == win_cfg.name);
        let facts = evaluate_window_facts(
            win_cfg,
            obs,
            active_override,
            config.quota.stale_after_s,
            now_secs,
        );
        if facts.stale {
            any_stale = true;
        }
        if facts.admit_blocked {
            admit_blocked = true;
            if let Some(ts) = facts.resets_at_ts {
                admit_reset_at = Some(admit_reset_at.map_or(ts, |cur| cur.max(ts)));
            }
        }
        if facts.hard_blocked {
            hard_blocked = true;
            if let Some(ts) = facts.resets_at_ts {
                hard_reset_at = Some(hard_reset_at.map_or(ts, |cur| cur.max(ts)));
            }
        }
        if let Some(headroom) = facts.headroom_pct {
            min_headroom_pct = min_headroom_pct.min(headroom);
            if let Some(resets_at) = facts.resets_at_ts {
                let remaining_hours = ((resets_at - now_secs).max(900) as f64) / 3_600.0;
                let urgency = headroom / remaining_hours;
                best_urgency = best_urgency.max(urgency);
            }
        }
    }

    let stale_blocks_new = any_stale && config.quota.on_stale == QuotaStalePolicy::FailClosed;
    let drained_until = active_override
        .filter(|ov| ov.drained)
        .map(|ov| ov.expires_at);

    let new_admission = if let Some(until) = drained_until {
        BudgetDecision::BudgetExhausted {
            reset_at: Some(until),
        }
    } else if let Some(cd) = cooldown {
        BudgetDecision::Cooldown {
            until_ts: cd.until_ts,
        }
    } else if admit_blocked || stale_blocks_new {
        BudgetDecision::BudgetExhausted {
            reset_at: admit_reset_at,
        }
    } else {
        BudgetDecision::Allowed
    };

    let pinned_turn = if let Some(cd) = cooldown {
        BudgetDecision::Cooldown {
            until_ts: cd.until_ts,
        }
    } else if hard_blocked {
        BudgetDecision::BudgetExhausted {
            reset_at: hard_reset_at,
        }
    } else {
        BudgetDecision::Allowed
    };

    let soonest_reset_score = if !saw_window || best_urgency <= 0.0 {
        min_headroom_pct
    } else {
        best_urgency
    };

    ProviderRoutingBudget {
        any_stale,
        new_admission,
        pinned_turn,
        min_headroom_pct,
        soonest_reset_score,
    }
}

/// Evaluate one provider's full JSON/Prometheus budget snapshot at `now_secs`.
pub(crate) fn evaluate_provider_budget(
    config: &ProviderConfig,
    observed: &[QuotaWindowRecord],
    cooldown: Option<CooldownRecord>,
    active_override: Option<OverrideRecord>,
    now_secs: i64,
) -> ProviderBudgetStatus {
    let summary = evaluate_provider_decision(
        config,
        observed,
        cooldown.as_ref(),
        active_override.as_ref(),
        now_secs,
    );

    let mut windows = Vec::with_capacity(config.quota.windows.len());
    for win_cfg in &config.quota.windows {
        let obs = observed.iter().find(|rec| rec.window_name == win_cfg.name);
        let facts = evaluate_window_facts(
            win_cfg,
            obs,
            active_override.as_ref(),
            config.quota.stale_after_s,
            now_secs,
        );
        windows.push(EvaluatedWindow {
            name: win_cfg.name.clone(),
            used_pct: obs.map(|record| record.used_pct),
            admit_cap_pct: facts.admit_cap_pct,
            hard_cap_pct: facts.hard_cap_pct,
            headroom_pct: facts.headroom_pct,
            resets_at: facts.resets_at_ts.map(format_rfc3339_utc),
            observed_at: obs.map(|r| format_rfc3339_utc(r.observed_at)),
            source: obs.map(|r| r.source.clone()),
            stale: facts.stale,
            squeeze_active: facts.squeeze_active,
            admit_blocked: facts.admit_blocked,
            hard_blocked: facts.hard_blocked,
        });
    }

    // Surface any pushed extra windows that are not explicitly capped in TOML.
    for obs in observed {
        if !config
            .quota
            .windows
            .iter()
            .any(|cfg| cfg.name == obs.window_name)
        {
            let stale = now_secs.saturating_sub(obs.observed_at)
                > i64::try_from(config.quota.stale_after_s).unwrap_or(i64::MAX);
            windows.push(EvaluatedWindow {
                name: obs.window_name.clone(),
                used_pct: Some(obs.used_pct),
                admit_cap_pct: 100.0,
                hard_cap_pct: 100.0,
                headroom_pct: Some((100.0 - obs.used_pct).max(0.0)),
                resets_at: obs.resets_at.map(format_rfc3339_utc),
                observed_at: Some(format_rfc3339_utc(obs.observed_at)),
                source: Some(obs.source.clone()),
                stale,
                squeeze_active: false,
                admit_blocked: false,
                hard_blocked: false,
            });
        }
    }

    ProviderBudgetStatus {
        provider: config.name.clone(),
        windows,
        any_stale: summary.any_stale,
        cooldown,
        active_override,
        new_admission: summary.new_admission,
        pinned_turn: summary.pinned_turn,
        min_headroom_pct: summary.min_headroom_pct,
    }
}

/// Strict JSON contract accepted from `quota_command` stdout and `PUT /v1/providers/{name}/quota`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct QuotaPushPayload {
    pub(crate) windows: Vec<QuotaPushWindow>,
    #[serde(default)]
    pub(crate) source: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct QuotaPushWindow {
    pub(crate) name: String,
    pub(crate) used_pct: f64,
    #[serde(default)]
    pub(crate) resets_at: Option<String>,
}

/// Validate and convert a quota push payload into persisted SQLite records.
pub(crate) fn parse_quota_payload(
    provider: &str,
    payload: &QuotaPushPayload,
    default_source: &str,
    now_secs: i64,
) -> Result<Vec<QuotaWindowRecord>, &'static str> {
    if payload.windows.is_empty() || payload.windows.len() > 16 {
        return Err("windows must contain between 1 and 16 entries");
    }
    let source = match payload.source.as_deref() {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty()
                || trimmed.len() > 64
                || !trimmed.bytes().all(|b| b.is_ascii_graphic())
            {
                return Err("source must be 1..=64 visible ASCII characters without whitespace");
            }
            trimmed
        }
        None => default_source,
    };

    let mut seen_windows = BTreeSet::new();
    let mut records = Vec::with_capacity(payload.windows.len());
    for window in &payload.windows {
        if !super::policy::is_bounded_identifier(&window.name) {
            return Err("window name must be 1..=128 ASCII identifier characters");
        }
        if !seen_windows.insert(window.name.as_str()) {
            return Err("windows must not contain duplicate window names");
        }
        if !window.used_pct.is_finite() || !(0.0..=100.0).contains(&window.used_pct) {
            return Err("used_pct must be a finite number between 0 and 100");
        }
        let resets_at = match window.resets_at.as_deref() {
            Some(raw) => {
                Some(parse_rfc3339_utc(raw).ok_or("resets_at must be a valid RFC 3339 timestamp")?)
            }
            None => None,
        };
        records.push(QuotaWindowRecord {
            provider: provider.to_string(),
            window_name: window.name.clone(),
            used_pct: window.used_pct,
            resets_at,
            observed_at: now_secs,
            source: source.to_string(),
        });
    }
    Ok(records)
}

/// Execute one hardened `quota_command` argv and store its validated snapshot in `StateStore`.
pub(crate) async fn run_quota_command(
    provider: &str,
    argv: &[String],
    environment: &ChildEnvironment,
    store: &StateStore,
) -> Result<usize, &'static str> {
    let (program, args) = argv.split_first().ok_or("empty quota_command")?;
    let mut command = tokio::process::Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    environment.apply(&mut command);
    process_group::isolate(&mut command);

    let mut child = command.spawn().map_err(|_| "quota command spawn failed")?;
    let mut group = ProcessGroup::for_child(&child).map_err(|_| "quota process group failed")?;
    let mut stdout = child.stdout.take().ok_or("quota command missing stdout")?;

    let read_result = tokio::time::timeout(QUOTA_COMMAND_TIMEOUT, async {
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 2048];
        loop {
            let n = stdout.read(&mut chunk).await.map_err(|_| "read failed")?;
            if n == 0 {
                break;
            }
            if buffer.len().saturating_add(n) > QUOTA_COMMAND_MAX_BYTES {
                return Err("quota command output exceeded 16 KiB");
            }
            buffer.extend_from_slice(&chunk[..n]);
        }
        let status = child
            .wait()
            .await
            .map_err(|_| "quota command wait failed")?;
        if !status.success() {
            return Err("quota command exited non-zero");
        }
        Ok(buffer)
    })
    .await;

    let bytes = match read_result {
        Ok(Ok(bytes)) => {
            let _ = group.terminate(&mut child).await;
            bytes
        }
        Ok(Err(reason)) => {
            let _ = group.terminate(&mut child).await;
            return Err(reason);
        }
        Err(_) => {
            let _ = group.terminate(&mut child).await;
            return Err("quota command timed out");
        }
    };

    let payload: QuotaPushPayload =
        serde_json::from_slice(&bytes).map_err(|_| "quota command emitted invalid JSON")?;
    let now_secs = now_epoch_secs();
    let records = parse_quota_payload(provider, &payload, "quota_command", now_secs)?;
    let count = records.len();
    store
        .upsert_quota_windows(&records)
        .map_err(|_| "failed to persist quota snapshot")?;
    Ok(count)
}
