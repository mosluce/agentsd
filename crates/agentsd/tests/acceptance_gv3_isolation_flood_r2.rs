//! Task 6.1 — isolation acceptance, round 2 (independent blind tester):
//! output flooding.
//!
//! A hostile agent of A writes hundreds of megabytes to stdout and stderr
//! (one line without a newline, then many short lines). The tool result
//! the model gets is capped and marked as truncated (spec agent-runtime:
//! "單一工具結果超過上限時 MUST 截斷並註明已截斷"), and the daemon, shared by
//! every tenant, does not buffer the flood: its peak memory grows by far
//! less than the flood (measured on Linux, where `/proc/self/status` has
//! `VmHWM`). B's run right after is unaffected.
//!
//! Its own test binary, so no other test's allocations count.

mod acc_gv3;
mod acc_mt5;

use acc_gv3::*;

/// Peak resident memory of this process in kB (Linux only).
fn vm_hwm_kb() -> Option<u64> {
    let s = std::fs::read_to_string("/proc/self/status").ok()?;
    s.lines()
        .find_map(|l| l.strip_prefix("VmHWM:"))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r2_output_flood_is_capped_and_not_buffered_by_the_daemon() {
    let Some(env) = start(EnvOpts::default()).await else {
        return;
    };
    let (a, b) = (env.d.a.clone(), env.d.b.clone());
    // Warm up (first container start, first model round trip).
    let warm = env.bash_via_bot(&b, "echo WARM").await;
    assert!(warm.contains("WARM"), "{warm}");
    let hwm_before = vm_hwm_kb();

    let flood = "head -c 120000000 /dev/zero | tr '\\0' 'A'; \
                 yes FLOODLINE | head -c 60000000; \
                 head -c 40000000 /dev/zero | tr '\\0' 'E' >&2; echo FLOOD-END";
    let started = std::time::Instant::now();
    let out = env.bash_via_bot(&a, flood).await;
    let took = started.elapsed();
    let limit = env.d.config.limits.tool_result_max_bytes;
    assert!(
        out.len() <= limit + 1024,
        "tool result of {} bytes with a limit of {limit}",
        out.len()
    );
    assert!(
        out.contains("truncated"),
        "the capped result is not marked as truncated: …{}",
        &out[out.len().saturating_sub(300)..]
    );
    if let (Some(before), Some(after)) = (hwm_before, vm_hwm_kb()) {
        let grown_mb = after.saturating_sub(before) / 1024;
        assert!(
            grown_mb < 64,
            "the daemon's peak memory grew by {grown_mb} MB during a 220 MB flood \
             (took {took:?})"
        );
    } else {
        eprintln!("no VmHWM on this platform: daemon memory not measured (took {took:?})");
    }

    // B right after: normal.
    let out_b = env.bash_via_bot(&b, "echo B-FINE; id -u").await;
    assert!(out_b.contains("B-FINE"), "{out_b}");
    assert!(!out_b.contains("truncated"), "{out_b}");
    // Every model request stays small.
    for r in env.d.request_json() {
        assert!(
            r.len() < limit * 3,
            "a model request of {} bytes after the flood",
            r.len()
        );
    }
    assert!(env.containers(None).is_empty(), "containers left");
}
