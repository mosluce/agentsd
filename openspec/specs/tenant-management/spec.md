# tenant-management Specification

## Purpose
定義託管平台中的租戶：如何以邀請碼建立、成員與角色、租戶自己的 Discord bot 如何登記與連線、停權與刪除，以及租戶之間的資料與執行隔離保證。
## Requirements
### Requirement: 以邀請碼建立租戶
平台 SHALL 只允許持有有效邀請碼的使用者建立租戶。邀請碼由營運者產生，MUST 只能使用一次，並 MAY 設定到期時間。建立租戶的使用者 MUST 成為該租戶的 owner，且租戶的付費者 MUST 為該使用者的計費帳戶（見 billing-accounts）；使用者還沒有計費帳戶時，平台 MUST 在建立租戶的同一個操作中為其建立一個，起算日為當天（UTC）。

#### Scenario: 使用有效邀請碼
- **WHEN** 已登入 console 的使用者輸入未使用、未過期的邀請碼與租戶名稱
- **THEN** 平台建立租戶、該使用者成為 owner、付費者為該使用者的計費帳戶，邀請碼被標記為已使用

#### Scenario: 已有計費帳戶的使用者建立第二個租戶
- **WHEN** 已擁有計費帳戶 B 的使用者以另一個邀請碼建立租戶
- **THEN** 新租戶的付費者為 B，與既有租戶共用 B 的額度

#### Scenario: 邀請碼已用過或過期
- **WHEN** 使用者輸入已使用或已過期的邀請碼
- **THEN** 平台拒絕建立租戶並說明邀請碼無效，不透露其他租戶的任何資訊

### Requirement: 租戶成員與角色
每個租戶 SHALL 有一個或多個成員，角色為 `owner` 或 `admin`。成員以帳號識別（見 user-accounts）。owner MUST 能新增與移除 admin、轉移 owner；租戶 MUST 始終至少有一個 owner。付費帳戶的擁有者 MUST 始終是該租戶的 owner：在其仍是付費者時，平台 MUST 拒絕移除該成員、把其降為 admin 或轉出其 owner 身分，並說明需要先由另一位 owner 接手付費（見 billing-accounts 的「更換付費者」）。一個帳號 MAY 同時是多個租戶的成員。owner 以 Discord user id 新增成員時，平台 MUST 把成員資格給綁定該 Discord 身分的帳號；沒有這樣的帳號時，MUST 建立一個只綁定該 Discord 身分的帳號並給它成員資格，該使用者第一次以 Discord 登入時就進入這個帳號。成員清單 MUST 顯示每位成員的名稱與已綁定的身分種類，並標示付費者。

#### Scenario: 新增 admin
- **WHEN** owner 在 console 以 Discord user id 新增成員
- **THEN** 該使用者下次以 Discord 登入 console 時可以進入此租戶並以 admin 身分管理

#### Scenario: 只用 LINE 的 owner 新增 admin
- **WHEN** 只綁定 LINE 的 owner 以一個從未登入過平台的 Discord user id 新增成員
- **THEN** 平台建立綁定該 Discord 身分的帳號並設為 admin；該使用者第一次以 Discord 登入就看到此租戶

#### Scenario: 移除最後一個 owner
- **WHEN** 唯一的 owner 嘗試移除自己或把自己降為 admin
- **THEN** 平台拒絕並說明租戶必須保留至少一個 owner

#### Scenario: admin 管理成員
- **WHEN** admin 嘗試新增或移除成員
- **THEN** 平台拒絕，成員不變

#### Scenario: 降級付費者
- **WHEN** 租戶有兩位 owner P 與 Q，P 是付費者，Q 嘗試把 P 降為 admin
- **THEN** 平台拒絕並說明需要先由另一位 owner 接手付費，P 仍是 owner 與付費者

#### Scenario: 接手付費後降級
- **WHEN** Q 先在 console 接手付費，之後把 P 降為 admin
- **THEN** 降級成功，租戶的付費者為 Q 的計費帳戶

### Requirement: 登記租戶的 Discord bot
租戶管理者 SHALL 能登記自己的 Discord bot token；登記是選用的。已登記 bot 的租戶為 `own` 模式，沒有登記的租戶為 `shared` 模式，由平台共用 bot 服務（見 discord-shared-bot）；平台未啟用共用 bot 時，`shared` 模式的租戶沒有 Discord 連線，必須登記自己的 bot 才能使用 Discord。平台 MUST 在儲存前向 Discord 驗證 token 有效，MUST 以平台主金鑰加密保存，之後 MUST NOT 再顯示完整 token（只顯示 bot 名稱與遮罩）。同一個 bot MUST NOT 同時登記在兩個租戶，平台共用 bot 的 token MUST NOT 被登記為任何租戶的 bot。

#### Scenario: 登記有效的 token
- **WHEN** 租戶管理者貼上有效的 bot token 並儲存
- **THEN** 平台顯示該 bot 的名稱與遮罩後的 token，並開始為此租戶連線

#### Scenario: 無效的 token
- **WHEN** 租戶管理者貼上 Discord 拒絕的 token
- **THEN** 平台不儲存並說明 token 無效，原本登記的 bot（若有）不受影響

#### Scenario: bot 已屬於其他租戶
- **WHEN** 租戶管理者登記的 bot 已登記在另一個租戶
- **THEN** 平台拒絕並說明此 bot 已被使用，不透露是哪個租戶

#### Scenario: 新租戶預設使用共用 bot
- **WHEN** 平台已啟用共用 bot，使用者以邀請碼建立租戶
- **THEN** 租戶為 `shared` 模式，不需要登記 token 就能從 console 一鍵加入 Discord

#### Scenario: 登記平台共用 bot 的 token
- **WHEN** 租戶管理者貼上平台共用 bot 的 token
- **THEN** 平台拒絕並說明此 bot 已被使用，不儲存

### Requirement: 每個租戶各自的 bot 連線
平台 SHALL 為每個 `own` 模式且未停權的租戶維持一條 Discord 連線，每條連線只處理該租戶的訊息、指令與 Agent。`shared` 模式的租戶不擁有自己的連線，由共用 bot 的連線依 discord-shared-bot 服務。bot token 更換、移除、租戶停權或刪除時，平台 MUST 在不重啟的情況下關閉或重建該租戶的連線，且 MUST NOT 影響其他租戶的連線與共用 bot 的連線。

#### Scenario: 更換 bot token
- **WHEN** 租戶管理者把 bot token 換成另一個 bot
- **THEN** 舊 bot 的連線關閉、新 bot 開始連線，其他租戶的 bot 持續正常回應

#### Scenario: 某租戶的 token 失效
- **WHEN** 某租戶的 bot token 被 Discord 撤銷導致連線失敗
- **THEN** 平台停止重試該連線並在 console 顯示 bot 需要重新登記，其他租戶與共用 bot 不受影響

#### Scenario: 共用 bot 斷線
- **WHEN** 共用 bot 的 gateway 連線中斷
- **THEN** 平台以退避重試重新連線，`own` 模式租戶的連線不受影響

### Requirement: 租戶之間的隔離
Agent、對話歷史、工作目錄、連接器憑證與授權資源、排程、channel 綁定、成員與用量 SHALL 以租戶為擁有者保存。任何讀寫 MUST 以租戶為範圍：一個租戶的成員、bot 與 Agent 執行 MUST NOT 讀取、修改或得知另一個租戶的上述資料。

#### Scenario: 以另一個租戶的 Agent id 綁定
- **WHEN** 租戶 A 的管理者在 Discord 執行綁定，指定的 Agent id 只存在於租戶 B
- **THEN** 平台回覆找不到該 Agent，綁定不變

#### Scenario: console 中存取其他租戶的資源
- **WHEN** 租戶 A 的成員在 console 直接請求租戶 B 的 Agent、用量或設定頁面
- **THEN** 平台回應找不到，不顯示或修改任何租戶 B 的資料

#### Scenario: 相同 Agent id
- **WHEN** 租戶 A 與租戶 B 各自建立 id 為 `assistant` 的 Agent
- **THEN** 兩個 Agent 擁有各自的工作目錄、對話、排程與用量，互不可見

### Requirement: 營運者停權與恢復租戶
營運者 SHALL 能停權與恢復租戶。停權中的租戶 MUST NOT 有任何執行（聊天或排程），`own` 模式的 bot 連線 MUST 關閉，`shared` 模式租戶所認領 guild 的事件與其 owner 的私訊 MUST 被共用 bot 忽略（認領保留），成員在 console 只能看到停權狀態；資料 MUST 保留。恢復後 MUST 回到停權前的狀態。

#### Scenario: 停權租戶
- **WHEN** 營運者停權租戶 A
- **THEN** 租戶 A 進行中的執行被取消、bot 下線、排程不再觸發，資料保留

#### Scenario: 停權 shared 模式的租戶
- **WHEN** 營運者停權認領了 guild G 的 `shared` 模式租戶 A
- **THEN** 共用 bot 不再處理 G 的訊息與指令，也不處理 A 的 owner 的私訊；G 的認領保留，其他租戶不受影響

#### Scenario: 恢復租戶
- **WHEN** 營運者恢復租戶 A
- **THEN** 租戶 A 的 bot 重新連線（`shared` 模式則恢復處理其認領的 guild），排程依原設定繼續（停權期間錯過的觸發依排程的補跑規則處理）

### Requirement: 刪除租戶
租戶 owner SHALL 能在確認後刪除租戶。刪除 MUST 取消該租戶進行中的執行、關閉 bot 連線、移除其 container，並刪除 Agent、對話、工作目錄、連接器憑證、排程、綁定、成員與 bot token。`shared` 模式的租戶被刪除時，其認領的 guild MUST 被釋放，共用 bot MUST 離開這些 guild。用量紀錄 MUST 保留供營運者對帳，但 MUST NOT 含任何對話內容。

#### Scenario: owner 刪除租戶
- **WHEN** owner 在 console 輸入租戶名稱確認並刪除
- **THEN** 該租戶的 bot 下線、資料與工作目錄被刪除，營運者仍能查詢該租戶的歷史用量

#### Scenario: 刪除 shared 模式的租戶
- **WHEN** 認領了 guild G 的 `shared` 模式租戶被刪除
- **THEN** 共用 bot 離開 G，G 可被其他租戶認領

#### Scenario: admin 嘗試刪除
- **WHEN** admin 嘗試刪除租戶
- **THEN** 平台拒絕，租戶不受影響

### Requirement: 切換 bot 模式
租戶管理者 SHALL 能在 `shared` 與 `own` 模式之間切換，channel 綁定、Agent 與對話 MUST 保留。從 `shared` 登記自己的 bot 時，已認領的 guild MUST 轉為該租戶的允許 guild 並釋放認領，共用 bot MUST 離開這些 guild。從 `own` 移除 bot token 時，允許的 guild MUST NOT 自動成為認領，管理者 MUST 以一鍵安裝重新加入。

#### Scenario: 從共用改為自己的 bot
- **WHEN** 認領 guild G 且綁定了 channel C 的租戶 A 登記自己的 bot，並把該 bot 邀請進 G
- **THEN** G 出現在 A 的允許 guild 清單，共用 bot 離開 G，C 的綁定由 A 自己的 bot 繼續服務

#### Scenario: 從自己的 bot 改為共用
- **WHEN** `own` 模式租戶 A 移除 bot token，接著以一鍵安裝把共用 bot 加入 guild G
- **THEN** A 變為 `shared` 模式，G 被認領給 A，G 中原有的 channel 綁定恢復生效

### Requirement: workspace 時區
每個 workspace SHALL 有一個可選的時區設定，值為 IANA 時區名稱（例如 `Asia/Taipei`）或未設定。新建立的 workspace 與這項功能上線前已存在的 workspace MUST 都是未設定。owner 與 admin 都能設定、更換或清除；系統 MUST 拒絕不是合法 IANA 名稱的值。這個設定是 Agent 執行時呈現現在時間（見 agent-runtime 的「訊息附帶現在時間與時區」）與排程預設時區（見 scheduled-tasks 的「未指定時區時的預設」）的依據；未設定時兩者都以 UTC 為準。

#### Scenario: 既有 workspace 上線後未設定
- **WHEN** 功能上線後，查看一個上線前就存在的 workspace
- **THEN** 其時區為未設定，Agent 執行與排程的時區行為仍以 UTC 為準

#### Scenario: owner 設定時區
- **WHEN** owner 把 workspace 的時區設定為 `Asia/Taipei`
- **THEN** 設定生效，之後開始的執行以 `Asia/Taipei` 呈現現在時間

#### Scenario: admin 設定時區
- **WHEN** admin 把 workspace 的時區設定為 `Asia/Tokyo`
- **THEN** 設定生效，之後開始的執行以 `Asia/Tokyo` 呈現現在時間

#### Scenario: owner 清除時區
- **WHEN** owner 把已設定的時區改為未設定
- **THEN** 設定清空，之後開始的執行回到以 UTC 呈現現在時間

#### Scenario: 不合法的時區
- **WHEN** owner 或 admin 送出 `Taipei/Standard` 作為時區
- **THEN** 系統拒絕並說明須為 IANA 時區名稱，設定不變

#### Scenario: 非成員修改時區
- **WHEN** 不是這個 workspace 成員的使用者直接送出修改時區的請求
- **THEN** 系統拒絕，設定不變
