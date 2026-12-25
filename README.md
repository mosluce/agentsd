# agents-hosting

開源的多租戶 Agent 託管平台。營運者架設一個 `agentsd`、支付模型費用，以邀請碼開放給租戶；每個租戶（console 中稱為 workspace）在 web console 登記自己的 Discord bot、建立自己的 Agent。平台自己跑 agent loop：在平台進程內呼叫模型（Anthropic API 或 Amazon Bedrock），模型要求的 `bash`、檔案編輯等工具則在每次執行專屬的 Docker sandbox 中執行。Agent 透過訊息通道（Discord，以及平台共用的 LINE 官方帳號）對話，使用連接器（MVP：Google Drive）存取資料，並支援定時任務。

> 狀態：開發中。gVisor（`runsc`）sandbox 已成為 tool container 的預設 runtime。

## 特色

- **多租戶隔離**：所有租戶資料的讀寫都由型別強制帶租戶範圍；每個租戶有自己的 bot、Agent、綁定、排程、用量與額度，跨租戶存取一律當作不存在。每個 Agent 有獨立的工作目錄、對話歷史、連接器憑證，工具在各自的 container 中執行。
- **自助式 web console**：租戶以 Discord 登入，管理 bot、允許的 server、Agent（變更不需重啟即生效）、成員與用量；英文、繁體中文、日文介面。
- **平台付費的模型**：模型呼叫由平台以 API key（Anthropic）或 AWS 憑證（Bedrock）進行，平台憑證的用量以單一平台模型與價格計費（workspace 自帶 Key 不計價），每個租戶有月度額度與併發上限，營運者以 `agentsd usage` 查詢。不使用任何 Claude / ChatGPT 訂閱登入。
- **可插拔 adapter**：訊息通道、連接器皆為 adapter，未來可加入 LINE、Messenger、Slack、GitHub 等。
- **最小權限的 Google Drive**：只申請 `drive.file`，由使用者以 Google Picker 明確挑選 Agent 可存取的檔案；Drive 工具在平台進程內執行，Google 憑證不會進入 container。

## 合規與使用限制

本專案的模型呼叫一律使用**平台持有的 API 憑證**：

- 使用 Anthropic API 時，費用由架設者的 Anthropic API 帳號支付；使用 Amazon Bedrock 時，由架設者的 AWS 帳號支付。
- 平台**不使用、不讀取、不儲存**任何訂閱方案（Claude Pro / Max、ChatGPT）的登入憑證，也沒有登入步驟。
- 模型憑證只存在平台進程（環境變數或 AWS credential chain），不會進入 Agent 的 sandbox container、log 或錯誤訊息。
- 租戶的 bot token 以主金鑰加密存在資料庫，只交給 Discord client，不會進入 sandbox、log 或 console 畫面（只顯示遮罩）。
- 你讓他人使用你架設的實例時，請自行確認 Anthropic（或 AWS）的服務條款與使用政策，並留意模型用量的成本；每租戶的月度額度與用量計費資料可協助你控制與分攤費用。

## 角色

| 角色 | 是誰 | 用什麼 | 做什麼 |
|---|---|---|---|
| 營運者 | 架設平台的人 | 主機上的 `agentsd` CLI 與設定檔 | 部署、設定模型 provider、平台模型與價格、發邀請碼（`agentsd invite create`）、停權 / 恢復租戶、調整額度與併發、查詢用量（`agentsd tenant …`、`agentsd usage`） |
| 租戶 owner | 用邀請碼建立 workspace 的人 | web console（Discord 登入） | 登記 bot、允許 server、建立與修改 Agent、管理成員（新增 admin、升級 owner）、查看用量、刪除 workspace |
| 租戶 admin | owner 加入的成員 | web console 與 Discord slash commands | 管理 bot、server 與 Agent，在 Discord `/agent bind`、`/schedule`、`/drive`（不能管理成員或刪除 workspace） |
| 使用者 | 租戶 Discord server 中的成員 | Discord | 在綁定 Agent 的 channel 與 Agent 對話 |

## 架構概覽

```
營運者 ── agentsd invite | tenant | usage ──► SQLite（tenant_events）
                                                │ 每 2 秒輪詢
租戶 owner / admin ── 瀏覽器 ──► web：/console ──┤ 同進程事件
                                                ▼
agentsd run
├─ TenantEventHub ──► BotSupervisor（每個租戶一條 Discord gateway 連線）
│                      ├─ 租戶 A 的 bot ──► 訊息帶租戶 A ─┐
│                      └─ 租戶 B 的 bot ──► 訊息帶租戶 B ─┤
├─ scheduler（所有租戶的排程；RunGate：停權 / 額度 / Agent）┤
│                                                         ▼
├─ AgentRunner ◄── AgentDirectory（共用、熱更新）· QuotaTracker · RunLimiter
│   └─ agent-loop ──► model provider ──► Anthropic API / Bedrock
│        ├─ 平台工具（gdrive_*，在平台進程內執行）
│        └─ tool sandbox（每次執行一個 container：bash、檔案編輯）
└─ store（SQLite：所有查詢帶租戶範圍；bot token 與憑證以主金鑰加密）
```

- 每個租戶的 bot 連線只處理該租戶的訊息：綁定、Agent、管理者、允許的 server 都只在該租戶內查找，回覆也經由該租戶自己的 bot 送出。
- console 的變更寫入共用的 `AgentDirectory` 並在同一個進程內通知 bot 與 runner，所以不需要重啟；營運者 CLI 是另一個進程，它寫入 `tenant_events`，daemon 每 2 秒輪詢一次（停權後 2 秒內 bot 下線、執行中的 run 被取消）。

一次執行：載入該對話的歷史 → 呼叫模型 → 模型要求工具時，sandbox 工具以 `docker exec` 在該次執行的 container 內執行、平台工具在平台進程內執行 → 結果回給模型，直到得到最終回覆。詳見 [docs/agent-loop.md](docs/agent-loop.md)。

| crate | 職責 |
|---|---|
| `core` | 領域型別、adapter traits、設定載入、Tool / ToolSandbox 介面 |
| `model` | 模型 provider（Anthropic API、Bedrock）與模型目錄 |
| `agent-loop` | tool loop、sandbox 工具、歷史與用量計量 |
| `store` | SQLite、migrations、加密、對話與用量紀錄 |
| `tenancy` | 租戶相關的執行期服務：Agent 目錄（快取與熱更新、工作目錄）、每租戶月度額度、全域與每租戶併發上限、`TenantEvent` |
| `sandbox` | 以 Docker 建立 tool sandbox（每次執行一個 container，預設 gVisor `runsc`）、資源上限、egress 網路 |
| `channel-discord` | 每租戶一條 Discord 連線（`BotSupervisor`）、bot token 登記、slash commands |
| `connector-gdrive` | Google OAuth、Picker、`gdrive_*` 工具 |
| `scheduler` | cron 排程 |
| `web` | web console（伺服器端渲染、Discord OAuth 登入、三語系）、Drive OAuth callback 與 Picker 頁面 |
| `agentsd` | daemon（從資料庫組裝、事件輪詢）與營運者 CLI（`run`、`invite`、`tenant`、`usage`） |

## 文件

- [部署](docs/deployment.md)、[設定](docs/configuration.md)、[測試用 tunnel](docs/dev-tunnel.md)
- [Web console](docs/console.md)、[Console UX 設計](docs/console-ux.md)
- [Discord 設定](docs/discord-setup.md)、[LINE 設定](docs/line-setup.md)、[Google Drive 設定](docs/google-drive-setup.md)
- [Agent loop](docs/agent-loop.md)、[模型 provider](docs/model-provider.md)
- [執行環境（tool sandbox，gVisor）](docs/sandbox.md)、[定時任務](docs/scheduling.md)
- [端對端驗證清單](docs/e2e-checklist.md)

## 開發

```sh
cargo build --workspace
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all --check
```

需求：Rust 1.94+、Docker（sandbox 相關測試會建立帶平台 label 的 container 與 network）。

Docker Desktop / OrbStack 不會執行部分 Linux 專屬行為（網路隔離、uid 對應、OOM）。在 macOS 上請另外用 Lima 跑原生 Linux 測試：`scripts/test-linux.sh`（一次性設定見腳本開頭）。

### 執行

```sh
docker build -t agents-tools:dev images/tools   # tool image（bash、git、curl、python3；不含任何 agent CLI）

cp agents.example.toml agents.toml              # 依 docs/configuration.md 修改（[model_provider] 含 model 與 price、[console]；macOS 開發改 [sandbox] runtime = "runc"）
export DISCORD_CLIENT_SECRET=...                # console 登入用的 Discord OAuth app（docs/deployment.md）；祕密只從環境變數讀取
export AGENTS_MASTER_KEY="$(openssl rand -base64 32)"   # 請固定保存，遺失後已加密的 bot token 與 Drive 憑證無法解密
export AGENTS_LINK_SIGNING_KEY="$(openssl rand -hex 32)"
export ANTHROPIC_API_KEY=...                    # kind = "anthropic" 時；Bedrock 見 docs/configuration.md
export GOOGLE_CLIENT_SECRET=...                 # 只有設定 [google] 時需要

cargo run -p agentsd -- run                     # 設定檔預設為 ./agents.toml，可用 --config 或 AGENTS_CONFIG 指定
cargo run -p agentsd -- invite create --expires-in 7d   # 給租戶的一次性邀請碼（只顯示一次）
cargo run -p agentsd -- tenant list
cargo run -p agentsd -- usage --tenant <tenant-id> --from 2026-11-01 --to 2026-11-30   # 某個租戶的模型用量與費用（UTC 日期）
```

租戶用邀請碼在 `<public_url>/console` 建立 workspace，接著依 [docs/discord-setup.md](docs/discord-setup.md) 登記 bot、建立 Agent。

`agentsd run` 依序：驗證設定與祕密（平台模型啟動時檢查、Agent 的模型改在每次執行時檢查）、確認模型 provider 憑證可用、建立 `data_dir`（`0700`）、開啟資料庫、檢查 container 引擎與 tool image（引擎無法連線、socket 不存在或 image 缺少時只發出警告，Agent 需要 sandbox 工具時回報「執行環境不可用」；修復後需重新啟動 `agentsd`）並清理遺留 container、從資料庫載入所有租戶的 Agent、完成先前中斷的 workspace 刪除、為每個已登記 bot 且未停權的租戶開 Discord 連線、啟動 web（console 與 Drive 路由，`[server] listen`）、排程器與 `tenant_events` 輪詢。收到 SIGINT / SIGTERM 時停止接收新工作，等待執行中的 run 最多 `run_timeout_secs`（再按一次 Ctrl-C 立即停止），之後停止並移除所有帶平台 label 的 container。因訊號停止時 exit code 為 0；若 bot supervisor 或 web server 發生致命錯誤，平台同樣走上述關閉流程，但以非 0 exit code 結束，讓 systemd / Docker 的 on-failure 重啟策略生效。日誌層級以 `RUST_LOG` 調整（預設 `info`）。

限制：同一個 Docker 引擎上只能跑一個 `agentsd`。所有行程共用同一組 container label（instance `default`）與 network `agents-net`，啟動與關閉時的清理會移除彼此的 run container。

## 授權

以 [MIT](LICENSE-MIT) 或 [Apache-2.0](LICENSE-APACHE) 雙授權，擇一適用。
