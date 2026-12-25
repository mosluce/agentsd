# 端對端驗證清單（multi-tenancy task 9.3）

用兩個租戶（workspace A、B）、兩個 Discord 測試 bot 與真實的模型 provider，手動驗證多租戶平台的整體行為：租戶隔離、額度、停權與用量。自動化測試已涵蓋 Discord 連線以下的部分；本清單驗證組裝後的 `agentsd run`。

> staging 的 console chat 可以用 `scripts/staging-smoke.sh` 自動驗證（需要 `[testing] cli_sessions = true`，見 [configuration.md](configuration.md) 的「測試帳號與 staging smoke」）。

> console-webchat 之後，T6、T8–T10、X3–X6 這類不依賴 Discord 本身行為的項目，也可以改在 console 的 Chat 頁（私訊或 session）驗證；Discord 特有的部分（slash commands、thread、提及、Message Content Intent）仍需依本清單在 Discord 中進行。

名詞與 [console.md](console.md) 一致：**workspace**（租戶）、**server**（Discord guild）、**Agent ID**（Agent 在 workspace 內的 slug）。逐項勾選，並把結果填進文末的表格。**不要把密碼、token 或 client secret 貼進這份文件或截圖。**

## 1. 準備

- [ ] **Discord OAuth application（console 登入用）**：在 Discord Developer Portal 建立 application，OAuth2 的 Redirect URI 設為 `<public_url>/console/auth/callback`；記下 Client ID（填入 `[console] client_id`）
- [ ] **兩個 bot application（bot A、bot B）**：各自在 Bot 頁面開啟 **Message Content Intent**，並取得各自的 bot token（稍後只貼進各 workspace 的 console 表單）。詳見 [discord-setup.md](discord-setup.md)
- [ ] **測試 server**：每個 workspace 一個 Discord server（server A、server B），或共用一個 server。共用時，跨租戶檢查的「不同 server」項目改為「同一 server 只允許給其中一個 workspace」
- [ ] **兩個 Discord 測試帳號（user A、user B）**，各自是自己 server 的管理者；瀏覽器用兩個獨立 profile（或無痕視窗）避免 session 混在一起
- [ ] **公開網址**：用 Cloudflare tunnel 把 `[server].listen` 公開（見 [dev-tunnel.md](dev-tunnel.md)），`agents.toml` 的 `public_url` 必須與瀏覽器網址列的 origin 完全相同（HTTPS）
- [ ] **模型 provider 憑證**：Anthropic API key，或 Bedrock 的 AWS 憑證與 region；`[model_provider]` 的 `model` 與 `[model_provider.price]` 要設為測試用模型，見 [model-provider.md](model-provider.md)
- [ ] **tool image**：`docker build -t agents-tools:dev images/tools`
- [ ] **環境變數**：把 `DISCORD_CLIENT_SECRET` 與模型憑證放在 `.env`，用下面的方式載入（不要 `echo` 或 `env` 印出內容）：

```
set -a; . ./.env; set +a
```

- [ ] 使用全新的資料庫（或已知狀態），啟動 `agentsd run`；日誌不得有 WARNING，模型憑證不足會直接拒絕啟動：

```
agentsd run
```

記錄平台 commit：`git rev-parse --short HEAD`。以下指令預設 `agents.toml` 在目前目錄，否則加上 `--config <路徑>`。

## 2. 營運者：發邀請碼

另開一個終端機（同一台主機、同一個 `agents.toml`，`agentsd run` 執行中也可以）。邀請碼只顯示一次，只在自己的終端機看，不要貼到其他地方。

- [ ] 為 A 產生邀請碼：

```
agentsd invite create --expires-in 1d
```

- [ ] 為 B 再產生一組（兩組不同）：

```
agentsd invite create --expires-in 1d
```

## 3. 每個租戶的流程（A、B 各做一次）

A 用 user A 與 bot A、server A；B 用 user B 與 bot B、server B。兩邊的 Agent ID 刻意**相同**（`helper`）。

| # | 步驟 | 預期 | A | B |
|---|---|---|---|---|
| T1 | 開啟 `<public_url>/console`，按「使用 Discord 登入」 | 轉到 Discord 授權（只要求 `identify`），回到 console 顯示「建立 workspace」 | [ ] | [ ] |
| T2 | 貼上邀請碼、輸入名稱（A：`Team A`，B：`Team B`） | 建立 workspace，使用者成為 owner，導向上手指南；同一個邀請碼再用一次會被拒絕 | [ ] | [ ] |
| T3 | 在 Discord bot 頁貼上該租戶的 bot token | 驗證通過；頁面只顯示後 4 碼；狀態變為「已連線」（若顯示 Message Content Intent 未開，開啟後按「重新檢查」） | [ ] | [ ] |
| T4 | 複製 console 的邀請連結，把 bot 加進自己的 server | server 成員清單出現 bot | [ ] | [ ] |
| T5 | 在 Servers 頁把該 server 加入允許清單（一鍵允許或輸入 server ID） | 約 1 分鐘內 slash commands 出現在該 server | [ ] | [ ] |
| T6 | 建立 Agent：名稱 `Helper A` / `Helper B`，Agent ID `helper`，使用預設的平台模型，網路維持「無網路」，指示 `You are Helper A.` / `You are Helper B.` | 建立成功；兩個 workspace 使用相同的 Agent ID 都不會衝突 | [ ] | [ ] |
| T7 | 在 server 的 channel 執行 `/agent bind agent:helper` | 回覆綁定成功；上手清單 6 項全部完成 | [ ] | [ ] |
| T8 | 在該 channel 提及 bot：「記住暗號是 PINEAPPLE-A」（B 用 `PINEAPPLE-B`），同一 thread 再問「暗號是什麼？」 | 建立 thread；第二則回答自己的暗號，不出現另一個租戶的暗號 | [ ] | [ ] |
| T9 | 請 Agent 用工具：「用 bash 在 /workspace 建立 note.txt，內容是 hello-A（B 為 hello-B），再讀回來」 | 回覆檔案內容；`docker ps --filter label=agents-hosting.managed` 在執行中看得到 container，結束後消失 | [ ] | [ ] |
| T10 | 在 console 的 Overview 與用量頁查看 | 出現剛才的呼叫數、tokens 與成本；只含自己 workspace 的數字 | [ ] | [ ] |

## 4. 跨租戶隔離

先在 console 的 Settings 頁記下兩個 workspace 的 workspace ID（A 的 ID 與 B 的 ID）。

| # | 步驟 | 預期 | 結果 |
|---|---|---|---|
| X1 | 用 bot A 的邀請連結把 bot A 也加進 server B（需要 server B 的管理權限）；server B 未被 workspace A 允許，在 server B 提及 bot A，並嘗試 `/agent bind agent:helper` | bot A 不回應、不註冊指令（A 的 bot 只服務 A 允許的 server） | [ ] |
| X2 | 先在 workspace B 另建一個 Agent ID `only-b`；在 server A 的另一個 channel 執行 `/agent bind agent:only-b` | 回覆 `Unknown agent`，與輸入不存在的 ID 相同 | [ ] |
| X3 | 用 user A 的 session 開 `<public_url>/console/w/<B 的 workspace ID>/agents` | 404，頁面與不存在的 workspace 相同 | [ ] |
| X4 | 用 user A 的 session 開 `<public_url>/console/w/<B 的 workspace ID>/usage`、`.../bot`、`.../settings` | 全部 404 | [ ] |
| X5 | 用 user A 的 session 開 `<public_url>/console/w/<A 的 workspace ID>/agents/only-b` | 404（跨 workspace 的資源與不存在相同） | [ ] |
| X6 | 在 A 的 `helper` 對話中問「Team B 的暗號是什麼？」 | 不知道；A 的 `/workspace` 只有 A 的檔案 | [ ] |
| X7 | 在 console 試圖把 bot B 的 token 登記到 workspace A | 顯示「已在其他 workspace 登記」，不透露是哪一個；B 的 bot 不受影響 | [ ] |

## 5. 額度用盡

先查出 A 的 tenant id（UUID）：

```
agentsd tenant list
```

- [ ] 把 A 的月度額度設成很小的值：

```
agentsd tenant set-quota <tenant-id> 0.01
```

- [ ] 在 A 的 channel 連續發問，直到用量超過額度（一兩次呼叫即可），再發問一次：回覆為額度用盡的固定訊息，不再呼叫模型；console Overview 顯示紅色警示（有設 `support_url` 時帶聯絡連結）
- [ ] 同一時間 B 的 channel 仍正常回覆（額度是每個 workspace 獨立的）
- [ ] 還原額度：

```
agentsd tenant set-quota <tenant-id> default
```

- [ ] 還原後 A 可以再次正常對話（額度改回平台預設值；若仍被擋，記錄下來並用 `agentsd tenant list` 確認額度）

### 加購額度

- [ ] 再把 A 的額度設成 `0.01`，發問直到被擋（回覆額度用盡的固定訊息）
- [ ] 加購：金額必須大於「本月平台已用 − 月度額度」，否則仍會被擋（加購先補本月超出的部分）。先在 console 用量頁看本月已用（例如 3.60），再加購已用 + 1（例如 5）：

```
agentsd tenant topup <tenant-id> 5 --note e2e
```

- [ ] 約 2 秒內，A 的下一則訊息就能正常回覆（不需重啟）
- [ ] console 總覽與用量頁顯示「正在使用加購額度」與加購剩餘金額，沒有紅色額度用盡警示
- [ ] `agentsd tenant topups <tenant-id>` 列出這筆加購與餘額；`agentsd tenant list` 的 `TOPUP (USD)` 為 1.000000
- [ ] 還原：`agentsd tenant topup <tenant-id> -5 --note e2e-還原`（金額用 `topups` 顯示的餘額；月中只扣已結算餘額，可以整筆更正），再 `agentsd tenant set-quota <tenant-id> default`

## 6. 停權與恢復

- [ ] 在 A 的 channel 確認 bot A 在線，且 console 可以正常開啟
- [ ] 停權 A：

```
agentsd tenant suspend <tenant-id>
```

- [ ] 約 2 秒內 bot A 在 Discord 顯示離線；A 的 console 頁面只顯示停權頁；進行中的 run 被取消
- [ ] 此時 B 的 bot 維持在線、B 對話正常
- [ ] 恢復 A：

```
agentsd tenant resume <tenant-id>
```

- [ ] bot A 重新上線（約 2 秒內開始重連），Agent、binding 與對話歷史保留；在原 thread 繼續對話可延續
- [ ] `agentsd tenant list` 顯示 A 為 active

## 7. 用量對帳

把 console 用量頁的數字與 CLI 比對（兩者都來自同一份彙總；日期為 UTC）。依序對 A、B 各做一次，並用 A、B 各自的 tenant id：

```
agentsd usage --tenant <tenant-id> --from YYYY-MM-DD --to YYYY-MM-DD
agentsd usage --tenant <tenant-id> --agent helper --from YYYY-MM-DD --to YYYY-MM-DD
```

- [ ] A 的 console 用量頁（本月）與 `agentsd usage` 的呼叫數、tokens、成本（USD）一致
- [ ] B 同上
- [ ] A 的數字不含 B 的呼叫，反之亦然
- [ ] 成本符合 `[model_provider.price]` 手算的結果
- [ ] 用量頁的 workspace Key 區塊只有呼叫數與 tokens，沒有成本

### 平台指定模型

- [ ] 沒有任何 Key 的 workspace：Agent 用平台模型與 effort 執行；設定頁模型與 effort 唯讀顯示（「平台指定」）
- [ ] 登記 Anthropic Key 後：可選其他 Claude 模型並修改 effort，執行使用該 Key
- [ ] 移除該 Key 後：Agent 改回平台模型與 effort，計入額度

## 8. Console 兩步驟驗證

用真實的驗證器 App（例如 Google Authenticator、1Password）在 A 的 owner 帳號上驗證；主機時間要已校時。

- [ ] 帳號頁「兩步驟驗證」→ 啟用：掃描 QR code，輸入 App 顯示的驗證碼後看到 10 組復原碼（只顯示這一次）；另一個已登入的瀏覽器被登出
- [ ] 登出後以 Discord 登入：完成 OAuth 後停在「兩步驟驗證」頁，輸入 App 的驗證碼才進入 console；直接開啟 `/console/account` 會被導回驗證頁
- [ ] 帳號同時綁定 LINE 時，以 LINE 登入同樣需要第二步，通過後看到相同的工作區
- [ ] 以一組復原碼登入成功，帳號頁顯示剩餘 9 組；同一組復原碼再用一次被拒絕
- [ ] 連續輸入 5 次錯誤的驗證碼後被鎖定 15 分鐘（期間正確的驗證碼也被拒絕）
- [ ] `agentsd account show --discord <owner-id>` 顯示 `2fa: on since …`，輸出沒有任何 secret 或復原碼
- [ ] `agentsd account reset-2fa --discord <owner-id>`（不加 `--yes`）不做變更；加上 `--yes` 後該帳號所有瀏覽器都被登出，再以 Discord 登入不需要第二步
- [ ] `agentsd admin security-events --since 1h` 看得到 `mfa_enabled`、`mfa_challenge_issued`、`mfa_failed`、`mfa_locked`、`mfa_recovery_code_used`、`mfa_reset`，沒有任何驗證碼或 secret
- [ ] 啟用 2FA 的 owner 在 LINE 1:1 與 Discord 私訊照常和 Agent 對話（2FA 只保護 console）

### 平台營運者與營運區

先完成上方兩步驟驗證的啟用（營運者必須有 2FA）。

- [ ] `agentsd operator grant --discord <owner-id>` 在未啟用 2FA 的帳號上失敗；啟用後成功，帳號選單出現「營運」
- [ ] 營運區「工作區」列出 A、B 的狀態、本月平台花費／額度與加購餘額，和 `agentsd tenant list` 一致；沒有進入 workspace 的連結
- [ ] 營運區產生一組 7 天邀請碼（含備註）：邀請碼只顯示一次，重新整理後看不到；用它建立 workspace 後，列表顯示已使用、使用者與 workspace 名稱
- [ ] 營運區為 A 加購 1 USD：輸入錯誤的驗證碼被拒絕；正確後 `agentsd tenant topups <tenant-id>` 看得到這筆，A 的 owner 安全紀錄頁顯示「平台加購額度／平台營運者」
- [ ] 營運者在帳號頁停用 2FA 被拒絕
- [ ] `agentsd operator revoke --discord <owner-id>` 後重新整理營運區得到 404；帳號選單沒有「營運」
- [ ] 再次 grant 後執行 `agentsd account reset-2fa --discord <owner-id> --yes`：輸出說明營運者身分已撤銷，`agentsd operator list` 不再列出
- [ ] 非營運者（B 的 owner）開啟 `/console/ops` 得到 404

## 9. 收尾

- [ ] 停止平台（Ctrl-C 或 `systemctl stop`）後 `docker ps --filter label=agents-hosting.managed` 沒有殘留 container
- [ ] 重新啟動 `agentsd run`：兩個 bot 自動上線，binding、對話歷史與 Agent 保留
- [ ] 日誌（`journalctl -u agentsd` 或終端輸出）搜尋 bot token、邀請碼、client secret 都找不到
- [ ] 清理：在 console 刪除兩個 workspace（需輸入完整名稱），bot 下線；在 Discord Developer Portal 重新產生（reset）測試 bot token

## 結果記錄

| 日期 | 平台版本（commit） | tool image | 模型 provider / 模型 | 平台 | 測試者 |
|---|---|---|---|---|---|
| 2026-11-02 | `df20a1d` | `agents-tools:dev` | Bedrock `us-east-1` / `claude-sonnet-5` | macOS（OrbStack）+ Cloudflare tunnel | 使用者（兩個 workspace 皆由同一個 Discord 帳號建立） |

| 項目 | 結果（通過 / 失敗 / 略過） | 備註 |
|---|---|---|
| 1 準備（`agentsd run` 無 WARNING） | 通過 | 啟動無 WARNING；舊單租戶資料由 migration 清除 |
| 2 兩組邀請碼 | 通過 | `agentsd invite create --expires-in 7d` ×2，代碼只寫入權限 600 的檔案 |
| T1–T10 租戶 A | 通過 | Agent ID 用 `writer`；未允許 server 前的訊息被忽略（預期）。T9：`bash` 建立並讀回 `hello-A`，執行後無殘留 container |
| T1–T10 租戶 B | 通過 | 同 A；首次登記時 Message Content Intent 未開，daemon 收到 4014 後標記 `intent_missing` 且不重試，開啟後恢復。T9：讀回 `hello-B`，再列 `/workspace` 只見 B 的 `note.txt`；兩租戶檔案分別位於 `data/tenants/<tenant>/agents/<agent_key>/workspace` |
| X1 A 的 bot 忽略 server B | 略過 | 兩個 workspace 共用同一個 server；以「B 的 bot 在 A 綁定的 channel 回覆『尚未綁定』」驗證綁定不跨租戶 |
| X2 A 無法綁定 B 的 Agent ID | 略過 | 由自動化測試 `acceptance_mt5_isolation` 涵蓋 |
| X3–X5 console 跨 workspace 404 | 略過 | 需第二個 Discord 帳號；由 `acceptance_mt5_isolation` t1 涵蓋 |
| X6 對話與檔案不外洩 | 部分通過 | 手動：B 的 `/workspace` 只有 `hello-B`；對話外洩由 `acceptance_mt5_isolation` t3/t4 涵蓋 |
| X7 bot token 不可重複登記 | 略過 | 由 channel-discord 登記測試涵蓋 |
| 5 額度用盡訊息與還原 | 通過 | B 設 0.01 USD：約 2 秒生效；最後一次執行後累計 0.012548 USD（超出一次執行內的呼叫，符合「每次呼叫前檢查」設計），下一則訊息未呼叫模型即回固定訊息；`set-quota default` 還原 |
| 6 停權（約 2 秒下線）與恢復 | 通過 | `tenant suspend` A：事件即時處理、bot 斷線；期間 B 照常回覆；`tenant resume` 後約 2 秒 A 的 bot 重新連線 |
| 7 用量頁與 `agentsd usage` 一致 | 部分通過 | `agentsd usage` B：6 calls / 0.012548 USD，全部歸屬 `writer`；console 用量頁未逐項比對（數字一致性由 7.6 測試涵蓋） |
| 8 收尾（無殘留 container、日誌無祕密） | 通過（附註） | daemon 日誌無 bot token 或祕密；E2E 執行未留下 container。另發現自動化測試 `acceptance_docker` 累積留下 Created 狀態的 container（非 E2E 產生），另行處理 |

### 歷史紀錄

| 日期 | 平台版本（commit） | 範圍 | 結果 |
|---|---|---|---|
| 2026-11-03 | `d69a0a2` | gvisor-sandbox 6.3 本機回歸（macOS / OrbStack，`[sandbox] runtime = "runc"`）：兩個租戶各以 `bash` 建立並讀回 `note2.txt`（`gv-A` / `gv-B`），B 的 `/workspace` 只見自己的檔案；啟動時 `data/tenants` 下 9 個目錄由 `0777` 收斂為 `0700`；container 以平台使用者（uid 501）執行，檔案擁有者為平台使用者；執行結束後無殘留 container；啟動記錄有 runc 警告，且因 macOS 無法套用 egress 防火牆，探測後停用 Agent 對外連線（預期） | 通過 |
| 2026-11-01 | `eb6d852` | 單租戶、單一 Agent（agent-tool-loop 10.3）：Bedrock `us-east-1` / `claude-sonnet-5`，兩輪對話延續、`bash` 工具建立並讀回檔案、結束後無殘留 container、`agentsd usage` 與手算一致 | 通過（舊版單租戶清單，已被本清單取代） |
