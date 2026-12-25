//! agentsd: self-hosted multi-agent platform daemon and admin CLI.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;

use chrono::NaiveDate;
use clap::{Parser, Subcommand};
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(name = "agentsd", version, about)]
struct Cli {
    /// Path to the configuration file.
    #[arg(
        long,
        short,
        global = true,
        default_value = "agents.toml",
        env = "AGENTS_CONFIG"
    )]
    config: PathBuf,
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the platform: Discord bot, scheduler, web server and agent runs.
    /// Secrets are read from the environment (see docs/configuration.md).
    /// With a subcommand, inspect a past run instead (operator only).
    Run {
        #[command(subcommand)]
        command: Option<RunCmd>,
    },
    /// Run the startup checks of `run` against a data directory (e.g. a
    /// copy of the production database) without side effects: no bot,
    /// LINE, Google or scheduler, no container created or removed, files
    /// written only inside --data-dir. Prints one line per check and exits
    /// 0 only when all pass (see docs/deployment.md).
    Preflight {
        /// Data directory to check (replaces the configuration's
        /// `data_dir`); must exist. Migrations are applied to its database.
        #[arg(long)]
        data_dir: PathBuf,
        /// After the checks pass, serve the web console and API on this
        /// loopback address (e.g. 127.0.0.1:8082) until SIGTERM / Ctrl-C;
        /// channels, scheduler and containers stay off.
        #[arg(long, value_parser = agentsd::preflight::parse_serve_addr)]
        serve: Option<SocketAddr>,
    },
    /// Receive inbound events for `agentsd run` ([ingress] mode =
    /// "external"): the Discord bots and the LINE webhook on [ingress]
    /// listen, saved in the database. Never migrates the database; needs no
    /// model credentials.
    Ingress,
    /// Create sign-up invites (operator only).
    Invite {
        #[command(subcommand)]
        command: InviteCmd,
    },
    /// Inspect and manage tenants (operator only). Changes reach a running
    /// daemon within seconds.
    Tenant {
        #[command(subcommand)]
        command: TenantCmd,
    },
    /// Inspect and manage billing accounts: the payers of tenants' platform
    /// usage, with the monthly quota, top-ups, concurrency and cycle anchor
    /// shared by the tenants they pay for (operator only). Every `<id>`
    /// accepts a billing account id or a tenant id (its payer).
    Billing {
        #[command(subcommand)]
        command: BillingCmd,
    },
    /// Print a tenant's model usage (calls, tokens, cost in USD) for a range
    /// of UTC dates, optionally for one of its agents.
    Usage {
        /// Tenant id (UUID), see `agentsd tenant list`.
        #[arg(long)]
        tenant: String,
        /// Agent slug or key within the tenant (default: all agents).
        #[arg(long)]
        agent: Option<String>,
        /// Only usage paid with this credential source: `platform` (counts
        /// toward the quota) or `tenant` (the workspace's own API key).
        /// Default: both, reported separately.
        #[arg(long, value_enum)]
        source: Option<SourceArg>,
        /// First day (UTC), `YYYY-MM-DD`.
        #[arg(long)]
        from: NaiveDate,
        /// Last day (UTC, inclusive), `YYYY-MM-DD`.
        #[arg(long)]
        to: NaiveDate,
    },
    /// Operator queries across all tenants.
    Admin {
        #[command(subcommand)]
        command: AdminCmd,
    },
    /// Look up a console account and reset its two-step verification
    /// (operator only).
    Account {
        #[command(subcommand)]
        command: AccountCmd,
    },
    /// Test accounts and console sessions for automated checks of a
    /// staging platform. Refused unless the configuration has `[testing]
    /// cli_sessions = true`; never enable that in production.
    Testing {
        #[command(subcommand)]
        command: TestingCmd,
    },
    /// Grant, revoke and list the platform operator role: operators get the
    /// console's operator area. Requires two-step verification.
    Operator {
        #[command(subcommand)]
        command: OperatorCmd,
    },
}

#[derive(Subcommand)]
enum OperatorCmd {
    /// Make an account a platform operator (it must have two-step
    /// verification on).
    Grant {
        #[command(flatten)]
        who: AccountSelector,
    },
    /// Take the platform operator role away from an account.
    Revoke {
        #[command(flatten)]
        who: AccountSelector,
    },
    /// List the platform operators.
    List,
}

/// Which account: exactly one of a Discord user id, a LINE user id or the
/// account id.
#[derive(clap::Args)]
#[group(required = true, multiple = false)]
struct AccountSelector {
    /// Discord user id of one of the account's sign-in methods.
    #[arg(long)]
    discord: Option<String>,
    /// LINE user id (`U…`) of one of the account's sign-in methods.
    #[arg(long)]
    line: Option<String>,
    /// The account id (see `agentsd account show`).
    #[arg(long)]
    account: Option<String>,
}

impl From<AccountSelector> for agentsd::account_cli::AccountRef {
    fn from(s: AccountSelector) -> Self {
        use agentsd::account_cli::AccountRef;
        match (s.discord, s.line, s.account) {
            (Some(id), _, _) => AccountRef::Discord(id),
            (_, Some(id), _) => AccountRef::Line(id),
            (_, _, Some(id)) => AccountRef::Account(id),
            // The argument group requires one of them.
            (None, None, None) => unreachable!("clap requires one selector"),
        }
    }
}

#[derive(Subcommand)]
enum TestingCmd {
    /// Create (or reuse) the test accounts and the test workspace and set
    /// its monthly quota. Prints `E2E_WORKSPACE=<id>`.
    Setup {
        /// Monthly quota of the test workspace, in USD.
        #[arg(long, default_value_t = agentsd::testing_cli::DEFAULT_TEST_QUOTA_USD)]
        quota_usd: f64,
    },
    /// Issue a console session for a test account (`t_…`). Prints
    /// `E2E_COOKIE_<ROLE>=<cookie>` and the test workspace id.
    Session {
        /// The test account, e.g. `t_e2e_owner`.
        #[arg(long = "as", value_name = "ACCOUNT")]
        who: String,
        /// Lifetime in seconds (default `[testing] session_ttl_secs`).
        #[arg(long)]
        ttl_secs: Option<u64>,
    },
    /// End every test account's console session.
    Revoke,
    /// Delete the test workspace and end every test session.
    Teardown,
}

#[derive(Subcommand)]
enum AccountCmd {
    /// Show an account: its id, name, sign-in methods and two-step
    /// verification state (never a secret or recovery code).
    Show {
        #[command(flatten)]
        who: AccountSelector,
    },
    /// Remove an account's two-step verification and end all of its console
    /// sessions, for someone who lost both their authenticator and their
    /// recovery codes. Confirm who is asking first (e.g. a message from a
    /// Discord or LINE account bound to it). Without --yes only shows what
    /// would be reset.
    #[command(name = "reset-2fa")]
    Reset2fa {
        #[command(flatten)]
        who: AccountSelector,
        /// Actually reset (otherwise a dry run).
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum RunCmd {
    /// Show one agent run: its record, a timeline from its trace (sizes,
    /// usage and timings of every model and tool call) and its usage
    /// totals from the usage records. Fails when the run id is unknown.
    Show {
        /// Run id (UUID), e.g. from the console's run list.
        run_id: String,
        /// Print one JSON object `{run, usage, trace, trace_status}`.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum AdminCmd {
    /// List security events (sign-ins, member and bot changes, rate limits,
    /// ...) of all tenants, newest first, including events without a tenant.
    SecurityEvents {
        /// How far back: `30m`, `24h`, `7d`, `2w` (default `24h`).
        #[arg(long)]
        since: Option<String>,
        /// Only events of this tenant (UUID).
        #[arg(long)]
        tenant: Option<String>,
        /// Only events of this kind, e.g. `login_failed`, `rate_limited`.
        #[arg(long)]
        kind: Option<String>,
        /// Only events from this client IP.
        #[arg(long)]
        ip: Option<String>,
        /// At most this many events (default 100).
        #[arg(long)]
        limit: Option<u32>,
        /// Print a JSON array instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// List the guilds the platform shared bot is in that no workspace has
    /// claimed (reads the bot token from DISCORD_BOT_TOKEN).
    SharedGuilds {
        /// List every guild the shared bot is in, with the claiming tenant.
        #[arg(long)]
        all: bool,
    },
    /// Make the platform shared bot leave an unclaimed guild (reads the bot
    /// token from DISCORD_BOT_TOKEN).
    SharedLeave {
        /// Discord guild (server) id.
        guild_id: String,
    },
    /// LINE push usage of every tenant for one UTC month, per tenant and
    /// agent (push requests, message objects, estimated recipients).
    LinePush {
        /// Month (UTC), `YYYY-MM` (default: the current month).
        #[arg(long)]
        month: Option<String>,
    },
}

/// `agentsd usage --source`.
#[derive(Clone, Copy, clap::ValueEnum)]
enum SourceArg {
    Platform,
    Tenant,
}

impl From<SourceArg> for agents_store::CredentialSource {
    fn from(s: SourceArg) -> Self {
        match s {
            SourceArg::Platform => Self::Platform,
            SourceArg::Tenant => Self::Tenant,
        }
    }
}

#[derive(Subcommand)]
enum InviteCmd {
    /// Create a single-use invite. The code is printed once and cannot be
    /// shown again (only its hash is stored).
    Create {
        /// Lifetime such as `30m`, `12h`, `7d`, `2w` (default: never expires).
        #[arg(long, allow_hyphen_values = true)]
        expires_in: Option<String>,
        /// Who the invite is for (at most 100 characters; shown in the
        /// console's operator area). Do not put personal data here.
        #[arg(long)]
        note: Option<String>,
    },
}

#[derive(Subcommand)]
enum BillingCmd {
    /// List every billing account with its cycle, spend, quota, top-up
    /// balance, concurrency and tenants.
    List,
    /// Show one billing account (by its id or a tenant id).
    Show { id: String },
    /// Set the account's monthly quota in USD (`default` clears the
    /// override).
    SetQuota {
        id: String,
        #[arg(allow_hyphen_values = true)]
        usd: String,
    },
    /// Set the account's concurrent-run limit (`default` clears the
    /// override).
    SetConcurrency {
        id: String,
        #[arg(allow_hyphen_values = true)]
        runs: String,
    },
    /// Set the cycle anchor day (1-31); the current cycle ends at the new
    /// day's next occurrence.
    SetAnchor { id: String, day: String },
    /// Add a top-up (or, negative, a correction) in USD with a note.
    Topup {
        id: String,
        #[arg(allow_hyphen_values = true)]
        usd: String,
        /// Why (order number, reason); required.
        #[arg(long)]
        note: String,
    },
    /// List the account's top-ups, corrections and settlements.
    Topups { id: String },
    /// Check the one-time billing upgrade: accounts paying for several
    /// tenants or with several owners, and top-up balances.
    VerifyUpgrade,
}

#[derive(Subcommand)]
enum TenantCmd {
    /// List all tenants with status, paying billing account, and that
    /// account's quota, top-up balance and concurrency limit.
    List,
    /// Suspend a tenant: its bot goes offline and its runs are cancelled.
    Suspend { id: String },
    /// Resume a suspended tenant.
    Resume { id: String },
    /// Set the monthly quota in USD of the tenant's billing account (e.g.
    /// `25`, `12.5`; `default` clears the override). Shared by every tenant
    /// the account pays for.
    SetQuota {
        id: String,
        #[arg(allow_hyphen_values = true)]
        usd: String,
    },
    /// Add a top-up in USD (never expires; used once the monthly quota is
    /// spent). A negative amount is a correction and cannot take the balance
    /// below 0. Do not put customer personal data in the note.
    Topup {
        id: String,
        #[arg(allow_hyphen_values = true)]
        usd: String,
        /// Why (order number, reason); required.
        #[arg(long)]
        note: String,
    },
    /// List the top-ups, corrections and settlements of the tenant's billing
    /// account with the current balance.
    Topups { id: String },
    /// Set the concurrent-run limit of the tenant's billing account
    /// (`default` clears the override).
    SetConcurrency {
        id: String,
        #[arg(allow_hyphen_values = true)]
        runs: String,
    },
}

/// The platform log filter: `RUST_LOG` or `info`.
fn log_filter() -> EnvFilter {
    EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info"))
        // aws-config logs the AWS access key id at INFO when it loads profile
        // credentials; keep credential details out of the platform log
        // regardless of RUST_LOG.
        .add_directive("aws_config=warn".parse().expect("static directive"))
}

/// The log of the long-running commands (`run`, `ingress`).
fn init_daemon_logging() {
    tracing_subscriber::fmt()
        .with_env_filter(log_filter())
        .init();
}

#[tokio::main]
async fn main() -> anyhow::Result<ExitCode> {
    let cli = Cli::parse();
    match cli.command {
        Cmd::Preflight { data_dir, serve } => {
            // The report goes to stdout; the log (warnings) to stderr.
            tracing_subscriber::fmt()
                .with_env_filter(log_filter())
                .with_writer(std::io::stderr)
                .init();
            let args = agentsd::preflight::PreflightArgs {
                config: cli.config,
                data_dir,
                serve,
            };
            let mut stdout = std::io::stdout();
            let ok =
                agentsd::preflight::preflight(&args, &mut stdout, agentsd::app::shutdown_signal())
                    .await;
            Ok(if ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            })
        }
        Cmd::Run {
            command: Some(RunCmd::Show { run_id, json }),
        } => {
            let out =
                agentsd::run_show::run_show(&cli.config, &run_id, json, chrono::Utc::now()).await?;
            print!("{out}");
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Run { command: None } => {
            init_daemon_logging();
            agentsd::app::run(&cli.config).await?;
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Ingress => {
            init_daemon_logging();
            agentsd::ingress::run(&cli.config).await?;
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Invite {
            command: InviteCmd::Create { expires_in, note },
        } => {
            let out = agentsd::admin::invite_create(
                &cli.config,
                expires_in.as_deref(),
                note.as_deref(),
                chrono::Utc::now(),
            )
            .await?;
            print!("{out}");
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Tenant { command } => {
            let out = match command {
                TenantCmd::List => agentsd::admin::tenant_list(&cli.config).await?,
                TenantCmd::Suspend { id } => {
                    agentsd::admin::tenant_set_suspended(&cli.config, &id, true).await?
                }
                TenantCmd::Resume { id } => {
                    agentsd::admin::tenant_set_suspended(&cli.config, &id, false).await?
                }
                TenantCmd::SetQuota { id, usd } => {
                    agentsd::admin::tenant_set_quota(&cli.config, &id, &usd).await?
                }
                TenantCmd::Topup { id, usd, note } => {
                    agentsd::admin::tenant_topup(&cli.config, &id, &usd, &note).await?
                }
                TenantCmd::Topups { id } => agentsd::admin::tenant_topups(&cli.config, &id).await?,
                TenantCmd::SetConcurrency { id, runs } => {
                    agentsd::admin::tenant_set_concurrency(&cli.config, &id, &runs).await?
                }
            };
            print!("{out}");
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Billing { command } => {
            let now = chrono::Utc::now();
            let default_quota = agentsd::admin::default_quota_micros(&cli.config);
            let out = match command {
                BillingCmd::List => {
                    agentsd::admin::billing_list(&cli.config, default_quota, now).await?
                }
                BillingCmd::Show { id } => {
                    agentsd::admin::billing_show(&cli.config, &id, default_quota, now).await?
                }
                BillingCmd::SetQuota { id, usd } => {
                    agentsd::admin::billing_set_quota(&cli.config, &id, &usd).await?
                }
                BillingCmd::SetConcurrency { id, runs } => {
                    agentsd::admin::billing_set_concurrency(&cli.config, &id, &runs).await?
                }
                BillingCmd::SetAnchor { id, day } => {
                    agentsd::admin::billing_set_anchor(&cli.config, &id, &day, now).await?
                }
                BillingCmd::Topup { id, usd, note } => {
                    agentsd::admin::billing_topup(&cli.config, &id, &usd, &note).await?
                }
                BillingCmd::Topups { id } => {
                    agentsd::admin::billing_topups(&cli.config, &id).await?
                }
                BillingCmd::VerifyUpgrade => {
                    agentsd::admin::billing_verify_upgrade(&cli.config).await?
                }
            };
            print!("{out}");
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Usage {
            tenant,
            agent,
            source,
            from,
            to,
        } => {
            let report = agentsd::admin::usage_report(
                &cli.config,
                &tenant,
                agent.as_deref(),
                source.map(Into::into),
                from,
                to,
            )
            .await?;
            print!("{report}");
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Admin {
            command:
                AdminCmd::SecurityEvents {
                    since,
                    tenant,
                    kind,
                    ip,
                    limit,
                    json,
                },
        } => {
            let args = agentsd::admin::SecurityEventsArgs {
                since,
                tenant,
                kind,
                ip,
                limit,
                json,
            };
            let out =
                agentsd::admin::security_events(&cli.config, &args, chrono::Utc::now()).await?;
            print!("{out}");
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Admin {
            command: AdminCmd::SharedGuilds { all },
        } => {
            let token = agentsd::admin::shared_bot_token_from_env()?;
            let rest = agents_channel_discord::DiscordRest::new();
            let out = agentsd::admin::shared_guilds(&cli.config, &token, &rest, all).await?;
            print!("{out}");
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Admin {
            command: AdminCmd::LinePush { month },
        } => {
            let out =
                agentsd::admin::line_push_report(&cli.config, month.as_deref(), chrono::Utc::now())
                    .await?;
            print!("{out}");
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Operator { command } => {
            let now = chrono::Utc::now();
            let out = match command {
                OperatorCmd::Grant { who } => {
                    agentsd::account_cli::operator_grant(&cli.config, &who.into(), now).await?
                }
                OperatorCmd::Revoke { who } => {
                    agentsd::account_cli::operator_revoke(&cli.config, &who.into(), now).await?
                }
                OperatorCmd::List => agentsd::account_cli::operator_list(&cli.config).await?,
            };
            print!("{out}");
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Testing { command } => {
            let now = chrono::Utc::now();
            let out = match command {
                TestingCmd::Setup { quota_usd } => {
                    agentsd::testing_cli::setup(&cli.config, quota_usd).await?
                }
                TestingCmd::Session { who, ttl_secs } => {
                    agentsd::testing_cli::session(&cli.config, &who, ttl_secs, now).await?
                }
                TestingCmd::Revoke => agentsd::testing_cli::revoke(&cli.config, now).await?,
                TestingCmd::Teardown => agentsd::testing_cli::teardown(&cli.config, now).await?,
            };
            print!("{out}");
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Account { command } => {
            let now = chrono::Utc::now();
            let out = match command {
                AccountCmd::Show { who } => {
                    agentsd::account_cli::account_show(&cli.config, &who.into(), now).await?
                }
                AccountCmd::Reset2fa { who, yes } => {
                    agentsd::account_cli::account_reset_2fa(&cli.config, &who.into(), yes, now)
                        .await?
                }
            };
            print!("{out}");
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Admin {
            command: AdminCmd::SharedLeave { guild_id },
        } => {
            let token = agentsd::admin::shared_bot_token_from_env()?;
            let rest = agents_channel_discord::DiscordRest::new();
            let out = agentsd::admin::shared_leave(&cli.config, &token, &rest, &guild_id).await?;
            print!("{out}");
            Ok(ExitCode::SUCCESS)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_testing_session_needs_an_account() {
        assert!(Cli::try_parse_from(["agentsd", "testing", "session"]).is_err());
        let cli =
            Cli::try_parse_from(["agentsd", "testing", "session", "--as", "t_e2e_owner"]).unwrap();
        match cli.command {
            Cmd::Testing {
                command: TestingCmd::Session { who, ttl_secs },
            } => {
                assert_eq!(who, "t_e2e_owner");
                assert_eq!(ttl_secs, None);
            }
            _ => panic!("wrong command"),
        }
    }

    #[test]
    fn cli_account_needs_exactly_one_selector() {
        let cli = Cli::try_parse_from(["agentsd", "account", "reset-2fa", "--line", "U1", "--yes"])
            .unwrap();
        match cli.command {
            Cmd::Account {
                command: AccountCmd::Reset2fa { who, yes },
            } => {
                assert!(yes);
                assert_eq!(
                    agentsd::account_cli::AccountRef::from(who),
                    agentsd::account_cli::AccountRef::Line("U1".into())
                );
            }
            _ => panic!("expected account reset-2fa"),
        }
        assert!(Cli::try_parse_from(["agentsd", "account", "show"]).is_err());
        assert!(
            Cli::try_parse_from([
                "agentsd",
                "account",
                "show",
                "--discord",
                "1",
                "--line",
                "U1"
            ])
            .is_err()
        );
    }

    #[test]
    fn cli_parses_ingress() {
        let cli = Cli::try_parse_from(["agentsd", "--config", "x.toml", "ingress"]).unwrap();
        assert!(matches!(cli.command, Cmd::Ingress));
        assert_eq!(cli.config, PathBuf::from("x.toml"));
    }

    #[test]
    fn cli_parses_line_push() {
        let cli =
            Cli::try_parse_from(["agentsd", "admin", "line-push", "--month", "2026-11"]).unwrap();
        match cli.command {
            Cmd::Admin {
                command: AdminCmd::LinePush { month },
            } => assert_eq!(month.as_deref(), Some("2026-11")),
            _ => panic!("expected admin line-push"),
        }
        let cli = Cli::try_parse_from(["agentsd", "admin", "line-push"]).unwrap();
        assert!(matches!(
            cli.command,
            Cmd::Admin {
                command: AdminCmd::LinePush { month: None }
            }
        ));
    }

    #[test]
    fn cli_parses_run() {
        let cli = Cli::try_parse_from(["agentsd", "--config", "x.toml", "run"]).unwrap();
        assert!(matches!(cli.command, Cmd::Run { command: None }));
        assert_eq!(cli.config, PathBuf::from("x.toml"));
    }

    #[test]
    fn cli_parses_run_show() {
        let cli = Cli::try_parse_from(["agentsd", "run", "show", "abc", "--json"]).unwrap();
        match cli.command {
            Cmd::Run {
                command: Some(RunCmd::Show { run_id, json }),
            } => {
                assert_eq!(run_id, "abc");
                assert!(json);
            }
            _ => panic!("expected run show"),
        }
        assert!(Cli::try_parse_from(["agentsd", "run", "show"]).is_err());
    }

    #[test]
    fn cli_parses_usage() {
        let cli = Cli::try_parse_from([
            "agentsd",
            "usage",
            "--tenant",
            "t",
            "--agent",
            "ops",
            "--from",
            "2026-11-01",
            "--to",
            "2026-11-30",
        ])
        .unwrap();
        match cli.command {
            Cmd::Usage {
                agent, from, to, ..
            } => {
                assert_eq!(agent.as_deref(), Some("ops"));
                assert_eq!(from.to_string(), "2026-11-01");
                assert_eq!(to.to_string(), "2026-11-30");
            }
            _ => panic!("expected usage"),
        }
        let bad = Cli::try_parse_from([
            "agentsd",
            "usage",
            "--tenant",
            "t",
            "--from",
            "11/01",
            "--to",
            "2026-11-30",
        ]);
        assert!(bad.is_err());
    }

    #[test]
    fn cli_parses_usage_source() {
        let base = [
            "agentsd",
            "usage",
            "--tenant",
            "t",
            "--from",
            "2026-11-01",
            "--to",
            "2026-11-30",
        ];
        for (raw, want) in [
            ("platform", agents_store::CredentialSource::Platform),
            ("tenant", agents_store::CredentialSource::Tenant),
        ] {
            let mut args = base.to_vec();
            args.extend(["--source", raw]);
            match Cli::try_parse_from(args).unwrap().command {
                Cmd::Usage { source, .. } => {
                    assert_eq!(source.map(Into::into), Some(want));
                }
                _ => panic!("expected usage"),
            }
        }
        let mut args = base.to_vec();
        args.extend(["--source", "both"]);
        assert!(Cli::try_parse_from(args).is_err());
    }

    #[test]
    fn cli_parses_admin_security_events() {
        let cli = Cli::try_parse_from([
            "agentsd",
            "admin",
            "security-events",
            "--since",
            "7d",
            "--kind",
            "login_failed",
            "--ip",
            "198.51.100.7",
            "--limit",
            "5",
            "--json",
        ])
        .unwrap();
        match cli.command {
            Cmd::Admin {
                command:
                    AdminCmd::SecurityEvents {
                        since,
                        tenant,
                        kind,
                        ip,
                        limit,
                        json,
                    },
            } => {
                assert_eq!(since.as_deref(), Some("7d"));
                assert_eq!(tenant, None);
                assert_eq!(kind.as_deref(), Some("login_failed"));
                assert_eq!(ip.as_deref(), Some("198.51.100.7"));
                assert_eq!(limit, Some(5));
                assert!(json);
            }
            _ => panic!("expected admin security-events"),
        }
        assert!(
            Cli::try_parse_from(["agentsd", "admin", "security-events", "--limit", "x"]).is_err()
        );
    }

    #[test]
    fn cli_parses_admin_shared_bot_commands() {
        let cli = Cli::try_parse_from(["agentsd", "admin", "shared-guilds", "--all"]).unwrap();
        assert!(matches!(
            cli.command,
            Cmd::Admin {
                command: AdminCmd::SharedGuilds { all: true }
            }
        ));
        let cli = Cli::try_parse_from(["agentsd", "admin", "shared-leave", "123"]).unwrap();
        match cli.command {
            Cmd::Admin {
                command: AdminCmd::SharedLeave { guild_id },
            } => assert_eq!(guild_id, "123"),
            _ => panic!("expected admin shared-leave"),
        }
        assert!(Cli::try_parse_from(["agentsd", "admin", "shared-leave"]).is_err());
    }

    #[test]
    fn cli_parses_preflight() {
        let cli = Cli::try_parse_from([
            "agentsd",
            "--config",
            "x.toml",
            "preflight",
            "--data-dir",
            "/tmp/snap",
        ])
        .unwrap();
        assert_eq!(cli.config, PathBuf::from("x.toml"));
        match cli.command {
            Cmd::Preflight { data_dir, serve } => {
                assert_eq!(data_dir, PathBuf::from("/tmp/snap"));
                assert_eq!(serve, None);
            }
            _ => panic!("expected preflight"),
        }
        let cli = Cli::try_parse_from([
            "agentsd",
            "preflight",
            "--data-dir",
            "d",
            "--serve",
            "127.0.0.1:8081",
        ])
        .unwrap();
        match cli.command {
            Cmd::Preflight { serve, .. } => {
                assert_eq!(serve, Some("127.0.0.1:8081".parse().unwrap()));
            }
            _ => panic!("expected preflight"),
        }
        // --data-dir is required.
        assert!(Cli::try_parse_from(["agentsd", "preflight"]).is_err());
    }

    #[test]
    fn cli_rejects_a_non_loopback_preflight_serve_address() {
        for bad in [
            "0.0.0.0:8081",
            "[::]:8081",
            "10.0.0.5:8081",
            "localhost:8081",
        ] {
            let err =
                Cli::try_parse_from(["agentsd", "preflight", "--data-dir", "d", "--serve", bad])
                    .err()
                    .unwrap_or_else(|| panic!("{bad} accepted"));
            assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation, "{bad}");
        }
    }

    #[test]
    fn removed_cli_login_subcommand_is_rejected() {
        assert!(Cli::try_parse_from(["agentsd", "login", "ops"]).is_err());
    }
}
