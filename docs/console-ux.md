# Console UX 設計

> 對應 `openspec/changes/archive/2026-11-02-multi-tenancy` task 7.0。本文件定義租戶自助 Web console 的資訊架構、上手流程、各頁規格與狀態，供 7.1–7.7 實作與 7.8 審查對照。
>
> - 文案：`docs/console-ux/locales/<lang>/console.ftl`（`en`、`zh-Hant`、`ja`，key 集合相同）。實作時整份搬到 `crates/web/locales/`。
> - Mockup：`docs/console-ux/mockup/index.html`（直接用瀏覽器開啟，不需網路）。頁面由 `docs/console-ux/gen_mockup.py` 從 `.ftl` 產生（`python3 docs/console-ux/gen_mockup.py`），所以 mockup 中的文字就是文案檔的內容；`console.css` 為手寫。
> - 改版（`openspec/changes/console-visual-redesign`，2026-11）：視覺方向以 `docs/console-ux/redesign/`（`index.html` 為入口）為準，取代 `docs/console-ux/mockup/` 的視覺部分。舊 mockup 保留作為各頁狀態與文案的參考。
> - 本文件中的 `key-name` 指 `.ftl` 的 message id。

## 1. 目標與限制

### 目標

1. **第一次就能設定完成**：從登入到在 Discord 收到 Agent 第一則回覆，不需要讀其他文件。console 本身就是設定說明書。
2. **出錯時告訴人下一步**：每個失敗狀態都寫出「發生什麼」與「現在該做什麼」，不只顯示錯誤碼。
3. **日常操作快**：改 Agent 指示、換模型、看用量，從 overview 一到兩次點擊可達。
4. **安全的破壞性操作**：刪除一律走確認頁，刪除租戶要輸入名稱。

### 技術限制（D7、D12）

- 伺服器端渲染（askama），原生 `<form>`；**所有狀態變更都是 POST**，成功後一律 303 redirect（PRG），結果用 flash 訊息顯示。
- 不需要 JavaScript 即可完成所有操作。唯一的漸進增強：送出按鈕在送出後改為停用（見 §8.4），沒有 JS 時照常運作。
- 不使用 inline `confirm()`：破壞性操作走**獨立確認頁**（無 JS、可讀、可用螢幕閱讀器），而不是 D7 原寫的 inline JS 對話框。這是本設計的調整，見 §11。
- 無前端建置、無 CDN；一份共用 CSS，設計 token 用 CSS custom properties。唯一的 web font 是自行 host 的 Bricolage Grotesque（Latin 子集、可變字重，用於 wordmark、標題與數字），由 `/console/static/fonts/bricolage-grotesque.woff2` 提供，CSP 只加 `font-src 'self'`。CJK 一律使用系統字型。
- CSS 連結帶版本參數 `console.css?v={version}`，部署後不會讓新頁面配到快取的舊 CSS。
- 手機寬度（360px）可用；無橫向捲動（寬表格在自己的容器內捲動）。
- 無障礙：每個欄位有 `<label>`、錯誤用 `aria-describedby` 關聯、可見的 focus ring、文字對比 ≥ 4.5:1、`prefers-color-scheme` 深淺色、`prefers-reduced-motion`。
- 三語：版面要容忍字串變長（英文通常最長，日文的片假名詞也長）。按鈕允許換行，不固定寬度；表格欄名可換行。

## 2. 用詞

使用者看到的字與內部名詞不同，文案一律用左欄：

| 介面用詞（en / zh-Hant / ja） | 內部名詞 | 理由 |
|---|---|---|
| Workspace / 工作區 / ワークスペース | tenant | 「租戶」對使用者是陌生的技術詞 |
| Server / 伺服器 / サーバー | guild | Discord 介面本身稱 server；ID 欄位提示寫「server ID（guild ID）」 |
| Agent ID / Agent ID / エージェント ID | slug | 與 `/agent bind agent:<id>` 一致 |
| Bot token | bot token | 與 Developer Portal 一致，不翻譯 |
| Owner / Admin | owner / admin | zh-Hant：擁有者 / 管理員；ja：オーナー / 管理者 |
| Usage / 用量 / 使用量 | model_usage | |
| Monthly limit / 每月額度 / 月間上限 | quota | |

產品名稱用 Fluent term `-product-name`（目前為 `oh my agent`，全小寫），之後換名只改一處。

## 3. Personas

### P1：Mei — 第一次設定的 owner

- 小團隊的技術負責人，從營運者拿到邀請碼。會用 Discord，**沒建立過 Discord bot**。
- 目標：今天下午讓團隊在 Discord 用上一個寫作 Agent。
- 痛點：Developer Portal 選項多、不知道要開哪個 intent、bot 加進伺服器後沒反應不知道為什麼。
- 設計回應：上手清單（§5）、每一步的 Portal 操作截點文字、自動產生的邀請網址、bot 狀態與 intent 偵測、「bot 沒回應」排錯清單。

### P2：Ken — 日常維護的 admin

- 被 owner 加入的成員，每週調整 Agent 指示、偶爾新增 Agent、月底看用量。
- 目標：快速找到 Agent、改完就生效、知道本月還剩多少額度。
- 設計回應：overview 的直接連結、Agent 列表顯示狀態徽章、儲存後 flash 確認「已生效於之後的對話」、用量頁額度條。
- 權限差異：不能管理成員、不能刪除工作區（看得到但無操作，並說明原因）。

### 次要：營運者

只用 CLI（D8），console 中不出現營運者介面。但 console 的文案需要指引租戶「聯絡平台營運者」（額度、停權），聯絡方式見 §12 open question。

## 4. 資訊架構與 URL

所有路徑在 `/console` 之下。`{ws}` 為 tenant UUID；`{agent}` 為 Agent ID（slug）。不屬於該使用者的 `{ws}` 一律 404（D7）。

### 4.1 全域（未進入工作區）

| 方法 | 路徑 | 頁面 / 動作 | 備註 |
|---|---|---|---|
| GET | `/console` | 依狀態 redirect | 未登入 → `/console/login`；1 個工作區 → `/console/w/{ws}`；0 個 → `/console/workspaces/new`；多個 → `/console/workspaces` |
| GET | `/console/login` | 登入頁 | 顯示 `?reason=expired|signed-out|denied` 對應訊息 |
| POST | `/console/auth/discord` | 開始 OAuth | 建立 `oauth_states`、設定 pre-session cookie，303 到 Discord。帶 pre-session CSRF token |
| GET | `/console/auth/callback` | OAuth 回呼 | 成功 303 到 `/console`；state 無效 → 登入頁顯示 `auth-error-state` |
| POST | `/console/logout` | 登出 | 303 到 `/console/login?reason=signed-out` |
| POST | `/console/lang` | 切換語系 | 欄位 `lang`、`next`（只接受 `/console` 開頭的相對路徑）。登入前也可用 |
| GET | `/console/workspaces` | 工作區清單 | |
| GET | `/console/workspaces/new` | 輸入邀請碼建立工作區 | |
| POST | `/console/workspaces` | 兌換邀請碼並建立 | 成功 303 到 `/console/w/{ws}/setup` |
| POST | `/console/workspaces/dm` | 設定私訊工作區（§7.2） | 欄位 `workspace`；只接受自己擔任 owner 的 `shared` 模式工作區 |
| GET | `/console/discord/install/callback` | 一鍵安裝的 OAuth 回呼（§7.9） | 成功或拒絕都 303 到 `/console/w/{ws}/servers` 並帶 flash；state 無效 → 400 |

### 4.2 工作區內

| 方法 | 路徑 | 頁面 / 動作 | owner | admin |
|---|---|---|---|---|
| GET | `/console/w/{ws}` | Overview | ✓ | ✓ |
| GET | `/console/w/{ws}/setup` | 上手指南（逐步） | ✓ | ✓ |
| GET | `/console/w/{ws}/agents` | Agent 列表 | ✓ | ✓ |
| GET | `/console/w/{ws}/agents/new` | 建立 Agent（精簡表單，§7.6） | ✓ | ✓ |
| POST | `/console/w/{ws}/agents` | 建立 | ✓ | ✓ |
| GET | `/console/w/{ws}/agents/{agent}` | Agent 頁「設定」分頁 | ✓ | ✓ |
| GET | `/console/w/{ws}/agents/{agent}/tools` | Agent 頁「工具與權限」分頁 | ✓ | ✓ |
| GET | `/console/w/{ws}/agents/{agent}/schedules` | Agent 頁「排程」分頁（POST 為新增排程） | ✓ | ✓ |
| GET | `/console/w/{ws}/agents/{agent}/advanced` | Agent 頁「進階」分頁 | ✓ | ✓ |
| POST | `/console/w/{ws}/agents/{agent}` | 儲存（`section` 指定分頁時只改該分頁的欄位） | ✓ | ✓ |
| POST | `/console/w/{ws}/agents/{agent}/disable` 、`/enable` | 停用 / 啟用 | ✓ | ✓ |
| GET | `/console/w/{ws}/agents/{agent}/delete` | 刪除確認頁 | ✓ | ✓ |
| POST | `/console/w/{ws}/agents/{agent}/delete` | 刪除 | ✓ | ✓ |
| GET | `/console/w/{ws}/bot` | Discord bot | ✓ | ✓ |
| POST | `/console/w/{ws}/bot` | 登記 / 更換 token | ✓ | ✓ |
| POST | `/console/w/{ws}/bot/recheck` | 重新檢查 intent 與狀態 | ✓ | ✓ |
| GET / POST | `/console/w/{ws}/bot/remove` | 移除 bot（確認頁 / 執行） | ✓ | ✓ |
| GET | `/console/w/{ws}/servers` | 伺服器與管理 role | ✓ | ✓ |
| POST | `/console/w/{ws}/servers` | 加入允許的伺服器（`shared` 模式回 400） | ✓ | ✓ |
| GET / POST | `/console/w/{ws}/servers/{guild}/remove` | 移除允許的伺服器；`shared` 模式為釋放已認領的伺服器（確認頁 / 執行） | ✓ | ✓ |
| GET | `/console/w/{ws}/discord/install` | 一鍵加入 Discord（`shared` 模式；導向 Discord 授權頁，§7.9） | ✓ | ✓ |
| POST | `/console/w/{ws}/roles` | 加入管理 role | ✓ | ✓ |
| POST | `/console/w/{ws}/roles/{role}/remove` | 移除管理 role（低風險，無確認頁） | ✓ | ✓ |
| GET | `/console/w/{ws}/usage?month=YYYY-MM` | 用量 | ✓ | ✓ |
| GET | `/console/w/{ws}/line` | LINE（平台啟用 `[line]` 時；否則 404，§7.16） | ✓ | ✓ |
| POST | `/console/w/{ws}/line/claim-code` | 產生群組認領碼（只顯示在這次回應） | ✓ | ✓ |
| POST | `/console/w/{ws}/line/keyword` | 設定群組觸發關鍵字；空白 = 恢復預設 `oma` | ✓ | ✓ |
| GET | `/console/w/{ws}/line/groups.json` | 已認領群組數 `{"count":n}`（輪詢用） | ✓ | ✓ |
| POST | `/console/w/{ws}/line/groups/{group}/agent` | 綁定 / 更換 / 解除群組的 Agent | ✓ | ✓ |
| GET / POST | `/console/w/{ws}/line/groups/{group}/release` | 釋放群組（確認頁 / 執行） | ✓ | ✓ |
| GET / POST | `/console/w/{ws}/line/groups/{group}/skill-edits` | 群組技能修改模式（切到 `auto` 的確認頁 / 設定；`auto` 需 `confirm=1`） | ✓ | ✓ |
| GET | `/console/account` | 帳號頁：登入方式、綁定與解除、私訊工作區（console-line-login；不屬於任何工作區） | — | — |
| POST | `/console/account/bind/{discord,line}` | 開始綁定另一種登入方式 | — | — |
| POST | `/console/account/unbind` | 解除一種登入方式（至少保留一種） | — | — |
| GET | `/console/w/{ws}/members` | 成員 | ✓（可操作） | ✓（唯讀） |
| POST | `/console/w/{ws}/members` | 新增 admin | ✓ | 403→顯示錯誤 |
| POST | `/console/w/{ws}/members/{user}/role` | 變更角色 | ✓ | — |
| GET / POST | `/console/w/{ws}/members/{user}/remove` | 移除成員（確認頁 / 執行） | ✓ | — |
| GET | `/console/w/{ws}/settings` | 工作區設定 | ✓（可改名、刪除） | ✓（唯讀） |
| POST | `/console/w/{ws}/settings` | 改名 | ✓ | — |
| GET / POST | `/console/w/{ws}/delete` | 刪除工作區（輸入名稱確認） | ✓ | — |
| GET | `/console/w/{ws}/chat` | Chat：Agent 與 Session 清單（console-webchat） | ✓ | ✓ |
| GET | `/console/w/{ws}/chat/dm/{agent}` | 與 Agent 的私訊（第一次開啟時建立，只有本人可見） | ✓ | ✓ |
| POST | `/console/w/{ws}/chat/dm/{agent}/new` | 私訊開始新對話 | ✓ | ✓ |
| GET / POST | `/console/w/{ws}/chat/sessions/new`、`/console/w/{ws}/chat/sessions` | 建立 session（名稱、綁定的 Agent） | ✓ | ✓ |
| GET | `/console/w/{ws}/chat/s/{id}` | Session | ✓ | ✓ |
| POST | `/console/w/{ws}/chat/s/{id}/rename` | Session 改名（Agent 不可更換） | ✓ | ✓ |
| GET / POST | `/console/w/{ws}/chat/s/{id}/delete` | 刪除 session（確認頁 / 執行） | ✓ | 建立者 |
| POST | `/console/w/{ws}/chat/t/{thread}/messages` | 發言（`js=1` 時回 202 JSON，否則 303） | ✓ | ✓ |
| GET | `/console/w/{ws}/chat/t/{thread}/events` | 即時更新（SSE；`Last-Event-ID` 或 `?after=` 續接） | ✓ | ✓ |

**admin 嘗試 owner 動作**：admin 根本看不到這些按鈕；若直接 POST，回 403 並渲染該頁、顯示 `common-error-owner-only`，不產生變更。（D7 的 404 規則只適用於「不屬於自己的工作區」；自己工作區內的權限不足用 403，因為資源存在對他不是祕密。）

**停權中的工作區**：所有 `/console/w/{ws}/*` GET 一律渲染停權頁（§7.14），所有 POST 回 409 並顯示同一頁。

### 4.3 導覽

```
┌───────────────┬──────────────────────────────────────────────┐
│ oh my agent   │  <h1>頁面標題</h1>              [主要按鈕]      │
│ [Acme Studio ▾]│  flash / 警示 banner                          │
│  Owner        │  內容                                          │
│ ▌Overview     │                                               │
│  Setup  3/6   │                                               │
│  Agents     2 │                                               │
│  Discord bot ●│                                               │
│  Servers      │                                               │
│  Usage        │                                               │
│ ───────────── │                                               │
│  Members      │                                               │
│  Settings     │                                               │
│               │                                               │
│ (MO) Mei    ▾ │  ← 帳號選單：語系切換、登出                      │
└───────────────┴──────────────────────────────────────────────┘
```

- **側欄**（桌機 ≥ 900px，左側固定）由上而下：wordmark（連到 `/console`）、工作區切換器、主要導覽、分隔線、成員與設定，底部是帳號選單。沒有頂部 header。
  - 工作區切換器：`<details>` 下拉，摘要顯示工作區名稱與自己的角色，展開後列出所有工作區與「建立新工作區」。
  - 帳號選單：`<details>`，顯示頭像縮寫與顯示名稱；展開後是 Discord 顯示名稱與 user id、語系切換（POST form、三個 `<button name="lang">`，按鈕文字為各語言自稱並加 `lang` 屬性）與登出按鈕（POST form）。
  - 目前頁面用 `aria-current="page"`，並以主色的左側標記與淺底標示。
  - 「LINE」項目（`nav-line`，在 Servers 之後）只在平台啟用共用 LINE 官方帳號時出現。
- 「Setup」項目只在上手未完成時出現，並顯示 `3/6`；「Agents」旁的金盞黃數字是待核准提案數；「Discord bot」旁的小圓點是 bot 狀態色（有 `visually-hidden` 狀態文字）。
- **手機**（< 900px）：側欄改為頂部列，第一行是 wordmark 與帳號選單（只顯示頭像），第二行是工作區切換器，第三行是導覽（在自己的容器內橫向捲動，整頁不捲動）。語系與登出都在帳號選單內，手機上仍可使用。
- **沒有工作區的頁面**（登入、工作區清單、建立工作區、邀請、錯誤頁）：置中版面，上方是精簡列（wordmark、語系選單，登入後才有帳號選單）。
- **Skip link**：每頁第一個可聚焦元素是「跳到主要內容」。
- **頁尾**：版本、說明文件連結（`docs/console.md`，7.9）。

## 5. 上手流程（first-run）

### 5.1 完整流程

```
① Discord 登入 ─▶ ② 輸入邀請碼建立工作區 ─▶ /setup
                                                │
   ③ 在 Developer Portal 建立 application 與 bot ┐
   ④ 開啟 Message Content Intent                  ├─ setup 頁的說明（console 無法偵測 ③）
   ⑤ 複製 token、貼到 console                    ┘ ─▶ 驗證 token（GET /users/@me、/applications/@me）
                                                │
   ⑥ 開啟 console 產生的邀請網址、把 bot 加進伺服器 ─▶ bot 收到 GUILD_CREATE
   ⑦ 在 console 允許該伺服器（一鍵，或手動貼 ID）  ─▶ 註冊 slash commands
   ⑧ 建立第一個 Agent
   ⑨ 在 Discord 的 channel 執行 /agent bind agent:<id> ─▶ 綁定出現
   ⑩ 在該 channel 提及 bot 發問 ─▶ 完成
```

① 與 ② 在工作區存在前就完成，不列入清單。③–⑨ 對應清單的 6 項。

### 5.2 上手清單（Setup checklist）

清單依工作區的 **bot 模式**（shared-discord-bot D9）列出 3 項或 6 項：平台啟用共用 bot、且工作區沒有登記自己的 bot（`shared` 模式）時為下方「`shared` 模式」的 3 項；其他情況（`own` 模式，或平台沒有共用 bot）為下表的 6 項。側欄的進度徽章（`nav-setup-progress`）的分母跟著項目數。

**`shared` 模式（3 項）**

| # | key | 項目 | 完成條件（資料來源） | 未完成時的動作連結 |
|---|---|---|---|---|
| 1 | `setup-step-join` | 把 bot 加入 Discord | 工作區至少認領一個伺服器（`shared_guild_claims`） | `/discord/install`（按鈕 `setup-step-join-action`，直接開始一鍵安裝） |
| 2 | `setup-step-agent` | 建立第一個 Agent | 至少一個 Agent | `/agents/new?from=setup` |
| 3 | `setup-step-bind` | 在 Discord 綁定 channel | 至少一筆 binding | `/setup#bind`（說明） |

- 共用 bot 名額已滿（認領總數 ≥ `[shared_bot] max_guilds`）且工作區尚未認領任何伺服器：第 1 項標示 `!`、狀態 `setup-status-full`，按鈕 `setup-step-join-full-action` 連到 `/setup?mode=own`（自帶 bot 的 6 項說明與 token 表單）。已認領伺服器的工作區不受名額影響。
- `/setup` 頁（`setup_shared.html`）三個區段：`#join`（說明 + **加入 Discord** 按鈕；已加入時列出伺服器；名額滿時說明並連到 `?mode=own`）、`#agent`、`#bind`。頁尾連到 `?mode=own`（改用自己的 bot）。不出現 bot token 與 Message Content Intent 的步驟。
- 一鍵安裝成功後：清單尚未完成時回到 `/setup`（flash 顯示已加入的伺服器），已完成時回到 `/servers`。
- **即時更新**：清單未完成時，`/setup` 頁載入 `static/setup.js`，每 5 秒以 `GET /setup/progress`（JSON `{"done":n,"total":m}`，`Cache-Control: no-store`）檢查進度，完成數改變就重新載入頁面；分頁在背景時暫停、30 分鐘後停止，全部完成後不再載入腳本。例如在 Discord 執行 `/agent bind` 後，第 3 項數秒內自動變為完成。`own` 模式工作區的 `/setup` 也一樣；`shared` 工作區的 `?mode=own` 說明頁不輪詢（項目不同）。

**`own` 模式（6 項）**

overview 頁頂端的卡片與 `/setup` 頁都顯示同一份清單，**直到全部完成**。每一項的完成狀態都由伺服器端資料推導，不由使用者手動勾選，所以不會「勾了但其實沒做」。

| # | key | 項目 | 完成條件（資料來源） | 未完成時的動作連結 |
|---|---|---|---|---|
| 1 | `setup-step-token` | 登記 bot token | `tenant_bots` 有紀錄且 status ≠ `invalid` | `/bot` |
| 2 | `setup-step-intent` | 開啟 Message Content Intent | 登記 / 重新檢查時 application flags 含 `GATEWAY_MESSAGE_CONTENT` 或 `GATEWAY_MESSAGE_CONTENT_LIMITED`，且連線未以 4014 關閉 | `/bot#intent` |
| 3 | `setup-step-invite` | 把 bot 加進伺服器 | bot 目前至少在一個伺服器（gateway guild cache） | `/bot#invite` |
| 4 | `setup-step-allow` | 允許該伺服器 | 至少一個允許的伺服器，且 bot 在其中 | `/servers` |
| 5 | `setup-step-agent` | 建立第一個 Agent | 至少一個 Agent | `/agents/new` |
| 6 | `setup-step-bind` | 在 Discord 綁定 channel | 至少一筆 binding | `/setup#bind`（說明） |

- 呈現：`<ol>`，每項有狀態圖示（✓ 完成 / 數字 待辦 / ! 有問題）+ 文字狀態（`setup-status-done` 等，螢幕閱讀器可讀）。**第一個未完成的項目**展開並顯示主要按鈕，其他未完成項目收合為一行。
- 進度：`setup-progress = { $done } / { $total } 完成`，並用 `<progress>` 呈現。
- 順序不強制：項目 5 可以先做。清單只建議順序。
- 全部完成：overview 顯示一次性的成功 banner `setup-complete-title`「設定完成，到 Discord 提及 bot 試試看」，之後清單卡片與側欄的 Setup 項目消失。`/setup` 頁仍可直接開啟（給之後重看說明）。
- 已完成的項目之後**退化**（例如 token 被撤銷）：清單重新出現，該項標示 `!`，並在 overview 顯示對應警示。

**LINE 路徑**（line-shared-oa，平台啟用 `[line]` 時）

清單下方另列 LINE 的 3 項（`setup-line-title`「或使用 LINE」）；**Discord 路徑或 LINE 路徑任一完成，就視為設定完成**（只用 LINE 的工作區不需要加入 Discord）。

| # | key | 項目 | 完成條件 | 動作連結 |
|---|---|---|---|---|
| 1 | `setup-step-line-claim` | 加入 LINE 群組 | 工作區至少認領一個群組（`line_group_claims`） | `/line#claim` |
| 2 | `setup-step-agent` | 建立第一個 Agent | 至少一個 Agent | `/agents/new?from=setup` |
| 3 | `setup-step-line-bind` | 將群組連接到 Agent | 至少一個已認領的群組有 `line` binding | `/line#groups` |

- Discord 路徑的「綁定 channel」只計算 Discord 的 binding，不計 `line` binding。
- 側欄進度徽章與 `<progress>` 仍是 Discord 路徑的數字；`/setup/progress` 的 `done` / `total` 是兩條路徑的合計，所以 LINE 這邊的步驟完成時 `/setup` 頁一樣會自動重新載入。

**工程依賴**（給 6.2 / 6.3）：清單第 2–4 項需要 `BotSupervisor` 對外提供 (a) application flags（登記時與 recheck 時抓 `GET /applications/@me`）、(b) bot 所在 guild 清單（id、name，從 gateway cache）、(c) 最近一次關閉碼。若 v1 不做 (b)，第 3、4 項退化為「已加入至少一個允許的伺服器」並移除「bot 是否在其中」的檢查。見 §12。

### 5.3 `/setup` 頁各步驟內容

`/setup` 是一頁式的逐步說明，每步一個 `<section id="…">`，標題前有清單編號與狀態。表單直接嵌在頁中（token、允許伺服器），不需跳頁；也有「到 Discord bot 頁」的連結給偏好分頁的人。

**Step 1 — 建立 Discord application 與 bot**（`#create`）

1. 開啟 Discord Developer Portal（外部連結 `https://discord.com/developers/applications`，`target="_blank" rel="noopener"`，旁註「在新分頁開啟」）。
2. 按 **New Application**，取名（這會是 bot 在 Discord 顯示的名字），同意條款。
3. 左側選 **Bot**。
4. 建議關閉 **Public Bot**，避免別人把你的 bot 加到他們的伺服器。

**Step 2 — 開啟 Message Content Intent**（`#intent`）

1. 同一個 **Bot** 頁，往下到 **Privileged Gateway Intents**。
2. 開啟 **Message Content Intent**，按 **Save Changes**。
3. 說明為什麼：沒有開啟時 bot 讀不到你提及它的訊息內容，Discord 也會拒絕 bot 連線。
4. 若已登記 token：顯示「重新檢查」按鈕（POST `/bot/recheck`）。

**Step 3 — 複製並貼上 bot token**（`#token`）

1. 在 **Bot** 頁按 **Reset Token**（可能需要 2FA），複製出現的 token。
2. 提醒：token 等同 bot 的密碼，只貼在這裡；不要貼到 Discord 或分享給別人。console 儲存後只會顯示遮罩。
3. 內嵌 token 表單（同 `/bot`，§7.6）。

**Step 4 — 把 bot 加進伺服器**（`#invite`）

- 未登記 token 時：此步驟顯示「先完成步驟 3」，不顯示網址（需要 application id）。
- 已登記：顯示 console 產生的邀請網址（唯讀 `<input>` + 「開啟邀請頁」按鈕連結）：

  ```
  https://discord.com/oauth2/authorize?client_id={application_id}&scope=bot+applications.commands&permissions=309237746752
  ```

  - scopes：`bot`、`applications.commands`
  - permissions `309237746752` = View Channels (1<<10) + Send Messages (1<<11) + Add Reactions (1<<6) + Read Message History (1<<16) + Attach Files (1<<15) + Create Public Threads (1<<35) + Send Messages in Threads (1<<38)。
  - Attach Files 在 `docs/discord-setup.md` 為選用；這裡**預設包含**，避免之後要回傳檔案時得重新邀請（之後補權限需要伺服器管理員再授權一次）。見 §12。
  - 頁面列出這些權限的人話說明（`setup-invite-perm-*`），讓伺服器管理員知道授權了什麼。
- 說明：需要有該伺服器的「管理伺服器」權限才能加入 bot；沒有時請伺服器管理員開啟這個網址。

**Step 5 — 允許伺服器**（`#allow`）

- 若 bot 已在某些未允許的伺服器：列出「bot 已在這些伺服器，但尚未允許」，每列一個「允許」按鈕（POST `/servers`，帶 `guild_id`）。這是主要路徑：一鍵完成，不用找 ID。
- 手動加入：server ID 欄位，提示如何開啟 Discord 開發者模式並右鍵「複製伺服器 ID」。
- 說明：允許後 console 會在該伺服器註冊 slash commands，通常 1 分鐘內出現。

**Step 6 — 建立第一個 Agent**（`#agent`）

- 按鈕到 `/agents/new?from=setup`；建立成功後若來自 setup，redirect 回 `/setup#bind` 而非 Agent 列表。

**Step 7 — 在 Discord 綁定 channel**（`#bind`）

1. 到要讓 Agent 回答的 text channel。
2. 輸入（附複製用的 `<code>` 區塊，帶入第一個 Agent 的 ID）：`/agent bind agent:writer`
3. 在 channel 中提及 bot 並發問，bot 會開一個 thread 回覆；在 thread 內繼續回覆不需再提及。
4. 說明：只有工作區成員或有管理 role 的人能執行 `/agent bind`。

頁面 Step 4–7 對應清單項目 3–6；Step 1 與 Step 3 都歸清單項目 1（Step 1 本身無法偵測），Step 2 對應清單項目 2。

### 5.4 失敗引導

每個情境定義：在哪裡出現、顯示什麼（key）、建議動作。

| 情境 | 偵測 | 出現位置 | 訊息（en 摘要） | 建議動作 |
|---|---|---|---|---|
| **Token 無效** | 登記時 `GET /users/@me` 401 | `/bot` 表單錯誤（422），原 bot 不變 | `bot-error-token-invalid`：Discord didn't accept this token. Copy it again from the Bot page in the Developer Portal — if you clicked Reset Token, the old one stopped working. | 回 Portal → Reset Token → 重貼 |
| **Token 被撤銷（已登記後）** | gateway 4004 → status `invalid` | overview 紅色 banner、`/bot` 狀態徽章 `Invalid token`、清單項目 1 退化 | `alert-bot-invalid`：Your bot is offline because Discord rejected its token. Paste a new token to reconnect. | 「更新 token」按鈕到 `/bot#token` |
| **格式明顯不對** | 送出前伺服器端檢查（空、含空白、長度 < 50） | 表單錯誤 | `bot-error-token-format`：This doesn't look like a bot token. Make sure you copied the token, not the application ID or public key. | 常見誤貼 application ID / public key |
| **Bot 已在別處登記** | bot user id UNIQUE 衝突 | `/bot` 表單錯誤 | `bot-error-token-taken`：This bot is already connected to another workspace. Use a different bot, or remove it from the other workspace first. 不透露哪個工作區 | 建另一個 application，或請另一個工作區先移除 |
| **Message Content Intent 未開** | 登記 / recheck 時 flags 缺少；或 gateway 4014 | 登記成功但 `/bot` 顯示黃色警示 + 狀態 `Intent disabled`；清單項目 2 未完成；overview banner | `alert-intent-missing`：Message Content Intent is off, so your bot can't read messages and won't reply. Turn it on in the Developer Portal, then select Check again. | 「重新檢查」按鈕；Portal 步驟連結 |
| **Bot 不回覆（綜合症狀）** | 使用者回報 | `/bot` 頁底部常駐「Bot 沒有回覆？」排錯清單（`<details>`） | 依序檢查：① 狀態是 Connected ② Message Content Intent 已開 ③ 伺服器在允許清單 ④ channel 已 `/agent bind` ⑤ 有提及 bot（或在 bot 開的 thread 內）⑥ Agent 已啟用、模型可用 ⑦ 本月額度未用盡 | 每項連到對應頁 |
| **Bot 不在允許的伺服器** | 允許清單中某伺服器不在 bot guild cache | `/servers` 該列徽章 `Bot not in server` + 該伺服器專用的邀請連結（含 `&guild_id=…&disable_guild_select=true`）；清單項目 3/4 | `servers-bot-missing`：The bot isn't in this server yet. Invite it, then come back. | 「邀請 bot 到此伺服器」 |
| **Bot 在未允許的伺服器** | guild cache 有、允許清單沒有 | `/servers` 「尚未允許」區塊 | `servers-unallowed-hint`：The bot will ignore this server until you allow it. | 「允許」按鈕 |
| **額度用盡** | 本月已用 ≥ 額度 | overview 與 `/usage` 紅色 banner；側欄 Usage 項目加 `!` | `alert-quota-exhausted`：You've used this month's limit of $50.00. Agents won't reply or run schedules until { $resetDate } (UTC). To raise the limit, contact your platform operator. | 聯絡營運者（§12） |
| **額度接近** | ≥ 80% | overview 與 `/usage` 黃色 banner | `alert-quota-warning` | 檢視用量 |
| **模型不可用** | Agent 的模型不在目錄或價格表 | Agent 列表徽章 `Model unavailable`、overview banner（列出受影響的 Agent 數）、編輯頁欄位錯誤（模型下拉預選「請選擇」並顯示原模型名） | `alert-model-unavailable`：{ $count } agent(s) use a model that's no longer available and won't reply. Choose another model. | 連到第一個受影響 Agent 的編輯頁 |
| **伺服器被移出允許清單後 bind** | Discord 端 | 不在 console | — | — |
| **工作區停權** | tenant status | 所有頁面 → 停權頁 | `suspended-body` | 聯絡營運者 |

Discord 端的 bot 回覆維持英文（proposal 不在範圍內），console 的排錯清單會引用這些英文句子，讓使用者能比對（例如「This channel isn't bound to an agent yet」）。

## 6. 共用元件與模式

### 6.1 狀態徽章

狀態 = 色點 + 文字，**不只靠顏色**。Agent、bot、排程、伺服器、Key 等「狀態」用 `status status--{tone}`（`ok`／`warn`／`bad`／`idle`，另有 `success`／`warning`／`danger`／`info`／`neutral` 別名），不加底色。填色的膠囊 `badge badge--{tone}` 只留給計數與角色標籤（待核准提案數、上手進度、Owner／Admin／You）。

**Bot 連線狀態**（`tenant_bots.status`）：

| 狀態 | key | tone | 何時 |
|---|---|---|---|
| Connected | `bot-status-connected` | success | gateway Ready |
| Connecting… | `bot-status-connecting` | info | 剛登記、重連中 |
| Invalid token | `bot-status-invalid` | danger | 4004 |
| Intent disabled | `bot-status-intent` | warning | 4014 或 flags 缺少（**新增狀態**，見 §12） |
| Not registered | `bot-status-none` | neutral | 無紀錄 |

spec 要求的三個狀態（已連線 / 連線失敗需重新登記 / 未登記）對應 Connected / Invalid token / Not registered；Connecting 與 Intent disabled 是本設計建議的補充。

**Agent 狀態**：Active（success）、Disabled（neutral）、Model unavailable（danger，優先於 Active）。
**伺服器**：Bot present（success）、Bot not in server（warning）。
**成員**：Owner（info）、Admin（neutral）、You（outline）、Not signed in yet（neutral，該 user id 尚未登入過、無顯示名稱）。

### 6.2 Flash 訊息（PRG）

- POST 成功 → 303 → 目標頁頂端顯示 flash（`role="status"`），只顯示一次（存在 session）。
- 失敗（驗證錯誤）→ 直接 422 渲染原表單，不 redirect，保留使用者輸入（token 欄位除外：不回填）。
- Flash key 一律 `*-flash-*`，例如 `agents-flash-created`、`bot-flash-registered`。

### 6.3 表單驗證

- 伺服器端驗證為準；HTML 屬性（`required`、`maxlength`、`pattern`、`inputmode="numeric"`）只是輔助。為了讓伺服器端的翻譯錯誤訊息一致呈現，**表單加 `novalidate`**，不依賴瀏覽器原生泡泡（其語言跟瀏覽器而非 console）。
- 錯誤摘要：表單上方 `<div role="alert" class="error-summary" tabindex="-1">`，標題 `common-error-summary`（「請修正以下 { $count } 個問題」），每個錯誤是連到欄位 `#field-id` 的連結。頁面載入後 focus 到摘要（`autofocus` 於摘要容器，無 JS）。
- 欄位：`<label for>`、提示文字 `<p id="x-hint">`、錯誤 `<p id="x-error" class="field-error">`，input 設 `aria-invalid="true" aria-describedby="x-hint x-error"`。
- 錯誤在程式中為 `(field, key, args)`，渲染時才翻譯（D12）。

### 6.4 確認頁（破壞性操作）

一個通用 askama 模板 `confirm.html`，參數：標題、後果清單、確認方式（按鈕 / 輸入文字）、POST 目標、取消連結。

| 操作 | 確認方式 | 說明 |
|---|---|---|
| 刪除 Agent | 輸入 Agent ID | 列出：綁定、排程、對話、Drive 授權、工作目錄會刪除；用量保留 |
| 刪除工作區 | 輸入工作區名稱（完全相符，區分大小寫，前後空白忽略） | owner 限定；列出全部後果；確認按鈕在輸入相符前仍可按，但伺服器端比對失敗回 422 `delete-error-mismatch`（不靠 JS 啟用按鈕） |
| 移除 bot | 按鈕 | bot 立即下線 |
| 移除允許的伺服器 | 按鈕 | bot 在該伺服器停止回應；綁定保留 |
| 移除成員 | 按鈕 | 對方立即失去存取 |
| 停用 Agent | 不需確認（可逆） | 直接 POST，flash 中提供「重新啟用」按鈕 |
| 更換 bot token | 不需確認頁，但表單旁說明「舊 bot 會下線」 | 已登記時按鈕文字為 `bot-replace-submit` |

確認按鈕用 danger 樣式，文字寫出動作本身（「刪除 Agent writer」），不寫「確定」。

### 6.5 空 / 錯誤 / 載入 / 成功狀態（通用）

- **空**：插圖不用，只用標題 + 一句說明 + 主要按鈕（`*-empty-*`）。
- **錯誤**：頁面級錯誤（500、Discord API 逾時）用 `alert--danger`，寫出可重試；404 用通用 404 頁（不區分「不存在」與「無權限」）。
- **載入**：SSR 沒有局部載入。會呼叫 Discord 的 POST（token 登記約 1–3 秒）以按鈕的 busy 狀態呈現（§8.4）。bot `Connecting…` 狀態時，`/bot` 頁加 `<meta http-equiv="refresh" content="5">`，頁面上寫明「此頁每 5 秒自動更新」，連上後停止。
- **成功**：flash。

## 7. 各頁規格

以下「欄位」表格中的長度與規則為伺服器端驗證；錯誤 key 列在欄位旁。

### 7.1 登入 `/console/login`

- 目的：以 Discord 登入。
- 內容：產品名、一句說明（`auth-intro`）、主要按鈕「使用 Discord 登入」（POST form）、權限說明「只會讀取你的 Discord 使用者名稱與 ID」（`auth-scope-note`）、語系切換器（右上）。
- 狀態訊息（`?reason=`）：`expired` → `auth-reason-expired`；`signed-out` → `auth-reason-signed-out`；`denied`（使用者在 Discord 按取消）→ `auth-reason-denied`；state 無效 → `auth-error-state`（「登入連結已失效，請重新登入」）。
- 已登入者開啟 → redirect `/console`。

### 7.2 工作區清單 `/console/workspaces`

- 目的：多工作區使用者選擇要進入的工作區。
- 每列：工作區名稱、你的角色徽章、bot 狀態徽章、停權徽章（若有）。整列為連結。
- **私訊工作區**（`#dm-workspace`，`workspaces-dm-*`）：只在使用者是**兩個以上** `shared` 模式、未停權工作區的 owner，且平台啟用共用 bot 時顯示。下拉選單只列出這些工作區；尚未選擇時顯示 `workspaces-dm-unset`。表單 `POST /console/workspaces/dm`（欄位 `workspace`，CSRF 同其他表單），伺服器端再次檢查（只擔任 admin 的工作區 → `workspaces-dm-error-not-owner`；停權 → `-suspended`；`own` 模式 → `-not-shared`），結果以 flash 顯示並回到 `#dm-workspace`。選擇屬於使用者個人，不影響同工作區的其他 owner。
- 底部：「用邀請碼建立新的工作區」。
- 空狀態不會出現（0 個時直接 redirect 到 new）。

### 7.3 建立工作區 `/console/workspaces/new`

- 目的：兌換邀請碼。
- 說明：`workspaces-new-intro`（「工作區是你的 Agent、Discord bot 與成員的家。需要平台營運者提供的邀請碼。」）；沒有邀請碼 → `workspaces-new-no-code`。

| 欄位 | 規則 | 錯誤 key |
|---|---|---|
| 邀請碼 `code` | 必填；去除空白與 `-` 後比對；不分大小寫（base32） | `workspaces-error-code-required`、`workspaces-error-code-invalid`（已用、過期、不存在一律同一句，不洩漏差異） |
| 工作區名稱 `name` | 必填；1–60 字元（Unicode 字元數）；不可只有空白 | `workspaces-error-name-required`、`workspaces-error-name-length` |

- 成功：303 → `/console/w/{ws}/setup`，flash `workspaces-flash-created`。
- 防暴力：同一 session 連續失敗 5 次後 15 分鐘內拒絕（`workspaces-error-rate-limited`）。見 §12。

### 7.4 Overview `/console/w/{ws}`

- 目的：先回答「現在一切正常嗎、有什麼要我處理」，再談細節。
- 版面（由上而下）：
  1. 頁首：標題，副標在沒有警示、上手已完成、也沒有待核准提案時顯示「一切運作正常」；右側主要按鈕「建立 Agent」。
  2. 警示 banner 區（依嚴重度排序，最多 3 則）：bot invalid、intent、quota exhausted / warning、model unavailable。
  3. 上手清單卡片（未完成時）。
  4. **狀態列**（一個面板分三格，手機為單欄）：
     - **Discord bot**：狀態（色點 + 文字）、bot 顯示名稱、允許的伺服器數 → `/bot`
     - **Agents**：啟用數，下方是停用數與模型不可用數；有模型不可用時連到 `/agents?filter=attention`，否則 → `/agents`
     - **本月額度**：已用金額 / 額度、比例、額度條、剩餘或超出金額 → `/usage`
  5. **待核准的排程提案**（有提案時才出現，金盞黃底）：每列是「{Agent} 想{新增／修改…}排程：{摘要}」、提出者與 channel、過期時間；按鈕「查看內容」（→ Agent 頁排程分頁 `/agents/{agent}/schedules#proposals`）與「核准」（POST，帶 `return=overview`，完成後回到總覽並顯示 flash）。總覽不放拒絕，要拒絕請先查看內容。
  6. 兩欄（< 1024px 改單欄）：
     - **最近修改的 Agent**（3 個）：名稱、模型與綁定或網路摘要、狀態 → 「查看全部」
     - **接下來的排程**：已啟用 Agent 中未暫停的排程，依下一次執行時間取前 5 筆；顯示時間（排程本身的時區）、Agent（連到該 Agent 的排程分頁）與送達位置
- admin 與 owner 相同。

### 7.5 Agent 列表 `/console/w/{ws}/agents`

- 主要按鈕：「建立 Agent」。頁首副標：「{n} 個啟用，{m} 個停用。本月合計 {cost}。」
- 篩選：`.seg` 連結列「全部 / 啟用 / 需要處理 / 已停用」，各附數量，以 `?filter=active|attention|disabled` 表示（GET、可加書籤；無法辨識的值視為全部）。「需要處理」= 已啟用但模型不可用。右側提示 `/agent bind agent:<ID>`。
- 表格（手機轉為卡片清單：每個 Agent 一個 `<article>`；用同一份 HTML，CSS 在窄螢幕改 `display:block` 並以 `data-label` 顯示欄名）：

| 欄 | 內容 |
|---|---|
| Agent | 名稱（連到 Agent 頁「設定」分頁）+ `ID: writer`（等寬字） |
| 模型 | `claude-sonnet-5-5` · effort |
| 網路 | None / Internet |
| 狀態 | 色點 + 文字；模型不可用時下方附修正連結（需要 workspace Key 的模型 →「登記 {provider} Key」連到 `settings#model-keys`；其他 → Agent 頁「設定」分頁改選模型） |
| 本月成本 | `$3.20` |
| 動作 | 停用 / 啟用按鈕（POST form）。Agent 名稱本身就是 Agent 頁的連結，不另放「編輯」按鈕。停用的列整列淡化。 |

- 空狀態：`agents-empty-title`「還沒有 Agent」、`agents-empty-body`、按鈕「建立第一個 Agent」。篩選後沒有結果時顯示另一則訊息並連回「全部」。
- 排序：名稱字母序；有問題（模型不可用）的置頂。

### 7.6 Agent 頁（分頁）與建立 Agent

視覺依據 `docs/console-ux/redesign/agent-*.html`（console-visual-redesign D10、D11）。Agent 頁是固定的頁首加四個分頁；每個分頁有自己的網址，設定、工具與權限、進階各有自己的表單。不需要 JavaScript。

#### 頁首（`agent_head.html`，每個分頁共用）

- 麵包屑「Agent / {名稱}」，連回列表。
- 標題：名稱 + 狀態（色點加文字：啟用中 / 已停用 / 模型不可用，§6.1）。
- 摘要列：模型（等寬字）、`agents-head-effort`（推理強度）、`agents-head-cost`（本月成本）、`agents-meta-created`（建立日期）。頁首一律顯示**已儲存**的值，不是表單中尚未儲存的輸入。
- 綁定指令：`agents-bind-hint` + `<code>/agent bind agent:{id}</code>`。沒有複製按鈕（不用 JS）；`<code>` 設 `user-select: all`，點一下就全選，`title` 為 `common-copy-hint`。
- 已停用時，頁首下方顯示 `agents-disabled-banner` 與「啟用」按鈕（`back` 為目前分頁，啟用後回到同一分頁）。
- 分頁列 `<nav class="tabs">`（`aria-label` = `agents-tabs-label`）：四個連結，目前分頁加 `aria-current="page"`；「排程」分頁有待核准提案時附金盞黃數量（`aria-label` = `proposals-pending-count`）。窄螢幕可橫向捲動。

#### 分頁與網址

| 分頁 | 網址（`/console/w/{ws}` 之後） | 內容 | 儲存按鈕 |
|---|---|---|---|
| 設定 | `/agents/{agent}`（沿用原本的 Agent 頁網址） | 名稱、Agent ID、模型、推理強度、指示 | `agents-save-settings` |
| 工具與權限 | `/agents/{agent}/tools` | 網路存取、連接器、排程工具 | `agents-save-tools` |
| 排程 | `/agents/{agent}/schedules` | 待核准提案（有提案時放最上面，金盞黃底）、排程列表（排程、送達位置、狀態、下一次與最近一次執行、操作）、最近 30 天的提案紀錄；沒有提案時提案區塊放在排程列表下方 | —（各操作自己的表單） |
| 進階 | `/agents/{agent}/advanced` | 資源上限；Discord 進度訊息；危險區（停用 / 啟用、刪除） | `agents-save-advanced` |

- 其他租戶的 Agent，任一分頁網址或儲存都回 404（共用 404 頁），Agent 不受影響。
- 每個分頁左右兩欄（`.rows-form > .row`）：左邊是欄位名稱與說明，右邊是控制項；< 900px 改為單欄。
- 儲存列（`.savebar`）固定在視窗底部，寫明 `agents-save-section-note`（只會儲存這個分頁的欄位），並有「取消」（回列表）。切換分頁不會保留尚未儲存的輸入。

| 欄位（分頁） | 控制項 | 規則 | 提示 / 錯誤 key |
|---|---|---|---|
| 名稱 `name`（設定） | text | 必填，1–80 字元 | `agents-field-name-hint`；`agents-error-name-required`、`agents-error-name-length` |
| Agent ID `slug`（設定） | text，`autocapitalize="off" spellcheck="false"`，等寬字 | 必填；1–63 字元；`[a-z0-9_-]`，首字為小寫英數；工作區內唯一 | `agents-field-slug-hint`；下方 `agents-slug-change-warning`；`agents-error-slug-required`、`agents-error-slug-format`、`agents-error-slug-taken` |
| 模型 `model`（設定） | `<select>`，依家族分組，只列可用的模型（平台模型附價格；workspace Key 模型標示來源） | 必須可用 | `agents-field-model-hint`；`agents-error-model-required`、`agents-error-model-unavailable`、`agents-error-model-no-credential` |
| 推理強度 `effort`（設定） | `.pick` 單選列（原生 radio，`role="radiogroup"`，以 `:has(:checked)` 標示選取），下方 `<dl class="pick-hints">` 列出各級說明 | 預設 medium | `agents-field-effort-hint`、`agents-effort-*`、`agents-effort-*-hint`；`agents-error-effort-invalid` |
| 指示 `instructions`（設定） | textarea（12 行，可垂直伸縮） | 0–32,000 字元 | `agents-field-instructions-hint`；`agents-error-instructions-length` |
| 網路 `network`（工具與權限） | `.opt-row` radio：無網路（預設）/ 允許連到網際網路 | — | `agents-field-network-hint`、`agents-network-egress-warning`；平台關閉網際網路時顯示 `agents-network-egress-unavailable` |
| 連接器 `connectors`（工具與權限） | `.conns` 清單，每個連接器一列 checkbox（目前只有 Google Drive，平台設定 `[google]` 時才出現） | — | `agents-field-connectors-hint`、`agents-connector-gdrive-hint` |
| 排程工具 `schedule_tools`（工具與權限） | checkbox（前面有隱藏的 `0`） | 預設開啟 | `agents-field-schedule-tools-hint`、`agents-schedule-tools-hint` |
| 資源上限 `cpus` / `memory_mb` / `pids`（進階） | `.res-grid` 三欄 number，placeholder 為平台預設值 | 正數，且 ≤ 平台上限；全部空白 = 平台預設 | `agents-field-resources-hint`、`agents-resource-default-max`；`agents-error-resource-max`、`agents-error-resource-invalid` |
| Discord 進度訊息 `progress_display`（進階） | `.pick` 單選列四項（`off`、`delete`、`collapse`、`keep`），下方 `<dl class="pick-hints">` 列出各項說明；短建立頁不顯示，新 Agent 用資料庫預設 | 預設 `delete`；未知值 422 並停在進階分頁；儲存設定／工具分頁不改此值，舊的無 `section` 表單未送此欄時也保留原值 | `agents-field-progress-hint`、`agents-progress-*`、`agents-progress-*-hint`；`agents-error-progress-invalid` |

- 模型不可用的 Agent 開啟「設定」分頁：模型欄位預先顯示 `agents-error-model-gone`（帶原模型名），下拉預選空白。

#### 部分儲存規則（`POST /agents/{agent}`）

- 三個表單都送到同一個網址，以隱藏欄位 `section`（`settings`、`tools`、`advanced`）區分。
- 伺服器先載入 Agent 目前已儲存的值，只用表單中**屬於該分頁**的欄位覆蓋；不屬於該分頁的欄位一律忽略（即使表單帶了也一樣）。
- 該分頁的 checkbox 沒有送出就代表取消勾選（工具與權限的連接器、排程工具）；其他分頁的 checkbox 不受影響。
- 最後仍以完整的 definition 跑同一套驗證。工具與權限、進階分頁不改模型，所以模型目前不可用的 Agent 仍可以儲存這兩個分頁；只有「設定」分頁要求改選可用的模型。
- 驗證失敗：422，重新顯示**該分頁**（`aria-current` 仍指向它）、欄位錯誤與錯誤摘要，Agent 不被修改。
- 成功：導回該分頁（設定分頁用新的 Agent ID），flash `agents-flash-saved`。
- 沒有 `section` 的表單（舊的單頁表單、書籤或腳本）維持原本的全欄位行為；這種表單若沒帶排程工具欄位，保留原值。

#### 排程與提案的導回

- 排程的新增、編輯、暫停、繼續、立即執行、刪除，完成後都回到 `/agents/{agent}/schedules`；排程頁與刪除確認頁的「取消」也回到這裡。
- 提案的核准 / 拒絕回到 `/agents/{agent}/schedules#proposals`；從總覽核准（`return=overview`）仍回總覽（§7.4）。總覽的「查看內容」與「接下來的排程」連到排程分頁。
- 停用 / 啟用的 `back`：`advanced`（危險區）、`settings`（或舊值 `edit`）、`tools`、`schedules` 回到對應分頁；其他值或沒有 `back`（Agent 列表）回列表。`back` 只接受這些列舉值，不會成為任意網址。

#### 建立 Agent `/agents/new`（精簡）

- 麵包屑「Agent / 建立 Agent」，頁首副標 `agents-new-lead`。
- 只有四欄（同樣是左右兩欄）：名稱、Agent ID、模型、指示（選填，6 行）。驗證規則與上表相同。
- 下方虛線框 `.later`：`agents-new-later-title` 與三項 `agents-new-later-*`（推理強度預設「中」；網路預設關閉、連接器、排程工具；排程與資源上限）。
- `POST /agents` 沒有送出的欄位使用預設值：推理強度 medium、網路關閉、不啟用連接器、排程工具開啟、資源使用平台預設。仍接受完整欄位的表單（舊表單與腳本）。
- 驗證失敗：422，重新顯示精簡表單並保留輸入與 `from`。
- 成功：導向新 Agent 的「設定」分頁 `/agents/{agent}`，flash `agents-flash-created`（含 `/agent bind agent:{ $slug }` 提示）；從上手指南進入（`?from=setup`，隱藏欄位 `from`）時改回 `/setup#bind`。

### 7.7 刪除 Agent 確認 `/agents/{agent}/delete`

- 標題 `agents-delete-title`（帶 `$name`）。
- 後果清單 `agents-delete-consequence-*`：綁定（顯示數量 `$bindings`）、排程（`$schedules`）、對話歷史、Drive 授權與檔案清單、工作目錄檔案；用量紀錄會保留。
- 輸入 Agent ID 確認（`agents-delete-confirm-label`）。不符 → 422 `agents-delete-error-mismatch`。
- 按鈕 `agents-delete-submit`（danger）；取消。
- 進行中的執行會被取消（說明文字）。

### 7.8 Discord bot `/console/w/{ws}/bot`

- **`shared` 模式**（`bot_shared.html`）：說明 `bot-shared-intro`；狀態卡顯示共用 bot 的名稱（產品名稱）、`bot-mode-shared`、工作區狀態徽章（尚未認領時 `bot-status-shared-none`，之後為共用 bot 的連線狀態）、共用 bot 連線狀態與最後連線時間；已認領的伺服器清單與 **加入 Discord**（名額滿時不顯示）。「改用自己的 bot（進階）」收在 `<details id="own-bot">`（`bot-shared-own-*`），內含切換的影響說明、`/setup?mode=own` 連結與 token 表單；表單有錯誤或名額已滿時預設展開。**頁面不顯示任何 token**。overview 的 bot 卡片在此模式顯示產品名稱與已認領的伺服器數。
- 以下為 `own` 模式（以及平台沒有共用 bot 時）。
- 目的：登記 / 更換 / 移除 bot，看連線狀態，取得邀請網址。
- **未登記**：說明卡 + 「第一次設定？依照上手指南」連結 → `/setup#create`；token 表單。
- **已登記**：
  - 狀態卡：bot 頭像（Discord CDN 圖片 — **注意：外部資源**，若要避免外部請求則只顯示名稱首字母，見 §12）、顯示名稱、`@username`、bot user id、application id、遮罩後 token `MTA4…••••…k9Qx`（前 4 + 後 4）、狀態徽章、最後連線時間（UTC ISO）、Message Content Intent：On / Off（+「重新檢查」按鈕）。
  - 邀請網址區（`#invite`）：同 §5.3 Step 4。
  - 更換 token 表單（`#token`）：同欄位，按鈕 `bot-replace-submit`，說明 `bot-replace-hint`（「換成另一個 bot 時，舊 bot 會下線，所有 channel 綁定保留」）。
  - 移除 bot：連到確認頁。
  - 「Bot 沒有回覆？」排錯 `<details>`（§5.4）。

| 欄位 | 規則 | 錯誤 key |
|---|---|---|
| Bot token `token` | `type="password"`、`autocomplete="off"`；必填；去除前後空白；不得含內部空白；長度 50–100（Discord token 目前約 70 字元，寬鬆檢查） | `bot-error-token-required`、`bot-error-token-format`、`bot-error-token-invalid`、`bot-error-token-taken`、`bot-error-discord-unavailable`（Discord API 逾時 / 5xx：「無法連到 Discord，請稍後再試；token 尚未儲存」） |

- 驗證失敗時**絕不回填** token、不寫進日誌與錯誤訊息（6.3）。
- 成功：flash `bot-flash-registered`（帶 bot 名稱）；若 intent 缺少，flash 改為 warning tone 的 `bot-flash-registered-intent-missing`。

### 7.9 伺服器與管理 role `/console/w/{ws}/servers`

**`shared` 模式**（`servers_shared.html`，shared-discord-bot D4、D9）

- `#install` 卡片：說明 `servers-install-intro` + 主要按鈕 **加入 Discord**（`servers-install-button`，連到 `GET /console/w/{ws}/discord/install`）。名額已滿時改為警示 `servers-capacity-title` / `servers-capacity-body` 與「改用自己的 bot」連結（`/bot#own-bot`）；其他工作區釋放伺服器後按鈕再次出現。
- 一鍵安裝：`GET /console/w/{ws}/discord/install` 產生綁定 console session 與工作區、10 分鐘、一次性的 OAuth `state`，導向 `https://discord.com/oauth2/authorize`（`scope=bot applications.commands`、`permissions` 同邀請網址、`response_type=code`、`redirect_uri={public_url}/console/discord/install/callback`）。`own` 模式 → 409 頁 `servers-install-own-*`；平台沒有共用 bot → 409 `servers-install-unavailable-*`；名額滿 → 回到 servers 頁並顯示 `servers-flash-install-capacity`。安裝與 callback 都計入每個 session 的 console rate limit。
- Callback `GET /console/discord/install/callback`：先消耗 `state`；未知、用過、過期或屬於其他 session → 400 頁 `servers-install-state-*`。`error=access_denied`（在 Discord 取消）→ servers 頁 + `servers-flash-install-cancelled`。以 code 交換 token 後**只信任 token response 的 `guild`**，query 的 `guild_id` 只用來比對，不一致 → 400；access token 不保存。認領結果的 flash：`servers-flash-installed`（成功，並記錄 `guild_added` 安全事件）、`servers-flash-install-already`、`servers-flash-install-taken`（不透露是哪個工作區）、`servers-error-limit`、`servers-flash-install-capacity`；被拒絕時共用 bot 離開未被其他工作區認領的伺服器。
- **你的 server** 表格：名稱、server ID、共用 bot 是否在其中、加入日期、「釋放」連到 `/servers/{guild}/remove` 確認頁（`servers-release-*`）。確認後刪除認領、共用 bot 移除指令並離開，記錄 `guild_removed` 安全事件，flash `servers-flash-released`。
- 沒有輸入 server ID 的表單；直接 `POST /console/w/{ws}/servers` 回 400（`servers-error-shared-mode`）。
- 管理 role 區塊同下，伺服器選單為已認領的伺服器。

**`own` 模式**：兩個區塊。

**允許的伺服器**
- 表格：伺服器名稱（從 cache；bot 不在時顯示 `servers-name-unknown`）、server ID（等寬字）、徽章 Bot present / Bot not in server、動作（bot 不在時「邀請 bot」連結；「移除」連到確認頁）。
- 「bot 已加入但尚未允許」區塊（若有）：名稱、ID、「允許」按鈕。
- 新增表單：

| 欄位 | 規則 | 錯誤 key |
|---|---|---|
| Server ID `guild_id` | 必填；17–20 位數字（snowflake）；不可重複 | `servers-error-id-required`、`servers-error-id-format`、`servers-error-id-duplicate` |

- 提示：`servers-field-id-hint`（如何開啟開發者模式、右鍵伺服器 → 複製伺服器 ID）。
- 上限：每工作區 20 個伺服器（`servers-error-limit`，見 §12）。
- 空狀態：`servers-empty-*`。
- 成功：`servers-flash-added`（「slash commands 會在約 1 分鐘內出現在該伺服器」）。

**管理 role**
- 說明 `roles-intro`：工作區成員本來就能執行 Discord 管理指令；這裡再加入擁有特定 role 的人（例如伺服器的 Moderator）。
- 列表：role 名稱（從 cache，可解析時）、role ID、所在伺服器名稱、「移除」按鈕（直接 POST，可逆、低風險）。
- 新增：Role ID 欄位（同 snowflake 規則，錯誤 `roles-error-id-*`）。v1 貼 ID；若 cache 可用，可改為下拉選擇（§12）。

### 7.10 用量 `/console/w/{ws}/usage`

```
┌ 用量 ───────────────────────────────────────────────┐
│ [‹ 上個月]  [ 2026-11 ▾ ] [顯示]  [下個月 ›]           │  ← GET form
│                                                     │
│ 本月額度                                              │
│ $37.42 / $50.00                          剩餘 $12.58 │
│ ██████████████████████░░░░░░░  75%                  │
│ 於 2026-12-01（UTC）重置                               │
│                                                     │
│ ┌ 依 Agent ─────────────────────────────────────────┐│
│ │ Agent    呼叫  輸入 token 輸出 token 快取 讀/寫  成本  ││
│ │ writer   412   1.2M      210K      3.1M/90K  $21.80││
│ │ ops      198   640K      95K       1.4M/40K   $9.62││
│ │ 已刪除 (a1b2c3) 31 …                          $6.00 ││
│ │ 合計     641   …                             $37.42││
│ └─────────────────────────────────────────────────┘│
│ 金額以美元計；月份與日期以 UTC 計算。                       │
└─────────────────────────────────────────────────────┘
```

- **月份選擇**：`<form method="get">` 內 `<select name="month">`，選項為工作區建立月份到本月（新到舊），加上「上個月 / 下個月」連結（到達邊界時以 `aria-disabled` 的文字呈現）。不用 `<input type="month">`（Safari 桌機不支援）。非法的 `month` 參數 → 顯示本月並以 info flash 提示。
- **額度條**：只在「本月」顯示（spec：本月額度與已使用比例）。用 `<div class="meter" role="img" aria-label="已使用 75%">` 而非 `<meter>`（各瀏覽器樣式差異大）；顏色 ≥ 80% warning、≥ 100% danger，超過 100% 時條滿格，文字顯示實際比例（例如 104%）。數字一律以文字呈現，條只是輔助。
- **過去月份**：顯示該月總額，不顯示額度條（不保存歷史額度，§12）。
- **表格**：欄位 Agent、呼叫次數、input tokens、output tokens、cache 寫入、cache 讀取、成本；合計列 `<tfoot>`。token 數以縮寫顯示（1.2M）並在 `<abbr title="1,204,331">` 提供完整值；成本到小數兩位，> 0 但 < 0.01 顯示 `< $0.01`。手機：表格放在 `overflow-x:auto` 容器（`tabindex="0"`、`role="region"` + `aria-label`）；Agent 欄固定在左側（`position: sticky`，可選），其餘欄位橫向捲動。頁面本身不會橫向捲動。
- **已刪除的 Agent**：用量保留但 Agent 列已刪除 → 顯示 `usage-deleted-agent`（帶短 key）。建議 `model_usage` 保存 slug 快照以顯示原 ID（§12）。
- **空狀態**（該月無紀錄）：`usage-empty`。
- 排序：成本由高到低。
- **LINE push 區塊**（`#push-usage`，只在平台啟用 `[line]` 時出現，line-shared-oa）：所選月份這個工作區的 push 次數、訊息則數、估計接收人次（訊息則數 × 群組成員數，1:1 與成員數未知時為 1），依 Agent 分列，沒有 Agent 的平台通知列為 `line-usage-system`，另有合計列。只讀 `line_push_usage` 中本工作區的紀錄；不計入模型額度。空狀態 `line-usage-empty`。

- **每次執行區塊**（`#run-list`，run-cost-trace）：在上述區塊與 LINE push 區塊之下，列出所選月份（UTC）這個工作區的每次執行，新到舊，每頁 50 列。查詢參數：`month`（沿用）、`agent`（Agent 的 slug 或 key；不屬於此工作區 → 顯示全部並以 info alert 提示 `usage-runs-agent-invalid`）、`page`（從 1 起；超出範圍顯示空頁）。篩選是 `<form method="get">`（`<select name="agent">` + 隱藏的 `month`），分頁連結（`rel="prev"` / `rel="next"`，邊界以 `aria-disabled` 文字呈現）保留 `month` 與 `agent`。
  - 欄位：開始時間（UTC）、Agent（名稱與 slug；已刪除 → `usage-deleted-agent`）、管道與觸發方式、結果（badge）、呼叫數、輸入／輸出／cache 寫入／cache 讀取 token（同上以縮寫加 `<abbr title>`）、成本、run id。
  - 管道顯示 Discord／LINE（其他值顯示原字串）。觸發方式：訊息 → `usage-run-trigger-message`；排程 → `usage-run-trigger-schedule`（帶 cron 運算式，不顯示排程提示內容）；排程已刪除 → `usage-run-trigger-schedule-deleted`；未知 → 只顯示管道。列表不顯示任何訊息內容。
  - 結果名稱 `usage-run-result-*`（14 種，含執行中與未知）。badge 色調：已回覆 success；已取消／已停止／已中斷 warning；執行中、空回覆、未知 neutral；其餘（被拒絕、步數上限、provider 錯誤、沙箱無法使用、逾時、額度用盡、模型無法使用）danger。
  - 成本只計平台憑證；完全使用自帶 Key 的執行顯示「—」，以 `<abbr title>` 說明（`usage-runs-cost-own-key`）。沒有呼叫模型的執行（例如額度用盡）也列出，呼叫數與 token 為 0。
  - run id 顯示前 8 碼（`<code>`，`title` 為完整 id），旁邊的複製按鈕為 `<button type="button" data-copy="<完整 id>" data-copied="<已複製文字>">`，由 `/console/static/runs.js` 處理（外部 script，`script-src 'self'`，不使用 inline script 或 inline handler）；有列時才載入該 script，沒有 Clipboard API 時退回 `execCommand("copy")`。按下後按鈕文字短暫變為「已複製」。
  - 空狀態：`usage-runs-empty`。表格仍放在可橫向捲動的 `role="region"` 容器內，與其他表格一致。

### 7.11 成員 `/console/w/{ws}/members`

- 表格：顯示名稱（未登入過 → `members-not-signed-in` + user id）、Discord user id、角色徽章、加入日期、動作。
- owner 可：
  - 新增（表單：Discord user ID，snowflake 規則；角色固定為 admin，spec 只有「新增 admin」）。錯誤 `members-error-id-*`、`members-error-already-member`。
  - 變更角色（每列 `<select>` + 「更新」按鈕，同一 POST）。對最後一個 owner 降級 → 422 `members-error-last-owner`。
  - 移除（確認頁）。移除自己時確認頁額外說明 `members-remove-self-warning`（「你會立即失去此工作區的存取」）；若是最後一個 owner → 不顯示移除按鈕，改顯示說明。
- admin：同表格但無動作欄，頂端說明 `members-admin-readonly`（「只有擁有者可以管理成員」）。
- 說明區：`members-discord-admin-note` —「成員也可以在 Discord 執行 `/agent bind`、`/schedule`、`/drive` 管理指令。」

### 7.12 工作區設定 `/console/w/{ws}/settings`

- 基本資料：工作區名稱（owner 可改，規則同建立）、工作區 ID（唯讀、等寬字，給回報問題時用）、建立日期、月度額度與併發上限（唯讀，`settings-limits-note`「由平台營運者設定」）。
- 時區（`#timezone`，workspace-timezone）：顯示目前的 IANA 時區，未設定時顯示 `settings-tz-none`「未設定（UTC）」，並說明 Agent 會以這個時區理解現在時間（含星期幾），新增排程沒有指定時區時也預設使用它。owner 與 admin 都以選單（第一項為未設定，其後為所有 IANA 時區）設定或清除，送到 `POST /settings/timezone`（timezone-admin-editable）；不合法的值回 422 並顯示欄位錯誤。
- 預設 Agent（`#default-agent`，owner-dm）：顯示目前的預設 Agent；owner 以選單設定或清除，送到 `POST /settings/default-agent`。admin 只看到唯讀文字與 `common-error-owner-only` 提示，直接送出會得到 403。
- 危險區（owner）：「刪除工作區」→ `/delete`。admin 看到 `settings-delete-owner-only`。

### 7.13 刪除工作區 `/console/w/{ws}/delete`

- owner only。標題 `delete-title`（帶 `$name`）。
- 後果清單：bot 下線、進行中的對話被取消、所有 Agent / 對話 / 工作目錄 / Drive 授權 / 排程 / 綁定 / 成員 / bot token 刪除；用量紀錄保留給營運者對帳（不含對話內容）；**無法復原**。
- 欄位：`confirm_name`，label `delete-confirm-label`（「輸入工作區名稱 **{ $name }** 以確認」），`autocomplete="off"`。不符 → 422 `delete-error-mismatch`。
- 按鈕 `delete-submit`。
- 成功：303 → `/console`（剩下的工作區或 new），flash `delete-flash-done`。

### 7.14 停權頁

- 任何 `/console/w/{ws}/*` 在停權中都顯示：標題 `suspended-title`、內容 `suspended-body`（「資料都還在；bot 已下線、Agent 與排程暫停。請聯絡平台營運者」）。側欄只保留工作區切換器、登出、語系。

### 7.15 錯誤頁

- 404 `error-404-*`：「找不到此頁面，或你沒有存取權」。
- 403（自己工作區內權限不足的直接請求）：在原頁顯示 `common-error-owner-only`。
- CSRF / Origin 失敗：400 頁 `error-csrf-*`（「表單已過期，請重新整理頁面再試一次」），不產生任何變更。
- 500 `error-500-*`：含請求 ID（`$requestId`）供回報。
- session 過期：redirect `/console/login?reason=expired&next=…`。

### 7.16 LINE `/console/w/{ws}/line`

平台啟用共用 LINE 官方帳號（`[line]`，line-shared-oa）時才有這一頁與側欄項目；未啟用時所有 `/line*` 路由回共用的 404 頁。owner 與 admin 都可管理群組；帳號連結只有 owner。所有 POST 都經過 session layer 的 CSRF / Origin 檢查與每個 session 的 rate limit。

```
┌ LINE ─────────────────────────────────────────────┐
│ 透過平台的官方帳號 Agents OA，在 LINE 群組中使用 Agent。  │
│ ┌ 加入 LINE 群組 ──────────────────────────────────┐ │
│ │ [產生認領碼]   將 Agents OA 加入好友 ↗              │ │
│ │  ── 按下後 ──                                     │ │
│ │ 認領碼  K7QM-2XRP                                 │ │
│ │ 10 分鐘內有效，至 2026-11-10 09:10 UTC。只顯示一次。  │ │
│ │ 1. 加好友並邀請到群組  2. @Agents OA K7QM-2XRP      │ │
│ │    （手機上也可以傳送 oma K7QM-2XRP）               │ │
│ │ 3. 群組會出現在下方清單（頁面自動更新）               │ │
│ └─────────────────────────────────────────────────┘ │
│ ┌ 群組觸發關鍵字 ──────────────────────────────────┐ │
│ │ 目前的關鍵字：oma（預設）                           │ │
│ │ 關鍵字 [小花        ] [儲存關鍵字] [恢復預設（oma）]  │ │
│ │ 修改後請告知群組成員：舊的關鍵字會失效。              │ │
│ └─────────────────────────────────────────────────┘ │
│ LINE 群組                                           │
│ 群組      Agent              加入時間                 │
│ 家人群組  [Writer ▾][儲存]    2026-11-10   [釋放]      │
│ ┌ LINE 一對一 ─────────────────────────────────────┐ │
│ │ 你的帳號已綁定 LINE（Mei）。      [前往帳號頁]        │ │
│ └─────────────────────────────────────────────────┘ │
└───────────────────────────────────────────────────┘
```

- **認領碼**：`POST /line/claim-code` 以 `create_line_code(group)` 產生，**只顯示在這次回應**（不存明文、不經 flash），附有效期限（10 分鐘，UTC 時間）、加好友連結（`LineConsole::add_friend_url`）與步驟「在群組中 @OA 並貼上認領碼」。不做 QR code（spec 允許連結）。產生新碼會取代同一人先前未使用的碼。
- **群組觸發關鍵字**（line-group-keyword-trigger）：說明群組成員除了 @OA，也能用「關鍵字 + 空格」開頭的訊息呼叫 Agent，並顯示目前的關鍵字（未設定時加註「預設」）。owner 與 admin 都能修改：`POST /line/keyword` 以 `set_line_trigger_keyword` 儲存（trim 後 1–16 字元、不含空白或控制字元、不以 `@` / `/` 開頭；比對不分大小寫）；空白或「恢復預設」按鈕（只在有自訂值時顯示）= 清除，回到 `oma`。不合法 → 422，欄位旁顯示 `line-error-keyword-*` 並保留輸入，設定不變；成功 flash `line-flash-keyword` / `line-flash-keyword-default`。自訂值**取代** `oma`；未認領的群組一律只接受 `oma`，所以認領步驟另外列出 `oma <認領碼>`。
- **名額**：平台認領總數 ≥ `[line] max_groups` 時改為警示 `line-capacity-*`；工作區已有 `max_groups_per_tenant` 個群組時改為 `line-tenant-limit-*`；兩種情況都不顯示按鈕，直接 POST 回 409（`line-error-full`），不產生碼。
- **即時更新**：顯示認領碼時頁面載入 `static/line.js`，每 4 秒以 `GET /line/groups.json`（`no-store`）檢查群組數，數字改變就以 GET 重新開啟 `/line`（不重送 POST）；分頁在背景時暫停，11 分鐘後停止。
- **群組清單**：名稱、Agent 選單、加入日期、「釋放」。選單只列本工作區**已啟用**的 Agent 與「未連接」；目前綁定的 Agent 若已停用，會以「（已停用）」列出，原樣儲存不變。儲存 = `bind_channel("line", group_id, agent_key)`（與 Discord `/agent bind` 同一個 store API），選「未連接」= `unbind_channel`。不是本工作區已啟用 Agent 的值（其他工作區的 Agent、key、停用的 Agent）→ 422 `line-error-agent-unknown`，綁定不變；不屬於本工作區的群組 → 404。成功 flash `line-flash-bound` / `line-flash-unbound`。
- **技能修改模式**（line-group-skill-edit-mode）：群組列在「Agent」與「加入時間」之間有「技能修改」欄，顯示 badge（`line-mode-owner-only`／`line-mode-auto`）與切換按鈕。切到 `auto` 走 `/line/groups/{group}/skill-edits` 確認頁（`line-skill-edits-*`，說明群組中任何人含未連結帳號的人都能讓 Agent 立即改技能、影響該 Agent 所有群組與對話）；POST 未帶 `confirm=1` 導回確認頁；切回 `owner_only` 直接生效。綁定的 Agent 關閉「允許在聊天中修改技能」時加註 `line-mode-chat-off`。成功 flash `line-flash-skill-edits`，寫入 `line_group_skill_edits_changed` 安全事件。guest 修改者在技能時間軸與變動總覽顯示 `skills-actor-guest`。
- **釋放**：`/line/groups/{group}/release` 確認頁（`line-release-*`），確認後 `release_line_group`（binding 保留，不記錄 departure），官方帳號**留在群組**，群組回到未認領狀態（提及時收到認領說明），flash `line-flash-released`。要讓官方帳號離開，由群組成員在 LINE 把它移出。
- **LINE 一對一**（console-line-login）：說明帳號綁定 LINE 的 owner 可以在官方帳號的一對一聊天中交辦；顯示目前登入的帳號是否已綁定 LINE（只顯示 LINE 顯示名稱，不顯示 LINE user id），已綁定的 owner 另附加好友連結；未綁定時說明到帳號頁綁定（平台沒有 `[line_login]` 時說明無法使用）。附「前往帳號頁」。舊的 `line/link-code`、`line/unlink` 路由已移除（404）。

## 8. 視覺設計

### 8.1 設計 token

> 2026-11-04 改版（`openspec/changes/console-visual-redesign`）後的 token。視覺參考為 `docs/console-ux/redesign/`，正式樣式在 `crates/web/static/console.css`。

token 定義在 `console.css` 的 `:root`，深色只在 `@media (prefers-color-scheme: dark)` 內覆寫 `:root`（不提供手動切換主題）。

| 類別 | Token | 說明 |
|---|---|---|
| 中性色 | `--paper`（頁面底）、`--surface`（面板、控制項）、`--surface-2`（hover、表頭、code）、`--line`（分隔線、面板邊框）、`--line-strong`（表單控制項邊框）、`--ink`（正文）、`--ink-muted`（次要文字） | 帶一點綠的灰，淺色與深色各一組 |
| 品牌色 | `--pine`、`--pine-hover`、`--pine-ink`（pine 上的文字）、`--pine-soft`、`--pine-deep`（首頁深色區塊） | 主色松綠：連結、主要按鈕、目前的導覽項目 |
| 重點色 | `--marigold`、`--marigold-soft`、`--marigold-ink`（marigold-soft 上的文字）、`--on-marigold`（實心 marigold 上的文字，兩種主題相同） | 金盞黃，用來標示待處理的事：提案數量、待核准區塊、mention |
| Focus | `--focus`、`--focus-ring`（3px） | 淺色為深金色，深色為 marigold |
| 語意色 | `--ok`、`--warn`、`--bad`、`--info`、`--idle` 與各自的 `-bg`；`--danger-solid`、`--danger-solid-ink` | 狀態（圓點加文字）、badge、alert、危險按鈕 |
| 首頁深色區塊 | `--band-ink`、`--band-muted` | 固定的淺色文字，兩種主題相同 |
| 字型 | `--font-display`（Bricolage Grotesque，缺字時退回 `--font-sans`）、`--font-sans`（系統字型，含 CJK 字型）、`--font-mono` | 只有 h1、wordmark 與大數字使用 display 字型，CJK 字元一律由系統字型顯示 |
| 字級 | `--t-xs` 0.8rem、`--t-sm` 0.875rem、`--t-base` 1rem、`--t-md` 1.25rem、`--t-lg` 1.563rem、`--t-xl` 1.953rem、`--t-2xl` 2.441rem | 1.25 比例，正文行高 1.65 |
| 間距 | `--space-1`…`--space-8`（4、8、12、16、24、32、48、80 px） | |
| 圓角 | `--r-panel` 14px、`--r-control` 8px、`--r-small` 4px、`--r-pill` 999px | 面板 > 控制項 > 膠囊 |
| 其他 | `--shadow-pop`（選單）、`--side-width` 16rem、`--content-max` 68rem、`--form-max` 40rem、`--tap` 2.75rem | |

字型檔 `crates/web/static/fonts/bricolage-grotesque.woff2`（Latin 子集、可變字重，OFL 授權，見同目錄的 `OFL.txt`）由 `GET /console/static/fonts/bricolage-grotesque.woff2` 提供，回應 `font/woff2` 與 `public, max-age=31536000, immutable`。CSP 只多了 `font-src 'self'`。字型的 URL 寫在靜態 CSS 內，無法帶版本參數，所以字型變更時要換檔名。`console.css` 則以 `?v={version}` 連結，每次部署都會換 URL。

CJK 字型堆疊依 `<html lang>` 切換：`:lang(ja)` 把 Hiragino / Yu Gothic 排在 PingFang 之前，避免日文漢字以繁中字形顯示。

#### 對比（WCAG 2.x）

所有文字與背景的 token 組合，正文需 ≥ 4.5:1，UI 元件（邊框、focus ring、meter）需 ≥ 3:1。數值以 WCAG 相對亮度公式計算；計算腳本不在 repo 內，修改 token 後請重新計算。改版時把淺色的 `--focus` 從 mockup 的 `#c98a00`（在 `--surface` 上只有 2.95:1）調深為 `#a87300`，其他 token 沿用 mockup。

| 前景 / 背景 | 用途 | 最低 | 淺色 | 深色 |
|---|---|---|---|---|
| `--ink` / `--paper` | 正文 | 4.5 | 15.29 | 15.42 |
| `--ink` / `--surface` | 正文（面板） | 4.5 | 16.61 | 14.17 |
| `--ink` / `--surface-2` | 表頭、hover | 4.5 | 14.28 | 12.76 |
| `--ink-muted` / `--paper` | 次要文字 | 4.5 | 6.29 | 8.33 |
| `--ink-muted` / `--surface` | 次要文字（面板） | 4.5 | 6.84 | 7.65 |
| `--ink-muted` / `--surface-2` | 次要文字（表頭） | 4.5 | 5.88 | 6.89 |
| `--pine` / `--paper` | 連結 | 4.5 | 7.00 | 8.68 |
| `--pine` / `--surface` | 連結（面板） | 4.5 | 7.61 | 7.97 |
| `--pine` / `--surface-2` | 連結（hover 底） | 4.5 | 6.54 | 7.18 |
| `--ink` / `--pine-soft` | 目前的導覽項目 | 4.5 | 13.82 | 10.49 |
| `--pine` / `--pine-soft` | quiet 按鈕 hover、avatar | 4.5 | 6.33 | 5.90 |
| `--pine-ink` / `--pine` | 主要按鈕 | 4.5 | 7.61 | 8.91 |
| `--pine-ink` / `--pine-hover` | 主要按鈕 hover | 4.5 | 10.10 | 10.76 |
| `--paper` / `--ink` | 篩選的目前項目（`.seg`） | 4.5 | 15.29 | 15.42 |
| `--ink` / `--marigold-soft` | 待處理區塊文字 | 4.5 | 14.63 | 11.15 |
| `--ink-muted` / `--marigold-soft` | 待處理區塊次要文字 | 4.5 | 6.02 | 6.02 |
| `--marigold-ink` / `--marigold-soft` | mention | 4.5 | 11.87 | 10.34 |
| `--on-marigold` / `--marigold` | 導覽列的數量膠囊 | 4.5 | 8.03 | 8.03 |
| `--ok` / `--ok-bg` | 成功 badge | 4.5 | 5.30 | 8.42 |
| `--warn` / `--warn-bg` | 警告 badge | 4.5 | 5.56 | 9.08 |
| `--bad` / `--bad-bg` | 錯誤 badge | 4.5 | 5.58 | 8.19 |
| `--info` / `--info-bg` | 資訊 badge | 4.5 | 6.11 | 8.06 |
| `--idle` / `--idle-bg` | 中性 badge | 4.5 | 5.28 | 6.61 |
| `--ink` / `--ok-bg` | 成功 alert 文字 | 4.5 | 14.32 | 12.11 |
| `--ink` / `--warn-bg` | 警告 alert 文字 | 4.5 | 14.60 | 12.48 |
| `--ink` / `--bad-bg` | 錯誤 alert 文字 | 4.5 | 14.17 | 13.67 |
| `--ink` / `--info-bg` | 資訊 alert 文字 | 4.5 | 14.17 | 12.39 |
| `--ok` / `--surface` | 狀態文字 ok | 4.5 | 6.15 | 9.85 |
| `--warn` / `--surface` | 狀態文字 warn | 4.5 | 6.33 | 10.30 |
| `--bad` / `--surface` | 狀態文字 bad、欄位錯誤 | 4.5 | 6.54 | 8.49 |
| `--idle` / `--surface` | 狀態文字 idle | 4.5 | 6.37 | 7.97 |
| `--info` / `--surface` | 網路開放 | 4.5 | 7.16 | 9.22 |
| `--ok` / `--paper` | 狀態文字 ok（頁面底） | 4.5 | 5.65 | 10.72 |
| `--bad` / `--paper` | 狀態文字 bad（頁面底） | 4.5 | 6.01 | 9.24 |
| `--surface` / `--ok` | alert、步驟圖示（成功） | 4.5 | 6.15 | 9.85 |
| `--surface` / `--warn` | alert、步驟圖示（警告） | 4.5 | 6.33 | 10.30 |
| `--surface` / `--bad` | alert 圖示（錯誤） | 4.5 | 6.54 | 8.49 |
| `--surface` / `--info` | alert 圖示（資訊） | 4.5 | 7.16 | 9.22 |
| `--danger-solid-ink` / `--danger-solid` | 危險按鈕 | 4.5 | 6.54 | 9.72 |
| `#ffffff` / `--pine-deep` | 首頁深色區塊標題 | 4.5 | 12.56 | 15.36 |
| `--band-ink` / `--pine-deep` | 首頁深色區塊正文 | 4.5 | 10.57 | 12.92 |
| `--band-muted` / `--pine-deep` | 首頁深色區塊次要文字 | 4.5 | 7.52 | 9.19 |
| `--line-strong` / `--surface` | 表單控制項邊框 | 3 | 3.51 | 3.47 |
| `--line-strong` / `--paper` | 表單控制項邊框（頁面底） | 3 | 3.23 | 3.78 |
| `--focus` / `--surface` | focus ring | 3 | 4.10 | 9.97 |
| `--focus` / `--paper` | focus ring（頁面底） | 3 | 3.78 | 10.85 |
| `--focus` / `--pine-soft` | focus ring（目前的導覽項目） | 3 | 3.41 | 7.38 |
| `--focus` / `--marigold-soft` | focus ring（待處理區塊） | 3 | 3.61 | 7.84 |
| `--pine` / `--surface-2` | meter 填色 | 3 | 6.54 | 7.18 |
| `--marigold` / `--pine-deep` | 深色區塊的標記 | 3 | 7.48 | 9.15 |

### 8.2 版面

- 內容最大寬 68rem（首頁 72rem）；表單最大寬 40rem（行長可讀）。
- 斷點：`900px`（側欄 ↔ 頂部列，見 §4.3）、`1024px`（總覽兩欄 ↔ 單欄）、`640px`（表格轉卡片）。
- 圓角分三層：面板 14px、控制項 8px、計數膠囊全圓。陰影只用在首頁的 thread 範例與下拉選單，其餘以邊框區隔。
- 動畫只有一處：首頁 thread 範例載入時依序出現；`prefers-reduced-motion: reduce` 時停用，最終狀態本來就是完整顯示。
- 觸控目標 ≥ 44×44px。

### 8.3 長字串容忍

- 按鈕 `white-space: normal`，不設固定寬度；按鈕列用 `flex-wrap: wrap`。
- 側欄寬度 `min-content` 上限 16rem，項目可換行。
- 表格欄名可換行；數字欄 `white-space: nowrap` + `font-variant-numeric: tabular-nums`。
- 徽章不換行但可縮小字距；長的 bot 名稱與伺服器名稱用 `overflow-wrap: anywhere`。
- 日文使用 `word-break: auto-phrase`（支援時）避免怪異斷行；`line-break: strict`。
- 首頁 hero 標題依片語拆開（`landing-hero-phrases`，以 `|` 分隔），中日文不會在詞中間斷行；完整標題另以 visually-hidden 文字提供給螢幕閱讀器。

### 8.4 漸進增強（唯一的 JS）

會呼叫外部 API 的表單（token 登記、recheck）可加：

```html
<form method="post" data-busy="Checking with Discord…">
<script>document.addEventListener('submit',e=>{const b=e.target.querySelector('[type=submit]');if(b&&e.target.dataset.busy){b.disabled=true;b.textContent=e.target.dataset.busy;}});</script>
```

`data-busy` 的文字由模板翻譯填入（`bot-submit-busy`）。CSP 若禁止 inline script，改為 `/console/static/busy.js`。沒有 JS 時一切照常。

LINE 頁的 `static/line.js`（§7.16）同屬漸進增強：沒有 JS 時重新整理頁面即可看到新群組。

## 9. 多語系實作備註

- `.ftl` key 命名：`<page>-<element>[-<variant>]`，頁面前綴：`common`、`nav`、`auth`、`workspaces`、`overview`、`setup`、`alert`、`agents`、`bot`、`servers`、`roles`、`usage`、`members`、`settings`、`delete`、`suspended`、`error`。
- 變數：金額由程式預先格式化成字串傳入（`$amount = "$37.42"`），因為 Fluent 的 `NUMBER()` 在 `fluent-templates` 的貨幣支援有限；百分比與計數用 Fluent 數字 + 複數選擇。
- 複數：`en` 用 `[one]` / `*[other]`；`zh-Hant` 與 `ja` 只有 `*[other]`，但保留 selector 結構以維持 key 與變數一致。
- 含 HTML 的字串：不放 HTML 進 `.ftl`。需要強調或連結的句子拆成多個 key，或用變數插入已轉義的片段（例如 `$command` 由模板包 `<code>`）。askama 預設轉義，所有翻譯字串當純文字處理。
- 日期：一律 `YYYY-MM-DD`（UTC），由程式格式化後傳入。
- `zh-Hant` 為定稿語言之一（與 `en`）；`ja` 檔頭標註「機器翻譯，待母語者校對」。
- 測試（7.7）：三份 key 集合相同；每個 key 的變數集合也應相同（建議加這條測試）。

## 10. Mockup 清單

> 視覺已由 `docs/console-ux/redesign/`（Landing、Overview、Agents 三頁與設計說明）取代；下列舊 mockup 只作為各頁狀態與文案的參考，樣式以正式的 `crates/web/static/console.css` 為準。

`docs/console-ux/mockup/index.html` 連到所有頁面：

| 檔案 | 狀態示範 |
|---|---|
| `login.html` | 登入（含 session 過期訊息） |
| `workspaces.html` | 多工作區清單 |
| `workspace-new.html` | 邀請碼表單（含錯誤） |
| `overview.html` | 上手進行中（3/6）+ bot 登記成功 flash |
| `overview-ready.html` | 設定完成、額度 82% 警示、模型不可用警示 |
| `overview.zh-Hant.html`、`overview.ja.html` | 同 `overview.html`，中 / 日字串長度驗證 |
| `setup.html` | 上手指南全步驟 |
| `bot-empty.html` | 未登記 + token 驗證錯誤 |
| `bot.html` | 已連線 + 邀請網址 + 排錯 |
| `bot-intent.html` | Message Content Intent 未開（狀態 Intent disabled） |
| `bot-invalid.html` | token 失效 |
| `servers.html` | 允許清單、bot 不在伺服器、未允許的伺服器、管理 role |
| `agents-empty.html` | Agent 空狀態 |
| `agents.html` | 列表（含停用、模型不可用） |
| `agent-new.html` | 建立表單（含驗證錯誤） |
| `agent-edit.html` | 編輯 + 危險區 + 成功 flash |
| `agent-delete.html` | 刪除確認 |
| `usage.html` | 本月用量、額度條、已刪除 Agent |
| `members.html` | owner 視角 |
| `members-admin.html` | admin 唯讀視角 |
| `settings.html` | owner 設定 + 危險區 |
| `workspace-delete.html` | 輸入名稱確認 |
| `suspended.html` | 停權 |
| `quota-exhausted.html` | 額度用盡的 overview |
| `not-found.html` | 404 |

## 11. 對既有設計文件的調整建議

1. **確認對話框改為確認頁**（D7 原寫 inline JS）：無 JS 可用、可加說明與輸入確認、螢幕閱讀器友善、URL 可測試。
2. **Bot 狀態新增 `intent_missing`**（D6 只處理 4004）：gateway 4014 時同樣不重試、設狀態，console 顯示專屬引導；登記時用 `GET /applications/@me` 的 flags 預先偵測。
3. **BotSupervisor 提供 guild 清單**：讓 console 顯示伺服器名稱、bot 是否在其中、一鍵允許，大幅降低「找 ID」的摩擦。
4. **介面用語 workspace / server**，內部仍為 tenant / guild。
5. **路徑**：工作區內使用 `/console/w/{ws}/…`。

## 12. Open questions（給 product owner）

1. **聯絡營運者的方式**：額度用盡、停權時要顯示什麼聯絡方式？建議在 `[console]` 加 `support_url` 或 `support_email`，未設定時只顯示「請聯絡平台營運者」。
2. **新增狀態 `intent_missing` 與 guild 清單**：是否接受 §11 的 2、3？若 v1 不做，清單第 2–4 項的偵測會變弱（只能靠文字說明）。
3. **邀請網址是否預設含 Attach Files**：目前設計含（permissions `309237746752`）；不含則為 `309237713920`。
4. **Bot 頭像**：顯示 Discord CDN 頭像會讓 console 對外載入圖片（隱私 / CSP 考量）。建議 v1 只顯示首字母頭像。
5. **工作區改名**：spec 未提及；本設計允許 owner 改名（刪除確認用名稱）。是否保留？
6. **admin 能否自行離開工作區**：spec 未定義，本設計未提供。
7. **歷史月份的額度**：不保存歷史額度，過去月份只顯示總額。是否需要？
8. **已刪除 Agent 的用量顯示**：建議 `model_usage` 加 slug 快照欄位，用量頁才能顯示原 Agent ID；否則只能顯示「已刪除的 Agent」。
9. **上限數值**：指示最長 32,000 字元、每工作區最多 20 個允許的伺服器、邀請碼 5 次失敗鎖 15 分鐘，請確認或調整。
10. **額度警示門檻**：80% 是否合適？是否需要 Discord 端也提醒（目前 Discord 回覆不在範圍）？
11. **新增成員只能是 admin**：spec 寫「新增 admin」，要提升為 owner 需新增後再變更角色。是否允許新增時直接選 owner？
12. **日文文案**：需要母語者校對 `ja/console.ftl` 的時程與負責人。
