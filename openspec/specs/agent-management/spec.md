# agent-management Specification

## Purpose
定義租戶如何在 console 管理 Agent 的生命週期（建立、停用、刪除），以及每個 Agent 的執行隔離：獨立的工作目錄、每次執行專屬的 sandbox container、資源上限、預設無網路、Agent 之間的狀態隔離，與停用或刪除後不留下 sandbox 的保證。

## Requirements

### Requirement: 每個 Agent 擁有獨立工作目錄
系統 SHALL 依租戶與 Agent 為每個 Agent 配置專屬的工作目錄，並在執行時掛載到該 Agent sandbox 內的固定路徑 `/workspace`，作為工具執行的 working directory。工作目錄的位置 MUST 由平台決定，租戶 MUST NOT 能指定；不同租戶、不同 Agent 的工作目錄 MUST NOT 互相重疊或巢狀。在主機上，工作目錄與存放租戶資料的上層目錄 MUST 只有平台本身可讀寫，MUST NOT 對主機上的其他使用者開放讀取或寫入；sandbox 內的程序 MUST 仍能讀寫 `/workspace`。

#### Scenario: 首次啟動建立工作目錄
- **WHEN** 租戶成員建立 Agent，之後第一次執行需要 sandbox，而工作目錄尚不存在
- **THEN** 系統在該租戶與 Agent 專屬的位置建立工作目錄，並在之後的每次執行把它掛載為 sandbox 內的 `/workspace`

#### Scenario: 工作目錄重疊
- **WHEN** 兩個租戶各自有 id 為 `assistant` 的 Agent，或同一租戶有多個 Agent
- **THEN** 每個 Agent 的工作目錄都是不同且互不巢狀的位置

#### Scenario: 主機上的其他使用者
- **WHEN** 主機上一個不是平台執行身分的使用者嘗試列出、讀取或寫入任何租戶的工作目錄
- **THEN** 存取被拒絕

#### Scenario: sandbox 內寫入工作目錄
- **WHEN** Agent 在 sandbox 中於 `/workspace` 建立、修改、刪除檔案
- **THEN** 操作成功，且之後同一 Agent 的執行看得到這些變更

### Requirement: Agent 在獨立 container 執行
每次 Agent 執行的工具 SHALL 在該 Agent 專屬的 container（sandbox）中執行。sandbox MUST 以不與主機共用 kernel 系統呼叫介面的強隔離 runtime（gVisor）執行；只有營運者在平台設定中明確選擇一般 runtime 時才例外，此時平台 MUST 在啟動時記錄警告。平台設定要求強隔離 runtime 但主機無法提供時，平台 MUST 拒絕啟動，MUST NOT 自動退回一般 runtime。container MUST 只掛載該 Agent 的工作目錄，MUST NOT 掛載同租戶其他 Agent 或其他租戶的資料、平台資料庫、平台祕密、模型 provider 憑證、任何租戶的 bot token 或 container 引擎的控制介面。

#### Scenario: 讀取其他 Agent 的檔案
- **WHEN** Agent A 在執行中嘗試讀取同租戶 Agent B 或其他租戶 Agent 工作目錄中的檔案
- **THEN** 該路徑在 Agent A 的 container 中不存在，讀取失敗

#### Scenario: 存取平台資料
- **WHEN** Agent 在執行中嘗試讀取平台資料庫、模型憑證、bot token 或控制 container 引擎
- **THEN** container 內不存在這些檔案、環境變數或介面

#### Scenario: 以強隔離 runtime 執行
- **WHEN** 平台以預設設定執行 Agent 的工具
- **THEN** 該 sandbox 由 gVisor runtime 執行，sandbox 內看到的 kernel 是 gVisor 提供的介面而不是主機 kernel

#### Scenario: 主機沒有強隔離 runtime
- **WHEN** 平台設定要求 gVisor，但 container 引擎沒有註冊 gVisor runtime
- **THEN** 平台拒絕啟動，錯誤訊息指出缺少的 runtime 與設定方式

#### Scenario: 營運者明確使用一般 runtime
- **WHEN** 營運者在平台設定中選擇一般 runtime（例如在不支援 gVisor 的開發機上）
- **THEN** 平台可以啟動並執行工具，啟動紀錄中有一則警告說明 sandbox 未使用強隔離 runtime

### Requirement: Container 資源上限
每個 Agent 的 container SHALL 套用 CPU、記憶體與程序數上限，數值由營運者在平台設定中指定；租戶 MUST NOT 能把上限設得高於平台設定。超過上限導致執行中止時，系統 MUST 回報執行因資源上限失敗。

#### Scenario: 超過記憶體上限
- **WHEN** Agent 的執行使用的記憶體超過上限而被終止
- **THEN** 系統回報「執行因資源上限中止」，其他 Agent 與其他租戶的執行不受影響

### Requirement: Agent 之間的狀態隔離
對話歷史、連接器憑證、連接器授權的資源清單、排程與用量紀錄 SHALL 以租戶與 Agent 為擁有者保存。任何讀取或寫入這些資料的操作 MUST 以租戶與 Agent 為範圍，一個 Agent 的執行 MUST NOT 取得同租戶其他 Agent 或其他租戶的上述資料。

#### Scenario: 連接器憑證不跨 Agent
- **WHEN** Agent A 已授權 Google Drive，Agent B 未授權，Agent B 嘗試使用 Drive 工具
- **THEN** Agent B 的工具呼叫回報「尚未授權」，且無法列出或讀取 Agent A 授權的任何檔案

#### Scenario: session 不跨 Agent
- **WHEN** Agent A 與 Agent B 在不同 Discord channel 各自對話
- **THEN** 任一 Agent 的模型輸入與回應都不包含另一個 Agent 對話中的內容

#### Scenario: channel 改綁後不沿用歷史
- **WHEN** 一個 channel 原本綁定 Agent A，改綁到 Agent B 後在原 thread 中送出訊息
- **THEN** Agent B 的執行不包含 Agent A 在該 thread 的對話歷史

### Requirement: 停用 Agent
租戶成員 SHALL 能在 console 停用與重新啟用 Agent。停用的 Agent MUST NOT 回應通道訊息，也 MUST NOT 執行排程；其資料 MUST 保留。

#### Scenario: 停用後收到訊息
- **WHEN** 已停用 Agent 綁定的 Discord channel 收到訊息
- **THEN** 系統不呼叫模型、不啟動 sandbox，並回覆該 Agent 已停用

#### Scenario: 停用後排程到期
- **WHEN** 已停用 Agent 的排程到期
- **THEN** 系統不執行該排程，且排程與歷史資料仍保留

### Requirement: Sandbox 預設無網路
Agent 的 sandbox SHALL 預設沒有任何網路連線。租戶成員 MUST 能在 console 為個別 Agent 開啟對外連線；開啟後，不同 Agent（含不同租戶）的 sandbox 之間 MUST NOT 能互相連線，sandbox MUST NOT 能連到平台的內部服務、主機本身的服務、雲端 instance metadata（例如 `169.254.169.254`）或主機所在的私有網段，只能連到公開網際網路。

#### Scenario: 預設無網路
- **WHEN** 未開啟網路的 Agent 在 sandbox 中執行連到外部網站的指令
- **THEN** 連線失敗，錯誤回填給模型

#### Scenario: 開啟對外連線
- **WHEN** 租戶成員為 Agent 開啟對外連線，Agent 執行下載套件的指令
- **THEN** 指令可以連到外部網站，包含以網域名稱解析

#### Scenario: 不同租戶的 sandbox 互連
- **WHEN** 兩個租戶各有一個開啟對外連線的 Agent 同時執行，其中一個嘗試連到另一個的 sandbox
- **THEN** 連線失敗

#### Scenario: 連到雲端 metadata 或私有網段
- **WHEN** 開啟對外連線的 Agent 嘗試連到 `169.254.169.254`、主機的 IP、或 RFC 1918 私有位址
- **THEN** 連線失敗

### Requirement: Agent 由租戶在 console 管理
Agent SHALL 屬於一個租戶，由該租戶的成員在 Web console 建立與管理，並保存在平台資料庫中。每個 Agent MUST 具備在租戶內唯一的 `id`、顯示名稱、使用的模型、effort、系統指示與啟用的連接器清單。新增、修改、停用與刪除 MUST 在不重啟平台的情況下對之後的執行生效。

#### Scenario: 建立後立即可用
- **WHEN** 租戶成員在 console 建立 Agent，並在 Discord 把 channel 綁定到它
- **THEN** 在該 channel 提及 bot 會由新 Agent 回覆，平台不需重啟

#### Scenario: 修改指示
- **WHEN** 租戶成員修改 Agent 的指示並儲存
- **THEN** 之後開始的執行使用新的指示，已在進行的執行不受影響

#### Scenario: 設定檔仍宣告 Agent
- **WHEN** 平台設定檔中仍有 `[[agent]]` 或 `[discord]` 區塊
- **THEN** 平台拒絕啟動，並說明 Agent 與 Discord 設定改由 Web console 管理

### Requirement: 刪除後不留下 sandbox
刪除 Agent 或租戶時，系統 SHALL 移除屬於該 Agent 或該租戶的所有 sandbox container，包含進行中執行的 container 與先前殘留的 container；其他 Agent 與其他租戶的 container MUST NOT 受影響。

#### Scenario: 刪除租戶時有殘留 container
- **WHEN** 租戶 A 有一個先前中斷而殘留的 container，營運者或 owner 刪除租戶 A
- **THEN** 該 container 被移除，租戶 B 正在執行的 container 不受影響

#### Scenario: 兩個租戶有同名 Agent
- **WHEN** 租戶 A 與租戶 B 都有 Agent ID 為 `writer` 的 Agent，租戶 A 刪除自己的 `writer`
- **THEN** 只有租戶 A 的 `writer` 的 container 被移除

### Requirement: Agent 的進度顯示設定
每個 Agent SHALL 有一個進度顯示設定，值為 `off`、`delete`、`collapse`、`keep` 其中之一，決定通道中進度訊息的行為（見 discord-channel 的「執行進度訊息」與「進度訊息完成後的處理」）。新建立的 Agent 與加入此設定前就存在的 Agent MUST 預設為 `delete`。租戶成員 MUST 能在 console 修改此設定；修改 MUST 在不重啟平台的情況下對之後開始的執行生效，MUST NOT 影響其他 Agent。

#### Scenario: 既有 Agent 的預設值
- **WHEN** 平台升級到包含此設定的版本，租戶已有的 Agent 沒有設定過進度顯示
- **THEN** 這些 Agent 的進度顯示設定為 `delete`

#### Scenario: 修改後生效
- **WHEN** 租戶成員在 console 把 Agent 的進度顯示改為 `keep` 並儲存
- **THEN** 該 Agent 之後開始的執行，進度訊息在完成後保留完整步驟；同租戶其他 Agent 的設定不變

#### Scenario: 無效的值
- **WHEN** 送出的進度顯示設定不是四種值之一
- **THEN** 系統拒絕儲存並顯示驗證錯誤，原本的設定不變

#### Scenario: 其他租戶的 Agent
- **WHEN** 使用者嘗試修改不屬於自己租戶的 Agent 的進度顯示設定
- **THEN** 系統拒絕，該 Agent 的設定不變
