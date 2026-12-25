# line-channel Specification

## Purpose
讓租戶的團隊透過平台共用的 LINE 官方帳號，在 LINE 群組中使用 Agent：以認領碼把群組歸屬給租戶、以 @OA 觸發執行，並在 LINE 的計費與呈現限制下送出回覆，且租戶之間保持隔離。

## Requirements

### Requirement: 營運者設定共用 LINE OA
平台 SHALL 讓營運者以設定啟用共用 LINE OA，channel secret 與 access token 由環境變數提供。啟動時若 access token 無效，平台 MUST 記錄錯誤並停用 LINE 通道，不影響 Discord 與 console。channel secret 與 access token MUST NOT 出現在日誌、頁面或任何租戶可見的地方。未啟用時，console MUST NOT 顯示任何 LINE 功能。

#### Scenario: 啟用 LINE
- **WHEN** 營運者在設定中啟用 LINE，並提供有效的 channel secret 與 access token，然後啟動平台
- **THEN** LINE 通道上線，console 對租戶顯示 LINE 頁面

#### Scenario: access token 無效
- **WHEN** 營運者提供的 access token 無效
- **THEN** 平台記錄錯誤、LINE 通道不上線，Discord 與 console 照常運作，console 不顯示 LINE 功能

#### Scenario: 未啟用 LINE
- **WHEN** 平台設定中沒有啟用 LINE
- **THEN** console 不顯示 LINE 頁面，webhook 路由回應 404

### Requirement: webhook 簽章驗證
平台 SHALL 只接受 `X-Line-Signature` 與以 channel secret 對原始 body 計算的 HMAC-SHA256 相符的 webhook 請求，比對 MUST 以 constant-time 進行。簽章缺少或不符時 MUST 回應 401 且不處理任何事件。簽章正確時 MUST 先保存請求中的事件，保存成功後才回應 200，事件以非同步方式處理；事件無法保存時 MUST 回應 500。同一個 webhook event id 重複送達時 MUST 只處理一次，平台重新啟動後亦然。

#### Scenario: 偽造的 webhook
- **WHEN** 有人以錯誤的簽章或沒有簽章對 webhook 路由送出一個群組訊息事件
- **THEN** 平台回應 401，不啟動執行、不寫入任何資料

#### Scenario: 正確的 webhook
- **WHEN** LINE 送出簽章正確、內含一則 @OA 訊息的 webhook
- **THEN** 平台保存該事件後回應 200，之後才開始處理該訊息

#### Scenario: 重複的事件
- **WHEN** 同一個 webhook event id 的事件在短時間內被送達兩次
- **THEN** 系統只啟動一次執行

#### Scenario: 重新啟動後重送的事件
- **WHEN** 一個已處理的事件在平台重新啟動後被 LINE 重送
- **THEN** 系統不再處理它

#### Scenario: 無法保存事件
- **WHEN** 簽章正確，但平台無法保存事件（例如資料庫無法寫入）
- **THEN** 平台回應 500，不回應 200

### Requirement: 以認領碼認領群組
租戶的管理者 SHALL 能在 console 產生群組認領碼。認領碼 MUST 只能使用一次、10 分鐘後過期，平台只保存其雜湊。OA 所在的群組中有人 @OA 並附上有效認領碼，或送出預設關鍵字 `oma` 加上有效認領碼時，該群組被認領給產生認領碼的租戶，OA 在群組中回覆認領成功、租戶名稱，以及該租戶目前的觸發關鍵字。無效或過期的認領碼 MUST NOT 改變任何認領，回覆 MUST NOT 透露任何租戶。

#### Scenario: 成功認領
- **WHEN** 租戶 A 的 admin 在 console 產生認領碼，把 OA 邀進群組 G，在 G 中送出「@OA」加上該認領碼
- **THEN** G 被認領給租戶 A，OA 在 G 回覆認領成功與租戶 A 的名稱，console 的 LINE 頁顯示 G

#### Scenario: 以預設關鍵字認領
- **WHEN** 租戶 A 的 admin 產生認領碼，在 OA 所在的未認領群組 G 中送出「oma ABCD-EFGH」（有效認領碼）
- **THEN** G 被認領給租戶 A，OA 回覆認領成功、租戶 A 的名稱與 A 目前的觸發關鍵字

#### Scenario: 過期或用過的認領碼
- **WHEN** 有人在群組中 @OA 並附上已過期或已使用過的認領碼
- **THEN** 認領不變，OA 回覆認領碼無效，不透露產生它的租戶

#### Scenario: 連續猜測認領碼
- **WHEN** 同一個群組在 15 分鐘內送出 5 次無效認領碼
- **THEN** 該群組在 15 分鐘內的認領嘗試都被拒絕，即使認領碼有效也一樣

### Requirement: 一個群組只屬於一個租戶
每個 LINE 群組 SHALL 最多被一個租戶認領。群組已被其他租戶認領時，新的認領 MUST 被拒絕且原認領不變，回覆 MUST NOT 透露是哪個租戶；同一租戶重複認領時維持原狀。每個租戶的群組數量 MUST 不超過每租戶上限，平台的總群組數 MUST 不超過營運者設定的上限。

#### Scenario: 群組已被其他租戶認領
- **WHEN** 租戶 B 的認領碼被用在已被租戶 A 認領的群組 G
- **THEN** 認領被拒絕，OA 回覆此群組已由其他工作區使用，不透露租戶 A；G 仍只服務租戶 A，租戶 B 的認領碼維持可用

#### Scenario: 超過租戶上限
- **WHEN** 租戶已認領 20 個群組，又在新群組使用有效認領碼
- **THEN** 認領被拒絕，OA 回覆已達上限，並離開該群組

#### Scenario: 平台名額已滿
- **WHEN** 平台已認領的群組總數等於上限，租戶的管理者開啟 LINE 頁
- **THEN** 頁面不提供產生認領碼，改為說明目前名額已滿

### Requirement: 釋放群組與 OA 被移出
租戶的管理者 SHALL 能在 console 釋放已認領的群組（需確認）。釋放後，系統 MUST 停止為該租戶處理該群組的事件，該群組回到未認領狀態；OA MUST NOT 因釋放而離開群組（要讓 OA 離開，由群組成員在 LINE 中把它移出）。該群組屬於此租戶的 Agent 綁定 MUST 保留，重新認領後恢復生效。OA 被移出群組時，該群組的認領 MUST 被解除。

#### Scenario: 釋放群組
- **WHEN** 租戶 A 的 admin 在 LINE 頁確認釋放群組 G
- **THEN** OA 留在 G 中，G 中的 @OA 不再觸發任何執行，而是依「未認領的群組」回覆說明；G 可被任何租戶重新認領

#### Scenario: 釋放後重新認領
- **WHEN** 租戶 A 釋放群組 G 後，A 的管理者產生新的認領碼並在 G 中 @OA 貼上
- **THEN** G 再次由 A 認領，原本的 Agent 綁定恢復生效，不需要重新邀請 OA

#### Scenario: OA 被移出群組
- **WHEN** 群組 G 的成員把 OA 移出群組
- **THEN** G 的認領被解除，console 的 LINE 頁不再顯示 G

### Requirement: 群組事件的租戶解析
OA 收到的每個群組事件 SHALL 以該群組的認領租戶處理。解析出租戶後，處理過程 MUST 只使用該租戶的 Agent、綁定、對話與額度。群組未被認領或認領租戶已停權時，事件 MUST NOT 觸發執行。系統 MUST NOT 從事件內容推導出其他租戶來處理事件。

#### Scenario: 兩個租戶共用 OA
- **WHEN** 租戶 A 認領群組 G1、租戶 B 認領群組 G2，兩邊各綁定一個 id 為 `assistant` 的 Agent，使用者分別在 G1 與 G2 @OA
- **THEN** G1 的訊息由租戶 A 的 `assistant` 處理，G2 的由租戶 B 的處理；對話、工作目錄與用量各自歸屬

#### Scenario: 停權租戶的群組
- **WHEN** 認領群組 G 的租戶 A 被停權，使用者在 G @OA
- **THEN** 系統不啟動執行；其他租戶的群組照常運作

### Requirement: 未認領的群組
OA 被邀進群組時，系統 SHALL 以免費的 reply 在群組中回覆一次說明，告知需要在 console 產生認領碼，並說明可以用 @OA 或 `oma` 加上認領碼完成認領。在未認領的群組中 @OA 或以 `oma` 開頭（不含認領碼）時，系統 MUST NOT 啟動執行，並以 reply 回覆相同的說明，每個群組每 24 小時最多一次。未認領的群組只接受預設關鍵字 `oma`。系統 MUST NOT 主動離開未認領的群組。

#### Scenario: OA 被邀進新群組
- **WHEN** 有人把 OA 邀進一個未認領的群組
- **THEN** OA 在群組回覆一則認領說明，內容包含 `oma <認領碼>` 的用法，不啟動任何執行

#### Scenario: 未認領群組中反覆 @OA
- **WHEN** 未認領群組中有人在一小時內 @OA 三次
- **THEN** 只有第一次收到說明，三次都不啟動執行

#### Scenario: 未認領群組中以關鍵字呼叫
- **WHEN** 未認領群組中有人送出「oma 你好」
- **THEN** 系統不啟動執行，以 reply 回覆認領說明（與 @OA 共用每 24 小時一次的限制）

### Requirement: 群組只在 @OA 或關鍵字時觸發
已認領群組中的訊息 SHALL 只在提及 OA，或以該租戶的觸發關鍵字開頭（依「群組關鍵字比對規則」）時觸發執行。群組的任何成員都可以觸發，不需要連結帳號。觸發的訊息交給該群組綁定的 Agent 處理；群組沒有綁定 Agent 時，系統 MUST NOT 啟動執行，並回覆群組尚未綁定 Agent。既沒有提及 OA、也沒有以關鍵字開頭的文字訊息 MUST NOT 觸發執行，也 MUST NOT 被保存。認領租戶停權時，關鍵字與 @OA 都不觸發。

#### Scenario: 提及 OA
- **WHEN** 已認領並綁定 Agent A 的群組中，有成員送出「@OA 幫我整理今天的待辦」
- **THEN** Agent A 處理該訊息，傳送者的顯示名稱提供給 Agent

#### Scenario: 以關鍵字呼叫
- **WHEN** 已認領並綁定 Agent A 的群組中，租戶關鍵字為 `oma`，有成員送出「oma 幫我整理今天的待辦」
- **THEN** Agent A 處理「幫我整理今天的待辦」，傳送者的顯示名稱提供給 Agent

#### Scenario: 沒有提及 OA
- **WHEN** 群組成員送出沒有提及 OA、也沒有以關鍵字開頭的文字訊息
- **THEN** 系統不啟動執行，也不保存該訊息的內容

#### Scenario: 群組尚未綁定 Agent
- **WHEN** 已認領但沒有綁定 Agent 的群組中有人 @OA 或以關鍵字呼叫
- **THEN** 系統不啟動執行，回覆群組尚未綁定 Agent 並說明到 console 綁定

### Requirement: 群組中的附件
群組中沒有觸發執行的圖片、影片、音訊與檔案訊息 SHALL 只在記憶體中保留 5 分鐘，MUST NOT 寫入資料庫或磁碟。同一位傳送者在同一群組中，於保留期間內觸發執行（@OA 或以關鍵字開頭）時，系統 MUST 把這些附件帶入該次執行，並從保留中移除。其他傳送者觸發的執行 MUST NOT 帶入它們。附件的大小上限與 Discord 通道相同。

#### Scenario: 先傳圖再 @OA
- **WHEN** 成員 U 在群組傳了一張圖片，兩分鐘後送出「@OA 幫我看這張」
- **THEN** 該次執行的附件包含這張圖片

#### Scenario: 先傳圖再以關鍵字呼叫
- **WHEN** 成員 U 在群組傳了一張圖片，一分鐘後送出「oma 幫我看這張」
- **THEN** 該次執行的附件包含這張圖片

#### Scenario: 其他人的 @OA
- **WHEN** 成員 U 傳了一張圖片，成員 V 接著 @OA
- **THEN** V 觸發的執行不包含 U 的圖片

#### Scenario: 超過保留時間
- **WHEN** 成員 U 傳了一張圖片，10 分鐘後才 @OA
- **THEN** 該次執行不包含這張圖片

### Requirement: 群組對話延續與重置
每個已認領群組與其綁定 Agent 之間 SHALL 構成一條持續的對話，後續觸發的訊息（@OA 或以關鍵字開頭）延續同一條對話的歷史（依 agent-runtime 的「對話 session 延續」）。成員送出「@OA /new」或「<關鍵字> /new」時，系統 MUST 讓之後的訊息從空白歷史開始，舊歷史保留；正在執行的 run 在原對話中完成。

LINE 對話（群組與 1:1）的每次 model 請求 MUST 只包含最近 N 次問答的訊息。一次問答指一個 run 的起點訊息，以及該 run 的 tool 呼叫、tool 結果和回答；進行中的 run 計入 N 次，它的訊息 MUST 完整送出。N 由營運者設定（預設 10，0 表示不限制）。對話有可用的摘要，而且摘要與送出的訊息之間沒有被略過的訊息時，摘要照常送出；中間有被略過的訊息時，MUST NOT 送出摘要。視窗只影響送出的請求，已儲存的對話內容 MUST 保持不變。其他 channel 的對話不受影響。

#### Scenario: 延續上文
- **WHEN** 成員先 @OA 詢問一個問題，之後另一位成員以「oma 那第二點呢」追問
- **THEN** 第二次執行包含第一次的歷史

#### Scenario: 重置群組對話
- **WHEN** 成員送出「@OA /new」，接著再 @OA 提問
- **THEN** 系統回覆已開始新對話，之後的提問不包含先前的歷史

#### Scenario: 以關鍵字重置
- **WHEN** 租戶關鍵字為 `oma`，成員送出「oma /new」
- **THEN** 系統回覆已開始新對話，之後的訊息從空白歷史開始

#### Scenario: 超過 10 次問答
- **WHEN** 視窗為預設的 10，一個 LINE 群組的對話已有 12 次問答，成員再 @OA 提問（第 13 次）
- **THEN** 送給模型的請求只包含第 4 到第 12 次問答與這次提問，不包含第 1 到第 3 次；資料庫中仍保有全部 13 次

#### Scenario: 進行中的 run 使用多次 tool
- **WHEN** 視窗為 10，一次 LINE 執行呼叫了多次 tool，需要多次 model call
- **THEN** 每次 model call 都包含這次執行的提問與目前為止的所有 tool 呼叫和結果

#### Scenario: 摘要與視窗之間有斷層
- **WHEN** LINE 對話有一份摘要涵蓋到第 2 次問答，之後又累積了 12 次問答，成員再提問
- **THEN** 請求只包含最近 10 次問答（含這次提問），不包含摘要

#### Scenario: 摘要與視窗相接
- **WHEN** LINE 對話有一份摘要涵蓋到第 8 次問答，之後有 3 次問答，成員再提問
- **THEN** 請求包含摘要與摘要之後的 4 次問答

#### Scenario: 不限制
- **WHEN** 營運者把 `history_runs` 設為 0
- **THEN** LINE 對話的請求和其他 channel 一樣，包含完整歷史（或摘要加上摘要之後的訊息）

#### Scenario: Discord 不受影響
- **WHEN** 一個 Discord 頻道的對話有 15 次問答，成員再提問
- **THEN** 請求包含完整歷史（或摘要加上摘要之後的訊息），不受 LINE 視窗影響

### Requirement: reply 優先的回覆送達
執行結果 SHALL 優先以觸發訊息的 reply token 送出（reply 不計入 OA 的訊息額度）。只要還持有該 token，不論執行花了多久，系統 MUST 先以 reply 送出；LINE 回報 reply token 無效、或沒有可用的 reply token 時，MUST 改以 push 送到同一個群組或使用者。reply 因其他原因失敗時，MUST NOT 改用 push。每個 reply token 最多使用一次。同一個群組或使用者的新觸發訊息 MUST NOT 覆蓋尚未使用的舊 token：每則觸發訊息的執行結果 MUST 使用該訊息自己的 reply token（並引用該訊息）。營運者 MAY 設定預期的 reply 時效，系統只用它來記錄「逾時仍被接受」的 reply，不用來決定是否嘗試 reply。

#### Scenario: 快速完成
- **WHEN** 成員 @OA 後，執行在數秒內完成
- **THEN** 結果以 reply 送出，不產生 push 用量

#### Scenario: 長時間執行
- **WHEN** 成員 @OA 後，執行超過預期的 reply 時效才完成，而 LINE 仍接受該 reply token
- **THEN** 結果以 reply 送出，不產生 push 用量，並記錄一筆不含內容的 late reply log

#### Scenario: 連續兩則觸發訊息
- **WHEN** 成員 @OA 送出第一則訊息，執行尚未完成時又送出第二則
- **THEN** 第一則的結果以第一則的 reply token 送出並引用第一則，第二則的結果以第二則的 reply token 送出並引用第二則，兩者都不產生 push 用量（token 未被 LINE 拒絕時）

#### Scenario: reply 被 LINE 拒絕
- **WHEN** 系統以 reply 送出結果，但 LINE 回報 reply token 無效（例如執行太久，token 已失效）
- **THEN** 系統改以 push 送出同一份結果，使用者只收到一次，並記錄一筆 push 用量

### Requirement: 輸出格式與切分
LINE 通道 SHALL 提供 channel 格式提示，要求以純文字輸出、不使用 markdown 表格與標記。送出前，系統 MUST 把殘留的 markdown 轉成可讀的純文字（表格轉為清單、連結轉為文字加網址）。超過 LINE 單則長度上限的內容 MUST 依段落切成多則；每次請求的則數超過 LINE 上限時，系統 MUST 分成多次請求依序送出，內容不得遺失。

#### Scenario: 含表格的回覆
- **WHEN** Agent 的回覆含有 markdown 表格
- **THEN** 使用者在 LINE 看到的是逐列的清單，沒有 `|` 與 `---` 標記

#### Scenario: 很長的回覆
- **WHEN** Agent 的回覆長度超過單則上限的 6 倍
- **THEN** 使用者依序收到完整內容，沒有遺漏或重複

### Requirement: 處理中提示
在 1:1 對話中，系統 SHALL 在執行期間顯示 LINE 的 loading animation，執行超過單次顯示時間時持續延長，直到送出結果或執行結束。群組不支援 loading animation，系統 MUST NOT 在群組中為了表示處理中而另外送出訊息。LINE 通道不提供 reaction 狀態與可編輯的進度訊息。

#### Scenario: 1:1 的長時間執行
- **WHEN** owner 在 1:1 傳訊後，執行持續 3 分鐘
- **THEN** 對話畫面在執行期間持續顯示 loading animation，結果送出後消失

#### Scenario: 群組中的執行
- **WHEN** 成員在群組 @OA 後執行持續 3 分鐘
- **THEN** 群組中只會收到最終結果，沒有額外的處理中訊息

### Requirement: LINE 對話中的排程提案
Agent 在 LINE 對話中提出排程提案時，系統 SHALL 在該對話送出一則文字通知，內容包含提案摘要與 console 待核准提案的連結，MUST NOT 提供核准或拒絕按鈕。提案只能在 console 核准或拒絕；結果依 scheduled-tasks 的「排程提案與核准」回覆到原對話。

#### Scenario: 群組中的提案
- **WHEN** 群組中的對話讓 Agent 提出每天 9 點執行的排程提案
- **THEN** 群組收到提案摘要與 console 連結，沒有按鈕；管理者在 console 核准後，群組收到已核准的通知

### Requirement: 停權與刪除租戶時的 LINE 資料
租戶被停權時，其認領的群組 SHALL 保留但不再觸發執行，以該租戶為候選的 LINE 1:1 訊息也不再交給它。租戶被刪除時，系統 MUST 刪除其群組認領與未使用的認領碼，OA MUST 離開該租戶認領的所有群組。LINE 身分屬於帳號而不是租戶，刪除租戶 MUST NOT 解除任何帳號的 LINE 身分；以該租戶為私訊工作區的帳號，私訊工作區 MUST 被清空。

#### Scenario: 刪除租戶
- **WHEN** 認領群組 G1、G2 的租戶 A 被刪除
- **THEN** OA 離開 G1 與 G2，兩個群組都可以被其他租戶重新認領

#### Scenario: 刪除租戶不影響帳號的 LINE 身分
- **WHEN** 同時擔任租戶 A 與 B owner、已綁定 LINE 的帳號，其私訊工作區為 A，租戶 A 被刪除
- **THEN** 帳號仍綁定原本的 LINE 身分，私訊工作區被清空；B 成為唯一候選，之後的 LINE 1:1 交給 B

#### Scenario: 恢復停權的租戶
- **WHEN** 停權的租戶 A 被恢復
- **THEN** A 認領的群組中的 @OA 恢復觸發執行，不需要重新認領

### Requirement: 群組觸發關鍵字設定
租戶的 admin 與 owner SHALL 能在 console 的 LINE 頁面設定工作區的群組觸發關鍵字；不是該工作區成員的使用者 MUST NOT 能檢視或修改。未設定時，關鍵字為預設的 `oma`。設定後，自訂關鍵字取代 `oma`，`oma` MUST NOT 再觸發該租戶的群組。清空設定時恢復為 `oma`。關鍵字 MUST 為 1 到 16 個字元，不得包含空白或控制字元，不得以 `@` 或 `/` 開頭；不符合時拒絕儲存並說明原因，原設定不變。關鍵字對該租戶認領的所有群組生效，刪除租戶時一併刪除。

#### Scenario: 未設定時使用預設關鍵字
- **WHEN** 租戶 A 從未設定關鍵字，A 認領的群組中有人送出「oma 今天有什麼會議」
- **THEN** 系統觸發執行，console 的 LINE 頁顯示目前的關鍵字是 `oma`（預設）

#### Scenario: 自訂關鍵字取代預設
- **WHEN** 租戶 A 的 admin 把關鍵字設為「小花」，之後 A 的群組中有人送出「oma 你好」與「小花 你好」
- **THEN** 只有「小花 你好」觸發執行，「oma 你好」不觸發也不保存

#### Scenario: 清空設定
- **WHEN** 租戶 A 的 admin 清空關鍵字設定
- **THEN** A 的群組恢復以 `oma` 觸發

#### Scenario: 不合法的關鍵字
- **WHEN** admin 嘗試把關鍵字設為「hey bot」、「@bot」或 17 個字元的字串
- **THEN** 系統拒絕儲存並說明原因，原設定不變

#### Scenario: 非成員不能修改
- **WHEN** 不是租戶 A 成員的使用者對 A 送出修改關鍵字的請求
- **THEN** 系統回應 404，A 的設定不變

### Requirement: 群組關鍵字比對規則
群組中的文字訊息 SHALL 在以下情況視為以關鍵字開頭：去掉開頭空白後，開頭與關鍵字相同（不分大小寫），而且關鍵字後面緊接空白（包括全形空白與換行）或訊息就此結束。以關鍵字觸發時，交給後續處理（認領碼、`/new`、Agent）的文字 MUST 去掉開頭的關鍵字與其後的空白。只有關鍵字、沒有其他內容的訊息，與只 @OA 不帶內容的訊息處理方式相同。比對只在記憶體中進行，沒觸發的訊息 MUST NOT 被保存或寫入日誌。

#### Scenario: 關鍵字後接空白
- **WHEN** 關鍵字為 `oma`，群組成員送出「OMA 幫我整理待辦」
- **THEN** 系統觸發執行，Agent 收到的文字是「幫我整理待辦」

#### Scenario: 全形空白與換行
- **WHEN** 關鍵字為 `oma`，成員送出「oma　幫我查」（全形空白）或「oma」換行後接「幫我查」
- **THEN** 兩者都觸發執行，Agent 收到的文字是「幫我查」

#### Scenario: 關鍵字後沒有空白
- **WHEN** 關鍵字為 `oma`，成員送出「oma幫我查」或「omaha 好玩嗎」
- **THEN** 系統不觸發執行，也不保存訊息

#### Scenario: 關鍵字不在開頭
- **WHEN** 關鍵字為 `oma`，成員送出「我覺得 oma 很好用」
- **THEN** 系統不觸發執行

### Requirement: 群組的技能修改模式
每個已認領的 LINE 群組 SHALL 有一個技能修改模式，值為 `owner_only` 或 `auto`，決定該群組中誰能透過 Agent 修改技能。新認領的群組與功能上線前已認領的群組，預設 MUST 為 `owner_only`。租戶的 owner 與 admin MUST 能在 console 修改；不是該工作區成員的使用者 MUST NOT 能檢視或修改。修改 MUST 在不重啟平台的情況下，對之後的技能工具呼叫生效。群組被釋放、OA 被移出群組或租戶被刪除時，模式 MUST 一併刪除；同一群組之後被重新認領時，模式 MUST 回到 `owner_only`。

#### Scenario: 預設為 owner_only
- **WHEN** 租戶 A 認領新群組 G
- **THEN** G 的技能修改模式為 `owner_only`

#### Scenario: 升級保留現行行為
- **WHEN** 平台升級到此功能，租戶 A 已認領群組 G
- **THEN** G 的技能修改模式為 `owner_only`，G 中誰能修改技能與升級前相同

#### Scenario: admin 開啟 auto
- **WHEN** 租戶 A 的 admin 把群組 G 的模式改為 `auto`
- **THEN** 之後 G 中任何人觸發的技能修改都直接生效

#### Scenario: 釋放後重新認領
- **WHEN** 群組 G 的模式為 `auto`，管理者釋放 G，之後 G 再被認領
- **THEN** G 的模式為 `owner_only`

#### Scenario: 其他租戶不能修改
- **WHEN** 不是租戶 A 成員的使用者送出修改 A 的群組 G 模式的請求
- **THEN** 系統回應 404，G 的模式不變

#### Scenario: 修改不屬於本工作區的群組
- **WHEN** 租戶 A 的 admin 送出修改群組 H 模式的請求，而 H 屬於租戶 B
- **THEN** 系統回應 404，H 的模式不變

### Requirement: 重新啟動期間的 LINE 事件
執行 Agent 的程序關閉或重新啟動期間（包括等待進行中執行結束的期間），收到的 LINE 事件 MUST NOT 被丟棄：接收元件照常保存並回應 200，已保存但尚未處理的事件 SHALL 在執行程序下次啟動後，依事件時間順序處理，處理方式與平常相同。接收元件本身重新啟動的空窗期間送不到的事件，依賴 LINE 的 webhook redelivery 補送。事件距收到時間超過營運者設定的時限（預設 30 分鐘）時，MUST NOT 處理，只記錄不含內容的 log。每個事件 MUST 最多處理一次。

#### Scenario: drain 期間收到的訊息
- **WHEN** 執行程序收到關閉訊號、正在等待一次執行結束時，成員在群組中 @OA 送出訊息，之後執行程序以新版本重新啟動
- **THEN** 新程序啟動後處理該訊息並回覆：先以該訊息的 reply token 嘗試 reply，LINE 拒絕時，結果以 push 送進該群組

#### Scenario: 執行程序更新沒有空窗
- **WHEN** 執行程序停止到新版本開始處理之間，LINE 送出一個群組訊息 webhook
- **THEN** 接收元件保存事件並回應 200，LINE 不需要重送

#### Scenario: 1:1 訊息
- **WHEN** 已連結的 owner 在執行程序重新啟動期間傳送 1:1 訊息
- **THEN** 執行程序啟動後將該訊息交給租戶的預設 Agent 處理

#### Scenario: 依事件時間順序
- **WHEN** 重新啟動期間，同一群組先後收到兩則 @OA 訊息
- **THEN** 啟動後依原本的先後順序處理

#### Scenario: 停機太久
- **WHEN** 執行程序停機 2 小時後才重新啟動（時限為 30 分鐘），期間保存了一則群組訊息
- **THEN** 該訊息不被處理，log 記錄被略過的事件數量與時間，不含訊息內容

#### Scenario: 不重複處理
- **WHEN** 執行程序啟動時，正在補處理一個事件，同時 LINE 又重送了該事件
- **THEN** 該事件只被處理一次

### Requirement: LINE 事件保存的資料
保存的 LINE 事件內容 SHALL 只保留到它被處理或被略過為止，之後只保留 webhook event id 與時間供去重；超過營運者設定的保留期（預設 7 天）後，整筆紀錄 MUST 被刪除。log 與營運者查詢 MUST NOT 顯示事件內容。

#### Scenario: 處理後清除內容
- **WHEN** 一則保存的群組訊息事件被處理
- **THEN** 資料庫中該事件不再保有訊息內容，只剩 event id 與時間

#### Scenario: 保留期後刪除
- **WHEN** 一筆已處理事件的紀錄超過保留期
- **THEN** 平台在定期清理時刪除該筆紀錄
