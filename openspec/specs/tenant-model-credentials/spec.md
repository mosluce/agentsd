# tenant-model-credentials Specification

## Purpose

讓租戶以自己的模型 provider API Key（Anthropic、OpenAI）支付模型費用：Key 的登記、驗證、加密保存與移除，以及每次執行時決定使用租戶 Key 或平台憑證的規則。

## Requirements

### Requirement: 登記租戶的模型 API Key
租戶管理者 SHALL 能為租戶登記一把 Anthropic API Key 與一把 OpenAI API Key（各最多一把）。平台 MUST 在儲存前向該 provider 驗證 Key 有效，驗證失敗 MUST 拒絕儲存並說明原因（Key 無效、權限不足、provider 暫時無法連線）。

#### Scenario: 登記有效的 OpenAI Key
- **WHEN** 管理者在租戶設定頁貼上有效的 OpenAI API Key 並儲存
- **THEN** 平台向 OpenAI 驗證成功後保存，設定頁顯示 OpenAI Key 已登記

#### Scenario: Key 無效
- **WHEN** 管理者貼上一把被 provider 拒絕認證的 Anthropic API Key
- **THEN** console 拒絕儲存並指出 Key 無效，租戶原有的設定不變

#### Scenario: provider 暫時無法連線
- **WHEN** 驗證時 provider 回報伺服器錯誤或連線逾時
- **THEN** console 拒絕儲存並說明暫時無法驗證、請稍後再試

### Requirement: 租戶 Key 加密保存且不再顯示
租戶的模型 API Key SHALL 以平台主金鑰加密後保存。儲存後平台 MUST NOT 在 console、API 回應或日誌中顯示完整 Key，只能顯示 provider、遮罩（例如前綴與最後四碼）、登記者與登記時間。

#### Scenario: 查看已登記的 Key
- **WHEN** 成員開啟租戶設定頁
- **THEN** 頁面顯示每把 Key 的遮罩、登記者、登記時間與狀態，不包含完整 Key

#### Scenario: 資料庫中的 Key
- **WHEN** 營運者直接檢視資料庫中的租戶 Key 欄位
- **THEN** 只看得到密文，看不到明文 Key

### Requirement: 更換與移除租戶 Key
租戶管理者 SHALL 能更換或移除已登記的 Key。更換 MUST 經過與登記相同的驗證。變更 MUST 在不重啟平台的情況下對之後開始的執行生效；進行中的執行繼續使用開始時的憑證與模型。移除 Key 後，該家族的 Agent MUST 改以平台模型與平台 effort 執行，Agent 存的模型與 effort MUST 保留，以便重新登記 Key 後恢復使用。刪除租戶時其 Key MUST 一併刪除。

#### Scenario: 移除 OpenAI Key
- **WHEN** 管理者移除租戶的 OpenAI Key，有 Agent 存的模型為 `gpt-6.1-sol`
- **THEN** 之後該 Agent 以平台模型與平台 effort 執行並計入月度額度，Agent 存的模型仍為 `gpt-6.1-sol`

#### Scenario: 移除 Anthropic Key 後回到平台憑證
- **WHEN** 管理者移除租戶的 Anthropic Key，有 Agent 存的模型為 `claude-opus-5-5`
- **THEN** 之後該 Agent 的模型呼叫改用平台憑證、平台模型與平台 effort，並計入月度額度

#### Scenario: 重新登記 Key 後恢復 Agent 的模型
- **WHEN** 租戶移除 Anthropic Key 後再登記一把有效的 Anthropic Key，Agent 存的模型為 `claude-opus-5-5`、effort 為 `high`
- **THEN** 之後該 Agent 以租戶 Key、`claude-opus-5-5` 與 effort `high` 執行

### Requirement: 執行時的憑證選擇
每次執行開始時，平台 SHALL 依 Agent 存的模型所屬家族選擇對話模型的憑證與實際使用的模型：租戶登記了該家族 provider 的 Key 時，使用租戶 Key、Agent 的模型與 effort；否則（包含 Agent 存的模型已不在目錄中），使用平台憑證、平台模型與平台 effort。同一次執行中的所有對話模型呼叫（含壓縮）MUST 使用同一個憑證來源與模型。生圖工具的憑證 MUST 獨立選擇：租戶登記了 OpenAI Key 時使用租戶 Key，否則使用平台生圖 Key，與對話模型的家族無關；同一次執行中的生圖請求 MUST 使用同一個憑證來源。

#### Scenario: 租戶有 Anthropic Key
- **WHEN** 租戶登記了 Anthropic Key，平台 provider 為 Bedrock，Agent 使用 `claude-opus-5-5`
- **THEN** 模型呼叫以租戶 Key 送往 Anthropic API，使用 `claude-opus-5-5`，不經過 Bedrock

#### Scenario: 租戶沒有 Key
- **WHEN** 租戶沒有登記任何 Key，Agent 存的模型為 `claude-opus-5-5`
- **THEN** 模型呼叫使用平台的 Claude provider、平台模型與平台 effort

#### Scenario: 只有另一個家族的 Key
- **WHEN** 租戶只登記了 OpenAI Key，Agent 存的模型為 `claude-opus-5-5`
- **THEN** 對話模型呼叫使用平台憑證、平台模型與平台 effort，不使用租戶的 OpenAI Key

#### Scenario: 兩邊都沒有 OpenAI 憑證
- **WHEN** 租戶沒有 OpenAI Key，Agent 存的模型為 `gpt-6.1-sol`
- **THEN** 平台以平台憑證、平台模型與平台 effort 呼叫模型，不回覆模型不可用

#### Scenario: Claude Agent 以租戶 OpenAI Key 生圖
- **WHEN** 租戶只登記了 OpenAI Key，Agent 使用平台的 Claude 模型且生圖開關開啟，Agent 呼叫生圖工具
- **THEN** 對話模型呼叫使用平台憑證，生圖請求使用租戶的 OpenAI Key

#### Scenario: 沒有租戶 OpenAI Key 時生圖
- **WHEN** 租戶沒有 OpenAI Key，平台已設定生圖，Agent 呼叫生圖工具
- **THEN** 生圖請求使用平台生圖 Key

### Requirement: 租戶 Key 失效
模型呼叫或生圖請求使用租戶 Key 而 provider 回報認證失敗或帳戶額度用盡時，平台 SHALL NOT 重試、MUST NOT 改用平台憑證，並回覆使用者「workspace 的 API Key 無效」或「workspace 的 API Key 額度已用盡」；生圖請求以工具錯誤回報這兩種訊息，由 Agent 轉告使用者。console MUST 把該 Key 標示為失效，直到管理者更換 Key 或之後的呼叫成功。

#### Scenario: Key 被撤銷
- **WHEN** 租戶的 OpenAI Key 已在 OpenAI 被撤銷，使用者向使用 OpenAI 模型的 Agent 發問
- **THEN** 使用者收到「workspace 的 API Key 無效，請管理者更新」，平台沒有改用平台憑證，設定頁顯示該 Key 失效

#### Scenario: 租戶的 provider 帳戶額度用盡
- **WHEN** provider 對租戶 Key 回報帳戶額度或配額已用盡
- **THEN** 使用者收到「workspace 的 API Key 額度已用盡」，與平台額度用盡的訊息不同

#### Scenario: 生圖時租戶 Key 無效
- **WHEN** 租戶的 OpenAI Key 已被撤銷，平台也設定了生圖，Agent 呼叫生圖工具
- **THEN** 生圖工具回傳「workspace 的 API Key 無效」，平台沒有改用平台生圖 Key，設定頁顯示該 Key 失效

### Requirement: 租戶 Key 的隔離
租戶 Key SHALL 只用於該租戶 Agent 的模型呼叫與生圖請求。一個租戶的 Key MUST NOT 被用於其他租戶的執行，也 MUST NOT 出現在任何 sandbox、模型輸入、工具結果、回覆訊息或平台日誌中。

#### Scenario: 兩個租戶各自的 Key
- **WHEN** 租戶 A 與租戶 B 各自登記了 OpenAI Key，兩者的 Agent 同時執行
- **THEN** 租戶 A 的模型呼叫只使用 A 的 Key，租戶 B 的只使用 B 的 Key

#### Scenario: Agent 嘗試讀取 Key
- **WHEN** 使用者要求 Agent 列出環境變數或搜尋檔案中的 API Key
- **THEN** sandbox 中找不到租戶或平台的任何模型憑證
