# web-console Specification

## Purpose
定義租戶自助 Web console：以 Discord OAuth 登入、session 與跨站請求防護，以及成員在 console 中可以執行的操作與各角色的權限邊界。
## Requirements
### Requirement: Session 安全
console SHALL 以伺服器端 session 維持登入，session cookie MUST 設定 HttpOnly、Secure 與 SameSite，並有閒置與絕對到期時間。使用者 MUST 能登出，登出後該 session 立即失效。成員被移出租戶後，其既有 session MUST NOT 再能存取該租戶。

#### Scenario: 登出
- **WHEN** 使用者按下登出後重新使用舊的 cookie 存取 console
- **THEN** console 要求重新登入

#### Scenario: 成員被移除
- **WHEN** owner 移除某 admin，該 admin 仍持有有效 session 並開啟該租戶的頁面
- **THEN** console 拒絕存取該租戶

### Requirement: 防止跨站請求
所有會改變狀態的 console 請求 SHALL 驗證與 session 綁定的 CSRF token，且 MUST NOT 以 GET 執行。驗證失敗的請求 MUST 被拒絕且不產生任何變更。

#### Scenario: 缺少 CSRF token
- **WHEN** 其他網站誘使已登入的使用者送出刪除 Agent 的請求，請求中沒有有效的 CSRF token
- **THEN** console 拒絕請求，Agent 不受影響

### Requirement: 管理 Agent
租戶成員 SHALL 能在 console 列出、建立、編輯、停用、啟用與刪除該租戶的 Agent，欄位包含 id（租戶內唯一）、名稱、模型、effort、指示與網路開關；連接器的啟用與授權 MUST 只在 Agent 的「Google 服務」分頁管理。模型選單 MUST 列出租戶已登記 Key 的每個模型家族（Claude、OpenAI）的所有目錄模型（依家族分組，標示使用 workspace 的 Key）；租戶沒有平台模型所屬家族的 Key 時，MUST 另外列出平台模型（標示使用平台額度）。租戶沒有任何 Key 時只顯示平台模型。儲存時 MUST 驗證欄位並顯示錯誤；變更 MUST 在不重啟平台的情況下對之後的執行生效。

#### Scenario: 建立 Agent
- **WHEN** 成員填寫合法欄位建立 Agent `writer`
- **THEN** Agent 出現在清單中，綁定到 channel 後即可在 Discord 對話

#### Scenario: Agent id 在租戶內重複
- **WHEN** 成員建立的 Agent id 已存在於同一租戶
- **THEN** console 拒絕並指出 id 已被使用

#### Scenario: 刪除 Agent
- **WHEN** 成員確認刪除 Agent `writer`
- **THEN** 其綁定、排程、對話、連接器憑證與工作目錄被刪除，用量紀錄保留

#### Scenario: 沒有 Key 時只有平台模型
- **WHEN** 租戶沒有登記任何 Key，成員開啟建立 Agent 的表單
- **THEN** 模型選單只有平台模型一個選項，並標示使用平台額度

#### Scenario: 登記 OpenAI Key 後出現 OpenAI 模型
- **WHEN** 成員在租戶設定登記 OpenAI Key 後開啟 Agent 編輯頁
- **THEN** 模型選單有平台模型，以及 OpenAI 模型群組（標示使用 workspace 的 Key），沒有其他 Claude 模型

#### Scenario: 登記 Anthropic Key 後可選所有 Claude 模型
- **WHEN** 成員在租戶設定登記 Anthropic Key 後開啟 Agent 編輯頁
- **THEN** 模型選單的 Claude 群組列出目錄中所有 Claude 模型，並標示使用 workspace 的 Key

#### Scenario: 儲存工具分頁不改變連接器
- **WHEN** 已連接 Google Drive 的 Agent A，成員在「工具與權限」分頁修改網路設定並儲存
- **THEN** Agent A 的 Drive 連接器維持啟用，授權與可存取清單不變

### Requirement: 管理租戶設定
租戶成員 SHALL 能在 console 查看與修改租戶設定：Discord bot（`shared` 模式為一鍵加入 Discord 與釋放已認領的 server；`own` 模式為登記、更換、移除 bot 與允許的 guild）、可執行 Discord 管理指令的 role、模型 API Key（Anthropic、OpenAI 的登記、更換、移除）與 workspace 時區（見 tenant-management 的「workspace 時區」）。成員管理、刪除租戶與設定預設 Agent（見 discord-direct-messages）只限 owner；非 owner 看到這些項目的唯讀狀態時，console MUST 說明只有 owner 能變更。console MUST 顯示 bot 模式、bot 的連線狀態、每把模型 Key 的狀態與目前的 workspace 時區；時區未設定時顯示「未設定（UTC）」，並說明設定後 Agent 會以該時區理解現在時間、排程也預設使用該時區。時區以 IANA 名稱的選單選擇，選單包含「未設定」。

#### Scenario: 查看 bot 狀態
- **WHEN** `own` 模式租戶的成員開啟租戶設定頁
- **THEN** console 顯示 bot 名稱、遮罩後的 token 與目前連線狀態（已連線、連線失敗需重新登記、未登記）

#### Scenario: 查看 shared 模式的 bot 狀態
- **WHEN** `shared` 模式租戶的成員開啟 bot 頁
- **THEN** console 顯示使用平台共用 bot、共用 bot 的名稱與連線狀態、已認領的 server，以及「改用自己的 bot（進階）」的入口；不顯示任何 token

#### Scenario: 設定允許的 guild
- **WHEN** `own` 模式租戶的成員把一個 guild id 加入允許清單
- **THEN** bot 開始回應該 guild 的訊息與指令

#### Scenario: shared 模式不能手動輸入 guild id
- **WHEN** `shared` 模式租戶的成員開啟 server 頁
- **THEN** 頁面顯示「加入 Discord」按鈕與已認領的 server 清單，沒有輸入 guild id 的表單；直接送出新增 guild id 的請求時被拒絕

#### Scenario: 查看模型 Key 狀態
- **WHEN** 成員開啟租戶設定頁
- **THEN** console 對 Anthropic 與 OpenAI 各顯示：未登記，或遮罩後的 Key、登記者、登記時間與狀態（有效、失效需更換）

#### Scenario: 移除仍在使用的 Key
- **WHEN** 成員要移除 OpenAI Key，而有 Agent 使用 OpenAI 模型
- **THEN** console 在確認畫面列出這些 Agent，並說明移除後它們會改用平台模型、計入每月額度，確認後才移除

#### Scenario: owner 設定預設 Agent
- **WHEN** owner 在租戶設定頁的預設 Agent 選單選擇本租戶的 Agent W 並儲存
- **THEN** 設定生效，頁面顯示預設 Agent 為 W，並說明 owner 私訊 bot 時由它回應、頻道仍需以 `/agent bind` 綁定

#### Scenario: 清除預設 Agent
- **WHEN** owner 把預設 Agent 選單改為「不設定」並儲存
- **THEN** 設定清空，之後 owner 的私訊得到「尚未設定」的回覆

#### Scenario: admin 查看預設 Agent
- **WHEN** admin 開啟租戶設定頁
- **THEN** console 顯示目前的預設 Agent 與「只有工作區擁有者可以執行這個操作」的說明，但沒有可修改的控制項；admin 直接送出修改請求時被拒絕且設定不變

#### Scenario: 指定其他租戶的 Agent
- **WHEN** owner 送出的預設 Agent 不屬於本租戶
- **THEN** console 拒絕並顯示錯誤，設定不變

#### Scenario: owner 設定 workspace 時區
- **WHEN** owner 在租戶設定頁的時區選單選擇 `Asia/Taipei` 並儲存
- **THEN** 設定生效，頁面顯示時區為 `Asia/Taipei` 與已儲存的提示

#### Scenario: owner 清除 workspace 時區
- **WHEN** owner 把時區選單改為「未設定」並儲存
- **THEN** 設定清空，頁面顯示「未設定（UTC）」

#### Scenario: admin 設定 workspace 時區
- **WHEN** admin 開啟租戶設定頁，在時區選單選擇 `Asia/Tokyo` 並儲存
- **THEN** 設定生效，頁面顯示時區為 `Asia/Tokyo` 與已儲存的提示

#### Scenario: 送出不合法的時區
- **WHEN** owner 或 admin 直接送出 `Taipei/Standard` 作為時區
- **THEN** console 以 422 顯示欄位錯誤，設定不變

### Requirement: 查看用量
租戶成員 SHALL 能在 console 查看本租戶在目前週期與指定週期的用量彙總（週期依付費帳戶的起算日，見 billing-accounts），以及付費帳戶本週期的額度與已使用比例、本租戶本週期佔用的金額，與本租戶的週期子上限（有設定時）。平台憑證與 workspace 自帶 Key 的用量 MUST 分開顯示：平台憑證依 Agent 分列呼叫數、token 與成本，其成本計入額度；自帶 Key 依 Agent 分列呼叫數與 token，MUST NOT 顯示成本，並說明費用由 provider 直接向租戶收取、請至供應商後台查詢。查看目前週期時，console MUST 一併顯示付費帳戶的加購餘額（扣除本週期已用掉的部分）；付費帳戶從未加購時不顯示加購區塊。額度由多個工作區共用時，console MUST 說明額度與同帳戶其他工作區共用，但 MUST NOT 顯示其他工作區的名稱或各自的用量。console MUST NOT 顯示其他租戶的用量。

#### Scenario: 查看本週期用量
- **WHEN** 成員開啟用量頁
- **THEN** console 顯示本租戶各 Agent 本週期使用平台憑證的用量與成本總額、本週期的起訖日期，以及付費帳戶距離月度額度的剩餘金額

#### Scenario: 混用平台與自帶 Key
- **WHEN** 租戶本週期有平台憑證與自帶 Key 兩種用量
- **THEN** 用量頁分開顯示兩者，自帶 Key 的區塊只有呼叫數與 token 並附上查詢費用的說明，額度比例只以平台憑證的成本計算

#### Scenario: 顯示加購餘額
- **WHEN** 付費帳戶月度額度 20 美元、週期開始時加購餘額 10 美元，帳戶本週期已用成本 23 美元，成員開啟用量頁
- **THEN** console 顯示月度額度已用完、加購剩餘 7 美元

#### Scenario: 沒有加購的帳戶
- **WHEN** 付費帳戶從未加購的租戶成員開啟用量頁
- **THEN** 用量頁不顯示加購區塊，其餘內容與加購功能上線前相同

#### Scenario: 共用額度的工作區
- **WHEN** 付費帳戶 B 付費工作區 W1 與 W2，帳戶本週期已用 8 美元，其中 W1 用了 3 美元，W1 的 admin 開啟用量頁
- **THEN** console 顯示 W1 本週期用了 3 美元、帳戶本週期已用 8 美元與額度，並說明額度與其他工作區共用，不顯示 W2 的名稱或用量

#### Scenario: 顯示子上限
- **WHEN** 工作區 W1 的子上限為 5 美元，本週期用了 3 美元，成員開啟用量頁
- **THEN** console 顯示 W1 的子上限 5 美元與已用 3 美元

### Requirement: 查看每次執行的用量
用量頁 SHALL 列出所選週期（依付費帳戶的起算日）本租戶的每次執行，新到舊、分頁顯示，可篩選 Agent。每列顯示開始時間、Agent、管道與觸發方式（訊息，或排程及其時間設定）、結果、模型呼叫數、輸入／輸出／cache token、成本與可複製的 run id。成本只計平台憑證的部分；完全使用自帶 Key 的執行 MUST NOT 顯示成本。列表 MUST NOT 顯示訊息內容或其他租戶的執行。

#### Scenario: 列出本週期的執行
- **WHEN** 成員開啟用量頁，本租戶本週期有 120 次執行
- **THEN** 頁面依開始時間新到舊列出第一頁的執行，每列有時間、Agent、管道與觸發方式、結果、呼叫數、token、成本與 run id，並可翻到下一頁

#### Scenario: 篩選 Agent
- **WHEN** 成員在執行列表選擇 Agent `assistant`
- **THEN** 列表只顯示 `assistant` 的執行

#### Scenario: 自帶 Key 的執行
- **WHEN** 一次執行完全使用 workspace 自帶的 Key
- **THEN** 該列顯示呼叫數與 token，成本欄不顯示金額

#### Scenario: 排程觸發的執行
- **WHEN** 一次執行由排程觸發，之後該排程被刪除
- **THEN** 該列的觸發方式顯示為已刪除的排程，不顯示排程的提示內容

#### Scenario: 沒有呼叫模型的執行
- **WHEN** 一次執行因額度用盡而沒有呼叫模型
- **THEN** 該列的結果為額度用盡，呼叫數與 token 為 0

#### Scenario: 複製 run id
- **WHEN** 成員在某列按下複製
- **THEN** 該次執行完整的 run id 被複製，可提供給營運者查詢

### Requirement: 多語系介面
console SHALL 提供英文、繁體中文與日文介面。未手動選擇語系時，console MUST 依瀏覽器的語言偏好（`Accept-Language`，依權重由高到低）選擇第一個支援的語系，任何中文變體都對應繁體中文；沒有支援的語系時 MUST 使用英文。使用者 MUST 能手動切換語系，手動選擇 MUST 優先於瀏覽器偏好並在之後的造訪中保留。所有頁面文字、表單錯誤與確認訊息 MUST 依目前語系顯示。

#### Scenario: 依瀏覽器語言顯示
- **WHEN** 瀏覽器的語言偏好為 `ja-JP,ja;q=0.9,en;q=0.8` 的使用者第一次開啟 console
- **THEN** console 以日文顯示

#### Scenario: 中文變體
- **WHEN** 瀏覽器的語言偏好為 `zh-CN`
- **THEN** console 以繁體中文顯示

#### Scenario: 不支援的語系
- **WHEN** 瀏覽器的語言偏好只有 `fr-FR` 與 `de`
- **THEN** console 以英文顯示

#### Scenario: 手動切換語系
- **WHEN** 瀏覽器偏好為日文的使用者在 console 切換為英文，之後再次開啟 console
- **THEN** console 以英文顯示

#### Scenario: 表單錯誤依語系顯示
- **WHEN** 以繁體中文使用 console 的成員建立 id 重複的 Agent
- **THEN** 錯誤訊息以繁體中文顯示

### Requirement: 管理 Agent 的排程
租戶成員 SHALL 能在 console 的 Agent 頁面管理該 Agent 的排程：列出（cron、時區、prompt、送達位置、狀態、下一次執行時間、最近一次執行結果與送達失敗）、建立、修改、暫停、恢復、刪除與立即執行。送達位置只能選擇該 Agent 已綁定的 channel（含綁定該 Agent 的 console 共用 session，以 session 名稱顯示），或「私訊給我」（操作者本人）。console 的操作直接生效，並記錄操作者。

#### Scenario: 建立以私訊送達的排程
- **WHEN** 成員在 console 建立排程並選擇「私訊給我」
- **THEN** 排程建立，收件人為該成員本人

#### Scenario: 選擇不屬於該 Agent 的 channel
- **WHEN** 送出的表單把送達位置設為沒有綁定該 Agent 的 channel id
- **THEN** 系統以 422 顯示欄位錯誤，不建立排程

#### Scenario: 顯示私訊送達失敗
- **WHEN** 某排程最近一次私訊送不出去
- **THEN** 排程列表顯示送達失敗與原因

#### Scenario: 以 console session 為送達位置
- **WHEN** 成員為 Agent `helper` 建立排程，`helper` 綁定了 session「行銷群模擬」
- **THEN** 送達位置選項包含「行銷群模擬」；選擇後排程建立，列表的送達位置顯示該 session 名稱

#### Scenario: 選擇綁定其他 Agent 的 session
- **WHEN** 送出的表單把 `helper` 排程的送達位置設為綁定 `writer` 的 session
- **THEN** 系統以 422 顯示欄位錯誤，不建立排程

### Requirement: 待核准的排程提案
console SHALL 顯示 workspace 內所有待核准的排程提案（在總覽頁列出每個提案的提出者、Agent、內容摘要與過期時間，並可直接核准或前往查看；在 Agent 頁顯示該 Agent 的提案），內容與 Discord 提案卡片相同，並讓成員核准或拒絕。已處理與已過期的提案 MUST 保留紀錄（提出者、處理者、時間、結果）可供查看。

#### Scenario: 在 console 核准
- **WHEN** 成員在 console 核准一個待核准提案
- **THEN** 提案生效，原 thread 收到已核准的回覆，Discord 卡片更新為已核准

#### Scenario: 從總覽核准
- **WHEN** 成員在總覽頁的待核准提案清單按下核准
- **THEN** 提案生效（與在 Agent 頁核准相同），成員回到總覽頁並看到已核准的確認訊息，該提案不再出現在清單中

#### Scenario: 其他 workspace 的提案
- **WHEN** 成員嘗試以其他 workspace 的提案 id 存取或核准
- **THEN** 系統回應 404，提案不受影響

### Requirement: 工作區總覽
console 的總覽頁 SHALL 依序呈現本租戶的狀態摘要（bot 連線狀態、啟用與停用的 Agent 數量、使用中的 workspace Key 已失效的已啟用 Agent 數量、付費帳戶本週期額度的已用金額與比例與下次重置日期，有加購時另顯示加購剩餘金額，有子上限時另顯示本租戶的子上限使用比例）、待核准的排程提案、最近修改的 Agent，以及接下來的排程。接下來的排程只列出已啟用 Agent 中未暫停的排程，依下一次執行時間由近到遠排列，最多 5 筆，並顯示執行時間（排程所設的時區）、Agent 與送達位置。總覽中的所有資料 MUST 只來自本租戶與其付費帳戶的額度狀態，MUST NOT 顯示同帳戶其他工作區的資料。

#### Scenario: 一切正常時的總覽
- **WHEN** bot 已連線、沒有已啟用 Agent 使用失效的 workspace Key，且沒有待核准排程提案的租戶成員開啟總覽頁
- **THEN** 總覽顯示 bot 已連線、Agent 數量與本週期額度比例，不顯示待核准提案區塊

#### Scenario: 接下來的排程排除暫停與停用
- **WHEN** 租戶有一個暫停的排程、一個屬於已停用 Agent 的排程，以及六個屬於已啟用 Agent 的未暫停排程
- **THEN** 總覽依下一次執行時間只列出其中最近的 5 個未暫停排程，不包含暫停的與已停用 Agent 的排程

#### Scenario: 其他租戶的排程不出現
- **WHEN** 另一個租戶有更早即將執行的排程
- **THEN** 本租戶的總覽不顯示該排程

#### Scenario: 模型不可用的 Agent 計入摘要
- **WHEN** 租戶沒有 OpenAI Key，有一個已啟用 Agent 存的模型為 `gpt-6.1-sol`
- **THEN** 該 Agent 以平台模型執行，總覽的 Agent 摘要不把它計為需要處理

#### Scenario: Key 失效的 Agent 計入摘要
- **WHEN** 租戶的 OpenAI Key 被標示為失效，有一個已啟用的 Agent 以該 Key 執行 OpenAI 模型
- **THEN** 總覽的 Agent 摘要顯示 1 個需要處理，並可前往 Agent 列表的「需要處理」篩選

#### Scenario: 總覽中的技能提案
- **WHEN** 升級前租戶有待核准的技能提案，升級後 admin 開啟總覽頁；或成員剛在聊天中修改一個技能後開啟總覽頁
- **THEN** 待核准區塊不出現任何技能項目；技能的變動在該 Agent 的「技能」分頁中查看

#### Scenario: 總覽顯示加購剩餘
- **WHEN** 付費帳戶有加購餘額的租戶成員開啟總覽頁
- **THEN** 額度摘要除了月度額度比例，也顯示加購剩餘金額

### Requirement: Agent 列表篩選
console 的 Agent 列表 SHALL 提供「全部」「啟用」「需要處理」「已停用」四種篩選，每種篩選顯示符合的數量。「需要處理」指已啟用、且執行時會使用已被標示為失效的 workspace Key 的 Agent。篩選 MUST 以網址參數表示，使用 GET 且不需要 JavaScript，可以加入書籤或分享。無法辨識的篩選值 MUST 視為「全部」。需要處理的 Agent 列 MUST 附上前往更換 Key 的連結。

#### Scenario: 只看需要處理的 Agent
- **WHEN** 租戶有 3 個正常 Agent、1 個使用失效 workspace Key 的 Agent 與 1 個已停用 Agent，成員選擇「需要處理」
- **THEN** 列表只顯示使用失效 Key 的那一個 Agent，篩選標示的數量依序為全部 5、啟用 4、需要處理 1、已停用 1

#### Scenario: 無法辨識的篩選值
- **WHEN** 成員開啟篩選參數為不存在之值的 Agent 列表網址
- **THEN** console 顯示全部 Agent，不回應錯誤

#### Scenario: 修正連結
- **WHEN** 某已啟用 Agent 以租戶的 OpenAI Key 執行，而該 Key 已被標示為失效
- **THEN** 該 Agent 列顯示 workspace Key 失效，並附上前往設定更換 Key 的連結

#### Scenario: 沒有 Key 的 Agent 不需要處理
- **WHEN** 租戶沒有 OpenAI Key，某已啟用 Agent 存的模型為 `gpt-6.1-sol`
- **THEN** 該 Agent 不列入「需要處理」，列表顯示它使用平台模型

### Requirement: 介面呈現與資源限制
console 與公開首頁 SHALL 依使用者系統的色彩偏好顯示淺色或深色主題，在 360px 寬的螢幕上不出現整頁水平捲動且所有功能（含切換工作區、切換語系、搜尋與登出）都可使用，所有可操作元素 MUST 有可見的鍵盤 focus 樣式，並在使用者要求減少動態效果時停用動畫。頁面 MUST 只載入同源資源（樣式、字型，以及已登入的 console 頁面所用的 script），CSP MUST NOT 允許任何外部來源與 inline script。公開首頁與登入頁 MUST NOT 允許任何 script。所有功能 MUST 在停用 JavaScript 時仍可使用。

#### Scenario: 字型只從同源載入
- **WHEN** 瀏覽器載入任一 console 頁面或公開首頁
- **THEN** 回應的 CSP 只允許同源字型，頁面中沒有任何指向外部主機的資源

#### Scenario: 手機寬度仍可登出
- **WHEN** 已登入的成員以 360px 寬的螢幕開啟總覽頁
- **THEN** 頁面不需要水平捲動，且成員可以切換語系、搜尋與登出

#### Scenario: 減少動態效果
- **WHEN** 系統設定為減少動態效果的訪客開啟公開首頁
- **THEN** 首頁的 thread 範例直接以完整狀態顯示，不播放進場動畫

#### Scenario: console 只允許同源 script
- **WHEN** 瀏覽器載入已登入的 console 頁面
- **THEN** 回應的 CSP 只允許同源 script，不允許 inline script 或外部來源；頁面不含 inline script

#### Scenario: 首頁與登入頁不允許 script
- **WHEN** 瀏覽器載入公開首頁或登入頁
- **THEN** 回應的 CSP 不允許任何 script

### Requirement: Agent 頁分頁
console 的 Agent 頁 SHALL 在固定的頁首（名稱、狀態、模型、綁定指令）下分為「設定」（名稱、id、模型、effort、指示）、「工具與權限」（網路、排程工具、允許在聊天中修改技能、生圖）、「Google 服務」（Google Drive 與 Google Calendar 的狀態與操作）、「GitHub」（GitHub 的連接狀態、repo 建立位置與 Agent 的 repo 清單）、「排程」（排程與該 Agent 的提案）、「技能」（技能、技能時間軸與變動總覽）與「進階」（資源上限、停用與刪除）等分頁，每個分頁有自己的網址，不需要 JavaScript。「Google 服務」分頁只顯示平台已啟用的 Google 服務，平台兩者都未啟用時 MUST NOT 顯示這個分頁；「GitHub」分頁只在平台啟用 GitHub 時顯示。在某個分頁儲存時 MUST 只變更該分頁的欄位，其他欄位保持原值；驗證失敗時 MUST 停留在該分頁並顯示錯誤。排程與提案的操作完成後 MUST 回到排程分頁；技能的新增、修改、刪除與復原完成後 MUST 回到「技能」分頁；Google 服務的操作完成後 MUST 回到「Google 服務」分頁；GitHub 的連接、中斷與移除 repo 完成後 MUST 回到「GitHub」分頁。

#### Scenario: 儲存工具分頁不影響設定
- **WHEN** 成員在 Agent 的「工具與權限」分頁開啟網際網路存取並儲存
- **THEN** 網路設定更新，名稱、模型、effort、指示與資源上限都保持原值，成員回到「工具與權限」分頁並看到已儲存的訊息

#### Scenario: 分頁驗證錯誤
- **WHEN** 成員在「進階」分頁輸入超過上限的 CPU 數並儲存
- **THEN** console 以 422 顯示「進階」分頁與欄位錯誤，Agent 不被修改

#### Scenario: 核准提案後回到排程分頁
- **WHEN** 成員在 Agent 的「排程」分頁核准一個提案
- **THEN** 提案生效，成員回到該 Agent 的「排程」分頁並看到確認訊息

#### Scenario: 復原技能後回到技能分頁
- **WHEN** 成員在 Agent 的「技能」分頁從某技能的時間軸復原一個版本
- **THEN** 技能回到該版本，成員回到該 Agent 的「技能」分頁並看到確認訊息

#### Scenario: 核准技能提案後回到技能分頁
- **WHEN** 成員開啟或送出舊的技能提案核准或拒絕網址
- **THEN** 系統回應 404，技能不受影響

#### Scenario: 其他租戶的 Agent 分頁
- **WHEN** 成員以其他租戶的 Agent id 開啟任一分頁網址或送出儲存
- **THEN** 系統回應 404，該 Agent 不受影響

#### Scenario: 平台只啟用 Google Drive
- **WHEN** 平台已設定 Google Drive、未啟用 Google Calendar，成員開啟 Agent 的「Google 服務」分頁
- **THEN** 分頁只顯示 Google Drive 的狀態與操作，不提及 Google Calendar

#### Scenario: 平台未啟用任何 Google 服務
- **WHEN** 平台沒有設定 Google Drive 也沒有啟用 Google Calendar，成員開啟 Agent 頁
- **THEN** 頁面沒有「Google 服務」分頁，直接開啟其網址回應 404

#### Scenario: 分頁出現在搜尋結果
- **WHEN** 平台已啟用至少一項 Google 服務，成員在 console 搜尋「行銷助理 Google」
- **THEN** 結果包含「Google 服務 - 行銷助理」，點選後開啟該分頁

#### Scenario: 儲存生圖開關不影響其他開關
- **WHEN** 成員在「工具與權限」分頁開啟生圖並儲存
- **THEN** 該 Agent 的生圖開關開啟，網路、排程工具與技能修改設定保持原值

#### Scenario: 平台未啟用 GitHub
- **WHEN** 平台沒有設定 `[github]`，成員開啟 Agent 頁
- **THEN** 頁面沒有「GitHub」分頁，直接開啟其網址回應 404

#### Scenario: GitHub 分頁出現在搜尋結果
- **WHEN** 平台已啟用 GitHub，成員在 console 搜尋「行銷助理 GitHub」
- **THEN** 結果包含「GitHub - 行銷助理」，點選後開啟該分頁

#### Scenario: 中斷 GitHub 後回到分頁
- **WHEN** 成員在 Agent 的「GitHub」分頁中斷 GitHub 連接
- **THEN** 成員回到該 Agent 的「GitHub」分頁並看到已中斷的訊息

### Requirement: 精簡的建立 Agent
建立 Agent 的表單 SHALL 只要求名稱、id、模型與選填的指示，模型預設為平台模型。其他欄位 MUST 使用預設值：effort 中、網路關閉、不啟用連接器、啟用排程工具、生圖關閉、資源上限使用平台預設。建立成功後 MUST 導向該 Agent 的頁面，並提示如何在 Discord 綁定。

#### Scenario: 以最少欄位建立
- **WHEN** 成員只填寫名稱、id 與模型建立 Agent `writer`
- **THEN** Agent 建立成功，effort 為中、網路關閉、沒有連接器、排程工具啟用、生圖關閉，成員被導向 `writer` 的 Agent 頁

#### Scenario: 預設模型
- **WHEN** 成員開啟建立 Agent 的表單
- **THEN** 模型選單預先選取平台模型

### Requirement: 公開首頁介紹的功能
公開首頁 SHALL 以固定文案、以團隊交辦的情境介紹平台目前提供的功能，至少包含：在團隊聊天中交辦（Discord 提及 bot 後開 thread 對話、執行中回報進度並在完成後標示結果；租戶 owner 可私訊 Agent）、排程（含 Agent 提出排程、經管理者核准後生效）、Agent 能處理檔案並看懂圖片、在聊天中教 Agent 團隊的做法（技能，有更新紀錄並可復原）、平台額度使用平台指定的 Claude 模型，登記 workspace 自己的模型 API Key 後可自選 Claude 或 OpenAI 模型（自帶 Key 不計入每月額度）。首頁的安全區塊 MUST 說明 Agent 在隔離的 sandbox 中使用工具且預設沒有網路。首頁的功能清單 MUST NOT 超過 7 項。

#### Scenario: 首頁說明模型與費用
- **WHEN** 訪客開啟公開首頁
- **THEN** 頁面說明平台每月額度使用平台指定的模型，登記 workspace 的 API Key 後可自選 Claude 或 OpenAI 模型，且使用自己 Key 的用量不計入額度

#### Scenario: 首頁說明執行進度
- **WHEN** 訪客開啟公開首頁
- **THEN** 頁面說明 Agent 在 Discord 執行時會回報進度，並在完成或失敗時標示結果

#### Scenario: 首頁介紹技能與私訊
- **WHEN** 訪客開啟公開首頁
- **THEN** 功能清單說明可以在聊天中教 Agent 團隊的做法且有更新紀錄可復原，並說明租戶 owner 可以私訊 Agent

#### Scenario: sandbox 改由安全區塊說明
- **WHEN** 訪客開啟公開首頁
- **THEN** 安全區塊說明 Agent 在隔離的 sandbox 中使用工具且預設沒有網路

#### Scenario: 功能項目上限
- **WHEN** 平台同時啟用 Google Drive、Google Calendar、平台生圖與 LINE，訪客開啟公開首頁
- **THEN** 功能清單最多 7 項

### Requirement: 首頁的 Google 連接器依平台設定顯示
公開首頁 SHALL 只在平台營運者啟用 Google Drive 時介紹 Google Drive 連接器（只存取使用者以檔案選擇器選取的檔案），只在平台啟用 Google Calendar 時介紹 Google Calendar 連接器（只管理 Agent 自己的專用日曆、不讀取使用者其他日曆）。安全區塊中關於連接器最小授權範圍的說明 MUST 只提及已啟用的連接器；兩者都未啟用時 MUST NOT 顯示該說明。

#### Scenario: 平台未設定 Google
- **WHEN** 平台沒有啟用 Google Drive 也沒有啟用 Google Calendar，訪客開啟公開首頁
- **THEN** 頁面中沒有任何介紹 Google Drive、Google Calendar 或其授權範圍的內容

#### Scenario: 只啟用 Google Drive
- **WHEN** 平台啟用 Google Drive 但未啟用 Google Calendar，訪客開啟公開首頁
- **THEN** 功能清單介紹 Google Drive，不介紹 Google Calendar；安全區塊的授權範圍說明只提及 Google Drive

#### Scenario: 兩者都啟用
- **WHEN** 平台同時啟用 Google Drive 與 Google Calendar，訪客開啟公開首頁
- **THEN** 功能清單分別介紹兩個連接器，安全區塊說明兩者各自的最小授權範圍

### Requirement: 首頁的對話範例
公開首頁 SHALL 顯示靜態的對話範例。平台啟用共用 LINE 官方帳號時，範例 MUST 有 LINE 群組與 Discord thread 兩個版本，以分頁切換並預設顯示 LINE 版本；分頁 MUST 在沒有任何 script 時運作且可用鍵盤切換。平台未啟用 LINE 時 MUST 只顯示 Discord 版本，且不顯示分頁。Discord 版本 MUST 包含 Agent 的進度摘要與排程送達說明。LINE 版本 MUST 以 @OA 觸發，MUST NOT 呈現處理中提示、進度摘要或排程訊息送到群組。只有平台同時啟用 Google Drive 與 Google Calendar 時，每個版本 MUST 呈現 Agent 從 Google Drive 讀取檔案並在其專用日曆建立事件；否則範例 MUST NOT 提及任何 Google 服務。

#### Scenario: Google 版本範例
- **WHEN** 平台同時啟用 Google Drive 與 Google Calendar，訪客開啟公開首頁
- **THEN** 每個對話範例版本中 Agent 都讀取 Google Drive 上的檔案，並在 Agent 的日曆建立事件；Discord 版本顯示一則進度摘要

#### Scenario: 不含 Google 的範例
- **WHEN** 平台只啟用其中一個 Google 連接器或都未啟用，訪客開啟公開首頁
- **THEN** Discord 版本只呈現 sandbox 中的工作與進度摘要，LINE 版本呈現 Agent 看懂成員先傳到群組的圖片，兩者都不提及 Google Drive 或 Google Calendar

#### Scenario: 啟用 LINE 時預設顯示 LINE 範例
- **WHEN** 平台啟用 LINE，訪客開啟公開首頁
- **THEN** 對話範例有 LINE 與 Discord 兩個分頁，一開始顯示 LINE 群組的範例

#### Scenario: 不用 script 切換範例
- **WHEN** 平台啟用 LINE，訪客在停用 JavaScript 的瀏覽器中以鍵盤選擇 Discord 分頁
- **THEN** 頁面改為顯示 Discord thread 的範例

#### Scenario: 未啟用 LINE
- **WHEN** 平台未啟用 LINE，訪客開啟公開首頁
- **THEN** 只顯示 Discord thread 的範例，頁面沒有範例分頁

#### Scenario: LINE 範例符合群組的行為
- **WHEN** 平台啟用 LINE，訪客檢視 LINE 群組的範例
- **THEN** 範例中的交辦以 @OA 開頭，Agent 直接回覆結果，沒有處理中提示、進度摘要或排程送到群組的訊息

### Requirement: 首頁不讀取租戶資料
公開首頁的內容 SHALL 只由固定文案、訪客的語系、平台設定，以及平台共用服務（共用 Discord bot、共用 LINE 官方帳號）是否啟用決定。首頁 MUST NOT 顯示或依據任何租戶的資料（Agent、對話、排程、用量、成員、bot、已認領的伺服器或群組），也 MUST NOT 依據共用服務已服務的伺服器或群組數量與剩餘容量。已登入的訪客看到的功能介紹 MUST 與未登入訪客相同，只有呼叫行動的按鈕文字不同。

#### Scenario: 已登入與未登入的內容相同
- **WHEN** 已登入的成員與未登入的訪客以相同語系開啟公開首頁
- **THEN** 兩者看到的功能清單、對話範例與安全說明相同，差別只在按鈕顯示「開啟 console」或「登入」

#### Scenario: 共用 bot 容量已滿
- **WHEN** 平台共用 Discord bot 已啟用，且已加入的伺服器達到上限，訪客開啟公開首頁
- **THEN** 首頁的內容與共用 bot 未滿時相同

### Requirement: 依 bot 模式的設定指引
console 的設定指引 SHALL 依租戶的 bot 模式列出步驟，每一步的完成狀態 MUST 只依伺服器端資料判斷。`shared` 模式為三步：加入 Discord（至少認領一個 guild）、建立 Agent、綁定 channel。`own` 模式維持原本的步驟（登記 token、開啟 Message Content Intent、邀請 bot、允許 server、建立 Agent、綁定 channel）。全部完成後，導覽列不再顯示設定進度。

#### Scenario: 新的 shared 模式租戶
- **WHEN** 剛建立、平台已啟用共用 bot 的租戶 owner 開啟設定指引
- **THEN** 指引顯示 0/3，第一步是「加入 Discord」按鈕，不出現 bot token 或 Message Content Intent 的步驟

#### Scenario: 完成安裝後
- **WHEN** owner 完成一鍵安裝回到 console
- **THEN** 設定指引的第一步顯示完成，下一步引導建立 Agent

#### Scenario: 在 Discord 完成步驟後自動更新
- **WHEN** owner 開著尚未完成的設定指引，在 Discord 執行 `/agent bind` 完成綁定
- **THEN** 數秒內設定指引自動更新為該步完成，不需要手動重新整理；全部完成後頁面不再定期檢查

#### Scenario: 共用 bot 名額已滿
- **WHEN** 共用 bot 已達容量上限，新的 `shared` 模式租戶開啟設定指引
- **THEN** 第一步說明名額已滿，並引導改用自己的 bot（改走 `own` 模式的步驟）

### Requirement: 選擇私訊工作區
同時是多個 `shared` 模式租戶 owner 的使用者，SHALL 能在 console 選擇哪一個工作區接收自己私訊共用 bot 的訊息。選項 MUST 只包含該使用者擔任 owner、未停權的 `shared` 模式租戶；選擇屬於使用者個人，MUST NOT 影響同租戶的其他 owner。只擁有一個這類租戶時，console 不顯示這個選項。

#### Scenario: 選擇私訊工作區
- **WHEN** 同時是租戶 A 與 B owner 的使用者，在 console 把私訊工作區設為 B
- **THEN** 之後他私訊共用 bot 時由 B 的預設 Agent 處理，A 的其他 owner 的私訊不受影響

#### Scenario: 指定不是自己擔任 owner 的租戶
- **WHEN** 使用者送出的私訊工作區是他只擔任 admin 的租戶
- **THEN** console 拒絕並顯示錯誤，設定不變

#### Scenario: 只有一個 shared 租戶
- **WHEN** 只是一個 `shared` 模式租戶 owner 的使用者開啟 console
- **THEN** console 不顯示私訊工作區的選項

### Requirement: 管理 LINE 群組
平台啟用 LINE 時，console SHALL 為每個工作區提供 LINE 頁。管理者能產生群組認領碼（顯示一次，附上加入 OA 的連結或 QR code 與使用步驟），查看已認領的群組（名稱、綁定的 Agent、認領時間、技能修改模式），為群組綁定、更換或解除 Agent，切換群組的技能修改模式，以及釋放群組（需確認）。綁定只能選擇本工作區已啟用的 Agent。

#### Scenario: 產生認領碼
- **WHEN** 管理者在 LINE 頁按下「產生認領碼」
- **THEN** 頁面顯示認領碼、10 分鐘的有效期限、加入 OA 的連結與 QR code，以及「在群組中 @OA 並貼上認領碼」的說明

#### Scenario: 綁定 Agent
- **WHEN** 管理者在已認領的群組 G 選擇 Agent A 並儲存
- **THEN** 之後 G 中的 @OA 由 Agent A 處理，G 可被選為 Agent A 的排程送達位置

#### Scenario: 選擇其他工作區的 Agent
- **WHEN** 有人送出把群組綁定到不屬於本工作區的 Agent 的請求
- **THEN** 請求被拒絕，綁定不變

#### Scenario: 認領後即時更新
- **WHEN** 管理者產生認領碼後停留在 LINE 頁，成員在群組中完成認領
- **THEN** 頁面不需手動重新整理就顯示新群組

#### Scenario: 切換到群組成員皆可修改
- **WHEN** admin 在群組 G 把技能修改模式從「僅限 owner」切換到「群組成員皆可」
- **THEN** console 先要求確認，說明 G 中的任何人（包括沒有連結帳號的人）都能讓綁定的 Agent 立即修改、刪除或復原技能，且修改會套用到該 Agent 的所有群組與對話；確認後模式改為 `auto`，群組列顯示新模式

#### Scenario: 取消確認
- **WHEN** 管理者在切換到「群組成員皆可」的確認中選擇取消
- **THEN** 模式維持 `owner_only`

#### Scenario: 切回僅限 owner
- **WHEN** owner 把群組 G 從「群組成員皆可」切回「僅限 owner」
- **THEN** 模式立即改為 `owner_only`，不需要確認

#### Scenario: Agent 總開關關閉時的提示
- **WHEN** 群組 G 綁定的 Agent 的「允許在聊天中修改技能」為關閉
- **THEN** G 的模式仍可切換，群組列註明該 Agent 目前不允許在聊天中修改技能

### Requirement: 設定指引包含 LINE
平台啟用 LINE 時，設定指引 SHALL 提供 LINE 的路徑：認領群組、建立 Agent、在 LINE 頁綁定群組。租戶只要完成 Discord 或 LINE 其中一條路徑，就視為完成設定。

#### Scenario: 只使用 LINE 的租戶
- **WHEN** 租戶沒有加入 Discord，但已認領 LINE 群組、建立 Agent 並綁定
- **THEN** 設定指引顯示已完成

### Requirement: 模型與 effort 依憑證來源呈現
Agent 的「設定」分頁與頁首 SHALL 顯示該 Agent 執行時實際使用的模型與 effort。使用平台憑證時，模型與 effort MUST 顯示為平台指定、不可修改，並說明登記 workspace 的 Key 後可自選；使用 workspace Key 時，effort MUST 可修改。Agent 存的模型與實際使用的不同時，MUST 註明存的模型會在登記對應的 Key 後生效。

#### Scenario: 沒有 Key 的 Agent 設定分頁
- **WHEN** 租戶沒有登記任何 Key，成員開啟 Agent 的「設定」分頁，平台模型為 `claude-sonnet-5`、平台 effort 為 `medium`
- **THEN** 頁面顯示模型 `claude-sonnet-5` 與 effort 中，兩者都標示為平台指定且無法修改，並提示可在租戶設定登記 Key 以自選模型

#### Scenario: 有 Key 時可調 effort
- **WHEN** 租戶登記了 Anthropic Key，成員在使用 `claude-opus-5-5` 的 Agent 的「設定」分頁把 effort 改為高並儲存
- **THEN** 儲存成功，之後的執行以 effort `high` 呼叫模型

#### Scenario: 存的模型與實際使用的不同
- **WHEN** 租戶移除了 OpenAI Key，Agent 存的模型為 `gpt-6.1-sol`，成員開啟該 Agent 頁
- **THEN** 頁首顯示實際使用的平台模型，「設定」分頁註明 `gpt-6.1-sol` 會在重新登記 OpenAI Key 後生效

#### Scenario: 直接送出平台憑證下的 effort
- **WHEN** 租戶沒有 Anthropic Key，成員繞過介面直接送出修改 effort 為 `max` 的請求
- **THEN** console 不改變該 Agent 的執行 effort，之後的執行仍以平台 effort 呼叫模型

### Requirement: 生圖開關依可用條件呈現
「工具與權限」分頁 SHALL 顯示生圖開關，並說明成品會存進 Google Drive、使用平台生圖時費用計入本月額度。平台未啟用 Google Drive，或租戶沒有 OpenAI Key 且平台未設定生圖時，開關 MUST 顯示為停用並說明原因（平台未提供時提示登記 workspace 的 OpenAI Key 後可用），送出開啟的請求 MUST 被拒絕；Agent 存的開關值 MUST 保留。開關開啟但 Agent 尚未授權 Drive 時，MUST 提示先到「Google 服務」分頁連接 Google Drive。

#### Scenario: 沒有可用的生圖憑證
- **WHEN** 平台未設定生圖、租戶沒有 OpenAI Key，成員開啟「工具與權限」分頁
- **THEN** 生圖開關為停用狀態，旁邊說明登記 workspace 的 OpenAI Key 後可用

#### Scenario: 強制送出開啟
- **WHEN** 沒有可用的生圖憑證時，成員以手動組成的表單送出開啟生圖
- **THEN** console 以 422 顯示「工具與權限」分頁與錯誤，Agent 的生圖開關不變

#### Scenario: 開啟但尚未連接 Drive
- **WHEN** 生圖開關已開啟、Agent 尚未授權 Google Drive，成員開啟「工具與權限」分頁
- **THEN** 生圖開關旁提示先到「Google 服務」分頁連接 Google Drive，並附上該分頁的連結

#### Scenario: 移除 OpenAI Key 後
- **WHEN** 平台未設定生圖，租戶移除了 OpenAI Key，某 Agent 的生圖開關原本開啟
- **THEN** 該 Agent 的開關顯示停用並說明原因，Agent 存的值仍為開啟；之後重新登記 Key，開關恢復為開啟且生效

### Requirement: 首頁的定位文案
公開首頁的主標與說明 SHALL 把產品描述為替老闆與團隊做事的 AI 同事：在團隊的聊天群組中接受交辦，做完回報結果。首頁的主標與頁面標題 MUST NOT 包含任何聊天平台的名稱；聊天平台只在說明在哪裡使用的內容中出現。

#### Scenario: 主標不以聊天平台定義產品
- **WHEN** 訪客以任一語系開啟公開首頁
- **THEN** 主標與頁面標題都不包含「Discord」或「LINE」，主標下的說明描述 Agent 在團隊群組中接受交辦並回報結果

### Requirement: 首頁的 LINE 介紹依平台設定顯示
公開首頁 SHALL 只在平台啟用共用 LINE 官方帳號時介紹 LINE：功能清單說明可在 LINE 群組以 @OA 或關鍵字呼叫 Agent，對話範例出現 LINE 版本，開始步驟說明把官方帳號加入群組。平台未啟用 LINE 時，首頁 MUST NOT 出現任何 LINE 的介紹。

#### Scenario: 平台啟用 LINE
- **WHEN** 平台啟用 LINE，訪客開啟公開首頁
- **THEN** 功能清單說明可在 LINE 群組中呼叫 Agent，開始步驟說明把官方帳號加入群組，對話範例有 LINE 版本

#### Scenario: 平台未啟用 LINE
- **WHEN** 平台未啟用 LINE，訪客開啟公開首頁
- **THEN** 頁面的功能清單、開始步驟、對話範例與安全區塊都沒有提及 LINE

### Requirement: 首頁的生圖介紹依平台設定顯示
公開首頁 SHALL 只在平台啟用 Google Drive 且營運者已設定平台生圖時介紹生圖，並說明成品存進 Google Drive。不符合時，首頁 MUST NOT 提及生圖。

#### Scenario: 平台可直接生圖
- **WHEN** 平台啟用 Google Drive 且設定了平台生圖，訪客開啟公開首頁
- **THEN** 功能清單說明 Agent 可以生成圖片，成品存進 Google Drive

#### Scenario: 平台未設定生圖
- **WHEN** 平台啟用 Google Drive 但未設定平台生圖，訪客開啟公開首頁
- **THEN** 頁面沒有提及生圖

#### Scenario: 平台未啟用 Google Drive
- **WHEN** 平台設定了平台生圖但未啟用 Google Drive，訪客開啟公開首頁
- **THEN** 頁面沒有提及生圖

### Requirement: 首頁的開始步驟依共用 bot 顯示
公開首頁的開始步驟 SHALL 依平台共用 Discord bot 是否啟用而不同。啟用時，步驟 MUST 說明以邀請連結把平台的 bot 加入團隊的伺服器，MUST NOT 要求到 Discord Developer Portal 建立 bot 或登記 token。未啟用時，步驟 MUST 說明登記團隊自己的 bot。共用 bot 是否啟用 MUST 只依其設定與啟動時的檢查結果。

#### Scenario: 共用 bot 啟用
- **WHEN** 平台共用 Discord bot 已啟用，訪客開啟公開首頁
- **THEN** 開始步驟說明把平台的 bot 加入伺服器，沒有提到 Developer Portal 或 bot token

#### Scenario: 共用 bot 未啟用
- **WHEN** 平台沒有啟用共用 Discord bot，訪客開啟公開首頁
- **THEN** 開始步驟說明在 Discord Developer Portal 建立 bot 並在 console 登記

#### Scenario: 共用 bot 暫時斷線
- **WHEN** 平台共用 Discord bot 已啟用但暫時斷線，訪客開啟公開首頁
- **THEN** 開始步驟與共用 bot 連線正常時相同

### Requirement: 首頁說明登入方式
公開首頁 SHALL 在主標區與頁尾前的呼叫行動旁說明管理介面的登入方式，並說明目前僅限受邀使用。平台設定 LINE Login 且啟用 LINE（共用 OA）時，說明 MUST 為以 LINE 或 Discord 帳號登入；否則 MUST 只說明以 Discord 帳號登入，且 MUST NOT 提及 LINE。

#### Scenario: 登入說明
- **WHEN** 平台沒有設定 LINE Login，訪客開啟公開首頁
- **THEN** 主標區與頁尾前的呼叫行動旁都說明以 Discord 帳號登入且僅限受邀使用，沒有提及 LINE

#### Scenario: 啟用 LINE 時登入說明不變
- **WHEN** 平台啟用了 LINE 群組（共用 OA），但沒有設定 LINE Login，訪客開啟公開首頁
- **THEN** 呼叫行動旁的登入說明與平台未啟用 LINE 時相同，只說明以 Discord 帳號登入，沒有提及 LINE

#### Scenario: 設定 LINE Login 時的登入說明
- **WHEN** 平台啟用 LINE 並設定了 LINE Login，訪客開啟公開首頁
- **THEN** 呼叫行動旁說明可以用 LINE 或 Discord 帳號登入且僅限受邀使用

### Requirement: 以 Discord 或 LINE 登入
console SHALL 提供以 Discord 登入，並在平台設定 LINE Login 時同時提供以 LINE 登入，不使用平台自有的密碼。兩者都 MUST 只取得識別使用者所需的最小權限，並使用一次性的 state 參數防止偽造回呼。以 LINE 登入時 MUST 另外使用一次性的 nonce，並驗證 LINE 回傳的 ID token（簽發者、對象為本平台的 LINE Login channel、未過期、nonce 相符），以其中的 user id 作為 LINE 身分。帳號已啟用兩步驟驗證時，完成 OAuth 後 MUST 先通過第二步（見 console-two-factor）才建立 console session；未啟用時 OAuth 完成即建立 session。登入後使用者只能看到自己帳號是成員的租戶。唯一的例外是平台開啟 `[testing] cli_sessions` 時，測試帳號可由營運人員以 CLI 取得 session（見 staging-testing）；登入頁 MUST NOT 提供任何測試帳號的登入方式。

#### Scenario: 以 LINE 首次登入
- **WHEN** 使用者在登入頁選擇 LINE 並完成授權
- **THEN** console 進入該 LINE 身分的帳號；帳號不屬於任何租戶時顯示輸入邀請碼的頁面

#### Scenario: 平台未設定 LINE Login
- **WHEN** 平台沒有設定 LINE Login，訪客開啟登入頁
- **THEN** 登入頁只提供以 Discord 登入

#### Scenario: 偽造的回呼
- **WHEN** Discord 或 LINE 的 OAuth 回呼的 state 不存在、已使用或不屬於此瀏覽器
- **THEN** console 拒絕登入並要求重新開始

#### Scenario: ID token 的 nonce 不符
- **WHEN** LINE 回呼的 state 有效，但 ID token 中的 nonce 與這次登入產生的不同
- **THEN** console 拒絕登入，不建立或進入任何帳號

#### Scenario: 已啟用 2FA 的帳號
- **WHEN** 已啟用 2FA 的帳號以 Discord 完成授權
- **THEN** console 顯示輸入驗證碼的頁面，通過後才進入帳號的工作區

#### Scenario: 登入頁沒有測試帳號入口
- **WHEN** 平台開啟 `[testing] cli_sessions`，訪客開啟登入頁
- **THEN** 登入頁與未開啟時相同，只提供 Discord（與 LINE）登入

### Requirement: 額度狀態提醒
console 的總覽與用量頁 SHALL 依額度狀態顯示提醒：付費帳戶的月度額度使用達 80% 且未用完時顯示即將用完；月度額度用完但仍有加購餘額時顯示「正在使用加購額度」與加購剩餘金額；月度額度與加購餘額都用完時才顯示額度已用盡，並說明付費帳戶下次重置的日期。本租戶達到自己的週期子上限時 MUST 顯示本工作區已達子上限與重置日期，並說明子上限由付費者設定。

#### Scenario: 使用加購中
- **WHEN** 付費帳戶本週期已用成本超過月度額度，但仍有加購餘額
- **THEN** console 顯示正在使用加購額度與剩餘金額，不顯示額度已用盡

#### Scenario: 全部用盡
- **WHEN** 付費帳戶本週期已用成本達到月度額度加加購餘額
- **THEN** console 顯示額度已用盡與付費帳戶下次重置的日期

#### Scenario: 沒有加購時月度額度用完
- **WHEN** 沒有加購餘額的付費帳戶本週期已用成本達到月度額度
- **THEN** console 顯示額度已用盡，與加購功能上線前相同

#### Scenario: 達到子上限
- **WHEN** 租戶本週期已用成本達到自己的子上限，付費帳戶仍有額度
- **THEN** console 顯示本工作區已達子上限與重置日期，並說明子上限由付費者設定

