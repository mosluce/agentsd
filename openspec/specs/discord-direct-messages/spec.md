# discord-direct-messages Specification

## Purpose
讓租戶 owner 在 Discord 私訊中與租戶的預設 Agent 對話，並界定誰可以私訊、預設 Agent 如何決定，以及私訊對話如何延續與重置。

## Requirements

### Requirement: 只處理租戶 owner 的私訊
租戶的 bot SHALL 只處理該租戶 owner 傳來的私訊。傳訊者以其 Discord user id 找到綁定該 Discord 身分的帳號，該帳號是租戶中角色為 owner 的成員時才算 owner。其他人（包含租戶的 admin、只擁有管理 role 的使用者、非成員、Discord 身分不屬於任何帳號的人）傳來的私訊 MUST NOT 啟動執行，也 MUST NOT 回覆或加上任何 reaction。私訊的處理 MUST NOT 依賴允許的 guild 清單。在平台共用 bot 上，私訊所屬的租戶依「共用 bot 的私訊工作區」決定。

#### Scenario: owner 私訊 bot
- **WHEN** 租戶 A 的 owner 私訊租戶 A 的 bot，且租戶 A 已設定預設 Agent
- **THEN** 系統以預設 Agent 處理該訊息並在私訊中回覆

#### Scenario: admin 私訊 bot
- **WHEN** 租戶 A 的 admin（不是 owner）私訊租戶 A 的 bot
- **THEN** 系統不啟動執行，不回覆，也不加 reaction

#### Scenario: 其他租戶的 owner 私訊 bot
- **WHEN** 租戶 B 的 owner（不是租戶 A 的成員）私訊租戶 A 的 bot
- **THEN** 系統不啟動執行，也不回覆

#### Scenario: owner 身分被移除
- **WHEN** 使用者原本是租戶 A 的 owner，轉移 owner 後成為 admin，之後再私訊租戶 A 的 bot
- **THEN** 系統不啟動執行，也不回覆；先前的私訊對話歷史保留

#### Scenario: 解除 Discord 身分後私訊
- **WHEN** 租戶 A 的 owner 在帳號頁解除 Discord 身分，之後以同一個 Discord 帳號私訊租戶 A 的 bot
- **THEN** 系統不啟動執行，也不回覆

### Requirement: 租戶的預設 Agent
每個租戶 SHALL 最多有一個預設 Agent，由 owner 在 console 設定，也可以設為不設定。租戶建立第一個 Agent（建立前沒有任何 Agent）且尚未設定預設 Agent 時，系統 MUST 自動把它設為預設 Agent。刪除預設 Agent 時，系統 MUST 一併清空設定，MUST NOT 自動改指其他 Agent。加入此功能前就已有 Agent 的租戶，預設 Agent MUST 為其最早建立的 Agent。頻道中的訊息 MUST NOT 使用預設 Agent，未綁定的 channel 維持「尚未綁定」的行為。

#### Scenario: 第一個 Agent 自動成為預設
- **WHEN** 沒有任何 Agent 的租戶 A 建立 Agent W
- **THEN** W 成為租戶 A 的預設 Agent

#### Scenario: 既有租戶升級
- **WHEN** 加入此功能前，租戶 A 已依序建立 Agent W 與 R
- **THEN** 升級後租戶 A 的預設 Agent 為 W

#### Scenario: 之後建立的 Agent 不改變預設
- **WHEN** 預設 Agent 為 W 的租戶 A 建立 Agent R
- **THEN** 預設 Agent 仍為 W

#### Scenario: owner 選擇不設定後再建立 Agent
- **WHEN** 租戶 A 已有 Agent W，owner 把預設 Agent 設為不設定，之後建立 Agent R
- **THEN** 預設 Agent 維持不設定

#### Scenario: 刪除預設 Agent
- **WHEN** 成員刪除預設 Agent W，租戶仍有 Agent R
- **THEN** 預設 Agent 變為不設定，R 不會自動成為預設

#### Scenario: 未綁定 channel 不使用預設 Agent
- **WHEN** 租戶 A 已設定預設 Agent W，使用者在未綁定的 channel 提及 bot
- **THEN** 系統回覆該 channel 尚未綁定 Agent，不啟動執行

### Requirement: 私訊交給租戶的預設 Agent
owner 的私訊 SHALL 交給租戶的預設 Agent 處理，模型與使用者都不能在私訊中改選其他 Agent。租戶沒有設定預設 Agent，或預設 Agent 已停用時，系統 MUST 在私訊中回覆說明原因，且 MUST NOT 啟動執行。設定的變更 MUST 在不重啟平台的情況下對之後的私訊生效。

#### Scenario: 未設定預設 Agent
- **WHEN** 租戶 A 沒有設定預設 Agent，owner 私訊 bot
- **THEN** 系統在私訊中回覆尚未設定預設 Agent，並說明可在 console 的租戶設定指定，不啟動執行

#### Scenario: 預設 Agent 已停用
- **WHEN** 租戶 A 的預設 Agent 是已停用的 Agent W，owner 私訊 bot
- **THEN** 系統在私訊中回覆預設 Agent 已停用，不啟動執行

#### Scenario: 刪除預設 Agent 後私訊
- **WHEN** 成員刪除預設 Agent W 後，owner 私訊 bot
- **THEN** owner 得到「尚未設定預設 Agent」的回覆

#### Scenario: 更換預設 Agent
- **WHEN** owner 把預設 Agent 從 W 改為 R，接著私訊 bot
- **THEN** 該訊息由 R 處理，且 R 不會取得 W 的私訊對話歷史

### Requirement: 私訊對話延續
每位 owner 與該租戶的 bot 之間的私訊 SHALL 構成一條獨立對話，以預設 Agent 為擁有者保存，後續私訊 MUST 延續同一條對話的歷史（依 agent-runtime 的「對話 session 延續」），直到 owner 開始新對話。系統 MUST NOT 在私訊中建立 thread，回覆 MUST 直接送在私訊中。不同 owner 的私訊對話 MUST 互相獨立。

#### Scenario: 連續私訊
- **WHEN** owner 先私訊「記住代號是 Falcon」，再私訊「代號是什麼」
- **THEN** 第二次執行包含第一則訊息的歷史，Agent 回覆 Falcon

#### Scenario: 兩位 owner
- **WHEN** 租戶 A 有兩位 owner，兩人各自私訊 bot
- **THEN** 兩人的對話各自獨立，一方的訊息不會出現在另一方的對話歷史中

#### Scenario: 私訊中的附件
- **WHEN** owner 在私訊中附上一個檔案並詢問其內容
- **THEN** 檔案存放於預設 Agent 的工作目錄下，Agent 能讀取並回應其內容

### Requirement: 以 /new 開始新的私訊對話
系統 SHALL 提供只在 bot 私訊中出現的 `/new` slash command。owner 執行後，系統 MUST 讓該 owner 之後的私訊從空白對話開始，並以僅本人可見或私訊回覆確認。舊對話的歷史 MUST 保留，MUST NOT 被刪除或修改。非 owner 執行 `/new` 時，系統 MUST 回覆沒有權限且不改變任何對話。`/new` MUST NOT 出現在任何 guild 中。

#### Scenario: 重置對話
- **WHEN** owner 已在私訊中討論過代號 Falcon，執行 `/new` 後私訊「代號是什麼」
- **THEN** 系統回覆已開始新對話；之後的執行不包含先前的歷史，Agent 不知道 Falcon

#### Scenario: 執行中的對話被重置
- **WHEN** owner 的私訊執行還在進行中時，owner 執行 `/new`
- **THEN** 進行中的執行照常完成並在私訊回覆，`/new` 之後的私訊在新對話中處理

#### Scenario: 非 owner 執行 /new
- **WHEN** 不是 owner 的使用者在 bot 私訊中執行 `/new`
- **THEN** 系統回覆沒有權限，不改變任何對話

#### Scenario: guild 中沒有 /new
- **WHEN** 使用者在允許的 guild 中輸入 `/`
- **THEN** 指令清單中沒有 `/new`

### Requirement: 私訊執行與 thread 相同
私訊中的執行 SHALL 與已綁定 channel 的 thread 中的執行相同：提供相同的工具（含 Agent 啟用時的排程工具與連接器）、處理狀態 reaction、執行進度訊息、回覆拆分與 Markdown 表格轉換，並適用相同的額度、併發、逾時與「同一對話依序執行」限制。執行用量 MUST 歸屬到租戶與預設 Agent。

#### Scenario: 私訊中使用排程工具
- **WHEN** owner 在私訊中要求「每天早上 9 點整理新聞私訊給我」，預設 Agent 的排程工具已啟用
- **THEN** Agent 提出排程提案，提案人為該 owner，送達位置為私訊給該 owner

#### Scenario: 私訊中額度用盡
- **WHEN** 租戶本月額度已用盡，owner 私訊 bot
- **THEN** 系統不開始執行，在私訊中回覆額度已用盡，訊息標示失敗 reaction

### Requirement: 私訊中的排程提案卡片
私訊對話中提出的排程提案，系統 SHALL 把提案卡片送在該私訊中，按鈕 MUST 只在按下者是該租戶的 owner 時生效。提案的核准、拒絕與過期結果 MUST 回覆到該私訊。

#### Scenario: owner 在私訊中核准
- **WHEN** 預設 Agent 在 owner 的私訊中提出新增排程的提案，owner 按下「核准」
- **THEN** 排程建立，卡片更新為「已核准（由誰）」，私訊中收到已核准與下一次執行時間

#### Scenario: 私訊提案在 console 處理
- **WHEN** 私訊中提出的提案由 admin 在 console 拒絕
- **THEN** 私訊中的卡片更新為已拒絕且按鈕失效，私訊收到已拒絕的回覆

### Requirement: 共用 bot 的私訊工作區
私訊平台共用 bot 時，系統 SHALL 以傳訊者帳號擔任 owner 的未停權 `shared` 模式租戶為候選。候選只有一個時就交給它；有多個時，交給帳號的私訊工作區（與 LINE 1:1 共用的同一個設定）；沒有選定、或選定的不在候選中時，系統 MUST 在私訊中回覆說明並附 console 連結，MUST NOT 啟動執行。沒有候選時 MUST NOT 回覆。`/new` 依相同規則作用在解析出的租戶；沒有候選時，因 Discord 要求回應 interaction，`/new` 只回覆僅本人可見的沒有權限。

#### Scenario: 只擁有一個 shared 租戶
- **WHEN** 使用者只是 `shared` 模式租戶 A 的 owner，私訊共用 bot
- **THEN** 系統以租戶 A 的預設 Agent 處理

#### Scenario: 擁有多個 shared 租戶且已選定
- **WHEN** 使用者是 `shared` 模式租戶 A 與 B 的 owner，在 console 選定 B 為私訊工作區，然後私訊共用 bot
- **THEN** 系統以租戶 B 的預設 Agent 處理，租戶 A 的私訊對話不受影響

#### Scenario: 擁有多個 shared 租戶但未選定
- **WHEN** 使用者是 `shared` 模式租戶 A 與 B 的 owner，尚未選定私訊工作區就私訊共用 bot
- **THEN** 系統回覆需要先在 console 選擇私訊工作區並附連結，不啟動執行、不產生用量

#### Scenario: 切換私訊工作區
- **WHEN** 使用者把私訊工作區從 A 改成 B，接著私訊共用 bot
- **THEN** 訊息由 B 的預設 Agent 處理，且不包含 A 的私訊對話歷史；之後改回 A 時延續 A 原本的私訊對話

#### Scenario: 選定的工作區不是 shared 模式
- **WHEN** 使用者是 `shared` 模式租戶 A、B 與 `own` 模式租戶 C 的 owner，私訊工作區設為 C，然後私訊共用 bot
- **THEN** 系統回覆需要先在 console 選擇私訊工作區並附連結，不啟動執行；LINE 1:1 仍交給 C

#### Scenario: own 模式的租戶不在候選中
- **WHEN** 使用者是 `shared` 模式租戶 A 與 `own` 模式租戶 C 的 owner，私訊共用 bot
- **THEN** 系統以租戶 A 處理；租戶 C 的私訊只經由 C 自己的 bot

#### Scenario: 不是任何 shared 租戶的 owner
- **WHEN** 只是 `shared` 模式租戶 A 的 admin 的使用者私訊共用 bot
- **THEN** 系統不啟動執行，也不回覆
