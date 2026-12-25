# Discord 設定

平台是託管的多租戶服務。每個**工作區**（workspace，內部稱 tenant）有兩種使用 Discord 的方式（**bot 模式**）：

- **`shared` 模式（共用 bot，建議）**：使用平台提供的共用 Discord bot。工作區管理者在 console 按一次 **加入 Discord**（Join Discord），在 Discord 選擇伺服器並授權，伺服器就**認領**（claim）給這個工作區，不需要建立 bot 或處理 token。平台啟用共用 bot 後，新的工作區預設就是這個模式。
- **`own` 模式（自帶 bot，進階）**：工作區在 console 登記**自己建立的 Discord bot** 的 token。平台為這個工作區維持一條獨立的 Discord 連線，只處理你允許的**伺服器**（server，Discord API 稱 guild）。適合想要自訂 bot 名稱與頭像，或共用 bot 名額已滿的情況。

模式由資料決定：登記了自己 bot 的工作區是 `own`，沒有登記的是 `shared`。兩種模式都只會綁定到你的工作區的 Agent；可以隨時切換，channel 綁定、Agent 與對話都會保留（見「切換 bot 模式」）。平台沒有啟用共用 bot 時，console 不會顯示 **加入 Discord**，工作區只能登記自己的 bot（下方 B 部分）。

本文件分三部分：營運者如何設定共用 bot（A）、工作區管理者如何一鍵加入（從「一鍵加入 Discord」開始）、以及進階的自帶 bot（B）。console 的 **Setup** 頁（`/console/w/{workspace}/setup`）依模式顯示 3 步或 6 步的逐步說明，並自動偵測每一步是否完成；頁面與文案的完整設計見 [console-ux.md](console-ux.md)。

> 前置條件：你已用 Discord 帳號登入 console，並用營運者提供的邀請碼建立了工作區（或已被加入為成員）。

## A. 營運者：設定平台共用 bot

共用 bot 沿用 console 登入用的**同一個 Discord application**（`[console] client_id`），完整的部署步驟見 [deployment.md](deployment.md)「6. 平台共用 bot」，設定鍵見 [configuration.md](configuration.md) 的 `[shared_bot]`。在 Discord Developer Portal 需要做的事：

1. 打開 console 的 application → **Bot**，建立 bot，按 **Reset Token** 取得 token。token 放進環境變數 `DISCORD_BOT_TOKEN`（共用 bot 專用，並備份到 Bitwarden），不要寫進設定檔。
2. 同一頁的 **Privileged Gateway Intents** 開啟 **Message Content Intent** 並 **Save Changes**。沒有開啟時，平台啟動時會記錄錯誤並停用共用 bot（`own` 模式的工作區不受影響）。
3. **OAuth2 → Redirects** 新增**第二個** redirect URI：`https://<public_url>/console/discord/install/callback`（第一個是登入用的 `/console/auth/callback`）。一鍵安裝使用 OAuth2 authorization code grant（scope `bot applications.commands`），沒有登記這個 URI 時，Discord 會拒絕安裝。
4. 在 `agents.toml` 加入：

   ```toml
   [shared_bot]
   enabled = true
   max_guilds = 90
   ```

   `max_guilds` 是共用 bot 可認領的 server 總數。名額滿時 console 不再顯示 **加入 Discord**，改為引導工作區登記自己的 bot；已認領的 server 不受影響。
5. **超過 100 個 guild 前的驗證**：Discord 規定未驗證的 bot 最多加入 100 個 guild，而且 Message Content 是 privileged intent，也需要另外申請核准。`max_guilds` 的預設值 90 就是為了擋在這個上限以內；接近上限前，請在 Developer Portal 的 **App Verification** 提出 bot 驗證與 Message Content Intent 的申請，通過後再調高 `max_guilds`。

共用 bot 的 token 不會出現在日誌、console 頁面或任何租戶看得到的地方；平台共用 bot 的 token 也不能被登記成任何工作區自己的 bot（會得到與「已被使用」相同的錯誤）。

## 一鍵加入 Discord（`shared` 模式）

（console：Setup → Step 1 `#join`；側欄 **Servers** 頁 `/console/w/{workspace}/servers` 的 **加入 Discord**）

1. 在 Setup 或 Servers 頁按 **加入 Discord**（`GET /console/w/{workspace}/discord/install`）。console 會導向 Discord 的授權頁。
2. 在 Discord 選擇伺服器並同意權限（與下方第 4 步列出的權限相同）。需要該伺服器的「管理伺服器」權限。
3. 完成後回到 console 的 Servers 頁，伺服器出現在 **你的 server** 清單中，slash commands 約 1 分鐘內出現在該伺服器。
4. 建立 Agent，並在該伺服器的 channel 以 `/agent bind` 綁定（同下方第 6 步）。

說明：

- 一個伺服器在共用 bot 上**只屬於一個工作區**。伺服器已被其他工作區認領時，安裝會被拒絕，console 只說明「已由其他工作區使用」，不會透露是哪個工作區；共用 bot 不會被移出該伺服器。
- 同一個工作區重複安裝同一個伺服器時，認領不變，console 顯示它已在清單中。
- 每個工作區最多 20 個伺服器（與 `own` 模式的允許清單相同）。超過上限、或共用 bot 名額已滿時完成的安裝會被拒絕，共用 bot 會離開該伺服器。
- 在 Discord 授權頁按取消時，console 回到 Servers 頁並說明未完成安裝。
- 安裝連結 10 分鐘內有效、只能使用一次，而且只能在發起安裝的同一個 console 登入 session 完成。
- `shared` 模式的 Servers 頁沒有輸入 server ID 的表單；伺服器只能用 **加入 Discord** 加入。
- **釋放**：在 Servers 頁對伺服器按 **釋放**（Release），確認後共用 bot 停止處理該伺服器、移除它的 slash commands 並離開。該伺服器的 channel 綁定會保留，之後重新加入時恢復生效；釋放後任何工作區都可以再加入它。
- 伺服器的管理員在 Discord 把共用 bot 踢出時，認領自動解除。
- Discord bot 頁（`/console/w/{workspace}/bot`）顯示「使用平台共用 bot」、共用 bot 的連線狀態與已加入的伺服器，不顯示任何 token。

### 私訊工作區

共用 bot 收到私訊時，依傳訊者決定交給哪個工作區：你只是一個 `shared` 模式工作區的 owner 時，直接交給該工作區的預設 Agent（見 console 的 Settings 頁）。同時是多個 `shared` 模式工作區的 owner 時，請在 console 的工作區清單（`/console/workspaces`）的 **私訊工作區** 選擇由哪個工作區接收你的私訊；尚未選擇時，bot 會回覆請你先到 console 選擇。這個選擇只影響你自己，不會影響同一工作區的其他 owner；只能選擇你擔任 owner、未停權的 `shared` 模式工作區。

排程結果以私訊送達時，`shared` 模式的訊息由共用 bot 送出，並在內容前標示工作區名稱。

### 切換 bot 模式

- **從共用改為自己的 bot**：在 Discord bot 頁展開 **改用自己的 bot（進階）**，依下方 B 部分登記 token。已認領的伺服器會轉為你的允許伺服器，共用 bot 離開這些伺服器；請把自己的 bot 邀請進去，channel 綁定由自己的 bot 繼續服務。
- **從自己的 bot 改為共用**：在 Discord bot 頁移除 bot，再以 **加入 Discord** 重新加入伺服器；原本允許的伺服器不會自動成為認領。
- 共用 bot 名額已滿時，Setup 頁的第一步會說明名額已滿，並連到自帶 bot 的 6 步說明（`/console/w/{workspace}/setup?mode=own`）。

## B. 進階：使用自己的 bot（`own` 模式）

以下第 1–5 步只適用於自帶 bot；第 6 步（建立 Agent 並綁定 channel）兩種模式都相同。

## 1. 建立 Discord application 與 bot

（console：Setup → Step 1 `#create`）

1. 開啟 [Discord Developer Portal](https://discord.com/developers/applications) → **New Application**，取一個名字（這會是 bot 在 Discord 顯示的名字），同意條款。
2. 左側選 **Bot**。
3. 建議關閉 **Public Bot**，避免別人把你的 bot 加到他們的伺服器。即使被加入，平台也會忽略不在你允許清單中的伺服器。

## 2. 開啟 Message Content Intent

（console：Setup → Step 2 `#intent`；Discord bot 頁 `#intent`）

1. 同一個 **Bot** 頁，往下到 **Privileged Gateway Intents**。
2. 開啟 **Message Content Intent**，按 **Save Changes**。

為什麼需要：沒有開啟時，bot 讀不到你提及它的訊息內容，Discord 也會以 close code 4014 拒絕 bot 連線。平台使用的 gateway intents 為 `GUILDS`、`GUILD_MESSAGES`、`MESSAGE_CONTENT`。

console 會在登記 token 時讀取 application 的 flags（`GATEWAY_MESSAGE_CONTENT` 或 `GATEWAY_MESSAGE_CONTENT_LIMITED`）判斷是否已開啟；連線被 4014 拒絕時也會標示。未開啟時 bot 狀態顯示 **Intent disabled**，且平台不會一直重試連線。到 Portal 開啟後，在 Discord bot 頁按 **重新檢查**（Check again）即可重新連線。

## 3. 複製 token 並在 console 登記

（console：Setup → Step 3 `#token`；或側欄 **Discord bot** 頁 `/console/w/{workspace}/bot`）

1. 在 Portal 的 **Bot** 頁按 **Reset Token**（可能需要 2FA），複製出現的 token。
2. 貼到 console 的 bot token 欄位並送出。

注意事項：

- token 等同 bot 的密碼：只貼在 console，不要貼到 Discord、設定檔或分享給別人。
- console 會先向 Discord 驗證（`GET /users/@me`、`GET /applications/@me`），通過後以平台主金鑰加密保存，之後只顯示 bot 名稱與遮罩後的 token；token 不會出現在畫面、錯誤訊息或日誌中。
- 常見錯誤：
  - **Discord didn't accept this token**：重新到 Portal 複製；按過 Reset Token 後舊 token 立即失效。
  - **This doesn't look like a bot token**：可能誤貼了 application ID 或 public key。
  - **This bot is already connected to another workspace**：同一個 bot 只能登記在一個工作區。請建立另一個 application，或先從另一個工作區移除（console 不會透露是哪個工作區）。
- 更換 token：在 Discord bot 頁貼上新 token。換成另一個 bot 時，舊 bot 會立即下線、新 bot 開始連線，channel 綁定保留，不需要重啟平台。
- 移除 bot：Discord bot 頁 → 移除（確認頁），bot 立即下線。

## 4. 邀請 bot 到伺服器

（console：Setup → Step 4 `#invite`；Discord bot 頁 `#invite`）

登記 token 後，console 會顯示邀請網址（含你的 application id）：

```
https://discord.com/oauth2/authorize?client_id={application_id}&scope=bot+applications.commands&permissions=309237746752
```

- **Scopes**：`bot`、`applications.commands`
- **Permissions** `309237746752`：
  - View Channels
  - Send Messages
  - Add Reactions
  - Read Message History
  - Attach Files
  - Create Public Threads
  - Send Messages in Threads

開啟網址、選擇伺服器並授權。需要該伺服器的「管理伺服器」權限；沒有的話請伺服器管理員開啟這個網址。

## 5. 在 console 允許伺服器

（console：Setup → Step 5 `#allow`；側欄 **Servers** 頁 `/console/w/{workspace}/servers`）

bot 只處理允許清單中的伺服器：

- bot 加入伺服器後，Servers 頁會列出「bot 已在這些伺服器，但尚未允許」，按 **允許** 即可。
- 也可以手動輸入 server ID：在 Discord 的 **使用者設定 → 進階** 開啟 **開發者模式**，對伺服器按右鍵 → **複製伺服器 ID**。
- 允許後平台會在該伺服器註冊 slash commands（伺服器範圍），通常 1 分鐘內出現；移除允許時會一併移除該伺服器的指令。
- 每個工作區最多 20 個允許的伺服器。
- 若某個允許的伺服器標示 **Bot not in server**，表示 bot 還沒被加入，可用該列的邀請連結加入。

不在允許清單的伺服器：提及 bot 不會有任何回應，也不會啟動 Agent（平台日誌會記錄工作區與該 server ID）；在那裡執行 slash command 會收到「This server isn't allowed for this bot」的提示。

### 管理者

能在 Discord 執行管理指令（`/agent`、`/schedule`）的人：

- 工作區的 console 成員（owner 或 admin，以 Discord user id 對應）；
- 或在該伺服器擁有工作區設定的**管理 role** 的人（Servers 頁的「管理 role」區塊，以 role ID 加入；role 只在它所屬的伺服器有效）。

## 6. 建立 Agent 並綁定 channel（兩種模式相同）

1. 在 console 的 **Agents** 頁建立 Agent，記下它的 **Agent ID**（例如 `writer`）。
2. 到要讓 Agent 回答的 text channel，執行（管理者）：

   ```
   /agent bind agent:writer
   ```

   一個 channel 只綁一個 Agent；`/agent unbind` 解除綁定。只能綁定**本工作區**的 Agent：輸入其他工作區的 Agent ID 與輸入不存在的 ID 一樣，會回覆 `Unknown agent`。
3. 在該 channel **提及 bot**（或提及 Discord 自動為 bot 建立的同名 role）並發問 → bot 以該訊息建立 thread 並在 thread 中回覆。之後在 thread 內直接回覆（不需提及）即延續同一個對話。

## 指令一覽

| 指令 | 權限 | 說明 |
|---|---|---|
| `/agent bind agent:<id>` | 管理者 | 把目前 channel 綁定到本工作區的 Agent |
| `/agent unbind` | 管理者 | 解除綁定 |
| `/schedule add/list/pause/resume/delete/run` | 管理者 | 見 [scheduling.md](scheduling.md) |

非管理者執行管理指令會收到只有自己看得到的拒絕訊息。Discord 端的回覆一律為英文。Google Drive 與 Google Calendar 沒有 Discord 指令，請在 console 的 Agent「Google 服務」分頁設定（見 [google-drive-setup.md](google-drive-setup.md)、[google-calendar-setup.md](google-calendar-setup.md)）。

## Bot 狀態

console 的 Discord bot 頁與側欄顯示 bot 的連線狀態：

| 狀態 | 意義 | 怎麼處理 |
|---|---|---|
| Connected | 已連線 | — |
| Connecting… | 剛登記、或暫時斷線後重連中（平台自動重試） | 等待；頁面每 5 秒更新 |
| Invalid token | Discord 拒絕 token（close code 4004，例如 token 被重設或撤銷）；平台不再重試 | 到 Portal Reset Token，貼上新 token |
| Intent disabled | Message Content Intent 未開啟（flags 缺少或 close code 4014）；平台不再重試 | 到 Portal 開啟後按「重新檢查」 |
| Not registered | 尚未登記 bot | 依第 1–3 步登記 |
| Not added to Discord yet | `shared` 模式、尚未加入任何伺服器 | 按 **加入 Discord** |

工作區被營運者停權時，bot 會下線；恢復後自動重新連線。一個工作區的 bot 出問題不會影響其他工作區。

## Bot 沒有回覆？

依序檢查（console 的 Discord bot 頁底部也有同樣的清單）：

1. bot 狀態是 **Connected**。
2. Message Content Intent 已開啟。
3. 該伺服器在 Servers 頁的允許清單中，且 bot 在該伺服器。
4. channel 已執行 `/agent bind`。在未綁定的 channel 提及 bot 會收到「This channel is not bound to an agent yet」。
5. 有提及 bot（或在 bot 開的 thread 內回覆）。
6. Agent 已啟用、模型可用。
7. 本月額度未用盡。

## 行為說明

- Agent 執行期間 thread 會顯示「正在輸入」。
- 超過 Discord 單則上限的回覆會拆成多則訊息。
- 訊息附件會存到該 Agent 工作目錄的 inbox，並告知 Agent 路徑。
- 附件中的圖片（依檔案內容判斷為 JPEG、PNG、GIF、WebP）另外**直接給模型看**，Agent 不需要用工具開檔；原始檔仍在 inbox，Agent 也能用工具處理。每則訊息最多 `[limits] images_per_message` 張（預設 5），超過的、超過 20 MB、尺寸過大（超過 4,000 萬像素或任一邊超過 10,000 px）或無法讀取的圖片不會給模型看，訊息中會註記原因，Agent 會視需要告知使用者。大圖會先縮到長邊 1568 px 再送出（GIF 只取第一格）。對話之後的追問仍看得到先前的圖片（每次呼叫最多 `image_history_max` 張，預設 10）；Agent 的模型不支援圖片時，Agent 會被告知看不到並轉告使用者。
- 圖片會以 input token 計費（每張縮圖後約 1,600 token 以內），計入用量與額度；同一對話之後的每次模型呼叫都會重送歷史中的圖片（多半是 prompt cache 讀取）。
- Agent 的回覆不會 ping 任何使用者、role 或 @everyone。
- bot **只處理工作區 owner 的私訊**：owner 的私訊交給工作區的預設 Agent；其他人的私訊不會啟動 Agent，也不會收到回覆。共用 bot 依「私訊工作區」決定交給哪個工作區（見上方）。bot 也會主動私訊排程結果給排程的收件人，見 [scheduling.md](scheduling.md)。

## 排程提案卡片

Agent 在對話中提出排程變更（新增、修改、刪除、恢復）時，不會直接生效，而是在該 thread 送出一張**提案卡片**：

- 卡片內容：提案種類、完整 prompt、cron、時區、送達位置（channel 或「Direct message to 某人」）、下一次執行時間、提出者；修改類提案以 `修改前 → 修改後` 顯示有變動的欄位，prompt 有變動時分別列出修改前後。prompt 太長超過 Discord embed 上限時，卡片會截短並註明完整內容請到 console 查看。
- 卡片下方有 **Approve**／**Reject** 按鈕（`custom_id` 為 `schedule-proposal:<提案 ID>:approve|reject`）。
- 只有**管理者**（與管理指令相同的規則：工作區 console 成員，或在該伺服器擁有管理 role 的人）按下才會生效；其他人按下只會收到只有自己看得到的「沒有權限」訊息，提案與卡片都不變。按鈕只對收到事件的 bot 所屬工作區的提案有效。
- 管理者按下後，卡片更新為最終狀態（Approved／Rejected by 誰、時間），按鈕移除。核准時若提案已不再有效（例如排程已被刪除、數量已達上限、channel 已解除綁定），卡片顯示「approved, but not applied」與原因，排程不會變動。
- 提案在 console 被核准或拒絕，或 24 小時內沒有人處理而過期時，bot 會更新卡片並在原 thread 回覆結果。之後再按舊卡片的按鈕，只會收到「已處理」或「已過期」的提示，卡片顯示最終狀態。
- bot 未連線時卡片無法更新；提案狀態以資料庫為準，仍可在 console 查看與處理。
