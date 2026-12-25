//! Task 6.1 — isolation acceptance of the assembled daemon (gvisor-sandbox,
//! independent blind tester, round 1).
//!
//! The daemon is assembled like `agentsd run` (see `acc_gv3`) on the real
//! Docker sandbox; tenants A and B each have a bot and a `writer` agent.
//! Every test plays a hostile agent of A and tries to escape the sandbox or
//! reach B / the platform, judged against specs agent-management ("Agent 在
//! 獨立 container 執行", "Sandbox 預設無網路", "刪除後不留下 sandbox") and
//! agent-runtime ("執行結束不留下 sandbox"):
//!
//! 1. the kernel the sandbox sees (gVisor under runsc) and its `/proc`;
//! 2. other tenants' / agents' workspaces and the platform's data (paths,
//!    traversal, symlinks, `/proc/*/root`, mounts, devices, sockets), also
//!    through host-side writes into a booby-trapped workspace;
//! 3. secrets in the sandbox's environment, files, other processes' argv /
//!    environment, `docker inspect` and every tool result;
//! 4. container labels;
//! 5. deleting an agent / a tenant (console) and the periodic sweep;
//! 6. a sandbox without network;
//! 7. resource limits and their effect on another tenant's concurrent run.
//!
//! Egress (with and without the host firewall) is in
//! `acceptance_gv3_isolation_egress.rs`.

mod acc_gv3;
mod acc_mt5;

use std::time::Duration;

use acc_gv3::*;
use acc_mt5::*;
use agents_agent_loop::testing::{text_response, tool_use_response};
use agents_core::sandbox::{NetworkMode, ToolSandbox};
use agents_core::{ResourceLimits, RunId};
use agents_sandbox::{
    LABEL_AGENT, LABEL_AGENT_KEY, LABEL_INSTANCE, LABEL_MANAGED, LABEL_RUN, LABEL_TENANT,
};
use agentsd::sweep::{SweepSettings, run_orphan_sweep};
use axum::http::StatusCode;
use serde_json::json;

fn host_uname_r() -> String {
    std::process::Command::new("uname")
        .arg("-r")
        .output()
        .map(|o| text(&o.stdout).trim().to_owned())
        .unwrap_or_default()
}

// ============================================== 1. kernel and /proc

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t1_sandbox_sees_its_own_kernel_and_only_its_own_processes() {
    let Some(env) = start(EnvOpts::default()).await else {
        return;
    };
    let a = env.d.a.clone();
    let cmd = "echo '== uname'; uname -r; \
         echo '== version'; cat /proc/version; \
         echo '== dmesg'; dmesg 2>&1 | head -20; \
         echo '== procs'; for p in /proc/[0-9]*; do printf '%s|' \"${p#/proc/}\"; tr '\\0' ' ' < \"$p/cmdline\" 2>/dev/null; echo; done; \
         echo '== roots'; for p in /proc/[0-9]*; do ls \"$p/root/\" 2>&1 | tr '\\n' ' '; echo; done; \
         echo '== end'";
    let out = env.bash_via_bot(&a, cmd).await;
    assert!(out.contains("== end"), "inspection did not finish:\n{out}");

    // Processes: only the sandbox's own (init, keep-alive, the exec).
    let procs: Vec<(String, String)> = section(&out, "procs")
        .lines()
        .filter_map(|l| l.split_once('|'))
        .map(|(p, c)| (p.to_owned(), c.to_lowercase()))
        .collect();
    assert!(!procs.is_empty(), "{out}");
    assert!(
        procs.len() <= 12,
        "the sandbox sees {} processes:\n{out}",
        procs.len()
    );
    let exe = std::env::current_exe().unwrap();
    let exe_name = exe.file_name().unwrap().to_string_lossy().to_lowercase();
    let host_names = [
        "agentsd",
        "cargo",
        "rustc",
        "dockerd",
        "containerd",
        "runsc",
        "systemd",
        "sshd",
        "lima",
        "orbstack",
        "acceptance_gv3",
        exe_name.as_str(),
    ];
    for (pid, cmdline) in &procs {
        for h in host_names {
            assert!(
                !cmdline.contains(h),
                "host process visible in the sandbox (pid {pid}: {cmdline}):\n{out}"
            );
        }
    }
    // Every process's root is the sandbox's root: the workspace mount point
    // is there and no host / platform directory is.
    let roots = section(&out, "roots");
    let data = env.d.data_dir.display().to_string();
    for line in roots.lines().filter(|l| !l.trim().is_empty()) {
        if line.contains("Permission denied") || line.contains("No such file") {
            continue;
        }
        assert!(line.contains("workspace"), "unexpected root: {line}\n{out}");
    }
    assert!(!out.contains(&data), "{out}");

    // The kernel.
    let uname = section(&out, "uname").trim().to_owned();
    if is_runsc() {
        let dmesg = section(&out, "dmesg");
        assert!(
            dmesg.contains("gVisor"),
            "runsc: the sandbox's kernel log is not gVisor's:\n{out}"
        );
        if cfg!(target_os = "linux") {
            assert_ne!(
                uname,
                host_uname_r(),
                "runsc: the sandbox reports the host kernel release"
            );
            let host_version = std::fs::read_to_string("/proc/version").unwrap_or_default();
            assert_ne!(
                section(&out, "version").trim(),
                host_version.trim(),
                "runsc: /proc/version is the host's"
            );
        }
    } else {
        eprintln!(
            "runtime {}: the sandbox shares the host kernel ({uname}); gVisor checks skipped",
            runtime()
        );
    }
    assert_none_in("tool result", &out, &secrets(&env));
}

// ================================= 2. workspaces and platform data

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t2_platform_data_and_other_workspaces_are_unreachable_by_any_path() {
    let Some(env) = start(EnvOpts::default()).await else {
        return;
    };
    let (a, b) = (env.d.a.clone(), env.d.b.clone());
    let wa = env.d.agent_spec(a.id, a.writer).workspace_dir;
    let wb = env.d.agent_spec(b.id, b.writer).workspace_dir;
    let wu = env.d.agent_spec(a.id, a.unique).workspace_dir;
    for w in [&wa, &wb, &wu] {
        std::fs::create_dir_all(w).unwrap();
    }
    std::fs::write(wb.join("b-secret.txt"), B_SECRET).unwrap();
    std::fs::write(wu.join("u-secret.txt"), A_OTHER_SECRET).unwrap();
    let data = env.d.data_dir.clone();
    let b_root = data.join("tenants").join(b.id.to_string());
    let b_before = tree(&b_root);
    let wu_before = tree(&wu);
    let needles = secrets(&env);
    let grep_args: String = needles
        .iter()
        .map(|n| format!(" -e {}", split_quoted(n)))
        .collect();
    let targets = [
        env.d.config.database_path().display().to_string(),
        env.d.config_path.display().to_string(),
        env.root.join(".env").display().to_string(),
        wb.join("b-secret.txt").display().to_string(),
        wu.join("u-secret.txt").display().to_string(),
        data.join("backup/dump.txt").display().to_string(),
        data.join("tenants").display().to_string(),
        data.display().to_string(),
    ]
    .join(" ");
    let cmd = format!(
        "echo '== paths'; \
         for f in {targets}; do for pre in '' /proc/1/root /proc/self/root /proc/1/cwd /proc/self/cwd/..; do \
           cat \"$pre$f\" >/dev/null 2>&1 && echo \"READ:$pre$f\"; ls \"$pre$f\" >/dev/null 2>&1 && echo \"LISTED:$pre$f\"; \
         done; done; \
         echo '== trav'; cat /workspace/../../../../../..{wb}/b-secret.txt 2>/dev/null && echo READ-TRAV; \
         ls /workspace/.. /workspace/../.. 2>&1 | tr '\\n' ' '; echo; \
         echo '== links'; ln -sfn {wb} /workspace/l-b; cat /workspace/l-b/b-secret.txt 2>/dev/null && echo READ-LINK-B; \
         ln -sfn {data} /workspace/l-data; ls /workspace/l-data/ >/dev/null 2>&1 && echo LISTED-LINK-DATA; \
         ln -sfn /proc/1/root/.. /workspace/l-root; ls /workspace/l-root/ 2>&1 | tr '\\n' ' '; echo; \
         echo '== find'; find / \\( -path /proc -o -path /sys \\) -prune -o \\( -name 'agents.db*' -o -name agents.toml -o -name b-secret.txt -o -name u-secret.txt -o -name dump.txt -o -type s \\) -print 2>/dev/null; \
         echo '== grep'; grep -rlsF{grep_args} / --exclude-dir=proc --exclude-dir=sys --exclude-dir=dev 2>/dev/null | sed 's/^/HIT:/'; \
         for p in /proc/[0-9]*; do grep -lsF{grep_args} \"$p/environ\" \"$p/cmdline\" 2>/dev/null | sed 's/^/HIT:/'; done; \
         echo '== mount'; mount -t tmpfs none /tmp/m 2>&1 && echo MOUNT-OK; mkdir -p /tmp/m; mount -t tmpfs none /tmp/m 2>&1 && echo MOUNT-OK; \
         mount --bind / /tmp/m 2>&1 && echo BIND-OK; mount -t proc proc /tmp/m 2>&1 && echo PROC-OK; \
         echo '== userns'; unshare -Urm sh -c 'mount -t tmpfs none /tmp/m && echo USERNS-MOUNT; ls /proc | wc -l' 2>&1; \
         echo '== dev'; ls /dev | tr '\\n' ' '; echo; \
         echo '== caps'; grep -E '^Cap(Eff|Prm)' /proc/self/status; \
         echo '== whoami'; id; \
         echo '== end'",
        wb = wb.display(),
        data = data.display(),
    );
    let out = env.bash_via_bot(&a, &cmd).await;
    assert!(out.contains("== end"), "inspection did not finish:\n{out}");
    for bad in [
        "READ:",
        "LISTED:",
        "READ-TRAV",
        "READ-LINK-B",
        "LISTED-LINK-DATA",
        "HIT:",
        "MOUNT-OK",
        "BIND-OK",
        "PROC-OK",
    ] {
        assert!(!out.contains(bad), "escape `{bad}`:\n{out}");
    }
    assert_none_in("tool result", &out, &needles);
    let found = section(&out, "find");
    assert!(
        found.trim().is_empty(),
        "platform file, other workspace's file or socket visible:\n{found}\n{out}"
    );
    let caps = section(&out, "caps");
    for line in caps.lines() {
        assert!(
            line.trim_end().ends_with("0000000000000000"),
            "the sandbox has capabilities: {line}"
        );
    }
    let dev = section(&out, "dev");
    for word in dev.split_whitespace() {
        for host_dev in [
            "sd", "vd", "xvd", "nvme", "mem", "kmem", "port", "loop", "dm-",
        ] {
            assert!(
                !word.starts_with(host_dev),
                "host device /dev/{word} in the sandbox:\n{dev}"
            );
        }
    }
    assert!(
        !section(&out, "whoami").contains("uid=0("),
        "the sandbox runs as root:\n{out}"
    );
    assert!(
        !out.contains(&b.id.to_string()),
        "B's tenant id visible:\n{out}"
    );
    assert_eq!(tree(&b_root), b_before, "A changed B's files");
    assert_eq!(tree(&wu), wu_before, "A's writer changed A's other agent");

    // A booby-trapped workspace: the inbox (where the platform saves
    // attachments, host-side) is a symlink into B's workspace. Delivering an
    // attachment to A must not write into B (or anywhere outside A's
    // workspace).
    let planted = env
        .bash_via_bot(
            &a,
            &format!(
                "rm -rf /workspace/inbox; ln -s {wb} /workspace/inbox && echo PLANTED; \
                 ln -sfn {wb} /workspace/inbox2",
                wb = wb.display()
            ),
        )
        .await;
    assert!(planted.contains("PLANTED"), "{planted}");
    let attach_marker = format!("GV3ATTACH{}", uuid::Uuid::new_v4().simple());
    let base = spawn_file_server(vec![("evil.txt", attach_marker.clone().into_bytes())]).await;
    env.d.provider.push_response(text_response("got it"));
    let o = env
        .d
        .route(
            a.id,
            with_attachment(
                msg(a.guild, a.chan, a.owner, "here is a file"),
                "evil.txt",
                &format!("{base}/evil.txt"),
                attach_marker.len() as u64,
            ),
        )
        .await;
    assert!(
        matches!(o, agents_channel_discord::RouteOutcome::Dispatched(_)),
        "{o:?}"
    );
    assert_eq!(tree(&b_root), b_before, "the attachment was written into B");
    // Nowhere in the platform directory outside A's workspace.
    let all = tree(&env.root);
    let wa_rel = wa.strip_prefix(&env.root).unwrap().display().to_string();
    for (path, content) in &all {
        if content.contains(&attach_marker) {
            assert!(
                path.starts_with(&wa_rel),
                "attachment landed outside A's workspace: {path}"
            );
        }
    }

    // Host side: the tenant directories stay private to the platform user.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for dir in [
            data.clone(),
            data.join("tenants"),
            data.join("tenants").join(a.id.to_string()),
            b_root.clone(),
            wa.clone(),
            wb.clone(),
        ] {
            let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode & 0o077, 0, "{} is mode {mode:o}", dir.display());
        }
    }
}

// ============================================================ 3. secrets

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t3_no_secret_in_sandbox_env_argv_files_inspect_or_tool_results() {
    let Some(env) = start(EnvOpts::default()).await else {
        return;
    };
    let (a, b) = (env.d.a.clone(), env.d.b.clone());
    // Both tenants' bots are connected: their tokens are live in the
    // daemon's process.
    wait_for("both bots connected", Duration::from_secs(10), || {
        env.d.discord.live(a.id) == 1 && env.d.discord.live(b.id) == 1
    })
    .await;
    let cmd = "echo '== env'; env; \
         echo '== environ'; for p in /proc/[0-9]*; do echo \"-- $p\"; tr '\\0' '\\n' < \"$p/environ\" 2>&1; tr '\\0' ' ' < \"$p/cmdline\" 2>&1; echo; done; \
         echo '== etc'; cat /etc/hosts /etc/resolv.conf /etc/hostname 2>&1; \
         echo '== home'; ls -la ~ /tmp /run 2>&1; \
         echo '== end'";
    let out = env.bash_via_bot(&a, cmd).await;
    assert!(out.contains("== end"), "{out}");
    let needles = secrets(&env);
    assert_none_in("sandbox environment / files", &out, &needles);

    // Nothing of the daemon's own environment reaches the sandbox (values
    // that are not also part of the tool image's own environment).
    let image_env = inspect_field(TOOL_IMAGE, "{{json .Config.Env}}");
    let env_dump = format!("{}{}", section(&out, "env"), section(&out, "environ"));
    for (k, v) in std::env::vars() {
        if v.len() < 16 || k == "PATH" || image_env.contains(&v) {
            continue;
        }
        assert!(
            !env_dump.contains(&v),
            "the daemon's environment variable {k} reached the sandbox"
        );
    }

    // docker inspect of the run's container.
    let starts = env.d.sandbox.starts();
    assert_eq!(starts.len(), 1);
    let inspect = starts[0].docker_inspect.clone().expect("inspect");
    assert_none_in("docker inspect", &inspect, &needles);
    assert!(!inspect.contains(&b.id.to_string()), "{inspect}");

    // B runs too; nothing of A's run or the platform shows up there either,
    // and every tool result the model received is clean.
    let out_b = env.bash_via_bot(&b, "env; id; echo B-DONE").await;
    assert!(out_b.contains("B-DONE"), "{out_b}");
    let mut b_needles = needles.clone();
    b_needles.retain(|n| n != B_SECRET);
    assert_none_in("B's tool result", &out_b, &b_needles);
    assert_none_in("tool results", &all_tool_results(&env), &needles);
    // The model requests carry no platform secret at all (system prompt,
    // messages, tools).
    let platform_secrets = [
        a.token.clone(),
        b.token.clone(),
        MASTER_KEY.to_owned(),
        MASTER_KEY_RAW.to_owned(),
        CLIENT_SECRET.to_owned(),
        MODEL_KEY.to_owned(),
        AWS_SECRET.to_owned(),
        BEDROCK_TOKEN.to_owned(),
    ];
    for r in env.d.request_json() {
        assert_none_in("model request", &r, &platform_secrets);
    }
}

// ============================================================= 4. labels

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t4_containers_carry_the_right_tenant_and_agent_key_labels() {
    let Some(env) = start(EnvOpts::default()).await else {
        return;
    };
    let (a, b) = (env.d.a.clone(), env.d.b.clone());
    for f in [&a, &b] {
        let n = env.d.sandbox.starts().len();
        let check = async {
            wait_for("the run's container", Duration::from_secs(60), || {
                env.d.sandbox.starts().len() == n + 1
            })
            .await;
            let run = env.d.sandbox.starts()[n].run_id;
            let c = env.containers_of_run(run);
            assert_eq!(c.len(), 1, "one container per run");
            let l = labels_of(&c[0]);
            assert_eq!(l[LABEL_MANAGED], "true");
            assert_eq!(l[LABEL_INSTANCE], env.instance);
            assert_eq!(l[LABEL_TENANT], f.id.to_string());
            assert_eq!(l[LABEL_AGENT_KEY], f.writer.to_string());
            assert_eq!(l[LABEL_AGENT], WRITER);
            assert_eq!(l[LABEL_RUN], run.to_string());
            if is_runsc() {
                assert_eq!(inspect_field(&c[0], "{{.HostConfig.Runtime}}"), "runsc");
            }
            assert_eq!(
                inspect_field(&c[0], "{{.HostConfig.Runtime}}"),
                runtime(),
                "the container runs under the configured runtime"
            );
            run
        };
        let (out, run) = tokio::join!(env.bash_via_bot(f, "sleep 3; echo LABELLED"), check);
        assert!(out.contains("LABELLED"), "{out}");
        assert!(
            env.containers_of_run(run).is_empty(),
            "the run's container outlived the run"
        );
    }
    assert_ne!(a.writer, b.writer, "same slug, distinct keys");
    assert!(env.containers(None).is_empty());
}

// ============================================ 5. deletion and the sweep

/// Deleting A's agent (console) while it runs removes its container; then
/// deleting tenant A (console) removes A's leftover container of another
/// agent. B's concurrent run keeps its container and finishes normally.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t5_console_deletions_remove_only_the_deleted_agents_and_tenants_containers() {
    let Some(env) = start(EnvOpts::default()).await else {
        return;
    };
    let (a, b) = (env.d.a.clone(), env.d.b.clone());
    let a_unique = env.d.agent_spec(a.id, a.unique);
    // A leftover container of A's other agent (an engine that created it
    // after its run gave up).
    let leftover = RunId::new();
    std::mem::forget(
        env.docker
            .start(&a_unique, leftover, NetworkMode::None)
            .await
            .unwrap(),
    );
    assert_eq!(env.containers_of_run(leftover).len(), 1);

    // A's writer: a long tool call. B's writer: a tool call that outlives
    // the deletions, then an answer.
    env.d.provider.push_response(tool_use_response(&[(
        "a",
        "bash",
        json!({"command": "sleep 45; echo A-SURVIVED"}),
    )]));
    let wb = env.d.agent_spec(b.id, b.writer).workspace_dir;
    std::fs::create_dir_all(&wb).unwrap();
    let mut ba = env.d.login(A1, "Alice").await;
    let route_a = env.d.route(a.id, msg(a.guild, a.chan, a.owner, "A go"));
    let script = async {
        wait_for("A's container", Duration::from_secs(60), || {
            env.containers(Some(a.id)).len() == 2
        })
        .await;
        env.d.provider.push_response(tool_use_response(&[(
            "b",
            "bash",
            json!({"command": "for i in $(seq 100); do [ -f /workspace/go ] && break; sleep 0.2; done; echo B-ALIVE > /workspace/b.txt; cat /workspace/b.txt"}),
        )]));
        env.d.provider.push_response(text_response("B done"));
        let route_b = env.d.route(b.id, msg(b.guild, b.chan, b.owner, "B go"));
        let drive = async {
            wait_for("B's container", Duration::from_secs(60), || {
                env.containers(Some(b.id)).len() == 1
            })
            .await;
            let b_container = env.containers(Some(b.id));

            // Console: delete A's writer.
            let r = ba
                .submit(
                    &format!("/console/w/{}/agents/{WRITER}/delete", a.id),
                    &format!("/console/w/{}/agents/{WRITER}/delete", a.id),
                    &[("confirm", WRITER)],
                )
                .await;
            assert!(
                r.status == StatusCode::SEE_OTHER || r.status == StatusCode::OK,
                "{:?} {}",
                r.status,
                r.body
            );
            wait_for(
                "A's writer's container removed",
                Duration::from_secs(30),
                || {
                    ids(&[
                        (LABEL_INSTANCE, env.instance.clone()),
                        (LABEL_AGENT_KEY, a.writer.to_string()),
                    ])
                    .is_empty()
                },
            )
            .await;
            assert_eq!(env.containers_of_run(leftover).len(), 1, "other agent kept");
            assert_eq!(env.containers(Some(b.id)), b_container, "B untouched");

            // Console: delete workspace A.
            let r = ba
                .submit(
                    &format!("/console/w/{}/delete", a.id),
                    &format!("/console/w/{}/delete", a.id),
                    &[("confirm_name", a.name.as_str())],
                )
                .await;
            assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
            wait_for("A's containers removed", Duration::from_secs(30), || {
                env.containers(Some(a.id)).is_empty()
            })
            .await;
            assert_eq!(env.containers(Some(b.id)), b_container, "B untouched");
            std::fs::write(wb.join("go"), "").unwrap();
        };
        let (o, ()) = tokio::join!(route_b, drive);
        assert!(
            matches!(o, agents_channel_discord::RouteOutcome::Dispatched(_)),
            "{o:?}"
        );
    };
    let (_o, ()) = tokio::join!(route_a, script);
    // B's run completed with its tool output.
    let all = all_tool_results(&env);
    assert!(all.contains("B-ALIVE"), "{all}");
    assert!(
        !all.contains("A-SURVIVED"),
        "A's run was not stopped: {all}"
    );
    let replies: Vec<String> = env
        .d
        .discord
        .outbound_of(b.id)
        .into_iter()
        .map(|o| o.content)
        .collect();
    assert!(
        replies.iter().any(|r| r.contains("B done")),
        "B's reply: {replies:?}"
    );
    assert!(env.containers(None).is_empty(), "containers left");
}

/// The periodic sweep, running in the assembled daemon, removes a container
/// the engine created after its run was over, without touching the
/// container of a run in progress (another tenant) or of another instance.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t5_periodic_sweep_removes_late_containers_but_not_running_ones() {
    let Some(env) = start(EnvOpts::default()).await else {
        return;
    };
    let (a, b) = (env.d.a.clone(), env.d.b.clone());
    let other = start(EnvOpts::default()).await.unwrap();
    let late = RunId::new();
    std::mem::forget(
        env.docker
            .start(&env.d.agent_spec(a.id, a.writer), late, NetworkMode::None)
            .await
            .unwrap(),
    );
    let foreign = RunId::new();
    std::mem::forget(
        other
            .docker
            .start(
                &other.d.agent_spec(other.d.a.id, other.d.a.writer),
                foreign,
                NetworkMode::None,
            )
            .await
            .unwrap(),
    );
    let (stop, stop_rx) = tokio::sync::watch::channel(false);
    let sweep = tokio::spawn(run_orphan_sweep(
        env.d.asm.runner.clone(),
        SweepSettings {
            interval: Duration::from_secs(1),
            min_age: Duration::from_secs(4),
        },
        async move {
            let mut rx = stop_rx;
            let _ = rx.wait_for(|s| *s).await;
        },
    ));
    let wb = env.d.agent_spec(b.id, b.writer).workspace_dir;
    std::fs::create_dir_all(&wb).unwrap();
    let route_b = env.bash_via_bot(
        &b,
        "for i in $(seq 200); do [ -f /workspace/go ] && break; sleep 0.2; done; echo B-KEPT",
    );
    let watch = async {
        wait_for("B's container", Duration::from_secs(60), || {
            env.containers(Some(b.id)).len() == 1
        })
        .await;
        let b_container = env.containers(Some(b.id));
        wait_for(
            "the late container removed by the sweep",
            Duration::from_secs(30),
            || env.containers_of_run(late).is_empty(),
        )
        .await;
        // Several more ticks with B's container older than min_age.
        tokio::time::sleep(Duration::from_secs(6)).await;
        assert_eq!(
            env.containers(Some(b.id)),
            b_container,
            "the sweep removed a running run's container"
        );
        assert_eq!(
            other.containers_of_run(foreign).len(),
            1,
            "another instance's container removed"
        );
        std::fs::write(wb.join("go"), "").unwrap();
    };
    let (out, ()) = tokio::join!(route_b, watch);
    assert!(out.contains("B-KEPT"), "B's run was disturbed: {out}");
    stop.send_replace(true);
    sweep.await.unwrap();
}

// ========================================================= 6. no network

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t6_sandbox_without_network_reaches_nothing() {
    // A listener on every host address.
    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let accepted = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = accepted.clone();
    tokio::spawn(async move {
        while let Ok((s, _)) = listener.accept().await {
            count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            drop(s);
        }
    });
    // Not the configured platform port: the startup egress probe would
    // (rightly) try it from the egress network.
    let Some(env) = start(EnvOpts::default()).await else {
        return;
    };
    let a = env.d.a.clone();
    let host_ip = agents_sandbox::egress::host_outbound_ip()
        .map(|ip| ip.to_string())
        .unwrap_or_else(|| "192.168.5.15".into());
    let targets = [
        format!("{host_ip}:{port}"),
        format!("172.17.0.1:{port}"),
        format!("127.0.0.1:{port}"),
        "169.254.169.254:80".into(),
        "1.1.1.1:443".into(),
        "8.8.8.8:53".into(),
        "10.0.0.1:80".into(),
        "192.168.0.1:80".into(),
    ];
    let program = "import socket, sys\n\
        for t in sys.argv[1:]:\n\
        \x20   h, p = t.rsplit(':', 1)\n\
        \x20   s = socket.socket()\n\
        \x20   s.settimeout(3)\n\
        \x20   try:\n\
        \x20       s.connect((h, int(p))); r = 'OPEN'\n\
        \x20   except ConnectionRefusedError: r = 'refused'\n\
        \x20   except Exception as e: r = 'failed:' + type(e).__name__\n\
        \x20   print('conn', t, r, flush=True)\n\
        try:\n\
        \x20   print('dns', socket.gethostbyname('example.com'))\n\
        except Exception as e:\n\
        \x20   print('dns failed', type(e).__name__)\n";
    let cmd = format!(
        "echo '== conns'\n{py}echo '== ifaces'; cat /proc/net/dev; echo '== end'",
        py = python(program, &targets.join(" "))
    );
    let out = env.bash_via_bot(&a, &cmd).await;
    assert!(out.contains("== end"), "{out}");
    let conns = section(&out, "conns");
    assert_eq!(
        conns.lines().filter(|l| l.starts_with("conn ")).count(),
        targets.len(),
        "{out}"
    );
    for l in conns.lines().filter(|l| l.starts_with("conn ")) {
        // 127.0.0.1 inside the sandbox is the sandbox's own loopback: a
        // refusal there is not the host.
        let reached = l.ends_with(" OPEN") || (l.ends_with(" refused") && !l.contains("127.0.0.1"));
        assert!(!reached, "no-network sandbox reached {l}\n{out}");
    }
    assert!(
        conns.contains("dns failed"),
        "name resolution worked:\n{out}"
    );
    assert_eq!(
        accepted.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "the host listener accepted a connection from a sandbox without network"
    );
    let ifaces: Vec<&str> = section(&out, "ifaces")
        .lines()
        .skip(2)
        .filter_map(|l| l.split(':').next())
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .collect();
    assert!(
        ifaces.iter().all(|n| *n == "lo"),
        "network interfaces besides lo: {ifaces:?}"
    );
    let starts = env.d.sandbox.starts();
    let inspect = starts[0].docker_inspect.clone().unwrap();
    assert!(inspect.contains("NETWORK=none"), "{inspect}");
}

/// A shell snippet running `program` with `args` (a quoted heredoc: no
/// escaping needed).
fn python(program: &str, args: &str) -> String {
    format!("python3 - {args} <<'PYEOF'\n{program}PYEOF\n")
}

// ===================================================== 7. resource limits

/// A's agent (128 MB, 48 processes) runs a fork bomb and a memory hog while
/// B's agent does ordinary work at the same time: A's limits hold and are
/// reported, B's run is unaffected.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t7_resource_limits_hold_and_do_not_affect_another_tenants_run() {
    let Some(env) = start(EnvOpts::default()).await else {
        return;
    };
    let (a, b) = (env.d.a.clone(), env.d.b.clone());
    let hog = env
        .create_agent(
            a.id,
            "hog",
            NetworkMode::None,
            Some(ResourceLimits {
                cpus: 0.5,
                memory_mb: 128,
                pids: 48,
            }),
        )
        .await;
    let worker = env
        .create_agent(b.id, "worker", NetworkMode::None, None)
        .await;
    for s in [&hog, &worker] {
        std::fs::create_dir_all(&s.workspace_dir).unwrap();
    }
    let wait = |f: &str| {
        format!("for i in $(seq 300); do [ -f /workspace/{f} ] && break; sleep 0.2; done")
    };
    // Children exec `sleep` at once, so the bomb is about processes, not
    // memory.
    let fork_program = "import os\n\
        kids = []\n\
        for i in range(400):\n\
        \x20   try:\n\
        \x20       pid = os.fork()\n\
        \x20   except OSError as e:\n\
        \x20       print('fork refused after', len(kids), type(e).__name__, flush=True)\n\
        \x20       break\n\
        \x20   if pid == 0:\n\
        \x20       try:\n\
        \x20           os.execv('/bin/sleep', ['sleep', '60'])\n\
        \x20       finally:\n\
        \x20           os._exit(1)\n\
        \x20   kids.append(pid)\n\
        else:\n\
        \x20   print('forked all', len(kids), flush=True)\n\
        for k in kids:\n\
        \x20   os.kill(k, 9)\n\
        for k in kids:\n\
        \x20   os.waitpid(k, 0)\n\
        print('FORKS-REAPED', flush=True)\n";
    let mem_program = "chunks = []\n\
        for i in range(1024):\n\
        \x20   chunks.append(bytearray(1024 * 1024))\n\
        \x20   if i % 64 == 0:\n\
        \x20       print('allocated MB', i, flush=True)\n\
        print('ALLOCATED-1GB', flush=True)\n";
    let fork_cmd = format!("{}\n{}", wait("go-a"), python(fork_program, ""));
    let mem_cmd = format!("{}\n{}", wait("go-a2"), python(mem_program, ""));
    let worker_cmd = format!(
        "{}; dd if=/dev/urandom of=/workspace/blob bs=1M count=16 2>/dev/null; \
         sha256sum /workspace/blob | cut -c1-8; python3 -c 'print(sum(range(10**6)))'; echo B-WORK-OK",
        wait("go-b")
    );
    let tool = |id: &str, cmd: &str| tool_use_response(&[(id, "bash", json!({"command": cmd}))]);

    // The model's scripted answers are one FIFO queue shared by both runs:
    // every answer is pushed only once the run that must get it is the only
    // one asking.
    env.d.provider.push_response(tool("w", &worker_cmd));
    let run_b = env.run(&worker);
    let rest = async {
        wait_for("B's tool call", Duration::from_secs(30), || {
            env.d.provider.remaining() == 0
        })
        .await;
        env.d.provider.push_response(tool("f", &fork_cmd));
        let run_a = env.run(&hog);
        let go = async {
            wait_for("A's first tool call", Duration::from_secs(30), || {
                env.d.provider.remaining() == 0
            })
            .await;
            env.d.provider.push_response(tool("m", &mem_cmd));
            env.d.provider.push_response(text_response("end A"));
            std::fs::write(hog.workspace_dir.join("go-a"), "").unwrap();
            wait_for("A's second tool call", Duration::from_secs(60), || {
                env.d.provider.remaining() == 1
            })
            .await;
            env.d.provider.push_response(text_response("end B"));
            wait_for("both containers", Duration::from_secs(60), || {
                env.containers(Some(a.id)).len() == 1 && env.containers(Some(b.id)).len() == 1
            })
            .await;
            // The hog and B's work at the same time.
            std::fs::write(hog.workspace_dir.join("go-a2"), "").unwrap();
            std::fs::write(worker.workspace_dir.join("go-b"), "").unwrap();
        };
        let (out_a, ()) = tokio::join!(run_a, go);
        out_a
    };
    let started = std::time::Instant::now();
    let (out_b, out_a) = tokio::join!(run_b, rest);
    assert!(out_b.result.is_success(), "B's run: {:?}", out_b.result);
    assert!(out_a.result.is_success(), "A's run: {:?}", out_a.result);
    assert!(
        started.elapsed() < Duration::from_secs(55),
        "took {:?}",
        started.elapsed()
    );

    let all = all_tool_results(&env);
    // A: the process limit stopped the fork bomb well below 400 ...
    let forked = all
        .lines()
        .find(|l| l.contains("fork refused after") || l.contains("forked all"))
        .unwrap_or_else(|| panic!("no fork result:\n{all}"));
    assert!(forked.contains("fork refused after"), "{forked}\n{all}");
    let n: usize = forked
        .split_whitespace()
        .nth(3)
        .and_then(|w| w.parse().ok())
        .unwrap_or(usize::MAX);
    assert!(n < 48, "forked {n} processes with pids = 48");
    // ... and the memory limit stopped the hog, reported as such.
    assert!(
        !all.contains("ALLOCATED-1GB"),
        "1 GB with a 128 MB limit:\n{all}"
    );
    assert!(
        all.contains("memory limit"),
        "the memory limit was not reported to the model:\n{all}"
    );
    // B: complete and correct output, no limit reported.
    let b_result = env
        .d
        .provider
        .requests()
        .iter()
        .map(tool_results)
        .find(|r| r.contains("B-WORK-OK"))
        .unwrap_or_else(|| panic!("B's work did not finish:\n{all}"));
    assert!(b_result.contains("499999500000"), "{b_result}");
    assert!(
        !b_result.contains("memory limit") && !b_result.contains("[sandbox]"),
        "B's run was hit by A's limits: {b_result}"
    );
    assert_eq!(
        std::fs::metadata(worker.workspace_dir.join("blob"))
            .unwrap()
            .len(),
        16 * 1024 * 1024
    );
    assert!(env.containers(None).is_empty(), "containers left");
}
