# raven clip host

you'll need node.js and a cloudflare account with R2 enabled\
start in the raven folder

```powershell
cd upload-worker
npm ci
npx wrangler login
npx wrangler r2 bucket create raven-clips
npx wrangler r2 bucket lifecycle add raven-clips abort-unfinished clips/ --abort-multipart-days 1
npx wrangler kv namespace create raven-upload-keys
Copy-Item wrangler.jsonc wrangler.local.jsonc
```

paste the namespace id you just got into `kv_namespaces` in `wrangler.local.jsonc` (keep this file local)

```powershell
npx wrangler deploy -c wrangler.local.jsonc
.\keys.ps1 add me
```

put the url from wrangler and the key in Settings > Advanced > Uploads\
sharing the server with a friend? run `.\keys.ps1 add theirname` and give them their own key

### settings
- `STORAGE_CAP_GB` stops new uploads at 100 GB by default
- `LIFETIME_DAYS` defaults to 7 days. click Keep forever on a clip to keep it up, or Let it expire to restart the timer

the worker checks for expired clips every hour. don't set an expiry rule on `clips/` (it'll delete kept clips too)\
updating from before 0.11? redeploy the worker and keep both KV and R2. old settings are in KV and new ones go in `lifetime/` in R2
