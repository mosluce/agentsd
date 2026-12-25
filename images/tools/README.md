# Tool image

Agent 執行時，平台在自己的進程內呼叫模型（tool loop）；模型要求的 sandbox 工具（`bash`、檔案檢視／編輯）則在由這個 image 建立的 container 中以 `docker exec` 執行。每次執行一個長存 container（`sleep infinity` + init），執行結束即移除。詳見 [docs/sandbox.md](../../docs/sandbox.md) 的「Tool sandbox」一節。

| 項目 | 內容 |
|---|---|
| Base image | `debian:bookworm-20261027-slim`（固定日期 tag） |
| 套件 | `bash`、`coreutils`、`findutils`、`fontconfig`、`fonts-noto-cjk`、`git`、`curl`、`ca-certificates`、`file`、`python3`、`python3-docx`、`python3-openpyxl`、`python3-pip`、`unzip`（Debian bookworm 套件），另有 PyPI 的 `matplotlib` 及其相依套件（`numpy`、`pillow` 等，版本全部固定在 `requirements.txt`，以 `--no-deps` 安裝；Debian 的 `python3-matplotlib` 會連帶裝進 Tk、scipy、gcc、libboost-dev，layer 多約 900 MB，wheel 只多約 180 MB）。`openpyxl` 讓 Agent 不必連網就能讀寫 xlsx 並保留儲存格格式，`python-docx` 讀寫 docx（搭配 `gdrive_download_file`／`gdrive_upload_file`，見 docs/google-drive-setup.md）；`$HOME` 每次執行都會清空，`pip install --user` 的套件不會保留，所以常用的放進 image。`unzip` 用來直接檢視 docx/xlsx/pptx 的 XML，`file` 用來確認產出的檔案類型（例如圖表 PNG）。`fonts-noto-cjk`（Noto Sans/Serif CJK）讓在 sandbox 產生的圖表與文件能顯示中日韓文字（例如 matplotlib 圖表），`fontconfig` 提供 `fc-list` 並在 build 時建好字型快取；image 約增加 100 MB（未壓縮）。`matplotlibrc`（由 `MATPLOTLIBRC` 指向）設定 Agg backend、預設字型 Noto Sans CJK TC，Agent 不需額外設定就能畫出中文圖表；平台的 system prompt（`crates/agent-loop/src/prompt.rs` 的「# Environment」）列出這些預裝工具並說明已預設中文字型，改這裡的套件時要一併更新 |
| 使用者 | `agent`，uid/gid `1000`，home `/home/agent`（只在 `docker run` 未指定 `--user` 時使用） |
| 工作目錄 | `/workspace`（Agent 的工作目錄 bind mount 於此） |

**不包含**：Claude Code / Codex 等 agent CLI、Node.js、模型 SDK，也不含任何憑證。模型憑證只存在於平台進程，container 內看不到。

平台建立 container 時另外套用（見 `agents-sandbox`）：

- root filesystem 唯讀，`/tmp` 是每次執行獨立的 tmpfs，`HOME=/tmp`（image 內的 `/home/agent` 在執行時不可寫，也不再掛 home volume）；
- 以平台本身的 uid:gid 執行（平台以 root 執行時改用 `1000:1000`）、`cap-drop ALL`、`no-new-privileges`、Agent 的資源上限；
- 以平台的 uid 執行時，該 uid 通常在 `/etc/passwd` 中沒有對應項目。映像內的工具不需要它：`HOME` 由平台設定，git 的作者身分以 `git config user.name` / `user.email` 設定，`pip install --user` 安裝到 `$HOME`（tmpfs）。因為 root filesystem 唯讀、Debian 又把系統 Python 標示為 externally managed（PEP 668），image 設定 `PIP_BREAK_SYSTEM_PACKAGES=1` 讓 `--user` 安裝可用；系統 site-packages 仍無法寫入。這些行為由 `crates/sandbox/tests/workspace_permissions.rs` 驗證；
- 預設沒有網路（`network_mode none`），Agent 設定 `network = "egress"` 時才接到 `agents-net`。

## Build

```sh
docker build -t agents-tools:dev images/tools
```

正式部署請用帶版本的 tag（例如 `agents-tools:0.1.0`），並在平台設定中指向該 tag。

驗證內容：

```sh
docker run --rm agents-tools:dev sh -c 'id; python3 --version; curl --version | head -1; command -v claude codex || echo no-cli'
```

`crates/sandbox/tests/tool_sandbox.rs` 的整合測試在 `agents-tools:dev` 不存在時會自動 build。

## 更新

更新 base image 時，修改 `Dockerfile` 的 `FROM` 日期 tag 並同步更新上表，以新 tag build。要加入新工具時，只加入通用、不需要憑證的工具；PyPI 套件寫進 `requirements.txt` 並固定所有版本（含相依套件，選發布至少兩週的版本）；需要憑證的功能應做成平台端工具（在平台進程中執行），不要放進這個 image。
