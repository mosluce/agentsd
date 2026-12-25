# 部署

平台是**多租戶**的託管服務：營運者（你）部署一個 `agentsd`、支付模型費用、發邀請碼；每個租戶（console 中稱為 workspace）用邀請碼在 web console 建立 workspace，登記自己的 Discord bot、建立 Agent。正式部署請使用**原生 Linux 的 Docker**：Docker Desktop / OrbStack 不執行 Agent 之間的網路隔離（見 [sandbox.md](sandbox.md)），只適合開發。

需要準備：

- Linux 主機 + Docker Engine
- tool image（Agent 的 `bash` 與檔案工具在其中執行；不含任何 agent CLI）
- 模型 provider 憑證：Anthropic API key，或 AWS 憑證（Amazon Bedrock）
- 對外 HTTPS 網址（`public_url`）：console 登入與 Google Drive 授權都會用到
- 一個 Discord application 作為 **console 登入用的 OAuth app**（見「4. Console 的 Discord OAuth app」）。租戶的 bot 由租戶自己建立與登記（[discord-setup.md](discord-setup.md)），營運者不需要 bot token
- 使用 Google Drive 時：Google OAuth client（[google-drive-setup.md](google-drive-setup.md)）
- 使用 GitHub 連接器時：一個 public GitHub App（[github-app-setup.md](github-app-setup.md)），以及平台主機上的 `git`

## 安全須知：docker socket

平台要透過 Docker API 建立 Agent container，**能存取 docker socket 就等於主機 root**。

- docker socket 只給平台使用，絕不會掛入 Agent container。
- 平台若以 container 執行，必須掛入 socket，請把平台 container 視為高權限元件。
- 建議使用 [rootless Docker](https://docs.docker.com/engine/security/rootless/)，讓 socket 只等同一般使用者權限。
- 同一個 Docker 引擎上只能跑**一個** `agentsd`（共用 container label 與 `agents-net` network）。

## 安裝 gVisor

Agent 的工具 container 預設以 gVisor（`runsc`）執行（設定 `[sandbox] runtime`，見 [configuration.md](configuration.md)）。Docker 沒有註冊 `runsc` 時 `agentsd` 會拒絕啟動，不會自動改用 `runc`。在 Debian / Ubuntu 主機上以 gVisor 官方 apt repository 安裝並註冊：

```sh
curl -fsSL https://gvisor.dev/archive.key | sudo gpg --dearmor -o /usr/share/keyrings/gvisor-archive-keyring.gpg
echo "deb [arch=$(dpkg --print-architecture) signed-by=/usr/share/keyrings/gvisor-archive-keyring.gpg] https://storage.googleapis.com/gvisor/releases release main" | sudo tee /etc/apt/sources.list.d/gvisor.list
sudo apt-get update && sudo apt-get install -y runsc
sudo runsc install                 # 在 /etc/docker/daemon.json 加入 runsc
sudo systemctl restart docker
docker info --format '{{range $name, $_ := .Runtimes}}{{$name}} {{end}}'   # 必須列出 runsc
docker run --rm --runtime=runsc agents-tools:0.1.0 dmesg                  # 建置 tool image（第 1 節）後：輸出提到 gVisor
```

注意：`systemctl restart docker` 會重啟 Docker daemon，請在 `agentsd` 停止（或尚未啟動）時進行。`runsc install` 只在 `/etc/docker/daemon.json` 的 `runtimes` 加入 `runsc`，不改變 Docker 預設 runtime；平台以每個 container 的 `runtime` 欄位指定 `runsc`，主機上其他 container 不受影響。

### 回滾到 runc

gVisor 出問題時（例如某個工作負載與 gVisor 不相容）可暫時改用 `runc`，代價是 Agent 的程式與主機共用 kernel，**不適合多租戶生產環境**，請盡快修復後改回：

```sh
sudo systemctl restart agentsd
docker ps --filter label=agents-hosting.managed --format '{{.Names}}'          # 確認重啟後只有新的 container
docker run --rm --runtime=runc agents-tools:0.1.0 id                           # runc 本身可用
```

先在設定檔 `/etc/agents/agents.toml` 的 `[sandbox]` 區段加入 `runtime = "runc"`（沒有該區段時新增），再執行上面的指令。`agentsd` 啟動時會記錄 WARN。改回 gVisor 時把 `runtime` 設回 `"runsc"`（或刪除該行）並重啟 `agentsd`；舊 runtime 建立的 container 會在啟動清理時移除。

`scripts/gvisor-install.sh` 以同樣的步驟（可重複執行）在 Lima 測試 VM 中安裝。macOS / OrbStack 無法安裝 gVisor，開發時設定 `[sandbox] runtime = "runc"`（啟動時會有警告，不可用於多租戶生產環境）。

## 對外連線防火牆

開網路（egress）的 Agent 只能連公開網際網路，不能連到主機本身、雲端 metadata（`169.254.169.254`）或主機所在的私有網段。Docker 預設不擋這些，必須在主機上安裝 `scripts/egress-firewall.sh` 的規則（細節見 [sandbox.md](sandbox.md) 的「網路」）。**沒有規則時 `agentsd` 啟動時的探測會失敗，所有開網路的 Agent 以無網路執行，並記錄一筆 ERROR**（fail closed）。

需求：Docker 使用 iptables 防火牆後端（預設；`DOCKER-USER` chain 必須存在），主機有 `iptables`、`iptables-restore`（有 `ip6tables` 時 IPv6 一併處理）。腳本需以 root 執行，可重複執行（以 `iptables-restore --noflush` 一次替換整個 chain）：

```sh
sudo scripts/egress-firewall.sh                       # 預設 network agents-net（介面 agents-net）
sudo scripts/egress-firewall.sh --dns 10.0.0.2        # [sandbox] dns 有私有位址時，每個加一次 --dns
sudo scripts/egress-firewall.sh --check               # 規則完整時 exit 0，否則列出缺少的規則並 exit 1
                                                      # 跳到平台 chain 之前若有可能比對到該介面的規則（例如 -I DOCKER-USER 1 -i agents-net -j ACCEPT）也算失敗
sudo scripts/egress-firewall.sh --remove              # 移除規則與 chain
```

- 主機的 resolver（`/etc/resolv.conf`，或 systemd-resolved 的上游）會自動放行 port 53；不需要時加 `--no-host-dns`。
- 其他 network 名稱用 `--network NAME`。`agentsd` 以 network 名稱作為 bridge 介面名稱（不超過 15 個字元時），所以腳本可以在 network 建立之前執行。從舊版升級時，既有的 `agents-net` 介面是 Docker 預設的 `br-<id>`：`agentsd` 下次啟動、沒有 container 使用它時會以固定介面名稱重建，腳本已針對新名稱安裝規則（並印出提示）。
- 規則只作用於 egress bridge 的介面，不影響主機上其他 container 與主機本身的連線。
- 安裝後重新啟動 `agentsd`，啟動日誌應有 `egress probe passed`，而沒有 `internet access for agents is DISABLED`。

### 開機後保留規則

iptables 規則在重新開機後消失，`DOCKER-USER` 也只在 Docker 啟動後存在。建議以 systemd unit 在 Docker 之後、`agentsd` 之前執行腳本（把腳本安裝到固定位置）：

```ini
# /etc/systemd/system/agents-egress-firewall.service
[Unit]
Description=agents-hosting egress firewall
After=docker.service network-online.target
Requires=docker.service
Before=agentsd.service
PartOf=docker.service

[Service]
Type=oneshot
RemainAfterExit=yes
ExecStart=/usr/local/lib/agents/egress-firewall.sh
ExecStop=/usr/local/lib/agents/egress-firewall.sh --remove

[Install]
WantedBy=multi-user.target
```

```sh
sudo install -D -m 0755 scripts/egress-firewall.sh /usr/local/lib/agents/egress-firewall.sh
sudo systemctl daemon-reload
sudo systemctl enable --now agents-egress-firewall
sudo /usr/local/lib/agents/egress-firewall.sh --check
```

並在 `agentsd.service` 的 `[Unit]` 加上 `Requires=agents-egress-firewall.service` 與 `After=agents-egress-firewall.service`。`PartOf=docker.service` 讓 Docker 重啟時一併重新套用（Docker 本身不清除 `DOCKER-USER`）。

也可以用 `iptables-persistent`（`sudo apt-get install iptables-persistent`，執行腳本後 `sudo netfilter-persistent save`），但它在 Docker 之前載入規則，`DOCKER-USER` 不存在時會失敗，且主機 resolver 改變時需要重新儲存，因此建議用上面的 unit。使用 firewalld 或 ufw 時，重新載入可能清掉這些規則：每次重新載入後再執行一次腳本並 `--check`，然後重新啟動 `agentsd`（探測只在啟動時執行）。

## 1. 建置 tool image

```sh
docker build -t agents-tools:0.1.0 images/tools
docker run --rm agents-tools:0.1.0 sh -c 'id; python3 --version; command -v claude codex || echo no-cli'
```

image 內容見 [`images/tools/README.md`](../images/tools/README.md)（bash、coreutils、findutils、git、curl、python3、pip，沒有 claude / codex）。設定檔中指定固定 tag：

```toml
[runtime_image]
image = "agents-tools:0.1.0"
```

（區段名稱沿用 `runtime_image`，內容是 tool image。）

> 從舊版（CLI runtime）升級：舊的 `agents-runtime:*` image 與每個 Agent 的 volume `agents-<id>-home` 不再使用，確認不需要後可手動移除（`docker rmi`、`docker volume rm`）。設定檔中的 `runtime` / `permission_mode` / `allowed_tools` 欄位必須刪除，改用 `model`。

## 2. 模型 provider、平台模型與價格

平台自己呼叫模型，**沒有任何 CLI 登入步驟**；費用由你的 Anthropic API 帳號或 AWS 帳號支付。在設定檔選擇 provider 與平台唯一的模型（細節見 [configuration.md](configuration.md) 與 [model-provider.md](model-provider.md)）：

```toml
[model_provider]
kind = "anthropic"              # 或 "bedrock"（另需 region，auth = "sigv4" | "bearer"）
model = "claude-sonnet-5-5"     # 平台模型，必須是 provider 服務的 Claude 目錄模型，否則啟動失敗
effort = "medium"               # low | medium（預設）| high | xhigh | max

[model_provider.price]          # 必要；範例數字，請以官方價格頁為準
input_per_mtok_micros = 2000000
output_per_mtok_micros = 10000000
cache_write_per_mtok_micros = 2500000
cache_read_per_mtok_micros = 200000
```

平台憑證的呼叫以這組價格計費（`agentsd usage --tenant <id> [--agent <id>] --from YYYY-MM-DD --to YYYY-MM-DD` 查詢，見 `docs/configuration.md` 的「營運者 CLI」）。workspace 登記自己的 Key 後，Agent 可自選模型與 effort，這些呼叫不計價、不計入額度（只顯示呼叫數與 tokens）。OpenAI 模型只能用 workspace 自己的 Key，`OPENAI_API_KEY` 不再被讀取。

平台生圖（選用）：在設定檔加入 `[image_generation]`（`platform = true` 與 `[image_generation.price]`，價格請對照 OpenAI 官方價格頁），並在環境檔設定 `OPENAI_IMAGE_API_KEY`；缺少該變數或價格時 `agentsd` 拒絕啟動。沒有此區段時，只有登記了自己 OpenAI Key 的 workspace 能生圖。這把 Key 只用於生圖，不會啟用 OpenAI 對話模型。

- Anthropic：環境變數 `ANTHROPIC_API_KEY`。
- Bedrock + `sigv4`：標準 AWS credential chain（建議用 IAM role；也可用 `AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY` / `AWS_PROFILE`）。
- Bedrock + `bearer`：環境變數 `AWS_BEARER_TOKEN_BEDROCK`（短期憑證）。

平台啟動時會確認憑證可取得，取不到就拒絕啟動。

**長對話壓縮（選用）**：Claude provider 預設會在長對話的一次執行結束後，於背景請 provider 把較舊的訊息摘要（`[model_provider.compaction]`，預設開啟，欄位見 [configuration.md](configuration.md)）。壓縮呼叫與一般回合一樣計入用量與額度（用量記錄的 `call_kind = 'compaction'`）。升級會套用 migration 22（只做加法：新表與 `model_usage.call_kind`），部署前照慣例備份 DB。回滾：設定 `enabled = false` 後重啟，平台即退回完整歷史（新表留著無害）；或換回舊 binary 與舊 DB。

摘要模型預設就是該次執行的模型（平台憑證時為平台模型），以 `[model_provider.price]` 計價，設定檔不需要修改。若要另外指定摘要模型（例如 `claude-haiku-4-5`），在 `[model_provider.compaction]` 設定 `model`，並同時寫 `[model_provider.compaction.price]`（四個單價欄位，數字以官方價格頁為準）；缺少任一方、或模型不是 provider 能服務的 Claude 目錄模型，平台會拒絕啟動。升級到平台摘要會套用 migration 24（只做加法：`conversation_compactions.kind`，既有列為 `provider`，不再使用）。回滾到舊 binary 時要搭配舊的 DB 備份，因為舊版會讀到新的文字摘要。

### 從 `[[pricing]]` 遷移到平台指定模型

1. 備份目前的設定檔與 `agentsd` binary（回復時要兩者一起用）。
2. 在 `[model_provider]` 設定 `model`（必要）與 `effort`（選用，預設 `medium`）。
3. 把所選模型的價格轉成 `[model_provider.price]` 的四個欄位（數字請以官方價格頁為準）。
4. 刪除所有 `[[pricing]]` 區塊，以及只為平台 OpenAI 而存在的 `[model_provider.openai]`（只為測試改寫端點時才保留 `base_url`）。
5. 選用：從環境檔移除 `OPENAI_API_KEY`（仍設定時只會記錄警告）。
6. 重新啟動 `agentsd`；沒有 DB migration。

回復：舊 binary 與舊設定檔**必須一起**還原（舊 binary 讀不了新設定，新 binary 也拒絕含 `[[pricing]]` 的舊設定）。

## 3. 祕密

```sh
openssl rand -base64 32   # AGENTS_MASTER_KEY：加密已儲存的憑證，務必備份
openssl rand -base64 32   # AGENTS_LINK_SIGNING_KEY
```

以及 console OAuth app 的 `DISCORD_CLIENT_SECRET`（下一節）、模型 provider 憑證（上一節），使用 Drive 時另需 `GOOGLE_CLIENT_SECRET`，啟用 LINE 時另需 `LINE_CHANNEL_SECRET` 與 `LINE_CHANNEL_ACCESS_TOKEN`（見「7. LINE 共用官方帳號」），啟用 GitHub 連接器時另需 `GITHUB_CLIENT_SECRET` 與 App private key（見 [github-app-setup.md](github-app-setup.md)）。把它們放在只有平台使用者可讀的檔案（例如 `/etc/agents/agents.env`，權限 `0600`），**不要**寫進設定檔或版本控制。

```sh
# /etc/agents/agents.env
DISCORD_CLIENT_SECRET=...
AGENTS_MASTER_KEY=...
AGENTS_LINK_SIGNING_KEY=...
ANTHROPIC_API_KEY=...
GOOGLE_CLIENT_SECRET=...
LINE_CHANNEL_SECRET=...          # 選用，啟用 [line] 時
LINE_CHANNEL_ACCESS_TOKEN=...    # 選用，啟用 [line] 時
GITHUB_CLIENT_SECRET=...         # 選用，啟用 [github] 時
GITHUB_APP_PRIVATE_KEY_FILE=/etc/agents/github-app.pem   # 選用，啟用 [github] 時（0640 root:agents）
```

租戶自己的 bot token 由租戶在 console 登記，以 `AGENTS_MASTER_KEY` 加密存在資料庫，平台不會從 `DISCORD_BOT_TOKEN` 讀取任何租戶的 bot。`AGENTS_MASTER_KEY` 遺失後所有 `own` 模式的租戶都必須重新登記 bot。`DISCORD_BOT_TOKEN` 只用於選用的平台共用 bot（見「6. 平台共用 bot」）。

## 4. Console 的 Discord OAuth app

租戶以 Discord 帳號登入 console（`<public_url>/console`，只要求 `identify` scope）。在 [Discord Developer Portal](https://discord.com/developers/applications) 建立一個 application 專門給 console 登入使用（不需要 bot）：

1. **OAuth2 → General**：複製 **Client ID**，填進設定檔：

   ```toml
   [console]
   client_id = "123456789012345678"
   # support_url = "mailto:ops@example.com"   # 選填，顯示在額度用盡與停權頁面
   ```

2. 同一頁按 **Reset Secret** 取得 **Client Secret**，放進環境變數 `DISCORD_CLIENT_SECRET`。
3. **Redirects** 加入 `<public_url>/console/auth/callback`，例如 `https://agents.example.com/console/auth/callback`。網址必須與 `public_url` 完全一致（scheme、網域、路徑前綴）。

console 的 session cookie 帶 `Secure` 與 `__Host-` 前綴，所以 console 必須透過 HTTPS 存取（見「HTTPS reverse proxy」）。console 的頁面與安全性設計見 [console.md](console.md)。

使用者可以自行啟用 console 兩步驟驗證（TOTP）。驗證碼以 30 秒為一個時間窗，平台只接受前後各一個時間窗，所以**主機必須啟用 NTP 校時**（例如 `timedatectl` 顯示 `System clock synchronized: yes`）。時間偏差超過約 30 秒時，所有啟用 2FA 的使用者都會無法登入。TOTP secret 以 `AGENTS_MASTER_KEY` 加密，`agentsd preflight` 的 `decrypt person_totp` 會一併檢查。使用者遺失裝置時的重設流程見 [configuration.md](configuration.md) 的「重設帳號的兩步驟驗證」。

沒有 `[console]` 區段時平台仍會啟動，但沒有人能登入管理 Agent 與 bot。

## 5. 發邀請碼給租戶

平台以邀請制開放。營運者用 CLI 在同一台主機產生一次性邀請碼（CLI 直接開同一個資料庫，`agentsd run` 執行中也可以使用）：

```sh
agentsd --config /etc/agents/agents.toml invite create --expires-in 7d
```

邀請碼只會顯示這一次（資料庫只存 SHA-256），請用安全的管道交給租戶。租戶登入 console 後在「建立 workspace」輸入邀請碼，成為該 workspace 的 owner，接著依 [discord-setup.md](discord-setup.md) 建立並登記自己的 bot、允許 server、建立 Agent。

營運者其他的日常操作：

```sh
agentsd --config /etc/agents/agents.toml tenant list
agentsd --config /etc/agents/agents.toml tenant suspend <tenant-id>     # 2 秒內 bot 下線、執行中的 run 被取消
agentsd --config /etc/agents/agents.toml tenant resume <tenant-id>
agentsd --config /etc/agents/agents.toml tenant set-quota <tenant-id> 25            # 作用於付費的計費帳戶
agentsd --config /etc/agents/agents.toml billing topup <tenant-id> 10 --note 11月加購-1234   # 加購，永不過期
agentsd --config /etc/agents/agents.toml billing topups <tenant-id>
agentsd --config /etc/agents/agents.toml billing list                               # 計費帳戶、週期與付費的租戶
agentsd --config /etc/agents/agents.toml usage --tenant <tenant-id> --from 2026-11-01 --to 2026-11-30
```

完整說明見 [configuration.md](configuration.md) 的「營運者 CLI」。

## 6. 平台共用 bot（選用）

啟用後，尚未登記自己 bot 的租戶（`shared` 模式）可以從 console 一鍵把平台共用 bot 加入自己的 server；已登記 bot 的租戶（`own` 模式）不受影響。共用 bot **必須**是 console 登入用的同一個 Discord application（第 4 節）。

1. Developer Portal（console 的 application）：**Bot** 頁建立 bot，開啟 **Message Content Intent**；**OAuth2 → Redirects** 再加入 `<public_url>/console/discord/install/callback`。
2. 在 **Bot** 頁按 **Reset Token** 取得 token，加進 `/etc/agents/agents.env` 的 `DISCORD_BOT_TOKEN` 變數（共用 bot 專用；檔案權限 `0600`），並備份到 Bitwarden。token 不會出現在日誌、頁面或 CLI 輸出。
3. 設定檔加入：

   ```toml
   [shared_bot]
   enabled = true
   max_guilds = 90   # 共用 bot 可認領的 guild 總數；未驗證的 bot 上限是 100
   ```

4. 重新啟動 `agentsd`。啟動時平台以 `GET /applications/@me` 確認 token 屬於 `[console] client_id` 的 application，並開啟了 Message Content Intent。不符合（token 屬於其他 application、token 無效、intent 未開啟），或 console 的 application 已被某個租戶登記成自己的 bot 時，日誌會記錄錯誤、共用 bot 不上線，`own` 模式租戶的 bot 與 console 照常運作。共用 bot 斷線時以退避重試重新連線。

共用 bot 的行為：

- 只在已認領的 guild 註冊 `/agent` 與 `/schedule`；認領與釋放即時更新指令，不需重啟。私訊用的 `/new` 是全域指令。
- 釋放 guild、租戶從共用改為自己的 bot、刪除租戶時，共用 bot 會離開這些 guild；租戶停權時認領保留，但事件會被忽略。
- 共用 bot 被 Discord server 的管理員踢出時，該 guild 的認領自動解除，安全紀錄寫入一筆沒有操作者的 `guild_removed`。
- 有人用通用邀請連結把共用 bot 加進沒有認領的 guild 時，bot 不回應也不會自動離開（避免誤離開正在完成安裝的 guild）。營運者可以定期清理：

  ```sh
  # 讀取共用 bot 的 DISCORD_BOT_TOKEN（例如先 set -a; . /etc/agents/agents.env; set +a）
  agentsd --config /etc/agents/agents.toml admin shared-guilds          # 未認領的 guild
  agentsd --config /etc/agents/agents.toml admin shared-guilds --all    # 全部 guild 與認領的租戶
  agentsd --config /etc/agents/agents.toml admin shared-leave 123456789012345678
  ```

  `shared-leave` 拒絕離開已被認領的 guild（由該 workspace 在 console 的 Servers 頁釋放）。

容量與 Discord 驗證：共用 bot 進入超過 100 個 guild 需要通過 Discord 的 bot 驗證，Message Content 是 privileged intent，也需要另外申請核准。`max_guilds` 擋在上限以內，名額滿時 console 引導租戶登記自己的 bot；接近上限前就應提出驗證申請。

更換共用 bot 的 token（外洩或被 Discord 重設）：在 Developer Portal **Reset Token**，更新 `/etc/agents/agents.env` 與 Bitwarden 的備份，重新啟動 `agentsd`。認領存在資料庫，不需要租戶重新安裝。

停用：把 `enabled` 改為 `false`（或移除 `[shared_bot]`）後重新啟動。`shared` 模式的租戶會變回「尚未設定 bot」，認領保留，重新啟用後恢復。

## 7. LINE 共用官方帳號（選用）

平台共用一個 LINE OA：租戶以認領碼把 LINE 群組歸屬給 workspace，owner 也能連結自己的 LINE 帳號在 1:1 使用預設 Agent。完整步驟（建立 OA 與 Messaging API channel、webhook、Official Account Manager 設定、費用、疑難排解）見 [line-setup.md](line-setup.md)。

1. 依 line-setup.md 建立 OA，取得 channel secret 與 long-lived channel access token。
2. 把 `LINE_CHANNEL_SECRET`、`LINE_CHANNEL_ACCESS_TOKEN` 加進 `/etc/agents/agents.env`（權限 `0600`），並備份到 Bitwarden。兩者不會出現在日誌、頁面或 CLI 輸出。
3. 設定檔加入 `[line]`（欄位見 [configuration.md](configuration.md)）：

   ```toml
   [line]
   enabled = true
   ```

4. 在 LINE Developers Console 把 Webhook URL 設為 `https://<public_url>/webhooks/line`，開啟 **Use webhook** 與 **Webhook redelivery**（原因見 line-setup.md 的「重新啟動與 webhook redelivery」），按 **Verify**。反向代理必須轉發 `/webhooks/line`。
5. 重新啟動 `agentsd`（migration 自動執行）。日誌中 access token 無效會停用 LINE（Discord 與 console 不受影響）；webhook URL 不一致只會有 warn。

### 重新啟動時的 LINE 訊息

webhook 先把每個 LINE 事件存進資料庫（`line_webhook_events` 表），存好才回應 200。重新啟動期間收到的 LINE 訊息**不會遺失，但會延後**到新程序啟動後才處理：

- 收到關閉訊號後，LINE 事件不再處理，但到 listener 關閉前（包括等待執行結束的 drain，最長約 `limits.run_timeout_secs`），webhook 照常保存事件並回應 200。
- 新程序啟動、LINE 連線成功後，依事件時間順序補處理還沒處理的事件，處理方式與平常相同。補處理通常已超過 reply 時效，結果以 push 送出，計入 push 用量。
- 收到時間超過 `replay_max_age_secs` 的事件不處理，只記錄筆數與時間。
- 每個事件最多處理一次：LINE 重送的事件、同時出現在佇列與補處理中的事件，都只處理一次。
- 事件內容在處理或略過後立即清除，只留 event id 與時間供去重，超過 `event_retention_days` 後整筆刪除。資料庫備份可能含有尚未處理的事件內容。
- 舊程序關閉 listener 到新程序開始監聽的那幾秒，LINE 打不到平台，只能靠 LINE 的 webhook redelivery 重送。

`[line]` 的兩個相關設定（缺省時使用預設值，詳見 [configuration.md](configuration.md)）：

| 設定 | 預設 | 說明 |
|---|---|---|
| `replay_max_age_secs` | `1800`（30 分鐘，`>= 60`） | 重啟後補處理的時限；收到時間超過此值的事件略過 |
| `event_retention_days` | `7`（`>= 1`） | 事件紀錄（去重用）的保留天數 |

相關日誌（都不含訊息內容與 LINE id）：

- `handling saved LINE events received before this start`（info，`count`）：啟動時有待補處理的事件。
- `LINE event`（info，`replayed=true`，附 `kind`、`source`、`redelivery`、`waited_secs`）：每個補處理的事件。平常的事件是 debug 層級、`replayed=false`。
- `skipped saved LINE events older than the replay limit`（warn，`count`、`oldest_received_at`、`newest_received_at`、`replay_max_age_secs`）：超過時限而略過的事件。
- `handling saved LINE events the queue did not deliver`（info，`count`）：每分鐘的掃描處理了沒有經過佇列的事件（佇列滿時），一般不會出現。
- `pruned saved LINE event records`（info，`finished`、`expired_pending`）：每天（與啟動時）清除超過保留期的紀錄。
- `could not save LINE webhook events; answering 500`（warn，附錯誤類別）：資料庫無法寫入，webhook 回應 500。

升級到這個版本的那一次重啟仍由舊版程序關機，drain 期間的 LINE 事件仍會遺失；之後的重啟才不會。

回滾：舊版 binary 會忽略 LINE 的資料表，不需要還原資料庫。還原舊 binary 後，到 LINE Developers Console 關閉 **Use webhook**（否則 LINE 會持續對不存在的 endpoint 送事件），並把已加入群組的 OA 視需要移出。回滾期間認領與連結保留在資料庫中，重新啟用後恢復。

停用：把 `enabled` 改為 `false`（或移除 `[line]`）後重新啟動，認領與連結保留。

## 8. 拆成 ingress 與 worker 兩個 service（選用）

預設（`[ingress] mode = "embedded"`）下，`agentsd` 一個程序同時負責接收與處理訊息，行為與過去相同。改成 `external` 後，接收端拆成獨立的 `agents-ingress` service，讓 worker 可以頻繁重啟而不中斷接收。

| service | 角色 | 重啟頻率 |
|---|---|---|
| `agents-ingress`（`agentsd ingress`） | Discord gateway 連線、LINE webhook listener（`[ingress] listen`，預設 `127.0.0.1:8081`）；收到的事件先存進資料庫的 inbound queue | 很少 |
| `agentsd`（`agentsd run`） | worker：消費 queue、執行 Agent、console、排程、migration | 一般部署都會 |

### 哪些變更需要重啟 ingress

- 需要重啟 `agents-ingress`（也要重啟 `agentsd`）：`channel-discord` 的 ingress、`bot.rs`、supervisor；`channel-line` 的 webhook；ingress 使用的 store schema；`[ingress]`、`[line]`、`[shared_bot]` 設定；`/etc/agents/agents.env` 的祕密（bot token、`LINE_CHANNEL_SECRET`、`LINE_CHANNEL_ACCESS_TOKEN`）。
- 只需重啟 `agentsd`：其他所有變更。

### 從 embedded 切換到 external

1. 先以 embedded（預設）部署目標版本，確認一切正常。
2. 在 `agents.toml` 設定：

   ```toml
   [ingress]
   mode = "external"
   listen = "127.0.0.1:8081"
   ```

3. 執行 `scripts/lima-prod-setup.sh`。它會安裝並 enable `agents-ingress.service`；只有在 `agents.toml` 的 `[ingress]` 區段有 `mode = "external"` 時才啟動，否則保持停止並在日誌說明原因。腳本可重複執行。
4. 在 Cloudflare Zero Trust 的 tunnel，為 public hostname 新增 Public Hostname path 規則：`/webhooks/line` -> `http://localhost:8081`，順序必須排在 `http://localhost:8080` 的 catch-all 規則**之前**。這需要營運者在 dashboard 手動操作。
5. 重新啟動 `agentsd`（`sudo systemctl restart agentsd`），讓它改用 queue consumer 模式、不再自己連 Discord 或接 LINE webhook。
6. 驗證：LINE Developers Console 按 **Verify**；Discord bot 在線；`journalctl -u agents-ingress` 沒有錯誤。

### Migration 規則

migration 只由 `agentsd` 執行。`agents-ingress` 啟動時會等待 schema 夠新才開始接收，因此部署時先重啟 `agentsd`、再重啟 ingress 即可。碰到 `inbound_events`、`discord_connections` 的 migration 必須是 additive（只新增欄位或表），這樣舊版 ingress 在 worker migrate 之後仍能正常運作。

### 回滾

1. 把 `agents.toml` 的 `[ingress] mode` 改回 `"embedded"`（或移除 `[ingress]`）。
2. `sudo systemctl disable --now agents-ingress`。
3. 還原舊 binary（`/usr/local/bin/agentsd`）；資料庫不需要還原，舊版會忽略 inbound queue 的資料表。
4. 把 Cloudflare 的 `/webhooks/line` path 規則移除（或改指向 `http://localhost:8080`）。
5. 重新啟動 `agentsd`。

### 限制

- **ingress 自己重啟的空窗**：這段時間的 Discord 訊息會遺失（gateway 沒有重送）；LINE 依賴 webhook redelivery（見 [line-setup.md](line-setup.md)）。所以 ingress 應該少重啟。
- 過去 worker 關機時會回「shutting down」的訊息，現在不存在：worker 重啟期間收到的訊息會存進 queue，新程序啟動後處理。

## 方式 A：直接執行 binary（建議）

```sh
cargo build --release -p agentsd
sudo install -m 0755 target/release/agentsd /usr/local/bin/agentsd
```

平台使用者需要能存取 docker socket（加入 `docker` 群組，或使用 rootless Docker 時以該使用者執行）。

### 專屬的非 root 帳號

`agentsd` 應以專屬的非 root 帳號執行：tool container 以該帳號的 uid:gid 執行，`data_dir` 與工作目錄 `0700` 只有它能存取（見 [sandbox.md](sandbox.md) 的「權限模型」）。以 root 執行時雖然可用（container 改用 `[sandbox] container_user`，預設 `1000:1000`），但平台進程本身就是 root，不建議。若仍以 root 執行，`container_user` 必須是**專屬的 uid:gid，主機上沒有任何帳號使用該 uid**（許多 Linux 主機上 `1000` 就是第一個使用者）：Agent 的程序與工作目錄的檔案在主機上就是這個 uid。平台啟動時若在 `/etc/passwd` 找到同 uid 的帳號，會記錄一筆 WARN（只寫出 uid）。確認方式：

```sh
getent passwd 64000 || echo "uid 64000 is free"      # 換成要用的 uid；沒有輸出帳號才可使用
```

```toml
[sandbox]
container_user = "64000:64000"
```

```sh
sudo useradd --system --create-home --home-dir /var/lib/agents --shell /usr/sbin/nologin agents
sudo usermod -aG docker agents                       # 存取 docker socket（等同主機 root，見上方「安全須知」）
sudo install -d -m 0700 -o agents -g agents /var/lib/agents/data
```

設定檔 `data_dir = "/var/lib/agents/data"`，環境變數檔 `/etc/agents/agents.env` 權限 `0600`、擁有者 `agents`。`nologin` 帳號不能以 `sudo -u agents sg docker` 互動測試，請直接用下面的 systemd service（以 `SupplementaryGroups=docker` 取得 socket 權限）。

### systemd

```ini
# /etc/systemd/system/agentsd.service
[Unit]
Description=agents-hosting platform
After=docker.service network-online.target
Requires=docker.service

[Service]
User=agents
Group=agents
SupplementaryGroups=docker
EnvironmentFile=/etc/agents/agents.env
ExecStart=/usr/local/bin/agentsd --config /etc/agents/agents.toml run
Restart=on-failure
# 關閉時會等待執行中的 run 最多 limits.run_timeout_secs（預設 600 秒），
# 再清除所有 Agent container。停止逾時必須大於它，否則平台會在清理前被強制終止。
TimeoutStopSec=660
KillMode=mixed

[Install]
WantedBy=multi-user.target
```

```sh
sudo systemctl daemon-reload
sudo systemctl enable --now agentsd
journalctl -u agentsd -f
```

### systemd sandboxing

`agentsd.service` 另外加上下列 sandbox 指令（`scripts/lima-prod-setup.sh` 已包含；手動部署請一併加入 `[Service]`）：

```ini
NoNewPrivileges=yes
ProtectSystem=strict
ReadWritePaths=/var/lib/agents
ProtectHome=yes
PrivateTmp=yes
PrivateDevices=yes
ProtectKernelTunables=yes
ProtectKernelModules=yes
ProtectKernelLogs=yes
ProtectControlGroups=yes
ProtectClock=yes
ProtectHostname=yes
RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6
RestrictNamespaces=yes
RestrictRealtime=yes
RestrictSUIDSGID=yes
LockPersonality=yes
MemoryDenyWriteExecute=yes
SystemCallArchitectures=native
SystemCallFilter=@system-service
CapabilityBoundingSet=
AmbientCapabilities=
UMask=0077
```

- **檔案系統**：`ProtectSystem=strict` 讓整個檔案系統唯讀，只有 `ReadWritePaths`（`data_dir` 所在的 `/var/lib/agents`）可寫；`ProtectHome`、`PrivateTmp`、`PrivateDevices` 隱藏家目錄、共用的 `/tmp` 與裝置。`data_dir` 不在 `/var/lib/agents` 下時，要把它加進 `ReadWritePaths`。
- **kernel**：`ProtectKernel*`、`ProtectControlGroups`、`ProtectClock`、`ProtectHostname` 禁止改 kernel 參數、載入模組、讀 kernel log、改 cgroup、時鐘與 hostname。
- **權限**：`NoNewPrivileges`、空的 `CapabilityBoundingSet` / `AmbientCapabilities`、`RestrictSUIDSGID`、`LockPersonality` 讓平台程序沒有任何 Linux capability，也無法提權。
- **執行與網路**：`MemoryDenyWriteExecute`（目前依賴沒有 JIT；若遇到問題可移除這一項）、`SystemCallFilter=@system-service`、`SystemCallArchitectures=native`、`RestrictNamespaces`、`RestrictRealtime`，以及只允許 `AF_UNIX`（docker socket）與 `AF_INET` / `AF_INET6`。
- **限制**：加入 `docker` 群組仍等同主機 root（見「安全須知：docker socket」）。docker socket 是 `AF_UNIX`，不受 `ProtectSystem` 影響；container 的建立與掛載由 dockerd 執行，也不受這些指令限制。sandbox 只降低 `agentsd` 本身被攻破時對檔案系統與 kernel 的直接影響。未合併的 tenant disk quota 分支若需要額外 capability，要重新檢視 `CapabilityBoundingSet`。
- **驗證**：`systemd-analyze verify agentsd.service` 沒有指令錯誤；`systemd-analyze security agentsd`（unit 檔離線分析 `systemd-analyze security --offline=true <unit>`）在 Lima `agents-linux` VM 的總分為 **1.7（OK）**。上線後確認一般對話與排程沒有 `EPERM`（`journalctl -u agentsd | grep -i 'operation not permitted'`）。
- **回滾**：還原舊的 unit 檔後執行 `sudo systemctl daemon-reload && sudo systemctl restart agentsd`。

## 方式 B：以 Docker 執行平台

```sh
docker build -t agentsd:0.1.0 .
```

注意：**`data_dir` 在主機與平台 container 內必須是同一個絕對路徑。** Agent container 由主機的 Docker 引擎建立，bind mount 使用的是主機路徑。平台 container 可使用預設網路並發佈 `[server].listen` 的埠（此時 `listen` 要綁 `0.0.0.0:<port>`，並只對 reverse proxy 開放）；也可用 `network_mode: host`。

```yaml
# compose.yaml
services:
  agentsd:
    image: agentsd:0.1.0
    network_mode: host        # 或改用 ports，並把 [server].listen 設為 0.0.0.0:8080
    restart: on-failure
    stop_grace_period: 660s   # 大於 limits.run_timeout_secs
    env_file: /etc/agents/agents.env
    environment:
      AGENTS_CONFIG: /etc/agents/agents.toml
    volumes:
      - /var/run/docker.sock:/var/run/docker.sock
      - /etc/agents/agents.toml:/etc/agents/agents.toml:ro
      - /srv/agents:/srv/agents          # data_dir = "/srv/agents"，兩邊路徑相同
```

`agents.toml` 中 `data_dir = "/srv/agents"`。

使用 `ports` 並讓 `[server].listen` 綁 `0.0.0.0:8080` 時（container 內的位址不是 loopback），**必須**在 `agents.toml` 設定 `allow_public_listen = true`，否則平台拒絕啟動。同時只把 port 發佈到主機 loopback（`ports: ["127.0.0.1:8080:8080"]`），讓只有同機的 reverse proxy / cloudflared 能連到；若 proxy 會帶真實 client IP header，也要設定 `client_ip_header`（見 [configuration.md](configuration.md)）。

## 正式環境：VPS

正式環境跑在一台 VPS（Ubuntu 26.04，`prod.example.com`）：原生 Linux，可以使用 gVisor 與對外連線防火牆，Cloudflare Tunnel 負責對外連線，不需要開入站 port。程式在 CI 建置（release workflow），營運者用 `scripts/deploy-prod.sh` 從自己的機器部署；主機上不安裝 Rust，也不編譯任何東西。`prod-to-vps` 之前的 Mac + Lima 做法見下方已過時的「方式 C」。

### 1. 面板防火牆

在主機商管理面板的防火牆只開入站 **22（SSH）**，其餘全部拒絕。平台不需要任何入站 port：`agentsd` 只聽 `127.0.0.1:8080`、`agents-ingress` 只聽 `127.0.0.1:8081`，由 `agents-cloudflared` 以對外連線接進 Cloudflare。

### 2. 主機 bootstrap（兩步驟）

`scripts/vps-bootstrap.sh` 以 root 在全新的 VPS 上執行一次，可重複執行。它會建立 `deploy` 使用者（`sudo` 免密碼，並複製 root 的 `authorized_keys`）、移除預裝的 `monarx-agent`、建立 2 GiB swap，並準備 SSH 加固設定（禁止 root 與密碼登入）。

SSH 加固**預設只暫存、不套用**，避免尚未確認 `deploy` 可登入就把自己鎖在門外，所以分兩步：

```sh
# 第一步：建立 deploy 等，SSH 設定只暫存
ssh root@prod.example.com 'bash -s' < scripts/vps-bootstrap.sh
# 在另一個終端機確認 deploy 可以登入且 sudo 免密碼
ssh deploy@prod.example.com sudo -n true
# 第二步：確認後才套用 SSH 加固
ssh root@prod.example.com 'bash -s -- --apply-sshd' < scripts/vps-bootstrap.sh
```

`--apply-sshd` 在 `deploy` 的 `authorized_keys` 為空時會拒絕執行，套用後會以 `sshd -T` 確認 `permitrootlogin no`、`passwordauthentication no`、`kbdinteractiveauthentication no` 都生效，否則失敗。之後把 `~/.ssh/config` 中 `prod.example.com` 的 `User` 改為 `deploy`；`ssh root@…` 與密碼登入都應該被拒絕。

### 3. Host setup

`scripts/prod-host-setup.sh` 在主機上以 `deploy` 執行（它會自己用 `sudo` 重新執行），可重複執行，第二次執行會回報 `no changes`。先把 `scripts/` 目錄複製到主機：

```sh
git archive origin/main scripts | ssh prod.example.com 'rm -rf ~/agents-setup && mkdir -p ~/agents-setup && tar -x -C ~/agents-setup'
ssh prod.example.com ~/agents-setup/scripts/prod-host-setup.sh
```

它安裝 `sqlite3`、`age`、`rclone`、`git`（GitHub 連接器的傳輸）等套件、Docker Engine、gVisor（呼叫 `scripts/gvisor-install.sh`）與 cloudflared；建立專屬帳號 `agents`、`/var/lib/agents/data`（`0700`）、`/etc/agents`（`0750 root:agents`）、`/var/backups/agents`、`/opt/agents/releases`；安裝對外連線防火牆與 systemd units（`agents-egress-firewall`、`agentsd`、`agents-ingress`、`agents-cloudflared`（使用 `--protocol http2`）、每日 `agents-backup.timer`、每 15 分鐘 `agents-backup-db.timer`）。`DOCKER_SOURCE=ubuntu` 可改用 Ubuntu 的 `docker.io` 套件，預設為 download.docker.com 的 `docker-ce`。

注意：

- `/etc/agents/agents.env` 不存在時，腳本以結束碼 1 中止並提示：**它不會自動產生 key**。搬遷時新產生的 `AGENTS_MASTER_KEY` 會讓已加密的 bot token、模型 key 與 Google 憑證全部無法解密，所以請從舊主機或 Bitwarden 放入。
- 腳本不會啟動 `agentsd`、`agents-ingress` 與 `agents-cloudflared`。新舊主機用的是同一組 Discord bot 與 LINE OA 憑證，兩邊的 `agentsd` 同時跑會重複回覆、排程也會觸發兩次；所以 `agentsd` 與 `agents-ingress` 在切換之前必須保持停止。`agents-cloudflared` 用的是新主機自己的 tunnel 與網域，可以先啟動（`sudo systemctl enable --now agents-cloudflared`），Cloudflare 介面要 tunnel 連上後才能設定路由；切換後 `deploy-prod.sh --first-start`（見下）會啟動並 enable 它們。`prod-host-setup.sh --enable-services` 只 enable、不啟動，通常用不到。
- `agents-ingress` 只在 `agents.toml` 有 `[ingress] mode = "external"` 時使用（見上方「8. 拆成 ingress 與 worker 兩個 service」）。這時新 tunnel 的 public hostname 要先加 path 規則 `/webhooks/line` → `http://localhost:8081`，排在 catch-all `http://localhost:8080` 之前。
- 腳本結尾會列出營運者要放入的檔案哪些還缺（內容不會印出）。

營運者放入 `/etc/agents/` 的檔案：

| 檔案 | 內容 |
|---|---|
| `agents.toml` | 平台設定（`data_dir = "/var/lib/agents/data"`、`[sandbox] runtime = "runsc"`、正式 `public_url`、`[server] client_ip_header = "CF-Connecting-IP"`） |
| `agents.env` | `0600`、擁有者 `agents`；含 `AGENTS_MASTER_KEY`、`AGENTS_LINK_SIGNING_KEY`、`DISCORD_CLIENT_SECRET`（以及 LINE 等選用的祕密） |
| `aws-credentials` | 專用 IAM user 的金鑰（`0600`，擁有者 `agents`），只給呼叫模型所需的權限（見下方） |
| `cloudflared.token` | 正式環境 tunnel 的 token（不要與開發環境共用 tunnel） |
| `r2.env` | `0600`、擁有者 `agents`；異地備份用的 R2 憑證：`R2_ACCOUNT_ID`、`R2_ACCESS_KEY_ID`、`R2_SECRET_ACCESS_KEY`，選填 `R2_BUCKET`（預設 `agents-prod-backup`） |
| `backup-age.pub` | 備份加密用的 age 公鑰（可以公開）。**age 私鑰只存在 Bitwarden，絕不放在主機上** |

`r2.env` 或 `backup-age.pub` 缺少時，異地備份會略過並寫一行 log，不會上傳未加密的資料；本機備份不受影響。

Bedrock 的 IAM 權限依端點而定：透過 Bedrock mantle 端點呼叫的帳號需要 `bedrock-mantle:CreateInference`（錯誤訊息會寫出被拒絕的 action 與 resource，以它為準）：

```json
{
  "Version": "2012-10-17",
  "Statement": [
    {
      "Effect": "Allow",
      "Action": "bedrock-mantle:CreateInference",
      "Resource": "arn:aws:bedrock-mantle:us-east-1:<帳號ID>:project/default"
    }
  ]
}
```

### 4. Release 建置與部署

建置在 GitHub Actions：對 main 上的 commit 觸發 `release.yml`（`workflow_dispatch`，輸入完整 40 碼 SHA）。它檢查該 SHA 是 `origin/main` 的祖先、執行 `scripts/security-audit.sh`（cargo-deny）、在 `ubuntu-24.04` 以 `cargo build --release --locked -p agentsd` 建置，並上傳 artifact `agentsd-<sha>`（`agentsd`、`agentsd.sha256`、`SOURCE_SHA`、`tools-tree`，保留 90 天）。

```sh
gh workflow run release.yml --ref main -f sha=<40 碼 SHA>
gh run list --workflow release.yml --limit 3     # 等 workflow 成功
scripts/deploy-prod.sh <sha>                     # sha 可用 7 到 40 碼，會解析成完整 SHA
```

`deploy-prod.sh` 在營運者的機器上執行（macOS 的 bash 3.2 或 Linux；需要 `ssh`、`git`、`gh`、`curl`，以及 `sha256sum` 或 `shasum`），透過 SSH 操作主機。流程：

1. 確認 SHA 是 `origin/main` 的祖先，用 `gh run download` 取得 artifact，在本機與主機各驗證一次 sha256，安裝到 `/opt/agents/releases/<sha>/`。
2. `images/tools` 與目前部署的版本不同時才在主機上重建 tool image（`agents-tools:<sha12>`；已存在就不重建）。`agents-tools:dev` 只在預檢期間指向新 image，預檢後改回運行中版本的 image，切換時才指向新的。
3. **預檢**：新 binary 對 DB 的快照執行 `agentsd preflight`，再用 `--serve 127.0.0.1:8082` 從快照提供 console，要求 `/console/login` 回 200（`/console` 未登入時是 303 導向登入頁）。快照含租戶資料，用完一定刪除。到這裡為止任何失敗都不會動到正式環境。加 `--stage-only` 時到此結束。
4. **等 worker 閒置**：每 5 秒查一次 DB，直到沒有 `runs.result = 'running'`、也沒有 `inbound_events.state = 'claimed'`（開始時間早於 `[limits] run_timeout_secs` 加 60 秒的 `running` 紀錄視為崩潰殘留，略過）。超過 `--max-wait`（預設 15 分鐘，`0` 只查一次）就以結束碼 3 中止，什麼都不改。
5. 停止 `agentsd`、備份 DB 為 `/var/backups/agents/pre-deploy-<sha>.db`、切換 `/opt/agents/current` symlink、啟動、健康檢查（最長 `HEALTH_TIMEOUT` 秒，新程序必須穩定存活 `HEALTH_MIN_UP` 秒，本機與對外 `/console/login` 都回 200）。
6. 健康檢查失敗時自動回滾：**binary 與 DB 一起還原**（`pre-deploy-<sha>.db`，新版運行期間的寫入會遺失），結束碼 1。成功時寫入 `/usr/local/bin/agentsd.sha`，並保留最近 5 個 release（另加前一版）與 5 份 pre-deploy 備份。

從停止服務開始，Ctrl-C 等訊號會被忽略，避免中途留下半套狀態。

主機目錄配置：`/opt/agents/releases/<sha>/`（`agentsd`、`agentsd.sha256`、`SOURCE_SHA`、`tools-tree`、`tools-image`、`previous`）、`/opt/agents/current -> releases/<sha>`、`/usr/local/bin/agentsd -> /opt/agents/current/agentsd`、`/usr/local/bin/agentsd.sha`。

指令與環境變數：

| 指令 | 用途 |
|---|---|
| `scripts/deploy-prod.sh <sha>` | 部署 main 上的 commit；`agents-ingress` 不重啟，停機期間它繼續把事件存進 DB |
| `scripts/deploy-prod.sh --with-ingress <sha>` | 同上，健康檢查通過後再把 `agents-ingress` 重啟到新版。ingress 程式、`[ingress]`／`[line]`／`[shared_bot]` 設定或 channel 祕密有變動時使用（判斷方式見上方「哪些變更需要重啟 ingress」） |
| `scripts/deploy-prod.sh --stage-only <sha>` | 下載、安裝、建 tool image、預檢後結束，不影響運行中的版本；之後部署同一個 SHA 時不重傳、不重建 |
| `scripts/deploy-prod.sh --max-wait <分鐘> <sha>` | 等 worker 閒置的上限，預設 15 |
| `scripts/deploy-prod.sh --no-start <sha>` | 安裝、預檢、切換 symlink 並寫入 `agentsd.sha`，**不啟動**（`agentsd` 必須是停止狀態）；切換前的演練用 |
| `scripts/deploy-prod.sh --first-start <sha>` | 新主機第一次啟動（切換當下，舊主機已停止）：啟動 `agentsd`、`agents-ingress`（external mode）與 `agents-cloudflared`，健康後 enable；不健康時停止並 disable `agentsd` 與 `agents-ingress`（cloudflared 保持運行） |
| `scripts/deploy-prod.sh --rollback [<sha>] [--restore-db]` | 切回保留的 release；預設是目前版本之前的那一版。`agents-ingress` 一併重啟到目標版本 |
| `scripts/deploy-prod.sh --status` | 顯示目前 SHA、服務狀態、保留的 release 與 pre-deploy 備份 |

`PROD_HOST` 與 `PUBLIC_URL` 不寫在 repo 裡：放在操作者本機的 `~/.config/agentsd/deploy.env`（shell 格式，例如 `PROD_HOST=prod.example.com`），或以環境變數指定（優先）。兩者都沒有設定時，腳本會拒絕執行。`scripts/staging-smoke.sh` 的 `E2E_ORIGIN` 也可以放在同一個檔案。

| 環境變數 | 預設 |
|---|---|
| `PROD_HOST` | 必填（SSH 使用者取自 `~/.ssh/config`，應為 `deploy`） |
| `PUBLIC_URL` | 必填，例如 `https://agents.example.com`；設為空字串則略過對外檢查 |
| `HEALTH_TIMEOUT` | `90` 秒 |
| `HEALTH_MIN_UP` | `30` 秒 |

等待閒置逾時為 3（什麼都沒改）；其他中止，或自動回滾後才結束，結束碼都是 1；成功為 0。

回滾：目標 release 的 migration 版本比目前的資料庫新時，`--rollback` 會拒絕（舊 binary 不認得新 schema）。確定要回到前一版時加 `--restore-db`：它還原 `pre-deploy-<目前版本>.db`，**該次部署之後的所有寫入都會遺失**（現行 DB 另存為 `pre-restore-*.db`）。還原 DB 前會先停 `agents-ingress`（之後隨 `agentsd` 啟動），它在備份之後收到的事件也會一起丟掉。目標版本從未在這台主機健康啟動過、沒有記錄 schema 版本時，要加 `--force-schema` 才會繼續（資料庫原樣保留）；這兩個旗標只用於 `--rollback`。

### 5. `agentsd preflight`

`preflight` 在**不產生副作用**的前提下，對一個資料目錄（例如正式 DB 的副本）執行 `agentsd run` 啟動時的檢查，部署與還原演練都用它。

```sh
sudo systemd-run --quiet --collect --wait --pipe --uid=agents --gid=agents -p SupplementaryGroups=docker -p EnvironmentFile=/etc/agents/agents.env -p WorkingDirectory=/var/lib/agents -p UMask=0077 /usr/local/bin/agentsd --config /etc/agents/agents.toml preflight --data-dir /var/lib/agents/preflight/check
```

用法是 `agentsd [--config <path>] preflight --data-dir <dir> [--serve <ip:port>]`，必須以與正式環境相同的帳號與環境變數（`AGENTS_MASTER_KEY`）執行，否則解密檢查會失敗。

- `--data-dir`（必填）：取代設定檔的 `data_dir`；目錄必須已存在（preflight 不會建立它）。DB 檔不存在時會建立空的 DB 並套用 migration，`database` 行會標示 `new empty database`。
- `--serve`：檢查全部通過後，在這個**loopback** 位址（`127.0.0.1:8082`、`[::1]:8082`；只接受 IP:port 字面值，`localhost` 與非 loopback 位址會以結束碼 2 拒絕）提供 web console（`/console/...`）與 API，直到收到 SIGTERM 或 Ctrl-C。bot 連線、LINE、Google、圖片生成、排程與 run 都是關閉的。

結束碼：`0` 全部通過（`--serve` 時為正常停止）、`1` 任一檢查失敗、`2` 參數錯誤。

stdout 逐行輸出每項檢查的結果，依序為：`config`、`model credentials`、`data_dir`、`database`（含 schema 版本）、對 `tenant_bots`、`tenant_model_keys`、`drive_credentials`、`calendar_credentials`、`github_connections` 逐筆解密（只回報成功與失敗筆數，不輸出內容）、`google connectors`、有 `[github]` 時的 `github connector`（主機的 `git` 能否執行）、`container engine`、`sandbox runtime`（非 gVisor 時會警告）、`tool image`、`tool container user`，最後一行為 `preflight: OK` 或 `preflight: FAILED (<n> checks failed)`。`config` 或 `data_dir` 失敗時會直接跳到最後一行，`container engine` 失敗時不會檢查後面三項。

**一定不做的事**：`cleanup_orphans`（不會移除任何 container）、egress network 或探測 container、建立或移除任何 container、連線 Discord / LINE / Google、對外傳送訊息。它寫入的檔案只在 `--data-dir` 內：`agents.db`（與 `-wal`、`-shm`）以及 container user 的探測檔（用完即刪）。

注意 `--serve` 仍會寫入 `--data-dir` 內的 DB：中斷的 workspace 刪除會被完成、中斷的 run 會被標為 interrupted，console 上的操作也會寫入。所以**一律對 DB 的副本執行，不要對正式 DB 執行**。

### 6. 備份與從 R2 還原演練

備份由兩個 timer 以 `agents` 帳號執行 `/usr/local/lib/agents/backup.sh`（來自 `scripts/prod-backup.sh`）：

- `agents-backup.timer`（每日 18:30 UTC，`backup.sh daily`）：本機備份到 `/var/backups/agents`（`agents-*.db` 與 `workspaces-*.tar.gz` 各保留 14 份），再把 workspaces（**不含 `runs/`**）以 age 加密後上傳 R2 `workspaces/<UTC 時間>.tar.gz.age`。
- `agents-backup-db.timer`（每 15 分鐘，`backup.sh db`）：SQLite 一致性快照先以 gzip 壓縮、再以 age 加密，上傳 R2 `db/<UTC 時間>.db.gz.age`（加密後的資料無法壓縮，所以順序是先壓縮後加密）。

R2 的保留期限由 bucket 的 lifecycle 規則決定（`db/` 7 天、`workspaces/` 30 天，建立方式見下方「建立 R2 bucket」）。`runs/` 含工具參數片段，不會離開主機。

**建立 R2 bucket**（一次性，在 Cloudflare dashboard 操作）：

1. **R2 Object Storage** → **Create bucket**：名稱 `agents-prod-backup`（與 `r2.env` 的 `R2_BUCKET` 預設值相同），Location 選 Automatic，Default storage class 選 Standard。
2. 進入該 bucket → **Settings** → **Object lifecycle rules** → 新增兩條：
   - prefix `db/`：上傳後 **7 天**刪除
   - prefix `workspaces/`：上傳後 **30 天**刪除

   沒有這兩條規則，備份會無限累積。
3. 回到 R2 首頁 → **Manage API tokens** → **Create API token**：權限 **Object Read & Write**，**Specify bucket(s)** 只選 `agents-prod-backup`，TTL 不設（Forever）。建立後畫面只顯示一次 **Access Key ID** 與 **Secret Access Key**；**Account ID** 在 R2 首頁右側。
4. 三個值存成主機上的 `/etc/agents/r2.env`（`0600`，擁有者 `agents`），格式：

   ```
   R2_ACCOUNT_ID=...
   R2_ACCESS_KEY_ID=...
   R2_SECRET_ACCESS_KEY=...
   ```

5. 產生 age 金鑰：`age-keygen -o key.txt`。私鑰（`key.txt` 全部內容）存進 Bitwarden 後刪除檔案；公鑰（`# public key:` 那一行的 `age1…`）存成主機的 `/etc/agents/backup-age.pub`。主機上不放私鑰。

用量（2026-11 實測）：DB 8.9 MB，gzip 後約 3.5 MB；每 15 分鐘一份保留 7 天約 2.4 GB，加上 workspaces 保留 30 天，在 R2 免費額度（10 GB 儲存、每月 100 萬次寫入）內；下載不收費。DB 成長後可用 `rclone size r2:agents-prod-backup` 檢查。

**還原演練**（建議在搬遷與每次調整備份後各做一次）。在一個暫時目錄還原，不要碰正式資料。age 私鑰從 Bitwarden 取出，只放在演練期間的暫存檔，結束後刪除：

```sh
export RCLONE_CONFIG_R2_TYPE=s3 RCLONE_CONFIG_R2_PROVIDER=Cloudflare RCLONE_CONFIG_R2_NO_CHECK_BUCKET=true RCLONE_CONFIG_R2_NO_HEAD=true
export RCLONE_CONFIG_R2_ACCESS_KEY_ID=<R2_ACCESS_KEY_ID> RCLONE_CONFIG_R2_SECRET_ACCESS_KEY=<R2_SECRET_ACCESS_KEY>
export RCLONE_CONFIG_R2_ENDPOINT=https://<R2_ACCOUNT_ID>.r2.cloudflarestorage.com
mkdir -m 0700 drill && cd drill
rclone lsf r2:agents-prod-backup/db/ | tail -3                 # 找最新的 db 副本
rclone copyto r2:agents-prod-backup/db/<時間>.db.gz.age db.gz.age
rclone copyto r2:agents-prod-backup/workspaces/<時間>.tar.gz.age ws.tar.gz.age
install -m 0600 /dev/null key.txt && "$EDITOR" key.txt         # 貼上 Bitwarden 中的 age 私鑰
mkdir -m 0700 restored
age -d -i key.txt db.gz.age | gunzip > restored/agents.db
age -d -i key.txt ws.tar.gz.age | tar -xz -C restored
tar -tzf <(age -d -i key.txt ws.tar.gz.age) | grep -c '^\./runs' # 應該是 0：沒有 runs/
shred -u key.txt 2>/dev/null || rm -f key.txt
```

接著對還原的 DB 執行 `agentsd preflight`（以主機上有 `AGENTS_MASTER_KEY` 的帳號與環境，見上一節的 `systemd-run` 範例，`--data-dir` 改成還原目錄，目錄需讓 `agents` 帳號可存取）。成功條件：結束碼為 0、四個 `decrypt …` 行全部是 `ok`、`database` 行顯示預期的 schema 版本。演練結束後刪除整個 `drill` 目錄（含租戶資料）。

### 7. 升級與驗證

日常升級見「升級」一節，上線檢查見「部署驗證清單」。

### 8. 更換網域（`public_url`）

搬到新主機時若改用新網域（例如從 `old.example.com` 改為 `agents.example.com`，使用新的 tunnel），除了修改 `agents.toml` 的 `public_url`，還要更新以下第三方設定：

| 地方 | 設定 | 何時改 |
|---|---|---|
| Discord Developer Portal（console 的 application） | OAuth2 Redirects：`<public_url>/console/auth/callback`，以及共用 bot 安裝流程的 redirect | 切換前加入，可與舊網址並存 |
| LINE Developers：LINE Login channel | Callback URL | 切換前加入，可並存 |
| Google Cloud Console | Drive、Calendar 的 OAuth redirect URI；Picker 的 JavaScript origins | 切換前加入，可並存 |
| GitHub App 設定 | Callback URL `<public_url>/github/callback`、Homepage URL | 切換前加入，可並存 |
| LINE Developers：Messaging API channel | Webhook URL `<public_url>/webhooks/line`（只能填一個） | 切換當下，緊接在新主機啟動之後，按 Verify |
| Cloudflare | 舊網域的 public hostname 移到新 tunnel，並加 Redirect Rule：301 到新網域，保留路徑與 query | 確認新網域正常之後 |

`public_url` 只能有一個：OAuth 的 redirect 一律回到它，而 state cookie 屬於發起登入的網域，所以舊網域必須用 301 轉址，不能和新網域同時直接服務。使用者要在新網域重新登入。

## 方式 C：在 Mac 上以 Lima VM 執行（已過時）

> **已過時**：正式環境已改為 VPS，請改看上方「正式環境：VPS」。本節只保留作為搬遷期間的參考，將隨 `scripts/lima-prod-setup.sh` 一併移除。`agents-linux` 測試 VM（`scripts/test-linux.sh`）不受影響。

使用者少（約 10 個活躍使用者）時，可以在一台常開的 Mac 上以 Lima VM 執行正式環境：VM 內是原生 Linux，可以使用 gVisor 與對外連線防火牆，Cloudflare Tunnel 負責對外連線，不需要開 port。可用性取決於這台 Mac（睡眠、重開機、斷電、斷網都會中斷服務），需要穩定服務時改用雲端主機（方式 A，同一套設定）。

建立專用的 VM（與跑測試的 `agents-linux` 分開，repo 以唯讀掛載）：

```sh
limactl create --name agents-prod --cpus 3 --memory 8 --disk 60 --mount "$PWD" --tty=false template:docker-rootful
limactl start agents-prod
LIMA_VM=agents-prod scripts/gvisor-install.sh
scripts/lima-prod-setup.sh            # 可重複執行；更新程式後再執行一次即可重新編譯與部署
limactl autostart enable agents-prod  # Mac 登入時自動啟動 VM
```

`scripts/lima-prod-setup.sh` 依照方式 A 設定：專屬帳號 `agents`、`/var/lib/agents/data`（`0700`）、在 VM 內產生 `AGENTS_MASTER_KEY` / `AGENTS_LINK_SIGNING_KEY`（不會印出）、systemd unit（`agents-egress-firewall`、`agentsd`、`agents-cloudflared`、每日備份 `agents-backup.timer`，保留 14 份於 `/var/backups/agents`）。以下檔案由營運者放入 VM，齊全後腳本才會啟動服務：

| 檔案 | 內容 |
|---|---|
| `/etc/agents/agents.toml` | 平台設定（`data_dir = "/var/lib/agents/data"`、`[sandbox] runtime = "runsc"`、正式 `public_url`） |
| `/etc/agents/agents.env` | 由腳本建立；另外加入 `DISCORD_CLIENT_SECRET` |
| `/etc/agents/aws-credentials` | 專用 IAM user 的金鑰（`0600`，擁有者 `agents`），只給呼叫模型所需的權限（見下方） |
| `/etc/agents/cloudflared.token` | 正式環境 tunnel 的 token（不要與開發環境共用 tunnel：同一個 tunnel 接兩個 connector 時流量會被分流） |

Bedrock 的 IAM 權限依端點而定：透過 Bedrock mantle 端點呼叫的帳號需要 `bedrock-mantle:CreateInference`（錯誤訊息會寫出被拒絕的 action 與 resource，以它為準）：

```json
{
  "Version": "2012-10-17",
  "Statement": [
    {
      "Effect": "Allow",
      "Action": "bedrock-mantle:CreateInference",
      "Resource": "arn:aws:bedrock-mantle:us-east-1:<帳號ID>:project/default"
    }
  ]
}
```

注意：

- Mac 必須設為不睡眠；VM 內的資料只存在這台 Mac 上，請另外把 `/var/backups/agents` 複製到別處，並備份 `AGENTS_MASTER_KEY`。
- Lima 的網路會把 `host.lima.internal`（`192.168.5.2`）轉到 Mac 本機的 port，必須套用對外連線防火牆（腳本已啟用）；平台啟動時的探測也會檢查。
- 不要在這台 VM 跑測試：測試會建立與移除 container、網路與防火牆規則。

## HTTPS reverse proxy

`[server].listen`（預設 `127.0.0.1:8080`）提供 web console（`/console`）與 Google OAuth、Picker 頁面，請放在 TLS reverse proxy 後面，並把 `public_url` 設為對外網址。Agent 的 sandbox container 不需要連到平台；若 Agent 開了 `network = "egress"`，請避免把這個 listener 綁在所有介面而讓 container 經 bridge gateway 連到它（見 [sandbox.md](sandbox.md)）。

開發時可用 tunnel 取得臨時的公開網址，見 [dev-tunnel.md](dev-tunnel.md)。

Caddy（自動取得憑證）：

```
agents.example.com {
    reverse_proxy 127.0.0.1:8080
}
```

nginx：

```nginx
server {
    listen 443 ssl;
    server_name agents.example.com;
    ssl_certificate     /etc/letsencrypt/live/agents.example.com/fullchain.pem;
    ssl_certificate_key /etc/letsencrypt/live/agents.example.com/privkey.pem;

    location / {
        proxy_pass http://127.0.0.1:8080;
        proxy_set_header Host $host;
        proxy_set_header X-Forwarded-Proto $scheme;
    }
}
```

console 需要 HTTPS，因此一定要設定 reverse proxy（或開發時的 tunnel）。

## 檔案權限

```sh
sudo install -d -m 0700 -o agents -g agents /srv/agents
```

container 以平台本身的 uid:gid 執行（平台以 root 執行時改用非 root 的 `1000:1000` 並 `chown` 工作目錄），租戶目錄與工作目錄都是 `0700`，啟動時會把舊版留下的 `0777` / `0755` 目錄收斂為 `0700`；`data_dir` 也應為 `0700`（見 [sandbox.md](sandbox.md)）。Agent 的工作目錄在 `<data_dir>/tenants/<tenant_id>/agents/<agent_key>/workspace`，刪除 Agent 或 workspace 時一併刪除。

## 升級

- **平台**：切換到 VPS 之後，用 `scripts/deploy-prod.sh` 部署 main 上的 commit（見下方「VPS：`scripts/deploy-prod.sh`」與「正式環境：VPS」）。切換之前 prod 仍在 Lima VM，用 `scripts/prod-deploy.sh`（見下方「Lima prod（切換前）：`scripts/prod-deploy.sh`」）。資料庫 migration 在啟動時自動執行。
- **tool image**：VPS 上 `images/tools` 有變動時，`deploy-prod.sh` 會在主機重建並重新標上 `agents-tools:dev`；Lima prod 則建置新 tag 的 image。只改 `[runtime_image].image` 時修改 `agents.toml` 後重新啟動 `agentsd`。
- **平台模型**：修改 `[model_provider] model` / `effort` 與 `[model_provider.price]` 並重新啟動；沒有自己 Key 的 workspace 下次執行即改用新模型。

### VPS：`scripts/deploy-prod.sh`

標準流程：

```sh
git fetch origin && git log origin/main -1 --format=%H           # 確認要部署的 main SHA
gh workflow run release.yml --ref main -f sha=<40 碼 SHA>
gh run list --workflow release.yml --limit 3                     # 等 workflow 成功
scripts/deploy-prod.sh --status                                  # 記下目前的 SHA（回滾用）
scripts/deploy-prod.sh --stage-only <sha>                        # 選用：先放好並預檢，不影響服務
scripts/deploy-prod.sh <sha>                                     # 等 worker 閒置後切換
scripts/deploy-prod.sh --status                                  # 確認新 SHA 與服務狀態
```

失敗與回滾：

- 預檢、sha256 驗證或下載失敗時，腳本在停止服務前就中止，舊版持續運行。
- worker 在 `--max-wait` 內一直沒閒置：結束碼 3，什麼都沒改，稍後再執行。
- 切換後健康檢查失敗時自動回滾 binary 與 DB（`pre-deploy-<sha>.db`），以結束碼 1 結束。
- 事後發現問題：`scripts/deploy-prod.sh --rollback` 切回前一版。migration 已套用時會拒絕，確認接受遺失部署後的寫入才加 `--restore-db`。
- 保留策略：主機保留最近 5 個 release（加前一版）與 5 份 pre-deploy 備份，其餘自動清理。`--status` 列出可回滾的版本。
- 緊急修補不能被新的 advisory 擋住時，修改 `deny.toml` 的 `ignore`（附理由）後再觸發 release workflow。

### Lima prod（切換前）：`scripts/prod-deploy.sh`

切換到 VPS 之後不再使用，隨 Lima prod 一起退役（prod-to-vps D8）。

在 Mac 上執行，透過 `limactl shell agents-prod` 操作 VM（`LIMACTL`、`VM` 環境變數可覆寫，預設為 `~/.local/lima/bin/limactl` 與 `agents-prod`）：

```sh
scripts/prod-deploy.sh <main-sha> [--with-ingress] [--stage-only] [--max-wait <分鐘>]
scripts/prod-deploy.sh --help
```

流程：

1. `git fetch origin`，確認 `<main-sha>` 在 `origin/main` 上，否則拒絕（exit 2），prod 不變。
2. 以 `git archive` 匯出到 `<repo>/target/deploy-src-<sha>/`（已存在且 `DEPLOY_SHA` 相符就沿用）。VM 內執行的是匯出 tree 裡的同一支 script。
3. **stage**：在 VM 內執行 `cargo deny check advisories sources bans licenses`，再以 `CARGO_TARGET_DIR=~/target-prod-main` 執行 `cargo build --release --locked -p agentsd`，安裝成 `/usr/local/bin/agentsd.next` 與 `agentsd.next.sha`。`agentsd.next.sha` 已是同一個 SHA 時跳過稽核與建置。稽核或建置失敗時中止（exit 6），不安裝任何東西。
4. **等 worker 閒置**：每 5 秒查一次 DB，直到沒有 `runs.result = 'running'`、也沒有 `inbound_events.state = 'claimed'`。開始時間早於「現在減去 `[limits] run_timeout_secs`（預設 600）再減 60 秒」的 `running` 紀錄視為崩潰殘留，略過並在輸出註明。超過 `--max-wait`（預設 15 分鐘，`0` 只檢查一次）就中止（exit 3）：不替換、不重啟，`agentsd.next` 留著，下次執行直接進入等待與切換。
5. **swap**：備份後替換並 `systemctl restart agentsd`，最多等 60 秒，確認服務為 active 且重啟後的 journal 出現「agentsd is running」這行 log。
6. **回滾**：檢查失敗時自動停止 agentsd，**同時**還原 binary、`agentsd.sha` 與 DB（刪除 `-wal`、`-shm`），重新啟動舊版並以 exit 4 結束（輸出 `ROLLED_BACK`）。舊版也起不來時 exit 7，需要立即人工處理。
7. **`--with-ingress`**：agentsd 檢查通過後才 `systemctl restart agents-ingress`，確認 journal 出現 `ingress is running`；重啟前若有 `shared bot connected`，重啟後也必須再出現。ingress 失敗時 exit 5，**不回滾 worker**（systemd 會自動重啟 ingress）。
8. 最後印出部署的 SHA、binary 的 sha256、備份位置、回滾指令，以及 `/var/backups/agents/pre-deploy-*.db` 的數量與總大小（清理由營運者決定）。

選項：

| 選項 | 說明 |
|---|---|
| `--stage-only` | 只稽核、建置並放好 `agentsd.next`，不重啟任何服務。 |
| `--with-ingress` | worker 成功後也重啟 `agents-ingress`。 |
| `--max-wait <分鐘>` | 等待 worker 閒置的上限，預設 15。 |

何時需要 `--with-ingress`（與上方「哪些變更需要重啟 ingress」相同）：`channel-discord` 的 ingress、`bot.rs`、supervisor；`channel-line` 的 webhook；ingress 使用的 store schema；`[ingress]`、`[line]`、`[shared_bot]` 設定；`/etc/agents/agents.env` 中 ingress 使用的祕密。其他變更只重啟 worker，部署期間 Discord／LINE 接收不中斷（ingress 重啟的空窗會遺失 Discord 訊息，所以只在需要時加）。

建議做法：先以 `--stage-only` 建置（耗時的部分，不影響服務），確認成功後再以同一個 SHA 執行正式部署，第二次不會重新建置。

```sh
scripts/prod-deploy.sh <main-sha> --stage-only
scripts/prod-deploy.sh <main-sha>                  # 或加 --with-ingress
```

Exit code：`0` 成功（或 `--stage-only` 已 stage）、`1` 未預期錯誤、`2` 參數錯誤或不在 `origin/main`、`3` 等待閒置逾時（prod 不變）、`4` 新版啟動失敗已回滾、`5` ingress 重啟失敗（worker 保留新版）、`6` 稽核或建置失敗（prod 不變）、`7` 回滾後舊版也未啟動。

備份命名（以 SHA 命名，`<舊 sha>` 取自部署前的 `agentsd.sha`）：

- DB：`/var/backups/agents/pre-deploy-<新 sha>.db`（以 `agents` 使用者執行 `sqlite3 .backup`）
- binary：`/usr/local/bin/agentsd.prev-<舊 sha>` 與 `agentsd.prev-<舊 sha>.sha`

手動回滾（script 結束時會印出帶實際 SHA 的版本；在 `limactl shell agents-prod` 內執行）：

```sh
sudo systemctl stop agentsd
sudo cp -p /usr/local/bin/agentsd.prev-<舊 sha> /usr/local/bin/agentsd
sudo cp -p /usr/local/bin/agentsd.prev-<舊 sha>.sha /usr/local/bin/agentsd.sha
# 還原 DB 會失去部署後的寫入；新版跑過 migration 時才需要
sudo -u agents rm -f /var/lib/agents/data/agents.db-wal /var/lib/agents/data/agents.db-shm
sudo -u agents cp /var/backups/agents/pre-deploy-<新 sha>.db /var/lib/agents/data/agents.db
sudo systemctl start agentsd
```

script 的測試：`bash scripts/tests/prod-deploy.test.sh`（以 stub 模擬 systemd、journal、limactl 與 cargo，不會連到 VM）。

### 供應鏈稽核（cargo-deny）

`scripts/security-audit.sh` 以 `deny.toml` 的政策執行 `cargo deny check advisories sources bans licenses`（RustSec advisory、yanked crate、只允許 crates.io、授權）。release workflow 在建置前執行它，失敗即不產生 artifact。本機可自行執行：

```sh
cargo install cargo-deny --locked
scripts/security-audit.sh
```

無法立即升級的 advisory，可在 `deny.toml` 的 `ignore` 加上理由後放行。

### 升級到 security-hardening（歷史紀錄，Lima 時代）

此版新增 rate limit、安全紀錄（migration 0013 只新增資料表）、HSTS 等 header 與 systemd sandboxing。

1. 部署前：在 prod `/etc/agents/agents.toml` 的 `[server]` 加入 `client_ip_header = "CF-Connecting-IP"`（cloudflared 後面必須設定，否則所有 client 共用一個 rate limit bucket）；在 VM 安裝 `cargo-deny`（見上）。
2. 備份：把目前的 binary 複製為 `agentsd.prev-security-hardening`（`sudo cp /usr/local/bin/agentsd /usr/local/bin/agentsd.prev-security-hardening`），資料庫用 `sqlite3 /var/lib/agents/data/agents.db ".backup '/var/backups/agents/pre-security-hardening.db'"`；舊的 `agentsd.service` 也另存一份。
3. 執行 `scripts/lima-prod-setup.sh`：先跑 security-audit，再建置、套用新的 systemd unit 並重啟。
4. 驗證：
   - `curl -I https://<public_url>/` 的回應有 `Strict-Transport-Security`
   - 連續請求登入端點會觸發 `429`
   - console 登入後，owner 看得到安全紀錄頁，且有剛才的登入事件
   - `agentsd --config /etc/agents/agents.toml admin security-events --since 1h` 看得到真實 client IP（不是 `127.0.0.1`）
   - Discord 一般對話與排程正常，`journalctl -u agentsd` 沒有 `Operation not permitted`
   - `systemd-analyze security agentsd` 分數在預期範圍
5. 回滾：還原 `agentsd.prev-security-hardening` 與舊的 unit 檔，`sudo systemctl daemon-reload && sudo systemctl restart agentsd`。新增的資料表留著不影響舊版；必要時以 `pre-security-hardening.db` 還原資料庫。

### 從單一租戶版本升級（資料不相容）

多租戶版本的資料庫 schema 與舊版不相容：**啟動時 migration `0003_multi_tenancy.sql` 會刪除舊的資料表**，舊的 channel 綁定、對話歷史、排程、Drive 授權與用量紀錄都會被清除，無法還原（舊版 Agent 的工作目錄 `<data_dir>/agents/<id>/workspace` 不會被刪除，但新版不再使用，確認後可手動移除）。升級步驟：

1. 停止舊版，備份 `data_dir`（只有回滾時需要；新 schema 無法向下相容，回滾時要換回舊 binary 並還原備份）。
2. 修改 `agents.toml`：刪除 `[[agent]]` 與 `[discord]` 區塊（保留它們會讓平台拒絕啟動，錯誤訊息會指出區塊名稱），加入 `[console]`，視需要加入 `[tenants]`（見 [configuration.md](configuration.md)）。
3. 環境變數：移除 `DISCORD_BOT_TOKEN`，加入 `DISCORD_CLIENT_SECRET`；在 Developer Portal 加入 redirect `<public_url>/console/auth/callback`。
4. 啟動新版本（migration 自動執行）。
5. 執行 `agentsd invite create`，用邀請碼在 console 建立 workspace，重新登記 bot（可以沿用舊的 bot，在 console 貼上它的 token）、允許 server、建立 Agent，並在 Discord 重新 `/agent bind`。

## 備份

正式環境的自動備份、R2 異地備份與還原演練見「正式環境：VPS」的第 6 節。以下是需要備份的內容：

- `data_dir`（資料庫與所有租戶的 Agent 工作目錄）
- `AGENTS_MASTER_KEY`（遺失後已加密的 bot token 與 Drive 憑證無法解密）
- `/etc/agents/agents.env` 中的 `LINE_CHANNEL_SECRET`、`LINE_CHANNEL_ACCESS_TOKEN`（備份到 Bitwarden；遺失時可在 LINE Developers Console 重新核發）
- 對話歷史與模型用量在 `data_dir` 的資料庫中，已包含在上一項
- `data_dir/runs/`（每次執行的追蹤檔）不需要備份，也不要複製到外部：其中含工具參數片段，屬敏感資料，且平台會在 `[trace] retention_days`（預設 90 天）後自動刪除；執行紀錄與用量在資料庫中

## 部署驗證清單（task 12.2）

主機與部署（每次部署後）：

- [ ] `scripts/deploy-prod.sh --status` 顯示預期的 SHA，`agentsd` 與 `agents-cloudflared` 都是 active，保留的 release 含前一版
- [ ] `https://<public_url>/console/login` 回 200（`deploy-prod.sh` 的健康檢查已含，可再手動確認：`curl -sI https://<public_url>/console/login`）
- [ ] `ssh prod.example.com sudo journalctl -u agentsd -n 50` 啟動日誌沒有 WARNING（container 引擎與 tool image 都可用，`[console]` 已設定），有 `egress probe passed`，沒有 `internet access for agents is DISABLED`
- [ ] `ssh prod.example.com sudo /usr/local/lib/agents/egress-firewall.sh --check` 成功
- [ ] `ssh prod.example.com sudo systemctl list-timers 'agents-backup*'` 顯示兩個 timer；R2 的 `db/` 出現新的 `.db.gz.age`

初次上線與設定（新環境或設定異動時）：

- [ ] tool image 建置成功，`docker run --rm <image> id` 顯示 uid 1000（image 預設使用者；平台執行時改用平台的 uid），`command -v claude codex` 找不到
- [ ] 模型 provider 憑證已設定，`agentsd preflight` 的 `model credentials` 為 ok；console 的模型設定顯示平台指定的模型與 effort
- [ ] `https://<public_url>/console` 可以用 Discord 登入；以 `agentsd invite create` 的邀請碼建立 workspace
- [ ] 在 console 登記 bot 後狀態變成 Connected，Discord 對話可用，`agentsd usage --tenant <id> --from <今天> --to <今天>` 看得到該 Agent 的用量
- [ ] `agentsd tenant suspend <id>` 後 bot 在數秒內下線，`agentsd tenant resume <id>` 後重新上線
- [ ] （使用 Drive）`public_url` 可從外部以 HTTPS 開啟，在 console「Google 服務」分頁連接 Google Drive 的流程成功
- [ ] （使用 GitHub）`agentsd preflight` 的 `github connector` 為 ok，在 console「GitHub」分頁連接的流程成功（完整清單見 [github-app-setup.md](github-app-setup.md)）
- [ ] `[server] client_ip_header` 已設定（cloudflared 後面為 `CF-Connecting-IP`），啟動日誌沒有 client IP header 的 warning
- [ ] `systemd-analyze security agentsd` 分數 OK，沒有 `EPERM`
- [ ] 最近一次還原演練成功（見「備份與從 R2 還原演練」）
- [ ] `sudo systemctl stop agentsd` 後 `docker ps -a --filter label=agents-hosting.managed` 沒有殘留（`docker compose down` 適用於方式 B）
