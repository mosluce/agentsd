# scheduled-tasks Specification

## Purpose
讓管理者以 cron 表示式為 Agent 排程定期執行的 prompt，並把執行結果送回指定的訊息通道。
## Requirements
### Requirement: 建立排程
管理者 SHALL 能為 Agent 建立排程，內容包含 cron 表示式、時區、要執行的 prompt 與結果送達位置。管理者可以在 Discord 以 `/schedule` 指令或在 console 建立，兩者直接生效。系統 MUST 在建立時驗證 cron 表示式、時區、最短間隔、送達位置與該 Agent 的排程數量上限，並回覆下一次執行時間。

#### Scenario: 建立合法排程
- **WHEN** 管理者在綁定 Agent A 的 channel 執行 `/schedule add cron:"0 9 * * 1-5" tz:"Asia/Taipei" prompt:"整理昨天的待辦"`
- **THEN** 系統建立屬於 Agent A 的排程，結果送達位置預設為當前 channel，並回覆排程 id 與下一次執行時間

#### Scenario: 在 console 建立排程
- **WHEN** 管理者在 console 的 Agent A 頁面填入 cron、時區、prompt，並選擇 Agent A 已綁定的 channel 作為送達位置
- **THEN** 系統建立排程並顯示下一次執行時間，不需要另外核准

#### Scenario: 不合法的 cron 表示式
- **WHEN** 管理者提供無法解析的 cron 表示式或未知時區
- **THEN** 系統拒絕建立並說明錯誤原因

#### Scenario: 間隔過短
- **WHEN** 管理者提供的 cron 表示式執行間隔小於架設者設定的最小間隔
- **THEN** 系統拒絕建立並說明最小間隔

#### Scenario: 超過排程數量上限
- **WHEN** Agent A 已有 10 個排程與待核准提案，管理者再建立一個
- **THEN** 系統拒絕建立並說明上限

#### Scenario: 送達位置不屬於該 Agent
- **WHEN** 管理者選擇的 channel 沒有綁定 Agent A，或屬於其他 workspace
- **THEN** 系統拒絕建立

### Requirement: 排程執行與結果遞送
排程到期時，系統 SHALL 以該 Agent 執行排程的 prompt，並將結果送到排程的送達位置：channel 或私訊。送達位置是支援 thread 的 channel（Discord）時，每次執行建立一個 thread；是不支援 thread 的 channel（LINE 群組、console 共用 session）時，結果直接送進該群組或 session。私訊的收件人 MUST 是排程的提案人（由 Agent 提案時）或建立排程的管理者本人，不能是其他人。每次排程執行 MUST 使用新的對話 session，不延續先前排程執行的上下文。

#### Scenario: 排程到期
- **WHEN** 送達位置為 channel 的排程下一次執行時間到達
- **THEN** 系統執行該 prompt，並在該 channel 建立一個 thread 送出結果，標示來自哪個排程

#### Scenario: 送達 LINE 群組
- **WHEN** 送達位置為已綁定的 LINE 群組的排程到期
- **THEN** 系統執行該 prompt，以 push 把結果送進該群組並標示來自哪個排程，記錄一筆 push 用量；該次執行的對話不會變成群組 @OA 的對話歷史

#### Scenario: LINE 群組已不屬於租戶
- **WHEN** 送達位置為 LINE 群組的排程到期，但該群組已被釋放或 OA 已被移出
- **THEN** 系統不執行該 prompt，記錄這次送達失敗並在 console 的排程上顯示，排程維持啟用

#### Scenario: 送達 console session
- **WHEN** 送達位置為綁定該 Agent 的 console session 的排程到期
- **THEN** 系統執行該 prompt，把結果送進該 session 的對話紀錄並標示來自哪個排程，正在看該 session 的成員即時看到；該次執行的對話不會變成 session 中提及 Agent 時的對話歷史

#### Scenario: console session 已被刪除
- **WHEN** 送達位置為 console session 的排程到期，但該 session 已被刪除
- **THEN** 系統不執行該 prompt，記錄這次送達失敗並在 console 的排程上顯示，排程維持啟用

#### Scenario: 以私訊送達
- **WHEN** 送達位置為私訊的排程到期
- **THEN** 系統以該 workspace 的 bot 私訊收件人，內容為執行結果並標示來自哪個排程

#### Scenario: 私訊送不出去
- **WHEN** 收件人關閉私訊或已不在任何與 bot 共同的伺服器
- **THEN** 系統記錄這次送達失敗並在 console 的排程上顯示，MUST NOT 改送到任何 channel，排程維持啟用

#### Scenario: 私訊中的回覆
- **WHEN** 收件人回覆排程結果的私訊
- **THEN** 收件人不是租戶 owner 時，系統不處理該訊息，不啟動任何執行；收件人是租戶 owner 時，該訊息依 discord-direct-messages 交給預設 Agent，而不是產生該排程的 Agent，也不延續該次排程執行的上下文

#### Scenario: 排程執行失敗
- **WHEN** 排程執行逾時或失敗
- **THEN** 系統在送達位置回報失敗原因，排程維持啟用並照常計算下一次執行時間

### Requirement: 重啟後的排程行為
排程 SHALL 在平台重啟後保留。平台停機期間錯過的執行 MUST 只補執行最近一次，且只在錯過的時間未超過架設者設定的補執行期限時補執行。

#### Scenario: 停機期間錯過多次
- **WHEN** 每小時一次的排程在平台停機 5 小時後重啟（補執行期限為 2 小時）
- **THEN** 系統最多補執行一次（僅當最近一次錯過的時間在 2 小時內），之後依正常時間繼續

### Requirement: 同一排程不重疊
同一排程的前一次執行尚未結束時，下一次到期的執行 SHALL 被略過並記錄。

#### Scenario: 前一次仍在執行
- **WHEN** 排程到期時，該排程的前一次執行仍在進行
- **THEN** 本次執行被略過，並記錄略過原因

### Requirement: 管理排程
管理者 SHALL 能列出、修改、暫停、恢復與刪除排程，並能手動立即觸發一次；這些操作可在 Discord 以 `/schedule` 指令或在 console 進行。這些操作 MUST 以 Agent 為範圍：在某 Agent 的 channel 或 console 頁面只能看到與操作該 Agent 的排程。

#### Scenario: 列出排程
- **WHEN** 管理者在綁定 Agent A 的 channel 執行 `/schedule list`
- **THEN** 系統只列出 Agent A 的排程，包含 id、cron、時區、狀態與下一次執行時間

#### Scenario: 暫停排程
- **WHEN** 管理者執行 `/schedule pause id:<id>`
- **THEN** 該排程不再到期執行，直到被恢復

#### Scenario: 在 console 修改排程
- **WHEN** 管理者在 console 把 Agent A 某排程的 cron 從 `0 9 * * *` 改為 `0 8 * * *`
- **THEN** 系統以新的設定重新計算下一次執行時間，修改立即生效

#### Scenario: 操作其他 Agent 的排程
- **WHEN** 管理者在 Agent A 的 channel 或 console 頁面對屬於 Agent B 的排程 id 執行刪除
- **THEN** 系統回覆找不到該排程，排程不受影響

#### Scenario: 手動觸發
- **WHEN** 管理者執行 `/schedule run id:<id>` 或在 console 按下立即執行
- **THEN** 系統立即執行一次該排程，且不影響原本的下一次執行時間

### Requirement: 排程提案與核准
Agent 對排程的新增、修改、刪除與恢復 SHALL 以提案提出，經 workspace 管理者核准後才生效。提案 MUST 在提出時通過與建立排程相同的驗證（cron、時區、最短間隔、送達位置、數量上限，待核准提案計入上限）。提案 24 小時內未被處理即過期；過期、核准、拒絕的結果 MUST 回覆到提出提案的對話（thread、discord-direct-messages 的私訊對話，或 console 共用 session）。系統 MUST 記錄提案的提出者、處理者與時間，並在 console 顯示。在 console session 中提出的提案，系統 MUST 在該 session 顯示提案內容與前往 console 核准的連結（session 中沒有核准按鈕），送達位置為私訊的提案 MUST 在提出時被拒絕並說明須指定已綁定的 channel 或 session。

#### Scenario: 核准新增提案
- **WHEN** Agent A 提出每天 9 點執行的排程提案，管理者按下核准
- **THEN** 系統建立該排程（與管理者直接建立的排程相同），並在原 thread 回覆已核准與下一次執行時間

#### Scenario: 拒絕提案
- **WHEN** 管理者拒絕一個提案
- **THEN** 排程不被建立或修改，系統在原 thread 回覆已拒絕

#### Scenario: 提案過期
- **WHEN** 一個提案 24 小時內沒有被核准或拒絕
- **THEN** 提案失效，不能再被核准，系統在原 thread 回覆提案已過期

#### Scenario: 非管理者按下核准
- **WHEN** 一個不是 workspace 管理者的使用者按下提案的核准按鈕
- **THEN** 系統拒絕並只對該使用者顯示沒有權限，提案狀態不變

#### Scenario: 核准時排程已不合法
- **WHEN** 管理者核准修改提案時，目標排程已被刪除或 Agent 已達上限
- **THEN** 系統不套用提案並說明原因

#### Scenario: 修改提案顯示差異
- **WHEN** Agent 提出修改某排程 cron 的提案
- **THEN** 提案內容顯示修改前後的值，例如 `0 9 * * *` 改為 `0 8 * * *`

#### Scenario: 私訊中提出的提案過期
- **WHEN** owner 私訊對話中提出的提案 24 小時內沒有被處理
- **THEN** 提案失效，系統在該私訊回覆提案已過期

#### Scenario: 私訊中提出送達 channel 的提案
- **WHEN** 預設 Agent 在私訊中提出送達位置為 channel 的提案，但沒有指定該 Agent 已綁定的 channel
- **THEN** 工具回傳錯誤說明，不建立提案；私訊本身 MUST NOT 被當成送達 channel

#### Scenario: console session 中提出的提案
- **WHEN** Agent A 在 console session 中提出送達位置為該 session 的提案
- **THEN** session 中顯示提案內容與前往 console 核准的連結；管理者在 console 核准後，session 中出現已核准與下一次執行時間

#### Scenario: console session 中提出私訊送達的提案
- **WHEN** 成員在 console session 中要求「每天 9 點私訊給我」，Agent 提出送達位置為私訊的提案
- **THEN** 工具回傳錯誤，說明須指定已綁定的 channel 或 session，不建立提案

### Requirement: 未指定時區時的預設
建立排程或提出新增排程的提案時若沒有指定時區，系統 SHALL 使用該 Agent 所屬 workspace 的時區（見 tenant-management 的「workspace 時區」）；workspace 未設定時區時 MUST 使用 UTC。這適用於 Discord `/schedule add` 與 Agent 的新增排程提案。修改提案沒有指定時區時 MUST 維持該排程原本的時區。console 的新增排程表單 SHALL 以 workspace 時區預填時區欄位；workspace 未設定時區時，維持依介面語言預填（繁體中文為 `Asia/Taipei`、日文為 `Asia/Tokyo`、英文為 `UTC`）。workspace 時區之後被修改或清除時，已存在的排程與待核准提案的時區 MUST NOT 改變。

#### Scenario: Discord 指令未指定時區
- **WHEN** workspace 時區為 `Asia/Taipei`，管理者執行 `/schedule add cron:"0 9 * * *" prompt:"整理新聞"`，沒有 `tz`
- **THEN** 系統建立時區為 `Asia/Taipei` 的排程，並以該時區回覆下一次執行時間

#### Scenario: Agent 提案未指定時區
- **WHEN** workspace 時區為 `Asia/Taipei`，Agent 提出新增排程的提案而沒有給 `timezone`
- **THEN** 提案的時區為 `Asia/Taipei`

#### Scenario: workspace 未設定時區
- **WHEN** workspace 未設定時區，管理者或 Agent 建立排程時沒有指定時區
- **THEN** 排程的時區為 `UTC`

#### Scenario: 明確指定的時區優先
- **WHEN** workspace 時區為 `Asia/Taipei`，管理者執行 `/schedule add` 並指定 `tz:"Europe/London"`
- **THEN** 排程的時區為 `Europe/London`

#### Scenario: console 表單預填
- **WHEN** workspace 時區為 `Asia/Tokyo`，成員以繁體中文介面開啟新增排程表單
- **THEN** 時區欄位預填 `Asia/Tokyo`

#### Scenario: console 表單在未設定時依語言預填
- **WHEN** workspace 未設定時區，成員以繁體中文介面開啟新增排程表單
- **THEN** 時區欄位預填 `Asia/Taipei`

#### Scenario: 修改 workspace 時區不影響既有排程
- **WHEN** 一個排程以 `UTC` 建立後，owner 把 workspace 時區設定為 `Asia/Taipei`
- **THEN** 該排程的時區仍為 `UTC`，下一次執行時間不變
