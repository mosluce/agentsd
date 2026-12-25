# Agent 執行環境（sandbox）

Agent 執行時，模型由**平台進程**呼叫（agent tool loop，見 [agent-loop.md](agent-loop.md)）；container 只用來執行模型要求的 sandbox 工具（`bash`、檔案檢視／編輯）。本文件說明這個 tool sandbox 的架構（預設以 gVisor 執行）、隔離範圍、權限模型、container label 與清理、`runsc` 與 `runc` 的差異、效能量測、資源上限與測試方式。

> 升級備註：舊版為每個 Agent 建立過 named volume `agents-<id>-home`（CLI 登入資料）。平台已不再建立或管理這些 volume，確認不需要後可手動移除：`docker volume ls -q --filter name=-home` 找出後以 `docker volume rm` 刪除。

## 架構：gVisor（runsc）

平台透過 Docker API 建立 container，並以 `[sandbox] runtime` 指定 container runtime（見 [configuration.md](configuration.md)）：

- `runsc`（預設）：[gVisor](https://gvisor.dev/)。生產環境必須使用，安裝見 [deployment.md](deployment.md) 的「安裝 gVisor」。
- `runc`：Docker 的一般 runtime，只用於無法安裝 gVisor 的開發機（macOS / OrbStack），啟動時記錄 WARN。

`agentsd` 啟動時確認 Docker 有註冊所設定的 runtime；沒有註冊 `runsc` 時拒絕啟動，**不會**自動退回 `runc`。

### gVisor 的組成

一般 container（`runc`）與主機共用 kernel：container 內的程式直接對主機 kernel 發出系統呼叫，kernel 漏洞就是逃逸路徑。gVisor 在中間放一個以 Go 寫的使用者空間 kernel：

| 元件 | 作用 |
|---|---|
| sentry | 實作 Linux 系統呼叫、記憶體管理、程序、檔案系統與 `/proc` 的使用者空間 kernel。程式的系統呼叫由 sentry 處理，只有 sentry 自己需要的少量系統呼叫會到主機 kernel（並受 seccomp 限制） |
| platform：`systrap` | 攔截程式系統呼叫的機制，預設值（本專案不更改）。程式在受限的主機程序中執行，系統呼叫經 seccomp 與 signal 轉交 sentry；不需要 KVM，在虛擬機器內也能執行 |
| gofer 與 `directfs` | 對 bind mount 的檔案存取。預設的 `directfs` 讓 sentry 直接以已開啟的目錄 fd 操作主機檔案，gofer 只負責建立；檔案存取因此多一層 sentry，見下方效能量測 |
| netstack | gVisor 自己的使用者空間網路堆疊（`--network=sandbox`）。container 流量由 netstack 處理，而不是主機 kernel 的網路堆疊 |
| rootfs overlay | 預設 `overlay2 root:self`：寫入 rootfs 的內容留在 sandbox 的記憶體／自己的檔案，不修改 image |

驗證：在 gVisor container 內 `dmesg` 會輸出 `Starting gVisor...`，`/proc/version` 是 gVisor 的 kernel 字串（`Linux version 4.19.0-gvisor`），而 `runc` container 看到的是主機 kernel。

### 增加的隔離與沒有增加的隔離

增加的：

- Agent 執行的程式碼（模型要求的 `bash`、python、git 等）不直接接觸主機 kernel 的系統呼叫介面；攻擊面是 sentry 的實作與它對主機的少量系統呼叫，而非整個 Linux kernel。
- 網路由 netstack 處理，不經過主機 kernel 的 container 網路堆疊。
- 記憶體上限套用在整個 sandbox（見下方「OOM」）。

沒有增加的（仍需其他設定負責）：

- **Docker socket 的風險不變**：平台需要存取 Docker API，等同主機 root（見下方「Docker socket 的風險」）。
- **主機的網路暴露不變**：gVisor 的 netstack 不過濾目的地，`network = "egress"` 的 container 若沒有主機防火牆，仍可經由 bridge 連到主機本身、雲端 metadata 與主機所在的私有網段。這由 `scripts/egress-firewall.sh` 與啟動時的 egress 探測負責（見「網路」）。
- 並不是安全邊界的保證：gVisor 本身也可能有漏洞；它是縱深防禦的一層，與 `cap-drop ALL`、`no-new-privileges`、唯讀 rootfs、非 root uid、`0700` 工作目錄一起使用。
- 效能：檔案系統密集的作業會變慢（見「效能量測」）。

## Tool sandbox

實作為 `agents_sandbox::DockerToolSandbox`（`agents_core::sandbox::ToolSandbox`），使用 tool image（見 [`images/tools/README.md`](../images/tools/README.md)，本機 tag `agents-tools:dev`）。

### 生命週期：一次執行一個 container

- 執行中第一次需要 sandbox 工具時 `start`：以 tool image 建立並啟動一個長存 container，主程序是 init 底下的 `sleep infinity`。
- 每個工具呼叫是一次 `docker exec`（`SandboxSession::exec`）：同一次執行的多個工具呼叫共用同一個 container，`/workspace` 與 `/tmp` 的變更在工具呼叫之間保留；環境變數與 `cd` 不保留（每次 exec 獨立，工作目錄預設 `/workspace`）。
- 執行結束（含逾時、取消）時 `stop` 移除 container。`start` 在獨立的 task 中執行（`LazySandbox`），所以逾時或取消發生在 container 建立／啟動途中時，`start` 不會被中途丟棄：`LazySandbox::stop` 會等它完成（最多 `START_SETTLE_TIMEOUT` 30 秒）再停止其 session；未交出 session 的 start（失敗、panic 或等待逾時後被 abort）則以 `ToolSandbox::remove_run` 依 container 名稱移除。因此 `AgentLoop::run` 回傳時，該次執行的 container 已不存在（唯一例外：等待逾時後 engine 仍在處理的建立請求，由「清理」一節的 orphan sweep 補救）。若 session 未經 `stop` 就被丟棄，平台會在背景移除該 container。

### 掛載與安全設定

| container 內路徑 | 來源 |
|---|---|
| `/workspace` | 主機的 Agent 工作目錄（bind mount，可寫），跨執行保留 |
| `/tmp` | tmpfs，每次執行獨立；`HOME=/tmp`。`runc` 下大小上限為記憶體上限的一半（見「單次 exec 的回報」），`runsc` 下不另設上限 |

- **不**掛 home volume、**不**掛任何平台檔案（沒有任何平台設定檔或 token），container 內沒有任何憑證：模型憑證（API key、AWS 憑證）只存在平台進程，不會出現在 container 的環境變數或檔案中。
- 強化設定：以平台本身的 uid:gid 執行（平台以 root 執行時改用設定的非 root uid，預設 `1000:1000`）、`cap-drop ALL`、`no-new-privileges`、root filesystem 唯讀、init、Agent 的 `cpus` / `memory_mb` / `pids` 上限。

### 網路

- **預設沒有網路**（`network_mode none`）：container 只有 loopback，無法解析或連線到外部。模型呼叫不在 container 內進行，container 不需要網路。
- Agent 設定 `network = "egress"` 時，container 接到 `agents-net`（`enable_icc=false`，bridge 介面固定命名為 `agents-net`），可以連外，但不同 Agent 的 container 彼此連不到。平台沒有提供給 container 連線的內部服務。
- **egress 只能連公開網際網路**（gvisor-sandbox D7）：Docker bridge 預設允許 container 連到主機本身、雲端 metadata（`169.254.169.254`）與主機所在的私有網段，runc 與 gVisor 都一樣。主機必須安裝 `scripts/egress-firewall.sh` 的規則（步驟見 [deployment.md](deployment.md) 的「對外連線防火牆」）：
  - `DOCKER-USER` 中只作用於 `agents-net` 介面的 chain 拒絕 `0.0.0.0/8`、`10.0.0.0/8`、`100.64.0.0/10`、`127.0.0.0/8`、`169.254.0.0/16`、`172.16.0.0/12`、`192.0.0.0/24`、`192.168.0.0/16`、`198.18.0.0/15`、multicast 與保留網段，以及經 Docker port mapping 轉址（DNAT）的連線；`INPUT` 中的 chain 拒絕從該介面到主機本身（所有位址）的新連線；有 `ip6tables` 時 IPv6 同樣處理（`fc00::/7`、`fe80::/10`、`::1`、multicast）。
  - 放行：已建立連線的回應，以及到允許的 DNS 伺服器的 port 53（主機的 resolver 與 `--dns` 指定的伺服器，即 `[sandbox] dns`）。
  - 拒絕方式是 ICMP「administratively prohibited」，連線立即以 `EHOSTUNREACH` 失敗（runc 與 runsc 都已在 Lima 驗證）。
- **啟動時的 egress 探測**：平台以非 root 執行、無法讀 iptables，因此改驗證效果。啟動時（以及每次建立 egress network 後）平台在 `agents-net` 上以與 tool sandbox 相同的 image、runtime、uid 與硬化設定啟動一個短命的探測 container（label `agents-hosting.purpose=egress-probe`），對以下位址各嘗試一次 TCP 連線（逾時 3 秒，並行）：`169.254.169.254:80`、bridge gateway 的平台 web port（`[server] listen` 的 port）、主機自身對外位址的同一 port、一個主機會轉送出去的 RFC 1918 私有位址的 port 80（主機 default route 的 gateway 為私有位址時用它，例如 VPC 或 LAN 的 router；否則用 `10.0.0.1`，若與 egress network 同一 /16 則改用 `192.168.0.1` 或 `172.16.0.1`；`egress_probe_targets` 已有私有位址時不另加），以及 `[sandbox] egress_probe_targets`。連線成功**或被對方拒絕（TCP reset，表示封包到得了）**都算「可連到」。
  - 任一可連到、探測無法執行或結果不完整時，**對外連線停用（fail closed）**：所有開網路的 Agent 以無網路（`network_mode none`）執行，平台記錄一筆 ERROR（列出可連到的位址），console 的總覽頁（workspace 有開網路的 Agent 時）與 Agent 編輯頁顯示提示。Agent 仍會回覆，只有需要網路的指令會失敗。補上規則後重新啟動 `agentsd` 才會重新探測。無法建立 egress network（例如同名 network 設定不符且仍有 container 連著）時同樣停用，ERROR 每次啟動只記一筆，之後每個開網路的 run 都會重試建立。探測結果只適用於被探測的那個 network（以 Docker 的 network ID 判斷）：每次開網路的 run 啟動前平台會確認 `agents-net` 仍是同一個 network，被移除或被別人以同名重建（例如 `docker network create agents-net`，預設允許 container 互連、介面為 `br-<id>`）時，平台先依自己的設定重建（沒有 container 連著時）並重新探測，才讓 sandbox 加入；container 啟動後也會確認它連上的正是被探測的 network，否則移除該 container、該次啟動失敗，下一次重新探測。探測輸出中每個位址的結果只接受 `open`、`refused`、`timeout` 與 `error:<errno>`，其他字（例如探測程式回報的 `missing`）都視為沒有結果（fail closed）。
  - 全部擋住時對外連線照常運作，記錄一筆 INFO。
  - macOS / OrbStack 無法安裝這些規則（gateway 會回 reset），所以開發時探測一定失敗：開網路的 Agent 以無網路執行並有一筆 ERROR，這是預期行為。
- egress sandbox 的 DNS：見下方「`runsc` 與 `runc` 的差異」。
- ⚠️ **OrbStack 不執行 Docker 的網路隔離**：`enable_icc=false` 在 OrbStack 上無效，不同 Agent 的 container 可以互相連線，OrbStack 只適合開發；正式部署請使用原生 Linux Docker，Agent 之間的隔離請在原生 Linux Docker 上驗證（`scripts/test-linux.sh`）。

## 權限模型

主機上的租戶資料只有平台使用者可存取（gvisor-sandbox D3）：

- `<data_dir>/tenants`、`tenants/<tenant_id>`、`agents`、`agents/<agent_key>` 與 `workspace` 建立時都是 `0700`，不再使用 `0777`。
- container 以**平台本身的 uid:gid**（daemon uid）執行（第一次需要時在 `data_dir` 建立暫存檔、讀取其擁有者後刪除，不需 unsafe）。工作目錄屬於平台使用者，因此 container 可讀寫 `/workspace`，container 建立的檔案也屬於平台使用者；主機上其他使用者無法列出、讀取或寫入（`scripts/check-other-user.sh` 驗證）。
- 平台以 root 執行時（root mode），container 不會以 uid 0 執行：改用設定的 `[sandbox] container_user`（`SandboxConfig.user`，預設 `1000:1000`，必須是數字 `uid:gid`，uid 與 gid 都不能是 0），並在每次執行前把**工作目錄本身** `chown` 給該 uid（不遞迴）。`container_user` 必須是**專屬的 uid，主機上沒有任何帳號使用它**：Agent 的程序與工作目錄中的檔案在主機上就是這個 uid，若它屬於既有帳號（例如許多 Linux 主機上第一個使用者就是 `1000`），該帳號可以存取 Agent 的檔案、對 `runc` 下 Agent 的程序送訊號，反之亦然。平台以 root 啟動時讀取 `/etc/passwd`，若 `container_user` 的 uid 是其中某個帳號的 uid，記錄一筆 WARN（只寫出 uid，不寫出帳號的其他資料）；LDAP 等其他來源的帳號不檢查。平台在把訊息附件存入工作目錄（`inbox/<message_id>/`）之前，先以同樣方式準備並 `chown` 工作目錄（`ToolSandbox::prepare_workspace`），附件的目錄與檔案因此也屬於該 uid，Agent 可以修改、刪除。仍建議以專屬的非 root 帳號執行平台（見 [deployment.md](deployment.md)）。
- 每次執行前準備工作目錄時（`prepare_workspace`），若 Agent 在 sandbox 內把 `/workspace` 改成 `0777` 之類的權限，會再收斂回 `0700`（同樣不跟隨 symlink、以 `fchmod` 處理）。
- 平台寫入附件時，同一個 Agent 的其他 sandbox 可能正在執行，可以隨時把 `inbox/<message_id>` 換成指向 host 路徑的 symlink。因此平台對工作目錄、`inbox`、`inbox/<message_id>` 各只開啟一次（`lstat` 後 `open`，並比對 inode，確認不是 symlink），之後的檔案以該目錄 handle 為基準建立：Linux 上經由 `/proc/self/fd/<fd>/<name>`（等同 `openat`，不需 `unsafe` 或額外 crate），目錄被刪除或替換時建立會失敗、不會跟隨 symlink；root mode 的 `chown` 也改對已開啟的 handle 做 `fchown`。macOS（僅開發用）沒有 `/proc`，改為建立前後重新檢查整條目錄鏈的 inode，仍有極短的 check-then-open 時間窗，可能在別處留下空檔案（不會寫入內容）。
- 啟動時把 `data_dir/tenants` 之下既有的目錄（上列五層，不進入工作目錄內容）收斂為 `0700`：只處理平台使用者擁有的目錄，不跟隨 symlink（以 `lstat` 判斷，並對開啟的目錄 `fchmod`）。
- 工具映像不依賴 `/etc/passwd` 中有對應的使用者：`HOME=/tmp`、`USER` / `LOGNAME` 由平台設為 `agent`、git 身分用 `git config` 設定、`pip install --user` 安裝到 `$HOME`（見 [`images/tools/README.md`](../images/tools/README.md)）。

`data_dir` 本身仍建議為 `0700`：

```sh
chmod 700 <data_dir>
```

（bind mount 由 Docker daemon 掛載，不受上層目錄權限影響。）Docker Desktop / OrbStack 會自行對應 bind mount 的檔案擁有者，主機上看到的擁有者可能與原生 Linux 不同。

## Container label 與清理

### Label

平台建立的每個 container 帶有以下 label（`crates/sandbox/src/spec.rs`）：

| label | 內容 | 用途 |
|---|---|---|
| `agents-hosting.managed` | `true` | 所有平台資源 |
| `agents-hosting.instance` | 平台實例名稱 | 同一個 Docker 引擎上區分平台實例；清理只處理自己的實例 |
| `agents-hosting.tenant-id` | 租戶 id | 依租戶選取 container（例如刪除 workspace 時） |
| `agents-hosting.agent-key` | Agent 的內部 key | 依 Agent 選取 container（Agent 刪除時）；key 全域唯一、不會因改名而變 |
| `agents-hosting.run-id` | 執行 id | 依執行選取 container（執行結束、orphan sweep） |
| `agents-hosting.agent-id` | Agent 在租戶內的 slug | **只供人閱讀 `docker ps`**：slug 在不同租戶間不唯一、可改名，任何篩選與清理都不使用它 |

查看（以 Lima 為例）：

```sh
docker ps -a --filter label=agents-hosting.managed --format '{{.Names}} {{.Label "agents-hosting.tenant-id"}} {{.Label "agents-hosting.agent-key"}}'
```

### 清理時機

1. **執行結束**：`stop` 移除該次執行的 container（含逾時、取消）；`start` 被放棄時以 `remove_run` 依名稱移除。
2. **刪除 Agent / workspace**：依 `agent-key` / `tenant-id` label 移除相關 container，之後才刪除主機上的工作目錄。
3. **定期 orphan sweep**（design D5）：平台運行期間每 `[sandbox] orphan_sweep_secs`（預設 300 秒，允許 `60`–`600`）掃描一次，移除**本實例**中不屬於任何進行中執行、且建立已超過 120 秒（`ORPHAN_MIN_AGE`，避免誤刪正在建立的）的 container。用來補救「執行已放棄、但引擎之後才完成建立請求」的 container，不必等到下次重啟。第一次掃描在啟動後一個間隔才進行；其他實例的 container 一律不處理。
4. **啟動時清理**：`agentsd run` 啟動時依 `managed` + `instance` label 移除本實例所有遺留 container（平台當機等情況）。
5. **關閉時**：收到 SIGINT / SIGTERM 後等待執行中的 run，再移除所有帶平台 label 的 container。

## `runsc` 與 `runc` 的差異

同一份程式在兩個 runtime 下行為大致相同，以下是已知差異（測試以 `agents_sandbox::test_runtime()` 選 runtime，兩者都必須通過）：

| 項目 | `runc` | `runsc`（gVisor） |
|---|---|---|
| OOM 偵測 | 該次 exec 內的程序被 OOM 終止，結束碼 137，container cgroup 的 `oom_kill` 計數增加 | 記憶體上限套用在**整個 sandbox**，超過時整個 sandbox 被終止，exec 看到結束碼 `128` 與 `containerManager.WaitPID` 的 EOF 錯誤；平台改檢查 container 狀態（見下方「單次 exec 的回報」），下一次 exec 重新啟動 container |
| DNS（egress） | Docker 內建 resolver `127.0.0.11` | netstack 看不到 Docker 內建 resolver 需要的 NAT，名稱解析會失敗；平台寫 `<data_dir>/sandbox/resolv.conf`（`0644`，不含祕密；全平台共用一個檔案，不是每次執行一份，位於所有租戶目錄之外，只含 `nameserver` 等 resolver 設定）並唯讀掛載到 `/etc/resolv.conf`。伺服器來自 `[sandbox] dns`，未設定時取主機 resolver，最後退回 `8.8.8.8`、`8.8.4.4`（細節見 [configuration.md](configuration.md)）。`runsc --reproduce-nat` 無法解決（已在 Lima 試過） |
| `/sys` | 有 `/sys/class/net` 等主機資訊 | 沒有 `/sys/class/net`；`network = "none"` 的隔離以 `/proc/net/dev` 只有 `lo` 驗證 |
| `/proc/self/mountinfo` | 顯示 bind mount 的主機來源與目的地 | gVisor 自己的檔案系統，`/workspace` 在 mountinfo 的來源顯示為 `/`；要確認 container 只掛自己的工作目錄，改為從 container 內讀寫與檢查可見檔案 |
| kernel | 主機 kernel | `Linux version 4.19.0-gvisor` |
| pids 上限 | container 的 pids cgroup 就是上限 | 以 sandbox 內的 `RLIMIT_NPROC` 執行，主機 pids cgroup 設為 `3 × pids + 64`（見「資源上限與逾時」） |
| `whoami` / `id -un` | 需要 `/etc/passwd` 有該 uid | 相同（與 runtime 無關，見「已知限制」） |

## 單次 exec 的回報

| 情況 | 回報 |
|---|---|
| 指令結束（含非零結束碼） | `Termination::Exited`，附結束碼、stdout、stderr |
| 超過該次 exec 的逾時 | 平台在 container 內凍結並終止該 exec 的整個程序樹，回報 `TimedOut`；若無法終止，仍回報 `TimedOut`（結束碼為空）。session 仍可繼續使用 |
| 被 OOM 終止（`runc`） | 結束碼 137，且 container cgroup 的 `oom_kill` 計數（cgroup v2 `memory.events`，v1 `memory.oom_control`）比該次 exec 開始時增加，才回報 `ResourceLimit`；指令自行 `kill -9`、或前一次 exec 的子程序曾被 OOM 終止，都不算。讀不到計數時退回引擎的 `OOMKilled`：它在 container 存活期間不會重設，因此只有第一次 137 會判定為資源上限；以計數判定過的 OOM 也算「已回報」。此後（同一次 container 存活期間）`OOMKilled` 不再代表新的記憶體上限：Agent 以 `kill -9 -1` 結束 container 時，該次 exec 與重新啟動後的下一次 exec 都不會被說成記憶體上限（下一次 exec 附上一般的重新啟動說明）。代價：已回報過一次 OOM 後，若之後 OOM killer 剛好選中 keep-alive 程序或 init 而使 container 停止，也只會被說成一般停止。tmpfs `/tmp` 的分頁計入 container 的記憶體 cgroup，卻不屬於任何程序，OOM killer 無法藉由終止程序釋放它們：`/tmp` 一旦寫滿到記憶體上限，之後每個 exec（包括 `rm`）在啟動時就被 OOM 終止，sandbox 卡住直到 container 結束（Lima VM 實測約一半機率）。因此 `runc` 下 `/tmp` 的大小上限是記憶體上限的一半，寫滿時得到 `ENOSPC`（No space left on device），其餘記憶體仍可使用。`runsc` 下寫滿 `/tmp` 會讓整個 sandbox 因記憶體上限結束，下一次 exec 以空的 `/tmp` 重新啟動，不會卡住，且 sentry 本身的記憶體也計入上限，固定比例的 `/tmp` 會讓小的記憶體上限不夠用，所以不另設上限 |
| Agent 自己結束 keep-alive 程序（`runsc`） | Agent 以 `kill -9 -1`（送給同一 uid 的所有程序）或 `kill -9 <pid>` 結束 container 的 keep-alive 程序（init 底下的 `sleep infinity`）時，init 隨之結束，container 的結束碼同樣是 `137`，與 sandbox 被記憶體上限終止無法從結束碼區分；sandbox 內所有程序都以同一個 uid 執行，keep-alive 程序無法免於被 Agent 結束（gVisor 下連 `kill -9 1` 都會結束 init）。平台以兩個證據判斷「不是記憶體上限」：(1) init 結束時 gVisor 會自己終止 container 的所有程序（包括進行中的 exec），之後 sandbox 不再接受新的 exec：該次 exec 以結束碼 `137` 結束、平台緊接著試啟動一個無害的 exec（`echo`）失敗、container 隨後停止，就是 Agent 結束了 init 或 keep-alive 程序；記憶體上限結束整個 sandbox 時，runtime 在 exec 的 stderr 回報 `containerManager.WaitPID` 失敗，引擎回報 `128`。主機負載高時引擎可能在清理已停止的 container 時丟掉 exec 的結束碼（查不到結束碼）：此時 stderr 沒有 runtime 的這行回報，同樣視為 sandbox 自己結束了程序。exec 以 `137` 結束但緊接著的 `echo` 仍能執行時（例如指令自己的 `timeout -s KILL`、`kill -9 $$`），`137` 是指令自己的結果，container 若在一秒內停止，則依 (2) 判斷，沒有 log 行就回報記憶體上限（OOM 事件被漏掉）；(2) `runsc` 的 container 設定 `TINI_VERBOSITY=2`，init（Docker 的 `tini`）在 keep-alive 程序被訊號結束時寫一行 `Main child exited with signal` 到 container log，平台讀取 log 的最後 32 行，只計入 container 這次啟動（`State.StartedAt`）之後的那一行；sandbox 被記憶體上限終止時 init 一起被主機 kernel 終止，不會寫出這行。任一成立時，該次 exec 照常回傳（stderr 附上「keep-alive 程序被結束、下一個指令會重新啟動」的說明，不提記憶體上限），或由下一次 exec 附上一般的重新啟動說明。讀不到 log（例如不支援讀取的 log driver）時維持記憶體上限的判斷。仍會誤判為記憶體上限的情況：exec 的最後一個動作就是 `kill -9 1`、或背景程序 `kill -9 1`（init 直接被結束，不寫 log）；Agent 也能偽造該行 log 或 runtime 的 `WaitPID` 訊息，讓自己真正的記憶體上限被當成一般停止、或一般停止被當成記憶體上限；指令自己以 SIGKILL 結束後若在 `echo` 執行前 sandbox 就被記憶體上限結束，也會被當成一般停止。這些都只影響它自己這次執行的回報 |
| 記憶體上限使整個 gVisor sandbox 結束（`runsc`） | gVisor 的記憶體上限套用在整個 sandbox（sentry 與程式），超過時主機 kernel 終止整個 sandbox，而不是單一程序；sandbox 內也讀不到 cgroup 計數。exec 結束時沒有可用的結束碼（引擎回報 `128`）或拿不到結束碼時，平台檢查 container：已停止且 `OOMKilled` 為真、或 container 結束碼為 `137`（整個 sandbox 被 SIGKILL）就回報 `ResourceLimit`（結束碼 `137`）。只看 `OOMKilled` 不可靠：OOM 是另一個事件，container 的 cgroup 很快被移除時 runtime shim 可能漏掉它，在 Lima VM 上實測偶爾出現 `OOMKilled` 一直是 false、結束碼仍是 `137` 的情況。平台不會在 session 進行中 kill container；另一個結束碼 `137` 的來源是 Agent 自己結束 container 的 keep-alive 程序，平台依上一列的證據排除。平台去掉 runtime 的 `containerManager.WaitPID` 錯誤訊息，並在 stderr 附上說明（sandbox 超過記憶體上限、下一個指令會重新啟動、`/workspace` 保留、`/tmp` 與背景程序消失）。下一次 exec 前平台以 `docker start` 重新啟動同一個 container（同一個 `/workspace` bind mount，新的 tmpfs `/tmp`）。背景程序在兩次 exec 之間讓 sandbox 結束時，下一次 exec 照常執行，stderr 開頭附上同樣的說明。container 因其他原因停止時，該次 exec 回報錯誤，下一次 exec 一樣重新啟動。其他執行的 sandbox 不受影響 |
| 平台關閉 | 進行中的 exec 被終止並回報 `Cancelled`，之後不再啟動新的 sandbox |
| 輸出超過上限 | stdout 與 stderr **合計**超過 `ExecRequest::max_output_bytes`（預設 100 KiB）的部分被丟棄，`truncated = true`；指令仍會執行完畢 |
| 無法啟動（引擎連不到、image 不存在、建立或啟動失敗） | `SandboxError::Unavailable`（執行環境不可用） |

### exec 包裝與程序辨識

每次 exec 的 argv 都經由一段 POSIX `sh` 包裝執行（`sh -c <wrapper> sh <argv...>`，以 `exec` 接手，不多一個程序），因此 tool image 必須有 `/bin/sh`。包裝在 `/tmp/.agents-exec-<marker>` 記下該次 exec 的根程序 pid 與開始時的 `oom_kill` 計數，下一次 exec 會清掉已結束 exec 的檔案。

逾時終止時，平台以一個輔助 exec 找出要終止的程序：
- 該次 exec 的根程序（仍是 exec 根程序，也就是父程序在 container 外時才採用，避免 pid 被重用）；
- 環境變數帶有該次 exec 專屬 `AGENTS_EXEC_ID` 的程序；
- 以上程序的所有子孫。

因此用 `env -i` 清掉環境的指令仍會被終止。已知限制：程序若先 double-fork 脫離程序樹（被 init 收養）**且**清掉環境，就無法辨識，會留到 session 結束時隨 container 移除。

## 資源上限與逾時

在設定檔的 `[limits.resources]` 設定預設值；租戶可在 console 為個別 Agent 覆寫，但不能超過 `[tenants] max_resources`（見 [configuration.md](configuration.md)）。

| 上限 | 超過時 |
|---|---|
| `memory_mb` | `runc`：該次 exec 內的程序被 OOM 終止；`runsc`：整個 sandbox 被終止、下一次 exec 重新啟動。兩者都回報 `ResourceLimit`（判斷方式見上方「單次 exec 的回報」），模型會在工具結果中看到指令被記憶體上限終止 |
| `pids` | 無法再建立程序（`fork` 回傳 `EAGAIN`），指令以一般錯誤結束。`runc`：container 的 pids cgroup 就是這個上限。gVisor：主機 pids cgroup 也計入 sandbox 自己的 task（閒置約 34 個，每個程式 task 約再加 2 個），用完時整個 sandbox 當掉而不是單一 `fork` 失敗；因此上限改以 sandbox 內的 `RLIMIT_NPROC`（`nproc` ulimit）執行，gVisor 依 sandbox 計算，主機 pids cgroup 設為 `3 × pids + 64` 作為保護。`runc` 不使用 `nproc`，因為它會計入主機上同一 uid 的所有程序 |
| `cpus` | 只會降速，不會中止 |

整個執行超過 `run_timeout_secs` 時，loop 停止並移除 container（見 [agent-loop.md](agent-loop.md)）；單次 exec 另有自己的逾時。

## 效能量測：runc 與 runsc

環境：Lima VM `agents-linux`（Ubuntu 26.04.1、4 CPU、Docker 29.9.2、cgroup v2）、gVisor `release-20261026.0` 預設參數（`systrap`、`--network=sandbox`、`directfs`、`overlay2 root:self`）、Apple Silicon Mac 以 VZ 執行；量測時 VM 內同時有其他工作（load average 約 1），數字只適合比較兩個 runtime 的相對差異。量測日期 2026-11-02。

`scripts/sandbox-bench.sh`（在 macOS 執行會自動轉進 Lima VM）以與平台相同的硬化設定啟動 container（唯讀 rootfs、tmpfs `/tmp`、`cap-drop ALL`、`no-new-privileges`、init、無網路、呼叫者的 uid:gid、bind mount 工作目錄、1 CPU / 1 GiB），每個 runtime 各跑 5 次取中位數（毫秒），時間在主機上量測 `docker` CLI 呼叫前後，包含 CLI 開銷。

| 項目 | 內容 |
|---|---|
| start | `docker run -d` 到第一個 `docker exec true` 回傳 |
| exec | 在執行中的 container 裡一次 `docker exec true` |
| files-ws | 在 `/workspace`（bind mount）建立 2000 個小檔案 |
| files-tmp | 在 `/tmp`（tmpfs）建立 2000 個小檔案 |
| git | 在 `/workspace` 對上述檔案 `git init` + `git add -A` + `git commit` |
| rm-ws | `rm -rf` 上述 2000 個檔案（`/workspace`） |

兩次獨立執行（各 5 次取中位數，毫秒）：

| runtime | start | exec | files-ws | files-tmp | git | rm-ws |
|---|---:|---:|---:|---:|---:|---:|
| runc（第 1 次） | 272 | 75 | 103 | 102 | 293 | 100 |
| runsc（第 1 次） | 248 | 57 | 464 | 164 | 3287 | 246 |
| runc（第 2 次） | 273 | 76 | 103 | 103 | 290 | 100 |
| runsc（第 2 次） | 254 | 57 | 479 | 139 | 3248 | 247 |

相對於 runc：start 約 0.9 倍、exec 約 0.75 倍（沒有變慢）；工作目錄大量小檔案寫入約 4.5 倍；`/tmp` 約 1.4–1.6 倍；git init + add + commit 2000 個檔案約 11 倍；工作目錄大量刪除約 2.5 倍。

解讀：

- 啟動與 exec 不是瓶頸（每次執行只啟動一次 container）。
- 慢的是**對 bind mount 工作目錄的大量檔案系統操作**：每個 `open` / `stat` / `write` 都經過 sentry 與 gofer；`git add` / `git commit` 對每個檔案多次 `stat` 並建立 object 檔，差距最大。
- 一般工具呼叫（讀寫少量檔案、執行 python、單一 git commit）在數百毫秒內完成，不受影響；對上千個檔案做 git 操作或 `pip install` / `npm install` 這類大量小檔案作業會明顯變慢，建議在 `/tmp` 進行。`run_timeout_secs`（預設 600 秒）與單次 exec 逾時不需因此調整。

重現：

```sh
scripts/sandbox-bench.sh        # 預設各 5 次；可指定次數，例如 scripts/sandbox-bench.sh 9
```

環境變數：`TOOL_IMAGE`（預設 `agents-tools:dev`）、`RUNTIMES`（預設 `runc runsc`）、`LIMA_VM` / `LIMACTL`（macOS）。

## Docker socket 的風險

平台需要存取 Docker API 才能建立 container，而存取 docker socket 等同取得主機 root 權限。

- docker socket 只給平台本身使用，**絕不會**掛入 Agent container。
- 若平台本身以 container 執行，必須掛入 docker socket；請把該平台 container 視為高權限元件。
- 建議使用 [rootless Docker](https://docs.docker.com/engine/security/rootless/) 降低風險。
- gVisor 隔離的是 Agent 執行的程式，**不**降低 docker socket 本身的權限。

## 已知限制

- `runsc` 下對 bind mount 工作目錄的大量小檔案作業明顯較慢（見「效能量測」）。
- `runsc` 下記憶體上限使整個 sandbox 結束：`/tmp` 與背景程序消失，下一次 exec 重新啟動（`/workspace` 保留）。
- `runsc` 下 Agent 以 `kill -9 1` 結束 init（exec 的最後一個動作或背景程序），仍會被回報為記憶體上限；Agent 也能偽造 init 的 log 行。只影響它自己這次執行的回報（見「單次 exec 的回報」）。
- root mode 只檢查 `/etc/passwd` 中是否有帳號使用 `container_user` 的 uid（見「權限模型」）。
- `whoami` / `id -un` 需要 `/etc/passwd` 中有 container uid 的項目；container 以平台本身的 uid 執行時通常沒有（除非剛好是映像中 `agent` 的 1000），這兩個指令會失敗（`cannot find name for user ID`）。`$USER` / `$LOGNAME` / `getpass.getuser()` 不受影響。
- macOS / OrbStack 只能用 `runc`，且 OrbStack 不執行 `enable_icc=false`；只適合開發。
- egress 的隔離依賴主機的 `scripts/egress-firewall.sh` 規則；平台只在啟動時（與重建 egress network 時）探測，規則在執行期間被移除（例如防火牆服務重新載入）不會被察覺，直到下次重啟。探測只涵蓋固定的幾個位址與 `egress_probe_targets`，不是對所有私有位址的證明。
- 探測把「連線被拒（reset）」視為可連到：若改用 `--reject-with tcp-reset` 自訂規則，探測會失敗。
- 附件寫入在 macOS 上仍有極短的 check-then-open 時間窗（見「權限模型」）。
- 程序 double-fork 並清掉環境時，逾時終止無法辨識它（見「exec 包裝與程序辨識」）。

## 測試

測試以 `AGENTS_TEST_RUNTIME`（`runsc` 或 `runc`）選 runtime；未設定時為 `runc`（讓 macOS / OrbStack 可直接執行）；`scripts/test-linux.sh` 在 Lima VM 內預設設為 `runsc`。

```sh
docker build -t agents-tools:dev images/tools      # 測試在 image 不存在時也會自動 build
cargo test -p agents-sandbox --test tool_sandbox
```

原生 Linux（Lima VM，一次性設定見 `scripts/test-linux.sh` 開頭；gVisor 以 `scripts/gvisor-install.sh` 安裝）：

```sh
scripts/gvisor-install.sh
limactl shell agents-linux -- sg docker -c "docker build -t agents-tools:dev images/tools"
scripts/test-linux.sh -p agents-sandbox
AGENTS_TEST_RUNTIME=runc scripts/test-linux.sh -p agents-sandbox
```

`scripts/test-linux.sh` 也設定 `AGENTS_TEST_EGRESS_FIREWALL=1`，啟用 `crates/sandbox/tests/egress_firewall.rs` 的防火牆測試：它以 `sudo` 在 VM 的 `lo` 加上 `169.254.123.45`、`10.213.7.1` 並在所有位址上開一個 listener，先確認沒有規則時探測偵測到 gateway、主機位址與這兩個位址，再對它自己的測試 network 執行 `scripts/egress-firewall.sh`（兩次，驗證可重複執行）與 `--check`，確認探測通過、egress sandbox 可解析並連到 `example.com`、連不到 `169.254.169.254`、gateway、主機位址與這兩個位址；最後 `--remove` 並移除位址，VM 回到原狀。未設定該變數時（例如 macOS）只執行「沒有規則時對外連線停用」的部分。

Lima 上的其他檢查（在 macOS 執行時會自動轉進 VM）：

```sh
scripts/check-other-user.sh   # 建立無權限使用者 agents-other，證明它無法列出、讀取、寫入工作目錄（gvisor-sandbox 3.4）
scripts/check-root-mode.sh    # 以 root 執行 root mode 測試（runsc 與 runc）
scripts/sandbox-bench.sh      # runc 與 runsc 的啟動與 I/O 耗時
```
