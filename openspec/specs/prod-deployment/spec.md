# prod-deployment Specification

## Purpose
規定營運者以 repo 內的部署工具更新 prod 的行為：只部署 main 上的版本、不打斷進行中的執行、失敗時自動回到部署前的狀態，並留下可追查的紀錄。

## Requirements

### Requirement: 只部署 main 上的版本
部署工具 SHALL 只接受 `origin/main` 上的 commit。工具 MUST 從該 commit 匯出的乾淨 source tree 建置，MUST NOT 使用營運者的工作目錄或其他分支。部署完成後，prod MUST 記錄正在執行的 commit。

#### Scenario: 不在 main 上的 commit
- **WHEN** 營運者以一個只存在於 feature 分支的 commit 執行部署
- **THEN** 工具拒絕部署並說明原因，prod 不變

#### Scenario: 記錄部署的版本
- **WHEN** 部署 main 上的 commit 成功
- **THEN** prod 記錄的執行版本為該 commit

### Requirement: 建置前先做供應鏈稽核
部署工具 MUST 在建置前執行依賴的供應鏈稽核（advisory、來源、授權）。稽核失敗時 MUST 中止部署，prod 不變。

#### Scenario: 稽核失敗
- **WHEN** 要部署的版本有未處理的安全 advisory
- **THEN** 部署中止，prod 繼續執行原本的版本

### Requirement: 等 worker 閒置才重啟
部署工具 SHALL 等到 worker 沒有進行中的執行、也沒有正在分派的 inbound 事件時，才重啟 worker。等待超過上限（預設 15 分鐘，可調整）時 MUST 中止部署且不重啟，prod 繼續執行原本的版本。不可能仍在進行的過期執行紀錄（開始時間早於執行時限）MUST NOT 讓部署無限等待。

#### Scenario: 有執行進行中
- **WHEN** 營運者部署時，有一個執行已進行 40 秒
- **THEN** 工具等到該執行結束才重啟 worker，該執行的回覆照常送出

#### Scenario: 等待逾時
- **WHEN** worker 在等待上限內一直沒有閒置
- **THEN** 工具中止部署並說明原因，prod 繼續執行原本的版本

#### Scenario: 殘留的執行紀錄
- **WHEN** 資料庫中有一筆因程序崩潰而停在「進行中」、開始時間超過執行時限的紀錄
- **THEN** 工具不因這筆紀錄等待

### Requirement: 部署前備份並在失敗時回滾
部署工具 MUST 在替換前備份資料庫與目前的 binary，並記錄備份位置。新版本在時限內沒有成功啟動時，工具 MUST 同時還原 binary 與資料庫，重新啟動原版本，並回報部署失敗。

#### Scenario: 新版本無法啟動
- **WHEN** 新版本啟動失敗
- **THEN** 工具還原 binary 與資料庫並重啟原版本，回報失敗與原因

#### Scenario: 新版本正常啟動
- **WHEN** 新版本在時限內啟動並開始服務
- **THEN** 工具不回滾，並列出備份位置供日後手動回滾

### Requirement: 只重啟需要重啟的服務
部署工具 SHALL 預設只重啟 worker，接收元件保持運作。營運者明確要求時，工具 MUST 也重啟接收元件；接收元件的重啟 MUST 在 worker 成功啟動之後進行。

#### Scenario: 只更新 worker
- **WHEN** 營運者以預設選項部署
- **THEN** 部署期間接收元件不中斷，Discord bot 保持上線

#### Scenario: 同時更新接收元件
- **WHEN** 營運者要求一併重啟接收元件
- **THEN** worker 啟動成功後才重啟接收元件

### Requirement: 只建置不切換
營運者 SHALL 能只建置並放置新版本而不重啟任何服務，之後再執行切換。

#### Scenario: 先建置後切換
- **WHEN** 營運者先以只建置的方式執行，再以同一個 commit 執行部署
- **THEN** 第二次不重新建置，直接進入等待閒置與切換
