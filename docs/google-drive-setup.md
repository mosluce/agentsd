# Google Drive 連接器設定

> 想讓 Agent 擁有自己的日曆（事件與提醒），見 [google-calendar-setup.md](google-calendar-setup.md)；它與 Drive 共用同一個 GCP 專案與 OAuth client。注意中斷 Google Drive 連接會向 Google 撤銷授權，同一個 Google 帳號授權的 Calendar 可能需要重新連接。

`gdrive` 連接器只申請 **`drive.file`** scope：Agent 只能存取使用者透過 Google Picker **明確挑選**的檔案（以及 Agent 自己建立的檔案），看不到雲端硬碟中的其他內容。

Google 憑證（refresh / access token、client secret）只存在平台，refresh token 以 `AGENTS_MASTER_KEY` 加密保存，access token 只在平台記憶體中。憑證**不會**進入 Agent 的 sandbox（環境變數、檔案系統）、送給模型的內容或工具結果。

## Agent 可用的 Drive 工具

啟用 `gdrive` 連接器的 Agent，agent tool loop 會提供以下**平台工具**。對 Google 的請求一律在平台程序內執行，只能操作該 Agent 的可存取清單（Picker 選取的檔案，以及 Agent 自己建立的檔案）：

| 工具 | 用途 |
|---|---|
| `gdrive_list_files` | 列出可存取的檔案（id、名稱、類型、來源、平台設定的共用狀態 `sharing`） |
| `gdrive_describe_file` | 查看檔案結構而不取內容：檔名、類型、最後修改時間；試算表列出各工作表名稱、有資料的列數／欄數與第一列；文字檔回傳行數與字元數；二進位檔回傳大小 |
| `gdrive_read_file` | 讀取檔案文字，結果以摘要開頭、每列（行）附編號；試算表經 Google Sheets API 讀取（可指定 `sheet`、`range`），Google 文件／簡報匯出為純文字；可用 `offset`／`limit` 分段、`match` 關鍵字篩選；單次最多 20,000 字元（只回傳完整列，超過時註明下一段起點）；二進位檔（xlsx、pdf…）會提示改用 `gdrive_download_file` |
| `gdrive_create_file` | 在使用者 Drive 建立檔案，並自動加入可存取清單；預設設為「知道連結的人可檢視」（見下方「連結分享」），結果附檔案連結 `link` 與共用狀態 `sharing` |
| `gdrive_update_file` | 以文字**整份取代**可存取的文字檔、Google 文件或試算表的內容；二進位檔會被拒絕，不會寫壞。只改幾行時改用 `gdrive_edit_file` |
| `gdrive_edit_file` | 局部編輯可存取的文字檔或 Google 文件：每組 `old_text` → `new_text`，`old_text` 必須唯一（或設 `replace_all`）；平台端套用後整份寫回一次，任何一組失敗或檔案在讀取後被他人修改時都不寫回；結果只回傳取代次數，不回傳全文。試算表、二進位檔與資料夾會被拒絕 |
| `gdrive_rename_file` | 重新命名可存取的檔案或資料夾（1–255 字元），只改名稱，不改內容、所在資料夾與共用設定；可存取清單同步顯示新名稱 |
| `gdrive_download_file` | 把可存取的檔案逐 byte 存到 Agent 的 workspace（預設 `/workspace/drive/<file_id>/<檔名>`）；Google 文件／試算表／簡報匯出為 docx／xlsx／pptx |
| `gdrive_upload_file` | 把 workspace 中的檔案原樣上傳到 Drive（資料夾指定方式同 `create_file`），可選擇轉成 Google 格式，或以 `file_id` 取代可存取的非 Google 檔案內容；新檔的共用方式同 `create_file`，取代內容不改變共用設定 |
| `gdrive_set_link_sharing` | 把 Agent 建立的檔案設為「知道連結的人可檢視」或取消公開（見下方「連結分享」） |

Google 把 Google 文件匯出成純文字時，每個空段落會變成兩個空白行；平台讀取後會還原成一個，所以行號對應文件的段落，反覆編輯也不會讓空白行增加（一般文字檔的空白行原樣保留）。2026-12 修正前被反覆編輯過的 Google 文件可能已累積大量空白行，甚至大到讀不到；平台不會自動清理，處理步驟：

1. 在 Google 文件開啟「檔案 → 建立副本」，保留目前內容。
2. 開啟「檔案 → 版本記錄 → 查看版本記錄」，還原到空白行變多之前的版本。
3. 從副本補回之後的修改。

`gdrive_update_file` 與 `gdrive_edit_file` 寫回 Google 文件時都是以純文字匯入，粗體、標題樣式等格式不會保留。除了 `gdrive_download_file`／`gdrive_upload_file`，其他 Drive 工具都不會啟動 sandbox container。試算表讀取需要平台的 Google Cloud project 啟用 Google Sheets API（scope 仍是 `drive.file`）；未啟用時工具回傳明確錯誤，不會改用 CSV 匯出。`gdrive_download_file`／`gdrive_upload_file` 要在 workspace 和 Drive 之間搬運檔案內容：Google 請求仍在平台執行，只有讀寫 workspace 檔案的那一步，是在 Agent 的 sandbox container 內以小 script 完成（bytes 走 exec 的 stdin／stdout）。路徑必須在 `/workspace` 底下，container 內解析 symlink 之後也一樣，所以平台主機上的檔案不會因此被讀取或寫入；Google 憑證也不會進入 sandbox。工具映像預裝了 `openpyxl`，Agent 可以下載 xlsx 範本、在 sandbox 中用 Python 填值並保留格式，再上傳回 Drive。檔案大小上限與其他 Drive 工具相同（5 MiB）。

工具失敗時回傳 `is_error` 結果給模型：尚未授權或授權失效時，會提示請 workspace 成員在 console 搜尋「<Agent 名稱> Google services」（Google 服務）連接；檔案不在可存取清單會回報「檔案未授權」、提示到同一頁「新增檔案」，且不向 Google 請求；Google API 錯誤只回傳安全的訊息（不含 token）。結果超過 `limits.tool_result_max_bytes` 時會截斷並註明。

## 連結分享（Agent 建立的檔案預設公開）

Agent 透過 Drive 工具**新建的檔案**（`gdrive_create_file`、`gdrive_upload_file` 新建、生成圖片存到 Drive），建立後預設設為「**知道連結的人可檢視**」：Drive permission `anyone` + `reader`，`allowFileDiscovery=false`（不會出現在搜尋中），不給編輯或留言權限。這樣 LINE／Discord 群組中的其他人點 Agent 給的連結就能開啟，不必再請擁有者到 Drive 手動改共用設定。

- 仍只用 `drive.file` scope，不需要重新授權；`drive.file` 允許對 app 建立的檔案設定權限。
- Agent 建立的**資料夾不公開**；更新、局部編輯、重新命名或覆寫既有檔案（`gdrive_update_file`、`gdrive_edit_file`、`gdrive_rename_file`、`gdrive_upload_file` 帶 `file_id`）**不改變**共用設定。升級前建立的檔案不追溯公開。
- **設定開關**：每個 Agent 在 console「Google 服務」分頁有「Agent 建立的檔案預設公開」設定，預設開啟（升級前已存在的 Agent 也是開啟）。關閉後新建的檔案維持私人；切換設定不改變已建立檔案的共用設定。開啟時任何拿到連結的人都能檢視 Agent 建立的檔案，包含從私人資料產生的報告。
- **公開／取消公開**：`gdrive_set_link_sharing` 只能操作可存取清單中「Agent 建立」的檔案（不含資料夾）；使用者以 Picker 選取的檔案、資料夾或不在清單中的檔案一律拒絕，且不向 Google 送出任何請求。取消公開只刪除「知道連結的人」這個權限（permission id `anyoneWithLink`），擁有者另外分享給特定人的權限保留。
- **組織政策限制**：授權帳號屬於 Google Workspace 且組織禁止以連結對外分享時，Drive 會拒絕設定權限。檔案仍會建立並加入可存取清單，工具結果的 `sharing` 為 `private`，`sharing_note` 說明是組織的共用政策所致、需由 Workspace 管理員調整；Agent 會如實告知使用者，而不是說自己沒有工具。其他失敗（例如分享頻率限制）同樣不影響建檔，結果會註明未公開。
- 工具結果的 `sharing` 為 `anyone_with_link` 或 `private`；私人時 `sharing_note` 提醒只有授權 Drive 的帳號與另外被分享的人能開啟連結。console 的可存取清單在平台設為公開的檔案上標示「已公開」。共用狀態只記錄平台設定的結果，使用者直接在 Drive 上修改的共用設定不會同步回來。
- 預設公開的自動行為不逐檔寫安全紀錄（只留平台 log）；切換預設公開設定，以及透過聊天公開或取消公開檔案，會寫入安全紀錄。

## 多租戶隔離

平台是多租戶的，Drive 授權與可存取清單以 **租戶 + Agent** 為範圍：

- console 的「連接 Google Drive」與「新增檔案」產生的簽章連結 payload 含 `tenant_id` 與 `agent_key`（以及操作者的 Discord 使用者 id、用途、期限與回到 console 的路徑），整段以 `AGENTS_LINK_SIGNING_KEY` 簽章；竄改任一欄位（包含換成別的租戶）簽章驗證即失敗。
- 連結與 OAuth callback 驗證簽章後，還會確認該 Agent **確實屬於連結中的租戶**（`tenant.agent(key)`）並已啟用 `gdrive`，才會存放憑證或加入檔案；簽章正確但 tenant 與 Agent 不對應的連結一律拒絕。
- Drive 工具只透過執行中那個 Agent 的 `AgentStore` 讀取憑證與可存取清單。不同租戶即使有相同的 Agent slug（例如都叫 `researcher`），也看不到彼此的授權、檔案清單或 access token（記憶體快取也以租戶 + Agent key 區分）。
- 是否啟用 `gdrive` 取決於該 Agent 定義的 `connectors`：在 console 的「Google 服務」分頁連接時加入、中斷連接時移除，不再有全域的啟用清單。

## 前置條件

- 平台有一個**對外的 HTTPS 網址**（設定檔 `public_url`），例如以 reverse proxy 轉到 `[server].listen`。見 [deployment.md](deployment.md)。
  - Google OAuth redirect 與 Picker 頁面都需要瀏覽器能連到這個網址。
  - 只在本機測試時可用 `http://localhost:<port>`（Google 允許 localhost 的 redirect URI）。

## 1. Google Cloud 專案

1. [Google Cloud Console](https://console.cloud.google.com/) 建立或選擇一個專案。
2. **APIs & Services → Library**：啟用 **Google Drive API** 與 **Google Picker API**。
3. 在專案首頁記下 **Project number**（數字）→ `[google].project_number`。

## 2. OAuth 同意畫面

**APIs & Services → OAuth consent screen**（Google Auth Platform）：

1. User type：個人或小團隊使用選 **External**，Publishing status 保持 **Testing**。
2. **Data access / Scopes**：加入 `https://www.googleapis.com/auth/drive.file`。
3. **Audience → Test users**：加入會在 console 連接 Google Drive 的 Google 帳號。

> Testing 狀態下，refresh token 約 7 天後失效，需在 console 重新連接。長期使用可改為 In production（`drive.file` 屬非敏感 scope，通常不需 Google 審查，但仍以 Google 當下的規定為準）。

## 3. OAuth client

**APIs & Services → Credentials → Create credentials → OAuth client ID**：

- Application type：**Web application**
- **Authorized JavaScript origins**：`<public_url>`（例如 `https://agents.example.com`）
- **Authorized redirect URIs**：`<public_url>/drive/callback`

建立後：

- Client ID → `[google].client_id`
- Client secret → 環境變數 `GOOGLE_CLIENT_SECRET`（不要寫進設定檔）

## 4. API key（Picker 用）

**Credentials → Create credentials → API key**，然後編輯限制：

- **Application restrictions**：Websites，加入 `<public_url>/*`
- **API restrictions**：只允許 **Google Picker API**

API key → `[google].api_key`。這個 key 會出現在 Picker 頁面中（瀏覽器端金鑰），因此務必加上上述限制。

## 5. 平台設定

```toml
public_url = "https://agents.example.com"

[google]
client_id = "xxxxxxxx.apps.googleusercontent.com"
api_key = "AIza..."
project_number = "123456789012"
```

重新啟動 `agentsd run`。平台層級只需要 `[google]`（OAuth client 與 Picker 金鑰，所有租戶共用）。之後租戶在 console 的 Agent 頁「Google 服務」分頁連接 Google Drive（沒有 `[google]` 時這個分頁不顯示 Drive）；各租戶的 Agent 各自授權自己的 Google 帳號。Discord 沒有連接器的指令。

## 6. 授權與選檔

在 console 開啟 Agent 的「Google 服務」分頁（任何 workspace 成員都可以操作；也可以用 ⌘K / Ctrl+K 搜尋「<Agent 名稱> Google 服務」直接前往）：

1. **連接 Google Drive** → 以 Google 帳號授權（僅 `drive.file`）。Agent 還沒啟用 Google Drive 時會**先替它啟用**，Agent 的其他設定（含停用狀態）不變。授權完成後直接開啟 Picker。
2. 在 Picker 挑選要讓 Agent 存取的檔案，完成後按「Back to the console」回到分頁。之後可以按 **新增檔案** 再開 Picker 追加。
3. 分頁列出 Agent 的可存取檔案（名稱、來源為選取或 Agent 建立、加入時間、在 Google Drive 開啟的連結）。勾選後按 **移除所選**，該 Agent 就無法再存取這些檔案；**不會**刪除或修改 Drive 上的檔案。
4. 在 Discord thread 中請 Agent 讀取剛才挑選的檔案。
5. **中斷連接** → 向 Google 撤銷授權、刪除平台保存的 token 與可存取清單，並停用 Agent 的 Google Drive。

每個 Agent 的 Drive 授權彼此獨立（跨租戶亦然，見上方「多租戶隔離」）；未啟用 `gdrive` 的 Agent 不會收到 `gdrive_*` 工具。平台有設定 `[google]` 時，未啟用的 Agent 會在系統指示中得知平台提供 Google Drive，使用者問到時會請對方找 workspace 成員在 console 搜尋「<Agent 名稱> Google services」連接（不附網址）。

## 平台的 routes

| 路徑 | 用途 |
|---|---|
| `/drive/connect` | 驗證簽章連結後導向 Google 授權 |
| `/drive/callback` | OAuth redirect URI |
| `/drive/picker` | Picker 頁面 |
| `/drive/picker/files` | Picker 回報選取的檔案 |

連結以 `AGENTS_LINK_SIGNING_KEY` 簽章並有效期限（console 產生的連結 5 分鐘），過期時回到 console 再按一次即可。

## 驗證清單（task 10.7）

- [ ] 在 console「Google 服務」分頁連接 Google Drive，同意畫面只要求「檢視及管理你以此應用程式開啟或建立的檔案」
- [ ] 在 Picker 選一個檔案，回到 console 後分頁列出該檔案
- [ ] Agent 能讀取選取的檔案內容
- [ ] Agent 讀不到未選取的檔案
- [ ] 另一個未啟用 `gdrive` 的 Agent 沒有 Drive 工具
- [ ] 另一個租戶中同 slug 的 Agent 看不到這個 Agent 的授權與檔案
- [ ] 在 console 移除檔案後 Agent 讀不到它，Drive 上的檔案仍在
- [ ] 中斷連接後 Agent 無法再存取，Google Drive 為停用
- [ ] Agent 生成的圖片連結在未登入的瀏覽器能開啟；關閉「預設公開」後新建的檔案需要登入
