# 定時任務

管理者可以為 Agent 建立 cron 排程：時間到時，Agent 會執行指定的 prompt，並把結果送到 Discord channel 的一個新 thread（或私訊給排程的對象）。

排程有三個入口，共用同一套驗證與範圍規則：Discord 的 `/schedule` 指令、web console 的 Agent 頁（見下方「在 console 管理」），以及 Agent 在對話中提出、需要管理者核准的提案。每個 Agent 最多 10 個排程，待核准的新增提案也計入。

## 指令

所有 `/schedule` 指令都只有該 workspace 的管理者可以使用（console 成員，或擁有 workspace 設定的 admin role 的人，見 [discord-setup.md](discord-setup.md)），而且必須在**已綁定 Agent 的 channel**（或其 thread）中執行。指令只會看到、操作該 channel 綁定的 Agent 的排程；在 Agent A 的 channel 中指定 Agent B 的排程 id，會得到「找不到排程」。

| 指令 | 說明 |
|---|---|
| `/schedule add cron:<表示式> prompt:<內容> [tz:<時區>]` | 建立排程，結果送到目前的 channel。回覆排程 id 與下一次執行時間 |
| `/schedule list` | 列出此 Agent 的排程：id、cron、時區、狀態、下一次執行時間 |
| `/schedule pause id:<id>` | 暫停排程 |
| `/schedule resume id:<id>` | 恢復排程，下一次執行時間從現在重新計算 |
| `/schedule delete id:<id>` | 刪除排程 |
| `/schedule run id:<id>` | 立即執行一次，不影響原本的下一次執行時間 |

範例：

```
/schedule add cron:0 9 * * 1-5 tz:Asia/Taipei prompt:整理昨天的待辦
```

## 在 console 管理

workspace 成員在 console 的 Agent 頁（`/console/w/{ws}/agents/{agent}#schedules`）可以列出、新增、修改、暫停、恢復、刪除排程與立即執行；操作直接生效並記錄操作者。

- 送達位置只能選該 Agent 已綁定的 channel，或「私訊給我」（收件人是操作者本人）。
- 列表顯示每個排程最近一次執行的結果；私訊送不出去時顯示「未送達」與原因（不會改送到 channel）。
- 「排程提案」區塊列出 Agent 提出的待核准提案，可以直接核准或拒絕（結果會同步到 Discord 的提案卡片與原 thread），並保留最近 30 天的提案紀錄（提出者、處理者、時間、結果）。overview 顯示整個 workspace 待核准的提案數。
- Agent 編輯頁的「讓 Agent 協助管理排程」開關（預設開啟）關閉後，Agent 在對話中不會拿到排程工具。

畫面與驗證細節見 [console.md](console.md#排程與排程提案)。

## cron 表示式

- 使用標準 **5 欄**格式：`分 時 日 月 星期`，例如 `0 9 * * 1-5` 表示週一到週五 09:00。
- 不接受秒或年欄位。
- `tz` 使用 IANA 時區名稱，例如 `Asia/Taipei`、`UTC`；未指定時使用 `UTC`。
- 排程的間隔不能短於設定檔的 `limits.schedule_min_interval_secs`（預設 300 秒）。檢查方式是比較建立當下之後的兩次觸發時間；間隔不規則的 cron（例如 `0,1 9 * * *`）可能因建立時間不同而有不同結果。

## 執行方式

- 每次排程執行都使用**新的對話 session**，不會延續上一次排程執行的內容。
- 結果會在指定 channel 開一個新 thread，標題標示來自哪個排程。在這個 thread 裡回覆，可以接著和 Agent 對話（延續該次執行的 session）。
- 執行失敗（例如逾時、CLI 錯誤、用量上限）時，失敗原因會貼到同一個 channel，排程維持啟用，照常計算下一次執行時間。
- 若同一個排程的上一次執行還沒結束，這次到期會被**略過**並記錄原因，不會重疊執行。
- 停用的 Agent（在 console 停用）的排程不會執行，資料保留；它們的下一次執行時間在停用期間不會推進，重新啟用後依下節的補執行規則最多補一次。
- 租戶被停權（或正在刪除）時排程不會觸發，也不留紀錄；恢復後依下節的補執行規則處理。租戶本月額度用盡時，到期的排程記為「略過」（原因 `quota`），下一次執行時間照常推進。

## 平台重啟與補執行

- 排程存在資料庫中，平台重啟後保留。
- 重啟時，上次因當機而停在「執行中」的紀錄會被標為失敗。
- 停機期間錯過的執行**最多只補一次**，而且只有在最近一次錯過的時間距今不超過 `limits.schedule_catch_up_secs`（預設 3600 秒）時才補。之後依正常時間繼續。

例：每小時一次的排程，平台停機 5 小時後重啟，補執行期限 2 小時 → 最多補執行一次（最近一次錯過的時間必然在 1 小時內），之後每小時照常執行。

## 相關設定

| 設定 | 預設 | 說明 |
|---|---|---|
| `limits.schedule_min_interval_secs` | `300` | 排程允許的最短間隔 |
| `limits.schedule_catch_up_secs` | `3600` | 補執行期限 |
| `limits.run_timeout_secs` | `600` | 每次執行（含排程）的逾時 |
| `limits.max_concurrent_runs` | `2` | 同時執行上限，排程與聊天共用 |
