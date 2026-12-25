# github-connector Specification

## Purpose
讓 Agent 在租戶授權下，於租戶自己的 GitHub 個人帳號或 org 建立並使用自己的 repo：以平台的 GitHub App 連接並驗證 installation 歸屬、建立 private 或 public repo、以 git bundle 代辦 push／clone／fetch（憑證不進 sandbox，主機端 git 加固）、發佈 GitHub Pages，以及撤銷連接與未連接時的引導。Agent 只能操作自己建立的 repo，不提供更改 visibility 或刪除 repo。

## Requirements
### Requirement: 平台開啟 GitHub 連接器
GitHub 連接器 SHALL 只在平台營運者於設定檔提供 `[github]` 區段（GitHub App 的 app id、client id 與 slug），並在環境變數提供 App private key 與 client secret 時啟用。缺少任何一項時，平台 MUST 視為未提供 GitHub：不顯示 GitHub 分頁、不提供 GitHub 工具、不在 system prompt 提及 GitHub。有 `[github]` 區段但祕密缺少或無法解析時，平台 MUST 在啟動時以錯誤結束，並在訊息中說明缺少哪一項，不得印出祕密內容。

#### Scenario: 未設定 GitHub
- **WHEN** 設定檔沒有 `[github]` 區段
- **THEN** console 的 Agent 頁沒有「GitHub」分頁，Agent 沒有 GitHub 工具，system prompt 不提及 GitHub

#### Scenario: 祕密缺少
- **WHEN** 設定檔有 `[github]`，但沒有提供 App private key
- **THEN** 平台啟動失敗，錯誤訊息指出缺少 GitHub App private key

### Requirement: GitHub App 只要求必要權限
平台的 GitHub App SHALL 只要求 repository 權限 Administration（讀寫，用於建立 repo）、Contents（讀寫）、Pages（讀寫）與 Metadata（唯讀），不要求任何 organization 或 account 層級的權限，也不訂閱 webhook 事件。平台文件 MUST 列出這組權限。平台 MUST NOT 提供任何會刪除 repo、更改 repo visibility、管理協作者或修改 branch protection 的工具。

#### Scenario: 安裝畫面
- **WHEN** 成員把平台的 GitHub App 安裝到自己的 GitHub 帳號
- **THEN** GitHub 的安裝畫面只列出 Administration、Contents、Pages 與 Metadata 的 repository 權限

#### Scenario: 沒有刪除工具
- **WHEN** 使用者要求 Agent 刪除它建立的 repo
- **THEN** Agent 沒有可刪除 repo 的工具，只能說明需要使用者自己到 GitHub 刪除

### Requirement: 在 console 連接 GitHub
租戶成員 SHALL 能在 console 的 Agent「GitHub」分頁為該 Agent 連接 GitHub。系統 MUST 先為 Agent 啟用 GitHub 連接器（不改變 Agent 的其他設定，包含停用狀態），再請成員在 GitHub 授權平台的 GitHub App。授權後，平台 MUST 以這次授權列出成員可存取、而且已安裝平台 App 的個人帳號與 org：有的話，顯示選擇頁讓成員選擇其中一個，或改為安裝到其他帳號；沒有的話，直接把成員導向 App 的安裝頁面。成員在安裝頁面選擇個人帳號或某個 org 完成安裝後，同樣完成連接。帳號或 org 已安裝 App 時，連接 MUST NOT 需要成員在 GitHub 修改安裝設定。流程完成、取消或失敗時，MUST 把成員帶回該 Agent 的「GitHub」分頁並顯示結果。發起流程時 MUST 產生一次性、有時限的 state，並綁定成員的 console session 與 Agent；callback 的 state 不符、過期或已使用時，MUST 拒絕並不保存任何東西。

#### Scenario: 連接到 org
- **WHEN** 成員在 Agent A 的「GitHub」分頁按「連接 GitHub」，在 GitHub 選擇安裝到 org `acme` 並完成授權
- **THEN** Agent A 的 GitHub 連接器啟用，分頁顯示已連接，repo 建立位置為 `acme`

#### Scenario: 帳號已安裝 App
- **WHEN** org `acme` 已安裝平台的 App（例如已為 Agent A 連接），成員在 Agent B 的「GitHub」分頁按「連接 GitHub」並在 GitHub 授權
- **THEN** 平台顯示選擇頁並列出 `acme`；成員選擇 `acme` 後，Agent B 連接到 `acme`，成員不需要在 GitHub 修改任何安裝設定

#### Scenario: 還沒有任何安裝
- **WHEN** 成員可存取的帳號與 org 都沒有安裝平台的 App，成員按「連接 GitHub」並在 GitHub 授權
- **THEN** 平台把成員導向 App 的安裝頁面；成員安裝到個人帳號後，Agent 連接到該帳號

#### Scenario: 在 GitHub 取消
- **WHEN** 成員在 GitHub 的安裝頁面取消
- **THEN** 成員回到 Agent A 的「GitHub」分頁並看到已取消的訊息，平台不保存任何 GitHub 憑證

#### Scenario: 等待 org 核准
- **WHEN** org 要求 owner 核准 App 安裝，非 owner 的成員送出安裝請求後回到 callback，callback 沒有 installation id
- **THEN** 成員回到 Agent 的「GitHub」分頁，看到需要等 org owner 核准、核准後再按一次連接的說明，平台不保存任何 GitHub 憑證

#### Scenario: 偽造的 callback
- **WHEN** 有人以不屬於自己 session 的 state 呼叫 GitHub callback
- **THEN** 系統拒絕這次 callback，不保存任何東西，也不改變任何 Agent 的連接狀態

### Requirement: 驗證 installation 歸屬
保存連接之前，系統 SHALL 以這次授權取得的使用者 token 向 GitHub 查詢該使用者可存取的 installation，確認 callback 帶回或成員在選擇頁選擇的 installation id 在其中，而且是平台自己的 GitHub App 的 installation。不符合時 MUST 拒絕連接、不保存任何東西，並顯示錯誤。系統 MUST NOT 只依 callback 參數或選擇頁送出的 installation id 決定 Agent 可以存取哪個 GitHub 帳號或 org。

#### Scenario: 冒用別人的 installation
- **WHEN** 租戶 B 的成員把 callback 的 installation id 換成租戶 A 安裝在 org `acme` 的 installation id，但自己的 GitHub 帳號無法存取該 installation
- **THEN** 系統拒絕連接，租戶 B 的 Agent 無法在 `acme` 建立或存取任何 repo

#### Scenario: 合法的共用 org
- **WHEN** 租戶 A 與租戶 B 各有一位成員都是 org `acme` 的成員，兩人分別為自己租戶的 Agent 連接 `acme`
- **THEN** 兩個連接都成立，但每個 Agent 仍只能操作自己建立的 repo

### Requirement: repo 建立位置
每個已連接 GitHub 的 Agent SHALL 有一個 repo 建立位置（owner），也就是這次連接的 installation 所屬的個人帳號或 org。Agent 新建的 repo MUST 建在這個 owner 底下。成員要改到另一個帳號或 org 時，MUST 重新連接並在 GitHub 選擇另一個安裝目標。改變 owner 不影響已記錄的 repo：這些 repo 仍留在 Agent 的清單中，只要目前的連接仍能存取它們，Agent 就能繼續使用。

#### Scenario: 個人帳號
- **WHEN** 成員把 App 安裝到自己的個人帳號 `alice` 並完成連接
- **THEN** Agent 之後建立的 repo 都位於 `alice` 底下

#### Scenario: 改到 org
- **WHEN** Agent A 已在 `alice` 建立 repo `notes`，成員重新連接並選擇 org `acme`
- **THEN** 新 repo 建在 `acme`，`alice/notes` 仍在 Agent A 的清單中

### Requirement: GitHub 憑證只在平台
GitHub App 的 private key、installation token，以及使用者的 access token 與 refresh token，SHALL 只由平台保存與使用。refresh token MUST 以架設者提供的主金鑰加密後保存。Agent 的 sandbox（環境變數、檔案系統、git 設定、bundle 內容）、模型的輸入內容、工具結果與平台 log 中 MUST NOT 出現任何 GitHub 憑證。git 或 GitHub API 的錯誤訊息回傳給模型之前，MUST 先移除其中任何 token 或含帳密的 URL。

#### Scenario: push 失敗的訊息
- **WHEN** 平台 push 時 GitHub 回傳錯誤，原始訊息含有帶 token 的 remote URL
- **THEN** 回傳給模型的錯誤不含該 token，只顯示 repo 的 `owner/name`

#### Scenario: sandbox 中沒有憑證
- **WHEN** Agent 在 sandbox 中查看環境變數、`~/.gitconfig` 與 workspace 中 repo 的 `.git/config`
- **THEN** 其中沒有任何 GitHub token、private key 或 client secret

### Requirement: GitHub 工具
已連接 GitHub 的 Agent 在執行時 SHALL 可使用以下工具：建立 repo、列出自己的 repo、把 workspace 中的 git repo push 到自己的 repo、把自己的 repo clone 到 workspace、從自己的 repo fetch 到 workspace 中既有的 git repo、開啟或更新 GitHub Pages，以及查詢 Pages 狀態。這些工具對 GitHub 的請求與 git 傳輸 MUST 由平台執行，MUST NOT 讓 sandbox 直接連線 GitHub 進行驗證過的操作。工具不受 Agent 的網路開關影響。

#### Scenario: 網路關閉的 Agent
- **WHEN** 一個網路開關關閉、已連接 GitHub 的 Agent 呼叫 push 工具
- **THEN** push 由平台完成，sandbox 不需要對外網路

### Requirement: 建立 repo
Agent SHALL 能用工具在 owner 底下建立新的空 repo，並指定名稱、選填的說明，以及 visibility（`private` 或 `public`）。未指定 visibility 時 MUST 建立 private repo。名稱 MUST 符合 GitHub 規則：只含英數字、`-`、`_`、`.`，長度 1 到 100 字元，且不是 `.` 或 `..`。建立成功的 repo MUST 記錄為該 Agent 建立的 repo，工具結果 MUST 包含 `owner/name`、visibility、網址與預設 branch 名稱。每個 Agent 記錄的 repo MUST NOT 超過 20 個。超過上限、名稱不合法，或 owner 底下已有同名 repo 時，工具 MUST 回傳說明原因的錯誤，且不建立 repo。GitHub 拒絕建立 public repo 時（例如 org 政策只允許 private），工具 MUST 附上 GitHub 的錯誤說明，指出可能是帳號或 org 的政策不允許，並建議改建 private repo。

#### Scenario: 預設 private
- **WHEN** Agent 呼叫建立工具，名稱為 `todo-app`，沒有指定 visibility
- **THEN** owner 底下出現 private repo `todo-app`，它出現在 Agent 的 repo 清單中，工具結果標示為 private

#### Scenario: 建立 public
- **WHEN** Agent 以 visibility `public` 建立 `my-site`
- **THEN** owner 底下出現 public repo `my-site`

#### Scenario: 同名
- **WHEN** owner 底下已有 repo `todo-app`（不論是否由 Agent 建立），Agent 再建立 `todo-app`
- **THEN** 工具回傳 repo 已存在的錯誤，不改變既有 repo，也不把它加入 Agent 的清單

#### Scenario: 超過上限
- **WHEN** Agent 已記錄 20 個 repo，又呼叫建立工具
- **THEN** 工具回傳已達上限的錯誤，不對 GitHub 發出建立請求

#### Scenario: org 禁止 public repo
- **WHEN** org 政策禁止成員建立 public repo，Agent 以 visibility `public` 建立 repo
- **THEN** 工具回傳 GitHub 拒絕的說明，指出可能是政策不允許建立 public repo，並提示可改建 private repo；不建立任何 repo

### Requirement: 只操作 Agent 建立的 repo
GitHub 工具 SHALL 只操作該 Agent 清單中的 repo。模型指定的 repo 不在清單中時，工具 MUST 回傳找不到該 repo，且 MUST NOT 對 GitHub 發出請求。不同 Agent 的清單彼此隔離，即使它們連接同一個 GitHub 帳號或 org。列出工具 MUST 只回傳清單中的 repo，MUST NOT 列出 installation 可存取的其他 repo。

#### Scenario: 指定別人的 repo
- **WHEN** Agent A 的清單沒有 `acme/website`，Agent A 呼叫 push 工具指定 `acme/website`
- **THEN** 工具回傳找不到該 repo，GitHub 上的 `acme/website` 不受影響

#### Scenario: 同一 org 的兩個 Agent
- **WHEN** Agent A 與 Agent B 都連接 org `acme`，Agent A 建立了 `acme/report`
- **THEN** Agent B 的列出工具不包含 `acme/report`，Agent B 也無法 push 或 clone 它

### Requirement: push 到 repo
Agent SHALL 能用工具把 workspace 中一個 git repo 的指定 branch（未指定時為目前 checkout 的 branch）push 到自己清單中的 repo，並可選擇 force push。workspace 路徑 MUST 是絕對路徑，且在 sandbox 中解析 symlink 之後仍位於 `/workspace` 底下，並且是 git repo，否則 MUST 回傳錯誤。要傳送的內容 MUST NOT 超過平台設定的上限（預設 100 MB），超過時 MUST 回傳錯誤並建議移除大型檔案或建置產物，且不推送任何東西。push 成功時，結果 MUST 包含 repo、branch、推送後的 commit SHA 與在 GitHub 檢視該 branch 的網址。非 force push 因遠端有新 commit 而被拒絕時，結果 MUST 說明原因，並建議先用 fetch 工具取回再合併，或改用 force push。

#### Scenario: 第一次 push
- **WHEN** Agent 在 `/workspace/todo-app` 用 `git init`、`git commit` 建立 branch `main`，再呼叫 push 工具指定 repo `alice/todo-app`
- **THEN** GitHub 上的 `alice/todo-app` 有 branch `main`，內容與該 commit 相同，結果包含 commit SHA 與網址

#### Scenario: 被拒絕的非 force push
- **WHEN** 遠端 `main` 有 workspace 沒有的 commit，Agent 不帶 force 就 push `main`
- **THEN** 工具回傳 push 被拒絕的原因與建議，遠端 `main` 不變

#### Scenario: force push
- **WHEN** Agent 在 rebase 後以 force push 推送 `main`
- **THEN** 遠端 `main` 被更新為 workspace 的 `main`

#### Scenario: 路徑在 workspace 外
- **WHEN** Agent 指定的路徑是指向 `/etc` 的 symlink
- **THEN** 工具回傳路徑必須在 `/workspace` 底下的錯誤，不推送任何東西

#### Scenario: 超過大小上限
- **WHEN** 要推送的內容超過 100 MB
- **THEN** 工具回傳超過上限的錯誤與建議，GitHub 上的 repo 不變

### Requirement: 在主機上安全處理 git 資料
平台主機處理 Agent 的 git 資料時，SHALL 只把 sandbox 產生的 git bundle 當成資料讀取：在平台建立、只供這次操作使用的暫存 repo 中驗證並 fetch bundle，再從暫存 repo 推送，操作結束後刪除暫存 repo。平台 MUST NOT 在主機上讀取或執行 Agent workspace 中的 `.git` 目錄、git 設定、hooks、attributes 或 submodule 設定。主機端 git MUST 停用 hooks、系統與使用者層級的 git 設定，以及 HTTPS 以外的 protocol。

#### Scenario: 惡意的 git 設定
- **WHEN** Agent 在 workspace repo 的 `.git/config` 設定 `core.fsmonitor`、`core.sshCommand`，並放入 `pre-push` hook，然後呼叫 push 工具
- **THEN** 平台主機上沒有執行這些指令或 hook，push 照常完成或回傳錯誤

#### Scenario: 不合法的 bundle
- **WHEN** sandbox 回傳的資料不是合法的 git bundle
- **THEN** 工具回傳錯誤，不對 GitHub 推送任何東西

### Requirement: clone 與 fetch
Agent SHALL 能用工具把自己清單中的 repo clone 到 workspace。未指定路徑時，MUST clone 到 `/workspace/github/<owner>/<name>`。指定路徑已存在且不是空目錄時，MUST 回傳錯誤。Agent SHALL 能用 fetch 工具把自己清單中 repo 的 branch 取回到 workspace 中既有的 git repo，結果放在 remote-tracking ref（`refs/remotes/origin/*`），MUST NOT 修改工作目錄或目前的 branch，讓 Agent 自行合併。clone 與 fetch 的路徑規則與大小上限和 push 相同。clone 出來的 repo，其 `origin` remote MUST 是不含憑證的 GitHub 網址。

#### Scenario: clone 預設路徑
- **WHEN** Agent 在新的執行中呼叫 clone 工具，指定 `alice/todo-app`
- **THEN** `/workspace/github/alice/todo-app` 是一個 git repo，包含遠端預設 branch 的最新 commit，`origin` 指向 `https://github.com/alice/todo-app.git` 且不含 token

#### Scenario: fetch 不動工作目錄
- **WHEN** 遠端 `main` 有新 commit，Agent 對 `/workspace/github/alice/todo-app` 呼叫 fetch 工具
- **THEN** `refs/remotes/origin/main` 更新到新 commit，工作目錄的檔案與目前 branch 不變

### Requirement: 發佈 GitHub Pages
Agent SHALL 能用工具為自己清單中的 repo 開啟 GitHub Pages，指定來源 branch 與資料夾（`/` 或 `/docs`）。已開啟時，同一個工具 MUST 改為更新來源。Agent SHALL 能用工具查詢 Pages 的狀態（建置中、已發佈、失敗）與網站網址。開啟或更新成功時，結果 MUST 包含網站網址，並說明 Pages 網站是公開的，任何人都能瀏覽，即使 repo 是 private。GitHub 因帳號方案不支援（例如免費方案的 private repo）而拒絕時，工具 MUST 說明是方案限制，並建議改用 public repo 存放要發佈的網頁。

#### Scenario: 發佈 public repo
- **WHEN** Agent push 靜態網頁到 public repo `alice/my-site` 的 `main`，再以 `main` 與 `/` 開啟 Pages
- **THEN** 工具回傳網站網址，並說明網站是公開的；之後查詢狀態最終顯示已發佈

#### Scenario: 免費方案的 private repo
- **WHEN** owner 是免費方案的個人帳號，Agent 為 private repo 開啟 Pages
- **THEN** 工具回傳方案不支援的說明，並建議另建 public repo 存放網頁

#### Scenario: 更新來源
- **WHEN** `alice/my-site` 已用 `main` 與 `/` 開啟 Pages，Agent 改以 `main` 與 `/docs` 呼叫工具
- **THEN** Pages 來源改為 `/docs`，網址不變

### Requirement: 未連接或授權失效
GitHub 工具在 Agent 尚未連接、已撤銷，或使用者授權已失效（refresh token 失效或被使用者在 GitHub 撤銷）時，SHALL 回傳需要重新連接的錯誤，並提示請 workspace 成員在 console 搜尋「<Agent 名稱> GitHub」連接 GitHub。錯誤 MUST NOT 包含網址或 slash command。App 已從 owner 解除安裝時，處理方式相同。

#### Scenario: 使用者在 GitHub 撤銷授權
- **WHEN** 使用者在 GitHub 的設定撤銷平台 App 的授權，之後 Agent 呼叫建立 repo 工具
- **THEN** 工具回傳需要重新連接的錯誤，提示在 console 搜尋「<Agent 名稱> GitHub」，不含網址

### Requirement: repo 無法存取
Agent 清單中的 repo 在 GitHub 端已被刪除，或已不在 GitHub App 的安裝範圍內（兩者在平台看來相同），系統 SHALL 在操作它時回傳說明：該 repo 可能已被刪除，或已不在 App 的安裝範圍內，請 workspace 成員到 GitHub 確認安裝範圍，或在 console 的「GitHub」分頁把它從清單移除。系統 MUST NOT 自動把它從清單移除，MUST NOT 因此要求重新連接（App 已解除安裝或使用者授權失效時，依「未連接或授權失效」處理）。repo 在 GitHub 改名或轉移但仍可存取時，系統 MUST 以記錄的 repo id 找到它並更新名稱。

#### Scenario: 使用者刪除 repo
- **WHEN** 使用者在 GitHub 刪除 `alice/todo-app`，之後 Agent 呼叫 push 工具指定它
- **THEN** 工具說明該 repo 可能已被刪除或不在安裝範圍內，並提示可在 console 移除；`alice/todo-app` 仍在 Agent 的清單中，直到成員移除

#### Scenario: 移出安裝範圍
- **WHEN** 使用者在 GitHub 把 App 的安裝範圍改為不含 `alice/todo-app`，之後 Agent 呼叫 clone 工具指定它
- **THEN** 工具回傳同樣的說明，`alice/todo-app` 仍在清單中；使用者把它加回安裝範圍後，Agent 可以再次使用

#### Scenario: 改名後仍可使用
- **WHEN** 使用者在 GitHub 把 `alice/todo-app` 改名為 `alice/tasks`，之後 Agent 列出自己的 repo
- **THEN** 清單顯示 `alice/tasks`，Agent 能繼續 push 到它

### Requirement: 撤銷 GitHub 連接
租戶成員 SHALL 能在 console 的「GitHub」分頁中斷 Agent 的 GitHub 連接。中斷後，系統 MUST 刪除該 Agent 保存的 GitHub 使用者憑證並停用該 Agent 的 GitHub 連接器，GitHub 工具不再可用。該 Agent 的 repo 清單 MUST 保留，以便重新連接後繼續使用。repo MUST 保留在 GitHub 上，頁面 MUST 說明使用者可自行到 GitHub 刪除 repo 或解除安裝 App。中斷 MUST NOT 解除 GitHub App 的安裝，因為同一個 installation 可能還有其他 Agent 在使用。

#### Scenario: 中斷後重新連接
- **WHEN** 成員中斷 Agent A 的 GitHub 連接，之後再以同一個 owner 重新連接
- **THEN** 中斷期間 Agent A 沒有 GitHub 工具；重新連接後，Agent A 的清單仍包含先前建立的 repo，而且可以 push

#### Scenario: 不影響其他 Agent
- **WHEN** Agent A 與 Agent B 都連接 org `acme`，成員中斷 Agent A 的連接
- **THEN** Agent B 仍可使用 GitHub 工具

### Requirement: console 的 GitHub 分頁
「GitHub」分頁 SHALL 顯示連接狀態、repo 建立位置（owner 名稱與類型：個人帳號或 org），以及 Agent 清單中的 repo。每個 repo 顯示 `owner/name`、visibility、建立時間、GitHub 連結，以及 Pages 已開啟時的網站網址。成員 MUST 能把任一 repo 從清單移除；移除只刪除平台記錄，MUST NOT 刪除 GitHub 上的 repo，頁面 MUST 說明這一點。未連接時，分頁 MUST 顯示連接按鈕，並說明 Agent 只會存取自己建立的 repo，以及 Pages 網站是公開的。

#### Scenario: 移除 repo
- **WHEN** 成員在 Agent A 的「GitHub」分頁移除 `alice/todo-app`
- **THEN** `alice/todo-app` 不再出現在 Agent A 的清單中，GitHub 上的 repo 仍存在，Agent A 之後無法操作它

### Requirement: 平台提供 GitHub 的提示
平台已啟用 GitHub、但 Agent 未啟用 GitHub 連接器時，Agent SHALL 知道平台提供 GitHub：使用者要求把程式存到 GitHub 或發佈網頁時，Agent MUST 告知可請 workspace 成員在 console 搜尋「<Agent 名稱> GitHub」並連接 GitHub，MUST NOT 宣稱平台無法連接 GitHub，MUST NOT 提供網址或 slash command。平台未啟用 GitHub 時，Agent MUST NOT 提及連接 GitHub 的方式。這段提示 MUST 只取決於平台設定與 Agent 的連接器設定，以維持 system prompt 的 prompt caching。

#### Scenario: 未連接時被要求存到 GitHub
- **WHEN** 平台已啟用 GitHub，Agent A 未啟用 GitHub 連接器，使用者要求 Agent A 把程式存到 GitHub
- **THEN** Agent A 回覆可請 workspace 成員在 console 搜尋「<Agent A 名稱> GitHub」連接 GitHub，回覆不含網址

#### Scenario: 平台未啟用
- **WHEN** 平台未啟用 GitHub，使用者要求 Agent 把程式存到 GitHub
- **THEN** Agent 不提及 console 上的 GitHub 設定

