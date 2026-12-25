# model-provider Specification

## Purpose

定義平台如何呼叫 Claude 與 OpenAI 模型：各模型家族的平台層 provider 選擇與認證、模型目錄與參數、跨家族的對話延續、暫時性錯誤與拒答的處理，以及平台與租戶的模型憑證只留在平台內的保證。租戶自帶 Key 的登記與執行時的憑證選擇見 tenant-model-credentials。

## Requirements

### Requirement: 平台層 provider 設定
平台 SHALL 只為 Claude 模型家族設定一個平台層 provider：Anthropic API（以 API Key 認證）或 Claude in Amazon Bedrock（以 AWS 憑證或 Bedrock bearer token 認證）。平台 MUST NOT 以平台憑證提供 OpenAI 模型；OpenAI 模型只能透過租戶登記的 Key 使用。營運者 MAY 另外設定一把只用於生圖的平台 OpenAI Key（見 image-generation），這把 Key MUST NOT 用於任何對話模型呼叫。provider 的祕密 MUST 只從環境變數或平台執行環境的憑證鏈取得，MUST NOT 寫在設定檔中。

#### Scenario: 使用 Anthropic API
- **WHEN** 平台設定 Claude provider 為 Anthropic API，且環境中提供 API Key
- **THEN** 使用平台憑證的 Claude 模型呼叫都送往 Anthropic API

#### Scenario: 使用 Bedrock
- **WHEN** 平台設定 Claude provider 為 Bedrock 並指定 region，且執行環境有可用的 AWS 憑證
- **THEN** 使用平台憑證的 Claude 模型呼叫都送往該 region 的 Bedrock，並使用 Bedrock 的模型識別碼

#### Scenario: 同時設定 OpenAI
- **WHEN** 平台設定中有 `[model_provider.openai]`，執行環境也設定了 `OPENAI_API_KEY`，租戶沒有登記 OpenAI Key，Agent 存的模型為 `gpt-6.1-sol`
- **THEN** 平台不以該 Key 呼叫 OpenAI，該 Agent 的執行使用平台模型

#### Scenario: 平台生圖 Key 不用於對話
- **WHEN** 營運者設定了平台生圖與其 Key，租戶沒有登記 OpenAI Key，Agent 存的模型為 `gpt-6.1-sol`
- **THEN** 該 Agent 的對話模型呼叫使用平台模型，平台生圖 Key 只用於生圖工具的請求

#### Scenario: 缺少 provider 憑證
- **WHEN** 平台啟動時找不到所設定 Claude provider 需要的憑證
- **THEN** 平台拒絕啟動，並指出缺少哪一項憑證

#### Scenario: 設定了平台生圖但缺少 Key
- **WHEN** 平台設定啟用了平台生圖，但執行環境沒有提供平台生圖 Key
- **THEN** 平台拒絕啟動，並指出缺少平台生圖 Key

### Requirement: Agent 指定模型與參數
每個 Agent SHALL 保存一個模型（以平台統一的模型名稱表示，例如 `claude-opus-5-5`、`gpt-6.1-sol`）與推理強度（effort）。Agent 的模型與 effort MUST 只在該次執行使用租戶 Key 時生效；使用平台憑證時以平台模型與平台 effort 取代。平台 MUST 把實際使用的模型名稱轉換成該 provider 的模型識別碼與參數。租戶在 console 中 MUST 只能儲存平台模型，或租戶已登記 Key 的模型家族中的目錄模型；儲存不符合的模型時 console MUST 拒絕並指出原因。

#### Scenario: 同一個模型名稱在不同 provider
- **WHEN** 租戶登記了 Anthropic Key，Agent 設定模型為 `claude-opus-5-5`
- **THEN** 模型呼叫以租戶 Key 送往 Anthropic API，使用該 provider 對應的模型識別碼

#### Scenario: 未知的模型
- **WHEN** 租戶在 console 儲存平台不認識的模型名稱
- **THEN** console 拒絕儲存，並指出該模型名稱不可用

#### Scenario: 模型沒有價格
- **WHEN** 租戶沒有 Anthropic Key，成員在 console 儲存模型 `claude-opus-5-5`，而平台模型為 `claude-sonnet-5`
- **THEN** console 拒絕儲存，並說明自選模型需要登記 workspace 的 Anthropic Key

#### Scenario: 自帶 Key 的模型不需要價格
- **WHEN** 租戶登記了 OpenAI Key，選擇的 OpenAI 模型沒有任何單價設定
- **THEN** console 允許儲存，該 Agent 以租戶 Key 執行

#### Scenario: OpenAI 模型的 effort
- **WHEN** 使用租戶 OpenAI Key 的 Agent 使用 OpenAI 模型並設定 effort 為 `high`
- **THEN** 模型呼叫以 OpenAI 的推理強度參數 `high` 送出

#### Scenario: 營運者移除了某模型的價格
- **WHEN** 營運者把平台模型從 `claude-sonnet-5` 改為 `claude-haiku-5-5` 並設定其單價後重啟平台
- **THEN** 之後所有使用平台憑證的執行改用 `claude-haiku-5-5`，Agent 的設定不需修改

### Requirement: 模型憑證不離開平台
平台與租戶的模型 provider 憑證（API Key、AWS 憑證與 bearer token，包含平台生圖 Key）SHALL 只以明文存在平台進程的記憶體中。這些憑證 MUST NOT 出現在任何 Agent 的 sandbox（環境變數、檔案系統）、模型的輸入內容、工具結果、回覆訊息或平台日誌中。

#### Scenario: 檢查 sandbox
- **WHEN** Agent 在執行中列出其 sandbox 的環境變數與檔案
- **THEN** 找不到任何平台或租戶的模型 provider 憑證

#### Scenario: 錯誤訊息
- **WHEN** 使用平台憑證的呼叫被 provider 回報認證失敗
- **THEN** 使用者收到「平台模型設定有誤」的訊息，日誌記錄失敗原因但不包含憑證內容

#### Scenario: provider 錯誤內容夾帶 Key
- **WHEN** provider 的錯誤回應內容中包含所用的 API Key
- **THEN** 平台日誌與使用者訊息中該 Key 被遮罩

#### Scenario: 生圖錯誤不洩漏 Key
- **WHEN** 生圖請求失敗，且 provider 的錯誤內容包含所用的 OpenAI Key
- **THEN** 生圖工具的結果與平台日誌中該 Key 被遮罩

### Requirement: 暫時性錯誤重試
模型呼叫遇到暫時性錯誤（速率限制、服務過載、伺服器錯誤、連線中斷）時，平台 SHALL 以退避方式重試有限次數；provider 提供建議等待時間時 MUST 遵守。重試用盡後 MUST 回報模型服務暫時無法使用。非暫時性錯誤（例如請求格式錯誤、認證失敗）MUST NOT 重試。

#### Scenario: 速率限制後成功
- **WHEN** 第一次模型呼叫回報速率限制，第二次成功
- **THEN** 執行正常完成，使用者只收到最終回覆

#### Scenario: 持續過載
- **WHEN** 模型呼叫在所有重試中都回報服務過載
- **THEN** 使用者收到「模型服務暫時無法使用，請稍後再試」，該次執行結束

#### Scenario: 認證失敗不重試
- **WHEN** 模型呼叫回報認證失敗
- **THEN** 平台不重試，直接回報平台模型設定有誤

### Requirement: 模型拒答
模型以拒答（refusal）結束回應時，平台 SHALL 停止該次執行，回覆使用者「模型拒絕處理此請求」，MUST NOT 執行該回應中的任何工具呼叫。

#### Scenario: 拒答
- **WHEN** 模型回應的結束原因為拒答
- **THEN** 使用者收到拒答說明，該回應中的工具呼叫都不會執行

### Requirement: OpenAI provider
平台 SHALL 支援以 OpenAI API 呼叫 OpenAI 模型，且行為與 Claude 模型一致：同一個 tool loop、同一組 Agent 工具（含 bash、檔案編輯、排程與連接器工具）、串流回應、暫時性錯誤重試與每次呼叫的計量。平台 MUST NOT 依賴 provider 端保存的對話狀態，每次呼叫都送出完整對話。

#### Scenario: OpenAI 模型使用工具
- **WHEN** 使用 `gpt-6.1-sol` 的 Agent 被要求讀取工作目錄中的檔案並總結
- **THEN** 模型透過檔案編輯工具讀取檔案，平台執行工具並回填結果，使用者收到總結

#### Scenario: OpenAI 模型同一輪多個工具呼叫
- **WHEN** OpenAI 模型在同一個回應中要求兩個工具呼叫
- **THEN** 平台執行兩個工具，並在下一次呼叫中一次回填兩個結果

#### Scenario: OpenAI 速率限制
- **WHEN** OpenAI 回報速率限制並提供建議等待時間，下一次重試成功
- **THEN** 平台等待後重試，使用者只收到最終回覆

#### Scenario: OpenAI 拒答
- **WHEN** OpenAI 模型的回應是拒答
- **THEN** 平台停止該次執行並回覆「模型拒絕處理此請求」，不執行該回應中的工具呼叫

#### Scenario: OpenAI 回應被截斷
- **WHEN** OpenAI 回應因達到輸出長度上限而不完整
- **THEN** 平台依「回應被長度上限截斷」處理，不執行不完整的工具呼叫

### Requirement: 更換模型家族後延續對話
Agent 的模型在 Claude 與 OpenAI 家族之間更換後，平台 SHALL 讓既有對話繼續：先前回合的文字、工具呼叫、工具結果與使用者傳送的圖片 MUST 保留給新模型（圖片轉成新 provider 的格式），只屬於前一個家族、新模型無法使用的內容（例如推理過程的簽章或加密內容）MUST 被略去而不導致呼叫失敗。新模型不支援圖片輸入時，先前的圖片 MUST 以文字佔位取代而不導致呼叫失敗。對話已被壓縮時，摘要 MUST 以文字保留在對話開頭，新模型照常讀取；被摘要涵蓋的訊息（含其中的圖片）不再送出。

#### Scenario: 從 Claude 換到 OpenAI
- **WHEN** 一個對話先由 `claude-sonnet-5-5` 回覆並使用過工具，之後 Agent 改為 `gpt-6.1-terra`，使用者在同一對話追問
- **THEN** OpenAI 模型看得到先前的問答與工具結果並正常回覆

#### Scenario: 換家族後追問先前的圖片
- **WHEN** 使用者在 `claude-sonnet-5-5` 的對話中傳過一張圖片，之後 Agent 改為 `gpt-6.1-terra`，使用者追問該圖片
- **THEN** OpenAI 模型的請求包含該圖片，並能回答關於圖片的問題

#### Scenario: 已壓縮的對話換到 OpenAI
- **WHEN** 一個由 `claude-sonnet-5` 回覆的對話已被壓縮，之後 Agent 改為 `gpt-6.1-terra`，使用者在同一對話追問摘要涵蓋的內容
- **THEN** OpenAI 模型的請求以文字包含摘要內容，呼叫成功且模型能依摘要回答

#### Scenario: 圖片已被摘要涵蓋
- **WHEN** 使用者傳過的一張圖片所在的訊息已被摘要涵蓋
- **THEN** 之後的請求不再包含該圖片，只包含摘要對它的描述；使用者需要時可重新傳送圖片

### Requirement: 模型能力：圖片輸入
模型目錄 SHALL 為每個模型標示是否支援圖片輸入，平台 MUST 依此決定是否把圖片送進該模型。目錄中目前的 Claude 與 OpenAI 模型都標示為支援。圖片 MUST 以各 provider 原生的格式送出：Anthropic API 與 Bedrock 為 Messages API 的 base64 圖片區塊，OpenAI 為 Responses API 使用者訊息中的圖片輸入（data URL）。

#### Scenario: Bedrock 上的 Claude 看圖
- **WHEN** 平台以 Bedrock 憑證服務的 `claude-sonnet-5` Agent 收到一張 PNG
- **THEN** 送往 Bedrock 的請求在該則使用者訊息中包含 `image/png` 的 base64 圖片區塊，呼叫成功

#### Scenario: 租戶 BYOK 的 OpenAI 模型看圖
- **WHEN** 使用租戶 OpenAI Key 的 `gpt-6.1-sol` Agent 收到一張 JPEG
- **THEN** 送往 OpenAI 的請求在該則使用者訊息中包含該圖片的 `image/jpeg` data URL，模型能描述圖片

#### Scenario: provider 仍拒絕圖片
- **WHEN** 目錄標示支援圖片，但 provider 因圖片回報無效請求錯誤
- **THEN** 平台依既有規則回報失敗，不無限重試，且該次失敗不刪除或修改已保存的歷史

### Requirement: 平台指定模型與 effort
平台設定 SHALL 指定唯一的平台模型（平台統一的模型名稱）與平台 effort。平台模型 MUST 在模型目錄中、屬於平台 provider 服務的模型家族，且平台 provider 有它的模型識別碼與單價；任何一項不符時平台 MUST 拒絕啟動，並指出原因。使用平台憑證的執行 MUST 一律以平台模型與平台 effort 呼叫模型。

#### Scenario: 設定平台模型
- **WHEN** 平台設定 provider 為 Bedrock、平台模型為 `claude-sonnet-5`、平台 effort 為 `medium`，並設定該模型的單價
- **THEN** 平台正常啟動，所有使用平台憑證的模型呼叫都以 `claude-sonnet-5` 與 effort `medium` 送往 Bedrock

#### Scenario: 平台模型不在目錄中
- **WHEN** 平台設定的平台模型是模型目錄中沒有的名稱
- **THEN** 平台拒絕啟動，並指出平台模型不可用

#### Scenario: 平台模型不屬於平台 provider 的家族
- **WHEN** 平台 provider 為 Anthropic API，平台模型設為 `gpt-6.1-sol`
- **THEN** 平台拒絕啟動，並指出平台模型與 provider 不符

#### Scenario: 平台模型沒有單價
- **WHEN** 平台設定了平台模型，但沒有設定它的單價
- **THEN** 平台拒絕啟動，並指出缺少平台模型的單價

#### Scenario: Agent 設定被忽略
- **WHEN** 租戶沒有 Anthropic Key，Agent 存的模型為 `claude-opus-5-5`、effort 為 `max`，平台模型為 `claude-sonnet-5`、平台 effort 為 `medium`
- **THEN** 該 Agent 的模型呼叫使用 `claude-sonnet-5` 與 effort `medium`，用量紀錄的模型為 `claude-sonnet-5`
