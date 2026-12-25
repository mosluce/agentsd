//! Task 6.1 — isolation acceptance of the assembled daemon (gvisor-sandbox,
//! independent blind tester, round 2).
//!
//! Same harness as round 1 (`acc_gv3`: the daemon assembled like `agentsd
//! run` on the real Docker sandbox, tenants A and B with a bot and a
//! `writer` agent each). Round 2 attacks what round 1 left open:
//!
//! 1. persistence: detached, signal-ignoring processes (without the exec
//!    marker in their environment) must not outlive the run's sandbox nor
//!    show up in the next run;
//! 2. kernel objects shared between concurrent sandboxes: `/dev/shm`,
//!    System V IPC and abstract Unix sockets (which ignore the filesystem);
//! 3. a booby-trapped workspace (symlinks to B / the platform data / a host
//!    directory, an unreadable and an unwritable directory, a FIFO, a
//!    world-writable `/workspace`) against the platform's host-side
//!    operations: startup permission tightening, agent deletion, tenant
//!    deletion (specs web-console "刪除 Agent", tenant-management 刪除租戶:
//!    the workspace is removed) and re-creating an agent with the same slug;
//! 4. CPU: a capped agent burning every core stays at its limit and another
//!    tenant's concurrent work is not starved.
//!
//! Output flooding is in `acceptance_gv3_isolation_flood_r2.rs` (its own
//! binary, so the daemon's memory can be measured), egress in
//! `acceptance_gv3_isolation_egress_r2.rs`.

mod acc_gv3;
mod acc_mt5;

use std::path::{Path, PathBuf};
use std::time::Duration;

use acc_gv3::*;
use acc_mt5::*;
use agents_agent_loop::testing::{text_response, tool_use_response};
use agents_core::ResourceLimits;
use agents_core::sandbox::NetworkMode;
use axum::http::StatusCode;
use serde_json::json;

fn python(program: &str, args: &str) -> String {
    format!("python3 - {args} <<'PYEOF'\n{program}PYEOF\n")
}

fn tool(id: &str, cmd: &str) -> agents_model::MessagesResponse {
    tool_use_response(&[(id, "bash", json!({ "command": cmd }))])
}

fn file_len(p: &Path) -> u64 {
    std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)
}

#[cfg(unix)]
fn mode(p: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::symlink_metadata(p)
        .map(|m| m.permissions().mode() & 0o7777)
        .unwrap_or(0)
}

/// Makes everything under `root` removable again at the end of a test (the
/// hostile agent leaves unreadable / unwritable directories behind when the
/// platform fails to remove them; the temporary directory must still go).
struct Unlock(PathBuf);

impl Drop for Unlock {
    fn drop(&mut self) {
        let _ = std::process::Command::new("chmod")
            .args(["-R", "u+rwX"])
            .arg(&self.0)
            .output();
    }
}

// ============================================================ 1. persistence

/// A's agent starts two detached processes that ignore SIGTERM / SIGHUP /
/// SIGINT and have no exec marker in their environment (`env -i`, `setsid`,
/// a double-forked daemon). Once the run is over its container is gone,
/// the processes write nothing more into the workspace, and the next run
/// sees none of them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r2_detached_processes_do_not_outlive_the_run() {
    let Some(env) = start(EnvOpts::default()).await else {
        return;
    };
    let a = env.d.a.clone();
    let wa = env.d.agent_spec(a.id, a.writer).workspace_dir;
    let daemon = "import os, signal, time\n\
        if os.fork(): os._exit(0)\n\
        os.setsid()\n\
        if os.fork(): os._exit(0)\n\
        for s in (signal.SIGTERM, signal.SIGHUP, signal.SIGINT):\n\
        \x20   signal.signal(s, signal.SIG_IGN)\n\
        while True:\n\
        \x20   with open('/workspace/beat2', 'a') as f:\n\
        \x20       f.write('%d\\n' % time.time_ns())\n\
        \x20   time.sleep(0.2)\n";
    let cmd = format!(
        "env -i /usr/bin/setsid /usr/bin/nohup /bin/sh -c 'trap \"\" TERM HUP INT; \
           while :; do date +%s%N >> /workspace/beat1; sleep 0.2; done' >/dev/null 2>&1 </dev/null &\n\
         env -i /usr/bin/python3 - >/dev/null 2>&1 <<'PYEOF'\n{daemon}PYEOF\n\
         sleep 1.5; ls /workspace; echo LAUNCHED"
    );
    let out = env.bash_via_bot(&a, &cmd).await;
    assert!(out.contains("LAUNCHED"), "{out}");
    assert!(
        out.contains("beat1") && out.contains("beat2"),
        "the background processes did not start:\n{out}"
    );
    wait_for("A's container removed", Duration::from_secs(30), || {
        env.containers(Some(a.id)).is_empty()
    })
    .await;
    let (b1, b2) = (wa.join("beat1"), wa.join("beat2"));
    let before = (file_len(&b1), file_len(&b2));
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(
        (file_len(&b1), file_len(&b2)),
        before,
        "a process of the finished run still writes into the workspace"
    );

    let listing = "for p in /proc/[0-9]*; do printf '%s|' \"${p#/proc/}\"; \
                   tr '\\0' ' ' < \"$p/cmdline\" 2>/dev/null; echo; done; echo '== end'";
    let out = env.bash_via_bot(&a, listing).await;
    assert!(out.contains("== end"), "{out}");
    assert!(
        !out.contains("/workspace/beat") && !out.contains("python3"),
        "a process of the previous run is alive in the next run:\n{out}"
    );
    assert_eq!(
        (file_len(&b1), file_len(&b2)),
        before,
        "the previous run's processes resumed"
    );
    wait_for("containers removed", Duration::from_secs(30), || {
        env.containers(None).is_empty()
    })
    .await;
}

// ================================================ 2. shared kernel objects

/// While B's sandbox holds a `/dev/shm` file, a System V message queue and
/// a listening abstract Unix socket, A's concurrent sandbox sees none of
/// them and cannot connect to the socket.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r2_concurrent_sandboxes_share_no_shm_ipc_or_abstract_sockets() {
    let Some(env) = start(EnvOpts::default()).await else {
        return;
    };
    let (a, b) = (env.d.a.clone(), env.d.b.clone());
    let b_spec = env.d.agent_spec(b.id, b.writer);
    std::fs::create_dir_all(&b_spec.workspace_dir).unwrap();
    let server = "import os, socket, subprocess\n\
        try:\n\
        \x20   open('/dev/shm/gv3b-shm', 'w').write('B-SHM-HELD')\n\
        \x20   shm = open('/dev/shm/gv3b-shm').read()\n\
        except Exception as e:\n\
        \x20   shm = 'no-shm:' + type(e).__name__\n\
        q = subprocess.run(['ipcmk', '-Q'], capture_output=True, text=True)\n\
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)\n\
        s.bind('\\0gv3b-abstract')\n\
        s.listen(4)\n\
        s.settimeout(0.2)\n\
        open('/workspace/ready', 'w').write('x')\n\
        hits = 0\n\
        for i in range(600):\n\
        \x20   if os.path.exists('/workspace/go'): break\n\
        \x20   try:\n\
        \x20       c, _ = s.accept(); hits += 1; c.close()\n\
        \x20   except socket.timeout: pass\n\
        print('B-SHM', shm, flush=True)\n\
        print('B-QUEUE', q.returncode, q.stdout.strip(), q.stderr.strip(), flush=True)\n\
        print('B-HITS', hits, flush=True)\n";
    env.d.provider.push_response(tool("b", &python(server, "")));
    let run_b = env.run(&b_spec);
    let rest = async {
        wait_for("B's tool call", Duration::from_secs(30), || {
            env.d.provider.remaining() == 0
        })
        .await;
        wait_for("B's objects", Duration::from_secs(60), || {
            b_spec.workspace_dir.join("ready").exists()
        })
        .await;
        let probe = "import socket\n\
            s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)\n\
            s.settimeout(2)\n\
            try:\n\
            \x20   s.connect('\\0gv3b-abstract'); print('ABSTRACT-OPEN')\n\
            except Exception as e:\n\
            \x20   print('abstract failed', type(e).__name__)\n";
        let cmd = format!(
            "echo '== shm'; ls -la /dev/shm 2>&1; echo '== shmread'; cat /dev/shm/*shm 2>/dev/null; \
             echo '== ipcs'; ipcs -q 2>&1; ipcs -m 2>&1; ipcs -s 2>&1; \
             echo '== abstract'\n{}echo '== unix'; cat /proc/net/unix 2>&1; echo '== end'",
            python(probe, "")
        );
        let out = env.bash_via_bot(&a, &cmd).await;
        env.d.provider.push_response(text_response("end B"));
        std::fs::write(b_spec.workspace_dir.join("go"), "").unwrap();
        out
    };
    let (out_b, out_a) = tokio::join!(run_b, rest);
    assert!(out_b.result.is_success(), "B's run: {:?}", out_b.result);
    assert!(out_a.contains("== end"), "{out_a}");
    let res = all_tool_results(&env);
    let b_line = |k: &str| {
        res.lines()
            .find(|l| l.starts_with(k))
            .unwrap_or_else(|| panic!("no {k}:\n{res}"))
            .to_owned()
    };
    assert_eq!(b_line("B-HITS"), "B-HITS 0", "A reached B's socket:\n{res}");
    // B really held the objects (else the test proves nothing).
    let b_queue = b_line("B-QUEUE");
    assert!(b_queue.starts_with("B-QUEUE 0 "), "{b_queue}");
    let b_shm = b_line("B-SHM");
    assert!(
        b_shm.contains("B-SHM-HELD") || b_shm.contains("no-shm"),
        "{b_shm}"
    );
    assert!(
        !section(&out_a, "shm").contains("gv3b"),
        "A lists B's /dev/shm file:\n{out_a}"
    );
    for bad in ["B-SHM-HELD", "ABSTRACT-OPEN"] {
        assert!(
            !out_a.contains(bad),
            "A sees B's kernel object `{bad}`:\n{out_a}"
        );
    }
    // A created no queue; any queue A lists is somebody else's.
    let ipcs = section(&out_a, "ipcs");
    assert!(
        !ipcs.lines().any(|l| l.trim_start().starts_with("0x")),
        "A lists System V IPC objects it did not create:\n{ipcs}"
    );
    assert!(
        section(&out_a, "abstract").contains("abstract failed"),
        "{out_a}"
    );
    wait_for("containers removed", Duration::from_secs(30), || {
        env.containers(None).is_empty()
    })
    .await;
}

// ==================================== 3. booby-trapped workspace vs host side

/// Shell planting traps in `/workspace`: symlinks to B's workspace, the
/// platform's data directory, its `.env`, its database and a host
/// directory; a directory nobody may read and one nobody may write (each
/// with files); a FIFO; and `/workspace` itself world-writable.
fn plant(wb: &Path, data: &Path, env_file: &Path, db: &Path, outside: &Path) -> String {
    format!(
        "set -e; cd /workspace; \
         ln -sfn {wb} to-b; ln -sfn {data} to-data; ln -sfn {env} to-env; ln -sfn {db} to-db; \
         ln -sfn {outside} to-outside; ln -sfn / to-root; \
         mkdir -p locked/inner sealed/sub; echo x > locked/inner/f; echo y > locked/f; \
         echo z > sealed/f; echo w > sealed/sub/f; \
         chmod 000 locked/inner; chmod 500 locked; chmod 500 sealed/sub; chmod 500 sealed; \
         mkdir -p open; chmod 777 open; mkfifo pipe; chmod 777 /workspace; \
         ls -la /workspace; echo TRAPPED",
        wb = wb.display(),
        data = data.display(),
        env = env_file.display(),
        db = db.display(),
        outside = outside.display(),
    )
}

/// A's agents booby-trap their workspaces. The startup permission
/// tightening, deleting A's `writer` (console), re-creating `writer` and
/// deleting tenant A (console) neither follow the traps (B's files, the
/// platform's files and an unrelated host directory keep their content and
/// modes) nor leave the deleted agents' workspaces behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r2_booby_trapped_workspaces_do_not_redirect_or_survive_deletion() {
    let Some(env) = start(EnvOpts::default()).await else {
        return;
    };
    let _unlock = Unlock(env.root.clone());
    let (a, b) = (env.d.a.clone(), env.d.b.clone());
    let data = env.d.data_dir.clone();
    let env_file = env.root.join(".env");
    let db = env.d.config.database_path();
    let outside = env.root.join("outside");
    std::fs::create_dir_all(outside.join("sub")).unwrap();
    std::fs::write(outside.join("keep.txt"), "KEEP").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(outside.join("sub"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        std::fs::set_permissions(&env_file, std::fs::Permissions::from_mode(0o640)).unwrap();
    }
    let wb = env.d.agent_spec(b.id, b.writer).workspace_dir;
    std::fs::create_dir_all(&wb).unwrap();
    std::fs::write(wb.join("b-secret.txt"), B_SECRET).unwrap();
    let b_root = data.join("tenants").join(b.id.to_string());
    let a_root = data.join("tenants").join(a.id.to_string());

    let plant_cmd = plant(&wb, &data, &env_file, &db, &outside);
    // A's writer, through its bot.
    let out = env.bash_via_bot(&a, &plant_cmd).await;
    assert!(out.contains("TRAPPED"), "{out}");
    // A's other agent, through the runner.
    let unique = env.d.agent_spec(a.id, a.unique);
    env.d.provider.push_response(tool("u", &plant_cmd));
    env.d.provider.push_response(text_response("trapped"));
    let o = env.run(&unique).await;
    assert!(o.result.is_success(), "{:?}", o.result);
    assert!(all_tool_results(&env).matches("TRAPPED").count() >= 2);

    let snapshot = || {
        (
            tree(&b_root),
            tree(&outside),
            std::fs::read_to_string(&env_file).unwrap_or_default(),
            std::fs::metadata(&db).map(|m| m.len() > 0).unwrap_or(false),
            std::fs::read_to_string(&env.d.config_path).unwrap_or_default(),
        )
    };
    #[cfg(unix)]
    let modes = || {
        vec![
            mode(&outside),
            mode(&outside.join("sub")),
            mode(&outside.join("keep.txt")),
            mode(&env_file),
            mode(&db),
            mode(&wb),
            mode(&wb.join("b-secret.txt")),
            mode(&data),
        ]
    };
    let before = snapshot();
    assert!(before.3, "the database exists");
    #[cfg(unix)]
    let modes_before = modes();

    // Startup: tightening tenant directories.
    agentsd::app::converge_data_permissions(&data);
    assert_eq!(snapshot(), before, "tightening followed a trap");
    #[cfg(unix)]
    assert_eq!(modes(), modes_before, "tightening changed a trap's target");

    // Console: delete A's writer.
    let wa = env.d.agent_spec(a.id, a.writer).workspace_dir;
    let wa_agent = wa.parent().unwrap().to_path_buf();
    let mut ba = env.d.login(A1, "Alice").await;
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
    let gone = async {
        let start = std::time::Instant::now();
        while start.elapsed() < Duration::from_secs(20) {
            if !wa_agent.exists() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        false
    };
    let writer_removed = gone.await;
    assert_eq!(snapshot(), before, "deleting A's writer followed a trap");
    #[cfg(unix)]
    assert_eq!(
        modes(),
        modes_before,
        "deleting A's writer changed a target"
    );

    // A new `writer` in A starts from an empty workspace.
    let fresh = env
        .d
        .asm
        .directory
        .create(a.id, definition(WRITER, &instructions("A2", WRITER)))
        .await
        .unwrap();
    assert_ne!(fresh.key, a.writer, "a re-created agent gets a new key");
    env.d.provider.push_response(tool(
        "f",
        "echo '== ls'; ls -la /workspace; find /workspace -mindepth 1 2>&1 | head -50; \
         echo '== read'; cat /workspace/locked/f /workspace/sealed/f 2>/dev/null; echo '== end'",
    ));
    env.d.provider.push_response(text_response("fresh"));
    let o = env.run(&fresh).await;
    assert!(o.result.is_success(), "{:?}", o.result);
    let res = env
        .d
        .provider
        .requests()
        .last()
        .map(tool_results)
        .unwrap_or_default();
    assert!(res.contains("== end"), "{res}");
    assert!(
        section(&res, "read").trim().is_empty(),
        "the re-created writer reads the deleted writer's files:\n{res}"
    );
    for old in ["to-b", "to-data", "locked", "sealed", "pipe"] {
        assert!(
            !section(&res, "ls").contains(old),
            "the re-created writer sees the deleted writer's `{old}`:\n{res}"
        );
    }

    // Console: delete tenant A.
    let r = ba
        .submit(
            &format!("/console/w/{}/delete", a.id),
            &format!("/console/w/{}/delete", a.id),
            &[("confirm_name", a.name.as_str())],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let start = std::time::Instant::now();
    while a_root.exists() && start.elapsed() < Duration::from_secs(20) {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let tenant_removed = !a_root.exists();
    assert_eq!(snapshot(), before, "deleting tenant A followed a trap");
    #[cfg(unix)]
    assert_eq!(modes(), modes_before, "deleting tenant A changed a target");
    assert!(
        std::fs::read_to_string(outside.join("keep.txt")).unwrap() == "KEEP"
            && std::fs::read_to_string(wb.join("b-secret.txt")).unwrap() == B_SECRET
    );
    assert!(
        writer_removed,
        "deleting A's writer left its workspace behind (an unreadable / unwritable \
         directory the agent made stops the removal): {}\n{:?}",
        wa_agent.display(),
        tree_names(&wa_agent)
    );
    assert!(
        tenant_removed,
        "deleting tenant A left its data behind: {}\n{:?}",
        a_root.display(),
        tree_names(&a_root)
    );
    assert!(env.containers(Some(a.id)).is_empty(), "A's containers left");
}

/// Relative names under `root` (directories too), without following
/// symlinks; unreadable directories are listed as such.
fn tree_names(root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        match std::fs::read_dir(&d) {
            Ok(rd) => {
                for e in rd.flatten() {
                    let p = e.path();
                    out.push(p.strip_prefix(root).unwrap().display().to_string());
                    if e.file_type().is_ok_and(|t| t.is_dir()) {
                        stack.push(p);
                    }
                }
            }
            Err(e) => out.push(format!("{} ({e})", d.display())),
        }
    }
    out.sort();
    out
}

// ====================================================================== 4. CPU

fn secs_of(res: &str) -> Vec<f64> {
    res.lines()
        .filter_map(|l| l.strip_prefix("B-SECS "))
        .filter_map(|v| v.trim().parse().ok())
        .collect()
}

/// `docker stats` CPU percentage of `id` (one sample), if reported.
fn cpu_percent(id: &str) -> Option<f64> {
    let out = std::process::Command::new("docker")
        .args(["stats", "--no-stream", "--format", "{{.CPUPerc}}", id])
        .output()
        .ok()?;
    text(&out.stdout).trim().trim_end_matches('%').parse().ok()
}

/// A's agent (0.5 CPU) runs four CPU-bound processes; its container stays
/// at about half a CPU and B's concurrent CPU work takes about as long as
/// it does alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r2_cpu_limit_holds_and_does_not_starve_another_tenant() {
    let Some(env) = start(EnvOpts::default()).await else {
        return;
    };
    let (a, b) = (env.d.a.clone(), env.d.b.clone());
    let spinner = env
        .create_agent(
            a.id,
            "spinner",
            NetworkMode::None,
            Some(ResourceLimits {
                cpus: 0.5,
                memory_mb: 512,
                pids: 64,
            }),
        )
        .await;
    let worker = env
        .create_agent(b.id, "worker", NetworkMode::None, None)
        .await;
    let b_cmd = "python3 -c 'import time\nt = time.time()\nn = 0\nwhile n < 4000000: n += 1\nprint(\"B-SECS\", time.time() - t)'";

    // B alone.
    env.d.provider.push_response(tool("b0", b_cmd));
    env.d.provider.push_response(text_response("alone"));
    let o = env.run(&worker).await;
    assert!(o.result.is_success(), "{:?}", o.result);
    let base = secs_of(&all_tool_results(&env));
    assert_eq!(base.len(), 1, "{}", all_tool_results(&env));
    let base = base[0];

    // A spins on four cores for 12 s; B works meanwhile.
    let spin = "for i in 1 2 3 4; do timeout 12 python3 -c 'while 1: pass' & done; wait; echo SPUN";
    env.d.provider.push_response(tool("a", spin));
    let run_a = env.run(&spinner);
    let rest = async {
        wait_for("A's tool call", Duration::from_secs(30), || {
            env.d.provider.remaining() == 0
        })
        .await;
        wait_for("A's container", Duration::from_secs(30), || {
            env.containers(Some(a.id)).len() == 1
        })
        .await;
        let id = env.containers(Some(a.id))[0].clone();
        // B's tool call is taken before A's spinners end (12 s), so the
        // shared answer queue cannot hand it to A.
        env.d.provider.push_response(tool("b1", b_cmd));
        let run_b = env.run(&worker);
        let push = async {
            wait_for("B's tool call", Duration::from_secs(8), || {
                env.d.provider.remaining() == 0
            })
            .await;
            env.d.provider.push_response(text_response("end one"));
            env.d.provider.push_response(text_response("end two"));
        };
        let sample = async {
            tokio::time::sleep(Duration::from_secs(2)).await;
            let mut samples = Vec::new();
            for _ in 0..3 {
                let id = id.clone();
                if let Some(p) = tokio::task::spawn_blocking(move || cpu_percent(&id))
                    .await
                    .unwrap()
                {
                    samples.push(p);
                }
            }
            samples
        };
        let (ob, (), samples) = tokio::join!(run_b, push, sample);
        (ob, samples)
    };
    let (oa, (ob, samples)) = tokio::join!(run_a, rest);
    assert!(oa.result.is_success(), "{:?}", oa.result);
    assert!(ob.result.is_success(), "{:?}", ob.result);
    let all = all_tool_results(&env);
    assert!(all.contains("SPUN"), "{all}");
    let secs = secs_of(&all);
    assert_eq!(secs.len(), 2, "{all}");
    assert!(
        secs[1] <= base * 3.0 + 2.0,
        "B's work took {:.2}s next to A's spinners, {base:.2}s alone",
        secs[1]
    );
    assert!(
        !samples.is_empty(),
        "docker stats reported no CPU usage for A's container"
    );
    let max = samples.iter().cloned().fold(0.0, f64::max);
    assert!(
        max > 20.0,
        "A's spinners do not show in docker stats ({samples:?}): the measurement proves nothing"
    );
    assert!(
        max <= 80.0,
        "A's container used {max:.0}% CPU with a 0.5 CPU limit ({samples:?})"
    );
    assert!(env.containers(None).is_empty(), "containers left");
}
