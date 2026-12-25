//! Black-box acceptance tests of the in-memory tool sandbox fake
//! (`agents_core::testing_tool_sandbox`), which the tool loop's tests will
//! rely on. No Docker needed.

use std::time::Duration;

use agents_core::RunId;
use agents_core::sandbox::{
    DEFAULT_EXEC_MAX_OUTPUT_BYTES, ExecRequest, NetworkMode, SandboxError, Termination,
    ToolExecOutput, ToolSandbox, WORKSPACE_MOUNT,
};
use agents_core::testing::agent_spec;
use agents_core::testing_tool_sandbox::{FakeToolSandbox, StartedSession, output};

#[test]
fn exec_request_defaults_match_the_contract() {
    let req = ExecRequest::new(["ls", "-la"]);
    assert_eq!(req.argv, ["ls", "-la"]);
    assert_eq!(req.stdin, None);
    assert!(req.env.is_empty());
    assert_eq!(req.workdir, None);
    assert_eq!(req.workdir(), "/workspace");
    assert_eq!(WORKSPACE_MOUNT, "/workspace");
    assert_eq!(req.max_output_bytes, DEFAULT_EXEC_MAX_OUTPUT_BYTES);
    assert_eq!(DEFAULT_EXEC_MAX_OUTPUT_BYTES, 100 * 1024);

    let mut req = ExecRequest::shell("pwd");
    req.workdir = Some("/tmp".into());
    assert_eq!(req.workdir(), "/tmp");
}

/// The fake records the full request (env, workdir, cap, stdin) per run and
/// keeps sessions of different runs apart.
#[tokio::test]
async fn records_requests_per_run() {
    let fake = FakeToolSandbox::new();
    let a = agent_spec("fake-a");
    let b = agent_spec("fake-b");
    let (ra, rb) = (RunId::new(), RunId::new());
    let sa = fake.start(&a, ra, NetworkMode::None).await.unwrap();
    let sb = fake.start(&b, rb, NetworkMode::Egress).await.unwrap();

    let mut req = ExecRequest::shell("echo $X");
    req.env = vec![("X".into(), "1".into())];
    req.workdir = Some("/tmp".into());
    req.max_output_bytes = 10;
    req.stdin = Some(b"in".to_vec());
    sa.exec(req.clone(), Duration::from_secs(7)).await.unwrap();
    sb.exec(ExecRequest::new(["true"]), Duration::from_secs(1))
        .await
        .unwrap();

    let execs = fake.execs();
    assert_eq!(execs.len(), 2);
    assert_eq!(execs[0].run_id, ra);
    assert_eq!(execs[0].request, req);
    assert_eq!(execs[0].timeout, Duration::from_secs(7));
    assert_eq!(execs[1].run_id, rb);
    assert_eq!(
        fake.started(),
        vec![
            StartedSession {
                agent: a.id.clone(),
                run_id: ra,
                network: NetworkMode::None
            },
            StartedSession {
                agent: b.id.clone(),
                run_id: rb,
                network: NetworkMode::Egress
            },
        ]
    );
    assert_eq!(fake.live_sessions(), 2);
    sb.stop().await.unwrap();
    assert_eq!(fake.stopped(), vec![rb]);
    assert_eq!(fake.live_sessions(), 1);
    drop(sa);
    assert_eq!(fake.dropped_without_stop(), vec![ra]);
    assert_eq!(fake.live_sessions(), 0);
}

/// Scripted results (including errors and non-Exited terminations) are
/// returned in order; afterwards the default echoes stdin with exit 0.
#[tokio::test]
async fn scripted_results_in_order() {
    let fake = FakeToolSandbox::new();
    let timed_out = ToolExecOutput {
        exit_code: None,
        stdout: b"partial".to_vec(),
        stderr: Vec::new(),
        termination: Termination::TimedOut,
        truncated: true,
    };
    fake.push_exec(Ok(timed_out.clone()));
    fake.push_exec(Err(SandboxError::Other("engine gone".into())));
    fake.push_output(2, "two");
    let s = fake
        .start(&agent_spec("fake-a"), RunId::new(), NetworkMode::None)
        .await
        .unwrap();
    let t = Duration::from_secs(1);
    assert_eq!(s.exec(ExecRequest::shell("1"), t).await.unwrap(), timed_out);
    assert!(matches!(
        s.exec(ExecRequest::shell("2"), t).await,
        Err(SandboxError::Other(m)) if m == "engine gone"
    ));
    assert_eq!(
        s.exec(ExecRequest::shell("3"), t).await.unwrap(),
        output(2, b"two", b"")
    );
    let mut req = ExecRequest::new(["cat"]);
    req.stdin = Some(b"echo me".to_vec());
    let out = s.exec(req, t).await.unwrap();
    assert_eq!(out.stdout, b"echo me");
    assert_eq!(
        (out.exit_code, out.termination, out.truncated),
        (Some(0), Termination::Exited, false)
    );
    // An exec without stdin succeeds with empty output.
    let out = s.exec(ExecRequest::new(["true"]), t).await.unwrap();
    assert!(out.stdout.is_empty());
    s.stop().await.unwrap();
}

/// Clones share state; a failed start records no session.
#[tokio::test]
async fn clones_share_state_and_failed_start_is_not_recorded() {
    let fake = FakeToolSandbox::new();
    let clone = fake.clone();
    clone.fail_next_start(SandboxError::Unavailable("no engine".into()));
    let a = agent_spec("fake-a");
    assert!(matches!(
        fake.start(&a, RunId::new(), NetworkMode::None).await.err(),
        Some(SandboxError::Unavailable(_))
    ));
    assert!(fake.started().is_empty());
    assert_eq!(fake.live_sessions(), 0);

    let s = fake
        .start(&a, RunId::new(), NetworkMode::None)
        .await
        .unwrap();
    assert_eq!(clone.started().len(), 1);
    s.stop().await.unwrap();
    assert_eq!(clone.stopped().len(), 1);

    clone.set_unhealthy("down");
    assert!(matches!(
        fake.health_check().await,
        Err(SandboxError::Unavailable(m)) if m == "down"
    ));
}

/// `exec_delay` makes execs slow enough to exercise caller-side timeouts.
#[tokio::test]
async fn exec_delay_allows_timeout_tests() {
    let mut fake = FakeToolSandbox::new();
    fake.exec_delay = Some(Duration::from_secs(3));
    let s = fake
        .start(&agent_spec("fake-a"), RunId::new(), NetworkMode::None)
        .await
        .unwrap();
    let res = tokio::time::timeout(
        Duration::from_millis(200),
        s.exec(ExecRequest::new(["true"]), Duration::from_secs(60)),
    )
    .await;
    assert!(res.is_err(), "exec should still be delayed");
    s.stop().await.unwrap();
    assert_eq!(fake.live_sessions(), 0);
}
