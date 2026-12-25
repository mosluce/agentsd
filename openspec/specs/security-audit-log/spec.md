# security-audit-log Specification

## Purpose
定義平台對安全相關事件的持久紀錄：哪些事件必須記錄、紀錄可以與不可以包含的內容、保留期限，以及租戶 owner 與營運者查詢紀錄的方式，用於事後追查入侵或濫用。
## Requirements
### Requirement: 記錄安全相關事件
平台 SHALL 為下列事件各寫入一筆持久紀錄：console 登入成功、登入失敗（state 無效、ID token 驗證失敗或 OAuth 錯誤）、登出、身分綁定、身分綁定被拒絕（身分已屬於另一個帳號）、解除綁定、bot token 登記與移除、成員新增、移除與角色變更、允許的伺服器與管理 role 的新增與移除、Google 服務的連接與中斷、GitHub 的連接（含連接被拒絕，例如 installation 歸屬驗證失敗）與中斷、invite 兌換被鎖定、rate limit 觸發、技能的新增、修改、刪除與復原（不論在 console 或透過聊天）、LINE 群組技能修改模式的變更、Agent 預設公開 Drive 檔案設定的變更、透過聊天公開或取消公開 Drive 檔案（預設公開的自動行為不逐檔記錄）。每筆紀錄 MUST 包含時間、事件種類，以及可得時的 client IP、操作者帳號與租戶。透過聊天的技能與 Drive 共用事件沒有 client IP，MUST 改為記錄 channel 類型；修改者的身分不屬於任何成員帳號時，MUST 以其 channel 使用者 id（例如 `line:<LINE user id>`）作為操作者。

#### Scenario: 新增成員
- **WHEN** owner 在 console 新增 admin
- **THEN** 平台寫入一筆含時間、事件種類、owner 的帳號、被新增者的帳號、租戶與 client IP 的紀錄

#### Scenario: 登入失敗
- **WHEN** 有人以偽造的 state 呼叫 console 的 OAuth callback
- **THEN** 平台寫入一筆登入失敗紀錄，含 client IP、身分種類與失敗原因

#### Scenario: 寫入失敗不影響操作
- **WHEN** 紀錄寫入暫時失敗
- **THEN** 原本的操作照常完成，平台在 log 留下寫入失敗的警告

#### Scenario: 核准技能提案
- **WHEN** 營運者或 owner 查詢升級前 owner 核准技能提案時寫入的紀錄
- **THEN** 紀錄仍在保留期限內可查詢；升級後不再產生技能提案核准或拒絕的事件

#### Scenario: 在 console 復原技能
- **WHEN** admin 在 console 把一個技能復原到先前的版本
- **THEN** 平台寫入一筆含時間、事件種類、admin 的帳號、租戶、Agent 與技能名稱、client IP 的紀錄，不含技能的描述與內容

#### Scenario: 透過聊天修改技能
- **WHEN** 帳號已綁定 LINE 的 owner 在 LINE 群組中讓 Agent 修改技能
- **THEN** 平台寫入一筆含時間、事件種類、該 owner 的帳號、租戶、Agent、技能名稱與 channel 類型 line 的紀錄，不含技能內容與觸發訊息

#### Scenario: auto 群組中非成員修改技能
- **WHEN** 模式為 `auto` 的 LINE 群組中，LINE 身分不屬於任何成員帳號的使用者讓 Agent 修改技能
- **THEN** 平台寫入一筆技能修改紀錄，操作者為 `line:<該使用者的 LINE user id>`，含租戶、Agent、技能名稱與 channel 類型 line，不含技能內容與觸發訊息

#### Scenario: 切換群組技能修改模式
- **WHEN** admin 在 console 把群組 G 的技能修改模式改為 `auto`
- **THEN** 平台寫入一筆含時間、事件種類、admin 的帳號、租戶、群組名稱、新模式與 client IP 的紀錄

#### Scenario: 關閉預設公開
- **WHEN** admin 在 console 關閉 Agent A 的預設公開 Drive 檔案設定
- **THEN** 平台寫入一筆含時間、事件種類、admin 的帳號、租戶、Agent、新設定值與 client IP 的紀錄

#### Scenario: 透過聊天取消公開檔案
- **WHEN** LINE 群組中的使用者讓 Agent 取消公開一個 Agent 建立的檔案
- **THEN** 平台寫入一筆含時間、事件種類、操作者（LINE 身分屬於成員帳號時為該帳號，否則 `line:<LINE user id>`）、租戶、Agent、Drive 檔案 id 與 channel 類型 line 的紀錄，不含觸發訊息

#### Scenario: 預設公開不逐檔記錄
- **WHEN** 預設公開設定開啟的 Agent 生成並公開一張圖片
- **THEN** 平台不為這次自動公開寫入安全紀錄

#### Scenario: GitHub 連接被拒絕
- **WHEN** 成員的 GitHub callback 因 installation 不屬於授權的 GitHub 使用者而被拒絕
- **THEN** 平台寫入一筆含時間、事件種類、成員帳號、租戶、Agent、installation id、拒絕原因與 client IP 的紀錄，不含任何 GitHub token

#### Scenario: 連接 GitHub
- **WHEN** 成員為 Agent A 連接 org `acme`
- **THEN** 平台寫入一筆含時間、事件種類、成員帳號、租戶、Agent、owner 名稱與 client IP 的紀錄

### Requirement: 帳號與身分事件的紀錄內容
登入、登入失敗與綁定相關事件（身分綁定、身分綁定被拒絕、解除綁定）的紀錄 MUST 另外記錄身分種類（discord 或 line）。升級前寫入的紀錄 MUST 保留並可查詢，其操作者對應到升級時為該使用者建立的帳號。

#### Scenario: 以 LINE 登入
- **WHEN** 使用者以 LINE 登入 console
- **THEN** 平台寫入一筆登入成功紀錄，含帳號、身分種類 line 與 client IP

#### Scenario: 綁定被拒絕
- **WHEN** 帳號 P 嘗試綁定已屬於帳號 Q 的 Discord 身分
- **THEN** 平台寫入一筆綁定被拒絕的紀錄，含帳號 P、身分種類 discord 與 client IP，不含帳號 Q 的任何資訊

### Requirement: 紀錄不含祕密與對話內容
安全紀錄 MUST NOT 包含任何祕密或對話內容，包括 bot token、OAuth code 與 token、API Key、session 與 CSRF token、cookie、TOTP secret、使用者輸入的驗證碼與復原碼、Agent 指示與訊息內容。

#### Scenario: 登記 bot token
- **WHEN** owner 登記新的 bot token
- **THEN** 紀錄只包含事件種類、bot 的 application id 與操作者，資料庫中找不到 token 字串

#### Scenario: 驗證失敗
- **WHEN** 使用者在第二步輸入錯誤的 code
- **THEN** 驗證失敗紀錄不含輸入的 code，也不含 TOTP secret

### Requirement: rate limit 事件不被灌爆
同一 client IP 或 session 持續觸發 rate limit 時，平台 SHALL 在每個限制時間窗內最多為它寫入一筆 rate limit 紀錄。

#### Scenario: 持續攻擊
- **WHEN** 同一 IP 在一個時間窗內被拒絕 1000 次
- **THEN** 該時間窗內只產生一筆 rate limit 紀錄

### Requirement: 保留期限
平台 SHALL 定期刪除超過保留期限的安全紀錄。保留期限 MUST 可由營運者設定，預設 180 天。刪除租戶時，該租戶的安全紀錄 MUST 一併刪除。

#### Scenario: 過期紀錄
- **WHEN** 保留期限為 180 天，一筆紀錄已存在 181 天
- **THEN** 下一次清除後該紀錄不再存在

#### Scenario: 刪除租戶
- **WHEN** 營運者刪除租戶 A
- **THEN** 租戶 A 的安全紀錄被刪除，其他租戶的紀錄不變

### Requirement: owner 在 console 查看安全紀錄
租戶 owner SHALL 能在 console 檢視該租戶最近的安全紀錄（新到舊），每筆顯示時間、事件種類、操作者與 client IP。只與該租戶相關的紀錄 MUST 顯示；其他租戶與沒有租戶的紀錄 MUST NOT 顯示。admin MUST NOT 能檢視此頁。

#### Scenario: owner 檢視
- **WHEN** owner 開啟租戶的安全紀錄頁
- **THEN** 頁面依時間新到舊列出該租戶的紀錄

#### Scenario: admin 嘗試檢視
- **WHEN** admin 開啟安全紀錄頁
- **THEN** console 拒絕並說明只有 owner 可以檢視

#### Scenario: 他租戶的紀錄
- **WHEN** 使用者同時是租戶 A 的 owner 與租戶 B 的成員，開啟租戶 A 的安全紀錄頁
- **THEN** 頁面不包含任何租戶 B 的紀錄

### Requirement: 營運者查詢全平台紀錄
營運者 SHALL 能以平台 CLI 依時間範圍、租戶、事件種類與 client IP 查詢安全紀錄，包含沒有租戶的紀錄（例如登入失敗與 rate limit）。

#### Scenario: 查詢某 IP
- **WHEN** 營運者以某 IP 查詢過去 24 小時的紀錄
- **THEN** CLI 列出該 IP 在這段時間的所有紀錄，含沒有租戶的紀錄

### Requirement: 記錄兩步驟驗證事件
平台 SHALL 為下列兩步驟驗證事件各寫入一筆持久紀錄：啟用、停用、OAuth 完成後進入第二步、第二步或帳號頁驗證失敗、驗證被鎖定、以復原碼通過驗證、重新產生復原碼、營運者以 CLI 重設。每筆紀錄 MUST 包含時間、事件種類、帳號，以及可得時的 client IP；與登入相關的事件（進入第二步、驗證失敗、鎖定、以復原碼通過）MUST 另外記錄身分種類。營運者以 CLI 重設的紀錄沒有 client IP，操作者 MUST 記為營運者 CLI，並記錄被重設的帳號。這些事件不屬於任何租戶，MUST 能以營運者 CLI 查詢，MUST NOT 出現在租戶 owner 的安全紀錄頁。

#### Scenario: OAuth 被盜但卡在第二步
- **WHEN** 有人以已啟用 2FA 帳號的 LINE 身分完成 OAuth，在第二步輸入錯誤的 code
- **THEN** 平台寫入一筆進入第二步與一筆驗證失敗的紀錄，含帳號、身分種類 line 與 client IP，不寫入登入成功

#### Scenario: 營運者重設
- **WHEN** 營運者以 CLI 確認重設某帳號的 2FA
- **THEN** 平台寫入一筆重設紀錄，操作者為營運者 CLI，含被重設的帳號，沒有 client IP

#### Scenario: owner 看不到帳號的 2FA 事件
- **WHEN** 租戶 A 的 owner 開啟安全紀錄頁，A 的某個 admin 剛啟用 2FA
- **THEN** 頁面不顯示該啟用事件

### Requirement: 記錄營運者事件
平台 SHALL 為下列營運者事件各寫入一筆持久紀錄：開通營運者、撤銷營運者（包含因重設 2FA 而撤銷，並記錄此原因）、產生邀請碼（不論在 console 或 CLI）、在 console 加購。開通與撤銷的操作者 MUST 記為營運者 CLI，並記錄被開通或撤銷的帳號。產生邀請碼的紀錄 MUST 記錄建立者與邀請碼的紀錄 id，MUST NOT 包含邀請碼本身。加購的紀錄 MUST 記錄操作的營運者帳號、租戶、加購紀錄 id 與 client IP，MUST NOT 包含金額與備註。加購紀錄屬於該租戶：租戶 owner 的安全紀錄頁 SHALL 顯示這筆紀錄，操作者 MUST 顯示為「平台營運者」，MUST NOT 顯示營運者的帳號或名稱。其他營運者事件不屬於任何租戶，MUST 只能以營運者 CLI 查詢。

#### Scenario: 開通營運者
- **WHEN** 營運人員以 CLI 開通某帳號為營運者
- **THEN** 平台寫入一筆開通紀錄，操作者為營運者 CLI，含該帳號，沒有租戶

#### Scenario: owner 看到營運者加購
- **WHEN** 營運者在 console 為租戶 A 加購，A 的 owner 開啟安全紀錄頁
- **THEN** 頁面顯示一筆加購紀錄，操作者為「平台營運者」，不顯示營運者是誰

#### Scenario: 邀請碼不進紀錄
- **WHEN** 營運者在 console 產生邀請碼
- **THEN** 平台寫入一筆產生邀請碼的紀錄，資料庫的安全紀錄中找不到該邀請碼

