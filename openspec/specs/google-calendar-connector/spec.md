# google-calendar-connector Specification

## Purpose
讓 Agent 在使用者明確授權下，依需求建立並管理屬於該 Agent 的 Google 日曆：workspace 成員在 console 的 Agent「Google 服務」分頁授權（只用 `calendar.app.created` scope）並管理日曆清單，Agent 透過由平台執行的日曆工具建立日曆，並在這些日曆上排定事件與提醒，不碰使用者既有的日曆，Google 憑證只留在平台。

## Requirements

### Requirement: 以最小權限授權 Calendar
Calendar 連接器 SHALL 只申請 `calendar.app.created` scope（及登入識別所需的最小 scope）。系統 MUST NOT 申請任何可讀取或修改使用者既有日曆、事件、日曆清單或日曆設定的 scope（例如 `calendar`、`calendar.events`、`calendar.readonly`、`calendar.calendarlist.readonly`）。

#### Scenario: OAuth 同意畫面
- **WHEN** 管理者開始為 Agent 授權 Google Calendar
- **THEN** Google 同意畫面只列出「建立次要日曆，以及查看、建立、變更及刪除這類日曆的活動」相關權限

### Requirement: Calendar 工具
已授權 Calendar 的 Agent 在執行時 SHALL 可使用工具列出（依時間範圍與關鍵字）、建立、修改與刪除其日曆上的事件。事件工具 MUST 接受選填的日曆 id：建立事件時沒指定就使用預設日曆；列出事件時沒指定就查詢 Agent 記錄的所有日曆，結果 MUST 標示每個事件所屬的日曆；修改與刪除時沒指定就在 Agent 記錄的日曆中尋找該事件。建立與修改 MUST 支援標題、起訖時間與時區、全天事件、說明、地點、重複規則與提醒覆寫（彈出通知或 Email、提前分鐘數）。工具 MUST 由平台執行，MUST NOT 在 Agent 的 sandbox 中執行。

#### Scenario: 建立有提醒的事件
- **WHEN** Agent 呼叫建立工具，在明天 15:00–16:00（Asia/Taipei）建立「繳電話費」並設定提前 30 分鐘彈出通知，沒有指定日曆
- **THEN** 事件出現在 Agent 的預設日曆上，Google 會在 14:30 對使用者發出通知，工具回傳事件 id、所屬日曆與時間

#### Scenario: 建立在指定日曆
- **WHEN** Agent A 有「行程」（預設）與「專案 X」，Agent 指定「專案 X」的 id 建立「期中報告」
- **THEN** 「期中報告」出現在「專案 X」上，不在「行程」上

#### Scenario: 列出事件
- **WHEN** Agent A 有「行程」與「專案 X」，都有本週事件，Agent 沒指定日曆就查詢本週事件
- **THEN** 工具回傳兩本日曆本週事件的 id、標題、起訖時間、提醒設定，以及每個事件所屬的日曆 id 與名稱

#### Scenario: 列出指定日曆的事件
- **WHEN** Agent 指定「專案 X」的 id 查詢本週事件
- **THEN** 工具只回傳「專案 X」上的本週事件

#### Scenario: 修改與刪除
- **WHEN** Agent 以事件 id 呼叫修改工具把事件延後一小時（沒指定日曆），之後再以刪除工具刪除另一個在「專案 X」上的事件（沒指定日曆）
- **THEN** 前者時間更新，後者從「專案 X」移除

#### Scenario: 不合法的時間
- **WHEN** Agent 提供結束早於開始的時間，或無法解析的時間、時區或重複規則
- **THEN** 工具回傳說明錯誤原因的結果，不建立或修改事件，也不自動建立日曆

### Requirement: 尚未授權與授權失效
Calendar 工具在 Agent 尚未授權或授權已失效時，SHALL 回傳需要重新授權的錯誤，並提示請 workspace 成員在 console 搜尋「<Agent 名稱> Google 服務」連接 Google 日曆。錯誤 MUST NOT 包含網址或 slash command。日曆在 Google 端失效時依「日曆在 Google 端失效」處理，MUST NOT 要求重新授權。

#### Scenario: 尚未授權
- **WHEN** Agent 啟用了 Calendar 連接器但尚未完成授權，模型呼叫任一 Calendar 工具
- **THEN** 工具回傳需要授權的錯誤，並提示請 workspace 成員在 console 搜尋「<Agent 名稱> Google 服務」連接

#### Scenario: refresh token 失效
- **WHEN** Google 回報 refresh token 已失效或被使用者撤銷
- **THEN** 工具回傳需要重新授權，並提示請 workspace 成員在 console 搜尋「<Agent 名稱> Google 服務」重新連接

#### Scenario: 專用日曆被刪除
- **WHEN** 使用者已在 Google 刪除 Agent 的日曆，模型指定該日曆呼叫 Calendar 工具
- **THEN** 工具回傳該日曆已不存在並已從清單移除，不要求重新連接 Google

#### Scenario: 尚未授權時不自動建立日曆
- **WHEN** 尚未授權、也沒有日曆的 Agent 呼叫建立事件工具
- **THEN** 工具回傳需要授權的錯誤，不嘗試建立日曆

### Requirement: 撤銷 Calendar 授權
租戶成員 SHALL 能在 console 的「Google 服務」分頁撤銷 Agent 的 Calendar 授權。撤銷後系統 MUST 刪除該 Agent 保存的 Calendar 憑證並停用該 Agent 的 Calendar 連接器，Calendar 工具不再可用；該 Agent 的日曆記錄 MUST 保留，以便重新連接後繼續使用；日曆與其事件 MUST 保留在使用者的 Google 帳號中，頁面 MUST 說明使用者可自行在 Google 日曆刪除它們。

#### Scenario: 撤銷授權
- **WHEN** 有兩本日曆的 Agent A，成員在「Google 服務」分頁中斷 Google 日曆連接
- **THEN** Agent A 的 Calendar 工具不再可用，資料庫中不再有其 Calendar 憑證，Agent A 的 Calendar 連接器為停用，兩本日曆仍在 Google 日曆中，分頁仍列出這兩本日曆

#### Scenario: 不影響 Drive
- **WHEN** Agent A 同時授權了 Drive 與 Calendar，成員中斷 Google 日曆連接
- **THEN** Agent A 的 Drive 工具仍可正常使用

### Requirement: 引導使用者啟用 Calendar
平台已開啟 Google Calendar、但 Agent 未啟用 Calendar 連接器時，Agent SHALL 知道平台提供 Google Calendar：使用者要求排定行程或提醒時，Agent MUST 告知可請 workspace 成員在 console 搜尋「<Agent 名稱> Google 服務」連接 Google 日曆，MUST NOT 宣稱平台無法連接 Google 日曆，MUST NOT 提供網址或 slash command。平台未開啟時，Agent MUST NOT 提及連接 Google 日曆的方式。

#### Scenario: 使用者要求設定提醒
- **WHEN** 平台已開啟 Google Calendar，使用者向未啟用 Calendar 連接器的 Agent「行銷助理」說「明天下午三點提醒我繳費」
- **THEN** Agent 回覆可請 workspace 成員在 console 搜尋「行銷助理 Google 服務」連接 Google 日曆

#### Scenario: 平台沒有 Calendar
- **WHEN** 平台沒有開啟 Google Calendar，使用者向 Agent 要求設定日曆提醒
- **THEN** Agent 的回覆不提及 console 的 Google 服務設定或任何連接方式

### Requirement: Calendar 憑證不暴露給 Agent
Calendar 的 access token 與 refresh token SHALL 只由平台保存與使用。Agent 的 sandbox（環境變數、檔案系統）、模型的輸入內容與工具結果中 MUST NOT 出現 Google 憑證。refresh token MUST 以架設者提供的主金鑰加密後保存。

#### Scenario: 檢查執行環境
- **WHEN** 已授權 Calendar 的 Agent 執行中檢視其 sandbox 內的檔案系統與環境變數
- **THEN** 找不到任何 Google access token 或 refresh token

#### Scenario: 檢查模型輸入
- **WHEN** Agent 使用 Calendar 工具後，檢視該次送給模型的完整內容
- **THEN** 其中只有事件內容與中繼資料，沒有任何 Google 憑證

### Requirement: 從 console 發起 Calendar 授權
租戶成員 SHALL 能在 console 的 Agent「Google 服務」分頁為該 Agent 發起 Calendar 授權。系統 MUST 先為 Agent 啟用 Calendar 連接器（不改變 Agent 的其他設定，包含停用狀態），再把成員導向 Google OAuth 流程；發起時 MUST NOT 要求輸入日曆名稱。流程完成、取消或失敗時，MUST 把成員帶回該 Agent 的「Google 服務」分頁並顯示結果。

#### Scenario: 發起授權
- **WHEN** 成員在 Agent A 的「Google 服務」分頁按下連接 Google 日曆
- **THEN** Agent A 的 Calendar 連接器被啟用，成員被導向 Google 同意畫面，完成後的授權歸屬於 Agent A，成員回到該分頁並看到已連接的訊息

#### Scenario: 已停用的 Agent
- **WHEN** 成員為已停用的 Agent A 連接 Google 日曆
- **THEN** Agent A 的 Calendar 連接器被啟用並進入授權流程，Agent A 仍維持停用

#### Scenario: 取消授權
- **WHEN** 成員在 Google 同意畫面按下取消
- **THEN** 成員回到 Agent A 的「Google 服務」分頁，看到 Google 日曆尚未連接的訊息

#### Scenario: 授權連結過期或被竄改
- **WHEN** 有人開啟已過期或簽章無效的授權連結
- **THEN** 系統拒絕並顯示連結無效，不啟動 OAuth 流程

#### Scenario: 其他租戶的 Agent
- **WHEN** 成員以其他租戶的 Agent id 送出連接請求
- **THEN** 系統回應 404，該 Agent 不受影響

### Requirement: 授權不建立日曆
完成 Calendar 授權時，系統 SHALL 只保存憑證，MUST NOT 在使用者的 Google 帳號建立任何日曆。完成後 MUST 回到 console 的「Google 服務」分頁，顯示已連接以及該 Agent 目前記錄的日曆清單（可能是空的）。

#### Scenario: 首次授權
- **WHEN** 成員為還沒有任何日曆的 Agent A 完成首次 Calendar 授權
- **THEN** 授權者的 Google 日曆清單沒有新增日曆，「Google 服務」分頁顯示已連接，並說明 Agent 會在需要時自行建立日曆

#### Scenario: 重新授權保留既有日曆
- **WHEN** Agent A 已有兩本日曆，撤銷授權後成員以同一個 Google 帳號重新連接
- **THEN** 系統不建立新日曆，Agent A 的日曆清單仍是原本那兩本，原有事件都還在

### Requirement: Agent 依需求建立日曆
已授權 Calendar 的 Agent SHALL 能用工具在授權者的 Google 帳號建立新的次要日曆，並指定名稱；新日曆 MUST 記錄為該 Agent 的日曆，時區使用平台的預設時區。每個 Agent 記錄的日曆 MUST NOT 超過 20 本；超過上限、名稱不合法或與該 Agent 既有日曆同名時，工具 MUST 回傳說明原因的錯誤，且不建立日曆。

#### Scenario: 建立新日曆
- **WHEN** 使用者請 Agent A「開一本專案 X 的行事曆」，Agent 以名稱「專案 X」呼叫建立日曆工具
- **THEN** 授權者的 Google 日曆清單出現「專案 X」，工具回傳它的日曆 id 與名稱，之後列出日曆時會看到它

#### Scenario: 達到上限
- **WHEN** Agent A 已記錄 20 本日曆，再呼叫建立日曆工具
- **THEN** 工具回傳已達日曆數量上限的錯誤，Google 帳號中沒有新增日曆

#### Scenario: 同名日曆
- **WHEN** Agent A 已有名為「專案 X」的日曆，再以「專案 X」（頭尾多了空白）呼叫建立日曆工具
- **THEN** 工具回傳已有同名日曆的錯誤，並附上既有日曆的 id

### Requirement: 預設日曆
每個有日曆的 Agent SHALL 恰好有一本預設日曆。Agent 建立第一本日曆時，那本日曆 MUST 成為預設。預設日曆從記錄中移除後，MUST 改由剩下的日曆中最早建立的那本當預設；沒有剩下的日曆時，該 Agent 就沒有預設日曆。

#### Scenario: 第一本日曆成為預設
- **WHEN** 還沒有日曆的 Agent A 建立了「專案 X」
- **THEN** 列出日曆時「專案 X」標示為預設

#### Scenario: 移除預設日曆
- **WHEN** Agent A 有「行程」（預設，最早建立）、「專案 X」、「專案 Y」三本，成員在 console 移除「行程」
- **THEN** 「專案 X」成為預設日曆

### Requirement: 自動建立預設日曆
Agent 還沒有任何日曆時，若呼叫建立事件工具且沒有指定日曆，系統 SHALL 先自動建立一本日曆並設為預設，再把事件建在這本日曆上。名稱為「產品名稱 · Agent 名稱」（Agent 名稱空白時以 Agent 的 slug 代替），不隨語系改變；超過長度上限時保留產品名稱，只截短 Agent 名稱部分。同時發生的多個請求 MUST 只建立一本日曆。

#### Scenario: 第一次建立事件
- **WHEN** 名稱為「行銷助理」、還沒有日曆的 Agent A 呼叫建立事件工具，在明天 15:00 建立「繳電話費」，沒有指定日曆
- **THEN** 授權者的 Google 帳號出現名為「oh my agent · 行銷助理」的日曆，它是 Agent A 的預設日曆，「繳電話費」建在這本日曆上

#### Scenario: Agent 名稱空白
- **WHEN** 名稱空白、slug 為 `helper`、還沒有日曆的 Agent 呼叫建立事件工具，沒有指定日曆
- **THEN** 自動建立的日曆名稱是「oh my agent · helper」

#### Scenario: 過長的 Agent 名稱
- **WHEN** Agent 名稱長到「產品名稱 · Agent 名稱」超過長度上限，該 Agent 第一次建立事件
- **THEN** 自動建立的日曆名稱以「oh my agent · 」開頭，長度恰好等於上限，只截短 Agent 名稱部分

#### Scenario: 同時建立兩個事件
- **WHEN** 還沒有日曆的 Agent A 在同一回合同時呼叫兩次建立事件工具，都沒有指定日曆
- **THEN** 只建立一本預設日曆，兩個事件都建在這本日曆上

#### Scenario: 列出事件不自動建立
- **WHEN** 還沒有日曆的 Agent A 呼叫列出事件工具
- **THEN** 工具回傳沒有任何事件、也還沒有日曆，Google 帳號中沒有新增日曆

### Requirement: 列出與改名日曆
已授權 Calendar 的 Agent SHALL 能用工具列出它記錄的所有日曆（id、名稱、是否為預設），列出時 MUST NOT 呼叫 Google 的日曆清單 API。Agent SHALL 能用工具改名自己記錄中的日曆，改名 MUST 同步到 Google，名稱規則與建立時相同。Agent MUST NOT 能用工具刪除日曆或從記錄中移除日曆。

#### Scenario: 列出日曆
- **WHEN** Agent A 有「行程」（預設）與「專案 X」，呼叫列出日曆工具
- **THEN** 工具回傳這兩本日曆的 id、名稱，並標示「行程」為預設

#### Scenario: Agent 改名日曆
- **WHEN** Agent A 以「專案 X」的 id 呼叫改名工具，把它改為「專案 X（結案）」
- **THEN** Google 日曆中的名稱跟著改變，之後列出日曆時顯示新名稱

#### Scenario: 沒有刪除工具
- **WHEN** 使用者請 Agent A「把專案 X 的行事曆刪掉」
- **THEN** Agent 沒有可以刪除或移除日曆的工具，日曆仍留在 Google 帳號與 Agent A 的記錄中

### Requirement: 工具只能操作 Agent 記錄的日曆
Calendar 工具 SHALL 只操作該 Agent 記錄中的日曆。模型可以指定日曆 id，但不在該 Agent 記錄中的 id，工具 MUST 回傳找不到該日曆，且不對 Google 發出請求。工具 MUST NOT 讀取或修改使用者的其他日曆；不同 Agent 的日曆彼此隔離，即使它們授權同一個 Google 帳號。工具 MUST NOT 新增與會者或建立視訊會議連結。

#### Scenario: 指定其他日曆
- **WHEN** Agent A 以使用者主日曆的 id（例如使用者的 email）呼叫列出事件或建立事件工具
- **THEN** 工具回傳找不到該日曆，使用者的主日曆不受影響

#### Scenario: 指定其他 Agent 的日曆
- **WHEN** Agent A 與 Agent B 授權同一個 Google 帳號，Agent A 以 Agent B 日曆的 id 呼叫任一 Calendar 工具
- **THEN** 工具回傳找不到該日曆，Agent B 的日曆與事件不受影響

#### Scenario: 指定其他日曆的事件
- **WHEN** Agent A 以不屬於它任何日曆的事件 id 呼叫修改或刪除工具
- **THEN** 工具回傳找不到該事件，使用者其他日曆的資料不受影響

### Requirement: 日曆在 Google 端失效
Agent 記錄中的日曆在 Google 端已被刪除或已無法存取（例如改用另一個 Google 帳號授權）時，系統 SHALL 在操作它時把它從該 Agent 的記錄中移除，並在工具結果中說明該日曆已不存在、已從清單移除，MUST NOT 要求重新連接 Google。

#### Scenario: 在已刪除的日曆建立事件
- **WHEN** 使用者已在 Google 刪除 Agent A 的「專案 X」，Agent 指定「專案 X」呼叫建立事件工具
- **THEN** 工具回傳「專案 X」已不存在並已從清單移除，沒有建立事件，之後列出日曆時不再出現「專案 X」

#### Scenario: 預設日曆被刪除
- **WHEN** 使用者已在 Google 刪除 Agent A 唯一的預設日曆，Agent 沒指定日曆就呼叫建立事件工具
- **THEN** 工具回傳預設日曆已不存在並已從清單移除；下一次沒指定日曆的建立事件呼叫會自動建立新的預設日曆

#### Scenario: 列出事件時有一本失效
- **WHEN** Agent A 有三本日曆，其中「專案 Y」已在 Google 被刪除，Agent 沒指定日曆就呼叫列出事件工具
- **THEN** 工具回傳另外兩本日曆的事件，並說明「專案 Y」已不存在並已從清單移除

### Requirement: 在 console 管理日曆
「Google 服務」分頁 SHALL 列出 Agent 記錄的所有日曆並標示預設日曆。成員 MUST 能在分頁上把任一本設為預設，以及把任一本從 Agent 移除；移除只刪除平台記錄，MUST NOT 刪除 Google 日曆，頁面 MUST 說明使用者可以自行到 Google 日曆刪除。已連接時，成員 MUST 能改名任一本日曆並同步到 Google，名稱規則與 Agent 建立日曆時相同；未連接時 MUST NOT 提供改名操作。設為預設與移除不需要連接。

#### Scenario: 列出日曆
- **WHEN** Agent A 有「行程」（預設）與「專案 X」，成員開啟「Google 服務」分頁
- **THEN** 分頁列出這兩本日曆，「行程」標示為預設

#### Scenario: 設為預設
- **WHEN** 成員把「專案 X」設為預設
- **THEN** 「專案 X」成為預設日曆，「行程」不再是預設，Agent 之後沒指定日曆建立的事件會建在「專案 X」

#### Scenario: 從 Agent 移除
- **WHEN** 成員把「專案 X」從 Agent A 移除
- **THEN** Agent A 的日曆清單不再有「專案 X」，Agent A 的工具無法再操作它，Google 帳號中的「專案 X」與事件仍在，頁面說明可以到 Google 日曆自行刪除

#### Scenario: 改名
- **WHEN** 已連接的 Agent A 有「行程」，成員在分頁把它改為「行銷行事曆」並儲存
- **THEN** Google 日曆中的名稱變為「行銷行事曆」，分頁顯示新名稱與已儲存的訊息

#### Scenario: 不合法的名稱
- **WHEN** 成員把名稱改為只有空白，或改為與 Agent A 另一本日曆相同的名稱
- **THEN** console 顯示對應的錯誤，Google 日曆中的名稱不變

#### Scenario: 未連接時
- **WHEN** Agent A 的 Google 日曆未連接，但記錄中仍有日曆，成員開啟「Google 服務」分頁
- **THEN** 分頁列出這些日曆，提供設為預設與移除，不提供改名

#### Scenario: 其他租戶的 Agent 或日曆
- **WHEN** 成員以其他租戶的 Agent id，或以不屬於該 Agent 的日曆 id 送出設為預設、移除或改名
- **THEN** 系統回應 404，任何日曆記錄都不受影響

### Requirement: 日曆名稱規則
Agent 或成員建立、改名日曆時，名稱 SHALL 去除頭尾空白後才使用；名稱 MUST NOT 為空、MUST NOT 超過平台的長度上限（200 字元）、MUST NOT 含控制字元，也 MUST NOT 與同一個 Agent 的其他日曆同名（比對去除頭尾空白後的名稱）。不同 Agent 的日曆可以同名。

#### Scenario: 去除頭尾空白
- **WHEN** Agent 以「  專案 X  」建立日曆
- **THEN** 建立的日曆名稱是「專案 X」

#### Scenario: 過長的名稱
- **WHEN** Agent 以超過 200 字元的名稱建立或改名日曆
- **THEN** 工具回傳名稱過長的錯誤，Google 帳號沒有變動

#### Scenario: 不同 Agent 同名
- **WHEN** Agent A 與 Agent B 都建立名為「行程」的日曆
- **THEN** 兩本都建立成功，各自記錄在自己的 Agent 下
