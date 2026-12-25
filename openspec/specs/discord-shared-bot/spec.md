# discord-shared-bot Specification

## Purpose
讓租戶不必自建 Discord bot，就能透過平台提供的共用 bot 使用 Agent：一鍵把共用 bot 加入自己的 guild 並認領給租戶，平台在同一條連線上依 guild 或私訊使用者把事件交給正確的租戶，且租戶之間保持隔離。

## Requirements

### Requirement: 營運者設定共用 bot
平台 SHALL 讓營運者以設定啟用共用 bot。共用 bot MUST 使用 console 登入所用的同一個 Discord application；啟動時若 bot token 無效，或 token 所屬的 application 不是 console 的 application，平台 MUST 記錄錯誤並停用共用 bot，但不影響 `own` 模式租戶的 bot 與 console。bot token MUST NOT 出現在日誌、頁面或任何租戶可見的地方。

#### Scenario: 啟用共用 bot
- **WHEN** 營運者在設定中啟用共用 bot，並提供 console application 的有效 bot token，然後啟動平台
- **THEN** 共用 bot 上線，console 對 `shared` 模式的租戶顯示「加入 Discord」按鈕

#### Scenario: token 屬於其他 application
- **WHEN** 營運者提供的 bot token 屬於另一個 Discord application
- **THEN** 平台記錄錯誤、共用 bot 不上線，`own` 模式租戶的 bot 照常連線

#### Scenario: 未啟用共用 bot
- **WHEN** 平台設定中沒有啟用共用 bot
- **THEN** console 不顯示「加入 Discord」按鈕，租戶只能登記自己的 bot

### Requirement: 一鍵安裝並認領 guild
`shared` 模式租戶的管理者 SHALL 能從 console 一鍵把共用 bot 加入自己的 guild。安裝 MUST 經過 Discord OAuth2 authorization code grant，平台 MUST 以 token 交換的結果確認 guild，MUST NOT 只依 callback 的 query 參數決定。OAuth `state` MUST 綁定發起的 console session 與租戶，並且只能使用一次。確認後，該 guild 被認領給這個租戶，等同列入它的允許清單。

#### Scenario: 成功安裝
- **WHEN** 租戶 A 的 admin 按下「加入 Discord」，在 Discord 選擇 guild G 並授權
- **THEN** 共用 bot 加入 G，G 被認領給租戶 A，console 顯示已加入 G 的訊息；設定指南尚未完成（還沒有 Agent 或 channel 綁定）時回到設定指南，否則回到 server 頁；之後 G 中可以使用 `/agent bind`

#### Scenario: 偽造的 callback
- **WHEN** 有人以不屬於自己 session 的 `state`、已用過的 `state`，或竄改過的 `guild_id` 參數呼叫 callback
- **THEN** 平台拒絕且不認領任何 guild

#### Scenario: 使用者在 Discord 取消
- **WHEN** 管理者在 Discord 授權畫面按下取消
- **THEN** console 回到 server 頁並說明未完成安裝，認領不變

#### Scenario: own 模式的租戶
- **WHEN** 已登記自己 bot 的租戶管理者直接請求安裝流程
- **THEN** 平台拒絕，並說明此租戶使用自己的 bot

### Requirement: 一個 guild 只屬於一個租戶
在共用 bot 上，每個 guild SHALL 最多被一個租戶認領。guild 已被其他租戶認領時，新的安裝 MUST 被拒絕，原認領不變，回應 MUST NOT 透露是哪個租戶。每個租戶的認領數量 MUST 不超過允許 server 的上限（與 `own` 模式相同）。

#### Scenario: guild 已被其他租戶認領
- **WHEN** 租戶 B 的 admin 對已被租戶 A 認領的 guild G 完成安裝
- **THEN** 平台拒絕認領，說明此 server 已由其他工作區使用，不透露租戶 A；G 仍只服務租戶 A

#### Scenario: 同一租戶重複安裝
- **WHEN** 租戶 A 對已認領的 guild G 再次完成安裝
- **THEN** 認領維持不變，console 顯示 G 已在清單中

#### Scenario: 超過 server 上限
- **WHEN** 租戶已認領 20 個 guild，又完成一次新 guild 的安裝
- **THEN** 平台拒絕認領並說明已達上限，共用 bot 離開該新 guild

### Requirement: 釋放 guild
`shared` 模式租戶的管理者 SHALL 能在 console 釋放已認領的 guild（需確認）。釋放後，共用 bot MUST 停止處理該 guild 的事件、移除該 guild 的 slash commands 並離開該 guild。該 guild 中屬於此租戶的 channel 綁定 MUST 保留，重新認領後恢復生效。

#### Scenario: 釋放 guild
- **WHEN** 租戶 A 的 admin 在 server 頁確認釋放 guild G
- **THEN** 共用 bot 離開 G，G 中的提及不再觸發任何執行，G 可被任何租戶重新認領

#### Scenario: bot 被踢出 guild
- **WHEN** guild G 的管理員在 Discord 把共用 bot 踢出
- **THEN** G 的認領被解除，console 的 server 頁不再顯示 G 為已連線

### Requirement: 共用連線上的租戶解析
共用 bot 收到的每個 guild 事件（訊息、slash command、按鈕）SHALL 以事件所在 guild 的認領租戶處理。事件所在的 guild 沒有被認領、認領租戶已停權，或已切換為 `own` 模式時，事件 MUST 被忽略、MUST NOT 觸發執行，並記錄 guild id；訊息與按鈕 MUST NOT 回覆，slash command 因 Discord 要求回應 interaction，只回覆僅本人可見的「此 server 尚未連結工作區」。解析出租戶後，處理過程 MUST 只使用該租戶的 Agent、綁定、權限、對話與額度。

#### Scenario: 兩個租戶共用 bot
- **WHEN** 租戶 A 認領 guild G1、租戶 B 認領 guild G2，兩邊各有一個 id 為 `assistant` 並已綁定的 Agent，使用者分別在 G1 與 G2 提及 bot
- **THEN** G1 的訊息由租戶 A 的 `assistant` 處理，G2 的由租戶 B 的處理；對話、工作目錄與用量各自歸屬

#### Scenario: 未認領的 guild
- **WHEN** 有人用 Discord 的通用邀請連結把共用 bot 加入 guild G，未經 console 認領，然後在 G 提及 bot
- **THEN** 系統不回應、不啟動執行，並記錄 G 的 guild id

#### Scenario: 管理指令的權限
- **WHEN** 租戶 B 的 owner 在租戶 A 認領的 guild 執行 `/agent bind`
- **THEN** 依租戶 A 的管理者權限判斷；租戶 B 的 owner 不是租戶 A 的成員，也沒有租戶 A 指定的 role，因此被拒絕

#### Scenario: 停權租戶的 guild
- **WHEN** 認領 guild G 的租戶 A 被停權，使用者在 G 提及 bot
- **THEN** 系統不啟動執行；其他租戶的 guild 照常運作

### Requirement: 提案按鈕依提案所屬租戶處理
共用 bot 上的排程提案按鈕 SHALL 依提案本身所屬的租戶判斷權限與處理。提案不存在，或提案所屬租戶與按鈕所在的 guild（私訊則為按下者）解析出的租戶不同時，系統 MUST 只回覆按下者「提案不存在或已處理」，且不改變任何提案。

#### Scenario: 跨租戶的按鈕
- **WHEN** 有人在租戶 B 的 guild 中，送出帶有租戶 A 提案 id 的按鈕互動
- **THEN** 系統回覆提案不存在或已處理，租戶 A 的提案不變

### Requirement: 共用 bot 的容量上限
營運者 SHALL 能設定共用 bot 可認領的 guild 總數上限。達到上限時，console MUST 不再提供「加入 Discord」，改為說明目前名額已滿並引導登記自己的 bot；已認領的 guild 不受影響。在名額已滿時完成的安裝 MUST 被拒絕，且共用 bot 離開該 guild。

#### Scenario: 名額已滿
- **WHEN** 共用 bot 已認領的 guild 數等於上限，`shared` 模式的 admin 開啟 server 頁
- **THEN** 頁面不顯示「加入 Discord」，顯示名額已滿與登記自己 bot 的連結

#### Scenario: 名額釋出
- **WHEN** 名額已滿時有一個租戶釋放 guild
- **THEN** 其他 `shared` 模式的租戶再次看到「加入 Discord」

### Requirement: 共用 bot 的 slash commands
共用 bot SHALL 只在已認領的 guild 註冊 guild 指令（`/agent`、`/schedule`），並在認領與釋放時，不需重啟就更新該 guild 的指令。私訊用的 `/new` 維持全域指令，MUST NOT 出現在任何 guild。

#### Scenario: 認領後出現指令
- **WHEN** 租戶完成安裝並認領 guild G
- **THEN** G 中的指令清單出現 `/agent` 與 `/schedule`

#### Scenario: 未認領的 guild 沒有指令
- **WHEN** 共用 bot 在未認領的 guild 中
- **THEN** 該 guild 沒有 `/agent` 與 `/schedule` 指令
