# user-accounts Specification

## Purpose
定義平台上的「帳號」：一個人以 Discord 或 LINE 身分登入 console 時對應到哪個帳號、帳號如何綁定與解除身分，以及帳號層級的私訊工作區設定。成員資格、session 與權限都以帳號判斷，不再等同於某個聊天平台的使用者 id。
## Requirements
### Requirement: 帳號與身分
平台 SHALL 以帳號代表一個人。每個帳號 MUST 至少綁定一個身分，且最多綁定一個 Discord 身分與一個 LINE 身分；唯一的例外是 staging-testing 的測試帳號，它 MUST NOT 綁定任何身分。每個 Discord user id 與每個 LINE user id MUST 最多屬於一個帳號。租戶成員資格、console session 與安全紀錄的操作者 MUST 以帳號識別。

#### Scenario: 同一人兩種身分
- **WHEN** 帳號 P 已綁定 Discord 身分 D 與 LINE 身分 L
- **THEN** 以 D 或 L 登入 console 都進入帳號 P，看到相同的工作區與權限

#### Scenario: 身分不能屬於兩個帳號
- **WHEN** LINE 身分 L 已屬於帳號 P，平台嘗試把 L 綁定到帳號 Q
- **THEN** 平台拒絕，L 仍只屬於 P

#### Scenario: 測試帳號不綁定身分
- **WHEN** 測試帳號 `t_e2e_owner` 在帳號頁送出綁定 Discord 的請求
- **THEN** 平台拒絕，測試帳號仍沒有任何身分

### Requirement: 以身分登入時找到或建立帳號
使用者以 Discord 或 LINE 完成登入時，平台 SHALL 進入該身分所屬的帳號。該身分不屬於任何帳號時，平台 MUST 建立一個只綁定這個身分的新帳號；新帳號沒有任何租戶成員資格。平台 MUST NOT 依顯示名稱、email 或其他資料自動把新身分歸到既有帳號。

#### Scenario: 只用 LINE 的人第一次登入
- **WHEN** 從未使用過平台的人以 LINE 登入 console
- **THEN** 平台建立一個只綁定該 LINE 身分的帳號，console 顯示輸入邀請碼的頁面

#### Scenario: 同一人先後用兩種方式登入
- **WHEN** 只綁定 LINE 的帳號 P 的使用者，沒有先綁定 Discord 就改用一個新的 Discord 帳號登入
- **THEN** 平台建立另一個帳號 Q，P 與 Q 各自獨立，P 的工作區不會出現在 Q

### Requirement: 在帳號頁綁定另一種身分
已登入的使用者 SHALL 能在 console 的帳號頁，經由該平台的授權流程綁定尚未綁定的那一種身分。授權流程 MUST 使用綁定在目前 session 的一次性 state。要綁定的身分已屬於另一個帳號時，平台 MUST 拒絕並說明該身分已用來登入另一個帳號，MUST NOT 合併兩個帳號或搬移任何資料。帳號已綁定同一種身分時，MUST NOT 提供再綁定一個。平台未設定 LINE Login 時，帳號頁 MUST NOT 提供綁定 LINE。

#### Scenario: 綁定 LINE
- **WHEN** 只綁定 Discord 的帳號 P 在帳號頁完成 LINE 授權，該 LINE 身分不屬於任何帳號
- **THEN** LINE 身分綁定到 P，帳號頁顯示 LINE 顯示名稱與綁定時間

#### Scenario: 身分已屬於另一個帳號
- **WHEN** 帳號 P 嘗試綁定的 Discord 身分已屬於帳號 Q
- **THEN** 平台拒絕綁定，說明這個 Discord 帳號已用來登入另一個帳號，P 與 Q 都不變

#### Scenario: 偽造的綁定回呼
- **WHEN** 綁定流程的回呼 state 不存在、已使用或不屬於目前的 session
- **THEN** 平台拒絕綁定，帳號不變

### Requirement: 解除綁定身分
使用者 SHALL 能在帳號頁解除自己帳號的一個身分，前提是解除後帳號仍至少保留一個身分。只剩一個身分時 MUST 拒絕。解除 LINE 身分後，該 LINE 使用者在 OA 1:1 的訊息 MUST 視為未綁定；解除 Discord 身分後，該 Discord 使用者 MUST NOT 再被視為此帳號（成員判斷、私訊）。目前的 session 不因解除綁定而失效。

#### Scenario: 解除 LINE 身分
- **WHEN** 同時綁定 Discord 與 LINE 的 owner 在帳號頁解除 LINE，之後在 OA 1:1 傳訊
- **THEN** 系統不啟動執行，回覆未綁定的說明

#### Scenario: 不能解除最後一個身分
- **WHEN** 只綁定 LINE 的帳號在帳號頁嘗試解除 LINE
- **THEN** 平台拒絕並說明帳號至少要保留一種登入方式

### Requirement: 帳號層級的私訊工作區
每個帳號 SHALL 有一個私訊工作區設定，由使用者在 console 從自己擔任 owner 的工作區中選擇。Discord 私訊（平台共用 bot）與 LINE 1:1 MUST 使用同一個設定，各自再依該通道的候選規則決定是否採用。帳號只擁有一個候選工作區時，系統 MUST 直接使用它，不需要設定。

#### Scenario: 在 console 選一次，兩邊都生效
- **WHEN** 同時綁定 Discord 與 LINE、擔任 `shared` 模式租戶 A 與 B owner 的帳號，在 console 把私訊工作區設為 B
- **THEN** 之後的 Discord 私訊（共用 bot）與 LINE 1:1 訊息都交給 B 的預設 Agent

### Requirement: 帳號 id 不是通道位址
平台送訊息給某個帳號時（私訊通知、私訊回覆），MUST 使用該帳號已綁定的對應身分的 user id；帳號沒有該通道的身分時 MUST NOT 經由該通道送出。平台 MUST NOT 把帳號 id 當作 Discord 或 LINE 的 user id 使用。

#### Scenario: 只綁定 LINE 的 owner
- **WHEN** 系統要以私訊通知只綁定 LINE 的 owner
- **THEN** 通知只經由 LINE 1:1 送出，不嘗試任何 Discord 私訊

### Requirement: 升級時保留既有使用者
升級到帳號模型時，每位曾登入 console 或是租戶成員的既有 Discord 使用者 SHALL 成為一個綁定其 Discord 身分的帳號，並保留原本的成員資格、session、私訊工作區、技能紀錄與安全紀錄。既有的 LINE 帳號連結 MUST 轉為該 owner 帳號的 LINE 身分；同一個帳號原本連結了多個 LINE 帳號時，MUST 保留最近連結的一個。帳號原本沒有私訊工作區設定、但有 LINE 連結時，私訊工作區 MUST 設為該連結原本的租戶。

#### Scenario: 升級後照常登入
- **WHEN** 升級前是租戶 A owner 的 Discord 使用者在升級後以 Discord 登入
- **THEN** 他進入的帳號仍是租戶 A 的 owner，不需要任何設定

#### Scenario: 升級後 LINE 1:1 照常
- **WHEN** 升級前已把 LINE 帳號連結到租戶 A 的 owner，升級後在 OA 1:1 傳訊
- **THEN** 訊息交給租戶 A 的預設 Agent，延續升級前的 1:1 對話

