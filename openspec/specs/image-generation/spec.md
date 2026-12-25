# image-generation Specification

## Purpose
讓 Agent 以 OpenAI 的生圖模型依文字描述產生圖片，或以使用者提供的圖片為輸入修改圖片，並把成品存進該 Agent 的 Google Drive。

## Requirements

### Requirement: Agent 的生圖開關

每個 Agent SHALL 有一個生圖開關，預設關閉；加入此設定前就存在的 Agent MUST 視為關閉。租戶成員 MUST 能在 console 修改此開關，修改 MUST 在不重啟平台的情況下對之後開始的執行生效，進行中的執行不受影響。

#### Scenario: 新 Agent 預設不能生圖
- **WHEN** 租戶成員建立一個新的 Agent，且沒有修改生圖開關
- **THEN** 該 Agent 的執行不提供生圖工具

#### Scenario: 開啟後下一次執行生效
- **WHEN** 成員在某 Agent 的執行進行中開啟生圖開關
- **THEN** 進行中的執行不提供生圖工具，之後開始的執行提供生圖工具

### Requirement: 生圖工具的提供條件

平台 SHALL 只在同時滿足以下條件時，為 Agent 的執行提供生圖工具：該 Agent 的生圖開關開啟、平台營運者已啟用 Google Drive，且至少有一個生圖憑證可用（租戶已登記 OpenAI Key，或營運者已設定平台生圖）。不滿足時，該次執行 MUST NOT 提供生圖工具。是否提供 MUST 在執行開始時決定，整次執行不變。該 Agent 是否已授權 Drive MUST NOT 影響是否提供工具。

#### Scenario: 開關開啟但沒有任何憑證
- **WHEN** Agent 的生圖開關開啟，租戶沒有 OpenAI Key，平台也未設定生圖
- **THEN** 該次執行不提供生圖工具

#### Scenario: 只有平台生圖可用
- **WHEN** Agent 的生圖開關開啟，租戶沒有 OpenAI Key，平台已設定生圖
- **THEN** 該次執行提供生圖工具

#### Scenario: 平台未啟用 Google Drive
- **WHEN** Agent 的生圖開關開啟、租戶有 OpenAI Key，但平台營運者沒有啟用 Google Drive
- **THEN** 該次執行不提供生圖工具

#### Scenario: 未授權 Drive 仍提供工具
- **WHEN** Agent 的生圖開關開啟、有可用的生圖憑證，但 Agent 尚未授權 Google Drive
- **THEN** 該次執行仍提供生圖工具

### Requirement: Agent 知道自己能否生圖

提供生圖工具時，Agent 的系統指示 SHALL 說明它能以生圖工具產生與修改圖片，以及成品會存進 Google Drive。不提供生圖工具時，系統指示 MUST NOT 提及生圖，Agent MUST NOT 宣稱自己能產生圖片。

#### Scenario: 未提供工具時不提及生圖
- **WHEN** Agent 的生圖開關關閉，使用者在對話中問「你能幫我畫圖嗎」
- **THEN** 該次執行的系統指示中沒有關於生圖的說明，且 Agent 沒有可呼叫的生圖工具

### Requirement: 生圖與改圖

生圖工具 SHALL 接受一段文字描述，以及選用的尺寸與品質，並以平台設定的生圖模型產生一張圖片。呼叫時另外提供一張或多張輸入圖片時，工具 MUST 改以這些圖片為輸入、依描述修改或合成。尺寸與品質 MUST 只接受該模型支援的值；不支援的值 MUST 回傳錯誤並列出可用的值，MUST NOT 呼叫 provider。

#### Scenario: 依文字生圖
- **WHEN** Agent 以描述「白底的咖啡杯商品照」呼叫生圖工具，且沒有提供輸入圖片
- **THEN** 平台以生圖模型產生一張圖片，並依「成品存進 Google Drive」的規則保存

#### Scenario: 以使用者的圖片改圖
- **WHEN** 使用者在聊天中傳一張照片（已存在 `/workspace/inbox/...`），Agent 以該路徑為輸入圖片、描述「把背景換成海邊」呼叫生圖工具
- **THEN** 平台把該照片作為輸入呼叫改圖，並保存修改後的圖片

#### Scenario: 不支援的尺寸
- **WHEN** Agent 以模型不支援的尺寸呼叫生圖工具
- **THEN** 工具回傳錯誤並列出支援的尺寸，且沒有對 provider 發出請求

### Requirement: 輸入圖片限於 workspace

輸入圖片 SHALL 以 workspace 中的絕對路徑指定，且在 sandbox 中解析 symlink 之後仍位於 `/workspace` 底下；格式 MUST 是 PNG、JPEG 或 WebP，數量與單檔大小 MUST 不超過平台上限。任一張不符合時，工具 MUST 回傳指出該檔案與原因的錯誤，MUST NOT 呼叫 provider。平台主機上的檔案 MUST NOT 能經由此工具讀取。

#### Scenario: 路徑逃出 workspace
- **WHEN** Agent 以 `/workspace/link.png`（symlink 指向 `/etc/passwd`）作為輸入圖片
- **THEN** 工具回傳路徑不在 workspace 的錯誤，且沒有對 provider 發出請求

#### Scenario: 不支援的格式
- **WHEN** Agent 以 `/workspace/inbox/1/doc.pdf` 作為輸入圖片
- **THEN** 工具回傳格式不支援的錯誤並說明可用的格式

#### Scenario: Drive 上的圖片先下載再改
- **WHEN** 使用者要求修改 Drive 上一張可存取的圖片
- **THEN** Agent 能先以 Drive 下載工具把它下載到 workspace，再以下載後的路徑作為生圖工具的輸入圖片

### Requirement: 成品存進 Google Drive

生圖成功時，平台 SHALL 把圖片保存到 workspace，並以 Agent 建立的檔案上傳到該 Agent 的 Google Drive，以「Agent 建立」加入可存取清單。Agent 可指定可存取清單中的資料夾與相對路徑，規則與 Drive 的建立檔案相同；未指定時 MUST 存在根目錄下 Agent 建立的 `images` 子資料夾。工具結果 MUST 包含 Drive 檔案連結、檔案 id 與 workspace 路徑。

#### Scenario: 未指定位置
- **WHEN** Agent 呼叫生圖工具且沒有指定資料夾與路徑
- **THEN** 圖片存在 Drive 根目錄下的 `images` 資料夾（不存在時建立），工具結果包含該檔案的連結與 workspace 路徑

#### Scenario: 指定的資料夾不可存取
- **WHEN** Agent 指定一個不在可存取清單中的資料夾
- **THEN** 工具回傳錯誤，且沒有對生圖 provider 發出請求

#### Scenario: 上傳 Drive 失敗
- **WHEN** 圖片已生成，但上傳 Drive 時 Google 回報錯誤
- **THEN** 工具回傳上傳失敗的錯誤並附上 workspace 路徑，讓 Agent 之後可以用 Drive 上傳工具重試；這次生圖的用量照常記錄

### Requirement: 未授權 Drive 時引導串接

Agent 尚未授權 Google Drive，或 Drive 授權已失效時，生圖工具 SHALL 在呼叫 provider 之前回傳錯誤，說明成品需要存進 Google Drive，並請使用者找 workspace 成員在 console 搜尋「<Agent 名稱> Google 服務」，在該頁連接 Google Drive。錯誤 MUST NOT 包含網址或 slash command。此時 MUST NOT 呼叫生圖 provider，也 MUST NOT 產生用量紀錄。

#### Scenario: 未授權 Drive 時要求生圖
- **WHEN** 生圖開關開啟、Agent 尚未授權 Drive，使用者要求「畫一張生日卡片」
- **THEN** 生圖工具回傳串接 Drive 的引導，Agent 轉告使用者，平台沒有呼叫生圖 provider，也沒有新增生圖的用量紀錄

### Requirement: 生圖的拒答與錯誤

provider 因內容政策拒絕生圖時，工具 SHALL 回傳「生圖請求被拒絕」的錯誤，讓 Agent 告知使用者並可調整描述；這 MUST NOT 結束整次執行。暫時性錯誤 MUST 依 model-provider 的暫時性錯誤規則重試，用盡後回傳生圖服務暫時無法使用。單次生圖 MUST 有時間上限，逾時回傳錯誤。所有錯誤 MUST NOT 包含任何憑證。

#### Scenario: 內容政策拒絕
- **WHEN** provider 以內容政策為由拒絕某次生圖
- **THEN** 工具回傳生圖請求被拒絕的錯誤，Agent 的執行繼續，Agent 可以回覆使用者或改寫描述後再試

#### Scenario: 服務過載
- **WHEN** provider 連續回報服務過載直到重試用盡
- **THEN** 工具回傳生圖服務暫時無法使用的錯誤，且沒有存任何檔案到 Drive
