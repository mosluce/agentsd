# GitHub 連接器設定

`github` 連接器讓 Agent 把程式專案放在 workspace **自己的** GitHub 帳號或 organization：Agent 可以自己建立 repo（預設 private，可指定 public）、把 sandbox 中的 commit push 上去、在新的執行中 clone 回來，並用 GitHub Pages 發佈靜態網站。

平台以一個 **GitHub App** 對接。每個 workspace 成員在 Agent 的「GitHub」分頁把這個 App 安裝到自己的帳號或 org，安裝時同時授權。GitHub 憑證（App private key、installation token、user token）只存在平台：user refresh token 以 `AGENTS_MASTER_KEY` 加密保存，其他 token 只在平台記憶體中。憑證**不會**進入 Agent 的 sandbox、送給模型的內容或工具結果。

## Agent 可用的 GitHub 工具

啟用 `github` 連接器的 Agent 會有以下**平台工具**。所有工具只能操作「這個 Agent 自己建立」的 repo，平台在送出 GitHub 請求之前就會檢查：

| 工具 | 用途 |
|---|---|
| `github_create_repo` | 在連接的帳號或 org 建立空 repo（`name`、`description?`、`visibility?` 預設 `private`），並加入 Agent 的 repo 清單。每個 Agent 最多 20 個 |
| `github_list_repos` | 列出 Agent 的 repo：visibility、網址、Pages 網址 |
| `github_push` | 把 workspace 中某個 git repo 的 branch push 上去（預設目前 branch，`force` 可覆寫） |
| `github_clone` | clone 到 workspace（預設 `/workspace/github/<owner>/<name>`），`origin` 為不含憑證的網址 |
| `github_fetch` | 把遠端所有 branch 抓到既有 repo 的 `refs/remotes/origin/*`，不改 working tree |
| `github_pages` | 以 branch 與資料夾（`/` 或 `/docs`）開啟 GitHub Pages，已開啟時更改來源 |
| `github_pages_status` | Pages 狀態（queued、building、published、failed）與網址 |

沒有刪除 repo、修改 visibility、collaborator、issue 或 PR 的工具。

**git 傳輸方式**：sandbox 不需要網路，也拿不到任何憑證。push 時 sandbox 產生 `git bundle`，經 stdout 交給平台；平台在暫存的 bare repo 驗證 bundle 後，以只限該 repo 的 installation token push 到 GitHub。clone／fetch 則反過來。平台端的 git 在隔離的環境執行（不讀系統與使用者設定、停用 hooks、只允許 https、`transfer.fsckObjects`），不會碰 workspace 的 `.git`。因此**平台主機必須安裝 `git`**。每次傳輸是完整 bundle，上限 100 MB，全平台同時最多 4 個傳輸。

工具失敗時回傳 `is_error` 結果：尚未連接或授權失效時，會提示 workspace 成員在 console 搜尋「<Agent 名稱> GitHub」重新連接。repo 在 GitHub 上被刪除，或被移出 App 的安裝範圍時，工具回報「無法存取」並請成員確認；平台**不會**自動把它從清單移除（GitHub 對這兩種情況的回應相同，無法區分）。

## 前置條件

- `public_url` 可從外部以 HTTPS 開啟（callback 會回到 `<public_url>/github/callback`），反向代理轉發 `/github/` 底下的路徑
- 平台主機已安裝 `git`（`scripts/prod-host-setup.sh` 會安裝；方式 B 的 Docker image 已內含）
- 一個 GitHub 帳號或 org 用來擁有這個 App（建議用營運用的 org，不要用個人帳號）

## 1. 建立 GitHub App

到 **Settings → Developer settings → GitHub Apps → New GitHub App**（org 擁有的 App：org 的 Settings → Developer settings）。

| 欄位 | 設定 |
|---|---|
| GitHub App name | 例如 `oh-my-agent`；決定 **slug**（`https://github.com/apps/<slug>`） |
| Homepage URL | `public_url` |
| Callback URL | `<public_url>/github/callback`，例如 `https://agents.example.com/github/callback`。必須與 `public_url` 完全一致，而且要放在**第一個**：安裝完成後 GitHub 一律回到清單中的第一個 callback URL |
| Expire user authorization tokens | **勾選**（平台依賴會輪替的 refresh token） |
| Request user authorization (OAuth) during installation | **勾選**（勾選後 Setup URL 會停用，安裝完成直接回到 callback） |
| Enable Device Flow | 不勾 |
| Setup URL | 留空 |
| Redirect on update | **勾選**（成員之後修改安裝範圍時也會回到平台） |
| Webhook → Active | **取消勾選**（平台不接收 webhook） |
| Where can this GitHub App be installed? | **Any account** |

**Repository permissions**（其他維持 No access）：

| 權限 | 等級 | 用途 |
|---|---|---|
| Administration | Read and write | 建立 repo；開啟或修改 Pages 也需要它 |
| Contents | Read and write | push、clone、fetch |
| Pages | Read and write | 開啟 Pages、查詢狀態 |
| Metadata | Read-only | 必選，查詢 repo |

**Account permissions** 與 **Organization permissions** 全部維持 No access。

按 **Create GitHub App**。

## 2. 設為 public

建立後到 App 的 **Advanced → Danger zone → Make public**。private App 只能安裝在擁有者自己的帳號，租戶將無法安裝（spike 實測）。

## 3. 取得 ID 與祕密

在 App 的 **General** 頁：

1. 記下 **App ID**（數字）與 **Client ID**（`Iv23li…`）。
2. **Client secrets → Generate a new client secret**，複製後放進 `GITHUB_CLIENT_SECRET`。只顯示一次。
3. **Private keys → Generate a private key**（在頁面最下方），瀏覽器會下載一個 `.pem` 檔。

把 private key 放到只有平台帳號可讀的位置，並以 `GITHUB_APP_PRIVATE_KEY_FILE` 指定（也可以把整個 PEM 放進 `GITHUB_APP_PRIVATE_KEY`；兩者都有時以 `GITHUB_APP_PRIVATE_KEY` 為準）：

```sh
sudo install -o root -g agents -m 0640 oh-my-agent.private-key.pem /etc/agents/github-app.pem
rm oh-my-agent.private-key.pem
```

```sh
# /etc/agents/agents.env
GITHUB_CLIENT_SECRET=...
GITHUB_APP_PRIVATE_KEY_FILE=/etc/agents/github-app.pem
```

client secret 與 private key 也要備份到 Bitwarden。兩者都不會出現在日誌、頁面或 CLI 輸出；錯誤訊息只會指出是哪個變數或檔案有問題。

## 4. 平台設定

```toml
[github]
app_id = 123456
client_id = "Iv23li..."
slug = "oh-my-agent"
```

欄位說明見 [configuration.md](configuration.md) 的 `[github]`。有 `[github]` 卻缺少祕密，或 private key 不是 PEM 時，`agentsd` 拒絕啟動。重新啟動 `agentsd`（migration 自動執行），再執行 `agentsd preflight`，確認 `decrypt github_connections` 與 `github connector`（顯示 App slug 與 `git` 版本）都是 ok。

## 5. 連接（workspace 成員）

1. 在 console 開啟 Agent 的「GitHub」分頁，按「連接 GitHub」。平台先為 Agent 啟用 `github` 連接器，再導向 GitHub 的授權頁（已授權過時 GitHub 直接導回，不需要再按一次）。
2. 授權後：
   - 成員可存取的帳號或 org **已經裝過**這個 App 時（例如替第二個 Agent 連接），平台顯示選擇頁，列出這些帳號與 org，按其中一個就完成連接，不需要在 GitHub 修改任何安裝設定。選擇頁下方的連結可以改為安裝到其他帳號或 org。
   - **還沒有任何安裝**時，直接導向 GitHub App 的安裝頁。選擇要安裝的帳號或 org；repo 範圍選 **All repositories** 或 **Only select repositories** 都可以：Agent 建立的 repo 會自動加入安裝範圍，而 Agent 本來就只能用自己建立的 repo。
3. 回到「GitHub」分頁，顯示「已連接」以及新 repo 會建立在哪個帳號或 org。

選擇頁只在平台記憶體中暫存這次授權（15 分鐘，單次使用），成員選擇之前不會寫入資料庫。從 GitHub 的 App 設定頁儲存後回來（只帶 installation、不帶授權碼）時，平台會記住該 installation 並導向授權頁補拿授權碼。

不論是選擇頁或安裝頁回來的 installation，平台都會以授權者的 user token 確認該 installation 確實屬於這個 App，而且授權者可以存取它，才會保存連接。結果訊息：

| 訊息 | 原因 |
|---|---|
| 已連接 | 成功 |
| 已取消 | 在 GitHub 上取消，或沒有完成安裝 |
| 等待組織擁有者核准 | 成員不是 org owner，org 要求核准安裝。owner 核准後請成員再連接一次 |
| 無法使用這個安裝 | installation 不屬於這個 App、授權者無法存取它，或帳號類型不支援 |
| 無法連接 | 其他錯誤（GitHub 暫時無法連線等），可重試 |

**中斷連接**：刪除平台保存的授權並停用 Agent 的 GitHub；repo 清單保留，重新連接後還在。App 的安裝**不會**被移除，不需要時請到 GitHub 的 **Settings → Applications → Installed GitHub Apps** 解除安裝。

**從清單移除 repo**：只是讓 Agent 不再使用它，GitHub 上的 repo 不會被刪除。

連接、拒絕連接與中斷連接都會寫入安全紀錄（`github_connected`、`github_connect_refused`、`github_disconnected`）。

## 已知限制

- **免費方案的 private repo 不能開 Pages**：GitHub 回 422「Your current plan does not support GitHub Pages for this repository」，工具會說明是方案限制並建議改用 public repo。
- **Pages 網站一律公開**，即使 repo 是 private（付費方案）。
- **public repo 可能被 org 政策禁止**：工具會附上 GitHub 的訊息並建議改建 private。
- **撤銷授權最多約 8 小時後才生效**：平台快取的 user access token 不會每次重新驗證。要立即停止，請在 console 中斷連接。
- **refresh token 每次使用都會換新**：平台以 single-flight 刷新並先寫入資料庫。資料庫寫入失敗時只能重新連接。refresh token 約 182 天沒有使用就會過期，需要重新連接。
- 每次傳輸都是完整的 bundle，大型 repo 會比較慢；建置產物請放進 `.gitignore`。

## 平台的 routes

| Route | 用途 |
|---|---|
| `GET /github/connect?t=<signed link>` | console 產生的限時連結（15 分鐘），驗證後設定 state cookie 並導向 GitHub 的授權頁 `https://github.com/login/oauth/authorize` |
| `GET /github/callback` | GitHub 授權或安裝完成後回到這裡：授權後顯示選擇頁或導向安裝頁 `https://github.com/apps/<slug>/installations/new`；安裝後檢查 state 並保存連接，再回到「GitHub」分頁 |
| `POST /github/choose` | 選擇頁送出的帳號或 org（state 需與 cookie 相符），驗證後保存連接，再回到「GitHub」分頁 |
| `POST /console/w/{ws}/agents/{agent}/github/connect` | 啟用連接器並導向上面的連結 |
| `POST /console/w/{ws}/agents/{agent}/github/disconnect` | 中斷連接 |
| `POST /console/w/{ws}/agents/{agent}/github/repos/{repo_id}/remove` | 從清單移除 repo |

## 更換網域

`public_url` 改變時，要同時修改 App 的 **Callback URL**。GitHub App 可以有多個 callback URL，但安裝流程一律回到**第一個**，所以切換時要把新的移到第一個，舊的可以留在後面。

## 驗證清單

- [ ] `agentsd preflight` 的 `github connector` 為 ok
- [ ] `scripts/staging-smoke.sh` 的 `github: tab and connect routes` 為 PASS
- [ ] 在 console「GitHub」分頁連接個人帳號成功，分頁顯示新 repo 的建立位置
- [ ] Agent 以 `github_create_repo` 建立 private repo，在 sandbox commit 後 `github_push` 成功，GitHub 上看得到 commit
- [ ] 新的一次執行以 `github_clone` 取得同樣的內容
- [ ] 在 public repo 以 `github_pages` 開啟 Pages，`github_pages_status` 顯示 published 與網址
- [ ] 中斷連接後工具提示重新連接；重新連接後 repo 清單仍在
