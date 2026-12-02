//! Deterministic virtual-model planning, privacy narrowing, and session/exclusion headers.

use super::{
    FabricConfig, FallbackTrigger, PinPolicy, ReasoningEffort, RoutePrivacy, RouteTarget,
    RouteTier, queue::RoutePriority,
};
use axum::http::HeaderMap;
use std::collections::BTreeSet;
use thiserror::Error;

const PRIVACY_HEADER: &str = "x-octoroute-privacy";
const SESSION_HEADER: &str = "x-octoroute-session";
const OPENCODE_SESSION_HEADER: &str = "x-opencode-session";
const JOB_HEADER: &str = "x-octoroute-job";
const EXCLUDE_TARGETS_HEADER: &str = "x-octoroute-exclude-targets";
const EXCLUDE_PROVIDER_HEADER: &str = "x-octoroute-exclude-provider";
const MAX_IDENTIFIER_BYTES: usize = 128;

/// Optional request-level privacy constraint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrivacyDirective {
    /// No additional privacy constraint.
    None,
    /// The request must never leave the local gateway.
    LocalOnly,
}

impl PrivacyDirective {
    /// Parse Octoroute's single-valued privacy header.
    pub fn from_headers(headers: &HeaderMap) -> Result<Self, PrivacyDirectiveError> {
        let mut values = headers.get_all(PRIVACY_HEADER).iter();
        let Some(value) = values.next() else {
            return Ok(Self::None);
        };
        if values.next().is_some() {
            return Err(PrivacyDirectiveError::Invalid);
        }
        let value = value.to_str().map_err(|_| PrivacyDirectiveError::Invalid)?;
        if value == "local-only" {
            Ok(Self::LocalOnly)
        } else {
            Err(PrivacyDirectiveError::Invalid)
        }
    }
}

/// Invalid privacy headers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum PrivacyDirectiveError {
    #[error("invalid X-Octoroute-Privacy header; the only accepted value is `local-only`")]
    Invalid,
}

/// Validated session, job, and target-exclusion directives from request headers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RequestDirectives {
    pub session_id: Option<String>,
    pub job_id: Option<String>,
    pub exclude_targets: BTreeSet<RouteTarget>,
}

impl RequestDirectives {
    /// Parse optional `X-Octoroute-Session` (falling back to `x-opencode-session`),
    /// `X-Octoroute-Job`, and exclusion headers.
    pub fn from_headers(headers: &HeaderMap) -> Result<Self, RequestDirectivesError> {
        let session_id = match parse_bounded_header(headers, SESSION_HEADER)
            .map_err(|_| RequestDirectivesError::InvalidSession)?
        {
            Some(session_id) => Some(session_id),
            None => parse_bounded_header(headers, OPENCODE_SESSION_HEADER)
                .map_err(|_| RequestDirectivesError::InvalidSession)?,
        };
        let job_id = parse_bounded_header(headers, JOB_HEADER)
            .map_err(|_| RequestDirectivesError::InvalidJob)?;

        let mut exclude_targets = BTreeSet::new();
        for value in headers.get_all(EXCLUDE_TARGETS_HEADER) {
            let text = value
                .to_str()
                .map_err(|_| RequestDirectivesError::InvalidExclusion)?;
            for item in text.split(',') {
                let item = item.trim();
                if item.is_empty() {
                    continue;
                }
                let target: RouteTarget = item
                    .parse()
                    .map_err(|_| RequestDirectivesError::InvalidExclusion)?;
                exclude_targets.insert(target);
            }
        }
        for value in headers.get_all(EXCLUDE_PROVIDER_HEADER) {
            let text = value
                .to_str()
                .map_err(|_| RequestDirectivesError::InvalidExclusion)?;
            for item in text.split(',') {
                let item = item.trim();
                if item.is_empty() {
                    continue;
                }
                if !is_bounded_identifier(item) {
                    return Err(RequestDirectivesError::InvalidExclusion);
                }
                exclude_targets.insert(RouteTarget::Provider(item.to_string()));
            }
        }

        Ok(Self {
            session_id,
            job_id,
            exclude_targets,
        })
    }
}

/// Invalid session, job, or exclusion headers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum RequestDirectivesError {
    #[error(
        "invalid X-Octoroute-Session header; must be 1..=128 ASCII letters, digits, dots, underscores, or hyphens"
    )]
    InvalidSession,
    #[error(
        "invalid X-Octoroute-Job header; must be 1..=128 ASCII letters, digits, dots, underscores, or hyphens"
    )]
    InvalidJob,
    #[error(
        "invalid target exclusion header; expected comma-separated `pool:<name>` / `provider:<name>` or provider names"
    )]
    InvalidExclusion,
}

fn parse_bounded_header(headers: &HeaderMap, name: &'static str) -> Result<Option<String>, ()> {
    let mut values = headers.get_all(name).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(());
    }
    let text = value.to_str().map_err(|_| ())?.trim();
    if is_bounded_identifier(text) {
        Ok(Some(text.to_string()))
    } else {
        Err(())
    }
}

pub(crate) fn is_bounded_identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_IDENTIFIER_BYTES
        && !matches!(value, "." | "..")
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

impl FabricConfig {
    /// Resolve `auto` to the configured default route name.
    pub fn resolve_route_name<'a>(&'a self, requested_model: &'a str) -> &'a str {
        if requested_model == "auto" {
            self.default_model.as_str()
        } else {
            requested_model
        }
    }

    /// Return a validated route plan, narrowing to local-only targets and applying exclusions.
    pub fn route_plan(
        &self,
        requested_model: &str,
        local_only: bool,
    ) -> Result<RoutePlan, FabricRouteError> {
        self.route_plan_with_exclusions(requested_model, local_only, &BTreeSet::new())
    }

    /// Return a validated route plan with privacy narrowing and target exclusions applied.
    pub fn route_plan_with_exclusions(
        &self,
        requested_model: &str,
        local_only: bool,
        exclude_targets: &BTreeSet<RouteTarget>,
    ) -> Result<RoutePlan, FabricRouteError> {
        let model = self.resolve_route_name(requested_model);
        let route = self
            .routes
            .get(model)
            .ok_or_else(|| FabricRouteError::UnknownModel(model.to_string()))?;

        if local_only && route.privacy == RoutePrivacy::CloudOnly {
            return Err(FabricRouteError::ContradictoryPrivacy);
        }

        let effective_local_only = local_only || route.privacy == RoutePrivacy::LocalOnly;
        let mut tiers = Vec::new();
        for tier in &route.tiers {
            let targets: Vec<RouteTarget> = tier
                .targets
                .iter()
                .filter(|target| {
                    (!effective_local_only || matches!(target, RouteTarget::LocalPool(_)))
                        && !exclude_targets.contains(*target)
                })
                .cloned()
                .collect();
            if !targets.is_empty() {
                tiers.push(RouteTier {
                    strategy: tier.strategy,
                    targets,
                });
            }
        }
        if tiers.is_empty() {
            return Err(FabricRouteError::NoEligibleTarget);
        }

        let effective_privacy = if effective_local_only {
            RoutePrivacy::LocalOnly
        } else {
            route.privacy
        };

        Ok(RoutePlan {
            model: route.model.clone(),
            privacy: effective_privacy,
            tiers,
            pin_policy: route.pin_policy,
            require_lease: route.require_lease,
            priority: route.priority,
            queue_timeout_ms: route.queue_timeout_ms,
            default_reasoning_effort: route.default_reasoning_effort,
            fallback_on: route.fallback_on.clone(),
        })
    }
}

impl RoutePlan {
    /// Whether a step failing with `trigger` may fall forward to the next step.
    pub fn may_fall_forward(&self, has_more: bool, trigger: FallbackTrigger) -> bool {
        has_more && self.fallback_on.contains(&trigger)
    }

    /// Flattened targets in tier order (used by deterministic inspection and tests).
    pub fn flattened_targets(&self) -> Vec<RouteTarget> {
        self.tiers
            .iter()
            .flat_map(|tier| tier.targets.iter().cloned())
            .collect()
    }
}

/// Route returned to the v4 service layer.
#[derive(Debug, Clone)]
pub struct RoutePlan {
    pub model: String,
    pub privacy: RoutePrivacy,
    /// Ordered tiers filtered for privacy and caller exclusions.
    pub tiers: Vec<RouteTier>,
    pub pin_policy: PinPolicy,
    pub require_lease: bool,
    pub priority: RoutePriority,
    pub queue_timeout_ms: Option<u64>,
    pub default_reasoning_effort: ReasoningEffort,
    pub fallback_on: BTreeSet<FallbackTrigger>,
}

/// Virtual-model planning failures.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum FabricRouteError {
    #[error("unknown virtual model `{0}`")]
    UnknownModel(String),
    #[error("local-only privacy conflicts with a cloud-only route")]
    ContradictoryPrivacy,
    #[error("no eligible target remains after applying privacy and target exclusions")]
    NoEligibleTarget,
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn bounded_identifier_rejects_empty_oversized_dots_and_invalid_chars() {
        assert!(is_bounded_identifier("aA0._-"));
        assert!(is_bounded_identifier(&"a".repeat(MAX_IDENTIFIER_BYTES)));
        assert!(!is_bounded_identifier(""));
        assert!(!is_bounded_identifier(
            &"a".repeat(MAX_IDENTIFIER_BYTES + 1)
        ));
        assert!(!is_bounded_identifier("."));
        assert!(!is_bounded_identifier(".."));
        assert!(!is_bounded_identifier("bad/name"));
    }

    #[test]
    fn exclude_provider_header_validates_identifiers() {
        let mut ok_headers = HeaderMap::new();
        ok_headers.insert(
            EXCLUDE_PROVIDER_HEADER,
            HeaderValue::from_static("kimi, zai"),
        );
        let directives = RequestDirectives::from_headers(&ok_headers).expect("valid exclusion");
        assert!(
            directives
                .exclude_targets
                .contains(&RouteTarget::Provider("kimi".into()))
        );
        assert!(
            directives
                .exclude_targets
                .contains(&RouteTarget::Provider("zai".into()))
        );

        let mut bad_headers = HeaderMap::new();
        bad_headers.insert(EXCLUDE_PROVIDER_HEADER, HeaderValue::from_static("../bad"));
        assert_eq!(
            RequestDirectives::from_headers(&bad_headers),
            Err(RequestDirectivesError::InvalidExclusion)
        );
    }

    #[test]
    fn opencode_session_header_acts_as_validated_fallback_when_octoroute_session_is_absent() {
        let mut only_opencode = HeaderMap::new();
        only_opencode.insert("x-opencode-session", HeaderValue::from_static("ses_abc123"));
        assert_eq!(
            RequestDirectives::from_headers(&only_opencode)
                .expect("valid x-opencode-session")
                .session_id
                .as_deref(),
            Some("ses_abc123")
        );

        let mut both = HeaderMap::new();
        both.insert(SESSION_HEADER, HeaderValue::from_static("octo-lease-1"));
        both.insert("x-opencode-session", HeaderValue::from_static("ses_other"));
        assert_eq!(
            RequestDirectives::from_headers(&both)
                .expect("X-Octoroute-Session takes precedence")
                .session_id
                .as_deref(),
            Some("octo-lease-1")
        );

        let mut invalid = HeaderMap::new();
        invalid.insert("x-opencode-session", HeaderValue::from_static("bad/id"));
        assert_eq!(
            RequestDirectives::from_headers(&invalid),
            Err(RequestDirectivesError::InvalidSession)
        );
    }
}
