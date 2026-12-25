# staging-testing Specification

## Purpose
讓 staging 不經真人登入即可自動驗證 console：以 `[testing] cli_sessions` 開關保護的測試帳號（`t_…`，無任何身分）與 `agentsd testing` 簽發的短效 console session，限制測試帳號不能取得真人的權限，並提供以真模型驗證 Chat 整條路徑的 smoke 腳本。prod 不開啟。
## Requirements
### Requirement: 測試功能的設定開關
平台 SHALL 只在設定檔明確開啟 `[testing] cli_sessions = true` 時提供測試帳號相關的 CLI（`agentsd testing`）。沒有這項設定或設為 false 時，每個 `agentsd testing` 子指令 MUST 拒絕執行、以非零狀態結束、不讀寫任何資料，並說明需要開啟的設定。關閉設定後，已簽發的測試 session MUST 在下一個請求起失效。

#### Scenario: prod 未開啟
- **WHEN** 設定檔沒有 `[testing]`，營運人員執行 `agentsd testing session --as t_e2e_owner`
- **THEN** CLI 說明需要 `[testing] cli_sessions = true`，以非零狀態結束，資料庫沒有任何變更

#### Scenario: 關閉後 session 失效
- **WHEN** staging 已簽發測試 session，之後設定改為 `cli_sessions = false` 並重新啟動平台
- **THEN** 帶著該 session cookie 的請求被視為未登入

### Requirement: 測試帳號
平台 SHALL 支援測試帳號：帳號 id 以 `t_` 開頭，不綁定任何 Discord 或 LINE 身分，只能透過 `agentsd testing` 取得 console session，任何 Discord 或 LINE 登入都 MUST NOT 進入測試帳號。測試帳號 MUST NOT 能綁定身分、設定兩步驟驗證、兌換邀請碼建立工作區，也 MUST NOT 能被開通為平台營運者。測試帳號在工作區中的權限與同角色的一般成員相同。

#### Scenario: 帳號頁不提供綁定與 2FA
- **WHEN** 測試帳號開啟 console 的帳號頁
- **THEN** 頁面不顯示綁定身分與兩步驟驗證的操作；直接送出綁定或啟用 2FA 的請求被拒絕且沒有任何變更

#### Scenario: 不能兌換邀請碼
- **WHEN** 測試帳號送出有效的邀請碼建立工作區
- **THEN** 平台拒絕，邀請碼維持未使用

### Requirement: 建立測試環境
`agentsd testing setup` SHALL 建立或沿用一個測試工作區，以及三個測試帳號：該工作區的 owner（`t_e2e_owner`）、admin（`t_e2e_admin`），與不屬於任何工作區的非成員（`t_e2e_outsider`）。測試工作區 MUST 設定較低的月度額度（預設 US$1，可由參數指定）。重複執行 MUST 沿用既有的工作區與帳號，不建立重複的資料。完成後 CLI MUST 印出測試工作區 id。測試 Agent（id `e2e`）由 smoke 腳本以 owner 的 session 透過 console 建立（已存在則沿用），使執行中的平台立即生效。

#### Scenario: 重複執行
- **WHEN** 營運人員連續執行兩次 `agentsd testing setup`
- **THEN** 兩次印出相同的工作區 id，平台只有一個測試工作區與一組測試帳號

### Requirement: 簽發測試 session
`agentsd testing session --as <測試帳號>` SHALL 為指定的測試帳號建立一個新的 console session 並印出其 cookie 值與測試工作區 id。session 的有效期間 MUST 預設 1 小時（可由參數或設定調整，上限 24 小時），到期後不延長。指定的帳號不是測試帳號時，CLI MUST 拒絕並以非零狀態結束，不建立任何 session。CLI 簽發的 session 在 console 中 MUST 與一般 session 一樣受成員資格、CSRF 與速率限制約束。

#### Scenario: 簽發後操作 console
- **WHEN** 腳本以 `t_e2e_owner` 的 session cookie 開啟測試工作區的 Chat 頁並送出訊息
- **THEN** console 接受請求，與 owner 以 Discord 登入時的行為相同

#### Scenario: 不能替真人簽發
- **WHEN** 營運人員執行 `agentsd testing session --as 310000000000000001`
- **THEN** CLI 說明只能替測試帳號簽發，以非零狀態結束，沒有建立 session

#### Scenario: 到期
- **WHEN** 測試 session 簽發超過 1 小時後再被使用
- **THEN** 請求被視為未登入

### Requirement: 撤銷與清除
`agentsd testing revoke` SHALL 立即讓所有測試帳號的 console session 失效。`agentsd testing teardown` SHALL 刪除測試工作區（含其 Agent、對話與紀錄）並讓所有測試帳號的 session 失效。兩者 MUST NOT 影響任何非測試帳號的 session 或工作區。

#### Scenario: 撤銷
- **WHEN** 測試帳號與真人各有一個 session，營運人員執行 `agentsd testing revoke`
- **THEN** 測試帳號的 session 失效，真人的 session 不受影響

### Requirement: 記錄測試 session 事件
平台 SHALL 為簽發測試 session、撤銷測試 session 與清除測試環境各寫入一筆安全紀錄，操作者記為營運者 CLI，並記錄被簽發的測試帳號。紀錄 MUST NOT 包含 session cookie 值。

#### Scenario: 簽發的紀錄
- **WHEN** 營運人員為 `t_e2e_admin` 簽發 session
- **THEN** 安全紀錄有一筆簽發事件，操作者為營運者 CLI、帳號為 `t_e2e_admin`，紀錄中找不到 cookie 值

### Requirement: staging smoke 腳本
平台 SHALL 提供 smoke 腳本，以 `agentsd testing session` 簽發的 session 對指定的 console 網址驗證下列項目，每項輸出 PASS 或 FAIL 與原因，任一項失敗時以非零狀態結束：測試 Agent `e2e` 存在（不存在時透過 console 建立）；與測試 Agent 的私訊得到回覆且訊息狀態變為完成；session 中未提及 Agent 的訊息不觸發執行、提及後得到回覆；兩位測試成員開著同一 session 時都即時收到彼此的訊息；非成員開啟測試工作區的 Chat 頁與成員開啟他人的私訊都得到 404；用量頁顯示管道 Console。腳本 MUST 使用真模型、只檢查有沒有回覆與狀態，MUST NOT 比對回覆的確切文字。腳本 MUST NOT 印出 session cookie。

#### Scenario: 全部通過
- **WHEN** 部署後在 staging 執行 smoke 腳本
- **THEN** 每一項輸出 PASS，腳本以狀態 0 結束

#### Scenario: 模型無法使用
- **WHEN** 模型服務暫時無法使用，私訊得到的是失敗通知而不是回覆
- **THEN** 該項輸出 FAIL 並附上通知內容，腳本以非零狀態結束

