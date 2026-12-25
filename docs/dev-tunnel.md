# 測試用對外網址（Cloudflare Tunnel）

Google Drive 的 OAuth callback 與 Picker 頁面需要對外的 HTTPS 網址（`public_url`）。本機測試時可以用 `scripts/dev-tunnel.sh` 把 `[server].listen`（預設 `127.0.0.1:8080`）透過 Cloudflare 公開出去。Discord bot 是主動連線，不需要 tunnel。

> 這個網址是公開的，只用在測試環境，不要接正式資料。

需要 `cloudflared`（找不到時可設 `CLOUDFLARED=/path/to/cloudflared`）。

## Named tunnel（固定網址，建議）

1. Cloudflare Zero Trust → Networks → Tunnels 建立 tunnel，複製 **tunnel token**（不是 Access 的 service token）。
2. 在 tunnel 的 Public Hostname 新增 `agents-dev.<你的網域>` → `HTTP` `localhost:8080`。
   - dev 若以 `[ingress] mode = "external"` 執行（ingress 另開 `listen = "127.0.0.1:18091"`），再加一條 path 規則：`/webhooks/line` -> `HTTP` `localhost:18091`，排在 catch-all 之前。維持 embedded 時不需要，沒有其他變動。
3. 把 token 存成檔案（不要放進 repo）：
   ```sh
   mkdir -p ~/.cloudflared && pbpaste > ~/.cloudflared/agents-dev.token && chmod 600 ~/.cloudflared/agents-dev.token
   ```
4. 執行 `scripts/dev-tunnel.sh`。token 以 `--token-file` 傳給 cloudflared，不會被印出。
5. 本機 `agents.toml` 設 `public_url = "https://agents-dev.<你的網域>"`，Google Console 依 [google-drive-setup.md](google-drive-setup.md) 填一次即可。

想限制誰能開這個網址，可在 Cloudflare Access 加規則，但 `/drive/callback` 要排除，不然 Google 的 redirect 會被擋下來。

## Quick tunnel（trycloudflare.com，免帳號）

```sh
scripts/dev-tunnel.sh --quick
```

每次啟動網址都不同；script 會把新網址寫進 `agents.toml` 的 `public_url`（可用 `AGENTS_CONFIG` 指定其他檔案），並印出要貼到 Google Console 的 JavaScript origin、redirect URI 與 API key 網站限制。改完後重啟 `agentsd`。

沒有 token 檔（或檔案是空的）時，不加參數也會改用 quick tunnel。
