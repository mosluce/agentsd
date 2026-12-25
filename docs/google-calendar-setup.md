# Google Calendar 連接器設定

`gcal` 連接器讓每個 Agent 擁有**自己專用的日曆**（可以有多本，上限 20 本，其中一本是預設），用來建立、查詢、修改與刪除事件與提醒。它只申請 **`calendar.app.created`** scope：平台只能存取「由本應用程式建立的日曆」，看不到使用者其他日曆與事件。

Calendar 與 Drive 共用同一個 OAuth client 與 GCP 專案，但各有獨立的授權流程與憑證（`calendar_credentials`，refresh token 以 `AGENTS_MASTER_KEY` 加密保存）。憑證不會進入 Agent 的 sandbox、送給模型的內容或工具結果。

先完成 [google-drive-setup.md](google-drive-setup.md) 的 GCP 專案、OAuth client 與 `[google]` 設定，再依下列步驟加上 Calendar。

## 1. 啟用 Calendar API

在**與 Drive 相同的 GCP 專案**：**APIs & Services → Library** 啟用 **Google Calendar API**（`calendar-json.googleapis.com`）。

## 2. OAuth 同意畫面：Data Access

**APIs & Services → OAuth consent screen → Data access**，scope 清單**只能**有這兩個：

- `https://www.googleapis.com/auth/drive.file`
- `https://www.googleapis.com/auth/calendar.app.created`

> 不要加入其他任何 Calendar scope（例如 `calendar`、`calendar.events`）。它們屬於 sensitive scope，一旦加入，整個 OAuth client 就必須通過 Google 審查。`drive.file` 與 `calendar.app.created` 都是非敏感 scope，維持免審查。

## 3. Authorized redirect URI

**Credentials → 你的 OAuth client → Authorized redirect URIs** 新增：

```
https://<public host>/calendar/callback
```

`<public host>` 是設定檔 `public_url` 的主機（例如 `https://agents.example.com/calendar/callback`）。原有的 `/drive/callback` 保留。

## 4. 平台設定

```toml
[google]
client_id = "xxxxxxxx.apps.googleusercontent.com"
api_key = "AIza..."
project_number = "123456789012"
calendar = true                       # 預設 false
calendar_time_zone = "Asia/Taipei"    # 選填，IANA 時區；預設 "UTC"
```

- `calendar`：預設 `false`。只有 `[google]` 存在且 `calendar = true` 時，才會有 `/calendar/*` 路由、Agent 工具，以及 console Agent 頁「Google 服務」分頁中的 Google Calendar。
- `calendar_time_zone`：Agent 日曆與事件時間使用的時區。啟動時會驗證，不是有效的 IANA 時區會讓平台拒絕啟動。不需要額外的祕密。

重新啟動 `agentsd run` 後生效。設回 `calendar = false` 即停用。

## 5. 在 console 連接

在 console 開啟 Agent 的「Google 服務」分頁（任何 workspace 成員都可以操作；也可以用 ⌘K / Ctrl+K 搜尋「<Agent 名稱> Google 服務」直接前往）。Discord 沒有連接器的指令。

1. 按 **連接 Google 日曆**，以 Google 帳號授權（僅 `calendar.app.created`）。連接表單沒有名稱欄位，連接時**不會建立也不會命名日曆**。Agent 還沒啟用 Google Calendar 時會先替它啟用，Agent 的其他設定（含停用狀態）與連接器不變。
2. 授權完成後回到分頁。Agent 在需要時自行建立日曆（`gcal_create_calendar`）；每個 Agent 最多 20 本，其中一本是預設日曆。Agent 第一次建立事件而沒有任何日曆時，平台自動建立預設日曆，名稱為「oh my agent · <Agent 名稱>」。先前已記錄的日曆在重新連接後仍可使用。
3. 分頁列出這個 Agent 的日曆（預設的標示出來），每本可以 **改名**（平台以 `calendars.patch` 同步到 Google 日曆，`calendar.app.created` 允許修改本應用程式建立的日曆，不需要額外 scope）、**設為預設** 或 **移除**。名稱不可與同一個 Agent 的其他日曆重複。在 Google 日曆直接改名時，console 顯示的名稱要到在 console 改名後才會更新。
4. **移除** 只會讓 Agent 不再使用這本日曆（刪除平台的記錄），Google 日曆中的日曆與事件都會保留，需要時請自行到 Google 日曆刪除。移除預設日曆時，最早建立的剩餘日曆會成為新的預設。移除會寫入 security log。Agent 本身**不能**刪除日曆，也沒有工具可以移除記錄。
5. 請 Agent 安排事件或提醒。
6. **中斷連接**：刪除平台保存的 Calendar 憑證與 token 快取，並停用 Agent 的 Google Calendar。未連接時，已記錄的日曆仍會列出並可設為預設或移除，但不能改名。

### Agent 工具

共 7 個 `gcal_*` 工具：

| 工具 | 用途 |
|---|---|
| `gcal_list_events` | 列出事件；未指定 `calendar_id` 時查詢所有日曆 |
| `gcal_create_event` | 建立事件；`calendar_id` 選填，預設用預設日曆 |
| `gcal_update_event` | 修改事件；`calendar_id` 選填 |
| `gcal_delete_event` | 刪除事件；`calendar_id` 選填 |
| `gcal_list_calendars` | 列出這個 Agent 的日曆 |
| `gcal_create_calendar` | 建立新日曆（達上限 20 或名稱重複時回傳錯誤） |
| `gcal_rename_calendar` | 為日曆改名 |

事件工具的 `calendar_id` 選填，不給時使用預設日曆。沒有刪除日曆的工具。

平台啟用 Calendar、但 Agent 未啟用時，Agent 會在系統指示中得知平台提供 Google Calendar，使用者提到排程或提醒時，會請對方找 workspace 成員在 console 搜尋「<Agent 名稱> Google services」連接（不附網址）。Calendar 工具在未授權、授權失效或日曆已不存在時，錯誤訊息也會給出同樣的指引。

## 6. 中斷連線與撤銷

- 中斷連接 **只刪除平台保存的憑證，不會在 Google 端撤銷授權**。原因：Google 的撤銷會結束整個 grant；若同一個 Google 帳號也授權了 Drive，一併撤銷會讓 Drive 同時失效。日曆的紀錄會保留，之後重新授權可以沿用同樣的日曆。
- 想讓 Google 也移除這個應用程式的存取權：到 Google 帳號的 **安全性 → 第三方應用程式與服務**（Third-party access），找到本平台的應用程式並移除存取權。這會同時移除 Drive 與 Calendar 的授權。
- 反方向：中斷 Google Drive 連接會**撤銷** Drive 的授權（revoke）。若 Google 把 Calendar 與 Drive 視為同一個 grant，Calendar 可能一併失效，需要在 console 重新連接 Google 日曆。
- 日曆本身與其中的事件不會因中斷連接或在 console 移除而刪除（分頁上也會說明）；要刪除可到 Google Calendar 手動移除該日曆。

## 提醒

提醒由 Google Calendar 原生的通知機制發送（Agent 建立事件時設定提醒時間），不是由平台推播。通知出現在使用者的 Google Calendar 通知設定所涵蓋的裝置與信箱，而不是 Discord。

## 平台的 routes

| 路徑 | 用途 |
|---|---|
| `/calendar/connect` | 驗證簽章連結後導向 Google 授權 |
| `/calendar/callback` | OAuth redirect URI |

console 的 Google 服務分頁另有日曆管理路由（需要登入、CSRF 與同租戶檢查，日曆不屬於該 Agent 時回應 404）：

| 路徑 | 用途 |
|---|---|
| `POST /console/w/{ws}/agents/{agent}/google/calendar/{calendar_id}/rename` | 日曆改名 |
| `POST /console/w/{ws}/agents/{agent}/google/calendar/{calendar_id}/default` | 設為預設日曆 |
| `POST /console/w/{ws}/agents/{agent}/google/calendar/{calendar_id}/remove` | 移除記錄（不刪除 Google 端日曆） |

`calendar_id` 含 `@` 等字元，放進路徑時要 percent-encode。

連結以 `AGENTS_LINK_SIGNING_KEY` 簽章並有效期限（console 產生的連結 5 分鐘），過期時回到 console 再按一次即可。授權完成、取消或失敗後都會回到 console 的「Google 服務」分頁。

## 驗證清單

- [ ] 同意畫面 Data access 只有 `drive.file` 與 `calendar.app.created`
- [ ] 在 console 連接 Google 日曆（沒有名稱欄位），同意畫面只要求管理由本應用程式建立的日曆，連接後 Google 日曆**沒有**新增日曆
- [ ] Agent 第一次建立事件時，自動建立「oh my agent · <Agent 名稱>」並作為預設日曆
- [ ] Agent 能用 `gcal_create_calendar` 建立另一本日曆，也能指定 `calendar_id` 建立、查詢事件
- [ ] 在 console 改名後，Google 日曆中的名稱同步改變；設為預設後，未指定日曆的事件進到新的預設日曆
- [ ] 在 console 移除日曆後 Agent 不再使用它，Google 日曆中的日曆與事件仍在
- [ ] 中斷連接後 Agent 無法再存取，Drive 仍可使用
