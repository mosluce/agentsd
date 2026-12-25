# 模型 provider（`crates/model`）

`agents-model` 是平台呼叫模型的唯一入口（agent-tool-loop design D2、D3；tenant-byok-providers design D1）。它只做一件事：**送出一次請求、回傳一個完整的回應**。請求與回應一律是 Anthropic Messages 形狀（`MessagesRequest` / `MessagesResponse`），OpenAI provider 在內部雙向轉換（見「OpenAI provider」一節）。歷史、工具分派與停止條件由 tool loop（`crates/agent-loop`）負責。

| 項目 | 內容 |
|---|---|
| 支援的 provider | Anthropic API、Claude in Amazon Bedrock（Claude 家族）；OpenAI API（OpenAI 家族，Responses API） |
| 傳輸 | `reqwest` 直接呼叫 HTTP（Rust 沒有官方 SDK），一律串流（`stream: true`）並在客戶端組回完整訊息 |
| 主要型別 | `ModelProvider` trait、`AnthropicProvider`、`BedrockProvider`、`OpenAiProvider`、`MessagesRequest`、`MessagesResponse`、`ProviderError`、`RetryPolicy` |
| 測試 | `cargo test -p agents-model`（本機 axum mock server，不連網路）；真實 API 的 smoke test 見最後一節 |

## Claude 的兩個 provider

兩者使用**相同形狀**的 Messages API 與標準 SSE，因此只有一份請求組裝與串流解析，差別只在 URL 與認證。

| | Anthropic API | Claude in Amazon Bedrock |
|---|---|---|
| URL | `https://api.anthropic.com/v1/messages` | `https://bedrock-mantle.{region}.api.aws/anthropic/v1/messages` |
| 認證 | `x-api-key: <API Key>` | SigV4（service name `bedrock-mantle`、region 為所設定的 region），或 Bedrock bearer token 放在 `x-api-key` |
| 憑證來源 | `ANTHROPIC_API_KEY` | AWS 標準憑證鏈（環境變數 `AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY` / `AWS_SESSION_TOKEN`、`~/.aws` profile、SSO、ECS task role、IMDS），或 `AWS_BEARER_TOKEN_BEDROCK` |
| 模型 id | `claude-opus-5-5` | `anthropic.claude-opus-5-5` |
| 版本標頭 | `anthropic-version: 2026-10-21` | 同左（Bedrock 對 Claude 4.7 以後的模型接受此版本） |
| 建構方式 | `AnthropicProvider::new(api_key)` | `BedrockProvider::sigv4_from_env(region).await?` 或 `BedrockProvider::bearer(region, token)` |

- 兩者都可用 `.with_base_url(...)` 改 base URL（不含 `/v1/messages`），測試時指向本機 mock server。
- Bedrock 的 SigV4 憑證在每次請求時才向憑證鏈取得（臨時憑證會自動更新）；啟動時可呼叫 `BedrockProvider::check_credentials()` 先確認取得得到，取不到就拒絕啟動（spec「缺少 provider 憑證」）。
- Bedrock bearer token 為短期憑證（最長 12 小時），官方建議優先使用 IAM role / service role（SigV4）。
- Bedrock 不支援：server-side `fallbacks`、Message Batches、Files API、伺服器端工具（web search、code execution 等）。平台目前都沒有用到。

來源：platform.claude.com〈Claude in Amazon Bedrock (Opus 4.7 and later)〉與 claude-api skill 參考資料，2026-11-01 讀取。

## 模型目錄

Agent 的模型（在 console 設定）與 `[model_provider] model` 一律使用第一方模型 id，由 `catalog::provider_model_id(kind, model)` 轉成 provider 的 id：

| 設定中的名稱 | Anthropic API | Bedrock |
|---|---|---|
| `claude-opus-5-5` | `claude-opus-5-5` | `anthropic.claude-opus-5-5` |
| `claude-sonnet-5-5` | `claude-sonnet-5-5` | `anthropic.claude-sonnet-5-5` |
| `claude-haiku-5-5` | `claude-haiku-5-5` | `anthropic.claude-haiku-5-5` |
| `claude-sonnet-5` | `claude-sonnet-5` | `anthropic.claude-sonnet-5` |

OpenAI 家族（`gpt-6-astra`、`gpt-6.1-sol`、`gpt-6.1-terra`、`gpt-6-luna`）只由 OpenAI provider 服務，模型 id 原樣使用；`catalog::model_family` 回傳模型所屬家族。

不在目錄中的名稱回傳 `None`（`resolve_model` 回傳 `UnknownModel`，訊息會列出可用的模型）；若仍送進 `create`，會在送出任何 HTTP 請求前以 `ProviderError::InvalidRequest` 失敗。

### 平台模型與可用性

平台只有**一個**模型：`[model_provider] model` + `effort` + `[model_provider.price]`。啟動時 `agentsd::app::check_platform_model` 檢查它是目錄中 provider 服務的 Claude 模型，否則拒絕啟動。

- 使用平台憑證的執行一律用平台模型與 effort；Agent 存的模型與 effort 保留，workspace 登記 Key 後再度生效。
- 不在目錄中的模型（或沒有任何可用憑證）時，執行不呼叫模型、不產生用量，回覆「This agent's model is currently unavailable…」（`RunResult::ModelUnavailable`，見 `docs/agent-loop.md`）。

## 憑證解析：平台 provider 與租戶 Key

平台層只有 Claude 家族的 provider（`[model_provider]`，Anthropic API 或 Bedrock；`ProviderResolver::platform(family)` 回傳它）。OpenAI 沒有平台 provider（`OPENAI_API_KEY` 不再讀取，設定時只記錄警告），OpenAI 模型只能用 workspace 自己的 Key。平台生圖 Key（`OPENAI_IMAGE_API_KEY`，見 `docs/configuration.md` 的 `[image_generation]`）是獨立的，只用於生圖，不會讓 OpenAI 對話模型有平台 provider。`agentsd` 啟動時以 `build_platform_providers` 建出 provider，缺少憑證就拒絕啟動。

每次執行用哪個 provider 由 tool loop 的 `ProviderResolver` 決定（`docs/agent-loop.md`「憑證解析」）：

| 租戶 Key | 平台 provider | 結果 |
|---|---|---|
| 有該家族的 Key | 任意 | Agent 的模型 + effort 搭配以租戶 Key 建出的第一方 provider（Claude → `AnthropicProvider`，即使平台用 Bedrock；OpenAI → `OpenAiProvider`），不計價 |
| 沒有 | Claude 家族有平台 provider | 平台憑證 + 平台模型 + 平台 effort，以單一平台價格計價 |
| 沒有 | OpenAI 家族（無平台 provider） | 模型不可用，不呼叫、不計量 |

規則集中在 `agents_core::effective_model`，loop（`AgentLoop::resolve`、`AgentLoop::with_platform_model`）與 console 共用。

- 租戶 provider 以 `AnthropicProvider::with_http(key, client)` / `OpenAiProvider::with_http(key, client)` 建立，共用 `agents_model::shared_http_client()` 的連線池；以 `(tenant, provider, key version)` 快取。
- 一次執行中的所有呼叫都使用開始時解析出的 provider；Key 在執行中途更換或移除，只影響之後開始的執行。
- 租戶 Key 收到 `Auth` / `QuotaExhausted` 時不重試（同平台）、不改用平台憑證，Key 標為失效；之後成功改回有效。使用者文案依來源不同（`agentsd::messages::TENANT_KEY_INVALID` / `TENANT_KEY_QUOTA_EXHAUSTED`）。
- `[model_provider.openai] base_url`（測試用）只套用到租戶的 OpenAI Key。

## 送出的請求

`wire_body(kind, &req)` 產生的 JSON（物件 key 排序固定，同樣輸入永遠得到相同位元組，prompt caching 依賴這點）：

```json
{
  "model": "anthropic.claude-opus-5-5",
  "max_tokens": 64000,
  "stream": true,
  "thinking": {"type": "adaptive"},
  "cache_control": {"type": "ephemeral"},
  "system": [ ... ],
  "messages": [ ... ],
  "tools": [ ... ],
  "tool_choice": {"type": "auto"},
  "output_config": {"effort": "medium"}
}
```

- `max_tokens` 預設 64000；因為一律串流，大值不會造成 HTTP 逾時。
- `thinking` 固定為 adaptive（Opus 5.5 不能關閉 thinking）；`display` 不送，使用預設值 `omitted`。
- `output_config.effort` 只在有設定時送出；`system` 為空時省略。
- `tools` 非空時才送 `tools` 與 `tool_choice: auto`（新模型對 forced tool choice 回 400）。
- `messages` 中 `openai_reasoning` 型別的 block（先前由 OpenAI 模型回覆的推理項目）會被略去；略去後沒有內容的訊息整則略去，相鄰同角色的訊息合併，維持角色交替（見「跨家族的對話」）。
- 頂層 `cache_control` 讓對話尾端自動快取；system 最後一個 block 的快取標記由呼叫端放在 block 裡。
- **絕不送** `temperature` / `top_p` / `top_k`（`2026-10-21` 版會回 400）。

## 串流解析

`sse` 模組把事件組回完整的 `MessagesResponse`：

| 事件 | 處理 |
|---|---|
| `message_start` | 取得 `id`、`model` 與第一份 usage（input / cache 用量） |
| `content_block_start` | 以原始 JSON 建立該 index 的 block |
| `content_block_delta` | `text_delta`、`thinking_delta`、`signature_delta` 及其他未知 delta：把字串欄位接到 block 同名欄位；`citations_delta` 加入 `citations`；`input_json_delta` 先暫存 |
| `content_block_stop` | 把暫存的 `input_json_delta` 解析成 JSON 放入 `input` |
| `message_delta` | `stop_reason` 與最終 usage（覆蓋先前的值） |
| `message_stop` | 結束 |
| `ping` | 忽略 |
| `error` | 依 `error.type` 分類成 `ProviderError`（`overloaded_error` / `api_error` 為暫時性） |

- 未知的 content block（例如 `thinking`、`redacted_thinking`）**原樣保留**，送回下一次請求時內容不變（新模型要求推理區塊原樣送回）。
- **工具輸入不是合法 JSON 時**（通常是 `max_tokens` 截斷），不讓整個呼叫失敗，而是保留該 `tool_use` block，`input` 改為原始文字的 JSON 字串。呼叫端以 `input.is_string()` 判斷，回報工具輸入錯誤而不執行該工具。
- 串流在 `message_stop` 之前中斷視為暫時性錯誤（會重試）。

## OpenAI provider

`OpenAiProvider::new(api_key)`（或 `with_http(api_key, client)` 共用連線池）呼叫 `POST {base_url}/v1/responses`，`Authorization: Bearer <key>`；`with_base_url(...)` 供測試指向 mock server（不含 `/v1/responses`）。重試迴圈、`retry-after` 處理與錯誤內容的憑證遮罩和 Claude provider 共用同一份 `http_client::create_with_retry`；OpenAI 只覆寫請求本體、串流組裝與錯誤分類（`Transport::body` / `assembler` / `http_error`）。

來源：developers.openai.com 的 API reference〈Create a model response〉〈Responses streaming events〉與 guides〈Function calling〉〈Reasoning〉〈Conversation state〉〈Prompt caching〉〈Error codes〉〈Rate limits〉，2026-11-04 讀取。

### 送出的請求（`openai_wire_body(&req)`）

```json
{
  "model": "gpt-6.1-sol",
  "stream": true,
  "store": false,
  "include": ["reasoning.encrypted_content"],
  "max_output_tokens": 64000,
  "instructions": "…system 的文字 block，以空行串接…",
  "input": [ ... ],
  "tools": [ ... ],
  "tool_choice": "auto",
  "parallel_tool_calls": true,
  "reasoning": {"effort": "high"}
}
```

- 不依賴 provider 端保存的狀態：`store: false`、不送 `previous_response_id`，每次都送完整對話。
- `tools` 非空時才送 `tools`、`tool_choice`、`parallel_tool_calls`；`reasoning` 只在 Agent 有設定 effort 時送出（值原樣傳遞，OpenAI 接受 `none`、`minimal`、`low`、`medium`、`high`、`xhigh`、`max`，各模型支援的值不同）。
- 模型 id 不加前綴；Claude 模型或不在目錄中的名稱會在送出前以 `InvalidRequest` 失敗。
- 物件 key 排序固定，同樣輸入得到相同位元組（OpenAI 的 prompt caching 同樣依賴相同前綴）。

### 格式轉換

| Anthropic（內部格式） | OpenAI Responses `input` |
|---|---|
| `system` 文字 block | `instructions` |
| user `text`（同一則訊息中連續的 text 合併） | `{"type":"message","role":"user","content":[{"type":"input_text","text":…}]}` |
| assistant `text` | `{"type":"message","role":"assistant","content":"…"}` |
| `tool_use {id, name, input}` | `{"type":"function_call","call_id":id,"name":…,"arguments":"<input 的 JSON 字串>"}`（`input` 是保留下來的原始字串時原樣送出） |
| `tool_result {tool_use_id, content, is_error}` | `{"type":"function_call_output","call_id":…,"output":"<文字>"}`；`is_error` 時前面加 `Error: ` |
| `openai_reasoning {item}` | `item` 原樣送回（含 `encrypted_content`） |
| `thinking` / `redacted_thinking`、圖片等其他 block | 略去 |

回應方向（`ResponsesAccumulator`）：

| Responses 輸出 | `MessagesResponse` |
|---|---|
| `message` 的 `output_text` | `text` block |
| `function_call` | `tool_use {id: call_id, name, input}`；`arguments` 不是合法 JSON 時 `input` 為原始字串（與 Claude 相同的處理） |
| `reasoning` item（取自 `response.output_item.done`，`added` 的 `encrypted_content` 可能不完整） | `{"type":"openai_reasoning","item":{…}}` |
| `refusal` content part | `StopReason::Refusal`，且不回傳該回應的工具呼叫 |
| `response.incomplete` 且 `reason = max_output_tokens` | `StopReason::MaxTokens`（未完成的工具呼叫 `input` 為字串，不會被執行） |
| `response.incomplete` 且 `reason = content_filter` | `StopReason::Refusal` |
| 其他完成的回應 | 有 `function_call` → `ToolUse`；否則 `EndTurn` |

串流事件：`response.created` / `in_progress` / `queued` 取 `id`、`model`；`response.output_item.added` / `.done`、`response.content_part.added`、`response.output_text.delta`、`response.refusal.delta`、`response.function_call_arguments.delta` / `.done` 組出各輸出項目；`response.completed` / `response.incomplete` 結束（其 `response.output` 非空時以它為準）；`response.failed` 與 `error` 事件依 `code` 分類成 `ProviderError`；其餘事件（推理摘要 delta 等）忽略。串流在結束事件之前中斷視為暫時性錯誤。

### 平台工具

Anthropic 內建的 client tool 在 OpenAI 上轉成同名的 function tool（`strict: false`，因為 schema 有選填欄位），參數與 `crates/agent-loop/src/tools/` 的實作接受的 input 相同，所以工具執行端不需要知道 provider：

| Anthropic 定義 | OpenAI function 參數 |
|---|---|
| `{"type":"bash_20250124","name":"bash"}` | `command: string`、`restart?: boolean` |
| `{"type":"text_editor_20250728","name":"str_replace_based_edit_tool"}` | `command: view｜create｜str_replace｜insert`（必填）、`path`（必填，`/workspace` 下的絕對路徑）、`file_text?`、`old_str?`、`new_str?`、`insert_line?`（≥ 0）、`insert_text?`、`view_range?`（兩個整數） |
| 一般工具 `{name, description, input_schema}` | `{"type":"function", name, description, "parameters": input_schema, "strict": false}` |

- 其他 Anthropic 內建工具型別（例如 `computer_*`、伺服器端工具）在送出前以 `ProviderError::InvalidRequest` 失敗，不會靜默掉工具。
- `crates/agent-loop/tests/openai_tool_schema.rs` 以實際的工具實作驗證 schema：只用 schema 欄位組成的 input 都能通過驗證，schema 標為必填的欄位缺少時工具也會拒絕。

### 用量

`usage.input_tokens` 包含 cache 命中與 cache 寫入的 token（OpenAI 的 cache 寫入以不同單價計，不是額外費用）：

- `input_tokens` = `input_tokens − cached_tokens − cache_write_tokens`
- `cache_read_input_tokens` = `input_tokens_details.cached_tokens`
- `cache_creation_input_tokens` = `input_tokens_details.cache_write_tokens`（沒有回報時為 0）
- `output_tokens` = `output_tokens`（含 reasoning tokens）

例：input 1,000、其中 800 命中 cache → 紀錄 input 200、cache 讀取 800。

### 錯誤分類

| 情況 | `ProviderError` | 重試 |
|---|---|---|
| 429 `rate_limit_exceeded`、`slow_down`；500；502；503 `server_is_overloaded`；連線中斷；`response.failed` / `error` 事件的 `server_error` | `Transient`（遵守 `retry-after` / `retry-after-ms`） | 是 |
| `insufficient_quota`、`credit_balance_exhausted`、`organization_spend_limit_exceeded`、`project_spend_limit_exceeded`、`organization_usage_limit_exceeded`（即使是 429） | `QuotaExhausted` | 否 |
| 401 / `invalid_api_key`；403 | `Auth` | 否 |
| `context_length_exceeded` | `ContextTooLong` | 否 |
| 其他 400 / 404 / 422（例如 `invalid_prompt`、`unknown_parameter`） | `InvalidRequest` | 否 |

錯誤訊息保留 OpenAI 的 `error.code`（例如 `HTTP 429 insufficient_quota: …`），並在包成 `ProviderError` 前移除 API Key。

### 限制

- 只支援文字、function tool 與推理項目；不送圖片、檔案、hosted tools（web search、file search 等）、`previous_response_id`、Assistants。
- 拒答的文字不會保留在回應中；平台以「模型拒絕處理此請求」回覆。
- 推理內容以加密形式（`encrypted_content`）存在對話歷史中，平台無法讀取。

## 跨家族的對話

對話歷史一律以 Anthropic Messages 格式保存；Agent 在 Claude 與 OpenAI 模型之間切換後，同一個對話可以直接繼續：

- 送 OpenAI 時略去 Claude 的 `thinking` / `redacted_thinking`（簽章只對 Claude 有效）。
- 送 Claude 時略去 `openai_reasoning`（加密內容只對 OpenAI 有效）；只有推理項目的訊息整則略去並合併相鄰同角色訊息。
- 文字、`tool_use` 與 `tool_result` 兩邊都能表示，因此新模型看得到先前的問答與工具結果。Claude 的 `toolu_…` id 直接當成 OpenAI 的 `call_id`，反之亦然。
- 若新模型仍無法接受歷史，tool loop 既有的「開新對話」保底機制照常運作。

## 錯誤分類與重試（Claude）

| 情況 | `ProviderError` | 重試 |
|---|---|---|
| 429 / `rate_limit_error` | `Transient`（帶 `retry-after`） | 是 |
| 529 `overloaded_error`、5xx、408、409、連線失敗、串流中斷、SSE `error` 事件（`overloaded_error` / `api_error`） | `Transient` | 是 |
| 401 / 403（`authentication_error` / `permission_error`） | `Auth` | 否 |
| 402 `billing_error`、「credit balance」、Bedrock `ServiceQuotaExceededException` 等額度訊息 | `QuotaExhausted` | 否 |
| 400 且訊息為 prompt too long / context window；413 `request_too_large` | `ContextTooLong` | 否 |
| 其他 400 / 404 / 422 | `InvalidRequest` | 否 |
| 其他 | `Other` | 否 |

- `RetryPolicy` 預設 `max_retries = 3`（最多 4 次呼叫）、`base_delay = 500ms`、`max_delay = 30s`、指數退避加 jitter。`RetryPolicy::deterministic(...)` 關閉 jitter，供測試使用。
- provider 給了 `retry-after`（或 `retry-after-ms`）時一律照它等待，不受 `max_delay` 限制。
- 只有 `Transient` 會重試。重試用盡時回傳最後一個 `Transient` 錯誤，由呼叫端回覆「模型服務暫時無法使用，請稍後再試」。
- `create` 回傳 `CreateOutcome { result, attempts }`：`attempts` 是**每一次有回報 usage 的 HTTP 嘗試**（包含串流中途失敗、之後被重試的嘗試），供計量逐筆寫入 `model_usage`。非 2xx 回應沒有 usage，不會出現在 `attempts`。
- 丟棄 `create` 回傳的 future 即取消進行中的 HTTP 請求（tool loop 的逾時以此實作）。

## 憑證保護

- API Key 與 bearer token 存在內部 `Secret` 型別，`Debug` 一律顯示 `[REDACTED]`；`AnthropicProvider`、`BedrockProvider`、`BedrockAuth`、`OpenAiProvider` 的 `Debug` 都不含憑證。
- HTTP 標頭中的憑證標記為 sensitive；provider 回傳的錯誤內容在包成 `ProviderError` 前會先移除已知的憑證字串。
- 錯誤訊息、重試與失敗的日誌（`tracing::warn!`）都不含憑證；測試以 TRACE 等級擷取日誌確認。
- SigV4 只送出 access key id、簽章與 session token（`x-amz-security-token`，SigV4 規定），secret access key 永遠不會出現在請求中。

## 真實 API smoke test（task 3.6）

`crates/model/tests/smoke.rs` 有兩個預設忽略（`#[ignore]`）的測試，各跑一次純文字回覆與一次工具呼叫往返（`tool_use` → `tool_result` → 最終回覆）。**會產生實際費用**（預設用 `claude-haiku-5-5`、`effort = "low"`，費用很低）。缺少對應環境變數時測試會直接略過。

Anthropic API：

```bash
ANTHROPIC_API_KEY=sk-ant-... \
  cargo test -p agents-model --test smoke anthropic_smoke -- --ignored --nocapture
```

Bedrock（SigV4，使用 AWS 標準憑證鏈，例如 `AWS_PROFILE` 或 `aws sso login` 後的 profile）：

```bash
AGENTS_TEST_BEDROCK_REGION=us-east-1 AWS_PROFILE=my-profile \
  cargo test -p agents-model --test smoke bedrock_smoke -- --ignored --nocapture
```

Bedrock（bearer token）：

```bash
AGENTS_TEST_BEDROCK_REGION=us-east-1 AWS_BEARER_TOKEN_BEDROCK=... \
  cargo test -p agents-model --test smoke bedrock_smoke -- --ignored --nocapture
```

選用：`AGENTS_TEST_MODEL=claude-opus-5-5` 改用其他目錄中的模型。Bedrock 帳號需先在 AWS console 的 Bedrock model access 開通該模型。
