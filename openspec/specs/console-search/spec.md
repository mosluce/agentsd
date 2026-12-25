# console-search Specification

## Purpose
讓 console 使用者以設定名稱或 Agent 名稱搜尋並直接前往對應的設定頁，不需要記得頁面路徑，也讓 Agent 能以設定名稱引導使用者前往設定。

## Requirements

### Requirement: 搜尋設定頁
租戶成員 SHALL 能在 console 以文字搜尋目前 workspace 的設定頁，結果列出每個符合項目的名稱與所屬位置，點選後直接前往該頁。搜尋項目 MUST 涵蓋 workspace 導覽中的每個頁面、這些頁面中的主要區塊（例如設定頁的模型 API Key）與每個 Agent 的每個分頁，Agent 分頁的項目名稱 MUST 包含 Agent 名稱。

#### Scenario: 搜尋 Agent 的分頁
- **WHEN** 成員在 workspace 中搜尋「行銷助理 排程」，該 workspace 有名為「行銷助理」的 Agent
- **THEN** 結果包含「排程 - 行銷助理」，點選後開啟該 Agent 的「排程」分頁

#### Scenario: 搜尋 workspace 設定
- **WHEN** 成員搜尋「API Key」
- **THEN** 結果包含模型 API Key 的設定頁，點選後開啟該頁

### Requirement: 搜尋比對規則
搜尋 SHALL 不區分大小寫，忽略頭尾空白並以空白切分關鍵字；項目 MUST 符合所有關鍵字才列出。每個關鍵字可符合項目的名稱、別名或 Agent 名稱的任一部分。結果 MUST 依符合程度排序，名稱完全相同者優先。空白查詢 MUST NOT 列出任何結果。

#### Scenario: 多個關鍵字
- **WHEN** 成員搜尋「行銷 設定」，workspace 有 Agent「行銷助理」與「客服助理」
- **THEN** 結果包含「設定 - 行銷助理」，不包含「設定 - 客服助理」

#### Scenario: 大小寫不同
- **WHEN** 成員搜尋「api key」
- **THEN** 結果與搜尋「API Key」相同

### Requirement: 跨語系比對
每個搜尋項目 SHALL 同時以英文、繁體中文與日文介面中的名稱，以及登記的別名參與比對，不論目前的介面語系為何。結果 MUST 以目前的介面語系顯示項目名稱。

#### Scenario: 以其他語系的名稱搜尋
- **WHEN** 介面語系為英文的成員搜尋「排程」
- **THEN** 結果包含各 Agent 的 Schedules 分頁，並以英文名稱顯示

#### Scenario: 以別名搜尋
- **WHEN** 成員搜尋「bot token」，該詞是 Discord bot 設定頁的別名
- **THEN** 結果包含 Discord bot 設定頁

### Requirement: 搜尋範圍
搜尋 SHALL 只涵蓋目前 workspace 的頁面與 Agent。刪除、移除等確認頁與只為單次操作存在的頁面 MUST NOT 列為搜尋項目。沒有結果時，搜尋頁 MUST 提示要找的項目可能在其他 workspace，並提供切換 workspace 的入口。

#### Scenario: 其他 workspace 的 Agent
- **WHEN** 成員在 workspace W1 搜尋只存在於 workspace W2 的 Agent 名稱
- **THEN** 結果為空，頁面提示可能在其他 workspace 並提供切換入口，不顯示 W2 的任何資料

#### Scenario: 不列出確認頁
- **WHEN** 成員搜尋「刪除」
- **THEN** 結果不包含任何刪除確認頁；若有項目的名稱或別名符合（例如「進階」分頁的別名），只列出該設定頁

### Requirement: 不需要 JavaScript 的搜尋頁
console SHALL 提供以 GET 送出查詢的搜尋頁，查詢 MUST 以網址參數表示，可加入書籤或分享，且不需要 JavaScript 就能搜尋與前往結果。每個 console 頁面的頁首 MUST 有可見的搜尋入口，在 360px 寬的螢幕上也可使用。

#### Scenario: 停用 JavaScript 時搜尋
- **WHEN** 停用 JavaScript 的成員在頁首搜尋入口輸入「用量」並送出
- **THEN** 瀏覽器開啟搜尋頁，網址包含查詢字串，結果包含用量頁的連結

#### Scenario: 手機寬度搜尋
- **WHEN** 成員以 360px 寬的螢幕開啟任一 console 頁面
- **THEN** 頁首可以看到並使用搜尋入口，頁面不需要水平捲動

### Requirement: 鍵盤快捷鍵搜尋
在啟用 JavaScript 的瀏覽器中，成員 SHALL 能在任一 console 頁面按 ⌘K（macOS）或 Ctrl+K 開啟搜尋浮層，輸入時即時更新結果，以上下鍵選擇、Enter 前往、Esc 關閉。浮層的結果 MUST 與同一查詢的搜尋頁相同。浮層 MUST 可用鍵盤完整操作，並在關閉後把焦點還給原本的元素。

#### Scenario: 以快捷鍵前往
- **WHEN** 成員在總覽頁按 Ctrl+K，輸入「行銷助理 進階」，按 Enter
- **THEN** 瀏覽器開啟「行銷助理」的「進階」分頁

#### Scenario: 關閉浮層
- **WHEN** 成員開啟搜尋浮層後按 Esc
- **THEN** 浮層關閉，焦點回到開啟前的元素
