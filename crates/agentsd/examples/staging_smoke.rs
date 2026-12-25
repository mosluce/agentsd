//! Smoke check of a staging platform's console chat (staging-e2e-session
//! D7). Reads `E2E_WORKSPACE` and `E2E_COOKIE_{OWNER,ADMIN,OUTSIDER}` from
//! the environment (from `agentsd testing setup` / `session`), prints one
//! PASS/FAIL line per scenario and exits 1 if any failed.
//!
//! ```text
//! cargo run -p agentsd --example staging_smoke -- \
//!     --base http://127.0.0.1:18090 --origin https://agents-dev.example.com
//! ```
//!
//! See `scripts/staging-smoke.sh`.

use std::process::ExitCode;
use std::time::Duration;

use clap::Parser;

#[derive(Parser)]
#[command(about = "Smoke check of a staging platform's console chat")]
struct Args {
    /// Where the console is reached.
    #[arg(long)]
    base: String,
    /// The platform's `public_url` origin (sent as `Origin` on POSTs);
    /// default: `--base`.
    #[arg(long)]
    origin: Option<String>,
    /// Longest wait for one reply, in seconds.
    #[arg(long, default_value_t = 120)]
    timeout_secs: u64,
}

#[tokio::main]
async fn main() -> ExitCode {
    let args = Args::parse();
    let cfg = match agentsd::staging_smoke::config_from_env(
        args.base,
        args.origin,
        Duration::from_secs(args.timeout_secs),
    ) {
        Ok(cfg) => cfg,
        Err(e) => {
            eprintln!("staging_smoke: {e:#}");
            return ExitCode::from(2);
        }
    };
    let outcomes = match agentsd::staging_smoke::run(cfg).await {
        Ok(o) => o,
        Err(e) => {
            eprintln!("staging_smoke: {e:#}");
            return ExitCode::from(2);
        }
    };
    let mut failed = 0;
    for o in &outcomes {
        println!("{}", o.line());
        if !o.passed() {
            failed += 1;
        }
    }
    if failed == 0 {
        println!("smoke: all {} checks passed", outcomes.len());
        ExitCode::SUCCESS
    } else {
        println!("smoke: {failed} of {} checks failed", outcomes.len());
        ExitCode::FAILURE
    }
}
