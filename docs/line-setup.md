# LINE 設定（平台共用官方帳號）

本文件給**營運者**：建立並接上平台共用的 LINE 官方帳號（Official Account，OA）。租戶端的使用方式（認領群組、連結 owner 的 LINE 帳號）在 console 的 LINE 頁面。

標示「（未驗證）」的是 LINE 平台行為，寫文件時尚未以實際帳號或帳單確認；上線前請以 LINE 後台與實際用量為準。

## 共用 OA 是什麼

整個平台只有**一個** LINE OA（一個 Messaging API channel），所有租戶共用：

- **群組**：租戶在 console 的 LINE 頁面產生一次性認領碼（10 分鐘過期），把 OA 加進 LINE 群組後，在群組中 @OA 並貼上認領碼，這個群組就歸屬於該工作區。之後在群組中 @OA 的訊息由該工作區的 Agent 回覆。一個群組只屬於一個工作區。
- **1:1**：帳號綁定 LINE 的工作區 owner（用 LINE 登入 console，或在帳號頁綁定 LINE；見「LINE Login」一節）可以在 1:1 使用工作區的預設 Agent。擁有多個工作區時，由帳號的私訊工作區決定。
- 平台用 LINE 事件中的群組 ID，或 LINE user ID 所綁定的帳號，逐事件決定租戶；訊息內容不會決定租戶（認領碼只用來建立認領本身）。舊版的 1:1 連結碼已移除，1:1 送出的碼視為一般訊息。

啟用與限額欄位見 [configuration.md](configuration.md) 的 `[line]`。

## 1. 建立 OA 與 Messaging API channel

1. 到 [LINE Official Account Manager](https://manager.line.biz/) 建立官方帳號。
2. 到 [LINE Developers Console](https://developers.line.biz/console/)：建立（或選用）一個 **Provider**，正式環境使用同一個 provider。
3. 在 provider 下建立 **Messaging API channel**，並連結到上一步的官方帳號（也可以在 Official Account Manager 的「設定 → Messaging API」啟用，之後在 Developers Console 出現）。
4. **開發環境請另外建立一個 dev OA 與 channel**。一個 channel 只有**一個** webhook URL，prod 與 dev 共用同一個 channel 時，webhook 只能指向其中一邊，另一邊會收不到事件。

## 2. Webhook

在 Developers Console 該 channel 的 **Messaging API** 分頁：

1. **Webhook URL** 設為 `https://<public_url>/webhooks/line`
   - prod：`https://agents.example.com/webhooks/line`
   - dev：`https://agents-dev.example.com/webhooks/line`（經 [dev-tunnel.md](dev-tunnel.md)，dev OA 的 channel）
2. 開啟 **Use webhook**。
3. 開啟 **Webhook redelivery**（建議）。原因見下方「重新啟動與 webhook redelivery」。
4. 按 **Verify**，應顯示成功。平台需要已啟動、`[line]` 已啟用且憑證正確，Verify 才會通過（簽章錯誤回 401，見疑難排解）。

> **external 模式**：若 `[ingress] mode = "external"`（見 [deployment.md](deployment.md) 的「拆成 ingress 與 worker 兩個 service」），LINE webhook 由獨立的 `agents-ingress` 接收，Cloudflare tunnel 必須有 path 規則 `/webhooks/line` -> `http://localhost:8081`，且排在 `localhost:8080` 的 catch-all 之前。Webhook URL 不變。

### 重新啟動與 webhook redelivery

平台收到 webhook 時，會先把事件存進資料庫，存好才回應 200；無法保存時回應 500。重新啟動時：

- **等待執行結束期間**（drain，最長約 `limits.run_timeout_secs`）：webhook 照常保存事件並回應 200，但不處理。新程序啟動後，依事件時間順序補處理，見 [deployment.md](deployment.md) 的「重新啟動時的 LINE 訊息」。
- **舊程序關閉 listener 到新程序開始監聽的那幾秒**：LINE 打不到平台，這段期間的事件只能靠 LINE 重送。

在 external 模式下，worker（`agentsd`）重啟不影響接收，事件照常存進 queue；redelivery 只剩 `agents-ingress` 自己重啟的空窗需要。

開啟 **Webhook redelivery** 後，LINE 會在平台沒有回應 200（無法連線或回應 500）時重送事件，涵蓋上述空窗與保存失敗的情況。平台以 webhook event id 去重，紀錄存在資料庫，重啟前後都有效，所以重送的事件只會處理一次。去重紀錄保留 `[line] event_retention_days`（預設 7 天）。

## 3. Official Account Manager 設定

新建立的官方帳號預設值與平台需要的**剛好相反**（2026-11-08 dev 實測：歡迎訊息開、自動回應開、Webhook 關、不接受加入群組），四項都要改。

在「設定」→ **帳號設定** →「功能切換」：

- **加入群組或多人聊天室**：選「接受邀請加入群組或多人聊天室」，否則 OA 會被 LINE 直接移出群組。LINE Developers 的 Messaging API 分頁中「Allow bot to join group chats」也連到這個設定。

在「設定」→ **回應設定**（Response settings）：

- **Webhook**：開啟（預設關閉；關閉時平台收不到任何事件）。
- **自動回應訊息**（Auto-reply messages）：關閉（預設開啟）。
- **加入好友的歡迎訊息**（Greeting messages）：關閉（預設開啟），歡迎與說明由平台以 reply 送出。
- **聊天**（Chat）：關閉。所有訊息由平台處理，不需要用 Official Account Manager 的聊天介面回覆。

否則 LINE 會在平台之外自動回覆，與 Agent 的回覆混在一起。聊天模式請使用 Bot 模式（Webhook）。

## 4. 憑證

1. **Channel secret**：Developers Console 該 channel 的 **Basic settings** 分頁。
2. **Channel access token（long-lived）**：**Messaging API** 分頁最下方的 *Channel access token (long-lived)*，按 **Issue** 取得。

放進 `/etc/agents/agents.env`（權限 `0600`），**不要**寫進設定檔或版本控制，並備份到 Bitwarden：

```sh
# /etc/agents/agents.env
LINE_CHANNEL_SECRET=...
LINE_CHANNEL_ACCESS_TOKEN=...
```

設定檔加入（欄位說明見 [configuration.md](configuration.md)）：

```toml
[line]
enabled = true
```

重新啟動 `agentsd`。這兩個值不會出現在日誌、頁面或 CLI 輸出。

## 5. 啟動時的日誌

啟動時平台會呼叫 LINE 的 bot info 驗證 access token，並讀取 webhook endpoint 與 `public_url` 比對：

- token 無效（或缺少任一環境變數）：日誌記錄錯誤、**LINE 停用**，Discord 與 console 照常運作。
- `the LINE webhook URL does not match this platform's public URL`（warn，附 `configured` 與 `expected`）：Developers Console 的 Webhook URL 與這台平台的 `public_url` 不一致。常見原因是 dev 與 prod 共用了同一個 channel，或貼錯網址。只是警告，不會停用。
- `could not check the LINE webhook URL`（warn）：讀取 endpoint 失敗（網路或權限），不影響運作，請手動確認。
- 重新啟動前保存但尚未處理的事件，會在啟動後補處理，相關日誌見 [deployment.md](deployment.md) 的「重新啟動時的 LINE 訊息」。

## 6. 輪替 token 與 secret

- **Access token**：在 Developers Console 重新 **Issue**（或 Reissue），更新 `/etc/agents/agents.env` 與 Bitwarden，重新啟動 `agentsd`。（未驗證：重新核發是否立刻使舊 token 失效，以 console 的提示為準。）
- **Channel secret**：在 Basic settings 重設（Reissue），更新 `agents.env` 與 Bitwarden，重新啟動。重設後到重新啟動之間的 webhook 會因簽章不符被拒絕（401），請盡快完成。

認領與連結都存在資料庫，輪替憑證不需要租戶重新操作。

## 7. 費用

- **reply**（以事件附帶的 reply token 回覆）：免費（未驗證，請以 LINE 的計費說明為準）。reply token 的有效時間很短（LINE 未公布，約 1 分鐘）。執行結果不論跑多久都先試 reply，LINE 回報 token 無效時才改用 push。同一個群組連續觸發時，每則訊息的 token 各自保留，結果依序以各自的 token 回覆並引用該則訊息。
- **push**：計入 OA 方案的訊息則數額度。reply token 被 LINE 拒絕（例如執行太久）、排程送到群組、提案通知等都會使用 push，費用由平台（營運者）負擔。群組 push 可能**依群組成員數**計算則數（未驗證，請對照 LINE 帳單）。系統訊息（說明、認領與連結結果、`/new` 確認）只用 reply，沒有有效 token 就不送，不會花費 push。
- 平台以 `[line] max_groups` 與 `max_groups_per_tenant` 限制規模。

### push 用量紀錄

每次 push 都會寫一筆紀錄：租戶、Agent、對象種類（群組或使用者）、原因、則數，以及估計的接收人次（群組成員數取自快取，取不到時為空）。紀錄**不含** LINE id 與訊息內容；租戶被刪除後仍保留，方便對帳。

- 租戶：console 的用量頁面顯示本工作區的 LINE push 用量。
- 營運者：使用 operator CLI 的 LINE push 用量指令（指令名稱與參數見 [configuration.md](configuration.md) 的「營運者 CLI」）。

上線後建議每週把紀錄與 LINE 後台的實際用量對照，確認群組計費方式。日誌 `line: late reply accepted`（超過 `reply_window_secs` 仍成功的 reply）與 `line: reply token refused; pushing instead`（附 `age_ms`）可用來觀察 reply token 的實際有效時間。

## 8. LINE Login（console 以 LINE 登入）

console 的「以 LINE 登入」使用一個 **LINE Login channel**，與共用 OA 的 Messaging API channel 是不同的 channel，但**必須放在同一個 provider 底下**：

- 同一個 provider 底下，不論是 LINE Login 或 Messaging API channel，同一位使用者的 user id 相同；不同 provider 會是不同的 id。channel 建立後不能移到其他 provider。這是「用 LINE 登入」能直接對應到 OA 1:1 使用者的前提。（[Get user IDs](https://developers.line.biz/en/docs/messaging-api/getting-user-ids/)、[FAQ](https://developers.line.biz/en/faq/)）
- dev 與 prod 各一個 Login channel，callback URL 分別是 `https://agents-dev.example.com/console/auth/line/callback` 與 `https://agents.example.com/console/auth/line/callback`。
- **Basic settings → Linked LINE Official Account** 連結到同一個 provider 底下的 OA，登入時才能顯示「加入好友」選項（每個 channel 只能連結一個 OA，且操作者要同時是兩個 channel 的 admin）。
- 新 channel 的狀態是 **Developing**，只有 channel 的 Admin 與 Tester 能登入；prod 需要改成 **Published**，改了就**不能改回** Developing。Tester 要把自己的 LINE 帳號連結到 Business ID，用 Business ID 的 email 與密碼登入無法測試。
- 憑證：channel id 寫在設定檔，channel secret 放在 `LINE_LOGIN_CHANNEL_SECRET`（dev 的 `.env`、prod 的 `/etc/agents/agents.env`），並備份到 Bitwarden。

### 平台使用的端點（LINE Login v2.1，OpenID Connect）

來源：[Integrating LINE Login with your web app](https://developers.line.biz/en/docs/line-login/integrate-line-login/)、[LINE Login API reference](https://developers.line.biz/en/reference/line-login/)、[Add friend option](https://developers.line.biz/en/docs/line-login/link-a-bot/)（2026-11-19 讀取）。

| 步驟 | 端點 | 平台送出 | 平台使用的回應 |
|---|---|---|---|
| 授權 | `GET https://access.line.me/oauth2/v2.1/authorize` | `response_type=code`、`client_id`、`redirect_uri`（必須與登記的 callback 完全相同）、`state`、`scope=openid profile`、`nonce`；啟用共用 OA 時加 `bot_prompt=normal` | callback 成功：`code`（10 分鐘內、只能用一次）、`state`、`friendship_status_changed`（有帶 `bot_prompt` 且顯示了加好友選項時才有）；失敗：`error`（如 `ACCESS_DENIED`）、`error_description`、`state`。`client_id` 或 `redirect_uri` 無效時 LINE 不會導回 callback |
| 換 token | `POST https://api.line.me/oauth2/v2.1/token`（`application/x-www-form-urlencoded`） | `grant_type=authorization_code`、`code`、`redirect_uri`、`client_id`、`client_secret` | `id_token`（scope 含 `openid` 才有）；`access_token` 等平台不保存 |
| 驗證 ID token | `POST https://api.line.me/oauth2/v2.1/verify`（`application/x-www-form-urlencoded`） | `id_token`、`client_id`、`nonce` | `iss`、`sub`（LINE user id）、`aud`、`exp`、`nonce`、`name`；失敗時回 JSON，`error_description` 例如 `Invalid IdToken.`、`IdToken expired.`、`Invalid IdToken Audience.`、`Invalid IdToken Nonce.` |

平台另外自行檢查 `aud` 等於 Login channel id、`iss` 為 `https://access.line.me`。

**尚未由官方範例確認**（實作時以 dev 的實際回應為準）：`iss` 的確切值（文件只在錯誤說明中提到 `https://access.line.me`）、token 與 verify 端點錯誤回應的 HTTP 狀態碼與 JSON 欄位。

## 疑難排解

| 現象 | 可能原因 |
|---|---|
| Webhook 回 401、Verify 失敗 | `LINE_CHANNEL_SECRET` 錯誤（簽章驗證失敗）；或 channel 與 env 不是同一個（dev 與 prod 混用） |
| 沒有收到任何事件 | **Use webhook** 沒開、Webhook URL 錯誤、反向代理沒有轉發 `/webhooks/line`，或日誌有 URL 不一致警告 |
| Webhook 回 500，日誌有 `could not save LINE webhook events; answering 500` | 資料庫無法寫入（磁碟滿、權限、檔案損毀）。事件沒有保存；開啟 webhook redelivery 時 LINE 會重送 |
| 重新啟動後，訊息隔了幾分鐘才得到回覆（以 push 送出） | 正常：訊息在重新啟動期間收到，啟動後才補處理，reply 時效已過，所以改用 push（計入 push 用量） |
| 重新啟動後，某些訊息一直沒有回覆；日誌有 `skipped saved LINE events older than the replay limit` | 平台停機超過 `[line] replay_max_age_secs`（預設 30 分鐘），太舊的事件不再處理 |
| OA 在群組完全沉默 | 群組尚未**認領**；群組沒有**綁定 Agent**（在 console 的 LINE 頁面綁定）；訊息沒有 **@OA**（群組只回應提及 OA 的訊息）；工作區被停權 |
| 認領失敗 | 碼已過期（10 分鐘）或已使用；連續猜錯會被暫時鎖定（5 次 / 15 分鐘）；群組已由其他工作區使用；已達 `max_groups` 或 `max_groups_per_tenant` |
| 1:1 沒有回應 | 這個 LINE 尚未綁定任何帳號（OA 會回一則說明：用 LINE 登入 console 或在帳號頁綁定 LINE）；帳號不是任何有效工作區的 **owner**（OA 回覆沒有權限）；擁有多個工作區但沒選私訊工作區（OA 回覆請先到 console 選擇） |
| 已綁定 LINE，1:1 仍被當成未綁定 | LINE Login channel 與官方帳號**不在同一個 provider**：登入取得的 user ID 與 OA 1:1 收到的不同。channel 不能換 provider，需要在 OA 的 provider 底下重新建立 LINE Login channel |
| OA 在群組有自動回覆文字 | Official Account Manager 的自動回應或歡迎訊息沒有關閉 |
| OA 無法被加進群組，或被邀請後同一分鐘就「已離開群組」且沒有回任何訊息 | 沒有開啟「允許加入群組與多人聊天室」：LINE 會直接把 OA 移出群組，平台收不到 join 事件（2026-11-08 dev 實測） |
| 設定已開啟，OA 仍在被邀請後立刻「已退出群組」；日誌有 join 事件但 `sending a LINE notice failed … reply token is invalid or expired` | **一個群組同時只能有一個官方帳號**（第三方資料，未見 LINE 官方文件；2026-11-08 prod 實測吻合）：群組裡已經有別的 OA（例如 dev OA，或客戶公司自己的 OA）時，新加入的會被移出。先在 LINE 把原本的 OA 移出群組，或換一個群組。注意：console 釋放群組不會讓 OA 離開 |
| 長時間執行的回覆沒有出現 | push 失敗（額度用盡或 access token 失效），查看日誌與 LINE 後台的訊息額度 |
| 1:1 等待時沒有 loading 動畫 | LINE 只在**送出請求的當下**使用者正開著與 OA 的聊天室時顯示，之後才打開不會出現；只支援 1:1。2026-11-08 dev 實測：手機停在聊天室時會顯示，從電腦版送訊息再用手機打開則看不到（電腦版是否支援未驗證）。平台每 50 秒續一次（日誌 `line: loading animation started`；失敗會記 warn `line: loading animation failed`） |
