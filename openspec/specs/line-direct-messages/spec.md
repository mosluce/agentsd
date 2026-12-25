# line-direct-messages Specification

## Purpose
讓租戶 owner 把自己的 LINE 帳號連結到租戶，並在與平台共用 LINE OA 的 1:1 對話中，和租戶的預設 Agent 對話；未連結或沒有權限的使用者不會啟動任何執行。

## Requirements

### Requirement: 1:1 訊息交給租戶的預設 Agent
LINE 使用者在 1:1 中的訊息 SHALL 依其 LINE 身分所屬的帳號決定租戶：候選為該帳號擔任 owner 且未停權的租戶。候選只有一個時交給它；有多個時交給帳號的私訊工作區；沒有選定、或選定的不在候選中時，系統 MUST 以 reply 回覆需要先在 console 選擇私訊工作區並附連結，MUST NOT 啟動執行。帳號沒有任何候選時，系統 MUST 回覆沒有權限，MUST NOT 啟動執行。決定租戶後，訊息交給該租戶的預設 Agent；租戶沒有預設 Agent 或預設 Agent 已停用時，系統 MUST 回覆說明原因，不啟動執行。只有附件、沒有文字的訊息 MUST NOT 觸發執行，由同一位使用者 5 分鐘內的下一則文字訊息帶入。

#### Scenario: owner 在 1:1 傳訊
- **WHEN** LINE 身分屬於租戶 A 唯一 owner 帳號的使用者在 1:1 傳訊，租戶 A 已設定預設 Agent
- **THEN** 預設 Agent 處理該訊息，結果送回 1:1

#### Scenario: 擁有多個工作區
- **WHEN** 擔任租戶 A 與 B owner 的帳號已把私訊工作區設為 B，在 LINE 1:1 傳訊
- **THEN** 訊息交給 B 的預設 Agent

#### Scenario: 擁有多個工作區但未選定
- **WHEN** 擔任租戶 A 與 B owner、尚未設定私訊工作區的帳號在 LINE 1:1 傳訊
- **THEN** 系統回覆需要先在 console 選擇私訊工作區並附連結，不啟動執行、不產生用量

#### Scenario: owner 身分被移除
- **WHEN** 帳號轉移 owner 後成為 admin、不再是任何租戶的 owner，之後在 1:1 傳訊
- **THEN** 系統不啟動執行，回覆沒有權限；先前的對話歷史保留

#### Scenario: 先傳圖再傳文字
- **WHEN** owner 在 1:1 傳了一張圖片，接著傳「這張是什麼」
- **THEN** 只啟動一次執行，附件包含該圖片

### Requirement: 未連結的使用者
LINE 身分不屬於任何帳號的使用者加 OA 好友或在 1:1 傳訊時，系統 SHALL 以 reply 回覆一則說明（OA 是工作區的 AI 同事；要在 1:1 交辦，請用 LINE 登入 console 或在帳號頁綁定 LINE），每位使用者每 24 小時最多一次，MUST NOT 啟動執行，也 MUST NOT 保存訊息內容。

#### Scenario: 陌生人加好友
- **WHEN** 一位 LINE 身分不屬於任何帳號的使用者加 OA 好友並傳了三則訊息
- **THEN** 該使用者只收到一則說明，三則訊息都不啟動執行

#### Scenario: 用 LINE 登入後就能交辦
- **WHEN** 收到說明的使用者以 LINE 登入 console、兌換邀請碼成為租戶 A 的 owner 並設定預設 Agent，之後在 1:1 傳訊
- **THEN** 訊息交給租戶 A 的預設 Agent，不需要任何連結碼

### Requirement: 1:1 對話延續與重置
每個 LINE 使用者與其訊息所交給的租戶的預設 Agent 之間 SHALL 構成一條持續的對話，後續的 1:1 訊息延續同一條對話的歷史；私訊工作區改到另一個租戶時，該租戶有自己的對話，改回時延續原本的對話。使用者在 1:1 送出「/new」時，系統 MUST 讓之後的訊息從空白歷史開始，舊歷史保留，並回覆已開始新對話。LINE 的 1:1 對話與同一個帳號的 Discord 私訊對話 MUST 互相獨立。

#### Scenario: 延續與重置
- **WHEN** owner 在 1:1 先後問了兩個相關問題，接著送出「/new」，再問第三個問題
- **THEN** 第二次執行包含第一次的歷史，第三次執行不包含先前的歷史

#### Scenario: 與 Discord 私訊互相獨立
- **WHEN** 同一個帳號在 Discord 私訊與 LINE 1:1 各有一段對話
- **THEN** 兩邊的執行各自只包含自己那一邊的歷史
