# google-drive-connector Specification

## Purpose
讓 Agent 在使用者明確授權的範圍內存取 Google Drive 檔案：workspace 成員在 console 的 Agent「Google 服務」分頁為 Agent 啟用並授權（只用 `drive.file` scope），以 Google Picker 選取可存取的檔案並管理可存取清單，Agent 透過由平台執行的 Drive 工具讀寫這些檔案，Google 憑證只留在平台。

## Requirements

### Requirement: 以最小權限授權 Drive
Drive 連接器 SHALL 只申請 `drive.file` scope（及登入識別所需的最小 scope）。系統 MUST NOT 申請 `drive`、`drive.readonly` 等可存取使用者全部檔案的 scope。

#### Scenario: OAuth 同意畫面
- **WHEN** 管理者開始為 Agent 授權 Drive
- **THEN** Google 同意畫面只列出 `drive.file` 相關權限

### Requirement: 以 Picker 選取可存取的檔案
完成 OAuth 後，系統 SHALL 顯示 Google Picker 讓使用者選取檔案或資料夾。被選取的檔案與資料夾 MUST 加入該 Agent 的可存取清單。已授權的 Agent，成員 MUST 能在 console 的「Google 服務」分頁再次開啟 Picker 追加檔案或資料夾。選取完成或取消後 MUST 提供回到該 Agent「Google 服務」分頁的連結。

#### Scenario: 選取檔案
- **WHEN** 使用者在 Picker 中選取兩個檔案並確認
- **THEN** 兩個檔案加入該 Agent 的可存取清單，頁面顯示完成並提供回到 console 的連結

#### Scenario: 選取資料夾
- **WHEN** 使用者在 Picker 中選取資料夾「訂單」並確認
- **THEN** 「訂單」以資料夾的形式加入該 Agent 的可存取清單

#### Scenario: 追加檔案
- **WHEN** 成員在已授權 Drive 的 Agent 的「Google 服務」分頁按下新增檔案
- **THEN** 系統開啟 Picker，新選取的檔案加入既有清單，原有檔案保留

### Requirement: 撤銷 Drive 授權
租戶成員 SHALL 能在 console 的「Google 服務」分頁撤銷 Agent 的 Drive 授權。撤銷後系統 MUST 刪除該 Agent 保存的 Google 憑證與可存取清單、向 Google 撤銷該 token，並停用該 Agent 的 Drive 連接器。

#### Scenario: 撤銷授權
- **WHEN** 成員在 Agent A 的「Google 服務」分頁中斷 Google Drive 連接
- **THEN** Agent A 的 Drive 工具不再可用，資料庫中不再有其 Google 憑證與可存取清單，Agent A 的 Drive 連接器為停用

#### Scenario: refresh token 失效
- **WHEN** Google 回報 refresh token 已失效或被使用者撤銷
- **THEN** 工具呼叫回報需要重新授權，並提示請 workspace 成員在 console 搜尋「<Agent 名稱> Google 服務」重新連接

### Requirement: Drive 工具
已授權 Drive 的 Agent 在執行時 SHALL 可使用以下工具：列出可存取的檔案與資料夾、查看檔案結構、讀取檔案內容（Google 文件格式轉為文字匯出，可指定工作表、範圍、分段與關鍵字篩選）、建立新檔案（可指定存放的資料夾與子路徑）、更新可存取的檔案內容、把可存取的檔案下載到 Agent 的 workspace、把 workspace 中的檔案上傳到 Drive。這些工具對 Google 的請求 MUST 由平台執行，MUST NOT 在 Agent 的 sandbox 中執行；下載與上傳時，只有讀寫 workspace 檔案的動作在 Agent 的 sandbox 中進行。工具 MUST 只能操作該 Agent 可存取清單中的檔案與資料夾，以及由該 Agent 透過連接器建立的檔案與資料夾。

#### Scenario: 讀取已選取的 Google 文件
- **WHEN** Agent 呼叫讀取工具，目標是可存取清單中的 Google 文件
- **THEN** 工具回傳該文件的文字內容

#### Scenario: 讀取未授權檔案
- **WHEN** Agent 呼叫讀取工具，目標檔案 id 不在可存取清單中
- **THEN** 工具回傳「檔案未授權」錯誤，提示可請 workspace 成員在 console 搜尋「<Agent 名稱> Google 服務」新增檔案，且不向 Google 請求該檔案

#### Scenario: 建立檔案
- **WHEN** Agent 呼叫建立工具建立一份文字檔，未指定資料夾
- **THEN** 檔案建立於使用者 Drive 的根目錄，並自動加入該 Agent 的可存取清單

#### Scenario: 列出可存取項目
- **WHEN** 可存取清單中有一個檔案與一個資料夾，Agent 呼叫列出工具
- **THEN** 結果包含兩者，並標示各自是檔案還是資料夾

#### Scenario: 對資料夾讀寫內容
- **WHEN** Agent 對可存取清單中的資料夾呼叫讀取、查看結構、更新或下載工具
- **THEN** 工具回傳「目標是資料夾」的錯誤，且不向 Google 下載或上傳內容

#### Scenario: 尚未授權
- **WHEN** Agent 啟用了 Drive 連接器但尚未完成授權，模型呼叫 Drive 工具
- **THEN** 工具回傳需要授權的錯誤，並提示請 workspace 成員在 console 搜尋「<Agent 名稱> Google 服務」連接 Google Drive

#### Scenario: 讀取二進位檔
- **WHEN** Agent 以讀取工具讀取可存取清單中的 xlsx 檔
- **THEN** 工具回傳「檔案是二進位格式」的錯誤，並提示改用下載工具把檔案放進 workspace 處理

#### Scenario: 查看未授權檔案的結構
- **WHEN** Agent 對不在可存取清單中的檔案 id 呼叫查看結構工具
- **THEN** 工具回傳「檔案未授權」錯誤，且不向 Google 請求該檔案

### Requirement: Google 憑證不暴露給 Agent
Google 的 access token 與 refresh token SHALL 只由平台保存與使用。Agent 的 sandbox（環境變數、檔案系統）、模型的輸入內容與工具結果中 MUST NOT 出現 Google 憑證。refresh token MUST 以架設者提供的主金鑰加密後保存。

#### Scenario: 檢查執行環境
- **WHEN** Agent 執行中檢視其 sandbox 內的檔案系統與環境變數
- **THEN** 找不到任何 Google access token 或 refresh token

#### Scenario: 檢查模型輸入
- **WHEN** Agent 使用 Drive 工具讀取檔案後，檢視該次送給模型的完整內容
- **THEN** 其中只有檔案內容與中繼資料，沒有任何 Google 憑證

### Requirement: 引導使用者啟用 Drive
平台已設定 Google Drive、但 Agent 未啟用 Drive 連接器時，Agent SHALL 知道平台提供 Google Drive：使用者要求處理 Google Drive 的檔案時，Agent MUST 告知可請 workspace 成員在 console 搜尋「<Agent 名稱> Google 服務」，在該頁連接 Google Drive 並選取檔案，MUST NOT 宣稱平台無法連接 Google Drive，MUST NOT 提供網址或 slash command。平台未設定 Google Drive 時，Agent MUST NOT 提及連接 Google Drive 的方式。

#### Scenario: 使用者要求使用 Drive
- **WHEN** 平台已設定 Google Drive，使用者向未啟用 Drive 連接器的 Agent「行銷助理」說「我要使用 google drive」
- **THEN** Agent 回覆可請 workspace 成員在 console 搜尋「行銷助理 Google 服務」，連接 Google Drive 後選取要讓它存取的檔案

#### Scenario: 平台沒有 Drive
- **WHEN** 平台沒有設定 Google Drive，使用者向 Agent 要求使用 Google Drive
- **THEN** Agent 的回覆不提及 console 的 Google 服務設定或任何連接方式

#### Scenario: 已啟用連接器
- **WHEN** Agent 已啟用 Drive 連接器
- **THEN** Agent 透過 Drive 工具處理檔案，沒有額外的啟用說明；尚未授權時依「Drive 工具」的「尚未授權」情境回覆

### Requirement: 從 console 發起 Drive 授權
租戶成員 SHALL 能在 console 的 Agent「Google 服務」分頁為該 Agent 發起 Drive 授權。系統 MUST 先為 Agent 啟用 Drive 連接器（不改變 Agent 的其他設定，包含停用狀態），再把成員導向 Google OAuth 流程；授權完成後接著開啟 Picker。流程完成、取消或失敗時，MUST 把成員帶回該 Agent 的「Google 服務」分頁並顯示結果。

#### Scenario: 發起授權
- **WHEN** 成員在 Agent A 的「Google 服務」分頁按下連接 Google Drive
- **THEN** Agent A 的 Drive 連接器被啟用，成員被導向 Google 同意畫面，完成後的授權歸屬於 Agent A

#### Scenario: 已停用的 Agent
- **WHEN** 成員為已停用的 Agent A 連接 Google Drive
- **THEN** Agent A 的 Drive 連接器被啟用並進入授權流程，Agent A 仍維持停用

#### Scenario: 取消授權
- **WHEN** 成員在 Google 同意畫面按下取消
- **THEN** 成員回到 Agent A 的「Google 服務」分頁，看到 Google Drive 尚未連接的訊息

#### Scenario: 授權連結過期或被竄改
- **WHEN** 有人開啟已過期或簽章無效的授權連結
- **THEN** 系統拒絕並顯示連結無效，不啟動 OAuth 流程

#### Scenario: 其他租戶的 Agent
- **WHEN** 成員以其他租戶的 Agent id 送出連接請求
- **THEN** 系統回應 404，該 Agent 不受影響

### Requirement: 管理可存取的檔案
租戶成員 SHALL 能在 Agent 的「Google 服務」分頁查看該 Agent 的 Drive 可存取清單，每個項目顯示名稱、類型（檔案或資料夾）、來源（使用者選取或 Agent 建立）、加入時間與在 Google Drive 開啟的連結。頁面 MUST 說明選取資料夾讓 Agent 可以把檔案存進該資料夾，但不讓 Agent 讀取資料夾中原有的檔案。成員 MUST 能選取一或多個項目並從清單移除；移除只讓該 Agent 無法再透過 Drive 工具存取，MUST NOT 刪除或修改 Google Drive 上的檔案或資料夾，頁面 MUST 說明這一點。

清單 MUST 分頁，每頁最多 25 個項目，並顯示目前頁碼、總頁數、該 Agent 清單的總項目數與符合目前條件的項目數；不是第一頁時 MUST 提供上一頁的連結，不是最後一頁時 MUST 提供下一頁的連結。成員 MUST 能用以下條件縮小與排列清單，條件可同時使用：

- 檔名搜尋：名稱包含輸入文字的項目，英文字母不分大小寫；輸入中的 `%`、`_` 等字元按字面比對。
- 類型篩選：全部、只看檔案、只看資料夾。
- 排序：加入時間新到舊、加入時間舊到新、檔名 A→Z、檔名 Z→A。預設為加入時間新到舊。排序值相同的項目 MUST 有固定順序，翻頁時不會重複或遺漏。

搜尋、篩選、排序與頁碼 MUST 放在頁面網址，重新整理或分享網址會看到同一個檢視；不使用 JavaScript 也 MUST 能操作。套用條件後 MUST 從第一頁開始，並提供清除條件、回到預設檢視的方式。網址中無法辨識的類型或排序值 MUST 以預設值處理；頁碼不是正整數時 MUST 顯示第一頁，超過最後一頁時 MUST 顯示最後一頁；這些情況都不顯示錯誤。清單本身為空與沒有項目符合條件 MUST 顯示不同的說明，後者 MUST 提供清除條件的方式。分頁、搜尋與篩選只影響 console 的顯示，MUST NOT 改變 Agent 可存取的範圍，也 MUST NOT 呼叫 Google API。

從清單移除項目後，頁面 MUST 回到移除前的搜尋、篩選、排序與頁碼；該頁已沒有項目時 MUST 顯示仍有項目的最後一頁。

#### Scenario: 查看清單
- **WHEN** Agent A 的可存取清單中有一個選取的檔案、一個選取的資料夾與一個 Agent 建立的檔案，成員開啟 Agent A 的「Google 服務」分頁
- **THEN** 頁面依加入時間新到舊列出三個項目的名稱、類型、來源、加入時間與在 Google Drive 開啟的連結，顯示共 3 個項目，並顯示資料夾權限範圍的說明

#### Scenario: 分頁
- **WHEN** Agent A 的可存取清單有 60 個項目，成員開啟「Google 服務」分頁
- **THEN** 頁面顯示加入時間最新的 25 個項目、「第 1 / 3 頁」、共 60 個項目與下一頁連結，沒有上一頁連結；前往第 3 頁時顯示最舊的 10 個項目與上一頁連結，沒有下一頁連結

#### Scenario: 檔名搜尋
- **WHEN** 清單中有「週報表.xlsx」、「Monthly Report」與「會議紀錄」，成員以檔名「report」搜尋
- **THEN** 只列出「Monthly Report」，顯示符合 1 個、總數 3 個；以「報表」搜尋時只列出「週報表.xlsx」

#### Scenario: 搜尋字元按字面比對
- **WHEN** 清單中有「100%_done」與「100 done」，成員以檔名「%_」搜尋
- **THEN** 只列出「100%_done」

#### Scenario: 類型篩選
- **WHEN** 清單中有兩個檔案與一個資料夾，成員選擇只看資料夾
- **THEN** 只列出該資料夾；與檔名搜尋同時使用時，只列出同時符合兩個條件的項目

#### Scenario: 排序
- **WHEN** 成員選擇檔名 A→Z
- **THEN** 清單依名稱排序（英文字母不分大小寫），名稱相同的項目順序固定；選擇加入時間舊到新時，最早加入的項目排在第一頁最前面

#### Scenario: 套用條件回到第一頁
- **WHEN** 成員在第 3 頁改變搜尋文字並套用
- **THEN** 頁面顯示符合新條件的第 1 頁

#### Scenario: 網址保留檢視
- **WHEN** 成員以搜尋「報表」、只看檔案、檔名 Z→A 瀏覽到第 2 頁後重新整理頁面
- **THEN** 頁面顯示相同條件的第 2 頁，表單保留這些條件的值

#### Scenario: 無效的參數
- **WHEN** 網址中的排序值無法辨識、類型值無法辨識、頁碼為 0 或非數字
- **THEN** 頁面以預設排序、全部類型與第 1 頁顯示，不顯示錯誤

#### Scenario: 頁碼超過範圍
- **WHEN** 清單有 30 個項目，成員開啟第 9 頁的網址
- **THEN** 頁面顯示第 2 頁（最後一頁）的項目

#### Scenario: 沒有符合的項目
- **WHEN** 清單有項目，但沒有項目符合成員的搜尋
- **THEN** 頁面顯示沒有符合條件的項目與清除條件的連結，而不是清單為空的說明；「新增檔案或資料夾」仍可使用

#### Scenario: 清除條件
- **WHEN** 成員在有搜尋與篩選條件時按下清除
- **THEN** 頁面回到預設排序、全部類型、無搜尋的第 1 頁

#### Scenario: 移除檔案
- **WHEN** 成員勾選檔案 F 並按下移除
- **THEN** F 不再出現在清單中，之後 Agent A 以 Drive 工具讀取 F 會得到「檔案未授權」錯誤，Google Drive 上的 F 仍在

#### Scenario: 移除後保留檢視
- **WHEN** 成員在搜尋「報表」、檔名 A→Z 的第 2 頁移除一個項目
- **THEN** 頁面回到搜尋「報表」、檔名 A→Z 的第 2 頁並顯示移除結果；若第 2 頁因此沒有項目，則顯示第 1 頁

#### Scenario: 移除資料夾
- **WHEN** 成員把資料夾 D 從清單移除
- **THEN** 之後 Agent A 指定 D 建立檔案會得到「未授權」錯誤，Google Drive 上的 D 與其內容不變，之前存進 D 且仍在清單中的檔案 Agent A 仍可存取

#### Scenario: 移除後再加入
- **WHEN** 成員移除檔案 F 後，以 Picker 再次選取 F
- **THEN** F 重新出現在清單中，Agent A 可以再次存取

#### Scenario: 移除不屬於該 Agent 的檔案
- **WHEN** 成員送出的移除請求包含不在 Agent A 清單中的檔案 id（例如 Agent B 的檔案）
- **THEN** 該 id 被忽略，Agent B 的清單不受影響

#### Scenario: 清單只含該 Agent 的項目
- **WHEN** Agent A 與 Agent B 的清單各有名稱含「報表」的項目，成員在 Agent A 的分頁搜尋「報表」
- **THEN** 只列出 Agent A 的項目，總數與符合數只計算 Agent A 的清單

#### Scenario: 不影響 Agent 工具
- **WHEN** 成員在 console 以任何條件瀏覽清單後，Agent A 使用 Drive 列出檔案工具
- **THEN** 工具回傳 Agent A 的完整可存取清單，內容與順序和沒有瀏覽時相同

### Requirement: 將檔案建立在指定資料夾
建立檔案時，Agent SHALL 能指定一個可存取清單中的資料夾作為存放位置，也能另外指定一段相對路徑。系統 MUST 在該資料夾（或未指定資料夾時在根目錄）底下逐層找到或建立路徑中的子資料夾，再把檔案建在最底層。Agent 建立的子資料夾 MUST 加入可存取清單，來源為 Agent 建立。指定的資料夾不在清單中，或不是資料夾時，MUST 回傳錯誤且不建立任何東西。

#### Scenario: 存到使用者選取的資料夾
- **WHEN** 資料夾「訂單」在 Agent 的可存取清單中，Agent 建立檔案並指定該資料夾
- **THEN** 檔案建立在 Google Drive 的「訂單」資料夾中，並加入可存取清單

#### Scenario: 存到子路徑
- **WHEN** Agent 指定資料夾「訂單」與路徑 `2026-11/報表` 建立檔案，而「訂單」下還沒有 `2026-11`
- **THEN** 系統在「訂單」下建立 `2026-11`，再在其下建立 `報表`，檔案建立在 `報表` 中，兩個新資料夾與檔案都以「Agent 建立」加入可存取清單

#### Scenario: 重複使用 Agent 建立的子資料夾
- **WHEN** Agent 之前已經以路徑 `2026-11/報表` 建立過檔案，現在以相同資料夾與路徑再建立另一個檔案
- **THEN** 新檔案建立在既有的 `報表` 資料夾中，不建立重複的同名資料夾

#### Scenario: 只指定路徑
- **WHEN** Agent 未指定資料夾，只以路徑 `週報` 建立檔案
- **THEN** 系統在使用者 Drive 根目錄下找到或建立 Agent 的 `週報` 資料夾，並把檔案建在其中

#### Scenario: 指定未授權的資料夾
- **WHEN** Agent 指定一個不在可存取清單中的資料夾 id 建立檔案
- **THEN** 工具回傳「未授權」錯誤，提示可請 workspace 成員在 console 搜尋「<Agent 名稱> Google 服務」新增資料夾，且不向 Google 建立任何檔案或資料夾

#### Scenario: 指定的 id 不是資料夾
- **WHEN** Agent 把一個可存取的一般檔案 id 當成資料夾來建立檔案
- **THEN** 工具回傳參數錯誤，不建立任何東西

#### Scenario: 不合法的路徑
- **WHEN** Agent 提供的路徑在兩個 `/` 之間有空的段落（例如 `a//b`、`a/ /b`）、含 `.` 或 `..`，或層數超過上限
- **THEN** 工具回傳參數錯誤，不向 Google 建立任何東西

#### Scenario: 路徑前後的斜線
- **WHEN** Agent 提供的路徑前後帶有 `/` 或空白（例如 `/週報/`），或整段只有 `/` 或是空字串
- **THEN** 系統忽略前後的 `/` 與空白：`/週報/` 等同 `週報`；只有 `/` 或空字串則等同沒有指定路徑

### Requirement: 選取資料夾不開放讀取其原有內容
使用者選取資料夾 SHALL 只讓 Agent 能把新檔案建在該資料夾（及其下 Agent 建立的子資料夾）中。資料夾中原有、未被個別選取的檔案 MUST NOT 因此加入可存取清單，Agent MUST NOT 能透過 Drive 工具列出或讀取它們。

#### Scenario: 資料夾中的既有檔案
- **WHEN** 使用者選取資料夾「訂單」，其中原本有檔案 X，X 未被個別選取
- **THEN** Agent 列出可存取項目時看不到 X，以 X 的 id 讀取時得到「檔案未授權」錯誤

### Requirement: 下載檔案到 workspace
Agent SHALL 能把可存取清單中的檔案下載到自己的 workspace，工具回傳檔案在 sandbox 中的路徑。非 Google 格式的檔案 MUST 原樣下載（內容逐 byte 相同）；Google 文件、試算表、簡報 MUST 分別匯出成 docx、xlsx、pptx。未指定路徑時，檔案 MUST 存到 `/workspace/drive/<file_id>/<檔名>`，已存在的同名檔案會被覆蓋。超過大小上限的檔案 MUST 回傳錯誤，且不寫入 workspace。

#### Scenario: 下載選取的 xlsx
- **WHEN** Agent 下載 Picker 選取的「系統範本.xlsx」，未指定路徑
- **THEN** workspace 中出現 `/workspace/drive/<file_id>/系統範本.xlsx`，內容與 Drive 上的檔案逐 byte 相同，工具回傳該路徑

#### Scenario: 下載 Google 試算表
- **WHEN** Agent 下載可存取清單中的 Google 試算表「預算」
- **THEN** workspace 中出現 `預算.xlsx`，是該試算表匯出的 xlsx

#### Scenario: 指定下載路徑
- **WHEN** Agent 下載檔案並指定路徑 `/workspace/templates/order.xlsx`
- **THEN** 檔案存到該路徑，缺少的上層目錄會自動建立

#### Scenario: 檔名含特殊字元
- **WHEN** Drive 上的檔名含有 `/` 或以 `.` 開頭
- **THEN** 預設路徑中的檔名經過替換，仍然落在 `/workspace/drive/<file_id>/` 底下

#### Scenario: 檔案過大
- **WHEN** 要下載的檔案大於大小上限
- **THEN** 工具回傳大小超過上限的錯誤，workspace 中沒有寫入任何內容

### Requirement: 從 workspace 上傳檔案
Agent SHALL 能把 workspace 中的檔案上傳到 Drive，內容 MUST 原樣保存。存放位置的指定方式與規則和建立檔案相同（資料夾、子路徑），新檔 MUST 以「Agent 建立」加入可存取清單。未指定檔名時使用 workspace 中的檔名。上傳 SHALL 能選擇轉成 Google 格式（xlsx/csv 轉試算表、docx/txt 轉文件、pptx 轉簡報），也 SHALL 能指定一個可存取的非 Google 格式檔案，以上傳的內容取代其內容。

#### Scenario: 上傳產出的 xlsx
- **WHEN** Agent 在 sandbox 中產出 `/workspace/out/訂貨單匯入.xlsx`，上傳並指定資料夾「訂單」
- **THEN** Drive 的「訂單」資料夾中出現 `訂貨單匯入.xlsx`，類型仍是 xlsx，內容與 workspace 中的檔案逐 byte 相同，並以「Agent 建立」加入可存取清單

#### Scenario: 上傳並轉成 Google 試算表
- **WHEN** Agent 上傳 xlsx 並要求轉成 Google 格式
- **THEN** Drive 中建立一份 Google 試算表

#### Scenario: 取代既有檔案的內容
- **WHEN** Agent 上傳 workspace 中的 xlsx，並指定可存取清單中一個 xlsx 檔的 id 作為取代對象
- **THEN** 該檔案的內容換成上傳的內容，檔案 id 不變

#### Scenario: 取代 Google 格式檔案
- **WHEN** Agent 指定一份 Google 試算表作為取代對象上傳 xlsx
- **THEN** 工具回傳參數錯誤，不向 Google 上傳任何內容

#### Scenario: 取代未授權檔案
- **WHEN** Agent 指定的取代對象不在可存取清單中
- **THEN** 工具回傳「檔案未授權」錯誤，不讀取 workspace 檔案，也不向 Google 上傳

#### Scenario: workspace 檔案不存在或過大
- **WHEN** 指定的 workspace 檔案不存在、是目錄，或大於大小上限
- **THEN** 工具回傳對應的錯誤，不向 Google 上傳任何內容

### Requirement: 傳輸限於 workspace
下載與上傳指定的 workspace 路徑 MUST 是絕對路徑，且在 sandbox 中解析 symlink 之後仍位於 `/workspace` 底下；否則 MUST 回傳錯誤，不寫入檔案也不上傳。平台主機上的檔案 MUST NOT 能經由這兩個工具讀取或寫入。

#### Scenario: 路徑在 workspace 之外
- **WHEN** Agent 以 `/etc/passwd` 或 `/workspace/../etc/passwd` 作為上傳路徑
- **THEN** 工具回傳路徑必須位於 `/workspace` 底下的錯誤，不向 Google 上傳

#### Scenario: symlink 指向 workspace 之外
- **WHEN** Agent 建立 symlink `/workspace/x.xlsx` 指向 `/etc/hostname`，再上傳 `/workspace/x.xlsx`
- **THEN** 工具回傳路徑在 `/workspace` 之外的錯誤，不向 Google 上傳

#### Scenario: 下載到 workspace 之外
- **WHEN** Agent 指定下載路徑 `/tmp/a.xlsx`
- **THEN** 工具回傳路徑錯誤，不向 Google 下載

### Requirement: 二進位檔不以文字覆寫
更新工具 SHALL 只接受目標為 Google 文件、Google 試算表或文字類檔案（`text/*`、JSON、XML）。目標為其他類型（例如 xlsx、pdf、圖片）時，MUST 回傳錯誤並提示改用上傳工具，且 MUST NOT 向 Google 上傳任何內容。

#### Scenario: 以文字更新 xlsx
- **WHEN** Agent 對可存取清單中的 xlsx 呼叫更新工具並傳入 CSV 文字
- **THEN** 工具回傳「目標是二進位檔，請改用上傳工具」的錯誤，Drive 上的 xlsx 不變

#### Scenario: 更新文字檔
- **WHEN** Agent 對可存取清單中的 `notes.txt` 呼叫更新工具
- **THEN** 檔案內容被取代，行為與現在相同

### Requirement: 查看檔案結構
Agent SHALL 能查看可存取檔案的結構而不取得其內容。結果 MUST 包含檔名、檔案類型與最後修改時間。Google 試算表 MUST 列出每個工作表的名稱、有資料的列數與欄數，以及第一列的內容；其他可讀成文字的檔案 MUST 回傳總行數與字元數；二進位檔 MUST 回傳大小並提示改用下載工具。

#### Scenario: 查看多工作表的試算表
- **WHEN** Agent 查看一份有「訂單」「客戶」兩個工作表的 Google 試算表
- **THEN** 結果列出兩個工作表的名稱、各自有資料的列數與欄數、各自第一列的內容，不包含其他列

#### Scenario: 查看 Google 文件
- **WHEN** Agent 查看一份 300 行的 Google 文件
- **THEN** 結果包含總行數 300、字元數與最後修改時間，不包含文件內容

#### Scenario: 查看二進位檔
- **WHEN** Agent 查看可存取清單中的 xlsx 檔
- **THEN** 結果包含檔案大小，並提示用下載工具把檔案放進 workspace 處理

### Requirement: 讀取試算表的指定工作表與範圍
讀取 Google 試算表時，Agent SHALL 能以工作表名稱指定工作表，並以 A1 表示法指定範圍；未指定工作表時讀取第一個工作表。讀取結果 MUST 標示讀的是哪個工作表，並列出該試算表所有工作表的名稱。工作表與範圍參數只適用於 Google 試算表，用在其他檔案 MUST 回傳參數錯誤。

#### Scenario: 指定工作表
- **WHEN** Agent 讀取試算表並指定工作表「客戶」
- **THEN** 工具回傳「客戶」工作表的內容，而不是第一個工作表

#### Scenario: 指定範圍
- **WHEN** Agent 讀取試算表並指定範圍 `A1:C20`
- **THEN** 工具只回傳 A 到 C 欄、第 1 到第 20 列的內容

#### Scenario: 工作表不存在
- **WHEN** Agent 指定的工作表名稱不在該試算表中
- **THEN** 工具回傳錯誤，並列出該試算表現有的工作表名稱

#### Scenario: 對 Google 文件指定工作表
- **WHEN** Agent 讀取 Google 文件並指定工作表或範圍
- **THEN** 工具回傳參數錯誤，說明這兩個參數只適用於 Google 試算表

### Requirement: 分段讀取
Agent SHALL 能以起始編號與數量讀取檔案的一部分：試算表以列為單位（編號與試算表的列號一致），其他文字檔以行為單位，編號從 1 開始。分段參數 MUST NOT 與範圍參數同時使用。讀取試算表的非第一列片段時，結果 MUST 附上第一列（標題列）。

#### Scenario: 讀取試算表中間的列
- **WHEN** Agent 讀取一份 558 列的試算表，起始 200、數量 50
- **THEN** 工具回傳第 1 列與第 200 到第 249 列，每列附列號

#### Scenario: 讀取文字檔後半段
- **WHEN** Agent 讀取一份 300 行的 Google 文件，起始 251、未指定數量
- **THEN** 工具回傳第 251 到第 300 行，每行附行號

#### Scenario: 同時指定範圍與分段
- **WHEN** Agent 同時指定範圍與起始編號
- **THEN** 工具回傳參數錯誤

### Requirement: 關鍵字篩選讀取
Agent SHALL 能提供一個或多個關鍵字，只取回包含任一關鍵字的列（行）。比對 MUST 不分大小寫、以子字串比對；試算表的比對對象是整列所有儲存格。篩選可與工作表、範圍、分段參數併用，在其限定的部分中篩選。試算表的篩選結果 MUST 附上第一列（標題列），即使它不符合關鍵字。沒有任何列符合時，結果 MUST 附上下一步建議：以更短或不同寫法的關鍵字重新篩選，試算表則搭配只含定位欄的範圍，只取回符合列的那一欄與列號，再讀那些列；而不是讀取整份內容，或以短關鍵字取回大量列的所有欄位。

#### Scenario: 依客戶名稱篩選訂單
- **WHEN** Agent 讀取 558 列的訂單試算表，關鍵字為「王小姐」，其中 3 列包含該字串
- **THEN** 工具回傳第 1 列與這 3 列，每列附原本的列號

#### Scenario: 多個關鍵字
- **WHEN** Agent 以「A1023」與「a1024」兩個關鍵字篩選
- **THEN** 包含「A1023」或「A1024」（不分大小寫）的列都被回傳

#### Scenario: 沒有符合的列
- **WHEN** 沒有任何列包含關鍵字
- **THEN** 工具回傳 0 列符合的結果（試算表仍附標題列），並說明篩選範圍內共有幾列，而不是錯誤

#### Scenario: 沒有符合的列時建議下一步
- **WHEN** Agent 以關鍵字「幼貓」篩選一份試算表，沒有任何列符合
- **THEN** 結果說明比對方式是整列不分大小寫的子字串比對，建議以更短或不同寫法的關鍵字搭配只含定位欄的範圍（例如範圍 `B:B`）重新篩選，取得列號後再以分段參數讀那些列，並建議不要讀取整張工作表，也不要以短關鍵字篩選整列（會取回大量列的所有欄位）

#### Scenario: 有符合的列時不附建議
- **WHEN** 關鍵字篩選至少有一列符合
- **THEN** 結果不附上沒有符合時的下一步建議

### Requirement: 讀取結果附摘要與編號
讀取工具的每次結果 MUST 以摘要開頭，說明：檔案總列（行）數、本次回傳的列（行）數、是否套用篩選或截斷；截斷時 MUST 說明下一段的起始編號。每一列（行）MUST 附上其在檔案中的編號。

#### Scenario: 完整讀取小檔案
- **WHEN** Agent 未帶任何參數讀取一份 99 列、內容低於上限的試算表
- **THEN** 結果摘要說明共 99 列、回傳 99 列，接著是 99 列附列號的內容

### Requirement: 讀取結果大小上限
讀取工具單次回傳的內容 MUST NOT 超過平台設定的上限（預設 20,000 字元，不含摘要）。超過時 MUST 依序回傳到上限為止的完整列（行），標示已截斷、總列（行）數與下一段的起始編號，並提示可用關鍵字篩選、分段讀取，或下載到 workspace 以程式處理整份資料。上限不改變下載工具的行為。

#### Scenario: 整份讀取大型試算表
- **WHEN** Agent 未帶任何參數讀取一份 558 列、約 51,000 字元的試算表
- **THEN** 工具只回傳開頭不超過 20,000 字元的完整列，摘要說明已截斷、共 558 列與下一段起始列號，並提示篩選、分段或下載

#### Scenario: 篩選結果仍超過上限
- **WHEN** 關鍵字篩選後的列總共超過上限
- **THEN** 工具回傳到上限為止的符合列，並說明符合的總列數與下一段的起始編號

#### Scenario: 下載大型試算表
- **WHEN** Agent 以下載工具下載同一份大型試算表
- **THEN** 下載不受讀取上限影響，workspace 中得到完整檔案

### Requirement: 讀取工具引導先定位再讀取
讀取工具的說明 SHALL 引導 Agent 在尋找特定項目時先定位、再讀取：先以關鍵字篩選，或在試算表中只讀一兩欄的窄範圍找出列號（兩者可併用，只取回符合列的定位欄），再以分段參數讀取需要的列；需要每一列的計算（加總、對帳等）則改用下載工具在 workspace 中處理。說明 MUST 對同一個平台設定保持固定，不包含任何依請求變動的內容。

#### Scenario: 工具說明包含先定位再讀取的作法
- **WHEN** 平台提供讀取工具給啟用 Drive 的 Agent
- **THEN** 工具說明提到以關鍵字或窄欄位範圍（或兩者併用）定位列號、再以分段參數讀取那些列，並提到整表計算應改用下載工具

#### Scenario: 工具說明固定不變
- **WHEN** 同一個平台設定下為兩個不同的 Agent 或兩次不同的執行提供讀取工具
- **THEN** 兩次的工具說明完全相同

### Requirement: Agent 建立的檔案預設公開
Agent 的預設公開設定開啟時，Agent 透過 Drive 工具新建的檔案（建立檔案、上傳新檔、生成圖片存到 Drive）SHALL 在建立後設為「知道連結的人可檢視」：只給檢視權限，MUST NOT 讓檔案可被搜尋到，MUST NOT 給編輯或留言權限。Agent 建立的資料夾 MUST NOT 被公開。更新或覆寫既有檔案 MUST NOT 改變其共用設定。設定關閉時新建的檔案 MUST 維持原本的私人狀態。

#### Scenario: 生成圖片後公開
- **WHEN** 預設公開設定開啟的 Agent 生成圖片並存到 Drive
- **THEN** 該圖片檔設為知道連結的人可檢視，不在 Drive 搜尋中出現，未登入或非擁有者的人以連結可開啟檢視

#### Scenario: 上傳新檔
- **WHEN** 預設公開設定開啟的 Agent 把 workspace 的檔案上傳為新檔，並在路徑中建立兩層子資料夾
- **THEN** 新檔設為知道連結的人可檢視，兩個子資料夾維持私人

#### Scenario: 覆寫既有檔案
- **WHEN** Agent 以上傳覆寫一個先前已取消公開的 Agent 建立檔案
- **THEN** 該檔案維持私人

#### Scenario: 設定關閉
- **WHEN** 預設公開設定已關閉的 Agent 建立檔案
- **THEN** 檔案維持私人，工具結果的共用狀態為私人

### Requirement: 預設公開設定
每個 Agent SHALL 有一個「Agent 建立的檔案預設公開」設定，新 Agent 與升級前已存在的 Agent 皆預設開啟。租戶成員 MUST 能在 console 該 Agent 的「Google 服務」分頁開啟或關閉此設定，頁面 MUST 說明開啟時任何拿到連結的人都能檢視 Agent 建立的檔案。變更設定 MUST NOT 改變已建立檔案的共用設定。

#### Scenario: 關閉預設公開
- **WHEN** 成員在「Google 服務」分頁關閉預設公開
- **THEN** 該 Agent 之後建立的檔案維持私人，先前已公開的檔案仍為公開

#### Scenario: 升級前的 Agent
- **WHEN** 升級後檢視一個升級前已存在的 Agent 的「Google 服務」分頁
- **THEN** 預設公開顯示為開啟，升級前建立的檔案共用設定未被改變

### Requirement: 公開與取消公開檔案
Agent SHALL 能以 Drive 工具把可存取清單中來源為「Agent 建立」的檔案設為「知道連結的人可檢視」或取消公開，不受預設公開設定影響。取消公開 MUST 只移除「知道連結的人」權限，MUST NOT 移除其他已有的共用對象。目標為使用者選取的檔案、資料夾或不在可存取清單中的檔案時，MUST 回傳錯誤且 MUST NOT 向 Google 送出任何權限變更。

#### Scenario: 取消公開
- **WHEN** 使用者在聊天中要求 Agent 取消公開它先前生成的圖片
- **THEN** Agent 以工具取消公開，該檔案連結不再能被非擁有者開啟，可存取清單中的共用狀態改為私人

#### Scenario: 公開使用者選取的檔案
- **WHEN** Agent 試圖公開一個使用者以 Picker 選取的檔案
- **THEN** 工具回傳錯誤說明只能公開 Agent 建立的檔案，該檔案的共用設定未被改變

#### Scenario: 擁有者另外分享給特定人
- **WHEN** 擁有者已在 Drive 把 Agent 建立的檔案分享給某個 email，之後 Agent 取消公開該檔案
- **THEN** 該 email 仍保有原本的權限

### Requirement: 共用失敗不影響建立檔案
預設公開或公開工具的共用設定失敗時（例如 Google Workspace 組織政策禁止對外或以連結分享），已建立的檔案 MUST 保留且仍加入可存取清單。工具結果 MUST 說明檔案未公開，以及失敗是組織政策限制或其他原因，讓 Agent 能如實告知使用者；MUST NOT 讓 Agent 以為自己缺少工具。

#### Scenario: 組織政策禁止連結分享
- **WHEN** 授權帳號所屬的 Google Workspace 禁止以連結對外分享，Agent 建立檔案
- **THEN** 檔案建立成功並加入可存取清單，工具結果的共用狀態為私人，並說明因組織的共用政策無法公開，需由 Workspace 管理員調整

### Requirement: 建檔結果附連結與共用狀態
建立檔案、上傳新檔、生成圖片存到 Drive 以及公開與取消公開工具的結果 SHALL 包含該檔案的 Drive 連結與目前的共用狀態（知道連結的人可檢視，或私人）。共用狀態為私人時，結果 MUST 提示只有授權 Drive 的帳號與另外被分享的人能開啟該連結。

#### Scenario: 公開檔案的結果
- **WHEN** Agent 建立一個被預設公開的檔案
- **THEN** 工具結果包含該檔案的 Drive 連結，共用狀態為知道連結的人可檢視

### Requirement: 可存取清單顯示共用狀態
平台 SHALL 記錄每個 Agent 建立檔案目前由平台設定的共用狀態。console「Google 服務」分頁的可存取清單 MUST 在公開的檔案上標示「已公開」；Agent 的 Drive 列出檔案工具 MUST 回傳每個檔案的共用狀態。使用者在 Drive 上直接修改的共用設定不要求同步。

#### Scenario: 清單標示已公開
- **WHEN** 成員開啟一個有兩個公開圖片與一個私人檔案的 Agent 的「Google 服務」分頁
- **THEN** 兩個圖片標示「已公開」，私人檔案沒有此標示
