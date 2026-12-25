# console-chat Specification

## Purpose
在 console 內提供與 Agent 對話的 Chat 頁（第一方的 `console` channel）：成員與每個 Agent 的私訊、綁定一個 Agent 的共用 session（提及才觸發），以 server-sent events 即時呈現回覆、處理狀態與進度，並與 Discord、LINE 適用相同的執行規則、額度與對話紀錄的保存與刪除。
## Requirements
### Requirement: Chat 頁的存取範圍
console SHALL 為每個 workspace 提供 Chat 頁，並在導覽列顯示入口。只有該 workspace 的成員（owner 或 admin）能開啟 Chat 頁、讀取其中的對話與發言；非成員與不存在的 workspace MUST 得到與其他 workspace 頁面相同的 404。Chat 頁 MUST 沿用 console 的登入、兩步驟驗證、session 與 CSRF 規則；成員被移出 workspace 後 MUST 立即無法再讀取或發言，已開啟的即時更新連線 MUST 在下一次事件前結束。workspace 停權時 MUST NOT 能發言。

#### Scenario: 成員開啟 Chat 頁
- **WHEN** workspace 的 admin 開啟 `/console/w/<ws>/chat`
- **THEN** 顯示 Chat 頁，導覽列的 Chat 項目標示為目前頁面

#### Scenario: 非成員開啟他人的 Chat 頁
- **WHEN** 已登入但不是該 workspace 成員的使用者開啟其 Chat 頁或任一對話網址
- **THEN** 回應 404，頁面與不存在的 workspace 相同

#### Scenario: 被移出後的即時連線
- **WHEN** 成員正開著某個 session，owner 把該成員移出 workspace，之後 session 有新訊息
- **THEN** 該成員的即時更新連線結束且收不到新訊息，重新整理得到 404

### Requirement: Chat 頁版面
Chat 頁 SHALL 以通訊軟體的方式呈現：一側列出「Agent」清單（本 workspace 已啟用的 Agent，每一項代表自己與該 Agent 的私訊）與「Session」清單（本 workspace 所有共用 session，顯示名稱與綁定的 Agent，並有建立 session 的入口），選取任一項後在另一側顯示對話與輸入框。每條對話 MUST 有自己的網址，可重新整理或加入書籤。在 360px 寬的螢幕上，清單與對話 MUST 分成兩個畫面，從對話可返回清單，且不出現整頁水平捲動。所有可操作元素 MUST 有可見的鍵盤 focus 樣式，頁面 MUST 遵守 console 的 CSP（只載入同源 script，不使用 inline script）。

#### Scenario: 選取 Agent 開啟私訊
- **WHEN** 成員在 Agent 清單點選 `helper`
- **THEN** 對話區顯示自己與 `helper` 的私訊紀錄，網址為該私訊的網址

#### Scenario: 手機寬度
- **WHEN** 成員以 360px 寬的螢幕開啟 Chat 頁並點選一個 session
- **THEN** 畫面切換為該 session 的對話，並提供返回清單的操作，頁面沒有水平捲動

#### Scenario: 停用的 Agent
- **WHEN** 某 Agent 被停用
- **THEN** 它不出現在 Agent 清單；綁定它的 session 仍列在 Session 清單並可閱讀紀錄，但發言時顯示該 Agent 已停用，不啟動執行

### Requirement: 成員私訊
每位成員與每個 Agent 之間 SHALL 各有一條私訊對話，只有該成員本人能讀取與發言，其他成員（包含 owner）MUST NOT 能看到或開啟。私訊中的每一則訊息都 MUST 觸發該 Agent 執行，後續訊息延續同一條對話的歷史（依 agent-runtime 的「對話 session 延續」）。不同成員、不同 Agent 的私訊 MUST 互相獨立。

#### Scenario: 私訊觸發執行
- **WHEN** 成員在與 `helper` 的私訊送出「整理本週待辦」
- **THEN** `helper` 執行並把回覆顯示在該私訊中

#### Scenario: 他人無法讀取私訊
- **WHEN** owner 以另一位 admin 與 `helper` 私訊的網址開啟頁面
- **THEN** 回應 404，不顯示任何內容

#### Scenario: 私訊延續上下文
- **WHEN** 成員先在私訊說「暗號是 PINEAPPLE」，之後問「暗號是什麼？」
- **THEN** Agent 回答 PINEAPPLE

### Requirement: 私訊開始新對話
成員 SHALL 能在自己的私訊中開始新對話。之後的訊息 MUST 從空白的模型歷史開始；舊對話的模型歷史 MUST 保留，MUST NOT 被刪除或修改。私訊的對話紀錄 MUST 保留舊訊息，並以分隔標示新對話的開始。該私訊已有執行中的請求時，該次執行 MUST 在舊對話中完成。

#### Scenario: 開始新對話
- **WHEN** 成員在私訊按「開始新對話」後問「暗號是什麼？」
- **THEN** Agent 不知道先前的暗號；紀錄中仍看得到舊訊息，並在新對話開始處顯示分隔

### Requirement: 共用 session 管理
成員 SHALL 能建立共用 session，指定名稱與一個本 workspace 已啟用的 Agent；Agent 在建立後 MUST NOT 能更換。所有成員 MUST 能在 Session 清單看到並開啟每個 session、在其中發言，並能修改 session 名稱。只有建立者與 owner 能刪除 session，刪除前 MUST 要求確認；刪除後該 session 的對話紀錄 MUST 一併刪除，不再出現在任何清單，也 MUST NOT 再作為排程的送達位置。同一個 Agent 可以綁定多個 session，每個 session 的對話歷史互相獨立。

#### Scenario: 建立 session
- **WHEN** admin 建立名稱為「行銷群模擬」、Agent 為 `helper` 的 session
- **THEN** Session 清單出現該 session 並標示 `helper`，其他成員也看得到

#### Scenario: 不能更換 Agent
- **WHEN** 送出的請求試圖把既有 session 的 Agent 改為 `writer`
- **THEN** 系統拒絕，session 仍綁定 `helper`

#### Scenario: 非建立者的 admin 刪除
- **WHEN** 一位不是建立者的 admin 試圖刪除 session
- **THEN** 系統拒絕並說明只有建立者或 owner 能刪除，session 不受影響

#### Scenario: 刪除 session
- **WHEN** 建立者確認刪除 session
- **THEN** session 與其對話紀錄被刪除，以該 session 為送達位置的排程在下次到期時記錄送達失敗

### Requirement: Session 的觸發規則
共用 session SHALL 採群組規則：只有提及綁定 Agent 的訊息會觸發執行。提及是指訊息中出現 `@<Agent ID>`（不分大小寫），`@` 前面不是英數字或 email 常用符號（`_ - . + @`），且 ID 後面不是 ID 可用的字元、也不是緊接英數字的 `.`（網域延續）；中文等文字可以直接接在提及前後。未提及的訊息 MUST 顯示給所有成員，但 MUST NOT 送給 Agent，也 MUST NOT 出現在 Agent 的對話歷史中；觸發的訊息以原文送給 Agent。輸入框 SHALL 在輸入 `@` 時提示綁定的 Agent ID。

#### Scenario: 未提及的訊息
- **WHEN** 成員在綁定 `helper` 的 session 送出「午餐吃什麼？」
- **THEN** 訊息顯示給所有成員，`helper` 不執行

#### Scenario: 提及後觸發
- **WHEN** 成員送出「@helper 列出本週待辦」
- **THEN** `helper` 執行並在 session 中回覆

#### Scenario: 閒聊不進入 Agent 的歷史
- **WHEN** session 中先有未提及的訊息「暗號是 MANGO」，之後有人送出「@helper 暗號是什麼？」
- **THEN** `helper` 不知道 MANGO

#### Scenario: 看起來像提及但不是
- **WHEN** 成員送出「寄到 team@helper.example」或「@helper2 你好」
- **THEN** 不視為提及 `helper`，不啟動執行

#### Scenario: 中文緊接提及
- **WHEN** 成員送出「幫我@helper 查一下」
- **THEN** 視為提及 `helper`，啟動執行

### Requirement: 發言者身分
每則成員訊息 SHALL 記錄發言者的平台帳號，並以帳號的顯示名稱呈現。觸發執行時，系統 MUST 以該帳號作為該次執行的發起者：發言者名稱放進給模型的訊息 context，技能修改與排程提案以該帳號（及其在 workspace 的角色）為操作者，與 Discord、LINE 中的同一位成員相同。訊息 MUST 不得為空白，長度上限 MUST 由平台設定（預設 8,000 字元），超過時拒絕並說明。

#### Scenario: 多人在同一 session
- **WHEN** Mei 與 Ken 先後在同一 session 提及 `helper` 發問
- **THEN** 紀錄中兩則訊息分別顯示 Mei 與 Ken，`helper` 收到的訊息 context 標示各自的發言者

#### Scenario: 技能修改記錄發言者
- **WHEN** Agent 允許在聊天中修改技能，admin 在 session 中提及 Agent 要求修改技能
- **THEN** 技能被修改，修改紀錄的操作者是該 admin（含其角色），與在 Discord 中由該 admin 要求的結果相同

#### Scenario: 訊息過長
- **WHEN** 成員送出超過長度上限的訊息
- **THEN** 系統拒絕並說明上限，不寫入紀錄、不啟動執行

### Requirement: 即時更新
正在看某條對話的每位成員 SHALL 在不重新整理的情況下收到該對話的新訊息（含其他成員的訊息）、Agent 回覆、平台通知、執行進度與處理狀態。連線中斷後重新連線時，系統 MUST 補送中斷期間新增的紀錄，不重複也不遺漏。執行 MUST NOT 綁定任何連線：發言者關閉頁面或斷線後，執行照常完成，結果保存在紀錄中。沒有 script 時，成員仍 MUST 能以一般表單發言，送出後回到該對話並看到目前的紀錄。

#### Scenario: 其他成員即時看到
- **WHEN** Mei 與 Ken 同時開著同一 session，Ken 送出訊息
- **THEN** Mei 的頁面不需重新整理就顯示 Ken 的訊息

#### Scenario: 斷線後補送
- **WHEN** 成員的連線中斷期間 Agent 送出回覆，之後連線恢復
- **THEN** 頁面補上該回覆，且不重複顯示中斷前已收到的訊息

#### Scenario: 關閉頁面後完成
- **WHEN** 成員送出訊息後立即關閉頁面，稍後再開啟該對話
- **THEN** 紀錄中有該次執行的回覆

#### Scenario: 沒有 script 時發言
- **WHEN** 瀏覽器停用 script，成員在私訊送出訊息
- **THEN** 頁面回到該私訊並顯示剛送出的訊息；執行完成後重新整理可看到回覆

### Requirement: 執行進度與回覆呈現
console channel SHALL 顯示處理狀態（處理中、完成、失敗）與執行進度，進度內容與其他 channel 相同（依 agent-runtime 的進度事件，只顯示工具類別，不含參數、輸出或錯誤內容），執行結束後進度依平台的進度顯示設定收合或移除。Agent 回覆與平台通知 SHALL 以 Markdown 呈現（含表格與程式碼區塊）；回覆中的 HTML MUST 以文字顯示、MUST NOT 被瀏覽器執行，連結只允許 `http`、`https` 與 `mailto`。console channel SHALL 提供輸出格式提示，說明可以使用 Markdown（依 agent-runtime 的「Output format」）。

#### Scenario: 顯示進度
- **WHEN** Agent 在私訊中執行並呼叫 bash 工具
- **THEN** 對話中顯示處理中與「執行指令」的進度，完成後顯示回覆與完成狀態

#### Scenario: 回覆含 HTML
- **WHEN** Agent 回覆的文字包含 `<script>alert(1)</script>`
- **THEN** 頁面以文字顯示該內容，不執行任何 script

### Requirement: 與其他 channel 一致的執行規則
console channel 中的執行 SHALL 與已綁定 channel 的 thread 中的執行相同：提供相同的工具（含連接器與技能修改工具），適用相同的額度、併發、逾時、步驟上限與「同一對話依序執行」限制，用量歸屬到租戶與該 Agent。例外：console 私訊中的執行 MUST NOT 提供排程工具（見 agent-runtime 的「排程工具」）。無法執行時（額度用盡、Agent 停用、超過個人發言速率、平台正在重新啟動），系統 MUST 在該對話以平台通知說明原因；併發已滿時訊息 MUST 排隊並維持處理中，而不是被拒絕。每次執行的 run 紀錄 MUST 記錄管道為 `console`、觸發方式為訊息。

#### Scenario: 額度用盡
- **WHEN** 租戶額度已用盡，成員在私訊送出訊息，Agent 使用平台憑證
- **THEN** 不啟動執行，對話中顯示額度已用盡的通知

#### Scenario: 同一對話依序
- **WHEN** session 中 `helper` 尚在執行，另一位成員再次提及 `helper`
- **THEN** 第二則訊息排入佇列，前一次執行結束後才處理

#### Scenario: 用量頁的管道
- **WHEN** 成員在 Chat 頁觸發一次執行後查看用量頁的執行列表
- **THEN** 該次執行的管道顯示為 Console

### Requirement: 對話紀錄的保存與刪除
系統 SHALL 保存每條私訊與 session 的對話紀錄，包含成員訊息（含未觸發的訊息）、Agent 回覆、平台通知與排程送達的結果，並記錄時間與發言者。被拒絕而沒有執行的訊息 MUST 也保存在紀錄中。對話紀錄 MUST 只顯示在 Chat 頁，MUST NOT 出現在日誌、run 紀錄或營運者查詢中。session 被刪除時刪除其紀錄；Agent 被刪除時刪除所有綁定它的 session 與私訊紀錄；workspace 被刪除時刪除其所有紀錄；成員被移出 workspace 時刪除其私訊紀錄，其在 session 中的訊息保留並以原名稱顯示。

#### Scenario: 刪除 Agent
- **WHEN** owner 刪除 Agent `helper`
- **THEN** 所有與 `helper` 的私訊紀錄與綁定 `helper` 的 session 一併刪除

#### Scenario: 成員被移出
- **WHEN** owner 把 Ken 移出 workspace
- **THEN** Ken 的私訊紀錄被刪除；Ken 在 session 中的舊訊息仍顯示為 Ken

