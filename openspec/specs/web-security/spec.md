# web-security Specification

## Purpose
定義平台公開 HTTP listener 的邊界防護：所有回應的 security headers、連線與請求的 timeout、請求大小上限、rate limit、可信 client IP 的判定，以及 listener 綁定位址的限制，使未登入與已登入的攻擊流量無法拖垮或濫用平台。

## Requirements

### Requirement: 所有公開回應的 security headers
平台公開 listener 的每個回應（包含 console、公開首頁、靜態檔、Google 連接器的 connect／callback／Picker 路由、錯誤與 429 回應）SHALL 帶有 `Strict-Transport-Security`（max-age 至少一年、含 includeSubDomains）、`X-Content-Type-Options: nosniff`、`Referrer-Policy`，以及禁止被其他網站嵌入框架的 CSP `frame-ancestors 'none'`。既有路由較嚴格的 CSP MUST 保留。

#### Scenario: Google callback 的回應
- **WHEN** 瀏覽器開啟 Google Drive 的 OAuth callback 網址
- **THEN** 回應包含 HSTS、`nosniff`、`Referrer-Policy` 與含 `frame-ancestors 'none'` 的 CSP

#### Scenario: 不存在的路徑
- **WHEN** 瀏覽器請求一個平台沒有的路徑
- **THEN** 404 回應同樣帶有上述 headers

#### Scenario: console 既有 CSP 不被放寬
- **WHEN** 瀏覽器載入已登入的 console 頁面
- **THEN** CSP 仍只允許同源 script 且不允許 inline script，並另外帶有 HSTS

### Requirement: 連線與請求的時間上限
平台 SHALL 對公開 listener 的每個連線限制讀完 request headers 的時間，並對每個請求限制處理時間。超過 header 讀取時間的連線 MUST 被關閉；超過處理時間的請求 MUST 回應 408 或 503 而不是無限等待。時間上限 MUST 可由營運者設定。

#### Scenario: 慢速送出 headers
- **WHEN** 用戶端開啟連線後以極慢速度送出 request headers，超過 header 讀取上限
- **THEN** 平台關閉該連線，其他用戶端的請求不受影響

#### Scenario: 請求處理逾時
- **WHEN** 某個請求的處理超過設定的請求時間上限
- **THEN** 平台回應錯誤並結束該請求

### Requirement: 請求大小上限
平台 SHALL 拒絕 body 超過全域上限的請求，回應 413 且不處理其內容。上限 MUST 可由營運者設定，預設值 MUST 足以容納 console 表單（含最長的 Agent 指示）與 Picker 一次選取的檔案清單。

#### Scenario: 過大的請求
- **WHEN** 用戶端對任一公開路由送出超過上限的 body
- **THEN** 平台回應 413，不產生任何變更

#### Scenario: 正常大小的表單
- **WHEN** 成員儲存一個指示長度為上限內最長值的 Agent
- **THEN** 請求被正常處理

### Requirement: 未登入端點的 per-IP rate limit
平台 SHALL 對不需登入即可呼叫的敏感端點（console 登入開始與 OAuth callback、Google 連接器的 connect、callback 與 Picker 端點）依 client IP 限制請求速率。超過上限的請求 MUST 回應 429 並帶 `Retry-After`，且 MUST NOT 執行任何處理（不呼叫外部 OAuth、不寫入資料）。上限 MUST 可由營運者設定。

#### Scenario: 大量登入嘗試
- **WHEN** 同一 IP 在一分鐘內送出超過上限次數的登入開始請求
- **THEN** 超出的請求收到 429 與 `Retry-After`，不會被導向 Discord

#### Scenario: 不同 IP 不互相影響
- **WHEN** IP A 已觸發 rate limit，IP B 送出登入請求
- **THEN** IP B 的請求正常處理

#### Scenario: 時間窗過後恢復
- **WHEN** 被限制的 IP 等到 `Retry-After` 指定的時間後再次請求
- **THEN** 請求正常處理

### Requirement: 已登入變更請求的 per-session rate limit
console 中會改變狀態的請求 SHALL 依 session 限制速率。超過上限的請求 MUST 回應 429 並顯示稍後再試的頁面，且 MUST NOT 產生任何變更。讀取頁面的 GET 請求不受此限制。

#### Scenario: 腳本大量送出變更
- **WHEN** 同一 session 在一分鐘內送出超過上限次數的變更請求
- **THEN** 超出的請求收到 429，資料不變

#### Scenario: 正常瀏覽
- **WHEN** 成員在一分鐘內開啟多個 console 頁面
- **THEN** 所有頁面正常顯示

### Requirement: 可信的 client IP
平台 SHALL 以 TCP 連線的 peer address 作為 client IP。只有在營運者設定了 client IP header 名稱、且連線的 peer address 為 loopback 時，平台才 MUST 改用該 header 的值；其他情況該 header MUST 被忽略。header 值無法解析為 IP 時 MUST 退回 peer address。

#### Scenario: 經由本機 tunnel
- **WHEN** 設定 client IP header 為 `CF-Connecting-IP`，請求經本機 tunnel 連入並帶有該 header
- **THEN** rate limit 與安全紀錄使用該 header 的 IP

#### Scenario: 偽造的 header
- **WHEN** 未設定 client IP header，攻擊者在請求中自行加上 `CF-Connecting-IP`
- **THEN** 平台忽略該 header，以 peer address 判定

### Requirement: 公開 listener 綁定位址
平台啟動時 SHALL 檢查公開 listener 的設定位址；位址不是 loopback 時 MUST 拒絕啟動並說明原因，除非營運者明確設定允許對外綁定。

#### Scenario: 誤設為所有介面
- **WHEN** 設定 `listen = "0.0.0.0:8080"` 且未設定允許對外綁定
- **THEN** 平台不啟動並在錯誤訊息中說明需放在 reverse proxy 後或明確允許

#### Scenario: 明確允許
- **WHEN** 設定 `listen = "0.0.0.0:8080"` 並設定允許對外綁定
- **THEN** 平台正常啟動並記錄一則警告
