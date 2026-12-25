# 設定

平台的設定分成兩部分：

- **設定檔（TOML）**：可以放進版本控制的平台設定。範例見 [`agents.example.toml`](../agents.example.toml)。
- **環境變數**：祕密，只能用環境變數提供，不寫進設定檔。

設定檔只描述平台本身（provider、平台模型與價格、資源上限、租戶預設值、console）。**Agent、Discord bot、允許的 server 與管理者都由各租戶（workspace）在 [web console](console.md) 管理**，存在 `data_dir` 下的 SQLite 資料庫；channel 綁定、對話歷史、模型用量、排程、Google Drive 授權也都在資料庫裡。舊版的 `[[agent]]` 與 `[discord]` 區塊已移除，設定檔中出現任何一個時平台會拒絕啟動，錯誤訊息指出是哪個區塊並說明改由 web console 管理（不會顯示區塊內的值）。

## 環境變數

| 變數 | 必要 | 說明 |
|---|---|---|
| `AGENTS_MASTER_KEY` | 是 | base64 編碼的 32 bytes 金鑰，用來加密儲存的憑證（例如 Google refresh token）。產生方式：`openssl rand -base64 32` |
| `AGENTS_LINK_SIGNING_KEY` | 是 | 簽署限時連結（例如 console 連接 Google Drive / Calendar 的授權連結）用的金鑰。產生方式：`openssl rand -base64 32` |
| `GOOGLE_CLIENT_SECRET` | 有 `[google]` 時必要 | Google OAuth client secret |
| `GITHUB_CLIENT_SECRET` | 有 `[github]` 時必要 | GitHub App 的 client secret |
| `GITHUB_APP_PRIVATE_KEY` / `GITHUB_APP_PRIVATE_KEY_FILE` | 有 `[github]` 時必要其一 | GitHub App 的 private key：PEM 內容，或 PEM 檔的路徑（兩者都有時以 `GITHUB_APP_PRIVATE_KEY` 為準）。見 [github-app-setup.md](github-app-setup.md) |
| `DISCORD_CLIENT_SECRET` | 有 `[console]` 時必要 | web console 登入用的 Discord OAuth client secret（空字串視為未設定） |
| `ANTHROPIC_API_KEY` | `[model_provider] kind = "anthropic"` 時必要 | Anthropic API key（空字串視為未設定） |
| `OPENAI_API_KEY` | 不使用 | 平台不再提供 OpenAI provider，此變數不再被讀取（若仍設定，`agentsd` 只記錄一則警告）。OpenAI 模型只能用 workspace 自己登記的 Key |
| `OPENAI_IMAGE_API_KEY` | `[image_generation] platform = true` 時必要 | 平台自己的 OpenAI 生圖 Key（空字串視為未設定）。只用於生圖，**不會**啟用 OpenAI 對話模型；單獨設定 `OPENAI_API_KEY` 不會啟用平台生圖 |
| `AWS_BEARER_TOKEN_BEDROCK` | `kind = "bedrock"` 且 `auth = "bearer"` 時必要 | Bedrock API key（bearer token） |
| AWS credentials（`AWS_ACCESS_KEY_ID`、`AWS_SECRET_ACCESS_KEY`、`AWS_SESSION_TOKEN`、`AWS_PROFILE` 等） | `kind = "bedrock"` 且 `auth = "sigv4"` 時 | 由標準 AWS credential chain 解析（環境變數、`~/.aws` 設定檔、instance/container role），平台不直接讀取 |

> 遺失 `AGENTS_MASTER_KEY` 會讓已儲存的憑證（租戶的 bot token、Google refresh token）無法解密，必須重新登記與授權。請妥善備份。

租戶自己的 bot token 由各租戶在 console 登記，以 `AGENTS_MASTER_KEY` 加密存進資料庫。唯一的例外是平台共用 bot：啟用 `[shared_bot]` 時，平台讀取 `DISCORD_BOT_TOKEN`（見下方 `[shared_bot]`）；缺少時共用 bot 停用並記錄錯誤，平台仍會啟動。啟用 `[line]` 時，平台另外讀取 `LINE_CHANNEL_SECRET` 與 `LINE_CHANNEL_ACCESS_TOKEN`（見下方 `[line]`），規則相同；設定 `[line_login]` 時讀取 `LINE_LOGIN_CHANNEL_SECRET`（見下方 `[line_login]`），規則也相同。

模型憑證只在平台程序內使用，不會寫入 log、不會出現在錯誤訊息，也不會傳進 Agent 的 tool sandbox。

## 設定檔

### 頂層

| 欄位 | 必要 | 說明 |
|---|---|---|
| `data_dir` | 是 | 資料庫與 Agent 工作目錄的根目錄。相對路徑以設定檔所在目錄為基準 |
| `public_url` | 是 | 對外的 HTTPS 網址（console 登入的 OAuth redirect、Google OAuth redirect 與 Picker 頁面會用到） |

### `[server]`

| 欄位 | 預設 | 說明 |
|---|---|---|
| `listen` | `127.0.0.1:8080` | 對外 Web 頁面的監聽位址，建議放在 TLS reverse proxy 後面 |
| `client_ip_header` | 未設定 | 從哪個 HTTP header 取得真實 client IP（例如 `"CF-Connecting-IP"`）。未設定時使用 TCP 對端位址。**放在 reverse proxy / cloudflared 後面的正式環境一定要設定**：否則對端永遠是 proxy（loopback），所有 client 共用同一個 rate limit bucket，一個人刷就會擋掉所有人，安全紀錄裡的 IP 也都是 proxy。只有確定 header 由可信的 proxy 設定（外部無法直連 listener）時才設 |
| `allow_public_listen` | `false` | `listen` 是非 loopback 位址（例如 `0.0.0.0:8080`）時必須設為 `true`，否則拒絕啟動，避免誤把明文 listener 暴露到對外介面。Docker 部署（見 [deployment.md](deployment.md) 方式 B）需要設定，並只把 port 發佈到主機 loopback |
| `header_read_timeout_secs` | `10` | 讀完 request header 的時限，逾時就斷線（防 slowloris） |
| `request_timeout_secs` | `30` | 單一 request 的整體逾時秒數 |
| `max_body_bytes` | `1048576`（1 MiB） | request body 大小上限（bytes），最小 `65536` |

`listen` 綁在 loopback 且未設定 `client_ip_header` 時，啟動日誌會記錄一則 warning（提醒 proxy 後面所有 client 會共用 rate limit bucket）。

### `[rate_limits]`（選用）

web listener 的 rate limit，以 client IP（見 `client_ip_header`）為單位，使用 token bucket。超過上限回 `429`，並在安全紀錄寫入事件（每個 key 每個時間窗一筆）。

| 欄位 | 預設 | 說明 |
|---|---|---|
| `unauth_per_minute` | `30` | 未登入端點（登入、OAuth callback 等）每分鐘補充的次數 |
| `unauth_burst` | `10` | 未登入端點允許的瞬間突發量 |
| `console_write_per_minute` | `60` | 已登入 console 寫入操作（POST / PUT / DELETE）每分鐘補充的次數 |
| `console_write_burst` | `20` | console 寫入操作的突發量 |
| `max_keys` | `100000` | limiter 追蹤的 key 數量上限（記憶體上限），最小 `1000` |

### `[security]`（選用）

| 欄位 | 預設 | 說明 |
|---|---|---|
| `audit_retention_days` | `180` | 安全紀錄（`security_events`）的保留天數，超過會自動清除，最小 `7` |

### `[trace]`（選用）

每次執行的過程追蹤寫在 `<data_dir>/runs/<tenant_id>/<agent_key>/<YYYY-MM-DD>/<run_id>.jsonl`（日期為執行開始的 UTC 日期），以 `agentsd run show <run_id>` 查看。追蹤不含對話內容，但含工具參數的前 200 個字元，屬敏感資料：目錄權限 `0700`、檔案 `0600`，不要備份到外部。

| 欄位 | 預設 | 說明 |
|---|---|---|
| `enabled` | `true` | 是否寫入追蹤檔；設為 `false` 時執行紀錄（`runs`）與用量照常寫入，只是不產生追蹤檔 |
| `retention_days` | `90` | 追蹤檔的保留天數，超過的日期目錄會自動刪除（執行紀錄與用量不刪），最小 `1` |

### `[testing]`（選用，只用於 staging）

測試帳號與 CLI 簽發的 console session（staging-e2e-session），讓腳本能自動驗證 staging 的 console。**production 不要設定這一段**；設定開啟時，啟動時會記一行 WARN，`agentsd preflight` 也會提醒。

| 欄位 | 預設 | 說明 |
|---|---|---|
| `cli_sessions` | `false` | 是否允許 `agentsd testing` 為測試帳號（`t_…`）簽發 console session，以及 console 是否接受這些 session。關閉時 `agentsd testing` 一律拒絕，已簽發的測試 session 在下一個請求起失效 |
| `session_ttl_secs` | `3600` | 簽發的 session 有效秒數，範圍 `1`–`86400` |

### `[runtime_image]`

| 欄位 | 必要 | 說明 |
|---|---|---|
| `image` | 是 | tool image：Agent 的 `bash` 與檔案編輯工具在這個 image 的 container 中執行（見 `images/tools/README.md`），請使用固定 tag |

### `[sandbox]`（選用）

| 欄位 | 預設 | 說明 |
|---|---|---|
| `runtime` | `"runsc"` | tool sandbox 的 container runtime。`"runsc"` 是 gVisor：sandbox 不與主機共用 kernel 的系統呼叫介面，生產環境必須使用。`"runc"` 是 Docker 的一般 runtime，只用於無法安裝 gVisor 的開發機（macOS / OrbStack 必須設為 `"runc"`），啟動時會記錄一則 WARN 說明不適合多租戶生產環境。其他值是設定錯誤 |
| `orphan_sweep_secs` | `300` | 平台運行期間定期移除殘留執行 container 的間隔秒數，允許 `60`–`600` |
| `container_user` | `"1000:1000"` | 平台**以 root 執行時** tool container 使用的數字 `uid:gid`，工作目錄會 `chown` 給它；uid 與 gid 都不能是 `0`，格式錯誤或為 root 時拒絕啟動。平台以非 root 帳號執行時不使用此值，container 以平台本身的 uid:gid 執行 |
| `dns` | `[]` | 開網路（egress）的 sandbox 使用的 DNS 伺服器 IP 清單。設定時任何 runtime 都使用此清單；留空時：`runc` 用 Docker 內建 resolver；gVisor 無法使用 Docker 內建 resolver（`127.0.0.11`），改用主機的 resolver（`/etc/resolv.conf`，只有 systemd-resolved 的 `127.0.0.53` 時改讀 `/run/systemd/resolve/resolv.conf`；略過 loopback、link-local 與 IPv6），都沒有時退回 `8.8.8.8`、`8.8.4.4` 並記錄 WARN。平台把清單寫成 `<data_dir>/sandbox/resolv.conf`，唯讀掛載到 container 的 `/etc/resolv.conf` |
| `egress_probe_targets` | `[]` | 啟動時 egress 探測額外嘗試連線的 `ip:port` 清單（例如主機私有網段上的資料庫 `"10.0.0.5:5432"`）。探測一定會嘗試 `169.254.169.254:80`、egress bridge gateway 與主機自身位址的平台 web port；清單沒有 RFC 1918 私有位址時，另外嘗試主機 default-route gateway（私有時）或固定的私有位址的 port 80；任一可連到時對外連線停用（見 [sandbox.md](sandbox.md) 的「網路」） |

`runsc` 必須先在 Docker 註冊（安裝步驟見 [deployment.md](deployment.md) 的「安裝 gVisor」）。平台不會在找不到 `runsc` 時自動改用 `runc`。

### `[limits]`

| 欄位 | 預設 | 說明 |
|---|---|---|
| `max_concurrent_runs` | `2` | 全平台同時執行的 Agent 執行（所有租戶的聊天與排程合計）上限，超過的執行會排隊；每個租戶另有自己的上限（`[tenants]`） |
| `run_timeout_secs` | `600` | 每次執行的逾時秒數 |
| `schedule_min_interval_secs` | `300` | 排程允許的最短間隔 |
| `schedule_catch_up_secs` | `3600` | 停機期間錯過的排程，超過此時間就不補執行 |
| `max_model_calls` | `50` | agent tool loop 每次執行最多呼叫模型的次數，超過即停止 |
| `tool_result_max_bytes` | `102400` | 單一 tool 結果的大小上限（bytes），超過會截斷後再交給模型 |
| `user_messages_per_window` | `20` | 每位 Discord 使用者在一個時間窗內可觸發的訊息數上限，超過的訊息會被回覆限流提示而不執行；`0` 表示停用 |
| `user_message_window_secs` | `600` | 上述時間窗的長度（秒） |
| `images_per_message` | `5` | 一則訊息中直接給模型看的圖片數上限；超過的圖片仍存進 inbox，但會在訊息中註記「未顯示」；`0` 表示不送任何圖片（也不加註記） |
| `image_history_max` | `10` | 每次模型呼叫最多展開的歷史圖片數（由新到舊）；較舊的圖片以文字佔位取代；`0` 表示都不展開 |

### `[limits.resources]`

每次執行的 container 預設資源上限；租戶可在 console 為個別 Agent 覆寫，但不能超過 `[tenants] max_resources`。

| 欄位 | 預設 | 說明 |
|---|---|---|
| `cpus` | `1.0` | CPU 核心數 |
| `memory_mb` | `2048` | 記憶體上限（MiB） |
| `pids` | `512` | 程序數上限 |

### `[console]`

web console（`<public_url>/console`）的 Discord OAuth 設定。client secret 由 `DISCORD_CLIENT_SECRET` 環境變數提供；redirect URI 為 `<public_url>/console/auth/callback`（見 [deployment.md](deployment.md)）。省略此區段時平台仍會啟動，但 console 停用、沒有人能登入管理 Agent 與 bot，啟動日誌會出現警告。

| 欄位 | 說明 |
|---|---|
| `client_id` | Discord OAuth application 的 client id（不可為空） |
| `support_url` | 選填。租戶聯絡平台營運者的網址（`https://`、`http://` 或 `mailto:`），顯示在額度用盡與停權頁面 |

### `[shared_bot]`（選用）

平台共用的 Discord bot：尚未登記自己 bot 的租戶可以一鍵把它加入 server。使用與 `[console]` 相同的 Discord application，bot token 由 `DISCORD_BOT_TOKEN` 環境變數提供（空字串視為未設定）。啟用但缺少 token 時，共用 bot 停用並在日誌記錄錯誤，不會中止啟動。

| 欄位 | 預設 | 說明 |
|---|---|---|
| `enabled` | `false` | 是否啟用共用 bot |
| `max_guilds` | `90` | 共用 bot 最多服務的 server 總數（`>= 1`）。未驗證的 bot 上限為 100，預設保留緩衝 |

### `[line]`（選用）

平台共用的 LINE 官方帳號（Messaging API channel）：租戶以認領碼把 LINE 群組歸屬給工作區；帳號綁定 LINE 的 owner 能在 1:1 使用預設 Agent（綁定方式見 `[line_login]`）。channel secret 與 channel access token 分別由 `LINE_CHANNEL_SECRET`、`LINE_CHANNEL_ACCESS_TOKEN` 環境變數提供（空字串視為未設定）。啟用但缺少任一個時，LINE 停用並在日誌記錄錯誤，不會中止啟動。建立 OA 與設定 webhook 的步驟見 `docs/line-setup.md`。

| 欄位 | 預設 | 說明 |
|---|---|---|
| `enabled` | `false` | 是否啟用 LINE |
| `max_groups` | `500` | 平台最多認領的群組總數（`>= 1`），用來限制 push 費用與容量 |
| `max_groups_per_tenant` | `20` | 每個租戶最多認領的群組數（`>= 1`） |
| `reply_window_secs` | `50` | 預期的 reply token 有效秒數（`1`–`55`）。執行結果不論多久都先試免費的 reply，LINE 拒絕才改用計費的 push；超過此秒數仍被接受的 reply 會記 log `line: late reply accepted` |
| `replay_max_age_secs` | `1800` | **已棄用**，請改用 `[ingress] replay_max_age_secs`；`[ingress]` 沒寫時仍沿用此值 |
| `event_retention_days` | `7` | **已棄用**，請改用 `[ingress] event_retention_days`；`[ingress]` 沒寫時仍沿用此值 |
| `history_runs` | `10` | LINE 對話（群組與 1:1）每次 model 請求只帶最近幾次問答的訊息（進行中的執行計入，它的 tool 往返完整保留）；更早的訊息不送，資料庫內容不變。`0` 表示不限制。縮短歷史能讓更多執行在 reply 時效內完成，減少計費的 push |

### `[ingress]`（選用）

接收端（LINE webhook 與 Discord 事件）與持久事件佇列。事件先寫入資料庫再由 worker 處理，因此重啟或接收端獨立重啟都不會漏事件。省略整個區段即為 `embedded`：接收端跟 `agentsd run` 在同一個 process。

| 欄位 | 預設 | 說明 |
|---|---|---|
| `mode` | `embedded` | `embedded`：`agentsd run` 自己啟動接收端；`external`：接收端以另一個 process `agentsd ingress` 執行，`agentsd run` 只消化佇列 |
| `listen` | `127.0.0.1:8081` | `external` 模式下 LINE webhook 的監聽位址；必須是 `host:port`，非 loopback 需 `[server] allow_public_listen = true` |
| `replay_max_age_secs` | `1800` | 補處理已保存事件的時限（秒，`>= 60`）；收到時間超過此值的事件改為略過。Discord interaction 的 token 只有 15 分鐘有效，所以實際上限為 `840`，設得更小則跟著變小。沒寫時沿用已棄用的 `[line] replay_max_age_secs` |
| `event_retention_days` | `7` | 已處理（或略過）的事件紀錄保留天數（`>= 1`）；沒寫時沿用已棄用的 `[line] event_retention_days` |
| `poll_interval_ms` | `200` | worker 輪詢佇列的間隔（毫秒，`50`–`5000`） |
| `dispatch_concurrency` | `8` | 不同聊天室的事件同時處理的上限（`1`–`64`）；同一聊天室仍依序處理 |

兩個舊的 `[line]` 鍵只要有被改成非預設值就會生效，並在啟動時記一次棄用警告；兩邊都寫時以 `[ingress]` 為準。未知欄位或超出範圍的值會讓平台拒絕啟動。

### `[line_login]`（選用）

console 的「以 LINE 登入」與帳號頁的「綁定 LINE」使用的 LINE Login channel。沒有這個區段時，console 只提供以 Discord 登入。channel secret 由 `LINE_LOGIN_CHANNEL_SECRET` 環境變數提供（空字串視為未設定）；有區段但缺少 secret 時，LINE 登入停用並在日誌記錄錯誤，不會中止啟動。

LINE Login channel 必須和 `[line]` 的官方帳號放在**同一個 LINE provider** 底下，登入取得的 LINE user id 才會與官方帳號 1:1 收到的一致；callback URL 為 `public_url` 加上 `/console/auth/line/callback`。建立步驟見 `docs/line-setup.md` 的「LINE Login」一節。

| 欄位 | 預設 | 說明 |
|---|---|---|
| `channel_id` | （必填） | LINE Login channel 的 Channel ID（數字） |

### `[tenants]`（選用）

平台對所有租戶的預設值與上限。整個區段可省略，省略時使用下列預設值。

| 欄位 | 預設 | 說明 |
|---|---|---|
| `default_monthly_quota_usd` | `50` | 每個**計費帳戶**的每月花費額度（USD，十進位數字，`>= 0`），由帳戶付費的所有租戶共用（見下方「計費帳戶」）。內部換算成整數 micro-USD（四捨五入到 1 micro，例如 `50` → `50000000`、`0.000001` → `1`） |
| `default_max_concurrent_runs` | `2` | 每個計費帳戶可同時執行的 run 數（`>= 1`），由帳戶付費的所有租戶共用 |
| `max_resources` | 同 `[limits.resources]` 預設值 | 租戶可為 Agent 設定的 container 資源上限，包含 `cpus`、`memory_mb`、`pids` |

`[limits.resources]` 的預設值不可超過 `max_resources`，否則啟動時會報錯並指出超過的欄位。

### `[model_provider]`

平台呼叫哪個模型 API。**必要**：沒有 `[model_provider]` 時平台拒絕啟動。

| 欄位 | 預設 | 說明 |
|---|---|---|
| `kind` | — | 必要：`anthropic`（Anthropic API）或 `bedrock`（Amazon Bedrock） |
| `region` | — | AWS region，例如 `us-east-1`。`bedrock` 時必要；`anthropic` 時不可設定（會被拒絕） |
| `auth` | `sigv4` | 只對 `bedrock` 有意義：`sigv4` 使用 AWS credential chain 簽署請求；`bearer` 使用 `AWS_BEARER_TOKEN_BEDROCK` |
| `model` | — | 必要：平台唯一的模型。必須是 provider 服務的 Claude 目錄模型（例如 `claude-sonnet-5-5`），否則啟動失敗（`agentsd::app::check_platform_model`） |
| `effort` | `medium` | 選用：平台模型的推理強度，`low`、`medium`、`high`、`xhigh` 或 `max` |

使用平台憑證的執行一律用這個 `model` 與 `effort`；workspace 登記了自己的 Key 後，Agent 才能自選模型與 effort（見 [console.md](console.md)）。

### `[model_provider.price]`

**必要**：平台模型的價格，用於用量計費與月度額度，單位是「每百萬 tokens 的 micro-USD」（1 USD = 1,000,000 micros）。

| 欄位 | 必要 | 說明 |
|---|---|---|
| `input_per_mtok_micros` | 是 | 輸入 tokens 價格 |
| `output_per_mtok_micros` | 是 | 輸出 tokens 價格 |
| `cache_write_per_mtok_micros` | 是 | prompt cache 寫入 tokens 價格 |
| `cache_read_per_mtok_micros` | 是 | prompt cache 讀取 tokens 價格 |

```toml
[model_provider.price]          # 範例數字，請以官方價格頁為準
input_per_mtok_micros = 2000000
output_per_mtok_micros = 10000000
cache_write_per_mtok_micros = 2500000
cache_read_per_mtok_micros = 200000
```

數值必須是非負整數。workspace 自帶 Key 的呼叫不定價（成本 0），由 provider 直接向 workspace 收費。舊的 `[[pricing]]` 已移除，設定檔中仍有時平台拒絕啟動，錯誤訊息指向 `[model_provider.price]`（遷移見 [deployment.md](deployment.md)）。

### `[model_provider.openai]`

選用，僅供測試。此表**不再**啟用平台的 OpenAI provider，也不讀取 `OPENAI_API_KEY`；OpenAI 模型只能使用 workspace 自己登記的 Key，此表只用來改寫那些 Key 的送出端點。

| 欄位 | 預設 | 說明 |
|---|---|---|
| `base_url` | OpenAI 官方端點 | 選用，覆寫 API base URL，不含 `/v1`（例如 `https://api.openai.com`；僅限 `http://` 或 `https://`，主要供測試使用）。套用到 workspace 自帶的 OpenAI Key。未知欄位會被拒絕 |

執行時的憑證規則（`agents_core::effective_model`）：workspace 有該 Agent 模型家族的 Key 時，用 Agent 自己的模型與 effort 搭配該 Key（Claude 走 Anthropic API，即使 `kind = "bedrock"`），不計價、不計入月度額度；否則用平台憑證 + 平台 `model` + 平台 `effort`（Agent 存的模型與 effort 保留，登記 Key 後再度生效）。見 `docs/model-provider.md`「憑證解析」。

### `[model_provider.context_editing]`

選用。長對話的上下文清理：請 Anthropic / Bedrock（含租戶自備金鑰的 Claude）在送進模型前，由 provider 清除較舊的工具結果與推理區塊。平台保存與送出的對話歷史不變。請求會帶 `context_management` 與 `anthropic-beta: context-management-2025-06-27`；OpenAI provider 不受影響。表可整個省略，所有欄位都有預設值。預設值是起點，會在 dev 實測後調整。

| 欄位 | 預設 | 說明 |
|---|---|---|
| `enabled` | `true` | `false` 時請求不帶 `context_management`，也不送 beta header |
| `trigger_input_tokens` | `60000` | prompt 的 input token 超過此值才清除工具呼叫；至少 1 |
| `keep_tool_uses` | `5` | 保留最近幾組工具呼叫（結果與參數） |
| `clear_at_least_input_tokens` | `20000` | 每次清除至少要釋出的 input token（清除會讓快取在該位置之後失效，用此值讓清除成批進行） |
| `clear_tool_inputs` | `true` | 同時清除工具呼叫的參數，而不只結果 |
| `keep_thinking_turns` | （不設） | 不設時保留全部推理區塊（送 `keep: "all"`），新的使用者回合不會清掉較舊的推理區塊而讓快取失效；設定時只保留最近幾個回合的推理區塊，至少 1 |

數值必須是非負整數；未知欄位或非法值會讓平台拒絕啟動。

### `[model_provider.compaction]`

選用。長對話的背景壓縮（Claude provider，含租戶自備金鑰）：一次執行成功結束，且最後一次模型呼叫的 prompt（`input + cache_read + cache_creation`）達到 `trigger_prompt_tokens` 時，平台在回覆送出之後於背景請摘要模型把較舊的訊息整理成一份文字摘要；之後的呼叫送「摘要 + 最近幾次執行的原文」，不再送完整歷史。平台保存的訊息不變。壓縮呼叫以 `call_kind = 'compaction'` 計入用量與額度。表可整個省略，所有欄位都有預設值。

**閒置壓縮**：最後一次模型呼叫的 prompt 未達 `trigger_prompt_tokens`、但達到 `idle_min_prompt_tokens` 時，若對話之後一直沒有新訊息，平台在該次呼叫開始後 `idle_after_secs` 秒（provider 快取過期前）於背景產生閒置摘要；同一對話有新執行就取消，超過呼叫開始後 280 秒才輪到時放棄。摘要請求沿用對話的快取，輸入大多以快取讀取計費。閒置摘要只在它的摘要請求開始後超過 `idle_apply_after_secs` 秒（快取已過期）才使用，在那之前仍送完整歷史（或較早的門檻摘要）以命中快取。回滾時設 `idle_enabled = false` 並重啟，門檻壓縮照常。

**效益門檻**：門檻或閒置壓縮發出摘要呼叫前，平台以最後一次請求實際的 prompt token 數，按位元組比例估計這次要摘要的新訊息有多大；低於 `min_summarized_tokens` 時不壓縮（新摘要幾乎等於舊摘要，只會多付一次 output）。跳過會記在執行追蹤中。回滾時設 `min_summarized_tokens = 0` 並重啟。

**截斷保留執行的大型工具結果**：壓縮產生摘要時，平台在摘要紀錄上記下當時保留範圍的最後一則訊息與 `kept_tool_result_max_chars`。之後使用這份摘要的請求，保留範圍內文字超過該長度的工具結果只送出開頭該長度的文字，並附上「已因對話壓縮截斷，需要完整內容請重新呼叫工具」的提示；工具呼叫、圖片與保留範圍之後的訊息原樣送出，保存的訊息不變。從摘要開始的前綴第一次送出時本來就要寫入快取，所以截斷不會多造成 cache miss；截斷範圍與長度取自紀錄，使用同一份摘要的請求形狀固定。設定變更只影響之後產生的摘要；此功能上線前的摘要不截斷。回滾時設 `clear_kept_tool_results = false` 並重啟，之後的摘要不再截斷（已記錄截斷的摘要照舊截斷，直到被下一份摘要取代）；退回不含此功能的版本時，因為 migration 已套用，必須連資料庫一起還原到部署前的備份。

**摘要模型**：預設不另外指定，壓縮使用該次執行的模型、effort 與憑證（平台憑證時就是 `[model_provider] model`），並以 `[model_provider.price]` 計價。需要時可用 `model` 另外指定摘要模型（例如 `claude-haiku-4-5`），此時**必須**同時寫 `[model_provider.compaction.price]`，該模型的壓縮呼叫以這組單價計價；租戶自備金鑰的呼叫一律記 0。

| 欄位 | 預設 | 說明 |
|---|---|---|
| `enabled` | `true` | `false` 時不再產生新的摘要，也不使用既有的摘要（退回完整歷史；這也是回滾方式） |
| `trigger_prompt_tokens` | `50000` | 最後一次 call 的 prompt 大小達此值才壓縮；至少 1 |
| `keep_recent_runs` | `1` | 保留原文的最近執行數；至少 0 |
| `max_tokens` | `32000` | 摘要呼叫的 `max_tokens`（含 thinking）；至少 1024 |
| `model` | （不設） | 另外指定的摘要模型（first-party ID）：必須在模型目錄中、屬於 Claude 家族，且 `[model_provider] kind` 能服務；省略時用該次執行的模型 |
| `price` | （不設） | `[model_provider.compaction.price]`：`model` 的單價，欄位與 `[model_provider.price]` 相同（`input_per_mtok_micros`、`output_per_mtok_micros`、`cache_write_per_mtok_micros`、`cache_read_per_mtok_micros`，micro-USD / 百萬 tokens）；設定 `model` 時必填，沒有 `model` 時不允許 |
| `idle_enabled` | `true` | 閒置預先壓縮：執行結束後對話一直沒有新訊息時，在 provider 快取過期前於背景產生摘要（閒置摘要）。`false` 只關閉閒置壓縮，門檻壓縮照常；`enabled = false` 時兩種都關閉 |
| `idle_after_secs` | `240` | 從該次執行**最後一次模型呼叫開始**起算，幾秒後開始閒置壓縮；必須在 60–280 之間（快取 TTL 為 300 秒） |
| `idle_apply_after_secs` | `300` | 閒置摘要只在距離產生它的摘要請求開始超過此秒數後才使用；在那之前送完整歷史（或較早的門檻摘要），繼續命中快取；至少 300 |
| `idle_min_prompt_tokens` | `40000` | 最後一次模型呼叫的 prompt 小於此值時不做閒置壓縮（2026-11-23 前預設 20000） |
| `min_summarized_tokens` | `10000` | 效益門檻：這次要摘要的新訊息（前一份摘要之後、保留範圍之前）估計低於此 token 數時，門檻與閒置壓縮都不發出摘要呼叫；`0` 表示不檢查 |
| `clear_kept_tool_results` | `true` | 新的摘要記錄截斷，使用它的請求截斷保留範圍內的大型工具結果；`false` 時之後的摘要不截斷 |
| `kept_tool_result_max_chars` | `2000` | 被截斷的工具結果保留的字元數（記在摘要紀錄上）；至少 1 |

```toml
[model_provider.compaction]
model = "claude-haiku-4-5"
[model_provider.compaction.price]   # 數字請以官方價格頁為準
input_per_mtok_micros = 1000000
output_per_mtok_micros = 5000000
cache_write_per_mtok_micros = 1250000
cache_read_per_mtok_micros = 100000
```

數值必須是非負整數；未知欄位或非法值會讓平台拒絕啟動。

### `[image_generation]`（選用）

生圖工具 `generate_image`（結果存到 Google Drive，需 `[google]`）。省略整個區段時，只有登記了自己 OpenAI Key 的 workspace 能使用生圖；加上 `platform = true` 並提供 `OPENAI_IMAGE_API_KEY` 與價格，沒有自己 Key 的 workspace 也能用平台 Key 生圖（計價、計入額度）。此區段與 `OPENAI_IMAGE_API_KEY` 都**不會**啟用 OpenAI 對話模型。

| 欄位 | 預設 | 說明 |
|---|---|---|
| `model` | `gpt-image-2.6-flare` | 生圖模型（租戶 Key 與平台 Key 共用）；不可為空。OpenAI 沒有單純的 `gpt-image-2.6`，只有 `-flare` 與 `-sunburst`（同價，實測 `-flare` 約快一倍） |
| `platform` | `false` | 啟用平台 Key；需要 `OPENAI_IMAGE_API_KEY` 與 `[image_generation.price]` |
| `timeout_secs` | `180` | 單次請求上限（秒）；至少 1 |
| `max_input_images` | `4` | 編輯時最多輸入幾張圖；1 到 16 |
| `max_input_image_bytes` | `20971520` | 單張輸入圖上限（bytes）；至少 1 |

`[image_generation.price]`（`platform = true` 時必要）以 micro-USD / 百萬 tokens 表示：`text_input_per_mtok_micros`、`image_input_per_mtok_micros`、`image_output_per_mtok_micros` 必填，`text_cached_input_per_mtok_micros`、`image_cached_input_per_mtok_micros` 預設 0。範例數字是 2026-11-18 OpenAI 官方價格頁上 `gpt-image-2.6-flare`／`-sunburst` 的標準價（文字 input 5、cached 1.25、圖片 input 8、cached 2、圖片 output 30 USD / 百萬 tokens），部署前請再對照一次。租戶自己的 Key 不計價。

### `[google]`（選用）

啟用 Google Drive 連接器。有這個區段時，租戶才能在 console 為 Agent 開啟 Google Drive。

| 欄位 | 說明 |
|---|---|
| `client_id` | Google OAuth client id |
| `api_key` | 給 Google Picker 使用的瀏覽器 API key |
| `project_number` | Google Cloud 專案編號（Picker `setAppId` 用） |

### `[github]`（選用）

啟用 GitHub 連接器（[github-app-setup.md](github-app-setup.md)）。有這個區段時，Agent 頁面才會出現「GitHub」分頁，成員在那裡連接自己的 GitHub 帳號或 org。平台主機需要安裝 `git`。

| 欄位 | 說明 |
|---|---|
| `app_id` | GitHub App 的 App ID（數字） |
| `client_id` | GitHub App 的 Client ID（`Iv23li…`），也是 App JWT 的 issuer |
| `slug` | App 的 slug（`https://github.com/apps/<slug>`；小寫英數字與 `-`） |

不接受其他欄位。祕密只從環境變數讀取（`GITHUB_CLIENT_SECRET`、`GITHUB_APP_PRIVATE_KEY` 或 `GITHUB_APP_PRIVATE_KEY_FILE`）。

### Agent 的設定（在 console）

Agent 不在設定檔裡，由租戶在 console 建立與修改，存檔後下一次執行就生效、不需要重啟（見 [console.md](console.md)）。可設定的項目：Agent ID（租戶內唯一）、名稱、`model`（平台模型，或 workspace 有 Key 的家族的模型）、`effort`（推理強度：`low`、`medium`、`high`、`xhigh`、`max`）、`network`（tool sandbox 的網路：`none` 完全無網路，或 `egress` 可對外連線）、指示（最多 32,000 字元）、Google Drive 連接器（需有 `[google]`）、資源上限（不超過 `max_resources`）與停用。工作目錄固定為 `<data_dir>/tenants/<tenant_id>/agents/<agent_key>/workspace`，建立 Agent 時建立。

## 啟動時的檢查

平台啟動時若設定有以下問題會拒絕啟動，並一次列出所有問題：

- 設定檔含已移除的 `[[agent]]` 或 `[discord]` 區塊（錯誤訊息指出區塊名稱並說明改由 web console 管理）
- 未知欄位、缺少必要欄位或型別錯誤（錯誤訊息會指出欄位與位置，不會顯示值），包括缺少 `[model_provider]`
- `[console]` 的 `client_id` 為空，或 `support_url` 不是 `https://`、`http://`、`mailto:` 開頭
- `[tenants]` 的 `default_monthly_quota_usd` 為負數或無法換算，`default_max_concurrent_runs` 小於 1，或 `[limits.resources]` 超過 `max_resources`（錯誤訊息會指出欄位）
- `[server]` 的 `listen` 不是 loopback 卻沒有 `allow_public_listen = true`，或 `max_body_bytes` 小於 `65536`
- `[rate_limits]` 的 `max_keys` 小於 `1000`，或 `[security]` 的 `audit_retention_days` 小於 `7`，或 `[trace]` 的 `retention_days` 小於 `1`
- `[model_provider]` 為 `bedrock` 卻沒有 `region`，或 `anthropic` 卻設定了 `region`
- `[model_provider.openai]` 的 `base_url` 不是 `http://` 或 `https://` 開頭
- `[model_provider.compaction]` 的 `trigger_prompt_tokens` 為 0，或 `max_tokens` 小於 1024，或 `idle_after_secs` 不在 60–280，或 `idle_apply_after_secs` 小於 300；設定了 `model` 卻沒有 `[model_provider.compaction.price]`，或只有 `price` 沒有 `model`；`model` 為空、不在模型目錄中、不是 Claude 模型，或 `[model_provider] kind` 無法服務
- `[model_provider.context_editing]` 的 `trigger_input_tokens` 為 0，或設定了 `keep_thinking_turns` 卻為 0
- 設定檔仍有 `[[pricing]]`（已移除，改用 `[model_provider.price]`）；缺少 `model` 或 `[model_provider.price]`；`model` 不是 provider 服務的 Claude 目錄模型；`effort` 不是合法值
- `[sandbox]` 的 `runtime` 不是 `"runsc"` 或 `"runc"`，或 `orphan_sweep_secs` 不在 `60`–`600`，或 `container_user` 不是數字 `uid:gid`、uid 或 gid 為 `0`，或 `dns` 有不是 IP 位址的項目，或 `egress_probe_targets` 有不是 `ip:port` 的項目
- container 引擎可連線，但沒有註冊 `[sandbox] runtime` 指定的 runtime（例如預設的 `runsc` 尚未安裝）：錯誤訊息指出缺少的 runtime 並指向 [deployment.md](deployment.md) 的「安裝 gVisor」。引擎無法連線時只記錄警告（與其他 sandbox 檢查相同），需要 sandbox 的執行會回報「執行環境無法使用」；`runtime = "runc"` 時記錄一則 WARN
- `[image_generation]` 的 `model` 為空、`timeout_secs` 小於 1、`max_input_images` 不在 1–16、`max_input_image_bytes` 為 0，或 `platform = true` 卻沒有 `[image_generation.price]`；`platform = true` 但缺少 `OPENAI_IMAGE_API_KEY`（錯誤訊息指出變數名稱）
- 缺少必要的環境變數：`AGENTS_MASTER_KEY`、`AGENTS_LINK_SIGNING_KEY`、有 `[console]` 時的 `DISCORD_CLIENT_SECRET`、有 `[google]` 時的 `GOOGLE_CLIENT_SECRET`、有 `[github]` 時的 `GITHUB_CLIENT_SECRET` 與 App private key（`GITHUB_APP_PRIVATE_KEY` 或 `GITHUB_APP_PRIVATE_KEY_FILE`，必須是 PEM），以及目前 provider 需要的憑證（`ANTHROPIC_API_KEY` 或 `AWS_BEARER_TOKEN_BEDROCK`）；Bedrock `sigv4` 時會在啟動時向 AWS credential chain 取得一次憑證，取不到就拒絕啟動。錯誤訊息只會指出缺少哪一項，不會包含任何憑證值

平台模型在啟動時檢查；Agent 的模型不在設定檔裡，在 console 存檔時檢查。

啟動時平台會從資料庫載入所有租戶的 Agent（缺少的工作目錄會建立，已存在的目錄與其中的檔案不會被更動），為每個已登記 bot、未停權的租戶各開一條 Discord 連線，並把先前因中斷而停在「刪除中」的 workspace 刪除完成。

## 營運者 CLI

以下指令直接操作資料庫，只讀設定檔的 `data_dir`，不需要任何祕密。`agentsd run` 正在執行時，狀態變更（停權、恢復、額度、加購、併發）會寫入 `tenant_events`，daemon 每 2 秒輪詢一次並套用：例如停權後 2 秒內該租戶的 bot 下線、進行中的執行被取消，恢復後 bot 重新連線。

```sh
# 建立一次性邀請碼（只顯示這一次，資料庫只存 SHA-256）；--expires-in 可用 30m / 12h / 7d / 2w
agentsd invite create --expires-in 7d
agentsd invite create --expires-in 7d --note 給A公司   # 備註會顯示在 console 營運區（不要寫個資）

# 租戶管理
agentsd tenant list                            # 含付費的計費帳戶與該帳戶的額度、加購、併發
agentsd tenant suspend <tenant-id>
agentsd tenant resume <tenant-id>
agentsd tenant set-quota <tenant-id> 25        # 作用於租戶的付費帳戶（輸出會註明帳戶）
agentsd tenant set-concurrency <tenant-id> 4   # 同上

# 計費帳戶（<tenant-id> 處也可以填計費帳戶 id；填租戶 id 時作用於它的付費帳戶）
agentsd billing list                           # 每個帳戶的擁有者、週期、已用/額度、加購、併發與付費的租戶
agentsd billing show <tenant-id>
agentsd billing set-quota <tenant-id> 25              # 每月額度（USD）；`default` 清除覆寫
agentsd billing set-concurrency <tenant-id> 4         # 同時執行數；`default` 清除覆寫
agentsd billing set-anchor <tenant-id> 15             # 週期起算日（1–31）；目前週期在新起算日下一次出現時結束
agentsd billing verify-upgrade                 # 升級後檢查：多工作區/多 owner 的帳戶、加購餘額是否一致

# 加購額度（永不過期；月度額度用完後才扣用；屬於計費帳戶）
agentsd billing topup <tenant-id> 10 --note 11月加購-1234   # 加購 10 USD，備註必填（`tenant topup` 相同）
agentsd billing topup <tenant-id> -2.5 --note 更正-多加了     # 負數 = 更正，不能讓餘額小於 0
agentsd billing topups <tenant-id>                            # 加購、更正、每週期結算紀錄與目前餘額

# 查詢用量
agentsd usage --tenant <tenant-id> --from 2026-11-01 --to 2026-11-30
agentsd usage --tenant <tenant-id> --agent ops --from 2026-11-01 --to 2026-11-30

# 查詢一次執行（依 run id，跨租戶；run id 可從 console 用量頁的「每次執行」複製）
agentsd run show <run-id>          # 紀錄、時間軸與以用量紀錄為準的合計
agentsd run show <run-id> --json   # {run, usage, trace, trace_status}

# 查詢安全紀錄（全平台，含沒有租戶的紀錄，新到舊）
agentsd admin security-events                                  # 過去 24 小時，最多 100 筆
agentsd admin security-events --since 7d --ip 198.51.100.7
agentsd admin security-events --tenant <tenant-id> --kind member_added --limit 20 --json

# 平台共用 bot（需要環境變數中共用 bot 的 token，見 deployment.md「6. 平台共用 bot」）
agentsd admin shared-guilds            # 共用 bot 所在、沒有租戶認領的 guild
agentsd admin shared-guilds --all      # 共用 bot 所在的所有 guild 與認領的租戶
agentsd admin shared-leave <guild-id>  # 讓共用 bot 離開一個未認領的 guild

# LINE push 用量（只讀資料庫，不呼叫 LINE）
agentsd admin line-push                    # 本月（UTC），依租戶與 Agent 列出 push 次數、則數、估計接收人次
agentsd admin line-push --month 2026-11

# 平台營運者（以 Discord user id、LINE user id 或帳號 id 三擇一指定；帳號必須已啟用兩步驟驗證）
agentsd operator grant --discord <discord-user-id>   # 開通：帳號選單出現「營運」
agentsd operator list                                # 營運者、開通時間與綁定的身分
agentsd operator revoke --discord <discord-user-id>  # 撤銷：下一個請求起不能再進營運區

# console 帳號（以 Discord user id、LINE user id 或帳號 id 三擇一指定）
agentsd account show --discord <discord-user-id>     # 帳號 id、名稱、登入方式、兩步驟驗證狀態、是否為營運者
agentsd account show --line <U…>
agentsd account reset-2fa --discord <discord-user-id>        # 只顯示將被重設的帳號，不做變更
agentsd account reset-2fa --discord <discord-user-id> --yes  # 重設兩步驟驗證並結束該帳號所有 console session
```

### 平台營運者與 console 營運區

營運者是**帳號**的身分，與任何 workspace 的 owner／admin 無關，只能用 `agentsd operator grant --discord <id>` 開通、`agentsd operator revoke --discord <id>` 撤銷（也可用 `--line`／`--account`）；console 裡沒有任何開通的方式。開通的前提是該帳號已在 console 帳號頁啟用兩步驟驗證。

營運者在 console 右上角帳號選單會看到「營運」（`/console/ops`），提供：

- **工作區**：所有**計費帳戶**的擁有者、目前週期、平台憑證花費與月額度、加購餘額與併發上限，可展開帳戶付費的 workspace（狀態、本週期花費、子上限、建立日期）；可用 workspace 名稱或 id 搜尋（花費只計平台憑證，自帶 Key 的用量不計入）。
- **邀請碼**：產生一次性邀請碼（到期 1／7／30 天或不設，可加備註），邀請碼只在產生當下顯示一次；列表顯示每個邀請碼的狀態、建立者（帳號或 CLI）、使用者與建立的 workspace。
- **加購**：從帳戶列的「加購」進入（`/console/ops/accounts/<id>/topup`；舊的 `/console/ops/tenants/<id>/topup` 會轉到該租戶的付費帳戶），金額需大於 0（單筆最多 1,000,000 USD），備註必填，送出前要**再輸入一次兩步驟驗證碼**。效果與 `billing topup` 相同；負數更正仍只能用 CLI。

規則：

- 營運區每個請求都重新檢查「是營運者」與「已啟用兩步驟驗證」，撤銷立即生效；其他人開啟 `/console/ops` 只會看到一般的 404。
- 營運者看不到任何 workspace 的內容（Agent、對話、技能、成員、憑證），也不會因此成為成員。
- 營運者不能在帳號頁停用兩步驟驗證；要停用必須先 `operator revoke`。`account reset-2fa --yes` 重設營運者的兩步驟驗證時，會一併撤銷營運者身分（對方重新啟用後再 `grant`）。
- 安全紀錄：`operator_granted`、`operator_revoked`（因重設 2FA 撤銷時 detail 為 `revoke_reason: mfa_reset`）、`invite_created`（CLI 與 console 都會記錄，不含邀請碼本身）、`quota_topup`（console 加購；workspace owner 的安全紀錄頁會看到「平台加購額度」，操作者顯示為「平台營運者」，不顯示是誰）。

### 重設帳號的兩步驟驗證

使用者可以在 console 帳號頁自行啟用兩步驟驗證（TOTP 加 10 組復原碼）。同時遺失驗證器 App 和所有復原碼時，使用者就無法登入 console，只能由營運者重設：

1. **先確認是本人。** 請對方從已綁定這個帳號的 Discord 或 LINE 帳號聯繫你（`account show` 會列出綁定的 user id），不要只憑名稱或 email 判斷。
2. 執行 `agentsd account reset-2fa --discord <id>`（或 `--line`、`--account`），確認輸出的帳號就是對方。
3. 加上 `--yes` 再執行一次。平台會刪除該帳號的 TOTP secret、復原碼與失敗計數，並結束它所有的 console session 與待驗證的登入。之後對方用 Discord 或 LINE 登入就不需要第二步，可以在帳號頁重新啟用。

每次重設會寫一筆 `mfa_reset` 安全紀錄（操作者為 `cli`，subject 為帳號 id），可以用 `agentsd admin security-events --kind mfa_reset` 查詢。2FA 相關事件（`mfa_enabled`、`mfa_disabled`、`mfa_challenge_issued`、`mfa_failed`、`mfa_locked`、`mfa_recovery_code_used`、`mfa_recovery_codes_regenerated`、`mfa_reset`）都屬於帳號、不屬於租戶，所以只有營運者 CLI 查得到，租戶 owner 的安全紀錄頁不會顯示。這些指令不讀主金鑰，輸出也永遠不包含 secret 或復原碼。

### 測試帳號與 staging smoke（`agentsd testing`）

只在設定 `[testing] cli_sessions = true` 時可用（見上方 `[testing]`），否則每個子指令都拒絕並以非零狀態結束，不開啟資料庫。

| 指令 | 作用 |
|---|---|
| `agentsd testing setup [--quota-usd 1]` | 建立或沿用測試帳號 `t_e2e_owner`、`t_e2e_admin`、`t_e2e_outsider` 與測試工作區「E2E Testing」（前兩者為 owner、admin，outsider 不是成員），並設定測試工作區的月度額度；印出 `E2E_WORKSPACE=<id>` |
| `agentsd testing session --as <t_…> [--ttl-secs N]` | 為測試帳號簽發 console session，印出 `E2E_COOKIE_<ROLE>=<cookie>` 與工作區 id。只能替 `t_` 帳號簽發 |
| `agentsd testing revoke` | 結束所有測試帳號的 session |
| `agentsd testing teardown` | 刪除測試工作區並結束所有測試 session（測試帳號保留） |

測試帳號沒有任何 Discord 或 LINE 身分，無法從登入頁進入，也不能綁定身分、設定兩步驟驗證、兌換邀請碼或被開通為營運者。cookie 只會輸出到 stdout，不寫入 log 或安全紀錄；簽發、撤銷與清除各寫一筆安全紀錄（`test_session_issued`、`test_sessions_revoked`、`test_environment_removed`，操作者為 `cli`），只有營運者 CLI 查得到。

`scripts/staging-smoke.sh` 會依序在 Lima VM 內執行 `setup` 與三個 `session`（寫進權限 `0600` 的 `data/e2e.env`），在本機執行 `cargo run -p agentsd --example staging_smoke`，最後一律執行 `revoke`。smoke 以測試帳號驅動 console：確認測試 Agent `e2e` 存在（不存在時透過 console 建立）、私訊得到回覆且狀態變為完成、session 中沒有提及的訊息不觸發、提及後兩位成員都即時看到並得到回覆、非成員與他人私訊得到 404、用量頁顯示 Console；有 `[github]` 時，另外確認「GitHub」分頁可開啟、非成員得到 404，且 `/github/callback` 與 `/github/connect` 已掛上（不帶參數時回 4xx 而不是 404），沒有設定時這一項顯示 skipped。每項輸出 `PASS` 或 `FAIL`，有任何失敗時以 1 結束。使用真模型（每次約兩次模型呼叫，計入測試工作區的額度），只檢查有沒有回覆，不比對內容。

### 計費帳戶

- 平台額度屬於**計費帳戶**，不屬於租戶。每個帳號最多擁有一個計費帳戶；每個租戶恰好有一個付費的計費帳戶，帳戶的擁有者必須是該租戶的 owner。同一個帳戶付費的所有租戶共用月度額度、加購與併發上限，console 會說明額度是共用的，但不會向非付費者顯示其他 workspace 的名稱或用量。
- 用邀請碼建立 workspace 時，付費者是建立者的計費帳戶（沒有就建立，起算日為當天）。沒有 owner 的租戶（測試用的 fixture）有一個只屬於自己的帳戶（擁有者 `tenant:<id>`，起算日 1 日）。
- 每筆用量紀錄寫入時記下當時的付費帳戶（`model_usage.billing_account_id`），之後更換付費者不會移動過去的用量。
- 週期：從起算日 00:00（UTC）到下個月起算日；某月沒有那一天時以該月最後一天為準（例如 31 日遇到 2 月）。`billing set-anchor` 改起算日時，目前週期在新起算日下一次出現時結束（不超過一個月），已發生的用量留在目前週期。
- 更換付費者：另一位 owner 在 workspace 設定頁勾選確認後按「改由我付費」，之後的用量與額度、併發判斷改用他的帳戶（加購餘額留在原帳戶）。付費者在被接手之前不能被移除、降為 admin。
- 子上限：付費者可以在 console 帳號頁的「計費」為個別 workspace 設定每週期上限；達到時該 workspace 視同額度用盡，同帳戶的其他 workspace 不受影響。更換付費者時清除。
- 升級：`agentsd run`（與 `preflight`）啟動時會一次性把既有租戶歸到「最早成為 owner 的帳號」的計費帳戶（起算日 1 日）。同一帳號的多個租戶合併成一個額度池：額度與併發覆寫取最大值，加購餘額先結算舊月份再加總（舊紀錄保留並標示原租戶）。舊欄位與 `tenant_quota_ledger` 不會被修改，回滾時換回舊 binary 即可；升級後新增的加購只在新帳本中。

### 加購額度

- 計費帳戶本週期的可用平台額度 = 月度額度 + 加購餘額。月度額度用完後，平台付費的模型與生圖花費接著用加購；兩者都用完才擋下執行（自帶 Key 的用量一律不計）。
- 加購永不過期。週期中不寫扣款紀錄；一個週期結束後，平台在下一次額度檢查（或 agentsd 重啟）時結算上個週期：超出月度額度的部分從加購餘額扣除（最多扣到 0），寫一筆 `settlement` 紀錄，同一個週期只結算一次。加購之前的週期不會追溯扣款。
- 結算使用結算當下的月度額度。週期剛結束時要改 `set-quota` 前，先用 `billing topups` 確認上個週期已經有 `settlement` 紀錄。
- `tenant list` / `billing list` 的加購餘額是已結算餘額（不含本週期尚未結算的超出部分）；帳戶從未加購時顯示 `-`。console 用量頁與總覽顯示的是扣掉本週期超出後的剩餘。
- 備註請寫訂單編號或原因，**不要**寫客戶個資或付款資訊；租戶刪除後加購紀錄仍保留以供對帳。
- 最低加購金額（定價上的 US$10）不由 CLI 強制，補償或測試可以用更小的金額。

`admin line-push` 的「估計接收人次」是每次 push 的則數乘以當時的群組成員數（1:1 與成員數未知的群組以 1 計），用來和 LINE 後台的訊息用量對帳；reply 免費，不會出現在這裡。

`admin shared-guilds` 與 `admin shared-leave` 是唯二會呼叫 Discord 的營運者指令：它們以共用 bot 的 token 呼叫 Discord REST API（token 不會出現在輸出中）。`shared-leave` 拒絕離開已被認領的 guild。

`admin security-events` 的 `--since` 接受 `30m` / `24h` / `7d` / `2w`（預設 `24h`），`--limit` 預設 100（最多 10000）。`--kind` 為事件種類（例如 `login_failed`、`rate_limited`），未知的種類會列出所有可用值。預設輸出表格（時間為 UTC，沒有值的欄位顯示 `-`），`--json` 輸出 JSON 陣列，每筆含 `id`、`at`、`kind`、`tenant`、`actor`、`subject`、`ip`、`detail`。不指定 `--tenant` 時包含沒有租戶的紀錄（例如登入失敗與 rate limit）。

`run show` 以唯讀方式開啟資料庫，讀取該 run 的執行紀錄（`runs`）、所有用量紀錄（`model_usage`）與追蹤檔，不寫入任何資料。文字輸出依序為：標頭（租戶、Agent、管道／觸發方式、開始與結束時間、結果與模型呼叫數）、追蹤時間軸（`run_start`、每次模型呼叫的用量與各段大小 system／tools／summary／history／tool_results／images、每次工具呼叫的名稱、耗時、結果大小與參數片段、`quota_stop`、`run_end`、執行後的 `compaction`，含觸發方式 `trigger=threshold` 或 `trigger=idle`），最後是依 call kind（`turn`／`compaction`／`image`）與憑證來源分列的合計；成本以用量紀錄為準，只有平台憑證的部分計入「platform cost」，租戶自帶 Key 的呼叫不顯示成本。`trace_status` 說明追蹤的狀態：`ok`（已讀到追蹤檔）、`expired`（超過 `[trace] retention_days` 已被清除）、`missing`（在保留期限內但檔案不存在，例如 Agent 或租戶已刪除）、`disabled`（這次執行沒有寫追蹤，例如 `[trace] enabled = false` 或上線前回填的執行）；追蹤不存在時仍顯示紀錄與用量。沒有執行紀錄也沒有用量的 run id 會回報錯誤並以非零狀態結束。

追蹤目錄 `<data_dir>/runs/` 不含對話內容，但含工具參數的前 200 個字元（例如使用者貼進 bash 指令的內容），屬敏感資料：只供營運者以 `run show` 或 `jq` 查看，不要複製或備份到外部；刪除 Agent 或租戶時其追蹤會一併刪除，執行紀錄與用量保留。

`usage` 列出期間內（UTC，`--from` 當天 00:00 起、`--to` 當天結束為止）的模型呼叫次數、各類 token 總量與成本（美元，精確到 micro-USD）；不指定 `--agent` 時另外列出各 Agent 的小計。`--agent` 可以是 Agent ID（slug）或 key，且只在該租戶內查找。租戶或 Agent 不存在、數值無效時回報錯誤且不寫入任何資料。多租戶部署的完整流程見 [deployment.md](deployment.md)。
