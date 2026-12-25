# console-two-factor Specification

## Purpose
定義 console 帳號自選的兩步驟驗證：以 TOTP 為第二因子、搭配一次性的復原碼，啟用後 Discord 與 LINE 兩個登入入口都要通過第二步才建立 session；並規範驗證失敗鎖定、停用的前置條件、secret 的保存方式，以及營運者以 CLI 查看與重設帳號 2FA。用於在 Discord 或 LINE 帳號被盜時保護 console，不影響聊天通道。

## Requirements
### Requirement: 帳號自選啟用兩步驟驗證
已登入的使用者 SHALL 能在 console 帳號頁為自己的帳號啟用以 TOTP（RFC 6238，6 位數、30 秒週期）為第二因子的兩步驟驗證。啟用時平台 MUST 產生新的 secret，以 QR code 與可手動輸入的文字顯示，並要求使用者輸入一個由該 secret 產生的正確 code 才完成啟用；未完成確認的設定 MUST NOT 影響登入，且超過 15 分鐘 MUST 失效。2FA MUST 屬於帳號，與使用者以哪一種身分登入無關。平台 MUST NOT 要求任何帳號啟用 2FA。

#### Scenario: 完成啟用
- **WHEN** 未啟用 2FA 的使用者在帳號頁開始啟用，以 authenticator app 掃描 QR code 並輸入正確的 code
- **THEN** 帳號啟用 2FA，帳號頁顯示已啟用與啟用時間，並顯示一次復原碼

#### Scenario: 確認碼錯誤
- **WHEN** 使用者在啟用流程輸入錯誤的 code
- **THEN** 平台不啟用 2FA，顯示 code 錯誤並保留目前的設定讓使用者重試

#### Scenario: 放棄啟用
- **WHEN** 使用者開始啟用後沒有輸入確認碼就離開，之後重新登入
- **THEN** 登入不需要第二步，帳號頁顯示 2FA 未啟用

#### Scenario: 未啟用的帳號
- **WHEN** 從未啟用 2FA 的帳號以 Discord 或 LINE 登入
- **THEN** 登入流程與先前相同，不要求第二步

### Requirement: 登入時的第二步
已啟用 2FA 的帳號以任一身分完成 OAuth 後，平台 SHALL 只建立一個 5 分鐘內有效、不延長的待驗證狀態，MUST NOT 建立 console session。待驗證狀態 MUST 只能開啟第二步的頁面、登出與切換語言；開啟其他 console 頁面 MUST 導回第二步，且 MUST NOT 讀取或變更任何租戶或帳號資料。使用者輸入正確的 TOTP 或一組未使用的復原碼後，平台 MUST 結束待驗證狀態並建立新的 console session。待驗證狀態過期後，使用者 MUST 重新以 OAuth 登入。staging-testing 以 CLI 為測試帳號簽發的 session 不經過第二步；測試帳號 MUST NOT 能設定 2FA，因此這個例外不會讓任何已啟用 2FA 的帳號略過第二步。

#### Scenario: 以 LINE 登入並通過第二步
- **WHEN** 已啟用 2FA、同時綁定 Discord 與 LINE 的帳號以 LINE 完成 OAuth，並在第二步輸入正確的 TOTP
- **THEN** console 進入該帳號，看到與以 Discord 登入相同的工作區

#### Scenario: 只通過 OAuth
- **WHEN** 攻擊者盜用已啟用 2FA 帳號的 Discord 身分完成 OAuth，接著直接開啟某個工作區的設定頁
- **THEN** console 導回第二步頁面，不顯示任何工作區資料

#### Scenario: 待驗證狀態過期
- **WHEN** 使用者完成 OAuth 後超過 5 分鐘才送出正確的 code
- **THEN** 平台拒絕並要求重新登入，不建立 session

#### Scenario: 同一個 code 使用兩次
- **WHEN** 一個 TOTP code 已成功用於登入，在它仍有效的時間內再被送出一次
- **THEN** 平台拒絕第二次使用

#### Scenario: 測試帳號不能啟用 2FA
- **WHEN** 測試帳號以 CLI 簽發的 session 送出開始設定 2FA 的請求
- **THEN** 平台拒絕，該帳號沒有任何 2FA 設定

### Requirement: 復原碼
啟用 2FA 時平台 SHALL 產生 10 組復原碼並只顯示一次；平台 MUST 只保存復原碼的 hash。每組復原碼 MUST 只能使用一次，可在第二步代替 TOTP。輸入復原碼時 MUST 忽略大小寫、空白與連字號。以復原碼登入後，console MUST 顯示剩餘的復原碼數量。使用者 SHALL 能在帳號頁輸入正確的 TOTP 後重新產生復原碼；重新產生後舊的復原碼 MUST 全部失效。重新產生 MUST NOT 接受以復原碼驗證。

#### Scenario: 以復原碼登入
- **WHEN** 遺失手機的使用者在第二步輸入一組未使用的復原碼
- **THEN** console 進入帳號並提示剩餘 9 組復原碼，該組復原碼之後不能再使用

#### Scenario: 重新產生
- **WHEN** 使用者在帳號頁輸入正確的 TOTP 並重新產生復原碼
- **THEN** 平台顯示一次新的 10 組復原碼，舊的復原碼無法再登入

#### Scenario: 復原碼無法再查看
- **WHEN** 使用者完成啟用後再次開啟帳號頁
- **THEN** 帳號頁只顯示剩餘復原碼數量，不顯示任何復原碼

### Requirement: 驗證失敗鎖定
平台 SHALL 以帳號為單位計算第二步與帳號頁 2FA 驗證的連續失敗次數（TOTP 與復原碼合併計算）。連續失敗 5 次時，MUST 鎖定該帳號的 2FA 驗證 15 分鐘；鎖定期間任何 code MUST 被拒絕而不檢查，並顯示剩餘的分鐘數。重新以 OAuth 登入 MUST NOT 重設失敗次數或解除鎖定。驗證成功後失敗次數歸零。

#### Scenario: 連續猜錯
- **WHEN** 已通過 OAuth 的人在第二步連續輸入 5 次錯誤的 code
- **THEN** 平台鎖定該帳號的 2FA 驗證 15 分鐘，第 6 次即使 code 正確也被拒絕

#### Scenario: 重新登入不能繞過鎖定
- **WHEN** 帳號的 2FA 驗證被鎖定，攻擊者重新完成一次 OAuth 並再次送出 code
- **THEN** 平台仍拒絕並顯示剩餘鎖定時間

### Requirement: 停用兩步驟驗證
使用者 SHALL 能在帳號頁輸入正確的 TOTP 或一組未使用的復原碼後停用自己帳號的 2FA。停用後平台 MUST 刪除該帳號的 TOTP secret 與所有復原碼。平台 MUST 在停用前檢查停用的前置條件，任一條件不滿足時 MUST 拒絕並說明原因。帳號是平台營運者時 MUST 拒絕停用，並說明需要先由營運人員撤銷營運者身分；這個檢查 MUST 與停用在同一個不可分割的操作中進行。

#### Scenario: 停用
- **WHEN** 已啟用 2FA 的使用者在帳號頁輸入正確的 TOTP 並停用
- **THEN** 帳號 2FA 變為未啟用，之後以 OAuth 登入不需要第二步

#### Scenario: 沒有正確的 code
- **WHEN** 使用者嘗試停用 2FA 但輸入錯誤的 code
- **THEN** 平台不停用，失敗計入驗證失敗次數

#### Scenario: 營運者不能停用
- **WHEN** 營運者在帳號頁輸入正確的 TOTP 並嘗試停用 2FA
- **THEN** 平台拒絕並說明營運者必須保持兩步驟驗證，2FA 維持啟用

### Requirement: 2FA 變更時其他 session 失效
帳號啟用或停用 2FA 時，平台 SHALL 讓該帳號除了目前操作的 session 以外的所有 console session 與待驗證狀態立即失效，並為目前的 session 換發新的 session id。

#### Scenario: 啟用後舊 session 失效
- **WHEN** 使用者在電腦 A 與 B 都已登入，並在 A 啟用 2FA
- **THEN** B 的下一個請求被要求重新登入，A 維持登入

### Requirement: 2FA 只保護 console
2FA SHALL 只套用於 console 登入。Discord 與 LINE 的對話、私訊、群組，以及以身分判斷成員資格的行為 MUST NOT 因帳號啟用 2FA 而改變。

#### Scenario: LINE 1:1 照常
- **WHEN** 已啟用 2FA 的 owner 在 LINE OA 1:1 傳訊
- **THEN** 訊息交給私訊工作區的 Agent，與未啟用 2FA 時相同

### Requirement: TOTP secret 的保存
平台 SHALL 以平台主金鑰加密保存 TOTP secret，且密文 MUST 綁定所屬帳號，無法用於另一個帳號。啟用完成後，平台 MUST NOT 再顯示 secret。`agentsd preflight` 的加密值檢查 MUST 涵蓋 TOTP secret。設定中的 secret 頁面 MUST NOT 被瀏覽器快取。

#### Scenario: 啟用後無法再查看 secret
- **WHEN** 已啟用 2FA 的使用者開啟帳號頁
- **THEN** 帳號頁不提供 QR code 或 secret，只能停用或重新產生復原碼

#### Scenario: preflight 檢查
- **WHEN** 營運者以錯誤的主金鑰對含有已啟用 2FA 帳號的資料庫執行 preflight
- **THEN** preflight 回報 TOTP secret 解密失敗並以非零結束

### Requirement: 營運者以 CLI 查看與重設帳號 2FA
營運者 SHALL 能以平台 CLI，透過 Discord user id、LINE user id 或帳號 id 找到帳號，並查看其 id、顯示名稱、已綁定的身分種類、2FA 狀態（未啟用、設定中，或已啟用及啟用時間與剩餘復原碼數量）與是否為平台營運者。輸出 MUST NOT 包含 secret 或復原碼。營運者 SHALL 能重設帳號的 2FA：沒有明確確認時，CLI MUST 只顯示將被重設的帳號（帳號是營運者時一併說明將撤銷營運者身分），不做任何變更；確認後平台 MUST 刪除該帳號的 TOTP secret、復原碼與失敗計數，讓該帳號所有 console session 與待驗證狀態失效，並在同一個操作中撤銷其營運者身分（若有），CLI MUST 說明營運者身分已撤銷。找不到帳號時 CLI MUST 以非零狀態結束。

#### Scenario: 遺失裝置與復原碼
- **WHEN** 營運者以使用者的 Discord user id 確認重設該帳號的 2FA
- **THEN** 該使用者下次以 Discord 或 LINE 登入時不需要第二步，可重新啟用 2FA

#### Scenario: 未確認
- **WHEN** 營運者執行重設但沒有加上確認旗標
- **THEN** CLI 印出帳號的顯示名稱與 2FA 狀態，帳號不變

#### Scenario: 找不到帳號
- **WHEN** 營運者以不屬於任何帳號的 LINE user id 執行查看或重設
- **THEN** CLI 說明找不到帳號並以非零狀態結束

#### Scenario: 重設營運者的 2FA
- **WHEN** 營運人員確認重設一個營運者帳號的 2FA
- **THEN** 該帳號的 2FA 被重設、營運者身分被撤銷，CLI 說明需要重新啟用 2FA 後再開通營運者

### Requirement: 可以搜尋到兩步驟驗證
console 搜尋 SHALL 列出帳號頁的兩步驟驗證設定，以三種介面語系的名稱與別名（例如 2FA、TOTP、驗證器、復原碼）比對，點選後前往帳號頁的兩步驟驗證區塊。

#### Scenario: 搜尋「兩步」
- **WHEN** 成員在任一 workspace 的搜尋頁搜尋「兩步」
- **THEN** 結果包含「兩步驟驗證」，位置為帳號，點選後開啟帳號頁的兩步驟驗證區塊

