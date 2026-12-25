# discord-channel Specification

## Purpose
讓使用者透過架設者自建的 Discord bot 與 Agent 對話，並以 slash commands 管理綁定、連接器授權與排程。

## Requirements

### Requirement: Channel 綁定 Agent
系統 SHALL 允許租戶的管理者把該租戶 bot 所在 guild 中的 Discord text channel 綁定到該租戶的一個 Agent。一個 channel MUST 最多綁定一個 Agent；一個 Agent MAY 綁定多個 channel。綁定 MUST 只能指向同一租戶的 Agent，並在平台重啟後保留。

#### Scenario: 綁定 channel
- **WHEN** 管理者在 channel 中執行 `/agent bind agent:<id>`，該 id 是本租戶的 Agent
- **THEN** 該 channel 綁定到指定的 Agent，系統回覆綁定成功

#### Scenario: 綁定已綁定的 channel
- **WHEN** 管理者對已綁定 Agent A 的 channel 執行 `/agent bind agent:<B>`
- **THEN** 綁定改為 Agent B，系統回覆原本綁定的 Agent 與新的 Agent

#### Scenario: 解除綁定
- **WHEN** 管理者在已綁定的 channel 執行 `/agent unbind`
- **THEN** 該 channel 不再綁定任何 Agent，之後的訊息不觸發執行

#### Scenario: 指定不屬於本租戶的 Agent
- **WHEN** 管理者執行 `/agent bind agent:<id>`，該 id 不存在於本租戶
- **THEN** 系統回覆找不到該 Agent，綁定不變

### Requirement: Thread 對應對話
在已綁定的 channel 中，每個 Discord thread SHALL 對應一個獨立對話。使用者在 channel 主頻道提及 bot 時，系統 MUST 建立一個新的 thread 作為該對話，並在 thread 內回覆。

#### Scenario: 在主頻道提及 bot
- **WHEN** 使用者在已綁定的 channel 主頻道送出提及 bot 的訊息
- **THEN** 系統以該訊息建立 thread，在 thread 中回覆 Agent 的結果

#### Scenario: 在 thread 內回覆
- **WHEN** 使用者在 bot 建立的 thread 中送出訊息（不需提及 bot）
- **THEN** 系統以該 thread 對應的對話處理訊息並在同一 thread 回覆

#### Scenario: 未綁定的 channel
- **WHEN** 使用者在未綁定任何 Agent 的 channel 提及 bot
- **THEN** 系統回覆該 channel 尚未綁定 Agent，並不啟動任何執行

### Requirement: 回覆格式與長度
系統 SHALL 在執行期間顯示正在處理的狀態。回覆超過 Discord 單則訊息長度上限時，系統 MUST 拆成多則訊息依序送出，且不得在 code block 中間截斷而破壞格式。

#### Scenario: 長回覆
- **WHEN** Agent 的回覆超過 Discord 單則訊息上限
- **THEN** 系統拆成多則訊息依序送出，每則都不超過上限，且所有 code block 都正確開合

#### Scenario: 執行中狀態
- **WHEN** 一次執行尚未結束
- **THEN** 該 thread 顯示 bot 正在輸入或處理中的提示

### Requirement: 管理者權限
綁定、解除綁定與排程管理的 slash commands SHALL 只允許該租戶的管理者執行。管理者 MUST 是該租戶的 console 成員（以執行者的 Discord user id 找到綁定該 Discord 身分的帳號，再對應成員），或擁有租戶在 console 中指定的 Discord role。連接器（Google Drive、Google Calendar）的授權與管理 MUST NOT 以 Discord 指令提供，只能在 console 進行。

#### Scenario: 非管理者執行管理指令
- **WHEN** 不是租戶成員、也沒有指定 role 的使用者執行 `/agent bind`
- **THEN** 系統以僅本人可見的訊息拒絕，且綁定不變

#### Scenario: console 成員執行管理指令
- **WHEN** 租戶的 console 成員在該租戶 bot 所在的 guild 執行 `/agent bind`
- **THEN** 系統允許並完成綁定

#### Scenario: 只綁定 LINE 的成員
- **WHEN** 帳號只綁定 LINE 的租戶 owner，用一個不屬於任何帳號的 Discord 帳號執行 `/agent bind`
- **THEN** 系統拒絕，因為這個 Discord 身分不屬於任何成員帳號

#### Scenario: 沒有連接器指令
- **WHEN** bot 在允許的 guild 同步 slash commands
- **THEN** guild 中沒有 `/drive` 與 `/calendar` 指令，先前註冊的這兩個指令被移除

### Requirement: 僅回應允許的 guild
每個租戶的 bot SHALL 只處理該租戶允許的 Discord guild 中的訊息與指令：`own` 模式為租戶在 console 設定的允許清單，`shared` 模式為租戶已認領的 guild（見 discord-shared-bot）。來自其他 guild 的事件 MUST 被忽略，並 MUST NOT 觸發任何執行。

#### Scenario: bot 被加入未允許的 guild
- **WHEN** 租戶的 bot 在未列入該租戶允許清單的 guild 收到提及
- **THEN** 系統不回應也不啟動任何執行，並在日誌記錄租戶與該 guild id

#### Scenario: shared 模式只回應認領的 guild
- **WHEN** `shared` 模式的租戶 A 已認領 guild G1，共用 bot 也在未被任何租戶認領的 guild G2 中，使用者在 G2 提及 bot
- **THEN** 系統不回應也不啟動執行；在 G1 中已綁定 channel 的提及照常由租戶 A 的 Agent 處理

### Requirement: 附件傳遞
使用者在對話中附加的檔案 SHALL 下載到該 Agent 的工作目錄中，並在 prompt 中告知 Agent 檔案路徑。圖片附件 MUST 另外依「圖片附件作為模型輸入」直接送進模型，使 Agent 不需工具即可看見圖片。

#### Scenario: 傳送附件
- **WHEN** 使用者在 thread 中附上一個檔案並詢問其內容
- **THEN** 檔案存放於該 Agent 工作目錄下，Agent 能讀取並回應其內容

#### Scenario: 在 thread 中傳送截圖
- **WHEN** 使用者在 thread 中附上一張錯誤畫面截圖並問「這是什麼錯誤」
- **THEN** Agent 直接依截圖內容回答，截圖檔同時存放於工作目錄

### Requirement: 提及 bot 的方式
使用者以提及 bot 使用者或提及該 bot 的受管理身分組（Discord 為 bot 自動建立的 role）呼叫 bot 時，系統 SHALL 都視為提及 bot。提及其他使用者或 role MUST NOT 視為提及 bot。

#### Scenario: 提及 bot 的受管理身分組
- **WHEN** 使用者在已綁定的 channel 主頻道提及 bot 的受管理身分組並發問
- **THEN** 系統建立 thread 並由綁定的 Agent 回覆，與直接提及 bot 相同

### Requirement: 排程提案卡片與核准按鈕
Agent 提出排程提案時，系統 SHALL 在提出提案的對話（thread，或 discord-direct-messages 的私訊對話）送出一則提案卡片，內容包含提案種類、完整 prompt、cron、時區、送達位置與下一次執行時間（修改類提案顯示修改前後的值），並附上「核准」與「拒絕」按鈕。thread 中的按鈕 MUST 只在按下者是 workspace 管理者（依「管理者權限」的定義）時生效；私訊中的按鈕 MUST 只在按下者是租戶 owner 時生效；其他人按下時，系統只對該使用者回覆沒有權限。提案在其他地方被處理或過期後，卡片 MUST 更新為最終狀態且按鈕失效。

#### Scenario: 管理者在 thread 核准
- **WHEN** workspace 管理者按下提案卡片的「核准」
- **THEN** 提案生效，卡片更新為「已核准（由誰）」，按鈕失效

#### Scenario: 一般成員按下按鈕
- **WHEN** 不是 workspace 管理者的成員按下「核准」
- **THEN** 系統只對該成員回覆沒有權限，提案與卡片不變

#### Scenario: 已在 console 處理
- **WHEN** 管理者先在 console 核准了提案，之後有人按下 thread 卡片上的按鈕
- **THEN** 系統回覆提案已處理，卡片顯示最終狀態

#### Scenario: owner 在私訊中按下按鈕
- **WHEN** 私訊對話中的提案卡片被租戶 owner 按下「核准」
- **THEN** 提案生效，卡片更新為「已核准（由誰）」，按鈕失效

### Requirement: 以私訊送達排程結果
系統 SHALL 能以該 workspace 的 bot 私訊排程結果給排程的收件人：`own` 模式用租戶自己的 bot，`shared` 模式用平台共用 bot。系統 MUST NOT 處理租戶 owner 以外的人在私訊中傳來的訊息（不啟動執行、不回覆）；owner 的私訊依 discord-direct-messages 處理。

#### Scenario: 私訊結果
- **WHEN** 送達位置為私訊的排程完成執行
- **THEN** 收件人收到該 workspace 的 bot 送出的私訊，內容為結果並標示排程

#### Scenario: shared 模式的私訊結果
- **WHEN** `shared` 模式租戶的排程完成執行，送達位置為私訊給 owner
- **THEN** owner 收到共用 bot 送出的私訊，內容標示排程與所屬的 workspace 名稱

#### Scenario: 使用者私訊 bot
- **WHEN** 不是租戶 owner 的使用者私訊 workspace 的 bot
- **THEN** 系統不啟動執行，也不回覆

#### Scenario: owner 私訊 bot
- **WHEN** 租戶 owner 私訊 workspace 的 bot
- **THEN** 系統依 discord-direct-messages 交給預設 Agent 處理

### Requirement: 處理狀態 reaction
系統接受一則要交給 Agent 執行的訊息時，SHALL 立即在該則訊息加上「處理中」reaction（包含因同一對話或併發上限而排隊等待的期間）。執行結束後，系統 MUST 移除「處理中」，並依結果加上「完成」或「失敗」reaction。這個行為 MUST NOT 受 Agent 的進度顯示設定影響。加上或移除 reaction 失敗（例如 bot 缺少權限）時，系統 MUST 記錄後略過，MUST NOT 影響執行與回覆。

#### Scenario: 成功的執行
- **WHEN** 使用者在綁定的 thread 發訊息，Agent 執行成功並回覆
- **THEN** 該訊息先出現「處理中」reaction，回覆送出時改為「完成」reaction

#### Scenario: 排隊中的訊息
- **WHEN** 同一 thread 已有執行中的請求，使用者又發了一則訊息
- **THEN** 新訊息立即出現「處理中」reaction，並保持到它自己的執行結束

#### Scenario: 失敗的執行
- **WHEN** 執行逾時、達到步驟上限、額度用盡或發生錯誤
- **THEN** 該訊息的「處理中」reaction 改為「失敗」reaction，錯誤說明照原本方式送出

#### Scenario: 缺少 reaction 權限
- **WHEN** 租戶的 bot 在該 channel 沒有 Add Reactions 權限
- **THEN** 系統記錄 reaction 失敗，執行與回覆照常完成

#### Scenario: 不交給 Agent 的訊息
- **WHEN** 訊息所在的 channel 沒有綁定，或綁定的 Agent 已停用
- **THEN** 系統不加任何處理狀態 reaction

### Requirement: 執行進度訊息
Agent 的進度顯示設定不是 `off` 時，若執行開始數秒後仍未結束，系統 SHALL 在該 thread 送出一則進度訊息，並在執行期間編輯同一則訊息，顯示經過時間、已完成與進行中的步驟（依「執行進度事件」）。步驟 MUST 只顯示工具類別，MUST NOT 顯示工具參數或輸出；模型在呼叫工具前產生的文字 MUST 只顯示第一行並截斷到固定長度。編輯 MUST 節流，以符合 Discord 的速率限制。進度訊息送出或編輯失敗時，MUST NOT 影響執行與最終回覆。

#### Scenario: 短執行不送進度訊息
- **WHEN** 一次執行在進度訊息的延遲時間內就結束
- **THEN** thread 中只出現最終回覆，沒有進度訊息

#### Scenario: 長執行顯示步驟
- **WHEN** 一次執行依序讀取 Google Drive 檔案、執行指令，總共超過延遲時間
- **THEN** thread 中出現一則進度訊息，內容逐步更新為已完成「Google Drive」、進行中「執行指令」與經過時間

#### Scenario: 設定為 off
- **WHEN** Agent 的進度顯示設定為 `off`，執行持續一分鐘
- **THEN** thread 中不出現進度訊息，只有正在輸入的提示與處理狀態 reaction

#### Scenario: 大量事件
- **WHEN** 執行在一秒內連續產生多個進度事件
- **THEN** 系統合併這些變更，以不超過節流頻率的次數編輯進度訊息

### Requirement: 進度訊息完成後的處理
執行成功結束時，系統 SHALL 依 Agent 的進度顯示設定處理進度訊息：`delete` 刪除該訊息；`collapse` 把該訊息改成一行摘要（步驟數與總耗時）；`keep` 保留完整步驟並標示完成。執行失敗時，不論設定為何，系統 MUST 保留進度訊息，並標示停在哪一個步驟失敗。最終回覆 MUST 以新訊息送出，不寫在進度訊息中。

#### Scenario: 預設刪除
- **WHEN** 設定為 `delete` 的 Agent 執行成功
- **THEN** 進度訊息被刪除，thread 中留下最終回覆

#### Scenario: 縮成一行
- **WHEN** 設定為 `collapse` 的 Agent 執行成功，共 5 個步驟、耗時 1 分 13 秒
- **THEN** 進度訊息變成一行摘要，顯示 5 個步驟與 1:13，最終回覆在其後以新訊息送出

#### Scenario: 保留完整步驟
- **WHEN** 設定為 `keep` 的 Agent 執行成功
- **THEN** 進度訊息保留所有步驟並標示完成

#### Scenario: 失敗時保留
- **WHEN** 設定為 `delete` 的 Agent 在執行指令時逾時
- **THEN** 進度訊息不被刪除，並標示在「執行指令」這一步失敗，逾時說明照原本方式另外送出

### Requirement: Markdown 表格轉換
Discord 不支援 Markdown 表格語法。系統送出回覆到 Discord 前，SHALL 把 code block 以外的 Markdown 表格（表頭列、分隔列 `|---|`、零或多個資料列）轉成一個 code block，欄位依顯示寬度對齊（全形 / CJK 字元算兩欄）。儲存格內的 inline Markdown 標記 MUST 移除，文字內容 MUST 保留。表格以外的內容與 code block 內的內容 MUST NOT 改變。轉換後的回覆仍依「回覆格式與長度」拆分。

#### Scenario: 回覆含有表格
- **WHEN** Agent 的回覆在兩段文字之間包含一個三欄、兩列資料的 Markdown 表格
- **THEN** Discord 上前後文字不變，表格以 code block 呈現，每一列的各欄起始位置對齊，且不再出現 `|---|` 分隔列

#### Scenario: CJK 內容對齊
- **WHEN** 表格的儲存格混合中文與英數字（例如「台積電」與「TSMC」）
- **THEN** 以顯示寬度（中文一字兩欄）補空白，使同一欄在等寬字型下對齊

#### Scenario: 儲存格中的 Markdown 標記
- **WHEN** 儲存格內容為 `**+1.2%**` 或 `` `2330` ``
- **THEN** code block 中顯示 `+1.2%` 與 `2330`，不出現 `**` 或反引號

#### Scenario: code block 內的表格不轉換
- **WHEN** 回覆在 code block 內包含看起來像表格的文字
- **THEN** 該 code block 原樣送出

#### Scenario: 不是表格的直線
- **WHEN** 回覆中有包含 `|` 的文字行，但下一行不是分隔列（例如 `a | b` 的說明文字）
- **THEN** 該文字原樣送出

#### Scenario: 長表格
- **WHEN** 轉換後的表格超過 Discord 單則訊息上限
- **THEN** 系統拆成多則訊息，每則中的 code block 都正確開合

#### Scenario: Discord 格式提示
- **WHEN** Agent 在 Discord 對話或送往 Discord 的排程中執行
- **THEN** 該次執行的 system prompt 包含 Discord 的輸出格式提示：優先用條列清單呈現表格資料；使用者要求或必要時寫一般的 Markdown 表格且不要自己包進 code block（由平台轉成對齊的 code block）

### Requirement: 每位使用者的訊息節流
系統 SHALL 限制同一租戶內同一 Discord 使用者在一個時間窗內被接受執行的訊息數，上限與時間窗由營運者在平台設定。超過上限的訊息 MUST NOT 啟動執行或呼叫模型，系統 MUST 在該對話回覆一則說明稍後再試的訊息；同一使用者在同一時間窗內 MUST 最多收到一則這樣的回覆。排程執行不受此限制，不同使用者與不同租戶的計數互不影響。

#### Scenario: 連續大量提及
- **WHEN** 上限為每 10 分鐘 20 則，使用者在 10 分鐘內第 21 次提及 bot
- **THEN** 第 21 則訊息不啟動執行、不產生用量紀錄，系統回覆一則稍後再試的說明

#### Scenario: 超量後繼續送出
- **WHEN** 使用者已收到稍後再試的說明，同一時間窗內又送出 5 則訊息
- **THEN** 這 5 則都不啟動執行，系統不再另外回覆

#### Scenario: 其他使用者不受影響
- **WHEN** 使用者 A 已達上限，同一 channel 中的使用者 B 提及 bot
- **THEN** 使用者 B 的訊息正常執行

#### Scenario: 時間窗過後恢復
- **WHEN** 達到上限的使用者在時間窗過後再次提及 bot
- **THEN** 訊息正常執行

### Requirement: 平台更新期間的 Discord 訊息
執行 Agent 的程序關閉、drain 或重新啟動期間，bot 在 Discord 上 MUST 保持上線，收到的訊息與互動 SHALL 在執行程序恢復後依 inbound-ingress 的規則處理，處理結果與平常相同（建立 thread、處理狀態 reaction、回覆）。執行程序停止期間保存的訊息不會有「處理中」reaction，直到執行程序恢復並接受該訊息時才加上（見「處理狀態 reaction」）。

#### Scenario: 重啟期間的私訊
- **WHEN** 執行程序重新啟動期間，租戶 owner 私訊 bot
- **THEN** bot 在 Discord 上仍顯示上線；執行程序啟動後，私訊由租戶的預設 Agent 處理並回覆

#### Scenario: 重啟期間在 thread 中連續發言
- **WHEN** 執行程序重新啟動期間，使用者在 thread 中先後送出兩則訊息
- **THEN** 執行程序啟動後依先後順序處理，兩則訊息都得到回覆

### Requirement: slash command 與按鈕先確認後回覆
系統 SHALL 在收到 slash command（`/agent`、`/schedule`、`/new`）或排程提案卡片按鈕後 3 秒內向 Discord 確認收到，讓 Discord 顯示處理中的狀態，之後再送出結果。slash command 的結果與權限不足等通知 MUST 只有執行者看得到；按鈕的結果更新提案卡片，或只對按下者回覆。結果的內容與權限規則與先前相同。

#### Scenario: 執行 slash command
- **WHEN** 管理者執行 `/schedule list`
- **THEN** Discord 先顯示 bot 正在處理，接著只有該管理者看得到排程清單

#### Scenario: 執行程序重啟期間按下按鈕
- **WHEN** 執行程序重新啟動期間，管理者按下提案卡片的「核准」，執行程序在 1 分鐘內恢復
- **THEN** 按鈕先顯示處理中；執行程序恢復後提案生效，卡片更新為「已核准（由誰）」

#### Scenario: 非管理者按下按鈕
- **WHEN** 不是 workspace 管理者的成員按下「核准」
- **THEN** 卡片不變，系統只對該成員回覆沒有權限
