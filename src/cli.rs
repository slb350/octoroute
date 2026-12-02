//! Command-line interface for Octoroute server and operator control-plane client.

use clap::{Parser, Subcommand};

/// Session-, capacity-, and quota-aware inference fabric.
#[derive(Parser)]
#[command(name = "octoroute")]
#[command(version)]
#[command(about = "Session-, capacity-, and quota-aware tiered inference fabric")]
#[command(
    long_about = "Octoroute exposes stable virtual models across local pools, cloud providers, \
    and tracked native-CLI lanes while preserving strict local-only privacy, pinned sessions, \
    quota budgets, and pre-commit fallback."
)]
pub struct Cli {
    /// Path to the v4 configuration file.
    #[arg(short, long, default_value = "config.toml", global = true)]
    pub config: String,

    /// Base URL of a running Octoroute daemon for client subcommands (defaults to OCTOROUTE_URL or config host:port).
    #[arg(long, global = true)]
    pub url: Option<String>,

    /// Environment variable holding the bearer credential for client subcommands.
    #[arg(long, global = true)]
    pub api_key_env: Option<String>,

    /// Emit raw JSON responses from client subcommands.
    #[arg(long, global = true)]
    pub json: bool,

    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Subcommand)]
pub enum Command {
    /// Generate a v4 template configuration file.
    Config {
        /// Output file path (prints to stdout if not specified).
        #[arg(short, long)]
        output: Option<String>,
    },
    /// Validate configuration, local pools, and client secrets offline without starting the server.
    Check,
    /// Inspect live pool, resource-group, and provider quota/lane budgets.
    Budget,
    /// Manage pinned session and native-CLI lane leases.
    Lease {
        #[command(subcommand)]
        action: LeaseCommand,
    },
    /// Push observed subscription quota windows into Octoroute.
    Quota {
        #[command(subcommand)]
        action: QuotaCommand,
    },
    /// Manage TTL-bounded runtime provider overrides (drain or temporary cap bump).
    Override {
        #[command(subcommand)]
        action: OverrideCommand,
    },
    /// Manage reactive 429 provider cooldowns.
    Cooldown {
        #[command(subcommand)]
        action: CooldownCommand,
    },
    /// Trigger atomic configuration and `.env` reload on the running daemon.
    Reload,
    /// Query passive and reported token usage from the SQLite ledger.
    Usage {
        #[arg(long)]
        client: Option<String>,
        #[arg(long)]
        route: Option<String>,
        #[arg(long)]
        job: Option<String>,
        #[arg(long)]
        lease: Option<String>,
        #[arg(long)]
        target: Option<String>,
        #[arg(long)]
        since: Option<String>,
        #[arg(long)]
        until: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum LeaseCommand {
    /// Acquire a pinned proxy or native-CLI lane lease.
    Acquire {
        #[arg(long)]
        route: String,
        #[arg(long)]
        privacy: Option<String>,
        #[arg(long)]
        protocol: Option<String>,
        #[arg(long)]
        mode: Option<String>,
        #[arg(long = "exclude")]
        exclude_targets: Vec<String>,
        #[arg(long)]
        job: Option<String>,
        #[arg(long)]
        ttl: Option<u64>,
        #[arg(long)]
        lease_id: Option<String>,
    },
    /// Extend an active lease TTL.
    Heartbeat {
        lease_id: String,
        #[arg(long)]
        ttl: Option<u64>,
    },
    /// Release a lease and optionally report external_managed token usage.
    Release {
        lease_id: String,
        #[arg(long)]
        outcome: Option<String>,
        #[arg(long, default_value_t = 0)]
        input_tokens: u64,
        #[arg(long, default_value_t = 0)]
        output_tokens: u64,
        #[arg(long, default_value_t = 0)]
        cache_read_tokens: u64,
        #[arg(long, default_value_t = 0)]
        cache_write_tokens: u64,
    },
    /// List active leases.
    List,
    /// Show one lease and its aggregated token usage.
    Get { lease_id: String },
}

#[derive(Subcommand)]
pub enum QuotaCommand {
    /// Push one provider quota window observation.
    Push {
        provider: String,
        #[arg(long)]
        window: String,
        #[arg(long)]
        used_pct: f64,
        #[arg(long)]
        resets_at: Option<String>,
        #[arg(long)]
        source: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum OverrideCommand {
    /// Set a TTL-bounded or until-reset provider override.
    Set {
        provider: String,
        #[arg(long)]
        drain: bool,
        #[arg(long)]
        admit_cap: Option<f64>,
        #[arg(long)]
        hard_cap: Option<f64>,
        #[arg(long)]
        ttl: Option<u64>,
        #[arg(long)]
        until_reset: bool,
        #[arg(long)]
        reason: Option<String>,
    },
    /// Clear an active provider override.
    Clear { provider: String },
}

#[derive(Subcommand)]
pub enum CooldownCommand {
    /// Clear an active reactive 429 cooldown for a provider.
    Clear { provider: String },
}

/// Generate template configuration content.
pub fn generate_config_template() -> &'static str {
    include_str!("../config.toml")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::fabric::FabricConfig;
    use clap::CommandFactory;

    #[test]
    fn verify_cli() {
        Cli::command().debug_assert();
    }

    #[test]
    fn default_config_path() {
        let cli = Cli::parse_from(["octoroute"]);
        assert_eq!(cli.config, "config.toml");
        assert!(cli.command.is_none());
    }

    #[test]
    fn parses_control_subcommands() {
        let cli = Cli::parse_from(["octoroute", "--json", "budget"]);
        assert!(cli.json);
        assert!(matches!(cli.command, Some(Command::Budget)));

        let cli = Cli::parse_from([
            "octoroute",
            "lease",
            "acquire",
            "--route",
            "worker",
            "--exclude",
            "provider:kimi",
            "--job",
            "slice-1",
            "--ttl",
            "900",
        ]);
        assert!(matches!(
            cli.command,
            Some(Command::Lease {
                action: LeaseCommand::Acquire { .. }
            })
        ));

        let cli = Cli::parse_from([
            "octoroute",
            "quota",
            "push",
            "kimi",
            "--window",
            "weekly",
            "--used-pct",
            "62.5",
        ]);
        assert!(matches!(
            cli.command,
            Some(Command::Quota {
                action: QuotaCommand::Push { .. }
            })
        ));

        let cli = Cli::parse_from(["octoroute", "reload"]);
        assert!(matches!(cli.command, Some(Command::Reload)));

        let cli = Cli::parse_from(["octoroute", "check"]);
        assert!(matches!(cli.command, Some(Command::Check)));

        let cli = Cli::parse_from(["octoroute", "cooldown", "clear", "kimi"]);
        assert!(matches!(
            cli.command,
            Some(Command::Cooldown {
                action: CooldownCommand::Clear { .. }
            })
        ));

        let cli = Cli::parse_from([
            "octoroute",
            "usage",
            "--route",
            "strata-local",
            "--until",
            "2026-12-01T00:00:00Z",
        ]);
        assert!(matches!(cli.command, Some(Command::Usage { .. })));

        let cli = Cli::parse_from([
            "octoroute",
            "lease",
            "acquire",
            "--route",
            "hybrid-factory",
            "--protocol",
            "anthropic-messages",
            "--mode",
            "proxy",
        ]);
        assert!(matches!(
            cli.command,
            Some(Command::Lease {
                action: LeaseCommand::Acquire { .. }
            })
        ));
    }

    #[test]
    fn template_is_the_valid_v4_schema() {
        let template = generate_config_template();
        let config = FabricConfig::from_toml(template).expect("valid v4 template");

        assert!(template.contains("config_version = 4"));
        assert!(template.contains("[[server.clients]]"));
        assert!(template.contains("[[fabric.local_pools]]"));
        assert!(template.contains("[[fabric.providers]]"));
        assert!(template.contains("[[routing.routes]]"));
        assert!(template.contains("[[routing.routes.tiers]]"));
        assert!(template.contains("api_key_env = \"OCTOROUTE_API_KEY\""));
        assert!(template.contains("api_key_env = \"OPENROUTER_API_KEY\""));
        assert!(!template.contains("sk-or-"));
        assert_eq!(config.server.port, 8081);
        assert_eq!(config.default_model, "auto-route");
        assert_eq!(config.local_pools["workers"].members.len(), 3);
        assert_eq!(config.providers["openrouter"].model, "openrouter/auto");
    }
}
