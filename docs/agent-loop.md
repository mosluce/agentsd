# Agent tool loop

平台自建的 agent loop（`crates/agent-loop`），取代原本在 container 內執行的 Claude Code / Codex CLI。設計見 `openspec/changes/agent-tool-loop/design.md`（D1、D4–D7）。

模型呼叫在平台進程中進行；container 只用來執行 sandbox 工具（`docker exec`），裡面沒有任何模型憑證或平台祕密。

## 一次執行的流程

```
AgentLoop::run(RunInput)
  ├─ 憑證解析（ProviderResolver，每次執行一次）：租戶 Key → 平台該家族的 provider → 無
  ├─ 模型可用性：不在模型目錄、或沒有可用憑證（例如 OpenAI 模型但 workspace 沒有 OpenAI Key）→ ModelUnavailable（不呼叫模型、不寫入對話、不產生用量）
  ├─ 建立 ToolRegistry（本次執行可用的工具；名稱重複 → Internal 錯誤，不呼叫模型）
  ├─ 取得對話（Continue：沿用該 key 的有效對話；New：舊的標記 superseded 後開新對話，排程用）
  ├─ 讀出完整歷史；若最後一則 assistant 訊息有 tool_use 卻沒有結果 → 附加「執行中斷」tool_result
  ├─ 附加 user 訊息（動態資訊：時間、使用者名稱放在這裡）
  └─ loop：
       ├─ 達到 max_model_calls → StepLimit
       ├─ 平台憑證：BudgetGuard::allows 回 false（租戶本月額度已用完）→ QuotaExhausted{text}，不再呼叫模型
       ├─ MessagesRequest（model / effort 取自 Agent，tools 依名稱排序，system，完整歷史或「壓縮摘要 + 其後的訊息」；Claude provider 另帶 context editing）
       ├─ 解析出的 provider.create → 每個 attempt 各寫一筆 model_usage（含憑證來源），平台憑證的成本以 BudgetGuard::recorded 回報
       ├─ 租戶 Key：Auth / QuotaExhausted → Key 標為 invalid；之後成功 → 改回 valid
       ├─ 附加 assistant 回應（原始 content blocks，含 thinking，原樣保存）
       └─ 依 stop_reason：
            end_turn / stop_sequence → Reply（沒有文字 → EmptyReply）
            tool_use   → 執行全部工具，所有 tool_result 放在同一則 user 訊息，繼續
            pause_turn → 直接再送一次
            max_tokens → Reply{incomplete: true}，不執行工具
            refusal    → Refused，不執行工具
```

結束時（含逾時、取消、錯誤）一律呼叫 `LazySandbox::stop()` 移除 container。純對話不會啟動 container。成功的長對話在回傳前於背景啟動壓縮（見「長對話壓縮」），不等它完成；較小的對話則排定閒置壓縮，在快取過期前於背景執行。

## 工具分派

- `ToolRegistry` 每次執行由 `Vec<Arc<dyn Tool>>` 建立，只包含 sandbox 工具、該 Agent 啟用的連接器工具，以及符合條件時的排程工具（見下節）。清單由 `AgentRunner::tools_for(agent, RunKind)` 決定。
- 模型呼叫不在清單中的工具 → 回填 `tool not found: <name>`（`is_error: true`），不執行任何東西。名稱是平台已退役的工具（`registry.rs` 的 `RETIRED_TOOLS`，目前只有 `skill_propose → skill_write`）時，訊息後面再加上退役說明：替代工具在本次 registry 中時指示改用它（`… This tool was retired: skills are no longer proposed or approved; use skill_write, which applies the change immediately.`），不在時說明本次對話無法做這件事（`… you cannot change skills in this conversation.`）（line-group-skill-edit-mode D5）。其他名稱的訊息不變。退役工具時在表中加一筆；agentsd 的測試會檢查每個 replacement 都是 agentsd 實際提供的工具。
- `input` 不是 JSON object → 回填參數錯誤，不呼叫工具。
- 同一回應中的 sandbox 工具依 block 順序**逐一**執行（同一個 container）；平台端工具（如 Drive）**平行**執行。
- 結果依 block 順序回填。工具自己會截斷輸出；loop 另外以 `tool_result_max_bytes` 再截斷一次作為保險，並註明 `[truncated: ...]`。
- `ToolFatal::Sandbox`（container 無法啟動）→ 該輪所有未完成的呼叫回填錯誤後結束執行，結果為 `SandboxUnavailable`。

## 排程工具

由通道訊息觸發的執行（`RunKind::Chat`）會多三個平台端工具（`crates/agentsd/src/schedule_tools.rs`，agent-schedules design D4），全部經 `agents_scheduler::ScheduleService`，與 `/schedule`、console 共用同一套驗證：

| 工具 | 作用 | 是否需要核准 |
|---|---|---|
| `schedule_list` | 列出該 Agent 自己的排程（id、cron、時區、狀態、下一次執行時間、送達位置、prompt 摘要、最近一次結果與送達失敗）與待核准提案 | 唯讀 |
| `schedule_pause` | 參數 `schedule_id`；立即暫停該 Agent 的一個排程 | 不需要 |
| `schedule_propose` | 參數 `kind`（`create` / `update` / `delete` / `resume`）、`schedule_id`、`cron`、`timezone`（`create` 預設 `UTC`）、`prompt`、`delivery`（`channel` / `direct_message`）、`channel_id`（預設為目前的 channel）；建立待核准提案 | 需要 workspace 管理者核准（Discord thread 的按鈕或 console），24 小時內未處理即過期 |

限制：

- **提案人與 origin 由平台填入**：`ChatOrigin` 取自觸發這次執行的訊息（作者的 Discord user id、channel、thread），不是工具參數；輸入 schema 為 `additionalProperties: false`，模型多給 `requester`、`user_id` 等欄位會得到參數錯誤。`delivery: "direct_message"` 的收件人一律是提案人，不能指定其他人。
- **只看得到自己的排程**：Agent 取自 `ToolContext::agent`（該次執行所屬的 Agent）；其他 Agent 或其他租戶的排程 id 一律回 `schedule not found`。
- **不能立即觸發**：沒有「立即執行」工具；新增、修改、刪除、恢復都只能提案。
- **驗證失敗回給模型**：不合法的 cron、未知時區、間隔小於最短間隔、送達 channel 未綁定此 Agent、超過上限（每個 Agent 10 個，含待核准的 `create` 提案）、找不到排程、沒有任何變更等，都以 `is_error: true` 的工具結果回傳，不建立提案。資料庫錯誤只寫日誌，模型只看到 `internal error; try again later`。
- **提案卡片**：提案建立後呼叫 `ProposalCards::proposal_created`，由通道端在 thread 送出提案卡片（核准／拒絕按鈕）；工具回傳簡短確認（提案 id、內容摘要、需要管理者核准）。
- **不提供排程工具的情況**：排程觸發的執行（`RunKind::Scheduled`，含 `AgentRunner::run` / `run_agent` 這類沒有提問者的執行）、Agent 的 `schedule_tools_enabled`（console「讓 Agent 協助管理排程」）為關閉時。設定每次執行開始時從 store 讀取，讀取失敗時視為關閉。

## 歷史維持合法

歷史只 append，不修改。以下情況會**附加**錯誤 `tool_result`，讓下一次執行能正常接續：

| 情況 | 附加的內容 |
|---|---|
| 崩潰 / 逾時 / 取消時 tool_use 尚未有結果 | `執行中斷 (interrupted) ...`（逾時與取消當下補上，下次執行開始時也會檢查） |
| `max_tokens` 截斷的回應含 tool_use | `not executed: the response was cut off ...` |
| `refusal` 等其他停止原因含 tool_use | `not executed: the run ended ...` |

這可能造成資料庫中出現連續兩則 user 訊息；組請求時會把連續同角色的訊息合併成一個 turn（content blocks 依序串接）。合併是決定性的，不影響 prompt caching。

## 逾時與取消

- `LoopLimits::run_timeout` 包住整個 loop（所有模型呼叫與工具執行）；`AgentLoop::run_until(input, cancel)` 另外接受一個取消 future（例如平台關閉）。
- 逾時或取消時，進行中的 provider 呼叫與 exec 的 future 會被 drop（中止 HTTP 請求），然後補上中斷的 tool_result、移除 container，回傳 `TimedOut` / `Cancelled`。
- 已發生的模型呼叫都已計量。

## 憑證解析（`ProviderResolver`）

loop 不持有單一 provider，而是持有 `Arc<dyn ProviderResolver>`（`crates/agent-loop/src/resolver.rs`，tenant-byok-providers design D3）。每次執行開始時以 Agent 的租戶與模型解析**一次**，整個執行（含 context-lost 重試）都用同一個 provider 與憑證來源：

1. 模型所屬家族來自模型目錄（`agents_model::model_family`）；不在目錄 → 無。
2. 租戶登記了該家族第一方 provider 的 Key（Claude → `KeyProvider::Anthropic`、OpenAI → `KeyProvider::OpenAi`）→ 以該 Key 建出的 `AnthropicProvider` / `OpenAiProvider`，來源 `CredentialSource::Tenant`。租戶的 Claude Key 一律走 Anthropic API，平台用 Bedrock 時也一樣。
3. 否則平台 provider（只有 Claude 家族；`ProviderResolver::platform(family)`），並改用平台模型與 effort（`agents_core::effective_model`、`AgentLoop::with_platform_model`），來源 `CredentialSource::Platform`。
4. 兩者都沒有（例如 OpenAI 模型但沒有 OpenAI Key）→ 無（`ModelUnavailable`）。

實作：

- `PlatformResolver`：只有平台 provider。`AgentLoop::new(provider, …)` 等於 `AgentLoop::with_resolver(PlatformResolver::new(ProviderSet::single(provider)), …)`，既有呼叫端與測試不變。
- `TenantKeyResolver`（`agentsd` 正式使用）：以 `TenantStore::model_key` 讀 Key 的版本與狀態（不解密），快取未命中時才以 `model_key_secret` 與 `MasterKey` 解密並建 provider。租戶 provider 以 `(tenant, provider, key version)` 快取（LRU，上限 `TENANT_PROVIDER_CACHE_CAPACITY` = 256）：更換 Key 使版本遞增，下一次執行自然建新的 provider；Key 被移除後該租戶下一次解析就丟掉快取項目，`forget(tenant, provider)` / `forget_tenant(tenant)` 可立即清除（`agentsd` 在租戶刪除時呼叫）。所有租戶 provider 共用一個 `reqwest` 連線池（`agents_model::shared_http_client()`）。
- `planned_source(tenant, model)`：只回報會用哪個來源（不解密、不建 provider），給額度檢查用（`AgentRunner` 的執行前檢查、排程的 `PlatformGate`）。
- 解析時讀資料庫或解密失敗 → `RunResult::Internal`；不會 fallback 到平台憑證。

## 模型可用性（執行時檢查）

平台模型在啟動時檢查（`check_platform_model`）；Agent 的模型存在資料庫中，改為每次執行開始、解析憑證之後檢查：

- 模型必須在 `agents_model::KNOWN_MODELS` 目錄中（`provider_model_id` 有對應）；
- 租戶 Key：用 Agent 的模型與 effort；
- 平台憑證：用平台模型與 effort，並以單一平台價格計價（沒有 `[[pricing]]` 查表）；
- 沒有可用憑證 → `ModelUnavailable`。

任一不成立時結果為 `RunResult::ModelUnavailable { model }`：不呼叫模型、不開對話、不寫入任何訊息、不產生用量紀錄、不啟動 container。呼叫端回覆固定的英文訊息（`agentsd::messages::MODEL_NOT_AVAILABLE`：This agent's model is currently unavailable…），由租戶在 console 換成可用的模型。console 儲存 Agent 時也應以同一個函式驗證。

## 額度（`BudgetGuard`）

`AgentLoop::with_budget(Arc<dyn BudgetGuard>)` 注入額度檢查（多租戶 design D9）；沒有注入時不限制（`Unlimited`）。額度只限制平台付費的呼叫：憑證來源為租戶 Key 的執行**不會**呼叫 `allows`，其成本也**不會**以 `recorded` 回報（tenant-byok-providers design D7）。

- 使用平台憑證時，每一次模型呼叫**之前**呼叫 `allows(agent)`；回傳 `false` 時結束執行，結果為 `RunResult::QuotaExhausted { text }`，`text` 是本次執行最後一個回應中模型已產生的文字（可能為空）。已執行的工具結果都已寫入歷史，下一次執行可以正常接續。
- 使用平台憑證時，每寫一筆用量（不論寫入是否成功）呼叫 `recorded(agent, cost_micros)`。
- 檢查在呼叫之前，所以讓總額跨過額度的那一次呼叫仍會發生；超出的金額最多是一次呼叫（`max_tokens` × 單價）。

`agentsd` 以 `QuotaBudget`（包住 `agents_tenancy::QuotaTracker`）實作：租戶本月**平台來源**的已用金額 ≥ 額度即拒絕，剛好等於額度也拒絕（`QuotaTracker` 只加總 `credential_source = 'platform'` 的紀錄）。執行開始前 `AgentRunner` 另外檢查一次：額度已用完且該 Agent 的執行不會使用租戶 Key（`AgentLoop::planned_source`）時不開對話、不啟動 container；排程的 `PlatformGate` 同理，只略過使用平台憑證的 Agent 的排程。

## 租戶 Key 失效

使用租戶 Key 的呼叫收到 `ProviderError::Auth` 或 `ProviderError::QuotaExhausted`（provider 本身就不重試這兩種）時：

- 結果為 `RunResult::ProviderError(..)`，`RunOutcome::credential_source = Some(Tenant)`；不重試、**不**改用平台憑證。
- 以 `TenantStore::set_model_key_status(provider, version, Invalid, reason)` 把該版本的 Key 標為失效（`reason` 是固定文字，不含 Key）；Key 已被更換（版本不同）時不動。
- 之後同一版本的 Key 呼叫成功 → 改回 `Valid`。只在狀態改變時寫入（解析時就知道 Key 目前的狀態）。
- `agentsd::messages` 依來源選文案：租戶 Key → `TENANT_KEY_INVALID`（This workspace's API key is invalid…）/ `TENANT_KEY_QUOTA_EXHAUSTED`（This workspace's API key has used up its quota…）；平台憑證維持原本的 `PROVIDER_MISCONFIGURED` / `QUOTA_EXHAUSTED`。聊天與排程都經 `messages::outcome_text`。

## 工具 panic

工具的 future 以 `catch_unwind` 執行：工具 panic 時不會中止整個執行，而是回填 `is_error: true` 的 `tool_result`（內容固定為 `tool failed unexpectedly`，panic 訊息只寫入 error 日誌），模型可以繼續。

## 上下文過長或歷史被拒

provider 回傳 `ContextTooLong`，或回傳 `InvalidRequest` 且訊息明確指出儲存的歷史本身無法使用（例如 thinking block 的 `signature` 無效、`tool_use` 與 `tool_result` 不對應、invalid history）時：舊對話標記 superseded、以同一個 channel key 開新對話、只帶本次的 user 訊息重試**一次**，`RunOutcome::context_lost = true`，由呼叫端告知使用者先前的上下文已遺失。重試仍失敗 → 回傳該 `ProviderError`。其他 `InvalidRequest` 一律維持 `ProviderError`，不開新對話。`max_model_calls` 跨兩次嘗試共同計算。

## 上下文清理（context editing）

長對話中，Claude provider（Anthropic API、Bedrock，含租戶自備的 Anthropic 金鑰）的每次模型呼叫都帶 `MessagesRequest.context_editing`，由 provider 在送進模型前清除較舊的工具結果、工具參數與推理區塊（beta `context-management-2025-06-27`，design 見 `openspec/changes/context-editing/design.md` D1–D3）。平台儲存與送出的歷史不變（完整、只附加）；OpenAI provider 一律不帶。

- 設定來自 `[model_provider.context_editing]`（見 [configuration.md](configuration.md)），平台 provider 與租戶 BYOK 共用同一組。agentsd 以 `context_editing_from_config` 轉換、`AgentLoop::with_context_editing` 設定；`enabled = false` 時為 `None`，請求不帶 `context_management` 也不送 beta header。`AgentLoop` 未設定時預設不帶。

  | 欄位 | 預設 | 說明 |
  |---|---|---|
  | `enabled` | `true` | 整個開關 |
  | `trigger_input_tokens` | `60000` | prompt 超過此值才清除工具呼叫 |
  | `keep_tool_uses` | `5` | 保留最近幾組工具呼叫 |
  | `clear_at_least_input_tokens` | `20000` | 每次清除至少釋出的 token（清除會讓快取在該位置之後失效） |
  | `clear_tool_inputs` | `true` | 同時清除工具參數 |
  | `keep_thinking_turns` | （不設） | 不設時保留全部推理（`keep: "all"`，idle-warm-compaction D7）；設定時只保留最近幾個回合 |

- 記錄：回應的 `applied_edits` 不為空時，每一種清除寫一行 `info` log `context edited`，欄位 `agent`、`run_id`、`kind`（例如 `clear_tool_uses_20250919`、`clear_thinking_20251015`）、`cleared`（工具呼叫組數或推理回合數）、`cleared_input_tokens`，不含任何內容。沒有清除的呼叫不寫。效果也可以從 `model_usage` 的 input 與快取欄位看出；沒有新欄位或 migration。
- 拒收時重試：帶 context editing 的呼叫收到 `InvalidRequest`，且訊息指出 `context_management`、`context-management`、`clear_tool_uses`、`clear_thinking` 或 `anthropic-beta`（`context_editing_rejected`，比對範圍與 `history_rejected` 一樣窄）時，寫一行 `warn`（`the provider rejected context editing; retrying without it`），同一次呼叫不帶 context editing 重送**一次**；這次執行之後的呼叫也都不帶。重送算一次模型呼叫（計入 `max_model_calls`，不發 `ModelCall` 進度事件），每個 attempt 照常計量。重送仍失敗就回傳該 `ProviderError`。持續被拒時由營運者以設定關閉。

## 長對話壓縮（compaction）

context editing 只在 provider 端清除內容，平台送出的仍是完整歷史。長對話因此在執行結束後於背景把較舊的訊息轉成文字逐字稿，以一次普通的模型呼叫請摘要模型寫成一份文字摘要；之後的請求以摘要代替被涵蓋的訊息。摘要是一般文字、沒有簽章，不使用 provider 的 on-demand compaction（不送 `compaction` 參數、`compaction` block 或 beta `compact-2026-09-04`）。design 見 `openspec/changes/compaction-platform-summary/design.md` D1–D8（觸發與切點沿用 `conversation-compaction` 的 D2、D3），程式在 `crates/agent-loop/src/compaction.rs`。`messages` 表仍然只附加，摘要存在 `conversation_compactions`。

- 設定來自 `[model_provider.compaction]`（見 [configuration.md](configuration.md)），平台 provider 與租戶 BYOK 共用同一組。agentsd 以 `AgentLoop::with_compaction(Some(config))` 設定（`model` 與 `price` 也隨 `CompactionConfig` 傳入）；`None` 或 `enabled = false` 時不產生新摘要，也不使用已存的摘要（送完整歷史）。`AgentLoop` 未設定時預設關閉。

  | 欄位 | 預設 | 說明 |
  |---|---|---|
  | `enabled` | `true` | 整個開關；關閉後重啟即退回完整歷史 |
  | `trigger_prompt_tokens` | `50000` | 執行最後一次模型呼叫的 prompt（`input + cache_read + cache_creation`，即 context editing 之後的大小）≥ 此值才壓縮 |
  | `keep_recent_runs` | `1` | 保留原文的最近執行數（`0`：摘要到最後一則訊息） |
  | `max_tokens` | `32000` | 摘要呼叫的 `max_tokens`（含 thinking，≥ 1024）。2026-11-18 prod 上整合舊摘要時輸出達 12,365 tokens，8192 不夠 |
  | `model` | 不設 | 另外指定的摘要模型（例如 `claude-haiku-4-5`）；不設時用該次執行的模型 |
  | `[model_provider.compaction.price]` | 不設 | `model` 的單價；指定 `model` 時必填，只有 `price` 時拒絕啟動 |
  | `idle_enabled` | `true` | 閒置壓縮的開關（見下方「閒置壓縮」）；`false` 只關閉閒置壓縮，門檻壓縮照常 |
  | `idle_after_secs` | `240` | 從執行最後一次模型呼叫**開始**起算，幾秒後做閒置壓縮；60–280 |
  | `idle_apply_after_secs` | `300` | 閒置摘要的請求開始後至少經過幾秒才使用它（快取 TTL）；≥ 300 |
  | `idle_min_prompt_tokens` | `40000` | 最後一次模型呼叫的 prompt 小於此值時不做閒置壓縮（compaction-summary-size D4） |
  | `min_summarized_tokens` | `10000` | 要摘要的新訊息估計低於此 token 數時不壓縮（見下方「效益門檻」）；`0` 表示不檢查 |
  | `clear_kept_tool_results` | `true` | 新的摘要記錄保留範圍與截斷長度，使用它的請求截斷保留範圍內的大型工具結果（見下方「截斷保留執行的工具結果」）；`false` 時之後的摘要不記錄 |
  | `kept_tool_result_max_chars` | `2000` | 被截斷的工具結果保留的字元數；至少 1 |

- **送出的歷史（D5）**：每次執行開始時取該對話最新一筆可用的摘要（`usable_compaction_for_run`，套用條件見下方「閒置壓縮」；`kind = 'provider'` 的舊 compaction block 只用其文字、從不送簽章），請求 `messages` 以一則 user 文字 `[先前對話摘要]\n<摘要>` 開頭，接上 `seq > through_seq` 的已存訊息。保留的尾段一定從執行開頭（user 訊息）開始，照常合併同角色訊息後，摘要與尾段第一則使用者訊息成為同一個 user turn，角色仍然交替。請求照常帶 context editing，beta header 只有 `context-management-2025-06-27`。沒有摘要時與先前完全相同。圖片只展開摘要之後的訊息；被摘要涵蓋的圖片不再送出，只剩摘要對它的描述。換成其他 Claude 模型或 OpenAI 時讀到的是同一段 user 文字，不需要轉換。
- **沒有退回**：文字摘要不會因為簽章被拒，所以 `runner.rs` 不再有「帶摘要被拒就改送完整歷史」的處理；帶摘要的請求收到 `InvalidRequest` 時照一般錯誤處理（`ContextTooLong` 或歷史被拒時開新對話）。`conversation_compactions.unusable_at` 不再由 agent-loop 寫入。
- **觸發（D2）**：以下條件都成立時，`run()` 回傳前以 `tokio::spawn` 啟動背景壓縮，不等它完成：設定開啟；執行成功（`Reply` / `EmptyReply` / `Refused`）；provider 是 Anthropic 或 Bedrock（含租戶 Key，OpenAI 一律不壓縮）；`RunState.last_prompt_tokens` ≥ `trigger_prompt_tokens`；該對話沒有正在進行的壓縮（in-memory single flight，以 `ConversationId` 為 key，被略過時寫 `debug`），也沒有被暫停（見「失敗」）。背景任務開始時再檢查：使用平台憑證時 `BudgetGuard::allows`（額度用盡寫 `info` 並略過）、對話沒有被取代（`active_conversation` 仍是它）。新的執行從不等待壓縮；壓縮開始後才存入的訊息 seq 一定大於 `through_seq`，之後原樣接在摘要後面。
- **閒置壓縮（idle-warm-compaction D3、D4）**：門檻壓縮沒有啟動的成功執行（設定開啟、Claude provider、保留了 `LastRequest`），若 `idle_enabled`、且 `RunState.last_prompt_tokens` ≥ `idle_min_prompt_tokens`（但 < `trigger_prompt_tokens`，達到門檻時只做門檻壓縮），就為該對話排定一個閒置計時器（`compaction::IdleTimers`，每個對話最多一個，`tokio::spawn`，`debug` `idle compaction scheduled`）。
  - 時間以**最後一次模型呼叫開始**（`LastRequest.started_at`，`tokio::time::Instant`）起算：provider 快取的 5 分鐘 TTL 從請求開始算，最後一次呼叫若生成了 60 秒，從執行結束算就太晚。到期時（`idle_after_secs`，預設 240 秒）若已超過開始後 280 秒（`IDLE_GIVE_UP_SECS`，例如機器負載延誤了計時器，或那次呼叫本身就跑了那麼久），寫 `info` `idle compaction given up: the cached prefix may have expired` 並放棄，不付全價的摘要費用。
  - 同一對話的新執行在 `drive` 開始時（拿到對話 id 之後）取消計時器（`debug` `idle compaction cancelled by a new run`）並移除 `LastRequest`，結束時再依自己的最後一次呼叫重新排定。
  - 到期後與門檻壓縮共用 `Flights::claim`（正在壓縮或已暫停就略過），取走 `LastRequest`，以 `Job`（`trigger = Idle`）執行：額度（平台憑證時）、對話是否已被取代、切點、模型與退路、計量、trace 都與門檻壓縮相同，所以摘要請求通常是沿用快取的摘要請求。寫 `info` `starting idle conversation compaction`。計時器不計入 `wait_for_compactions`（它啟動的壓縮會）；平台重啟時遺失，退回既有行為。
  - 閒置摘要存 `trigger = 'idle'` 與 `prefix_read_at` = 摘要請求的開始時間（無條件進位到秒）；門檻摘要存 `trigger = 'threshold'`，既有紀錄也是。
  - **套用條件（D4）**：執行開始時 `usable_compaction_for_run(conversation, idle_apply_after_secs)` 取最新一份可用摘要；如果它是閒置摘要且 `now - prefix_read_at < idle_apply_after_secs`，就略過它改取更早的可用摘要（例如之前的門檻摘要），沒有就送完整歷史。摘要請求本身讀了快取、把 TTL 延長到它開始後 5 分鐘，在那之前回來，完整歷史仍會命中快取；之後才改送「閒置摘要 + 最近一次執行 + 新訊息」，只寫入這段較小的前綴。門檻摘要照常立即使用。壓縮 `Job` 找前一份摘要時仍用 `latest_usable_compaction`（最新一份，不看套用條件）。關閉 `idle_enabled` 不影響既有閒置摘要的套用條件。
  - 測試：`AgentLoop::idle_compaction_pending`（feature `testing`）回傳計時器是否仍在等待；`crates/agent-loop/tests/idle_compaction.rs` 以 tokio paused time 推進計時器。
- **截斷保留執行的工具結果（compaction-clear-kept-tool-results D1、D2）**：壓縮 `Job` 存摘要時，若 `clear_kept_tool_results`，另存 `kept_through_seq`（它載入的歷史最後一則訊息的 seq，也就是保留範圍的終點）與 `kept_tool_result_max_chars`（當時的設定值）；關閉時兩者為 NULL，既有紀錄也是。`request_history_with_summary` 對 `through_seq < seq <= kept_through_seq` 的 user 訊息中的 `tool_result`，把超過該長度的文字（字串 `content`，或 block 陣列中的 `text` block）截成前 N 個字元並接上固定的 `KEPT_TOOL_RESULT_CUT_NOTE`（「此工具結果已因對話壓縮截斷；需要完整內容請重新呼叫工具」）；`tool_use`、圖片、`is_error` 與範圍之後的訊息不動，保存的訊息不變。從摘要開始的前綴第一次送出時本來就要寫入快取（閒置摘要只在快取過期後使用，門檻摘要本身是新內容），所以截斷不會多造成 cache miss；範圍與長度取自紀錄而不是當下設定，使用同一份摘要的請求逐 byte 相同。壓縮進行中才存入的訊息 seq 大於 `kept_through_seq`，不會被這份摘要截斷。截斷邏輯與摘要逐字稿的 `slim_block` 共用（`cut_tool_result`），只是提示文字不同。
- **效益門檻（compaction-summary-size D2）**：`Job::run` 以 `plan()` 取得要摘要的訊息後、發出摘要呼叫前，估計 `summarized_tokens_est = prompt_tokens_before × bytes(plan.messages) / bytes(分母)`；分母是保留的 `LastRequest` 的 system、tools 與 messages 序列化後的大小，沒有 `LastRequest`（平台重啟後）時用 `request_history()` 目前會送出的訊息（壓縮 `Job` 拿不到 system 與 tools，估計值因此偏高、偏向照常壓縮）。低於 `min_summarized_tokens`（`0` 不檢查）時不呼叫模型、不保存摘要、不計量，也不計入連續失敗次數，只寫 `debug` `compaction skipped: too little to summarize` 與 trace 的 `compaction_skipped` 事件。門檻與閒置兩種觸發都套用：達到門檻但新內容很少時，prompt 主要是舊摘要與保留的執行，再摘要也縮不了多少。圖片在保存的訊息中只是參照，分子分母都被低估，誤差方向一致。
- **切點（D3）**：「執行開頭」是含有 `tool_result` 以外內容的 user 訊息（中斷修復時附加、只有 `tool_result` 的 user 訊息不算）。切點 = 倒數第 `keep_recent_runs` 個執行開頭的 seq（`0` 時為最後一則訊息之後）；摘要的範圍是 `前一份平台摘要的 through_seq < seq < 切點`（沒有平台摘要時從頭開始），所以修復訊息與工具呼叫一定和它們的呼叫落在同一側。範圍內沒有訊息（或執行數不足）就不壓縮。新紀錄 `through_seq = 切點 − 1`。
- **逐字稿（D1）**：`transcript()` 把前一份摘要（如果有）與範圍內的訊息轉成文字，每個 block 一段，段落之間空一行：
  - `[先前摘要]\n<前一份摘要>` 一定在最前面。
  - 文字：`[使用者] …` / `[助理] …`（空白的文字略過）。
  - 工具呼叫：`[工具呼叫 名稱] <參數 JSON>`；工具結果：`[工具結果] <文字>`（多段文字以換行連接）。
  - 圖片（使用者傳的 `platform_image`、工具結果中的圖片）：`[圖片：名稱]`，沒有名稱時 `[圖片]`；圖片本身不送。
  - 沿用 `slim_for_summary`：丟掉 `thinking` / `redacted_thinking`；工具參數（序列化後）與工具結果文字超過 2,000 字就截短並加上 `…[truncated for the summary]`，截短的參數直接顯示截短後的文字。
- **摘要請求（D1）**：`system` = 平台常數 `COMPACTION_INSTRUCTIONS`（說明逐字稿的標記；用對話的語言撰寫；併入前一份摘要；保留使用者偏好、決定、未完成的請求；摘要不超過約 2,000 token（中文約 3,000 字），超過時先刪已完成事項的細節；識別碼只逐字保留進行中事項需要、且無法再用工具查回的（行事曆 ID、排程 ID、技能名稱、路徑、URL 等），Google Drive 檔案與資料夾 ID 不列入，只寫一句需要時用 `gdrive_list_files` 查詢；最後附上只列這些識別碼的**識別碼清單**；只輸出摘要。compaction-summary-size D1：prod 的摘要曾達目標的 3–4 倍且隨 Drive 物件數量成長）；`messages` = 一則 user 訊息，內容是逐字稿；不帶 `tools`、`context_management` 與 `compaction`；`max_tokens` 取設定值；`effort` 取該次執行的 effort（模型目錄標示不支援 adaptive thinking 的模型，例如 `claude-haiku-4-5`，wire body 不帶 `thinking` 與 `effort`）。`compaction::is_summary_request` 判斷一個請求是不是摘要請求（逐字稿或沿用快取的兩種，測試用）。這是沒有最後一次請求、或摘要模型不同時的做法（見下一項）。
- **沿用快取的摘要請求（idle-warm-compaction D1）**：`AgentLoop` 為每個對話在記憶體保留一份 `LastRequest`：該對話最近一次執行最後一次模型請求的原物件（`MessagesRequest`，含 tools、system、messages、thinking、effort、context editing，經過 context editing 退回後的版本）、該次回覆的 content（含 thinking）與呼叫開始時間。只有開啟壓縮、Claude provider、執行成功、且最後的回覆沒有工具呼叫（例如 `max_tokens` 截斷的 `tool_use`）時才保留；同一對話的新執行開始時移除，門檻壓縮啟動時由壓縮取走。平台重啟後就沒有。摘要請求要用的模型與該請求的模型相同時，摘要請求 = 該請求原樣，`messages` 後面加上 `{role: assistant, content: 回覆}` 與一則 user 文字 `CACHED_SUMMARY_INSTRUCTIONS`（不是使用者訊息；摘要最近一次使用者請求之前的部分；併入開頭的 `[先前對話摘要]`；用對話的語言；保留偏好、決定、未完成事項；長度上限與識別碼規則同上，最後附識別碼清單；不要呼叫工具，只輸出摘要），只改 `max_tokens`（設定值），`tool_choice` 與 `cache_prompt` 不變，所以前綴與最後一次請求逐 byte 相同、輸入大多以快取讀取計費。回覆含 `tool_use` 或 `stop_reason` 不是 `end_turn` / `stop_sequence` 時視為沒有摘要，工具不會執行。`compaction::is_cached_summary_request` 依最後一則 user 訊息辨識它（測試用），`AgentLoop::kept_request`（feature `testing`）回傳保留的請求。
- **摘要模型與退路（D2、D4）**：
  - 預設用該次執行的 provider、憑證、model 與 effort（平台憑證時就是平台模型）。
  - 設定了 `model`（且與執行的模型不同、`provider_model_id` 有值）時先用它，經由同一個 provider 與憑證（租戶 Key 的執行也用租戶的 Key）。它回 `ContextTooLong`、`InvalidRequest` 或沒有摘要時，寫一行 `warn`（`the summary model produced no summary; retrying with the run's model`，欄位 `summary_model`、`model`、`error_class` 或 `stop_reason`），使用平台憑證時再檢查一次額度，然後在**同一次壓縮**中以執行的模型重送一次（有 `LastRequest` 時是沿用快取的摘要請求，否則是同一份逐字稿）。其他錯誤（例如 `transient`）不重送。provider 無法服務設定的模型時寫 `info` 並直接用執行的模型。
  - 「有摘要」是指 `stop_reason` 為 `end_turn` 或 `stop_sequence`，且文字 block 合併、去掉頭尾空白後不為空。`max_tokens`（摘要被截斷、可能缺少識別碼清單）、`refusal`、空白文字都算沒有摘要。
- **記錄（D5）**：有摘要時存一筆 `conversation_compactions`：`kind = 'platform'`、`block_json = {"type":"text","text":"<摘要>"}`、`through_seq`、實際寫出摘要的 model、`prompt_tokens_before`、時間，並寫一行 `info` `conversation compacted`，欄位 `agent`、`run_id`、`conversation`、`compaction_id`、`model`、`through_seq`、`prompt_tokens_before`、`cached`（是否沿用快取）、`trigger`（`threshold` / `idle`）、`transcript_chars`（只有逐字稿請求才有）、`summary_chars`、`replacement_chars`、`kept_through_seq`、`kept_results_cut`、`kept_chars_cut`（這份摘要會截斷的工具結果數與截掉的字元數），不含逐字稿或摘要內容。紀錄另存觸發方式 `trigger`；閒置摘要另存 `prefix_read_at`（摘要請求開始時間）。run trace 的 `compaction` 事件帶 `trigger`（舊的追蹤檔沒有這個欄位，讀作 `threshold`），`agentsd run show` 顯示為 `compaction  trigger=… model=…`。
- **亂碼（D4、D6）**：摘要含 U+FFFD 時照常保存與使用，只在上面的 `info` 記 `replacement_chars=N`。是否為 provider 送了不合法的 UTF-8，看 model crate 的 `warn` `SSE line with invalid UTF-8`（`bytes` 與替換字元數，不含內容）。
- **失敗（D4）**：所有嘗試都沒有摘要時不存摘要，寫一行 `warn` `conversation compaction failed`（`model`、`error_class` 或 `stop_reason`、`consecutive`，不含錯誤細節或內容），對話維持原狀、使用者看不到錯誤。一次壓縮不論試了一個或兩個模型都只算一次失敗。同一對話連續 `MAX_FAILED_COMPACTIONS`（2）次失敗就再寫 `conversation compaction suspended for this conversation until restart`，之後不再對它發摘要呼叫（in-memory，重啟後恢復）；期間成功存下一份摘要就歸零。
- **計量（D2、D6）**：每個摘要呼叫的每個 attempt 以觸發它的執行的 run id 與對話寫一筆 `model_usage`，`call_kind = 'compaction'`（`TenantStore::record_usage_kind`），`model` 是實際呼叫的模型。執行的模型依 loop 的價格表（平台模型的 `[model_provider.price]`）計價；另外指定的摘要模型依 `[model_provider.compaction.price]` 計價（以執行的 provider 查價，不加進平台價格表，所以 console 不會把它列成平台模型）；租戶 Key 一律記 0。退路的兩次呼叫各記一筆。使用平台憑證時成本照常回報 `BudgetGuard::recorded`，計入月度額度。一般回合記 `'turn'`。
- **限制**：只在執行結束後壓縮，執行中途的長 tool loop 仍由 context editing 處理；被摘要涵蓋的圖片不再送出；逐字稿會失去 tool schema 與完整的工具內容，識別碼仍可能遺漏（需要時 Agent 可以用工具再查）；背景任務與閒置計時器在平台重啟時遺失，下一次執行結束時若仍超過門檻會重新觸發；重啟後沒有 `LastRequest`，摘要請求改用逐字稿。改為平台摘要後，只有 provider 摘要的對話第一次壓縮會涵蓋整段歷史。`AgentLoop::wait_for_compactions` 等待進行中的壓縮（測試用）。

## 技能工具

技能（agent-skills、skill-direct-apply、line-group-skill-edit-mode）是 Agent 的工作做法，屬於單一 Agent，在它的所有對話（各 channel、群組、私訊）與排程執行中生效。有資格的觸發者（Discord 與私訊中的租戶成員；LINE 群組依群組的技能修改模式決定）在聊天中要求修改時**立即生效**，沒有提案或核准流程，每次變更都寫入更新紀錄，可以查詢與復原（`crates/agentsd/src/skill_tools.rs`，資料在 `agent_skills` / `skill_revisions`）。

| 工具 | 作用 | 何時提供 |
|---|---|---|
| `skill_read` | 參數 `name`（不分大小寫）；回傳該 Agent 一個已生效技能的名稱、描述與全文 | 每次執行（含排程執行） |
| `skill_write` | 參數 `action`（`create` / `update` / `edit` / `delete`）、`name`、`description`、`body`、`old_text`、`new_text`；立即新增、修改或刪除技能。`update` 不能改名（改名只能在 console），沒給的欄位沿用目前內容。`create` 的名稱與已生效技能相同（不分大小寫）時改為更新該技能、保留原名稱、寫入 `update` 紀錄，結果文字為 `already existed and was updated`（context-editing D5）。`edit` 把內容中恰好出現一次的 `old_text`（精確比對）換成 `new_text`（空字串即刪除），找不到或出現多次時回傳錯誤、不修改；不接受 `description`、`body`（D6）。工具描述請模型逐字複製舊片段，並在 `[context]` 顯示 `skill changes: not allowed` 時不要呼叫 | 只在通道訊息觸發的執行，且 Agent 的「允許在聊天中修改技能」（`chat_skill_edits_enabled`，欄位仍為 `agents.skill_proposals_enabled`）開啟時 |
| `skill_history` | 參數 `name`（可省略）、`limit`（預設 10，最多 30）；有 `name` 時列出該技能（含已刪除的）的紀錄，沒有時列出 Agent 最近的紀錄，由新到舊，每筆含 `revision_id` | 同上 |
| `skill_revert` | 參數 `revision_id`；把技能復原到該筆紀錄修改後的內容，已刪除的技能以原本的 id 重新建立，並寫入一筆復原紀錄 | 同上 |

- **資格判斷（`resolve_chat_actor`，line-group-skill-edit-mode D2）**：三個修改類工具對所有觸發者都提供，**每次呼叫**時重新判斷觸發者（執行途中模式被切換、成員被移除，下一次呼叫就生效）。工具描述只說「平台依目前發話者與所在對話決定是否允許」，不寫死角色，以免模型預先拒絕（D4）。
  - 成員對應（`resolve_member`）：`ChatOrigin.requester` 以 `line:` 開頭時先以 `OperatorStore::line_identity` 對應到已連結的 Discord id（必須屬於同一租戶），再以 `TenantStore::member` 查角色；查詢失敗視為非成員（fail closed，寫 warn log）。
  - Discord 與私訊（含 LINE 一對一，`route = OwnerDirect`）：必須是成員，否則回傳 `NOT_A_MEMBER`（說明只有工作區的 owner 或 admin 能修改技能）。
  - LINE 群組（`channel_kind == "line"` 且 `route == Bound`，群組 id 是 `ChatOrigin.channel_id`）：以 `TenantStore::line_group_skill_edits` 讀取群組的技能修改模式；讀取失敗或租戶沒有這個群組時視為 `owner_only`（寫 warn log）。`owner_only` 只允許已連結 LINE 帳號、角色為 owner 的成員，其他人回傳 `LINE_GROUP_OWNER_ONLY`（說明這個群組只有 owner 能修改技能，owner 或 admin 可以在 console 的 LINE 頁把群組的「Skill changes」設定改為群組成員皆可）。`auto` 時已連結的成員保留角色，其他人（含平台拿不到 LINE user id 的 `line:unknown`）以 guest 身分修改（`SkillChangeActor::chat_guest`，修改者是 `line:<id>` 與群組內顯示名稱，角色為空）。
  - 被拒時回傳 `is_error`，不修改也不寫紀錄。Agent 的「允許在聊天中修改技能」關閉時三個工具都不提供，不論群組模式。
- **修改者與來源由平台填入**：紀錄的修改者（對應後的 Discord id，guest 則是 `line:<id>`；觸發訊息的顯示名稱；當時角色，guest 為空）、channel 類型、群組／channel／thread、run id 與觸發訊息前 200 字元的摘錄都取自 `ChatOrigin`，工具輸入沒有這些欄位（`additionalProperties: false`）。
- **聊天中的歷史不含來源（D5）**：`skill_history` 每筆只列 `revision_id`、時間、動作、技能名稱、修改者名稱（guest 加註 `(group member, not a workspace member)`）、`via`（`chat` / `console` / `migration`）與內容摘要或截斷的 line diff（單一技能每筆 1,500 字元、Agent 層級每筆 300 字元），不含觸發訊息摘錄、伺服器、群組、channel 與 thread，也不含 guest 的 LINE user id，所以 `auto` 群組中查到的其他群組修改不會外流群組名稱或摘錄。完整來源只在 console 顯示。
- **上限**：每個 Agent 20 個技能、名稱 40 字元、描述 200 字元、內容 8,000 字元，名稱與描述不能換行；復原已刪除的技能時同樣檢查同名與數量。超過時工具回傳 `is_error`，技能不變。每個技能保留最近 200 筆紀錄。
- **安全紀錄（D9）**：成功的修改與復原各寫一筆 `skill_created` / `skill_updated` / `skill_deleted` / `skill_restored`（`NewSecurityEvent::skill_change`），含修改者 user id（guest 為 `line:<LINE user id>`）、租戶、Agent、技能名稱、`via = chat` 與 channel 類型，不含 IP、技能內容與觸發訊息。
- **通知（D6）**：聊天中的修改成功後，`SkillNotifier` 私訊修改者以外的每位 owner（帳號綁定 Discord 的經由 Discord 私訊，綁定 LINE 的經由 LINE 1:1；收件位址一律取自帳號的身分，不使用帳號 id），內容含動作、技能、Agent、修改者、來源、變動摘要與 console 的技能歷史連結 `…/agents/{agent}/skills/{skill}/history?to={revision}`。guest 的修改者 id 是 `line:…`，不會等於任何 owner，所以每位 owner 都會收到；文案在修改者名稱後加註「（非工作區成員）」/「(not a workspace member)」，`By:` 一行標示 `group member (not a workspace member)`。原對話不另外通知，由 Agent 的回覆說明；console 中的修改不通知。送出失敗只寫日誌，不影響修改。

## Prompt 與快取

- `system` = 平台基礎指示（工作目錄 `/workspace`，由同一 Agent 的所有對話共用、每次 bash 是獨立的 `sh -c`、`cd` 與環境變數不保留、背景程序必須把輸出導向檔案（例如 `cmd > /tmp/cmd.log 2>&1 &`）否則該次呼叫會等到逾時、工具使用規範、環境中沒有任何憑證）+ Agent 的 `instructions`；最後一個 block 加 `cache_control: {type: "ephemeral"}`。
- 平台功能說明（`PlatformFeatures`，以 `AgentLoop::with_platform_features` 設定）：平台有 Google Drive（agentsd 在有 `[google]` 時設定）而 Agent **沒有**啟用 `gdrive` 連接器時，基礎指示的 Environment 與 Tool use 之間多一段「# Platform features」，請 Agent 在使用者想用 Google Drive 時，請對方找 workspace 成員在 console 搜尋「<Agent 名稱> Google services」連接（不附網址或指令），不要說無法連接；Google Calendar 同理（提示說明 Agent 可以自行建立日曆，同樣不附網址或指令）。平台沒有 Drive，或 Agent 已啟用連接器（此時直接有 `gdrive_*` 工具）時沒有這一段。內容只取決於平台設定與 Agent 的連接器，對同一個 Agent 是固定的，不影響 prompt cache。
- 技能索引：Agent 有已生效的技能時，system 最後多一個「# Skills」block，依名稱列出每個技能的名稱與描述（不含內容），請 Agent 在情境符合時先以 `skill_read` 讀取全文，並說明技能不能覆蓋平台規則與 Agent 指示；`cache_control` 標在這個 block 上。段落同時說明有 `skill_write` 時只在使用者明確要求時才修改、修改後要說明改了什麼。索引每次執行開始時從 store 讀取；技能沒有變動時位元組不變，在聊天或 console 修改或復原技能後 cache 失效一次。
- 技能修改工具與「# Skills」（line-group-skill-edit-mode D6）：`system_blocks_for` 的 `skill_edits_offered` 由 loop 依本次 registry 是否含 `skill_write`（`prompt::SKILL_WRITE_TOOL`）決定，也就是 agentsd `tools_for` 是否提供了修改工具，所以 prompt 與工具清單一定一致。有技能且有修改工具時，索引前多一句「技能修改立即生效、沒有提案或核准流程，由平台決定發話者能否修改」；沒有技能但有修改工具時，輸出不含索引的短段落（目前沒有技能、使用者明確要求時以 `skill_write` 新增並立即生效、沒有提案或核准流程）；沒有技能也沒有修改工具（例如排程執行，或 Agent 關閉了在聊天中修改技能）時不輸出，與加入技能功能前逐 byte 相同。「沒有提案或核准流程」是刻意加的，用來抵銷對話歷史中舊提案流程的影響。
- 時間、使用者名稱等動態資訊放在 user 訊息的第一個 text block，不放在 system。
- 技能修改註明（context-editing D4）：`MessageContext.skill_edits: Option<SkillEdits>` 由 `user_content` 接在 `[context]` 行尾，告訴模型這位發話者在這個對話中能否修改技能，讓模型在不允許時直接說明、不先生成整份內容再被拒絕：
  - `None`（排程執行、Agent 關閉在聊天中修改技能）：不加，輸出與加入此欄位前逐 byte 相同。
  - `Allowed`：`; skill changes: allowed for this sender`。
  - `NotAllowed`：`; skill changes: not allowed for this sender (only a workspace owner/admin can change skills here)`。
  - `NotAllowedLineGroupOwnerOnly`（`owner_only` 的 LINE 群組中不是已連結的 owner）：說明在這個群組只有 owner 能修改，owner 或 admin 可以在 console 的 LINE 頁開放給群組所有人。

  agentsd 的 `AgentRunner` 在執行開始時填入：只有聊天執行且本次工具含 `skill_write` 時，以工具使用的同一個 `resolve_chat_actor` 判斷（`ChatRefusal::LineGroupOwnerOnly` → `NotAllowedLineGroupOwnerOnly`，其他拒絕與查詢失敗 → `NotAllowed`），其他情況為 `None`。

  註明隨 user 訊息存入歷史，之後原樣重播；工具清單與 system 不隨發話者改變，所以不影響 prompt cache。它只是提示：技能工具在呼叫時仍重新判斷資格，以呼叫時為準。
- 同一個 Agent 連續兩次請求的 `tools` + `system` 序列化後位元組相同（有測試驗證）。

## 計量

每個 `CreateOutcome.attempts` 項目（包含被重試的嘗試、之後執行失敗的呼叫）以 `TenantStore::record_usage_with(record, UsageMeta { source, priced })` 寫一筆 `model_usage`：租戶、Agent（`agent_key`）、對話、run id、provider（`anthropic` / `bedrock` / `openai`，即解析出的 provider）、模型、四種 token 數、憑證來源（`platform` / `tenant`），平台憑證的呼叫以 `agents_store::usage::cost_micros` 依單一平台價格（`[model_provider.price]`）計算；租戶 Key 的呼叫一律成本 0、`priced = 0`（只保留 calls / tokens，費用由 provider 向 workspace 收取，也不計入額度）。每筆紀錄同時保存當下的 Agent slug 快照（`agent_slug`，migration 0004），Agent 改名或刪除後用量頁仍能顯示名稱。寫入失敗只記錄錯誤，不中止執行。

圖片（agent-image-input）沒有獨立的計量欄位：provider 回報的 input / cache token 已包含圖片 token，照常記錄與計價；`model_usage` 不保存任何圖片資料。執行結束的 run log 多一個 `images_sent` 計數（只有數量）。

## 圖片輸入

- `MessageContext.images`（`InputImage`，由 agentsd 驗證、縮圖後提供）在 run 開始時存入該 Agent 的 `message_images` 表（同 sha256 去重），歷史中的使用者訊息只保存 `platform_image` 參照區塊（`[context, platform_image..., 文字]`），不存 base64。
- 每次模型呼叫前 `hydrate_images` 把最近 `[limits] image_history_max` 張（預設 10）展開成 `image` 區塊；較舊或找不到的換成 `[image omitted: ...]` 佔位，模型不支援圖片（`catalog::supports_image_input`）時換成「看不到圖片」的註記。展開只在記憶體中，結果是確定性的，不影響 prompt cache。
- agentsd 端（`chat.rs::inbox_images`）：每則訊息最多 `images_per_message` 張（預設 5），超量、過大、無法讀取的圖片以 `[Not shown to you: <name> — <reason>. Tell the user if it matters.]` 附在使用者文字後；非圖片附件不受影響。

## 結果（`RunOutcome`）

`result: RunResult` 為 `Reply{text, incomplete}`、`EmptyReply`、`Refused{text}`、`StepLimit`、`ProviderError(ProviderError)`、`SandboxUnavailable(detail)`、`TimedOut`、`Cancelled`（平台關閉）、`Stopped`（Agent 被刪除、或租戶被停權 / 刪除而取消；由 `AgentRunner` 產生。`AgentRunner` 在每次執行開始前讀 store 的 tenant status，非 `active`（含 daemon 啟動前就已停權或刪除中的租戶）一律不執行）、`QuotaExhausted{text}`、`ModelUnavailable{model}`、`Internal(detail)` 之一；另有 `conversation_id`、`context_lost`、`model_calls`，以及 `credential_source`（`Some(Platform | Tenant)`；在解析出 provider 之前就結束時為 `None`，例如模型不可用）。錯誤細節只寫入日誌，給使用者的訊息由呼叫端對應（task 9.2）。

## 測試

- `crates/agent-loop/tests/loop_scenarios.rs`、`loop_timeout.rs`、`loop_hardening.rs`：以 `testing::FakeProvider`（feature `testing`，依序回傳排定的 `CreateOutcome` 並記錄請求）與 `FakeToolSandbox` 驗證 spec 情境。
- `crates/agent-loop/tests/budget.rs`：額度剛好用完時不呼叫模型、執行中達到額度後不再呼叫、每個 attempt 的成本都回報給 guard、未知模型不呼叫也不計量。
- `crates/agentsd/tests/schedule_tools.rs`、`schedule_tools_platform.rs`：排程工具的查看、暫停、提案與不合法提案，以及聊天執行有、排程執行與設定關閉時沒有排程工具。
- `crates/agent-loop/tests/byok.rs`：憑證解析（租戶 Anthropic Key 不經 Bedrock、沒有 Key 用平台、兩邊都沒有 OpenAI 憑證時不呼叫也不計量、快取依 Key 版本失效與移除）、同一執行同一來源、平台來源用平台模型與價格、租戶來源用 Agent 的模型且不計價、租戶 Key 不受額度限制、Key 被撤銷或帳戶額度用盡時不重試不 fallback 並標為失效、之後成功改回有效。租戶 provider 連到 `tests/common/openai.rs` 的本機 fake server。
- `crates/agent-loop/tests/openai_loop.rs`：真實 `OpenAiProvider` 對 fake Responses API 跑完整 tool loop（bash、檔案編輯、排程與 Drive 型平台工具都被呼叫並回填，同一回應的多個呼叫一次回填，reasoning item 原樣送回），以及 Claude 開始的對話換到 OpenAI 後延續。`openai_loop_docker.rs`：同樣的 OpenAI 迴圈以租戶 Key 在真實 container 中執行 bash 與檔案編輯（沒有 Docker 時略過）。
- `crates/agentsd/tests/byok_runtime.rs`：額度用完時只擋平台來源的執行與排程、租戶 Key 失效的使用者文案與 Key 狀態。
- `crates/agent-loop/tests/docker_loop.rs`：以 `DockerToolSandbox`（image `agents-tools:dev`，缺少時從 `images/tools` 建置）驗證工具輸出與逾時後 container 被移除；沒有 Docker 時略過。

```sh
cargo test -p agents-agent-loop
cargo test -p agentsd --test schedule_tools --test schedule_tools_platform
```
