//! Binary round trip through `exec` (gdrive-binary-files design D8): bytes
//! written to a file through stdin and read back through stdout must be
//! identical, NUL bytes, CRLF and invalid UTF-8 included. The Drive
//! download/upload tools move file contents this way.

mod common;

use std::path::Path;
use std::process::Command;
use std::sync::Once;
use std::time::Duration;

use agents_core::RunId;
use agents_core::sandbox::{ExecRequest, NetworkMode, Termination, ToolSandbox};
use agents_core::testing::agent_spec;
use agents_sandbox::{AssumeEgressIsolated, DockerToolSandbox, LABEL_INSTANCE, SandboxConfig};
use common::{image_present, text};

const TOOL_IMAGE: &str = "agents-tools:dev";
const EXEC_TIMEOUT: Duration = Duration::from_secs(120);
const SIZE: usize = 5 * 1024 * 1024;

fn ensure_tool_image() {
    static BUILD: Once = Once::new();
    BUILD.call_once(|| {
        if image_present(TOOL_IMAGE) {
            return;
        }
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../images/tools");
        let status = Command::new("docker")
            .args(["build", "-q", "-t", TOOL_IMAGE])
            .arg(&dir)
            .status();
        assert!(
            status.is_ok_and(|s| s.success()),
            "cannot build {TOOL_IMAGE}"
        );
    });
}

/// Deterministic pseudo-random bytes (xorshift64*), with every special
/// sequence the transport could mangle placed at the start.
fn payload() -> Vec<u8> {
    let mut out = Vec::with_capacity(SIZE);
    out.extend_from_slice(b"\0\0\r\n\n\r\xff\xfe\xc3\x28\x1b[0m\x04\x1a");
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
    while out.len() < SIZE {
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        out.extend_from_slice(&x.wrapping_mul(0x2545_F491_4F6C_DD1D).to_le_bytes());
    }
    out.truncate(SIZE);
    out
}

struct Cleanup(String, String);

impl Drop for Cleanup {
    fn drop(&mut self) {
        let label = format!("label={LABEL_INSTANCE}={}", self.0);
        let ids = Command::new("docker")
            .args(["ps", "-aq", "--filter", &label])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();
        for id in ids.split_whitespace() {
            let _ = Command::new("docker").args(["rm", "-f", id]).output();
        }
        let _ = Command::new("docker")
            .args(["network", "rm", &self.1])
            .output();
    }
}

#[tokio::test]
async fn binary_bytes_survive_stdin_and_stdout() {
    if common::skip_without_docker() {
        return;
    }
    ensure_tool_image();
    let prefix = format!("abx{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
    let data_dir = tempfile::tempdir().unwrap();
    let mut config = SandboxConfig::new(TOOL_IMAGE, data_dir.path());
    config.runtime = agents_sandbox::test_runtime();
    config.network = format!("agents-abx-{prefix}");
    config.instance = prefix.clone();
    let _cleanup = Cleanup(prefix.clone(), config.network.clone());
    let sandbox = DockerToolSandbox::connect(config)
        .unwrap()
        .with_egress_probe(std::sync::Arc::new(AssumeEgressIsolated));

    let mut agent = agent_spec(&format!("{prefix}-bin"));
    agent.workspace_dir = data_dir
        .path()
        .join("agents")
        .join(agent.id.as_str())
        .join("workspace");
    let session = sandbox
        .start(&agent, RunId::new(), NetworkMode::None)
        .await
        .unwrap();

    let data = payload();
    let mut write = ExecRequest::new(["sh", "-c", "cat > \"$1\"", "sh", "/workspace/blob"]);
    write.stdin = Some(data.clone());
    let out = session.exec(write, EXEC_TIMEOUT).await.unwrap();
    assert_eq!(
        (out.termination, out.exit_code),
        (Termination::Exited, Some(0)),
        "{}",
        text(&out.stderr)
    );

    let size = session
        .exec(
            ExecRequest::shell("stat -c %s /workspace/blob"),
            EXEC_TIMEOUT,
        )
        .await
        .unwrap();
    assert_eq!(
        text(&size.stdout).trim(),
        SIZE.to_string(),
        "stdin was cut short"
    );

    let mut read = ExecRequest::new(["cat", "/workspace/blob"]);
    read.max_output_bytes = SIZE + 1;
    let out = session.exec(read, EXEC_TIMEOUT).await.unwrap();
    assert_eq!(out.exit_code, Some(0), "{}", text(&out.stderr));
    assert!(!out.truncated);
    assert!(out.stderr.is_empty(), "{}", text(&out.stderr));
    assert_eq!(out.stdout.len(), data.len());
    assert!(out.stdout == data, "bytes differ after the round trip");

    session.stop().await.unwrap();
}

/// The tool image ships openpyxl (gdrive-binary-files D7): under the
/// platform's hardening (read-only root filesystem, no network) a template
/// with a yellow header fill can be filled from row 4 and saved under a new
/// name, and the fill survives.
#[tokio::test]
async fn openpyxl_fills_a_template_and_keeps_cell_colours() {
    if common::skip_without_docker() {
        return;
    }
    ensure_tool_image();
    let prefix = format!("aox{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
    let data_dir = tempfile::tempdir().unwrap();
    let mut config = SandboxConfig::new(TOOL_IMAGE, data_dir.path());
    config.runtime = agents_sandbox::test_runtime();
    config.network = format!("agents-aox-{prefix}");
    config.instance = prefix.clone();
    let _cleanup = Cleanup(prefix.clone(), config.network.clone());
    let sandbox = DockerToolSandbox::connect(config)
        .unwrap()
        .with_egress_probe(std::sync::Arc::new(AssumeEgressIsolated));
    let mut agent = agent_spec(&format!("{prefix}-xl"));
    agent.workspace_dir = data_dir
        .path()
        .join("agents")
        .join(agent.id.as_str())
        .join("workspace");
    let session = sandbox
        .start(&agent, RunId::new(), NetworkMode::None)
        .await
        .unwrap();

    let script = r#"
from openpyxl import Workbook, load_workbook
from openpyxl.styles import PatternFill
wb = Workbook(); ws = wb.active
yellow = PatternFill(fill_type="solid", start_color="FFFFFF00", end_color="FFFFFF00")
for col, title in enumerate(["編號", "日期", "備註"], start=1):
    c = ws.cell(row=1, column=col, value=title)
    if col < 3:
        c.fill = yellow
ws.cell(row=2, column=1, value="說明"); ws.cell(row=3, column=1, value="範例")
wb.save("/workspace/template.xlsx")
wb = load_workbook("/workspace/template.xlsx"); ws = wb.active
ws.cell(row=4, column=1, value="A001"); ws.cell(row=4, column=2, value="2026-11-09")
wb.save("/workspace/out.xlsx")
ws = load_workbook("/workspace/out.xlsx").active
print(ws["A1"].fill.fgColor.rgb, ws["B1"].fill.fgColor.rgb, ws["C1"].fill.fill_type, ws["A4"].value, ws["A2"].value)
"#;
    let out = session
        .exec(ExecRequest::new(["python3", "-c", script]), EXEC_TIMEOUT)
        .await
        .unwrap();
    assert_eq!(out.exit_code, Some(0), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout).trim(), "FFFFFF00 FFFFFF00 None A001 說明");

    session.stop().await.unwrap();
}

/// The tool image ships python-docx and unzip: under the platform's
/// hardening (read-only root filesystem, no network, so no `pip install`)
/// a docx can be written, read back, and listed with `unzip`.
#[tokio::test]
async fn python_docx_and_unzip_work_offline() {
    if common::skip_without_docker() {
        return;
    }
    ensure_tool_image();
    let prefix = format!("adx{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
    let data_dir = tempfile::tempdir().unwrap();
    let mut config = SandboxConfig::new(TOOL_IMAGE, data_dir.path());
    config.runtime = agents_sandbox::test_runtime();
    config.network = format!("agents-adx-{prefix}");
    config.instance = prefix.clone();
    let _cleanup = Cleanup(prefix.clone(), config.network.clone());
    let sandbox = DockerToolSandbox::connect(config)
        .unwrap()
        .with_egress_probe(std::sync::Arc::new(AssumeEgressIsolated));
    let mut agent = agent_spec(&format!("{prefix}-dx"));
    agent.workspace_dir = data_dir
        .path()
        .join("agents")
        .join(agent.id.as_str())
        .join("workspace");
    let session = sandbox
        .start(&agent, RunId::new(), NetworkMode::None)
        .await
        .unwrap();

    let script = r#"
from docx import Document
d = Document(); d.add_paragraph("照護計畫")
d.save("/workspace/plan.docx")
print(Document("/workspace/plan.docx").paragraphs[0].text)
"#;
    let out = session
        .exec(ExecRequest::new(["python3", "-c", script]), EXEC_TIMEOUT)
        .await
        .unwrap();
    assert_eq!(out.exit_code, Some(0), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout).trim(), "照護計畫");

    let out = session
        .exec(
            ExecRequest::new(["unzip", "-Z1", "/workspace/plan.docx"]),
            EXEC_TIMEOUT,
        )
        .await
        .unwrap();
    assert_eq!(out.exit_code, Some(0), "{}", text(&out.stderr));
    assert!(
        text(&out.stdout).lines().any(|l| l == "word/document.xml"),
        "{}",
        text(&out.stdout)
    );

    session.stop().await.unwrap();
}

/// The tool image ships Noto CJK fonts with a prebuilt fontconfig cache:
/// under the platform's hardening (read-only root filesystem, no network)
/// a Traditional Chinese sans-serif request resolves to Noto Sans CJK, so
/// charts rendered in the sandbox (e.g. matplotlib) can show Chinese text.
#[tokio::test]
async fn cjk_fonts_resolve_offline() {
    if common::skip_without_docker() {
        return;
    }
    ensure_tool_image();
    let prefix = format!("acj{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
    let data_dir = tempfile::tempdir().unwrap();
    let mut config = SandboxConfig::new(TOOL_IMAGE, data_dir.path());
    config.runtime = agents_sandbox::test_runtime();
    config.network = format!("agents-acj-{prefix}");
    config.instance = prefix.clone();
    let _cleanup = Cleanup(prefix.clone(), config.network.clone());
    let sandbox = DockerToolSandbox::connect(config)
        .unwrap()
        .with_egress_probe(std::sync::Arc::new(AssumeEgressIsolated));
    let mut agent = agent_spec(&format!("{prefix}-cj"));
    agent.workspace_dir = data_dir
        .path()
        .join("agents")
        .join(agent.id.as_str())
        .join("workspace");
    let session = sandbox
        .start(&agent, RunId::new(), NetworkMode::None)
        .await
        .unwrap();

    let out = session
        .exec(
            ExecRequest::new(["fc-match", "-f", "%{family[0]}", "sans-serif:lang=zh-tw"]),
            EXEC_TIMEOUT,
        )
        .await
        .unwrap();
    assert_eq!(out.exit_code, Some(0), "{}", text(&out.stderr));
    assert!(
        text(&out.stdout).starts_with("Noto Sans CJK"),
        "{}",
        text(&out.stdout)
    );

    session.stop().await.unwrap();
}

/// The tool image ships matplotlib with a system matplotlibrc (Agg backend,
/// Noto Sans CJK as the default sans-serif): under the platform's hardening
/// (read-only root filesystem, no network, so no `pip install`) a chart
/// with Chinese labels renders to PNG without missing-glyph warnings, and
/// `file` identifies it.
#[tokio::test]
async fn matplotlib_renders_cjk_offline() {
    if common::skip_without_docker() {
        return;
    }
    ensure_tool_image();
    let prefix = format!("amp{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
    let data_dir = tempfile::tempdir().unwrap();
    let mut config = SandboxConfig::new(TOOL_IMAGE, data_dir.path());
    config.runtime = agents_sandbox::test_runtime();
    config.network = format!("agents-amp-{prefix}");
    config.instance = prefix.clone();
    let _cleanup = Cleanup(prefix.clone(), config.network.clone());
    let sandbox = DockerToolSandbox::connect(config)
        .unwrap()
        .with_egress_probe(std::sync::Arc::new(AssumeEgressIsolated));
    let mut agent = agent_spec(&format!("{prefix}-mp"));
    agent.workspace_dir = data_dir
        .path()
        .join("agents")
        .join(agent.id.as_str())
        .join("workspace");
    let session = sandbox
        .start(&agent, RunId::new(), NetworkMode::None)
        .await
        .unwrap();

    let script = r#"
import os
import matplotlib.pyplot as plt
from matplotlib import font_manager as fm
fig, ax = plt.subplots()
ax.bar(["細心觀察", "耐心同理"], [3, -1])
ax.set_title("特質落點")
fig.savefig("/workspace/chart.png")
print(plt.get_backend())
print(fm.findfont(fm.FontProperties(family=["sans-serif"])))
print(os.path.getsize("/workspace/chart.png") > 0)
"#;
    let out = session
        .exec(
            ExecRequest::new(["python3", "-W", "error::UserWarning", "-c", script]),
            EXEC_TIMEOUT,
        )
        .await
        .unwrap();
    assert_eq!(out.exit_code, Some(0), "{}", text(&out.stderr));
    let stdout = text(&out.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(
        lines.first().map(|l| l.to_ascii_lowercase()),
        Some("agg".into()),
        "{stdout}"
    );
    assert!(
        lines.get(1).is_some_and(|l| l.contains("NotoSansCJK")),
        "{stdout}"
    );
    assert_eq!(lines.get(2), Some(&"True"), "{stdout}");

    // `file` is installed (agents check a chart's type with it).
    let out = session
        .exec(
            ExecRequest::new(["file", "-b", "/workspace/chart.png"]),
            EXEC_TIMEOUT,
        )
        .await
        .unwrap();
    assert_eq!(out.exit_code, Some(0), "{}", text(&out.stderr));
    assert!(
        text(&out.stdout).starts_with("PNG image data"),
        "{}",
        text(&out.stdout)
    );

    session.stop().await.unwrap();
}
