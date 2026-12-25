# Web console

租戶自助管理的 Web console，掛在平台的 public listener 下的 `/console`。租戶成員以 Discord 帳號登入，管理自己的 workspace（內部稱 tenant）：成員、Discord bot、server（guild）、Agent 與用量。營運者不使用 console，只用 CLI。

同一個 router 也提供公開的介紹頁 `/`（產品名稱 `oh my agent`）：不需登入，語系判斷、語系切換（切換後回到 `/`）與安全 header 都與 console 相同，沒有 JavaScript 或外部資源。

> 本文件對應 `openspec/changes/archive/2026-11-02-multi-tenancy` 的 task 7.9。UX 規格見 [console-ux.md](console-ux.md)，文案在 `crates/web/locales/`。

## 設定

console 需要 `agents.toml` 的 `[console]` 區段與 `DISCORD_CLIENT_SECRET` 環境變數，見 [configuration.md](configuration.md)：

```toml
[server]
public_url = "https://agents.example.com"

[console]
client_id = "123456789012345678"
support_url = "mailto:ops@example.com"   # 選填，顯示在額度用盡與停權頁面
```

在 Discord Developer Portal 的 OAuth2 設定中，把 redirect URI 設為 `<public_url>/console/auth/callback`。

`public_url` 也是 console 唯一接受的 `Origin`，所以必須與使用者在瀏覽器網址列看到的 origin 完全相同（scheme、host、port）。console 一律使用 `Secure` cookie，正式環境必須走 HTTPS。

## 使用流程

### 登入

1. 開啟 `/console`，未登入時會轉到 `/console/login`。
2. 按「使用 Discord 登入」到 Discord 授權（只要求 `identify`：讀取 Discord 使用者名稱與 user ID）；平台設定 `[line_login]` 時也可以按「使用 LINE 登入」到 LINE 授權（scope `openid profile`：讀取 LINE 顯示名稱與 user ID）。
3. 兩種方式登入的都是同一個**帳號**：第一次用某個 Discord 或 LINE 登入時會建立一個新帳號；之後在「帳號」頁綁定另一種，兩種就都能進入同一個帳號（見下方「帳號」）。
4. 回到 console 後依所屬 workspace 數量導向：
   - 0 個：輸入邀請碼建立 workspace；
   - 1 個：直接進入該 workspace；
   - 多個：workspace 清單。

session 閒置 12 小時或登入滿 7 天後失效，需要重新登入。右上角的帳號選單可以登出。

### 建立 workspace

需要營運者以 `agentsd invite create` 產生的邀請碼。在「建立 workspace」頁貼上邀請碼並輸入名稱（最多 60 字元）：

- 邀請碼只能使用一次；已使用、過期或不存在都顯示同一個錯誤，不透露差異。
- 同一個帳號連續錯 5 次，15 分鐘內無法再嘗試。
- 建立者成為 workspace 的 owner，之後導向上手指南。

### Overview 與上手指南

Overview 顯示 bot 狀態、Agent 摘要（啟用 / 停用數與最近修改的 3 個 Agent）與本月用量，並依嚴重度顯示最多 3 則警示：bot token 失效、Message Content Intent 未開、額度用盡或達 80%、有 Agent 使用已不可用的模型。額度用盡時，若營運者設定了 `[console] support_url`，會一併顯示聯絡連結。

上手清單共 6 項，完成狀態全部由伺服器端資料推導：登記 bot token、開啟 Message Content Intent、把 bot 加進 server、允許該 server、建立第一個 Agent、在 Discord 綁定 channel。6 項都完成前，側欄會顯示「Setup」與進度。

`/setup` 是一頁式的逐步指南（7 個步驟對應清單的 6 項）：建立 Discord application、開啟 intent（已登記時可直接「重新檢查」）、貼上 token（表單直接嵌在頁中）、邀請連結與所需權限、一鍵允許 bot 已加入但尚未允許的 server、建立 Agent（建立後回到綁定步驟）、`/agent bind` 指令範例。

### Agent

Agent 列表顯示名稱與 Agent ID、模型與 effort、網路、狀態（啟用 / 停用 / 模型不可用）與本月成本。模型不可用的 Agent 排在最前面；其餘依名稱排序。

建立與編輯使用同一個表單：

| 欄位 | 規則 |
|---|---|
| 名稱 | 必填，最多 80 字元 |
| Agent ID | 必填，1–63 字元的 `[a-z0-9_-]`，首字為小寫英數；workspace 內唯一（不同 workspace 可以同名） |
| 模型 | 選項 = 平台模型（僅在 workspace 沒有 Claude Key 時列出）+ workspace 有 Key 的家族的所有目錄模型。workspace 完全沒有 Key 時，設定頁以唯讀顯示模型與 effort（「平台指定」）；Agent 以平台憑證執行時 effort 一律唯讀。標頭與列表顯示「實際使用的模型」（`agents_core::effective_model`）。新 Agent 預設為平台模型 |
| Reasoning effort | low / medium / high / xhigh / max，預設 medium |
| 指示 | 最多 32,000 字元 |
| 網路 | 無網路（預設）或允許連到網際網路 |
| 連接器 | 不在表單中：在 Agent 頁的「Google 服務」分頁連接 Google Drive / Google Calendar（只有平台提供至少一項時才有這個分頁；見下方） |
| 排程 | 「讓 Agent 協助管理排程」（`schedule_tools_enabled`，預設開啟）；關閉時，執行中的 Agent 不會拿到排程工具 |
| 資源上限（進階） | CPUs、記憶體（MB）、最大行程數；留空用平台預設，不得超過 `[tenants] max_resources` |

- 驗證錯誤回 422 並保留輸入，錯誤訊息依目前語系顯示。
- 寫入都經過 daemon 共用的 `AgentDirectory`：資料庫與快取同時更新，之後的 Discord 訊息、排程與執行立即使用新設定，不需要重啟。
- 改 Agent ID 不影響已綁定的 channel（綁定以內部 key 記錄）。
- 儲存時依 workspace 重新驗證模型：不在目錄的模型回 422；不在上述選項內（例如沒有該家族 Key 的 OpenAI 模型）回 422，並指出需要登記哪家的 API Key。
- 「需要處理」篩選與 overview 警示 = 啟用中、且使用的 workspace Key 被標為失效的 Agent（修復連結指向 `settings#model-keys`）；移除 Key 後這些 Agent 改用平台模型，不再有「模型不可用」狀態。
- 停用 / 啟用是直接的 POST（可逆，不需確認）。
- **Google 服務**分頁（connectors-to-console）：Google Drive 顯示連接狀態、可存取檔案（名稱、來源、加入時間、在 Google Drive 開啟），可「新增檔案」（Picker）、勾選後「移除所選」（只讓這個 Agent 無法再使用，不刪除 Drive 上的檔案）與中斷連接；Google Calendar 的連接表單沒有名稱欄位（連接不會建立或命名日曆，Agent 在需要時自行建立，最多 20 本，一本為預設），連接後分頁列出日曆，每本可改名（同步到 Google 日曆）、設為預設或移除（只讓 Agent 不再使用，Google 日曆中的日曆與事件保留，並寫入 security log），也可中斷連接（日曆保留在 Google）；對應路由為 `POST .../agents/{agent}/google/calendar/{calendar_id}/rename|default|remove`（`calendar_id` 需 percent-encode）。連接會啟用連接器，中斷會停用；其他表單不會改變連接器。連接與新增檔案會導向 Google，完成、取消或失敗後回到這個分頁並顯示結果。詳見 [google-drive-setup.md](google-drive-setup.md)、[google-calendar-setup.md](google-calendar-setup.md)。
- 刪除走獨立的確認頁：列出會刪除的綁定數、排程數、對話歷史、Drive 授權與工作目錄檔案，必須輸入 Agent ID（區分大小寫）才會刪除。進行中的執行會被取消；用量紀錄保留，用量頁以當時記錄的 Agent ID 顯示為「已刪除的 Agent」。

### Chat（console-webchat）

不需要 Discord 或 LINE，就能在 console 和 Agent 對話（`/console/w/{ws}/chat`，導覽列「Chat」）。版面像通訊軟體：左側是 Agent 清單與 Session 清單，點選後在右側對話；手機寬度改為「清單 → 對話」兩個畫面。

- **私訊**：Agent 清單中的每個已啟用 Agent，都是你和它的私訊，只有你看得到（其他成員、包含 owner 都看不到）。每則訊息都會交給 Agent。「開始新對話」之後，Agent 不再看到先前的訊息；畫面上的舊訊息保留，並標示新對話的開始。私訊中不提供排程工具。
- **Session**：工作區所有成員共用，建立時綁定一個 Agent，之後不能更換。採群組規則：只有提及 `@<Agent ID>` 的訊息會交給 Agent，其他訊息只給成員看，Agent 完全看不到。任何成員都能改名；只有建立者或 owner 能刪除（訊息一併刪除）。Session 可以作為該 Agent 排程的送達位置，Agent 在 session 中提出的排程提案會顯示在 session 裡，並附上 console 的核准連結。
- 回覆、處理狀態與進度會即時出現（server-sent events），不需重新整理；關掉頁面後執行仍會完成，再打開就看得到。沒有 JavaScript 時仍可用一般表單送出。
- 執行與 Discord、LINE 相同：同樣的工具、額度、併發、逾時與「同一對話依序執行」。用量頁的管道顯示 Console。被拒絕時（額度用盡、Agent 停用等）會在對話中顯示通知。
- 訊息長度上限由 `[limits] console_message_max_chars` 設定（預設 8,000 字元）。目前不支援附件與圖片、未讀數與停止執行。
- 對話紀錄只顯示在 Chat 頁，不寫進日誌或營運者查詢。刪除 session、刪除 Agent、刪除 workspace 時一併刪除；成員被移出時刪除其私訊，session 中的舊訊息保留原名稱。

### 測試帳號（staging）

staging 開啟 `[testing] cli_sessions` 時，營運人員可以用 `agentsd testing` 為測試帳號（id 以 `t_` 開頭）簽發 console session，供自動化腳本使用。測試帳號不出現在登入頁，在帳號頁沒有身分綁定與兩步驟驗證的操作，也不能兌換邀請碼；在測試工作區裡的權限與同角色的成員相同。production 不開啟這個設定。

### 排程與排程提案

Agent 編輯頁下方有「排程」與「排程提案」兩個區塊（`#schedules`、`#proposals`）；`GET /console/w/{ws}/agents/{agent}/schedules` 會 303 導回這裡。規則與 `/schedule` 指令相同，都經過同一個 `ScheduleService`，詳見 [scheduling.md](scheduling.md)。

- **列表**：每個排程顯示 prompt、cron、時區、送達位置、狀態（啟用 / 已暫停）、下一次執行時間（排程的時區），以及最近一次執行的結果與時間；最近一次結果沒送達時（例如對方關閉私訊）顯示「未送達」與原因。標題旁顯示「n / 10 個排程」；排程數加上待核准的新增提案達到 10 個時，不再顯示「新增排程」。
- **新增 / 編輯**（`/schedules/new`、`/schedules/{id}`）：prompt（最多 4,000 字元）、cron、時區（新排程依介面語系預填 `Asia/Taipei`、`Asia/Tokyo` 或 `UTC`）、結果送到。送達位置只能選這個 Agent 已綁定的 channel 或「私訊給我」（收件人是操作者本人的 Discord user ID）。編輯由 Agent 提案建立、私訊給其他人的排程時，會多一個「維持目前」選項；只有改成別的送達位置才會重新檢查。修改後下一次執行時間從現在重新計算，並記錄操作者。
- **驗證**：cron 無法解析、永遠不會執行、間隔短於 `limits.schedule_min_interval_secs`、未知時區、空白或過長的 prompt、送達位置不是這個 Agent 的綁定 channel、超過上限，都回 422 並在對應欄位顯示錯誤（依目前語系），不寫入任何資料。
- **暫停 / 恢復 / 立即執行**：直接 POST，303 回 Agent 頁並顯示結果訊息。立即執行不改變原本的下一次執行時間；Agent 停用、本月額度用盡、上一次執行尚未結束時不會開始，並顯示原因。
- **刪除**：先開確認頁（`/schedules/{id}/delete`）顯示排程內容，按下「刪除排程」才會刪除排程與其執行紀錄。
- **待核准提案**：顯示這個 Agent 所有待核准的提案，內容與 Discord 提案卡片相同：種類、提出者、提出與過期時間、prompt、cron、時區、送達位置、套用後的下一次執行時間；修改類提案以「修改前 → 修改後」顯示有變動的欄位。核准會在同一個交易中重新驗證後套用；目標排程已刪除、已達上限或送達 channel 已解除綁定時不套用，顯示原因並記為「未套用」。已過期或已被別人處理的提案只顯示最後狀態。
- **Discord 同步**：在 console 核准或拒絕時，`Scheduler::proposal_events` 會發出事件（來源 `Console`），bot 依此更新 Discord 上的提案卡片並在原 thread 回覆。
- **紀錄**：「紀錄（最近 30 天）」列出這段期間建立、已處理或已過期的提案（最多 50 筆）：種類、prompt、提出者與時間、處理者與時間、結果（已核准 / 已拒絕 / 已過期 / 未套用與原因）。過期的提案處理者顯示「無人處理」。
- **Overview**：Agent 卡片顯示整個 workspace 待核准的提案數，並列出有待核准提案的 Agent，連到各自的 `#proposals`。
- 所有路徑都以 workspace 與 Agent 為範圍：其他 workspace、其他 Agent 的排程或提案 id，以及格式錯誤的 id，一律回共用的 404 頁，資料不受影響。所有寫入都是 POST，經過 CSRF 與 `Origin` 檢查。

### 技能與更新紀錄

Agent 頁的「技能」分頁（`GET /console/w/{ws}/agents/{agent}/skills`）列出該 Agent 的技能，下方是 Agent 層級的變動總覽（`#skill-changes`）。規則與上限見 [agent-loop.md 的技能工具](agent-loop.md#技能工具)。技能不再經過提案：租戶成員在聊天中的修改立即生效，事後在這裡追查與復原。

| 路由 | 用途 |
|---|---|
| `GET …/agents/{agent}/skills?actor=&via=&page=` | 技能清單與變動總覽；`actor`（修改者的 user id）、`via`（`chat`／`console`／`migration`）篩選，`page` 從 1 開始，每頁 50 筆 |
| `POST …/agents/{agent}/skills` | 新增技能 |
| `POST …/agents/{agent}/skills/{skill}` | 修改技能 |
| `GET`／`POST …/agents/{agent}/skills/{skill}/delete` | 刪除確認頁／刪除 |
| `GET …/agents/{agent}/skills/{skill}/history?from=&to=` | 技能時間軸與兩版比較，已刪除的技能也能開啟 |
| `POST …/agents/{agent}/skills/{skill}/revisions/{rev}/restore` | 復原到某一筆紀錄 |

- **技能**：名稱、描述、內容、最後修改者與時間，以及「歷史」連結。**owner 與 admin 權限相同**，都能新增、修改、刪除與復原，立即對之後的執行生效。每次修改都由 store 在同一個交易中寫入一筆更新紀錄，修改者為登入的成員（id、顯示名稱、當時的角色），來源為 console。
- **變動總覽**：列出所有技能（包括已刪除的）的紀錄，由新到舊：時間、動作（新增／修改／刪除／復原／升級時的版本）、技能名稱（連到該技能的時間軸）、修改者與角色、來源；聊天來源另顯示 channel 類型、位置（LINE 群組名稱、LINE 1:1 或 Discord channel／thread）與觸發訊息摘錄。篩選是一般的 GET 表單，不需要 JavaScript；有下一頁或上一頁時顯示「較舊／較新的變動」。
- **時間軸**：列出該技能的所有紀錄（最多保留 200 筆），每筆有「查看變動」與「復原到這個版本」（`delete` 紀錄沒有復原按鈕）。上方比較兩版的名稱、描述與內容（伺服器端逐行 diff，沿用原本的 LCS 與大小上限）：預設比較最新一筆與它的前一筆；`?to=` 只指定一筆時與它的前一筆比較；`?from=&to=` 比較任兩筆。比較區也顯示較新那筆的修改者、來源與觸發訊息摘錄。
- **復原**：以該紀錄修改後的內容寫回技能，並新增一筆 `restore` 紀錄（註明復原自哪一筆），既有紀錄不變。技能已刪除時以原本的 id 重新建立，時間軸接續。完成後回到「技能」分頁並顯示確認訊息；目標是 `delete` 紀錄、已有同名技能（不分大小寫）或已達技能上限時，以 422 停在時間軸並顯示原因，兩邊的技能都不變。
- **「允許在聊天中修改技能」**：在「工具與權限」分頁（表單欄位 `chat_skill_edits`；DB 欄位仍是 `agents.skill_proposals_enabled`），任何成員都能切換；關閉後聊天中不提供技能的修改、歷史與復原工具，已生效的技能照常載入。
- **已移除**：技能提案清單與提案的核准、拒絕路由（舊網址回 404）、總覽待核准區塊中的技能提案。console 搜尋仍可找到「技能 - <Agent>」（別名包含歷史、復原）。
- **範圍**：其他 workspace 或其他 Agent 的技能、紀錄 id，或不屬於網址中技能的紀錄 id，一律回共用的 404 頁。所有寫入都是 POST，經過 CSRF、`Origin` 檢查與 console 寫入的 rate limit。
- **安全紀錄**：技能的新增、修改、刪除與復原都寫入安全紀錄（操作者、Agent、技能名稱、來源 console、client IP），不含描述與內容；安全紀錄頁的明細顯示來源（聊天時另有 channel 類型）。

### LINE 頁：群組的技能修改模式

LINE 頁（`GET /console/w/{ws}/line`，平台啟用 LINE 時才有）的群組清單，每個群組帶一個技能修改模式（line-group-skill-edit-mode）：

| 路由 | 用途 |
|---|---|
| `GET /console/w/{ws}/line/groups/{group}/skill-edits` | 切到「群組成員皆可」的確認頁 |
| `POST /console/w/{ws}/line/groups/{group}/skill-edits` | 表單欄位 `mode`（`owner_only`／`auto`）與 `confirm`；`auto` 必須帶 `confirm=1`，沒帶就導回確認頁；`owner_only` 直接生效 |

- **模式**：`owner_only`（預設，只有 LINE 身分屬於 owner 帳號的人能在該群組透過 Agent 修改技能）與 `auto`（群組中任何人，包括 LINE 身分不屬於任何帳號的人，都能讓 Agent 立即修改、刪除或復原技能）。群組列顯示模式 badge 與切換按鈕。
- **權限**：owner 與 admin 都能切換（沿用工作區的 guard）；群組不屬於此工作區時，GET 與 POST 都回共用的 404 頁，模式不變。POST 經過 CSRF、`Origin` 檢查與 rate limit。
- **確認頁**：說明群組中的任何人都能讓綁定的 Agent 立即修改、刪除、復原技能，且修改套用到該 Agent 的所有群組與對話；取消只是連結回 LINE 頁，不改變模式。
- **提示**：綁定的 Agent 關閉了「允許在聊天中修改技能」時，群組列註明目前不允許在聊天中修改技能；模式仍可切換。
- **安全紀錄**：每次切換寫入 `line_group_skill_edits_changed`（操作者、租戶、群組名稱、新模式、client IP）。
- **非成員修改者**：`auto` 群組中由非成員做的修改，在技能的變動總覽與時間軸以名稱顯示並標註「群組成員（非工作區成員）」（`skills-actor-guest`），角色欄位為空。

### Discord bot

每個 workspace 使用自己的 Discord bot。

- **登記 / 更換**：貼上 bot token 後，console 先向 Discord 驗證（`GET /users/@me` 必須是 bot 帳號，`GET /applications/@me` 取得 application ID 與 Message Content Intent flag），驗證通過才加密儲存。token 無效、格式不對、已在其他 workspace 登記（不透露是哪個）或 Discord 暫時無法連線，都在表單顯示對應錯誤，原本的 bot 不受影響。換成另一個 bot 時舊 bot 會下線，channel 綁定保留。
- **狀態**：已連線、連線中、token 無效（需要重新登記）、Message Content Intent 未開、未登記、停權。intent 未開時頁面顯示警示與「重新檢查」按鈕；開啟後按「重新檢查」會重新讀取 flag 並讓 bot 重新連線。
- **顯示內容**：bot 名稱、bot user ID、application ID、遮罩後的 token（只有後 4 碼）、最後連線時間、intent 狀態，以及邀請連結（scope `bot` + `applications.commands`，permissions `309237746752`：檢視頻道、傳送訊息、讀取訊息紀錄、附加檔案、建立公開討論串、在討論串傳送訊息）。
- **移除**：確認頁後刪除 token，bot 立即下線；Agent、排程與 channel 綁定保留，重新登記 bot 後恢復運作。
- 頁面底部有「Bot 沒有回覆？」排錯清單。

### Servers & roles

- **允許的 server**：bot 只回應清單中的 server，每個 workspace 最多 20 個。每列顯示 bot 是否在該 server（來自 bot 連線收到的 guild 清單）；bot 不在時提供預選該 server 的邀請連結。bot 已加入但尚未允許的 server 另列一區，可以一鍵允許。也可以輸入 server ID（17–20 位數字）手動加入。移除 server 走確認頁；該 server 的 channel 綁定保留。允許清單變更後 bot 會重新註冊 slash commands（約 1 分鐘內出現）。
- **管理 role**：workspace 成員本來就能在 Discord 執行管理指令（`/agent`、`/schedule`）；這裡可以再加入某個已允許 server 的 role ID，讓擁有該 role 的人也能執行。移除 role 不需確認。

### 用量

- 預設顯示本月（UTC）依 Agent 分列的呼叫次數、input / output token、cache 寫入 / 讀取與成本，依成本由高到低排序，最後一列為合計。token 數以縮寫顯示（滑鼠停留可看完整數字）。
- 平台憑證與 workspace 自帶 Key 的用量分成兩個表格（各自依 Agent 分列與合計）；自帶 Key 的表格只顯示呼叫數與 tokens、沒有成本（提示「請至 provider 網站查看費用」），`agentsd usage` 同樣。沒有自帶 Key 用量時只顯示平台表格。
- 訊息中的圖片以 input token 計費，已包含在 input / cache token 與成本中，沒有另外的欄位。
- 本月額外顯示額度條（**只計平台憑證的成本**）：已用金額 / 額度、剩餘金額與重置日期；用到 80% 顯示警告，用盡顯示紅色警示（與 overview 相同）。
- 可以選擇 workspace 建立以來的任何月份，或用「上個月 / 下個月」切換。過去月份只顯示該月總額與分列表格，不顯示額度（額度歷史不保存）。不存在的月份會改顯示本月並提示。
- 只會顯示本 workspace 的用量；數字直接來自 store 的彙總。已刪除的 Agent 以當時的 Agent ID 顯示。

### 模型 API Key

設定頁的「模型 API Key」區塊讓成員（owner 與 admin）為 Anthropic 與 OpenAI 各登記一把 workspace 自己的 Key（`tenant_model_keys`，以主金鑰加密）：

- 每個 provider 顯示未登記，或遮罩 hint（例如 `sk-proj-…ab12`）、登記者、登記時間與狀態（有效 / 失效需更換，失效時附原因）。執行中收到認證失敗或帳戶額度用盡會把 Key 標為失效，之後呼叫成功或更換 Key 即恢復。
- 登記與更換：貼上的 Key 先去除前後空白，再經 `ModelKeyValidator`（daemon 以 `agents_model::validate_key` 實作）向 provider 驗證；被拒絕或暫時無法驗證都回 422 並保留原有設定。欄位不回填。
- 移除走確認頁：列出將改用平台模型的 Agent（啟用中、模型屬於該家族）；確認後才移除。移除後這些 Agent 改用平台模型與 effort（Agent 存的設定保留），計入額度；OpenAI Key 移除後該家族的 Agent 變為不可用。
- 所有寫入都是通過 CSRF 的 POST（`POST /settings/model-keys/{anthropic|openai}` 與 `.../remove`）；其他 workspace 或未知 provider 回 404。完整 Key 不會出現在任何 HTML、redirect、flash 或日誌。

### 帳號

右上角帳號選單的「帳號」（`/console/account`）：

- **登入方式**：列出已綁定的 Discord 與 LINE（顯示名稱、綁定日期）。每個帳號最多綁定一個 Discord 與一個 LINE。
- **綁定**：按「綁定 Discord」或「綁定 LINE」，完成授權後該身分就屬於這個帳號。這個 Discord 或 LINE 已經用來登入**另一個帳號**時會被拒絕（平台不合併帳號；不小心註冊成兩個帳號時由營運者處理）。
- **解除**：帳號至少保留一種登入方式；解除 LINE 後，官方帳號不再回應你的一對一訊息。目前的登入不受影響。
- **私訊工作區**：顯示你的私訊（Discord 共用 bot 與 LINE 一對一）由哪個工作區回應；擁有多個工作區時到工作區清單頁選擇。

LINE 一對一要能使用，帳號必須綁定 LINE，而且 LINE Login 與官方帳號在同一個 LINE provider（見 `docs/line-setup.md`）。舊版的「LINE 連結碼」已移除。

### 營運區（平台營運者）

只有以 `agentsd operator grant --discord <id>` 開通、且已啟用兩步驟驗證的帳號，右上角帳號選單才會出現「營運」（`/console/ops`）：工作區列表（狀態、本月平台花費與額度、加購餘額）、邀請碼（產生與使用狀況）與加購（需要再輸入一次兩步驟驗證碼）。其他人開啟營運區的網址只會看到 404。營運者不會因此看到任何 workspace 的內容。詳見 [configuration.md](configuration.md) 的「平台營運者與 console 營運區」。

### 成員

成員以帳號識別，角色為 owner 或 admin。新增成員時輸入對方的 **Discord user ID**：已有帳號綁定這個 Discord 就加入該帳號，否則建立一個綁定它的帳號，對方第一次用 Discord 登入時就會進入。只用 LINE 的人目前無法被加為成員（之後的「成員邀請連結」會處理）。成員清單顯示名稱、Discord user ID（沒有綁定 Discord 時顯示「未綁定 Discord」）與 LINE 標記。

| 操作 | owner | admin |
|---|---|---|
| 查看成員清單 | ✓ | ✓（唯讀） |
| 新增成員（一律先是 admin） | ✓ | — |
| 變更角色（升為 owner / 降為 admin） | ✓ | — |
| 移除成員 | ✓ | — |
| 改 workspace 名稱 | ✓ | — |

- workspace 必須至少保留一個 owner：唯一的 owner 不能降級或移除自己。
- admin 不能自行退出（v1，`docs/console-ux.md` 未定義此功能）：送出移除自己的請求會得到與其他 owner 專屬操作相同的 403。
- 被移除的成員下一個請求就失去存取，不需要等 session 到期。

除了成員管理、改名與刪除 workspace 與安全紀錄，其餘頁面（Agent、bot、server、用量）owner 與 admin 權限相同。

### 安全紀錄

`GET /console/w/{ws}/security` 只限 owner：側欄在「設定」之後多一個「安全紀錄」入口，只對 owner 顯示；admin 直接開網址會得到與其他 owner 專屬頁面相同的 403（「只有 owner 可以執行」），頁面不含任何紀錄。

- 列出該 workspace 最近 200 筆安全事件（`security_events`，security-hardening D6、D7），由新到舊，不分頁。
- 每筆顯示時間（UTC，到秒）、事件種類（依語系翻譯）、操作者（Discord 顯示名稱；沒登入過 console 的 user 顯示 user ID；沒有操作者時顯示「—」）、對象與 client IP。對象是被操作的 Discord ID：bot 的 application ID、成員的 user ID、server 的 guild ID、管理 role 為 `guild_id/role_id`；Google 事件顯示 Agent ID，並附註 Google Drive 或 Google Calendar。成員新增與角色變更另附新角色。
- 只讀 `tenant_id` 等於該 workspace 的列：其他 workspace 的紀錄，以及沒有 workspace 的紀錄（登入、登入失敗、登出、invite 鎖定、未登入的 rate limit）都不會出現；營運者以 CLI 查詢那些紀錄。
- console 會寫入的事件：登入成功、登入失敗（原因為 state 無效、來自其他瀏覽器、過期或 Discord OAuth 錯誤）、登出、bot token 登記與移除、成員新增、移除與角色變更、server 允許與移除、管理 role 新增與移除、在 Google 服務分頁中斷 Google Drive／Calendar、invite 兌換被鎖定、技能的新增、修改、刪除與復原（不論在 console 或透過聊天；聊天來源沒有 client IP，改記 channel 類型）；升級前寫入的技能提案核准與拒絕紀錄仍可查詢，但不再產生；Google 連接則由 connector 的 OAuth callback 在憑證存好後寫入。只有變更實際成功才寫入（驗證失敗、權限不足、重複操作都不寫）。
- 寫入在背景進行，失敗只留 warning log，不影響原本的操作。紀錄只含識別碼與固定字彙，不含 bot token、OAuth code 與 token、session、CSRF token 或 cookie。

### 設定與刪除 workspace

設定頁顯示 workspace 名稱（owner 可改）、workspace ID（回報問題時使用）、建立日期，以及營運者設定的月度額度與同時對話數上限。

刪除 workspace 只限 owner：確認頁列出所有後果，必須輸入完整的 workspace 名稱（區分大小寫，前後空白忽略）。刪除時依序：

1. 標記為刪除中，所有頁面與新的執行立即視為不存在；
2. 取消進行中的執行並刪除所有 Agent 的工作目錄；
3. 在同一個 transaction 中刪除成員、bot token、server、role、Agent、綁定、排程、對話與 Drive 資料（用量紀錄保留給營運者對帳，不含對話內容）；
4. 發出 `Deleted` 事件，bot 隨即下線。

完成後回到 `/console`，並顯示「已刪除」訊息。

### 語系

console 提供英文、繁體中文、日文。未手動選擇時依瀏覽器的 `Accept-Language`（依權重，任何中文變體都對應繁體中文），都不支援時用英文。右上角的語系選單可以切換，選擇會存在 `lang` cookie（一年），優先於瀏覽器設定；登入前也能切換。

## 安全性設計

設計依據為 design D7、D12、D13。

### 登入（Discord OAuth 與 LINE Login）

以下規則兩種登入方式相同，LINE 另見本節最後。

- authorization code flow，Discord 的 scope 只有 `identify`。
- 開始登入時產生 256-bit 隨機 `state`，DB（`oauth_states`）只存 SHA-256，10 分鐘有效、只能用一次。
- `state` 綁定瀏覽器：登入頁發一個 pre-session cookie（`__Host-agents_pre`），`oauth_states` 存它的雜湊；回呼時必須是同一個瀏覽器。偽造、重放、過期或來自其他瀏覽器的回呼一律拒絕並要求重新登入，且該 `state` 在第一次嘗試時就被刪除。
- 換得的 Discord access token 只用來呼叫一次 `GET /users/@me`，之後立即丟棄，不寫入 DB 或日誌。
- authorize URL 帶 `prompt=none`：使用者已授權過本 app 時 Discord 直接導回，不再顯示同意畫面；第一次登入仍會顯示同意畫面。
- 回呼網址的 `code`、`state` 不會出現在任何回應中：`/console/auth/*` 頁面上的語系切換一律返回登入頁，而不是當前網址。
- **LINE Login**（OpenID Connect）：authorize 帶 scope `openid profile` 與一次性的 `nonce`（由 `state` 推導，DB 只存雜湊）；回呼後以 code 換得 ID token，交給 LINE 的 verify 端點驗證，平台再檢查 `aud` 是本平台的 LINE Login channel、`iss` 是 `https://access.line.me`、`nonce` 相符。access token 與 ID token 都不保存。啟用共用 OA 時帶 `bot_prompt=normal`，同意畫面上可以順便加官方帳號好友。
- **綁定**（帳號頁）走同一組 callback，但 `state` 綁定**目前的 session**，而不是 pre-session cookie；其他 session 或過期的綁定回呼一律拒絕。
- CSP 的 `form-action` 在設定 `[line_login]` 時加入 `https://access.line.me`。

### Session

- 伺服器端 session：cookie `__Host-agents_session`，屬性 `HttpOnly; Secure; SameSite=Lax; Path=/`。
- cookie 值是 256-bit 隨機值；DB（`web_sessions`）只存其 SHA-256。
- 每個 session 的 CSRF token 以明文存在同一列：它必須嵌入表單、與送回的值比對，且單獨取得它並不能冒用 session（還需要 session cookie），因此不雜湊。
- 閒置 12 小時、絕對 7 天到期；到期的紀錄在下次使用時刪除，cookie 同時清除。
- 每次登入都產生新的 session id；登出刪除 DB 紀錄，舊 cookie 立即失效。

### 跨站請求防護

所有非 GET 請求在進入 handler 前由同一個 middleware 檢查，任何一項失敗都回 400「表單已過期」頁，不產生變更：

1. `Origin` 必須等於 `public_url` 的 origin（沒有 `Origin` 時改看 `Referer`，其 scheme、host、port 必須完全相同，不接受 userinfo 或相似網域；兩者都沒有就拒絕）。
2. body 必須是 `application/x-www-form-urlencoded`。
3. 表單的 `csrf` 欄位以常數時間比對：已登入時比對 session 的 CSRF token；登入前（登入按鈕、語系切換）比對由 pre-session cookie 衍生的 token。

會改變狀態的路由只接受 POST，成功後 303 redirect（PRG），結果以只顯示一次的 flash 訊息呈現；驗證錯誤回 422 並保留輸入（邀請碼與 token 等祕密不回填）。

### 權限

- 每個 `/console/w/{workspace}/...` 請求都重新查詢成員資格與角色，不在 session 中快取。
- 不屬於自己的 workspace、不存在的 workspace 與格式錯誤的 ID 都回同一個 404 頁面，不洩漏是否存在。
- 自己 workspace 內權限不足（admin 嘗試 owner 操作）回 403 並顯示「只有 owner 可以執行」，不產生變更。
- 停權中的 workspace：所有頁面只顯示停權頁（POST 回 409）。
- 營運區（`/console/ops/...`）每個請求都重新檢查營運者身分與兩步驟驗證，不符合時回與不存在的頁面相同的 404；加購另外要求重新輸入兩步驟驗證碼。

### 其他

- 回應帶 `Content-Security-Policy`（不允許 script、`frame-ancestors 'none'`）、`X-Frame-Options: DENY`、`Referrer-Policy: same-origin`、`Cache-Control: no-store`。
- 模板由 askama 在編譯期檢查並預設轉義；翻譯字串一律當純文字。
- 日誌只記錄 user ID、workspace ID 等識別碼，不記錄 token、邀請碼、session id、CSRF token、OAuth code 或 client secret。
- 安全相關操作另外寫入 `security_events`（見「安全紀錄」），同樣只含識別碼與 client IP；測試以全文掃描確認紀錄中找不到測試用的 bot token、OAuth code、session cookie 與 CSRF token。

### Bot token

- token 只出現在登記表單的 POST body：交給登記服務向 Discord 驗證後，以主金鑰加密存入 DB。
- 任何頁面都只顯示遮罩後的形式（後 4 碼）；驗證失敗時不回填欄位，錯誤訊息與 flash 不含 token，也不寫入日誌。測試會檢查登記前後所有頁面與日誌都不含 token。

### 模型 API Key

- Key 只出現在登記表單的 POST body：驗證通過後加密存入 DB，頁面只顯示 hint。驗證失敗時不回填；驗證原因文字會先移除 Key 本身；日誌只記 workspace 與 provider。HTTP 測試檢查所有回應的 body 與 header 都不含完整 Key。

### 破壞性操作

- 刪除 Agent 要輸入 Agent ID、刪除 workspace 要輸入 workspace 名稱，比對在伺服器端進行，不符回 422 且不產生變更；不依賴 JavaScript。
- 移除 bot、移除 server、移除成員走確認頁；所有變更都只接受通過 CSRF 檢查的 POST。
- 跨 workspace 的資源（例如另一個 workspace 的 Agent ID）一律以 404 回應，與不存在相同。

## 給整合者

`agents_web::console::router(ConsoleDeps)` 回傳所有 `/console` 路由，以 `PublicRouter::merge` 掛上。`ConsoleDeps` 注入：

- store、`public_url`、Discord OAuth 設定、`support_url`、`[tenants]` 預設值與資源上限、時鐘；
- `models`：模型目錄（id、家族），用 `agentsd::app::console_models(&config)` 產生；平台模型與 effort 另外提供，每個請求再依 workspace 的 Key 算出可選模型與實際使用的模型；
- `master_key`：加密 workspace Key 的平台主金鑰；`key_validator`：`ModelKeyValidator`（agentsd 的 `ModelKeyChecker`）；
- `gdrive_enabled`：是否設定了 `[google]`；
- `directory`：daemon 共用的 `AgentDirectory`（必須是 runner 使用的同一個實例，console 的變更才會立即生效）；
- bot 狀態來源（`BotSupervisor` 已實作 `BotStatusSource`）與 bot 登記服務（`BotRegistrar` 已實作 `BotRegistration`）；
- 事件出口 `TenantEventSink`，接收 `ConsoleEvent`：`Tenant(TenantEvent::BotChanged | Deleted | AgentChanged)` 與 `GuildsChanged`。daemon 應在同一個進程內把它們轉給 `BotSupervisor`（`BotChanged`、`Deleted`、`GuildsChanged`）與 runner（`Deleted`、`AgentChanged`）。`StoreEventSink` 是跨進程的備案：寫入 `tenant_events`（`GuildsChanged` 以 `bot_changed` 記錄；`Deleted` 已由刪除的 transaction 記錄；`AgentChanged` 不記錄，因為寫入已經過共用的 `AgentDirectory`）。

`agentsd run` 就是這樣組裝的（`agentsd::app::assemble`）：`directory` 與 runner、排程器共用同一個實例；事件出口是 daemon 的 `TenantEventHub`，它在同一個進程內轉給 `BotSupervisor` 與 runner，並每 2 秒輪詢 `tenant_events`（營運者 CLI 的變更）；`models` 由模型目錄與 `[model_provider] model` / `effort` 產生，`gdrive_enabled` 取決於是否有 `[google]`。沒有 `[console]` 時 console 不掛載。

這個組裝有幾個刻意的限制：

- **console 只在 daemon 進程內執行。** Agent 的新增、編輯與刪除不寫入 `tenant_events`，只靠共用的 `AgentDirectory` 立即生效；若在 daemon 以外的進程跑 console，daemon 要重啟才會看到 Agent 的變更。
- **`tenant_events` 不會被刪除。** 這張表沒有對 `tenants` 的 foreign key，刪除租戶時也不清除，所以租戶在 daemon 輪詢前就被刪除，`deleted` 事件仍會被讀到。daemon 記住最後處理的事件 `id`，每個事件只處理一次。
- **排程器讀不到租戶狀態時不觸發（fail closed）。** 資料庫讀取失敗視為租戶停權：不觸發、不寫執行紀錄，排程維持到期狀態，下一輪檢查再試（恢復後依補執行規則處理），並記一筆 WARNING（只含租戶 id 與錯誤）。
