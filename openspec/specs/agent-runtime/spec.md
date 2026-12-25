# agent-runtime Specification

## Purpose
定義平台如何在 Agent 的 container 中執行原版 CLI（Claude Code、Codex）完成一次 Agent 執行，包含 CLI 登入、session 延續、併發、逾時與合規限制。
## Requirements
### Requirement: 對話 session 延續
系統 SHALL 為每個對話（例如一個 Discord thread）保存完整的訊息歷史，同一對話後續的訊息 MUST 以該歷史延續，使 Agent 保有該對話的上下文。歷史 MUST 以只附加的方式保存：已保存的訊息（含模型回傳的推理區塊）MUST 原樣保留，MUST NOT 修改或刪除。之後的呼叫 MUST 原樣送回已保存的訊息；對話已被壓縮時，被摘要涵蓋的訊息改由該摘要代替送出，其後的訊息仍原樣送回。

#### Scenario: 同一對話的第二則訊息
- **WHEN** 使用者在同一個對話中先後送出兩則訊息
- **THEN** 第二次執行包含第一次的完整歷史，Agent 能引用第一則訊息的內容

#### Scenario: 平台重啟後延續
- **WHEN** 使用者在對話中送出訊息後平台重新啟動，使用者再於同一對話送出訊息
- **THEN** 新的執行仍包含重啟前的對話歷史

#### Scenario: session 無法延續
- **WHEN** 對話歷史已超過模型可接受的長度，或 provider 拒絕使用該歷史
- **THEN** 系統以新的空白對話處理該訊息，並告知使用者先前的上下文已遺失

#### Scenario: 執行失敗後的歷史
- **WHEN** 一次執行在工具呼叫中途因逾時而失敗
- **THEN** 對話歷史保持在可繼續的狀態，使用者下一則訊息能正常執行

#### Scenario: 已壓縮的對話
- **WHEN** 對話已被壓縮，使用者在同一對話送出新訊息
- **THEN** 該次執行送出的內容依序是摘要、摘要之後保存的訊息與新訊息，被摘要涵蓋的訊息不再送出，資料庫中這些訊息仍完整保留

### Requirement: 執行只能使用 Agent 自己的工具
每次執行 SHALL 只提供 sandbox 工具、該 Agent 已啟用連接器的工具、讀取該 Agent 技能的工具，以及符合條件時的排程工具與技能修改工具（修改、查詢歷史與復原）。模型要求使用未提供的工具時，系統 MUST 回填工具不存在的錯誤，MUST NOT 執行任何其他來源的工具。被呼叫的是平台已退役的工具時，錯誤 MUST 說明它已退役：替代工具在本次工具清單中時指出替代工具；不在清單中時說明本次無法進行該操作。

#### Scenario: 未啟用的連接器
- **WHEN** Agent 未啟用 Google Drive 連接器，且使用者要求它讀取 Drive 檔案
- **THEN** 該次執行提供給模型的工具中不存在任何 Drive 工具

#### Scenario: 呼叫不存在的工具
- **WHEN** 模型要求呼叫一個不在本次工具清單中的工具
- **THEN** 系統回填工具不存在的錯誤，不執行任何動作

#### Scenario: 呼叫已退役的技能提案工具
- **WHEN** 對話歷史中留有舊的技能提案工具呼叫，模型在提供技能修改工具的執行中再次呼叫技能提案工具
- **THEN** 系統不執行任何動作，回填的錯誤說明技能提案工具已退役、技能改由技能修改工具直接修改並立即生效

#### Scenario: 已退役工具且沒有替代工具
- **WHEN** 模型在沒有提供技能修改工具的執行中（例如排程執行，或 Agent 關閉了在聊天中修改技能）呼叫技能提案工具
- **THEN** 系統不執行任何動作，回填的錯誤說明該工具已退役，且本次執行無法修改技能

#### Scenario: 技能工具只作用於自己的 Agent
- **WHEN** 模型以同租戶另一個 Agent 的技能名稱呼叫讀取、修改或復原技能的工具
- **THEN** 工具只在本次執行所屬 Agent 的技能中查找，回傳找不到

#### Scenario: 排程執行沒有技能修改工具
- **WHEN** 一個排程到期觸發 Agent 執行
- **THEN** 該次執行提供給模型的工具中不存在技能修改、查詢歷史與復原的工具，只有讀取技能工具

### Requirement: 同一對話依序執行
同一對話的執行 SHALL 依序進行；當對話已有執行中的請求時，新訊息 MUST 排入佇列，等前一次執行結束後再處理。

#### Scenario: 執行中收到新訊息
- **WHEN** 對話的第一次執行尚未結束，使用者送出第二則訊息
- **THEN** 第二則訊息在第一次執行結束後才開始執行，兩者不同時執行

### Requirement: 全域併發上限
系統 SHALL 同時限制平台全域與每個計費帳戶（見 billing-accounts）的同時執行數，兩個上限都由營運者設定（帳戶上限可依帳戶覆寫）。同一計費帳戶付費的所有租戶 MUST 共用該帳戶的上限。超過任一上限的請求 MUST 等待，直到有空位為止；一個帳戶達到自己的上限時 MUST NOT 阻擋其他帳戶付費的租戶的執行。租戶改由其他帳戶付費後，新的執行 MUST 計入新帳戶的上限；已在進行中的執行繼續佔用原帳戶的名額直到結束。

#### Scenario: 達到併發上限
- **WHEN** 全域上限設為 2，三個不同對話同時送出訊息
- **THEN** 最多兩個執行同時進行，第三個請求在其中一個結束後才開始

#### Scenario: 一個帳戶達到自己的上限
- **WHEN** 每帳戶上限為 1、全域上限為 4，帳戶 A 付費的租戶有一個執行進行中，帳戶 A 與帳戶 B 付費的租戶各再送出一則訊息
- **THEN** 帳戶 B 的租戶的執行立即開始，帳戶 A 的租戶的請求等到 A 的第一個執行結束後才開始

#### Scenario: 同帳戶的兩個租戶共用上限
- **WHEN** 帳戶上限為 2，帳戶 A 付費的租戶 W1 有兩個執行進行中，A 付費的另一個租戶 W2 收到訊息
- **THEN** W2 的執行等到 W1 的其中一個執行結束後才開始

### Requirement: 執行逾時
系統 SHALL 對每次執行套用逾時（預設值由架設者設定），逾時涵蓋整個 loop（所有模型呼叫與工具執行）。逾時的執行 MUST 被終止，並回報逾時給發起者。

#### Scenario: 執行超過逾時
- **WHEN** 一次執行的時間超過設定的逾時
- **THEN** 系統停止呼叫模型、終止並移除該次執行的 sandbox，並回報「執行逾時」

### Requirement: 平台自建 tool loop
系統 SHALL 以平台內的 tool loop 處理每次 Agent 執行：以對話歷史、Agent 的系統指示與可用工具呼叫模型；模型要求使用工具時，執行所有要求的工具並把結果一次回填給模型；重複直到模型產生最終回覆。模型呼叫 MUST 在平台進程中進行，MUST NOT 在 Agent 的 sandbox 中進行。

#### Scenario: 不需要工具的問題
- **WHEN** 使用者問一個不需要工具的問題
- **THEN** 系統呼叫模型一次並回傳模型的回覆

#### Scenario: 需要多次工具呼叫
- **WHEN** 模型先要求讀取一個檔案，看完後再要求執行一個指令，最後回覆
- **THEN** 系統依序執行兩次工具、各自回填結果，最後回傳模型的最終回覆

#### Scenario: 同一輪要求多個工具
- **WHEN** 模型在同一個回應中要求三個工具呼叫
- **THEN** 系統執行全部三個，並在下一次模型呼叫中一次回填三個結果

### Requirement: Sandbox 工具
系統 SHALL 提供在 Agent sandbox 中執行的工具：執行 shell 指令，以及檢視、建立、修改工作目錄中的檔案。工具 MUST 只在該 Agent 的 sandbox 中執行，指令的輸出（含錯誤輸出與結束碼）MUST 回填給模型。單一工具結果超過上限時 MUST 截斷並註明已截斷。

#### Scenario: 執行指令
- **WHEN** 模型要求執行 `ls /workspace`
- **THEN** 指令在該 Agent 的 sandbox 中執行，輸出回填給模型

#### Scenario: 指令失敗
- **WHEN** 模型要求執行的指令以非零結束碼結束
- **THEN** 結束碼與錯誤輸出回填給模型並標示為錯誤，執行繼續由模型決定下一步

#### Scenario: 輸出過大
- **WHEN** 指令輸出超過單一工具結果的上限
- **THEN** 回填的內容被截斷並附上已截斷的說明

### Requirement: 工具錯誤回填而不中止執行
工具執行失敗（例如參數無效、找不到檔案、平台端工具回報錯誤）時，系統 SHALL 將錯誤以工具錯誤結果回填給模型，MUST NOT 因單一工具失敗而中止整次執行。

#### Scenario: 參數無效
- **WHEN** 模型以不符合工具定義的參數呼叫工具
- **THEN** 系統回填參數錯誤的工具結果，模型可以修正後再呼叫

### Requirement: 每次執行的模型呼叫上限
每次執行 SHALL 有模型呼叫次數上限（預設值由架設者設定）。達到上限仍未產生最終回覆時，系統 MUST 結束該次執行並告知使用者已達步驟上限。

#### Scenario: 達到步驟上限
- **WHEN** 模型持續要求工具呼叫，次數達到上限
- **THEN** 系統停止呼叫模型，回覆使用者執行已達步驟上限

### Requirement: 回應被長度上限截斷
模型回應因達到輸出長度上限而結束時，系統 SHALL NOT 執行該回應中不完整的工具呼叫，並 MUST 告知使用者回覆不完整。

#### Scenario: 回應被截斷
- **WHEN** 模型回應的結束原因為達到輸出長度上限
- **THEN** 系統回傳已產生的文字並註明回覆不完整，不執行該回應中的工具呼叫

### Requirement: 執行回覆與失敗回報
系統 SHALL 以模型最終回應中的文字作為回覆回傳給發起者。執行失敗時，系統 MUST 回報可理解的錯誤訊息，MUST NOT 回傳空白回覆；完整的錯誤細節 MUST 寫入平台日誌。

#### Scenario: 模型回覆沒有文字
- **WHEN** 模型的最終回應沒有任何文字內容
- **THEN** 系統回覆一則說明 Agent 已完成但沒有文字回覆的訊息

#### Scenario: 模型服務額度用盡
- **WHEN** provider 回報平台帳戶的額度或配額已用盡
- **THEN** 系統回覆「模型服務額度已用盡」，並在日誌中記錄 provider 的錯誤

#### Scenario: Sandbox 失敗
- **WHEN** Agent 的 sandbox 無法啟動
- **THEN** 系統回報執行環境不可用，並將錯誤細節寫入平台日誌

### Requirement: 超過月度額度不開始執行
當租戶的額度用盡（付費帳戶本週期已用成本達到或超過月度額度加上加購餘額，或租戶本週期已用成本達到自己的週期子上限，見 billing-accounts）時，系統 SHALL NOT 開始該租戶新的、會使用平台憑證的執行（聊天或排程），並 MUST 以使用者看得懂的訊息說明額度已用盡。執行進行中若在某次模型呼叫後額度用盡，使用平台憑證的執行 MUST 不再發出新的模型呼叫，並回覆已產生的內容與額度用盡的說明。月度額度用完但仍有加購餘額時，執行 MUST 照常進行。使用租戶 Key 的執行 MUST NOT 受額度限制。

#### Scenario: 額度已用盡時收到訊息
- **WHEN** 付費帳戶本週期成本已達月度額度且沒有加購餘額，使用者在已綁定的 channel 提及使用平台憑證的 Agent
- **THEN** 系統不呼叫模型、不啟動 sandbox，並回覆本週期額度已用盡

#### Scenario: 執行中達到額度
- **WHEN** 一次使用平台憑證的執行在第二次模型呼叫後使付費帳戶本週期成本達到月度額度加加購餘額，模型仍要求呼叫工具
- **THEN** 系統不再呼叫模型，結束執行並說明額度已用盡

#### Scenario: 同帳戶的其他租戶用盡額度
- **WHEN** 帳戶 B 付費的租戶 W1 的執行讓 B 本週期成本達到可用額度，之後 B 付費的另一個租戶 W2 收到提及使用平台憑證 Agent 的訊息
- **THEN** W2 不開始執行，回覆本週期額度已用盡

#### Scenario: 執行中達到子上限
- **WHEN** 一次使用平台憑證的執行在某次模型呼叫後使租戶本週期成本達到自己的子上限，付費帳戶仍有額度，模型仍要求呼叫工具
- **THEN** 系統不再呼叫模型，結束執行並說明額度已用盡

#### Scenario: 額度用盡時排程到期
- **WHEN** 租戶額度已用盡時，其使用平台憑證的 Agent 的排程到期
- **THEN** 系統不執行該排程，並在排程執行紀錄中標示因額度略過

#### Scenario: 額度用盡時使用租戶 Key 的 Agent
- **WHEN** 付費帳戶本週期額度已用盡，使用者向一個使用租戶 OpenAI Key 的 Agent 發問
- **THEN** 系統照常執行並回覆

#### Scenario: 月度額度用完改用加購
- **WHEN** 付費帳戶本週期成本已達月度額度，但加購餘額為 10 美元，使用者提及使用平台憑證的 Agent
- **THEN** 系統照常執行並回覆，成本計入帳戶本週期已用成本

### Requirement: 執行結束不留下 sandbox
一次執行結束時（成功、失敗、逾時、取消、因停權或刪除而停止），系統 SHALL 移除該次執行的 sandbox，包含在 sandbox 尚在啟動時被中斷的情況。若 container 引擎在執行結束後才完成先前的建立請求，系統 MUST 在平台運行期間於有限時間內（預設不超過 10 分鐘）自動移除這個 container，MUST NOT 只依賴平台下一次啟動時的清理。清理 MUST 只移除本平台實例建立、且不屬於任何進行中執行的 container。

#### Scenario: 啟動中被中斷
- **WHEN** 一次執行在 sandbox 啟動途中逾時或被取消
- **THEN** 執行結束後該次執行的 container 不存在

#### Scenario: 引擎延遲建立 container
- **WHEN** 執行已結束，但 container 引擎稍後才建立出屬於該次執行的 container
- **THEN** 平台在運行期間的清理週期內移除它，不需要重新啟動平台

#### Scenario: 不影響進行中的執行
- **WHEN** 週期性清理執行時，另一個執行的 sandbox 正在使用中
- **THEN** 進行中執行的 container 不被移除，該執行正常完成

#### Scenario: 多個平台實例共用引擎
- **WHEN** 兩個平台實例共用同一個 container 引擎，其中一個執行清理
- **THEN** 只有該實例建立的 container 會被考慮移除

### Requirement: 排程工具
由通道訊息觸發的執行 SHALL 提供排程工具，讓 Agent 查看自己的排程、直接暫停自己的排程，以及提出新增、修改、刪除或恢復排程的提案（見 scheduled-tasks 的「排程提案與核准」）。排程工具 MUST 只能看到與操作該次執行所屬 Agent 的排程。以下情況 MUST NOT 提供排程工具：排程觸發的執行、Agent 的「協助管理排程」設定關閉時、console 私訊中的執行（見 console-chat 的「成員私訊」）。Agent MUST NOT 能立即觸發排程。提案的提案人 MUST 由平台以觸發該次執行的使用者自動填入，送達位置為私訊時收件人即為該使用者，模型不能指定其他人。

#### Scenario: 查看排程
- **WHEN** 使用者在 Agent A 的 thread 問「我有哪些排程」，Agent 呼叫查看排程的工具
- **THEN** 工具只回傳 Agent A 的排程（id、cron、時區、prompt 摘要、狀態、下一次執行時間、送達位置）

#### Scenario: 直接暫停
- **WHEN** 使用者要求「先停掉每日報告」，Agent 呼叫暫停工具
- **THEN** 該排程立即暫停，不需要核准

#### Scenario: 提出新增
- **WHEN** 使用者要求「每天早上 9 點幫我整理新聞，私訊給我」，Agent 呼叫提案工具
- **THEN** 系統建立一個待核准提案，送達位置為私訊給該使用者，並在 thread 顯示提案內容與核准按鈕

#### Scenario: 排程觸發的執行
- **WHEN** 一個排程到期觸發 Agent 執行
- **THEN** 該次執行提供給模型的工具中不存在任何排程工具

#### Scenario: 不合法的提案
- **WHEN** Agent 提出的提案 cron 間隔小於最短間隔或超過數量上限
- **THEN** 工具回傳錯誤說明，不建立提案

#### Scenario: 開關關閉
- **WHEN** Agent 的「協助管理排程」設定為關閉
- **THEN** 該 Agent 的執行不提供任何排程工具

#### Scenario: console 私訊
- **WHEN** 成員在 console 與 Agent 的私訊中要求「每天早上 9 點整理新聞」
- **THEN** 該次執行提供給模型的工具中不存在任何排程工具

#### Scenario: console session
- **WHEN** 成員在綁定 Agent A 的 console session 中提及 Agent A 要求新增排程，且「協助管理排程」為開啟
- **THEN** 該次執行提供排程工具，提案人為該成員

### Requirement: 執行進度事件
系統 SHALL 能在 tool loop 執行過程中依序對外發出進度事件，讓發起執行的通道呈現進度。事件 MUST 包含：每次開始呼叫模型、每個工具開始與結束（含是否成功），以及模型在要求使用工具的同一則回應中產生的文字。工具事件 MUST 只帶工具類別，MUST NOT 帶工具的參數、輸出或錯誤內容。沒有訂閱者時，執行行為與結果 MUST 與不發事件時相同；訂閱者處理事件緩慢或失敗時，MUST NOT 延遲或中止執行。

#### Scenario: 多輪工具執行的事件順序
- **WHEN** 一次執行先呼叫模型、模型要求執行一個 shell 指令、再呼叫模型產生最終回覆
- **THEN** 訂閱者依序收到：開始第 1 次模型呼叫、工具「執行指令」開始、工具「執行指令」成功結束、開始第 2 次模型呼叫

#### Scenario: 工具事件不帶參數
- **WHEN** 模型要求以 shell 執行包含檔名與客戶資料的指令
- **THEN** 進度事件只標示類別「執行指令」，不包含指令內容、路徑或輸出

#### Scenario: 工具失敗
- **WHEN** 一個工具執行失敗並以錯誤結果回填給模型
- **THEN** 該工具的結束事件標示為失敗，不包含錯誤內容，執行照常繼續

#### Scenario: 呼叫工具前的文字
- **WHEN** 模型在要求使用工具的回應中同時產生「我先查一下行事曆」的文字
- **THEN** 訂閱者收到一個帶有該文字的事件

#### Scenario: 排程執行沒有訂閱者
- **WHEN** 排程觸發一次執行，沒有任何進度訂閱者
- **THEN** 執行的模型呼叫、工具執行、計量與回覆都與加入此功能前相同

#### Scenario: 訂閱者阻塞
- **WHEN** 訂閱者在處理事件時卡住（例如 Discord API 回應緩慢）
- **THEN** tool loop 不等待訂閱者，照常進行下一步並如期結束

### Requirement: 工具類別
系統 SHALL 將每個提供給模型的工具對應到一個使用者看得懂的類別，用於進度事件。類別 MUST 至少區分：執行指令、檢視或編輯檔案、Google Drive、Google Calendar、GitHub、排程、技能。沒有對應類別的工具 MUST 歸為通用的「使用工具」。

#### Scenario: 已知工具
- **WHEN** 模型使用 Google Drive 連接器的讀取檔案工具
- **THEN** 進度事件的類別為「Google Drive」

#### Scenario: 技能工具
- **WHEN** 模型使用讀取技能、修改技能、查詢技能歷史或復原技能的工具
- **THEN** 進度事件的類別為「技能」

#### Scenario: 未知工具
- **WHEN** 模型使用一個沒有對應類別的新工具
- **THEN** 進度事件的類別為「使用工具」

#### Scenario: GitHub 工具
- **WHEN** 模型使用 GitHub 連接器的 push 工具
- **THEN** 進度事件的類別為「GitHub」

### Requirement: Channel 格式提示
每個 channel adapter MAY 提供一段輸出格式提示，說明該 channel 能正確顯示的格式。執行時系統 SHALL 依該次執行所屬對話的 channel 類型，把對應提示放進 system prompt 的「# Output format」段落；該 channel 沒有提示時，system prompt MUST NOT 含此段落。提示內容只取決於 channel 類型；同一 Agent 在同一 channel 類型、且 Agent 設定與已生效技能都未變更時，system prompt MUST 保持 byte-identical，以維持 prompt caching。

#### Scenario: 有提示的 channel
- **WHEN** 一個 Agent 在提供格式提示的 channel 上執行
- **THEN** 送給模型的 system prompt 含有「# Output format」段落與該 channel 的提示

#### Scenario: 沒有提示的 channel
- **WHEN** 一個 Agent 在未提供格式提示的 channel 上執行
- **THEN** system prompt 不含「# Output format」段落，其餘內容與加入此功能前相同

#### Scenario: prompt caching 不受影響
- **WHEN** 同一 Agent 在同一 channel 類型連續執行兩次，期間設定與已生效技能都未變更
- **THEN** 兩次的 system prompt byte-identical，且不含時間等動態資料

#### Scenario: 技能變更後
- **WHEN** 成員在聊天或 console 中新增、修改、刪除或復原一個技能後，同一 Agent 在同一 channel 類型再次執行
- **THEN** system prompt 的技能索引反映新的技能；之後未再變更時，連續執行的 system prompt 又保持 byte-identical

#### Scenario: 排程執行
- **WHEN** 一個排程執行的結果要送往某 channel
- **THEN** 該次執行的 system prompt 使用該 channel 的格式提示

### Requirement: 長對話的上下文清理
使用 Anthropic API 或 Amazon Bedrock（含租戶自備金鑰）的執行，每次模型呼叫 SHALL 請 provider 在送進模型前清除較舊的內容：prompt 超過營運者設定的門檻時，清除最近幾組以外的工具結果與工具參數。推理區塊預設全部保留，避免每次出現新的使用者回合時，清除較舊的推理區塊而讓 provider 快取失效；營運者 MAY 設定只保留最近幾個回合的推理區塊。平台保存與送出的對話歷史 MUST 維持完整且只附加，MUST NOT 因清除而修改或刪除。營運者 MUST 能在設定檔調整門檻、保留數量與每次最少清除量，或整個關閉；其他 provider 的執行不受影響。

#### Scenario: 長對話被清理
- **WHEN** 一個 LINE 群組的對話累積了大量工具結果，新的訊息觸發執行時 prompt 超過門檻
- **THEN** 模型收到的內容不含最近幾組以外的舊工具結果與工具參數，平台資料庫中的歷史完全不變

#### Scenario: 短對話不清工具內容
- **WHEN** 對話的 prompt 未超過門檻
- **THEN** 模型收到所有的工具結果、工具參數與較早回合的推理區塊

#### Scenario: 新執行延續快取
- **WHEN** 同一對話在上一次執行結束後 2 分鐘收到新訊息，且 prompt 未超過工具清除的門檻
- **THEN** 新執行第一次模型呼叫的 cache 讀取涵蓋上一次執行最後一次呼叫的幾乎整個 prompt

#### Scenario: 營運者限制推理區塊
- **WHEN** 營運者設定只保留最近 2 個回合的推理區塊並重新啟動平台
- **THEN** 之後的模型呼叫請 provider 只保留最近 2 個回合的推理區塊

#### Scenario: 營運者關閉
- **WHEN** 營運者在設定檔關閉上下文清理並重新啟動平台
- **THEN** 之後的模型呼叫不帶清理設定，模型收到完整歷史

#### Scenario: OpenAI provider
- **WHEN** 租戶以自備的 OpenAI 金鑰執行 Agent
- **THEN** 請求不帶清理設定，行為與現狀相同

#### Scenario: 需要已清除的內容
- **WHEN** 模型需要很久以前讀過、已被清除的檔案內容
- **THEN** 模型可以再次呼叫工具取得，清除不影響之後的工具呼叫

### Requirement: 上下文清理的記錄
provider 回報某次模型呼叫實際清除了內容時，平台 SHALL 記錄該次清除的種類、清除的工具呼叫或推理回合數與清除的 input token 數，並關聯到 Agent 與 run，供營運者評估成效。記錄 MUST NOT 包含對話或工具內容。沒有清除的呼叫 MUST NOT 產生清除記錄。

#### Scenario: 清除被記錄
- **WHEN** 一次模型呼叫清除了 8 組工具呼叫、共 50,000 input token
- **THEN** 平台記錄含 Agent、run、清除種類、8 組與 50,000 token 的資訊，不含任何工具內容

#### Scenario: 未清除
- **WHEN** 一次模型呼叫的 prompt 未超過門檻
- **THEN** 平台不產生清除記錄

### Requirement: 長對話壓縮
使用 Anthropic API 或 Amazon Bedrock（含租戶自備金鑰）的執行成功結束後，若該對話最後一次模型呼叫的 prompt token 數達到營運者設定的門檻，平台 SHALL 在背景以摘要模型把較舊的訊息整理成一份文字摘要，最近幾次執行的訊息保留原文。摘要模型預設為該次執行的模型；營運者另外指定的摘要模型無法處理（例如超過其 context）時，平台 MUST 改用該次執行的模型產生摘要。壓縮 MUST NOT 延後回覆的送出，也 MUST NOT 阻擋同一對話的下一次執行。營運者 MUST 能在設定檔另外指定摘要模型、調整門檻與保留的執行數，或整個關閉。

#### Scenario: 長對話被壓縮
- **WHEN** 一次執行回覆後，該次最後一次模型呼叫的 prompt 為 90,000 token，門檻為 60,000 token
- **THEN** 平台在回覆送出後於背景以該次執行的模型壓縮該對話，下一次執行送出的 prompt 明顯小於 90,000 token，以摘要文字開頭，且仍包含最近一次執行的原文

#### Scenario: 未達門檻
- **WHEN** 執行結束時最後一次模型呼叫的 prompt 低於門檻
- **THEN** 平台不壓縮，下一次執行照常送出歷史

#### Scenario: 再次壓縮
- **WHEN** 已壓縮的對話之後又累積到超過門檻
- **THEN** 平台產生涵蓋舊摘要與其後訊息的新摘要，之後的請求只帶最新的一份摘要

#### Scenario: 壓縮進行中收到新訊息
- **WHEN** 背景壓縮尚未完成時，使用者在同一對話送出新訊息
- **THEN** 新訊息立即以目前可用的歷史執行，不等待壓縮；壓縮完成後，之後的執行使用新摘要，且壓縮開始後才保存的訊息仍原樣接在摘要之後

#### Scenario: 壓縮失敗
- **WHEN** 摘要模型（以及另外指定時的退路）都沒有回傳摘要（例如拒答、逾時或錯誤）
- **THEN** 對話維持原狀，下一次執行照常送出歷史，使用者不會收到錯誤訊息

#### Scenario: 另外指定的摘要模型 context 不足
- **WHEN** 營運者指定了另一個摘要模型，要摘要的內容超過它可接受的長度，provider 拒絕該壓縮呼叫
- **THEN** 平台在同一次壓縮中改用該次執行的模型產生摘要，兩次呼叫都計量

#### Scenario: 摘要含少數亂碼
- **WHEN** 摘要模型回傳的摘要文字中有少數無法辨識的字元（例如 U+FFFD）
- **THEN** 平台照常保存並使用該摘要，只在 log 記錄亂碼的數量，不含摘要內容

#### Scenario: 摘要無法再使用
- **WHEN** 對話只有改為平台摘要之前產生的 provider 摘要
- **THEN** 平台以該摘要的文字（不含簽章）作為摘要開頭送出，接上它涵蓋範圍之後的訊息；之後產生的平台摘要優先使用

#### Scenario: 損壞的 provider 摘要
- **WHEN** 對話的 provider 摘要已被標記不可用，或其文字含 U+FFFD
- **THEN** 平台不使用它，改用更早一份可用的摘要；都沒有時送出完整的保存歷史

#### Scenario: 換模型後的已壓縮對話
- **WHEN** 一個已壓縮的對話之後改由另一個 Claude 模型回覆
- **THEN** 新模型的請求以同一份摘要文字開頭，呼叫成功，不需要退回完整的保存歷史

#### Scenario: 額度用盡不壓縮
- **WHEN** 使用平台憑證的租戶本月額度已用盡
- **THEN** 平台不發出壓縮呼叫

#### Scenario: 營運者關閉
- **WHEN** 營運者在設定檔關閉壓縮並重新啟動平台
- **THEN** 平台不再產生新摘要，之後的執行送出完整的保存歷史

#### Scenario: OpenAI provider
- **WHEN** 租戶以自備的 OpenAI 金鑰執行 Agent
- **THEN** 平台不發出壓縮呼叫

#### Scenario: 被取代的對話
- **WHEN** 對話在壓縮前已被新的對話取代（例如上下文遺失後重新開始）
- **THEN** 平台不壓縮已被取代的對話

### Requirement: 長對話壓縮的記錄
每次壓縮產生摘要時，平台 SHALL 保存該摘要，並記錄它涵蓋到哪一則訊息、壓縮前的 prompt token 數、所用模型、產生時間與觸發方式（門檻或閒置），閒置摘要另外記錄產生它的請求開始時間，關聯到租戶、Agent 與對話，供營運者評估成效與追溯。日誌與營運者查詢 MUST NOT 顯示摘要內容；摘要只用於送回 provider。對話被刪除時，其摘要 MUST 一併刪除。

#### Scenario: 壓縮被記錄
- **WHEN** 一次門檻壓縮涵蓋到第 120 則訊息、壓縮前 prompt 為 90,000 token
- **THEN** 平台記錄該對話、涵蓋到第 120 則、90,000 token、模型、時間與觸發方式為門檻，日誌中不含摘要文字

#### Scenario: 閒置摘要被記錄
- **WHEN** 一次閒置壓縮產生摘要
- **THEN** 平台記錄觸發方式為閒置，以及產生它的請求開始時間

#### Scenario: 壓縮沒有產生摘要
- **WHEN** 壓縮呼叫沒有回傳摘要
- **THEN** 平台不保存摘要，只在日誌記錄失敗原因（不含對話內容）

### Requirement: 閒置時預先壓縮
使用 Anthropic API 或 Amazon Bedrock（含租戶自備金鑰）的執行成功結束後，若該次最後一次模型呼叫的 prompt 達到營運者設定的最小值（預設 40,000 token），且該對話之後沒有新的執行，平台 SHALL 在該次最後一次模型呼叫開始後約 4 分鐘、provider 快取過期之前，於背景為該對話產生摘要（閒置摘要），最近一次執行的訊息保留原文。同一對話開始新執行時，尚未開始的預先壓縮 MUST 取消。額度用盡、壓縮關閉、對話已被取代或使用 OpenAI 時 MUST NOT 預先壓縮。營運者 MUST 能調整時間、最小值，或只關閉閒置壓縮。

#### Scenario: 閒置後預先壓縮
- **WHEN** 一次執行的最後一次模型呼叫 prompt 為 45,000 token，之後該對話 4 分鐘內沒有新訊息
- **THEN** 平台在背景為該對話產生一份閒置摘要，使用者不會收到任何訊息

#### Scenario: 閒置前有新訊息
- **WHEN** 執行結束 2 分鐘後同一對話有新訊息
- **THEN** 平台取消該對話尚未開始的預先壓縮，新執行照常送出完整歷史

#### Scenario: 對話太小
- **WHEN** 最後一次模型呼叫的 prompt 為 30,000 token，最小值為預設的 40,000 token
- **THEN** 平台不預先壓縮

#### Scenario: 已達門檻壓縮
- **WHEN** 執行結束時 prompt 已達門檻壓縮的門檻，平台在回覆後立即壓縮
- **THEN** 平台不再為同一次執行排定預先壓縮

#### Scenario: 額度用盡
- **WHEN** 使用平台憑證的租戶本月額度已用盡
- **THEN** 平台不預先壓縮

#### Scenario: 只關閉閒置壓縮
- **WHEN** 營運者在設定檔關閉閒置壓縮、保留門檻壓縮並重新啟動平台
- **THEN** 平台不再預先壓縮，門檻壓縮照常運作

### Requirement: 閒置摘要只在快取過期後使用
執行開始時，若該對話最新的可用摘要是閒置摘要，平台 SHALL 只在距離該對話前綴最後一次送給 provider（含產生該摘要的請求）已超過營運者設定的時間（預設 5 分鐘）時，使用它（送出「摘要 + 其後的訊息」）。未超過時 MUST 改用該對話較早的可用摘要（沒有就送完整歷史），讓請求繼續命中 provider 快取。門檻壓縮產生的摘要照常立即使用。

#### Scenario: 閒置 20 分鐘後回來
- **WHEN** 對話在閒置摘要產生後 20 分鐘收到新訊息
- **THEN** 新執行送出的 prompt 以閒置摘要開頭，接著最近一次執行的原文與新訊息，明顯小於原本的歷史

#### Scenario: 摘要產生後很快回來
- **WHEN** 閒置摘要在第 4 分鐘產生，使用者在第 6 分鐘送出新訊息（距摘要請求開始不到 5 分鐘）
- **THEN** 新執行送出與摘要產生前相同的歷史，不使用閒置摘要

#### Scenario: 先有門檻摘要再有閒置摘要
- **WHEN** 對話先有一份門檻摘要，之後又產生一份閒置摘要，使用者在快取過期前回來
- **THEN** 新執行以那份門檻摘要開頭，不使用閒置摘要

### Requirement: 壓縮沿用對話的快取
平台 SHALL 在拿得到該對話最後一次模型請求、且摘要模型與該請求的模型相同時，以那次請求的完整內容（工具、系統指示、訊息、thinking 與 context editing 設定）加上該次回覆與一則摘要指示，作為摘要請求，使摘要請求的輸入大多以快取讀取計費。拿不到最後一次請求（例如平台重啟過）或摘要模型不同時，MUST 改用逐字稿的摘要方式。摘要指示 MUST 要求精簡的摘要，且摘要請求 MUST NOT 執行任何工具；模型要求使用工具時視為沒有產生摘要。

#### Scenario: 門檻壓縮命中快取
- **WHEN** 一次執行的最後一次模型呼叫 prompt 為 60,000 token 並觸發門檻壓縮
- **THEN** 摘要請求的用量紀錄中，cache 讀取 token 占其輸入的絕大部分

#### Scenario: 平台重啟後
- **WHEN** 平台重啟後才需要壓縮一個對話，已拿不到它最後一次請求
- **THEN** 平台以逐字稿方式產生摘要，結果照常保存與使用

#### Scenario: 摘要請求要求使用工具
- **WHEN** 模型在摘要請求中回傳工具呼叫而不是摘要
- **THEN** 平台不執行該工具、不保存摘要，對話維持原狀

### Requirement: 壓縮時截斷保留執行的大型工具結果
門檻或閒置壓縮產生摘要時，若截斷功能開啟，平台 SHALL 在摘要紀錄上記下當時保留範圍的最後一則訊息，以及當時設定的截斷長度（預設 2,000 字元）。之後使用這份摘要的請求，平台 SHALL 對「摘要涵蓋範圍之後、到紀錄的保留範圍終點為止」的訊息中，文字超過該長度的工具結果，只送出開頭該長度的文字，並附上固定提示，說明內容已因對話壓縮截斷、需要完整內容時請重新呼叫工具。工具呼叫（名稱與參數）、圖片、錯誤標記與其他訊息 MUST 原樣送出，保留範圍終點之後的訊息 MUST NOT 截斷。截斷範圍與長度 MUST 取自摘要紀錄而非當下設定，使用同一份摘要的請求形狀一致。保存的對話歷史 MUST 維持完整且只附加。沒有截斷紀錄的摘要（含此功能上線前產生的摘要）MUST 照舊送出完整的保留內容。營運者 MUST 能在設定檔調整截斷長度，或關閉截斷；變更只影響之後產生的摘要。

#### Scenario: 門檻壓縮後截斷大型工具結果
- **WHEN** 一次門檻壓縮保留最近一次執行的原文，該執行含一個 30,000 字元與一個 500 字元的工具結果，截斷長度為 2,000 字元
- **THEN** 之後的請求以摘要開頭，接著該執行的訊息：30,000 字元的工具結果只剩前 2,000 字元加上截斷提示，500 字元的工具結果與所有工具呼叫原樣保留

#### Scenario: 閒置摘要套用時截斷
- **WHEN** 一份閒置摘要在快取過期後第一次被使用，保留的執行含超過截斷長度的工具結果
- **THEN** 該請求送出的保留執行中，超過長度的工具結果已截斷

#### Scenario: 截斷後的新訊息不受影響
- **WHEN** 壓縮之後，同一對話的新執行呼叫工具並取得 30,000 字元的結果
- **THEN** 該結果在之後的請求中原樣送出（只受既有的上下文清理規則影響），直到下一次壓縮

#### Scenario: 同一份摘要的請求形狀一致
- **WHEN** 壓縮後同一對話在 2 分鐘內連續有兩次執行，且沒有產生新摘要
- **THEN** 兩次請求中被截斷的保留內容逐字相同，第二次執行第一次模型呼叫的 cache 讀取涵蓋第一次執行最後一次呼叫的幾乎整個 prompt

#### Scenario: 營運者改截斷長度
- **WHEN** 營運者把截斷長度改為 5,000 字元並重新啟動平台
- **THEN** 已存在的摘要仍以它記錄的長度截斷，之後產生的摘要才以 5,000 字元截斷

#### Scenario: 營運者關閉截斷
- **WHEN** 營運者在設定檔關閉截斷並重新啟動平台
- **THEN** 之後產生的摘要不記錄截斷，使用它們的請求送出完整的保留內容；已有截斷紀錄的摘要照舊截斷

#### Scenario: 上線前的摘要
- **WHEN** 對話最新的可用摘要是此功能上線前產生的
- **THEN** 請求照舊送出完整的保留內容，不截斷

#### Scenario: 需要被截斷的內容
- **WHEN** 使用者追問的細節只在被截斷的工具結果後段
- **THEN** 模型可依保留的工具呼叫再次呼叫工具取得，截斷不影響之後的工具呼叫

#### Scenario: 保存的歷史不變
- **WHEN** 請求中的工具結果被截斷
- **THEN** 平台資料庫中該訊息的內容完全不變

### Requirement: 平台提示避免不必要的工具呼叫
平台給 Agent 的基本指示 SHALL 要求只在需要工具結果時才呼叫工具：不要為了測試 sandbox、表示進度或暫停而執行佔位指令（例如 `echo`、`true`、`sleep`），也不要只為了取得現在時間而執行 `date`，並說明現在時間已在 user message 的 context 中提供。這段指示 MUST 是固定文字，不影響 system prompt 的可快取性。

#### Scenario: 基本指示包含避免佔位指令
- **WHEN** 平台為任一 Agent 組出 system prompt
- **THEN** 工具使用的指示中說明只在需要結果時呼叫工具，並舉出 `echo`、`true`、`sleep` 等佔位指令為不該做的例子

#### Scenario: 基本指示說明時間來源
- **WHEN** 平台為任一 Agent 組出 system prompt
- **THEN** 指示中說明現在時間已在 user message 中提供，不需要執行 `date` 取得

#### Scenario: 指示不含動態內容
- **WHEN** 同一個 Agent 在不同時間的兩次執行組出 system prompt
- **THEN** 兩次的 system prompt 完全相同

### Requirement: Sandbox 預裝工具
執行工具的 sandbox SHALL 預裝下列工具，讓 Agent 不需要安裝套件或連網就能使用：`python3` 與 Python 套件 matplotlib、numpy、pillow、openpyxl、python-docx；指令 `git`、`curl`、`unzip`、`file`；中日韓字型 Noto Sans CJK 與 Noto Serif CJK，以及 fontconfig（`fc-list`、`fc-match`）。matplotlib MUST 預設使用不需顯示器的 Agg backend，預設的 sans-serif 字型 MUST 是 Noto Sans CJK，讓 Agent 不另外設定字型就能畫出中文標籤。這些工具 MUST 能在平台套用的限制下使用：root filesystem 唯讀、沒有網路、以非 root 的 uid 執行。Python 套件的版本 MUST 固定，含所有相依套件，同一份 image 定義每次 build 都裝出相同版本。

#### Scenario: 沒有網路也能畫中文圖表
- **WHEN** 網路模式為 none 的 Agent 在 sandbox 中用 matplotlib 畫一張標題與標籤為中文的圖表並存成 PNG，且沒有設定任何字型
- **THEN** 圖表成功存檔，過程中沒有缺字警告，使用的字型是 Noto Sans CJK

#### Scenario: 預裝的 Python 套件不需安裝
- **WHEN** Agent 在 sandbox 中 `import matplotlib, numpy, PIL, openpyxl, docx`
- **THEN** 全部成功載入，不需要執行 `pip install`

#### Scenario: 確認檔案類型
- **WHEN** Agent 對自己產出的 PNG 執行 `file`
- **THEN** 指令成功，輸出辨識為 PNG 圖檔

#### Scenario: 找得到中文字型
- **WHEN** Agent 在 sandbox 中以 `fc-match` 查詢繁體中文的 sans-serif 字型
- **THEN** 結果為 Noto Sans CJK

### Requirement: 平台提示說明 sandbox 預裝工具
平台給 Agent 的基本指示 SHALL 在環境說明中列出 sandbox 預裝的主要工具（含 matplotlib、numpy、pillow、openpyxl、python-docx 與 `file`），並說明 matplotlib 已預設 Agg backend 與中日韓字型：不需要尋找字型，也不要為了中文標籤設定 `font.family` 或 `font.sans-serif`。這段指示 MUST 是固定文字，不影響 system prompt 的可快取性。

#### Scenario: 基本指示列出預裝工具
- **WHEN** 平台為任一 Agent 組出 system prompt
- **THEN** 環境說明中列出 matplotlib 等預裝工具與 `file`

#### Scenario: 基本指示說明中文字型已預設
- **WHEN** 平台為任一 Agent 組出 system prompt
- **THEN** 指示中說明 matplotlib 已預設中日韓字型，不需要尋找字型或設定 `font.family`／`font.sans-serif`

#### Scenario: 指示不因執行而不同
- **WHEN** 同一個 Agent 在不同時間的兩次執行組出 system prompt
- **THEN** 兩次的 system prompt 完全相同

### Requirement: 檔案檢視工具說明看不到圖片
檔案檢視工具要檢視的檔案是 PNG、JPEG、GIF 或 WebP 圖片（依檔頭判斷，不看副檔名）時，系統 SHALL 回傳錯誤，內容 MUST 包含：檔案的圖片類型；模型無法透過任何工具看到圖片，所以不要重試檢視；以及檢查圖片的替代方式（以 bash 執行 `file` 取得類型與像素尺寸，或用 Python 的 PIL 讀取尺寸）。其他二進位檔維持原本的錯誤。平台給 Agent 的基本指示 MUST 在環境說明中說明模型看不到圖片（包含自己產生的圖），要檢查圖片時改用 `file` 或 Python。

#### Scenario: 檢視 PNG 圖檔
- **WHEN** 模型以檔案檢視工具檢視 `/workspace/radar.png`（PNG 檔）
- **THEN** 工具回傳錯誤，說明這是 PNG 圖片、模型看不到圖片、不要重試，並建議用 `file` 或 Python（PIL）檢查

#### Scenario: 依檔頭判斷圖片
- **WHEN** 模型檢視副檔名為 `.dat`、但內容是 JPEG 的檔案
- **THEN** 工具回傳的錯誤說明這是 JPEG 圖片

#### Scenario: 其他二進位檔
- **WHEN** 模型檢視不是圖片的二進位檔
- **THEN** 工具回傳原本的二進位檔錯誤，建議以 bash（例如 `file`、`xxd`）處理

#### Scenario: 基本指示說明看不到圖片
- **WHEN** 平台為任一 Agent 組出 system prompt
- **THEN** 環境說明中說明模型看不到圖片，要檢查圖片時使用 `file` 或 Python

### Requirement: 平台提示規範最終回覆的內容
平台給 Agent 的基本指示 SHALL 說明：最終回覆會原樣送給使用者，只能包含使用者需要看的內容；語言與書寫系統 MUST 與使用者一致（例如使用者寫繁體中文時用繁體，不用簡體）；不得包含寫給自己的筆記，也不描述工具呼叫、錯誤或自己的處理過程，除非那是使用者需要知道的結果。這段指示 MUST 是固定文字，不影響 system prompt 的可快取性。

#### Scenario: 基本指示說明最終回覆的對象
- **WHEN** 平台為任一 Agent 組出 system prompt
- **THEN** 工具使用的指示中說明最終回覆會原樣送給使用者，只寫使用者需要看的內容，不寫給自己的筆記

#### Scenario: 基本指示要求書寫系統一致
- **WHEN** 平台為任一 Agent 組出 system prompt
- **THEN** 指示中要求回覆的語言與書寫系統與使用者一致，並以繁體與簡體中文為例

### Requirement: 壓縮的效益門檻
門檻壓縮或閒置壓縮準備發出摘要呼叫前，平台 SHALL 估計本次要摘要的新訊息大小：前一份摘要涵蓋範圍之後、保留範圍之前的訊息，以該對話最後一次模型請求實際的 prompt token 數，按這些訊息占該請求送出內容的位元組比例換算。估計值低於營運者設定的最小值（預設 10,000 token）時，平台 MUST NOT 發出摘要呼叫，對話維持原狀，之後的執行照常送出目前可用的歷史。營運者 MUST 能在設定檔調整最小值，設為 0 時不做此檢查。

#### Scenario: 新內容太少不壓縮
- **WHEN** 一個已有摘要的對話執行結束後觸發閒置壓縮，前一份摘要之後、保留範圍之前只有一次小型執行，估計約 3,000 token，最小值為 10,000 token
- **THEN** 平台不發出摘要呼叫，不保存新摘要，也不產生壓縮用量

#### Scenario: 新內容足夠照常壓縮
- **WHEN** 一個對話觸發門檻壓縮，要摘要的新訊息估計為 35,000 token
- **THEN** 平台照常發出摘要呼叫並保存新摘要

#### Scenario: 營運者關閉效益門檻
- **WHEN** 營運者把最小值設為 0 並重新啟動平台
- **THEN** 平台只依既有的門檻與閒置條件決定是否壓縮

### Requirement: 摘要的長度與識別碼
兩種摘要方式（逐字稿方式與沿用快取方式）的摘要指示 SHALL 要求摘要不超過固定的長度上限（約 2,000 token，以中文約 3,000 字為準），並說明超過時優先刪減已完成事項的細節。指示 MUST 要求保留仍在進行中的事項所需、且無法由工具重新查回的識別碼；Google Drive 檔案與資料夾 id MUST NOT 列入摘要的識別碼清單，改為一句提示：需要時以 Drive 的列出檔案工具查詢（該工具列出 Agent 可存取的全部檔案與資料夾，含 Agent 自己建立的）。沿用快取方式只改變最後一則摘要指示，工具、系統指示、thinking 與 context editing 設定 MUST 與原請求相同。

#### Scenario: 摘要不再列出 Drive id
- **WHEN** 一個對話中 Agent 建立了 30 個 Drive 資料夾，之後該對話被壓縮
- **THEN** 摘要請求的指示要求不列出 Drive 檔案與資料夾 id，並提示需要時呼叫列出檔案工具

#### Scenario: 摘要後仍能找回 Drive 檔案
- **WHEN** 壓縮後使用者要求 Agent 修改先前建立的 Drive 檔案
- **THEN** Agent 能以列出檔案工具取得該檔案 id 並完成修改

#### Scenario: 沿用快取不受影響
- **WHEN** 一次閒置壓縮以沿用快取方式產生摘要
- **THEN** 摘要請求除了最後一則指示與 `max_tokens` 外與原請求相同，用量紀錄中 cache 讀取占輸入的絕大部分

### Requirement: 訊息附帶現在時間與時區
每次執行送給模型的新 user message SHALL 在開頭的 context 中提供現在時間（通道訊息為收到訊息的時間，排程觸發與其他沒有收到時間的執行為開始時間），以該 Agent 所屬 workspace 的時區（見 tenant-management 的「workspace 時區」）呈現：RFC 3339 本地時間含 UTC 偏移、精確到秒，後面附上該時區下的英文星期幾與 IANA 時區名稱，例如 `2026-12-04T10:15:00+08:00 (Friday, Asia/Taipei)`。workspace 未設定時區時 MUST 以 UTC 呈現，格式為 `2026-12-04T02:15:00Z (Friday, UTC)`，MUST NOT 另外提示時區未知。時區 MUST 在每次執行開始時讀取，owner 修改後的下一次執行即生效；已存入對話歷史的訊息 MUST NOT 被改寫。時間與時區 MUST NOT 出現在 system prompt 或工具定義中，同一個 Agent 在不同時間、不同時區設定下組出的 system prompt 與工具定義 MUST byte-identical。所有執行來源（Discord、LINE、console 私訊與共用 session、排程觸發）一律適用。

#### Scenario: 已設定時區
- **WHEN** workspace 時區為 `Asia/Taipei`，使用者在 2026-12-04 02:15:00 UTC 傳訊息給 Agent
- **THEN** 該 user message 的 context 包含 `2026-12-04T10:15:00+08:00 (Friday, Asia/Taipei)`

#### Scenario: 本地日期與 UTC 日期不同
- **WHEN** workspace 時區為 `Asia/Taipei`，使用者在 2026-12-03 17:30:00 UTC 傳訊息
- **THEN** context 包含 `2026-12-04T01:30:00+08:00 (Friday, Asia/Taipei)`，日期與星期幾都依本地時間

#### Scenario: 未設定時區
- **WHEN** workspace 未設定時區，使用者在 2026-12-04 02:15:00 UTC 傳訊息
- **THEN** context 包含 `2026-12-04T02:15:00Z (Friday, UTC)`，且不含任何「時區未知」的說明

#### Scenario: 排程觸發的執行
- **WHEN** workspace 時區為 `Asia/Tokyo`，一個排程在 2026-12-04 00:00:00 UTC 觸發 Agent 執行
- **THEN** 該次 user message 的 context 包含 `2026-12-04T09:00:00+09:00 (Friday, Asia/Tokyo)`

#### Scenario: 修改時區後的下一次執行
- **WHEN** owner 把時區從未設定改為 `Asia/Taipei`，之後同一個對話有新訊息
- **THEN** 新訊息的 context 使用 `Asia/Taipei`，對話歷史中較早訊息的 context 維持原本的 UTC 文字

#### Scenario: system prompt 與工具定義不含時區
- **WHEN** 同一個 Agent 分別在時區未設定與設定為 `Asia/Taipei` 時執行
- **THEN** 兩次的 system prompt 與工具定義 byte-identical，都不含時間，也不因 workspace 的時區設定而改變（工具說明中固定的範例文字除外）

