//! Shared field validators and safe configuration error construction.

use super::{
    MAX_COMMAND_ARGUMENT_BYTES, MAX_COMMAND_ARGUMENTS, MAX_COMMAND_BYTES, MAX_ENV_NAME_BYTES,
    MAX_MODEL_BYTES,
};
use crate::gateway::fabric::{
    FabricConfigError,
    net_guard::{IpCidr, LocalIpPolicy},
};
use reqwest::Url;
use std::net::IpAddr;

pub(super) fn validate_url(
    field: &str,
    value: &str,
    https_only: bool,
) -> Result<Url, FabricConfigError> {
    let mut url = Url::parse(value).map_err(|_| invalid(field, "must be an absolute URL"))?;
    let valid_scheme = if https_only {
        url.scheme() == "https"
    } else {
        matches!(url.scheme(), "http" | "https")
    };
    if !valid_scheme || url.host_str().is_none() {
        return Err(invalid(
            field,
            if https_only {
                "must be an absolute HTTPS URL"
            } else {
                "must be an absolute HTTP or HTTPS URL"
            },
        ));
    }
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(invalid(
            field,
            "must not include credentials, query, or fragment",
        ));
    }
    if !url.path().ends_with('/') {
        let normalized = format!("{}/", url.path());
        url.set_path(&normalized);
    }
    Ok(url)
}

/// Validate a local member URL against `policy`.
///
/// IP literals are verified immediately at config load time against `policy`
/// (rejecting public addresses and unconfigured CGNAT). Hostnames are accepted
/// here and verified at **socket connect time** by `LocalDnsResolver`, so TLS
/// SNI works for homelab hosts without allowing DNS rebinding to escape
/// `local-only`.
pub(super) fn validate_local_member_url(
    field: &str,
    url: &Url,
    policy: &LocalIpPolicy,
) -> Result<(), FabricConfigError> {
    let host = url
        .host_str()
        .ok_or_else(|| invalid(field, "must name a host"))?;
    let literal = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'));
    if let Ok(ip) = literal.unwrap_or(host).parse::<IpAddr>() {
        if !policy.is_trusted(ip) {
            return Err(invalid(
                field,
                "IP literal falls outside the trusted local IP policy",
            ));
        }
        return Ok(());
    }
    // Syntactic safety check for hostnames; dial-time IP guard enforces locality.
    if host.is_empty()
        || host.len() > 253
        || host.starts_with('.')
        || host.ends_with('.')
        || !host
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.'))
    {
        return Err(invalid(
            field,
            "must be a valid local IP address or hostname",
        ));
    }
    Ok(())
}

pub(super) fn validate_cidr(field: &str, value: &str) -> Result<IpCidr, FabricConfigError> {
    let cidr = value
        .parse::<IpCidr>()
        .map_err(|error| invalid(field, error.to_string()))?;
    if cidr.prefix_len() == 0 {
        return Err(invalid(
            field,
            "wildcard `/0` CIDR ranges are not permitted in trusted_local_cidrs",
        ));
    }
    Ok(cidr)
}

pub(super) fn validate_relative_path(
    field: &str,
    value: &str,
) -> Result<String, FabricConfigError> {
    let trimmed = value.trim().trim_start_matches('/');
    if trimmed.is_empty()
        || trimmed.len() > 256
        || trimmed.contains("..")
        || trimmed.contains('?')
        || trimmed.contains('#')
        || !trimmed.bytes().all(|byte| byte.is_ascii_graphic())
    {
        return Err(invalid(
            field,
            "must be a relative URL path of at most 256 visible ASCII bytes without `..`, `?`, or `#`",
        ));
    }
    Ok(trimmed.to_string())
}

pub(super) fn validate_percentage(field: &str, value: f64) -> Result<(), FabricConfigError> {
    if !value.is_finite() || !(0.0..=100.0).contains(&value) {
        return Err(invalid(
            field,
            "must be a finite percentage between 0 and 100",
        ));
    }
    Ok(())
}

pub(super) fn validate_path_string(field: &str, value: &str) -> Result<(), FabricConfigError> {
    if value.trim().is_empty() || value.len() > 4096 || value.chars().any(char::is_control) {
        return Err(invalid(
            field,
            "must be a non-empty path of at most 4096 bytes without control characters",
        ));
    }
    Ok(())
}

pub(crate) fn validate_name(field: &str, value: &str) -> Result<(), FabricConfigError> {
    validate_nonempty(field, value)?;
    if value.len() > 128
        || matches!(value, "." | "..")
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    {
        return Err(invalid(
            field,
            "must use at most 128 ASCII letters, digits, dots, underscores, or hyphens (excluding `.` and `..`)",
        ));
    }
    Ok(())
}

pub(super) fn validate_revision(field: &str, value: &str) -> Result<(), FabricConfigError> {
    validate_nonempty(field, value)?;
    if value.len() > 128 || !value.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err(invalid(
            field,
            "must use at most 128 visible ASCII bytes without whitespace",
        ));
    }
    Ok(())
}

pub(super) fn validate_nonempty(field: &str, value: &str) -> Result<(), FabricConfigError> {
    if value.trim().is_empty() {
        Err(invalid(field, "must not be empty"))
    } else {
        Ok(())
    }
}

pub(super) fn validate_model(field: &str, value: &str) -> Result<(), FabricConfigError> {
    validate_nonempty(field, value)?;
    if value.len() > MAX_MODEL_BYTES || !value.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err(invalid(
            field,
            format!("must use at most {MAX_MODEL_BYTES} visible ASCII bytes without whitespace"),
        ));
    }
    Ok(())
}

pub(super) fn validate_env_name(field: &str, value: &str) -> Result<(), FabricConfigError> {
    validate_nonempty(field, value)?;
    let mut bytes = value.bytes();
    let Some(first) = bytes.next() else {
        return Err(invalid(field, "must not be empty"));
    };
    if value.len() > MAX_ENV_NAME_BYTES
        || !(first.is_ascii_alphabetic() || first == b'_')
        || !bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    {
        return Err(invalid(
            field,
            format!(
                "must be a valid environment variable name of at most {MAX_ENV_NAME_BYTES} bytes"
            ),
        ));
    }
    Ok(())
}

pub(super) fn validate_command(field: &str, command: &[String]) -> Result<(), FabricConfigError> {
    let total_bytes = command.iter().fold(0usize, |total, argument| {
        total.saturating_add(argument.len())
    });
    if command.is_empty()
        || command.len() > MAX_COMMAND_ARGUMENTS
        || total_bytes > MAX_COMMAND_BYTES
        || command.iter().any(|argument| {
            argument.trim().is_empty()
                || argument.len() > MAX_COMMAND_ARGUMENT_BYTES
                || argument.chars().any(char::is_control)
        })
    {
        return Err(invalid(
            field,
            format!(
                "must contain 1..={MAX_COMMAND_ARGUMENTS} non-empty arguments, each at most {MAX_COMMAND_ARGUMENT_BYTES} bytes without control characters, and at most {MAX_COMMAND_BYTES} bytes total"
            ),
        ));
    }
    Ok(())
}

pub(super) fn validate_first_byte_timeout(
    field: &str,
    timeout_ms: u64,
    first_byte_timeout_ms: Option<u64>,
) -> Result<(), FabricConfigError> {
    match first_byte_timeout_ms {
        Some(first_byte_timeout_ms) => {
            validate_positive_range(field, first_byte_timeout_ms, timeout_ms)
        }
        None => Ok(()),
    }
}

pub(super) fn validate_executable(field: &str, executable: &str) -> Result<(), FabricConfigError> {
    validate_path_string(field, executable)
}

pub(super) fn validate_log_level(value: &str) -> Result<(), FabricConfigError> {
    if matches!(value, "trace" | "debug" | "info" | "warn" | "error") {
        Ok(())
    } else {
        Err(invalid(
            "observability.log_level",
            "must be trace, debug, info, warn, or error",
        ))
    }
}

pub(crate) fn safe_parse_error(input: &str, error: toml::de::Error) -> FabricConfigError {
    let (line, column) = error
        .span()
        .map(|span| line_column(input, span.start))
        .unwrap_or((1, 1));
    FabricConfigError::Parse { line, column }
}

pub(super) fn line_column(input: &str, byte_index: usize) -> (usize, usize) {
    let mut end = byte_index.min(input.len());
    while !input.is_char_boundary(end) {
        end -= 1;
    }
    let prefix = &input[..end];
    let line = prefix.bytes().filter(|byte| *byte == b'\n').count() + 1;
    let column = prefix
        .rsplit_once('\n')
        .map_or(prefix.len() + 1, |(_, tail)| tail.len() + 1);
    (line, column)
}

pub(super) fn validate_positive_range<T>(
    field: &str,
    value: T,
    maximum: T,
) -> Result<(), FabricConfigError>
where
    T: Copy + PartialOrd + From<u8> + std::fmt::Display,
{
    if (T::from(1)..=maximum).contains(&value) {
        Ok(())
    } else {
        Err(invalid(field, format!("must be between 1 and {maximum}")))
    }
}

pub(super) fn validate_u64_max(
    field: &str,
    value: u64,
    maximum: u64,
) -> Result<(), FabricConfigError> {
    if value <= maximum {
        Ok(())
    } else {
        Err(invalid(field, format!("must be between 0 and {maximum}")))
    }
}

pub(super) fn validate_usize_max(
    field: &str,
    value: usize,
    maximum: usize,
) -> Result<(), FabricConfigError> {
    if value <= maximum {
        Ok(())
    } else {
        Err(invalid(field, format!("must be between 0 and {maximum}")))
    }
}

pub(crate) fn invalid(field: impl Into<String>, message: impl Into<String>) -> FabricConfigError {
    FabricConfigError::Invalid {
        field: field.into(),
        message: message.into(),
    }
}
