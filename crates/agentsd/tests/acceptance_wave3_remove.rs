//! Acceptance (wave 3, remove track): nothing referencing the removed CLI
//! runtime / MCP pieces remains, and docs describe only what exists.

use std::path::{Path, PathBuf};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn read(rel: &str) -> String {
    std::fs::read_to_string(root().join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"))
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        let name = p.file_name().unwrap().to_string_lossy().to_string();
        if matches!(name.as_str(), "target" | ".git" | "openspec" | ".claude") {
            continue;
        }
        if p.is_dir() {
            walk(&p, out);
        } else {
            out.push(p);
        }
    }
}

/// Repo files, excluding gitignored local files (e.g. an operator's own
/// `agents.toml`). Falls back to a directory walk when git is unavailable.
fn all_files() -> Vec<PathBuf> {
    let root = root();
    let git = std::process::Command::new("git")
        .args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ])
        .current_dir(&root)
        .output()
        .ok()
        .filter(|o| o.status.success() && !o.stdout.is_empty());
    let mut v = Vec::new();
    match git {
        Some(o) => {
            for rel in o.stdout.split(|b| *b == 0).filter(|s| !s.is_empty()) {
                let rel = String::from_utf8_lossy(rel).to_string();
                let first = rel.split('/').next().unwrap_or("");
                if matches!(first, "target" | "openspec" | ".claude") {
                    continue;
                }
                let p = root.join(&rel);
                if p.is_file() {
                    v.push(p);
                }
            }
        }
        None => walk(&root, &mut v),
    }
    v.retain(|p| p.file_name().unwrap() != "Cargo.lock");
    v
}

#[test]
fn removed_crates_dirs_and_docs_are_gone() {
    for rel in [
        "crates/runtime-claude",
        "crates/runtime-codex",
        "images/runtime",
        "docs/runtime-claude.md",
        "docs/runtime-codex.md",
        "crates/sandbox/src/login.rs",
    ] {
        assert!(!root().join(rel).exists(), "{rel} still exists");
    }
    for e in std::fs::read_dir(root().join("docs")).unwrap() {
        let n = e.unwrap().file_name().to_string_lossy().to_string();
        assert!(!n.starts_with("runtime-"), "docs/{n} still exists");
    }
    assert!(root().join("images/tools/Dockerfile").is_file());
    assert!(root().join("images/tools/README.md").is_file());
    let images: Vec<_> = std::fs::read_dir(root().join("images"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
        .collect();
    assert_eq!(
        images,
        vec!["tools".to_string()],
        "images/tools is the only image"
    );
}

#[test]
fn manifests_and_lockfile_have_no_removed_dependencies() {
    let mut manifests = vec![root().join("Cargo.toml")];
    for e in std::fs::read_dir(root().join("crates")).unwrap() {
        manifests.push(e.unwrap().path().join("Cargo.toml"));
    }
    for m in manifests {
        let t = std::fs::read_to_string(&m).unwrap();
        for bad in ["runtime-claude", "runtime-codex", "rmcp"] {
            assert!(!t.contains(bad), "{} mentions {bad}", m.display());
        }
    }
    let lock = std::fs::read_to_string(root().join("Cargo.lock")).unwrap();
    for bad in [
        "agents-runtime-claude",
        "agents-runtime-codex",
        "name = \"rmcp\"",
    ] {
        assert!(!lock.contains(bad), "Cargo.lock still has {bad}");
    }
}

#[test]
fn no_source_or_doc_references_removed_symbols() {
    let needles = [
        "runtime-claude",
        "runtime-codex",
        "agents-runtime",
        "images/runtime",
        "RuntimeAdapter",
        "McpProvisioner",
        "McpServerSpec",
        "RunTokenRegistry",
        "PlatformEndpoint",
        "ContainerCommand",
        "rmcp",
        "agentsd login",
        "/mcp/",
        "agents-home",
    ];
    let this = Path::new(file!()).file_name().unwrap().to_owned();
    let mut hits = Vec::new();
    for p in all_files() {
        let name = p.file_name().unwrap();
        // Skip tests that assert the absence of these names.
        if name.to_string_lossy().starts_with("acceptance_")
            || name == this
            || p.components().any(|c| c.as_os_str() == "tests")
        {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&p) else {
            continue;
        };
        for n in needles {
            if text.contains(n) {
                // Migration notes in docs may name the old volumes/images.
                let migration = p.extension().is_some_and(|e| e == "md")
                    && (n == "agents-home" || n == "agents-runtime");
                if !migration {
                    hits.push(format!("{} mentions `{n}`", p.display()));
                }
            }
        }
    }
    assert!(hits.is_empty(), "leftovers:\n{}", hits.join("\n"));
}

#[test]
fn no_rust_code_still_has_cli_login_or_home_volume_machinery() {
    let mut hits = Vec::new();
    for p in all_files() {
        if p.extension().is_none_or(|e| e != "rs") {
            continue;
        }
        let n = p.file_name().unwrap().to_string_lossy().to_string();
        if n.starts_with("acceptance_") {
            continue;
        }
        let t = std::fs::read_to_string(&p).unwrap();
        for needle in [
            "home_volume",
            "HomeVolume",
            "mod login",
            "login_container",
            "SessionState",
        ] {
            if t.contains(needle) {
                hits.push(format!("{} has `{needle}`", p.display()));
            }
        }
    }
    assert!(hits.is_empty(), "{}", hits.join("\n"));
}

#[test]
fn web_has_no_mcp_endpoint_and_no_run_token_machinery() {
    let mut files = Vec::new();
    walk(&root().join("crates/web/src"), &mut files);
    for p in files {
        let t = std::fs::read_to_string(&p).unwrap().to_lowercase();
        for n in ["mcp", "run_token", "runtoken", "gateway"] {
            assert!(!t.contains(n), "{} mentions {n}", p.display());
        }
    }
}

#[test]
fn tool_image_readme_and_dockerfile_contract() {
    let readme = read("images/tools/README.md");
    for tool in [
        "bash",
        "coreutils",
        "findutils",
        "git",
        "curl",
        "python3",
        "1000",
    ] {
        assert!(readme.contains(tool), "README lacks {tool}");
    }
    let df = read("images/tools/Dockerfile");
    assert!(df.contains("USER"), "Dockerfile sets a user");
    // Every dockerfile / script / doc build command points at images/tools.
    for f in all_files() {
        if f.extension().is_some_and(|e| e == "rs") {
            continue;
        }
        let Ok(t) = std::fs::read_to_string(&f) else {
            continue;
        };
        for line in t.lines() {
            if line.contains("docker build") && !line.trim_start().starts_with("//") {
                assert!(
                    line.contains("images/tools") || line.trim_end().ends_with(" ."),
                    "{}: {line}",
                    f.display()
                );
            }
        }
    }
    let dockerfile = read("Dockerfile");
    assert!(!dockerfile.contains("claude") && !dockerfile.contains("codex"));
}

#[test]
fn readme_describes_platform_paid_model_without_login() {
    let r = read("README.md");
    assert!(r.contains("Bedrock") && r.contains("Anthropic"));
    assert!(r.contains("agent-loop") || r.contains("agent loop"));
    assert!(r.contains("sandbox"));
    assert!(!r.contains("agentsd login"));
    assert!(!r.to_lowercase().contains("mcp"));
    assert!(!r.contains("agents-runtime"));
    // Every `agentsd <sub>` in a shell example is a real subcommand.
    for f in [
        "README.md",
        "docs/deployment.md",
        "docs/e2e-checklist.md",
        "docs/sandbox.md",
    ] {
        for line in read(f).lines() {
            if let Some(i) = line.find("agentsd -- ").or_else(|| line.find("agentsd ")) {
                let rest: Vec<&str> = line[i..].split_whitespace().collect();
                let sub = rest
                    .iter()
                    .skip(1)
                    .find(|w| !w.starts_with('-') && **w != "--");
                if let Some(sub) = sub {
                    let sub = sub.trim_matches(|c: char| !c.is_ascii_alphanumeric());
                    if matches!(sub, "run" | "usage") {
                        continue;
                    }
                    // Prose like `agentsd 的…` is fine; only flag likely subcommands.
                    assert!(!matches!(sub, "login" | "logout" | "auth"), "{f}: {line}");
                }
            }
        }
    }
}

#[test]
fn deployment_doc_covers_provider_credentials_pricing_and_tool_image() {
    let d = read("docs/deployment.md");
    for n in [
        "ANTHROPIC_API_KEY",
        "AWS_BEARER_TOKEN_BEDROCK",
        "pricing",
        "images/tools",
        "-home",
    ] {
        assert!(d.contains(n), "deployment.md lacks {n}");
    }
    assert!(!d.contains("agentsd login"));
    assert!(!d.contains("agents-runtime:dev"));
}

#[test]
fn e2e_checklist_uses_model_provider_steps_and_links_dev_tunnel() {
    let e = read("docs/e2e-checklist.md");
    assert!(e.contains("dev-tunnel.md"));
    assert!(e.contains("model_provider"));
    assert!(!e.contains("agentsd login"));
    assert!(!e.to_lowercase().contains("subscription"));
    assert!(root().join("docs/dev-tunnel.md").is_file());
}

#[test]
fn discord_setup_doc_has_no_login_or_runtime_leftovers() {
    let d = read("docs/discord-setup.md").to_lowercase();
    for n in ["agentsd login", "claude code", "codex", "runtime"] {
        assert!(!d.contains(n), "discord-setup.md mentions {n}");
    }
}

#[test]
fn sandbox_doc_is_tool_sandbox_only_with_runnable_commands() {
    let d = read("docs/sandbox.md");
    for n in ["OOM", "egress", "network"] {
        assert!(
            d.to_lowercase().contains(&n.to_lowercase()),
            "sandbox.md lacks {n}"
        );
    }
    for bad in [
        "agentsd login",
        "/login",
        "CLAUDE_CONFIG_DIR",
        "~/.claude",
        "agents-runtime",
    ] {
        assert!(!d.contains(bad), "sandbox.md mentions {bad}");
    }
    // Referenced test files and cargo packages exist.
    for line in d.lines() {
        if let Some(i) = line.find("cargo test") {
            let rest = &line[i..];
            if let Some(p) = rest.split_whitespace().skip_while(|w| *w != "-p").nth(1) {
                let p = p.trim_matches('`');
                let dir = p.strip_prefix("agents-").unwrap_or(p);
                assert!(
                    root().join("crates").join(dir).is_dir(),
                    "no package {p}: {line}"
                );
            }
        }
    }
    assert!(d.contains("agent-loop.md"));
    assert!(root().join("docs/agent-loop.md").is_file());
}

#[test]
fn markdown_relative_links_resolve() {
    let mut files: Vec<PathBuf> = vec![root().join("README.md")];
    let mut dirs = vec![root().join("docs")];
    while let Some(dir) = dirs.pop() {
        for e in std::fs::read_dir(dir).unwrap() {
            let path = e.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.extension().is_some_and(|x| x == "md") {
                files.push(path);
            }
        }
    }
    files.push(root().join("images/tools/README.md"));
    for f in files {
        let t = std::fs::read_to_string(&f).unwrap();
        let base = f.parent().unwrap();
        let mut rest = t.as_str();
        while let Some(i) = rest.find("](") {
            rest = &rest[i + 2..];
            let Some(j) = rest.find(')') else { break };
            let target = &rest[..j];
            if target.starts_with("http") || target.starts_with('#') || target.is_empty() {
                continue;
            }
            let path = target.split('#').next().unwrap();
            assert!(
                base.join(path).exists(),
                "{}: broken link {target}",
                f.display()
            );
        }
    }
}

#[test]
fn scripts_and_dockerfile_do_not_reference_removed_things() {
    for f in [
        "scripts/test-linux.sh",
        "scripts/dev-tunnel.sh",
        "Dockerfile",
    ] {
        let t = read(f);
        for bad in [
            "agents-runtime",
            "images/runtime",
            "claude",
            "codex",
            "login",
        ] {
            assert!(!t.contains(bad), "{f} mentions {bad}");
        }
    }
}
