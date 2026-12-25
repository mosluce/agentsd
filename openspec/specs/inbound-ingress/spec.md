# inbound-ingress Specification

## Purpose
將接收 Discord 與 LINE 事件的元件，與執行 Agent 的程序分開。這樣平台更新或重啟執行程序時，仍能持續接收事件並在之後補處理，不需要中斷管道。

## Requirements

### Requirement: 執行程序重啟期間持續接收
接收元件 SHALL 在執行 Agent 的程序關閉、drain 或重新啟動期間，持續接收 Discord 訊息、Discord 互動與 LINE 事件，並保存起來。執行程序恢復後 MUST 依「同一聊天室依序處理」處理這些事件，處理方式與平常相同。執行程序 MUST NOT 因為正在關閉而回覆「正在關機」之類的通知。

#### Scenario: 部署期間的 Discord 提及
- **WHEN** 執行程序正在 drain 時，使用者在已綁定的 channel 提及 bot，之後執行程序以新版本啟動
- **THEN** 新的執行程序建立 thread 並由綁定的 Agent 回覆；使用者沒有收到「正在關機」的訊息

#### Scenario: 執行程序停止期間的 LINE 訊息
- **WHEN** 執行程序停止的期間，成員在已認領的群組中 @OA 送出訊息
- **THEN** LINE 的 webhook 收到 200；執行程序啟動後處理該訊息並回覆

### Requirement: 先保存再確認
接收元件 MUST 在事件成功保存之後，才向來源確認收到：LINE webhook 回應 200，Discord 互動回應已收到。事件無法保存時，接收元件 MUST NOT 確認：LINE webhook 回應 500，Discord 互動不回應。

#### Scenario: 資料庫無法寫入
- **WHEN** 接收元件收到簽章正確的 LINE webhook，但資料庫無法寫入
- **THEN** 接收元件回應 500，不回應 200

#### Scenario: 保存後確認互動
- **WHEN** 使用者按下排程提案卡片的按鈕
- **THEN** 接收元件保存該互動後，才向 Discord 確認收到

### Requirement: 接收元件不做業務判斷
接收元件 SHALL 保存它收到的每一個 Discord 訊息事件與 LINE 事件，不依租戶、綁定、Agent 或提及與否過濾。是否處理、由哪個租戶與 Agent 處理，MUST 由執行程序決定。唯一的例外是收到訊息的 bot 自己送出的訊息，接收元件 SHALL 直接略過。

#### Scenario: 未綁定 channel 的一般訊息
- **WHEN** 使用者在 bot 所在、但未綁定的 channel 送出沒有提及 bot 的訊息
- **THEN** 接收元件保存該事件；執行程序判斷後不處理，也不回覆

### Requirement: 每個事件最多處理一次
同一個事件，包括 Discord 訊息 id、Discord 互動 id 與 LINE webhook event id，重複送達時 MUST 只處理一次，重新啟動後亦然。事件一旦開始處理，即使執行程序在處理途中結束，也 MUST NOT 再次處理。

#### Scenario: gateway 重送訊息
- **WHEN** 同一則 Discord 訊息因 gateway 重新連線而被送達兩次
- **THEN** 系統只啟動一次執行

#### Scenario: 處理途中執行程序崩潰
- **WHEN** 執行程序已開始處理一則訊息時崩潰，之後重新啟動
- **THEN** 該訊息不會再被處理，不會產生重複回覆

### Requirement: 同一聊天室依序處理
來自同一個聊天室（Discord channel 或 thread、Discord 私訊、LINE 群組或 1:1）的事件 SHALL 依接收元件收到的先後順序處理。不同聊天室的事件 MUST NOT 因順序要求而互相等待。

#### Scenario: 重啟後依序處理
- **WHEN** 執行程序停止期間，同一個 thread 先後收到兩則訊息
- **THEN** 執行程序啟動後，依原本的先後順序處理這兩則訊息

#### Scenario: 不同聊天室互不阻擋
- **WHEN** channel A 的一則訊息正在處理，channel B 收到一則訊息
- **THEN** channel B 的訊息不需要等待 channel A 處理完

### Requirement: 重播時限
事件從接收元件收到起，超過營運者設定的時限（預設 30 分鐘）仍未處理時，系統 MUST NOT 處理該事件，只記錄不含內容的 log。Discord 互動的時限 MUST 不超過 Discord 允許補送結果的期限（14 分鐘）。

#### Scenario: 停機太久的訊息
- **WHEN** 執行程序停機 2 小時後才重新啟動，期間保存了一則 Discord 提及
- **THEN** 該訊息不被處理，log 記錄被略過的事件數量與時間，不含訊息內容

#### Scenario: 過期的互動
- **WHEN** 使用者執行 `/schedule list` 後，執行程序 20 分鐘後才恢復
- **THEN** 系統不處理該互動；使用者在 Discord 看到互動失敗的提示

### Requirement: 保存事件的資料
保存的事件內容 SHALL 只保留到它被處理或被略過為止，之後只保留事件 id、來源與時間供去重；超過營運者設定的保留期（預設 7 天）後，整筆紀錄 MUST 被刪除。log 與營運者查詢 MUST NOT 顯示事件內容。

#### Scenario: 不處理的訊息立即清除內容
- **WHEN** 執行程序判斷一則未綁定 channel 中的訊息不需要處理
- **THEN** 資料庫中該事件不再保有訊息內容

#### Scenario: 保留期後刪除
- **WHEN** 一筆已處理事件的紀錄超過保留期
- **THEN** 平台在定期清理時刪除該筆紀錄

### Requirement: 設定變更不需重啟接收元件
租戶在 console 登記或更換 bot token、平台停權或恢復租戶、刪除租戶、變更允許的 guild，或共用 bot 認領、釋放 guild 時，接收元件 SHALL 在 10 秒內套用：建立、重建或關閉對應的 gateway 連線，並更新 guild 指令。這些變更 MUST NOT 需要重新啟動接收元件。

#### Scenario: 登記新的 bot
- **WHEN** 租戶 admin 在 console 登記有效的 bot token
- **THEN** 10 秒內該 bot 在 Discord 顯示為上線

#### Scenario: 停權租戶
- **WHEN** 營運者停權一個 `own` 模式的租戶
- **THEN** 10 秒內該租戶的 bot 離線

### Requirement: console 顯示接收元件回報的連線狀態
console 顯示的 Discord bot 連線狀態與 guild 清單，SHALL 來自接收元件最近一次回報的資料。接收元件超過 1 分鐘沒有回報時，console MUST 顯示狀態未知，MUST NOT 顯示為已連線。運作中的接收元件 MUST 定期重新回報完整的連線狀態與 guild 清單，使其他程序（例如正在停止的舊程序）寫入的錯誤狀態在 1 分鐘內被修正。

#### Scenario: 接收元件停止
- **WHEN** 接收元件已停止 2 分鐘，租戶 admin 開啟 bot 設定頁
- **THEN** 頁面顯示連線狀態未知，不顯示已連線

#### Scenario: 舊程序停止時寫入離線
- **WHEN** 接收元件已連線，另一個正在停止的程序把同一個 bot 的狀態寫成離線
- **THEN** 1 分鐘內 console 再次顯示已連線

### Requirement: 接收元件本身重新啟動
接收元件重新啟動時，LINE 在空窗期送不到的事件 SHALL 依賴 LINE 的 webhook redelivery 補送，並依「每個事件最多處理一次」去重。Discord 在空窗期間產生的訊息與互動不保證被處理，營運者文件 MUST 說明這個限制。

#### Scenario: 空窗期間 LINE 重送
- **WHEN** 接收元件重新啟動的空窗期間，LINE 送 webhook 失敗，之後以 redelivery 重送
- **THEN** 該事件被保存並處理一次
