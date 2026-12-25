# Console UX 審查（task 7.8）

> 對照基準：`docs/console-ux.md`、`docs/console-ux/mockup/*.html`、`crates/web/locales/<lang>/console.ftl`。
> 審查日期：2026-11-01。審查範圍：實際啟動的 console（非 mockup），三種語系（`en`、`zh-Hant`、`ja`）× 桌機（1280px）與手機（360px）寬度，另抽樣深色模式。

## 1. 方法

### 1.1 Preview harness

`crates/web/examples/console_preview.rs` 以真正的 `console::router(ConsoleDeps)` 啟動 console，資料全部是假的：

- in-memory SQLite store；fake `BotStatusSource`（固定的連線狀態與 guild 清單）、fake `BotRegistration`（不儲存任何 token：太短 → `TokenFormat`，其他 → `TokenInvalid`）、只印出事件的 `TenantEventSink`；不連 Discord。
- 只綁定 `127.0.0.1`（預設 port 8091）。
- 七個工作區（固定 UUID `00000000-0000-4000-8000-0000000001xx`）涵蓋設計定義的狀態：

| 工作區 | 狀態 |
|---|---|
| Onboarding Co（`…101`） | 上手 3/6：token、intent、邀請完成，尚未允許伺服器 |
| Acme Studio（`…102`） | 設定完成、額度 82%、停用中的 Agent、模型不可用的 Agent、已刪除 Agent 的用量、admin 成員、未登入過的成員、bot 不在的允許伺服器、未允許的伺服器、管理 role |
| Quota Out Ltd（`…103`） | 額度用盡（102%） |
| Paused Partners（`…104`） | 停權 |
| Broken Bot Inc（`…105`） | bot token 失效 |
| Intent Missing GmbH（`…106`） | Message Content Intent 未開 |
| Empty Workspace with a Rather Long Name for Wrapping（`…107`） | 空工作區（無 bot、無 Agent、無用量），長名稱 |

**免 Discord 登入只存在於這個 example**：`/_preview/{persona}/{lang}/console/...` 會被改寫成 `/console/...`，並注入預先建立的 session cookie 與 `lang` cookie；`/_preview/{persona}/{lang}/post/console/...?a=b` 會以同源 form POST（帶 session 的 CSRF token）送出 query，用來產生驗證錯誤與 flash，303 會被導回 preview 前綴。`persona` 為 `owner`（Mei，所有工作區的擁有者）、`admin`（Ken，Acme Studio 的管理員）、`anon`（未登入）。production router 沒有任何 bypass。

```sh
cargo run -p agents-web --example console_preview
# http://127.0.0.1:8091/_preview/owner/zh-Hant/console/w/00000000-0000-4000-8000-000000000102
```

### 1.2 截圖

本機沒有 Chrome，所以用 `zenika/alpine-chrome:with-puppeteer` container 執行 `docs/console-ux/review/shoot.cjs`（puppeteer 在 container 內，主機不開 debugging port）：

```sh
docker run --rm --network host -e NODE_PATH=/usr/src/app/node_modules \
  -v "$(pwd)/docs/console-ux/review:/work" zenika/alpine-chrome:with-puppeteer \
  node /work/shoot.cjs /work/out [頁面名稱過濾]
# 深色模式：加 -e DARK=1；只拍部分語系：-e LANGS=en,ja
```

35 個頁面 / 狀態 × 3 語系 × 2 寬度 = 210 張全頁截圖，每張同時檢查頁面是否橫向捲動（修正前後皆為 0）。repo 只保留問題相關的截圖：

- `review/before/`：修正前，對應下表「截圖」欄。
- `review/after/`：修正後重拍（深色模式兩張為修正前拍攝，深色樣式本身未修改）。

**環境限制**：container 內的字型（Noto 系列）沒有 650 字重，所以截圖中標題看起來是一般字重；`word-break: auto-phrase` 在此 Chromium 版本不支援，日文偶有不理想的斷行（例如「お / 問い合わせ」）。這兩點在使用者的 macOS / Windows 瀏覽器不會以同樣方式出現，未列為問題。

## 2. 整體評價

實作與 mockup 高度一致：資訊架構、文案 key、狀態徽章、確認頁、錯誤摘要（`role="alert"` + autofocus）、欄位 `aria-describedby`、skip link、深色模式皆依設計完成；三語系文案沒有未翻譯的字串，也沒有 key 外洩到畫面。問題集中在**窄欄寬下的斷行**、**手機 header 高度**、**支援連結的呈現**與**狀態退化時的引導文字**。

## 3. 問題清單

嚴重度：**高** = 阻擋任務或誤導；**中** = 明顯影響理解、可用性或無障礙；**低** = 細節。

| # | 嚴重度 | 頁面 | 語系 / 寬度 | 問題 | 截圖（修正前 → 後） | 修正 | 狀態 |
|---|---|---|---|---|---|---|---|
| U1 | 中 | Overview、Setup（清單） | 全部 / 手機 | 步驟狀態在字中間斷行：「· To / do」、「· 已 / 完成」 | `before/overview-empty.en.phone.png` → `after/overview-empty.en.phone.png` | `.step-status { white-space: nowrap }` | 已修正 |
| U2 | 中 | 所有工作區頁 | 全部 / 手機 | header 在 360px 變成三列（品牌＋切換器 / 語系＋帳號），長工作區名稱被截斷，內容前約 320px 都是導覽 | `before/overview-empty.en.phone.png` → `after/overview-bot-invalid.ja.phone.png` | 手機時工作區切換器改為獨立的滿寬第二列（CSS `order`），header 固定兩列，名稱可顯示更長 | 已修正 |
| U3 | 中 | Overview、Usage（額度用盡）、停權頁 | 全部 | `support_url` 以裸網址顯示在警示框外、沒有說明文字，手機上在網址中間斷行 | `before/overview-quota-exhausted.en.desktop.png`、`before/suspended.zh-Hant.phone.png` → `after/overview-quota-exhausted.zh-Hant.desktop.png`、`after/suspended.zh-Hant.phone.png` | 移入額度用盡警示框內，改為按鈕「Contact the platform operator / 聯絡平台營運者 / プラットフォーム運営者に問い合わせる」（新 key `common-contact-operator`），新分頁開啟並附 `common-opens-new-tab` | 已修正 |
| U4 | 中 | 側欄（額度用盡） | 全部 | Usage 旁的「!」是 `aria-hidden`，沒有替代文字；螢幕閱讀器使用者得不到額度用盡的提示 | `before/overview-quota-exhausted.en.desktop.png` | 加 visually-hidden 文字 `alert-quota-exhausted-title` | 已修正 |
| U5 | 中 | Overview、Setup（清單） | 全部 | 已完成的步驟**退化**時，主要按鈕仍是第一次設定的文字：token 失效顯示「Register bot」、intent 關閉顯示「Check again」（但只是連結，不會重新檢查） | `before/overview-bot-invalid.zh-Hant.desktop.png`、`before/overview-intent.ja.desktop.png` → `after/overview-bot-invalid.ja.phone.png` | 問題狀態改用與警示相同的動作：token →「Update token」連到 `/bot#token`；intent →「Show me how」連到 `/setup#intent` | 已修正 |
| U6 | 中 | Setup | 全部 | 第 4 段「把 bot 加入你的伺服器」沒有步驟圖示與狀態徽章，其他 6 段都有，看起來像是不屬於流程的區塊 | `before/setup.en.desktop.png` → `after/setup.en.desktop.png` | 共用的 invite 區塊在 setup 中顯示 guide 第 4 段（清單第 3 項）的圖示與狀態；bot 頁維持原樣 | 已修正 |
| U7 | 中 | Overview、Usage（金額） | ja / 桌機與手機 | `usage-quota-used` 為「$50.00 のうち $41.01」：額度在前、已用在後，大字在三欄卡片中就換行，主要數字被擠到第二行 | `before/overview-intent.ja.desktop.png`、`before/usage-exhausted.ja.phone.png` → `after/overview-bot-invalid.ja.phone.png`、`after/usage-exhausted.ja.phone.png` | ja 改為 `{ $amount } / { $quota }`（與 zh-Hant 一致，變數不變） | 已修正 |
| U8 | 中 | Agent 列表 | ja、zh-Hant / 桌機 | 模型 ID 在連字號處斷開（`claude-sonnet-` / `5-5`），「編集」與「無効にする」上下錯位 | `before/agents.ja.desktop.png` → `after/agents.ja.desktop.png` | 表格中的等寬識別碼與日期 `nowrap`；桌機時動作列不換行 | 已修正 |
| U9 | 中 | 成員 | 全部 / 桌機 | 加入日期在連字號處斷開（`2026-11-` / `01`） | `before/members.zh-Hant.desktop.png` → `after/members.zh-Hant.desktop.png` | 日期欄 `class="date"`（`nowrap`） | 已修正 |
| U10 | 中 | 設定（admin 視角） | 全部 | 唯讀的工作區名稱欄位提示寫「之後可以修改」，但 admin 不能修改，也沒說明原因 | `before/settings-admin.ja.desktop.png` → `after/settings-admin.ja.desktop.png` | admin 時提示改為 `common-error-owner-only`（「只有工作區擁有者可以執行此操作」） | 已修正 |
| U11 | 中 | 所有表單 | 全部 | 輸入框邊框 `--color-border-strong` #9aa1ad 對白底只有 2.6:1，低於 WCAG 1.4.11 的 3:1 | — | 淺色改 #808794（3.6:1），深色改 #6b7383（3.7:1）；mockup 的 `console.css` 同步 | 已修正 |
| U12 | 中 | 伺服器與 role | 全部 | 「新增 role」表單沒有標題、沒有卡片，直接接在 role 表格下方，看不出和上面表格的關係；與「用 ID 新增伺服器」的卡片不一致 | `before/servers.en.desktop.png` → `after/servers.en.desktop.png` | 包成卡片並加標題（沿用 `roles-add-submit`） | 已修正 |
| U13 | 低 | Setup | zh-Hant、ja / 手機 | 長的段落標題把步驟圖示擠到單獨一行（flex 換行） | `after/setup.ja.phone.png` | 標題改為 block、圖示 inline，標題文字在圖示旁換行 | 已修正 |
| U14 | 低 | Overview、Setup | 全部 | `<progress>` 沒有可及名稱 | — | `aria-label` 為進度文字（例如「已完成 3 / 6」） | 已修正 |
| U15 | 低 | Bot | 全部 | 狀態徽章出現兩次（卡片標題與「狀態」列） | `after/bot-connected.en.desktop.png` | — | 未修正 |
| U16 | 低 | 工作區清單 | 全部 | 規格寫「整列為連結」，實作只有名稱是連結 | `after/workspaces.zh-Hant.desktop.png` | — | 未修正 |
| U17 | 低 | Overview | 全部 | 警示順序：額度 82%（warning）排在模型不可用（danger）之前；規格的列舉順序如此，但「依嚴重度」應 danger 優先 | `after/overview-ready.ja.phone.png` | — | 未修正（需 product 確認） |
| U18 | 低 | Overview | 全部 | Bot 卡片沒有 `@username`（mockup 有）；目前 `BotInfo` 只有顯示名稱 | `after/overview-onboarding.en.desktop.png` | — | 未修正（需要後端資料） |
| U19 | 低 | Overview | 全部 | 沒有 Agent 時，Agents 卡片只有「查看所有 Agent」，可直接給「建立 Agent」 | `after/overview-empty.en.phone.png` | — | 未修正 |
| U20 | 低 | 用量 | 全部 / 手機 | 表格在自己的容器內橫向捲動（符合規格），但沒有「可捲動」的視覺提示；Agent 欄未固定 | `after/usage-exhausted.ja.phone.png` | — | 未修正 |
| U21 | 低 | 刪除工作區 | 全部 | 確認欄位 label 中的工作區名稱沒有加粗（規格寫 **{ $name }**） | `after/workspace-delete-error.zh-Hant.phone.png` | — | 未修正 |
| U22 | 低 | Agent 表單、Setup | 全部 | 提示中的 `/agent bind agent:<id>`、`/drive connect` 是純文字，未以 `<code>` 呈現（文案不含 HTML，需拆 key） | `after/agent-new-errors.zh-Hant.desktop.png` | — | 未修正 |
| U23 | 低 | Setup | 全部 | 尚無 Agent 時，綁定範例指令用預設的 `writer`，可能讓人以為已有這個 Agent | `after/setup.en.desktop.png` | — | 未修正 |

## 4. 已確認沒問題的項目

- **流程**：登入 → 工作區 → 上手清單 → 各頁的連結與 `?from=setup` 回跳；破壞性操作全部走確認頁；admin 看不到 owner 操作並有說明。
- **文案**：三語系無未翻譯字串、無 key 外洩、無變數未代入；英文最長的按鈕（「Invite bot to this server」）與日文片假名長詞都能換行，無溢出。zh-Hant 用詞與 `docs/console-ux.md` §2 一致（工作區、伺服器、擁有者、管理員）。
- **錯誤狀態**：工作區建立、bot token、伺服器 ID、Agent 表單、刪除確認的錯誤摘要與欄位錯誤一致；摘要載入即取得 focus。
- **空狀態**：Agent、用量、伺服器清單都有標題、說明與主要動作。
- **深色模式**：所有語意色在深色背景上 ≥ 6.8:1；徽章、警示、表單錯誤皆可辨識（`after/overview-ready.en.desktop.dark.png`、`after/agent-new-errors.en.phone.dark.png`）。
- **對比**：主要文字、muted 文字、連結、徽章、警示、主要 / 危險按鈕在淺色與深色模式皆 ≥ 4.5:1（以 token 計算）。
- **手機**：210 張截圖無頁面橫向捲動；寬表格（Agent、伺服器、成員）在 640px 以下轉為卡片。

## 5. 修改的檔案

- `crates/web/templates/console/`：`base.html`、`overview.html`、`usage.html`、`suspended.html`、`setup.html`、`invite.html`、`members.html`、`settings.html`、`servers.html`
- `crates/web/src/console/workspace.rs`（清單問題狀態的動作、`AlertView::quota_exhausted`、`SetupPage::invite_step`）、`crates/web/src/console/bot.rs`（`BotPage::invite_step`）
- `crates/web/static/console.css` 與 `docs/console-ux/mockup/console.css`（保持相同）
- `crates/web/locales/*/console.ftl` 與 `docs/console-ux/locales/*/console.ftl`（保持相同）：新增 `common-contact-operator`；ja `usage-quota-used`
- 新增 `crates/web/examples/console_preview.rs`、`docs/console-ux/review/shoot.cjs`

## 6. Verification round 1

> 第二位設計者獨立驗證（未參與上述審查與修正）。分支 `mt/ux-test1`（基於 `mt/ux-review`），2026-11-01。

### 6.1 方法

- 自行啟動 preview：`cargo run -p agents-web --example console_preview -- --port 8191`，以 `shoot.cjs`（`PREVIEW_BASE=http://127.0.0.1:8191`）重拍全部 35 個頁面 / 狀態 × 3 語系 × 2 寬度 = 210 張，另以 `DARK=1` 拍 overview 全部狀態與 agents / agent 相關頁（共 99 張）。截圖未放進 repo（與 `after/` 內容相同）。
- 210 張皆無頁面橫向捲動；HTTP 狀態符合預期（200 / 422 驗證錯誤 / 404）。
- 以腳本比對每頁 en 與 zh-Hant、ja 的所有文字節點與 `aria-label` / `title`：與英文相同的字串只有種子資料（工作區、Agent、bot、使用者名稱、指示內容）、模型 ID，以及刻意保留的 Discord 介面名稱（`Message Content Intent`、`Google Drive`；zh-Hant 的 `Discord bot`、`Bot token` 依 §2 用詞）。沒有 Fluent key 外洩。
- `grep -rn preview crates/web/src`：無結果。`crates/web/src` 相對 `mt/ux-review` 的基準只改了 `bot.rs`（`BotPage::invite_step`）與 `workspace.rs`（清單退化動作、`AlertView::quota_exhausted`、`SetupPage::invite_step`），都是顯示用；免 Discord 登入（`/_preview/...`、預建 session）只存在於 `crates/web/examples/console_preview.rs`，production router 沒有 bypass。

### 6.2 高 / 中問題逐項確認

| # | 結果 | 依據（重拍） |
|---|---|---|
| U1 | 已修正 | `overview-empty.en.phone`、`overview-bot-invalid.ja.phone`：「· To do」「· 未完了」不再於字中斷行 |
| U2 | 已修正 | 三語系手機 header 固定兩列，工作區切換器為滿寬第二列，長名稱以省略號收尾 |
| U3 | 已修正 | overview / usage 額度用盡警示內有「聯絡平台營運者」按鈕；停權頁為主要按鈕；無裸網址 |
| U4 | 已修正 | 側欄 Usage 的「!」旁有 visually-hidden 文字（HTML 確認） |
| U5 | 已修正 | token 失效 →「トークンを更新 / 更新 token」；intent 關閉 →「手順を見る」（`/setup#intent`） |
| U6 | 已修正 | `setup.en.desktop`：第 4 段有 ✓ 圖示與「Done」徽章 |
| U7 | 已修正 | ja 顯示「$41.01 / $50.00」，三欄卡片不換行 |
| U8 | 已修正 | `agents.ja.desktop`：模型 ID 不斷行，「編集」與「無効にする」同列 |
| U9 | 已修正 | `members.zh-Hant.desktop`：日期 `2026-11-01` 不斷行 |
| U10 | 已修正 | `settings-admin.ja.desktop`：提示為「この操作はワークスペースのオーナーのみ実行できます。」 |
| U11 | 已修正 | `console.css` 淺色 `--color-border-strong: #808794`、深色 `#6b7383`；mockup CSS 相同 |
| U12 | 已修正 | `servers.*`：「新增 role」為獨立卡片並有標題 |

### 6.3 新發現（皆為低嚴重度，未阻擋）

| # | 嚴重度 | 頁面 | 語系 / 寬度 | 問題 | 建議 |
|---|---|---|---|---|---|
| V1 | 低 | Overview（intent 關閉） | 全部 | 警示文字寫「…然後選擇『重新檢查』」，但 overview 警示上的按鈕是「Show me how」，「重新檢查」按鈕在連過去的 `/setup#intent`；一步之遙，不致卡住 | 在警示加次要按鈕「Check again」（POST `/bot/recheck`），或改寫文案 |
| V2 | 低 | 所有工作區頁 | 全部 / 桌機 | 桌機 header 的工作區切換器在約 220px 就截斷（「Empty Workspace with a Ra…」），右側仍有大量空間；`aria-label` 有完整名稱 | 桌機放寬 `max-width`（例如 360px） |
| V3 | 低 | 停權頁 | 全部 | §7.14 寫「保留工作區切換器」，實作與核准的 mockup 皆無；頁面有「前往工作區清單」連結可替代 | 依 mockup 維持，或在 §7.14 改寫規格 |
| V4 | 低 | 伺服器與 role | 全部 | 「新增 role」卡片標題字級比「以 ID 新增伺服器」小（h3 對 h2 視覺），兩張同類卡片不一致 | 統一標題層級 |
| V5 | 低 | 編輯 Agent | 全部 | §7.6 的 metadata「最後修改者」未顯示，只有建立日期 | 需要後端資料，列入後續 |

既有低嚴重度項目（U15–U23）重拍後狀態不變，仍為未修正。

### 6.4 結論

所有高 / 中問題（U1–U12）確認已修正，未發現新的高 / 中問題；`cargo test --workspace --no-fail-fast` 全數通過（第一次執行時 `agents-agent-loop` 的 `timeout_removes_container_and_next_message_runs_in_a_fresh_one` 失敗一次，重跑通過；這是 track X 處理中的 container 清理 race，與 console 無關）。
