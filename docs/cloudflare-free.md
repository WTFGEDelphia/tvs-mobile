# Cloudflare 免费档部署指南（方案 A）

状态：已实施（设计见 `docs/design/cloudflare-free.md`），随 v0.1.6 发布。
配置写法按 Cloudflare / GitHub 官方文档核对（2026-12-19）：
Wrangler 配置、Rate Limiting binding、Custom Domains、Static
Assets `_headers`、Actions schedule/secrets、attestation 验证。
标注「模板」的步骤在实现完成后可直接照抄。

零月费形态：GitHub Actions（私有部署仓）每 6 小时拉种子、聚合、
成人隔离、渲染订阅文档，上传 Cloudflare Workers KV；免费 Worker
验 token 后分发。成人隔离、token scope 与自托管 `serve` 同语义。

## 0. 前提条件

- 一个**托管在 Cloudflare 的自有域名**（必需：`*.workers.dev`
  在中国大陆被 DNS 污染 + SNI 阻断，国内客户端拉不到订阅；
  自有域名只是改善访问，CF 国内线路仍可能慢）。
- Cloudflare 免费账号（Workers/KV/D1 免费档免绑卡）。
- GitHub 账号（私有部署仓；免费 2,000 Actions 分钟/月，
  本方案约用 240 分钟/月）。
- 自己的种子清单（仓库零默认种子，格式见 `config/config.example.toml`）。

## 1. 创建 Cloudflare 资源

1. **KV namespace**：`npx wrangler kv namespace create TVS_DOCS`
   （或 Dashboard → Workers & Pages → KV → Create），记下
   namespace ID。存订阅文档与 meta。
2. **D1 数据库**：`npx wrangler d1 create tvs-mobile`，记下
   database ID。存 token 表。不要启用读副本/Sessions API
   （强一致前提）。
3. **API token**（给 Actions 写 KV）：My Profile → API Tokens →
   Create Token，权限 Workers KV Storage Edit。
   已实查：该权限为账户级，不能限定单 namespace；
   Account Resources 只选本账户即为最小权限。
4. 记下 Account ID（Dashboard 右侧栏）。

## 2. 部署 Worker

模板目录 `deploy/cloudflare/worker/`：

```bash
cd deploy/cloudflare/worker
# 编辑 wrangler.toml：填 KV namespace ID、D1 database ID、
# 自定义域名（routes / custom_domain）
npx wrangler d1 execute tvs-mobile --file=schema.sql --remote
npx wrangler secret put TVS_ADMIN_TOKEN   # 自己生成 32 字节随机串
npx wrangler deploy
```

`wrangler.jsonc` 模板（关键项不要改掉）：

```jsonc
{
  "$schema": "node_modules/wrangler/config-schema.json",
  "name": "tvs-mobile",
  "main": "src/index.ts",
  "compatibility_date": "2026-12-19",
  "workers_dev": false,
  "preview_urls": false,
  "routes": [{ "pattern": "tvs.example.com", "custom_domain": true }],
  "observability": { "enabled": false },
  "assets": { "directory": "./public" },
  "kv_namespaces": [{ "binding": "DOCS", "id": "<KV namespace ID>" }],
  "d1_databases": [{
    "binding": "DB", "database_name": "tvs-mobile",
    "database_id": "<D1 database ID>"
  }],
  "ratelimits": [{
    "name": "ADMIN_LIMITER", "namespace_id": "1001",
    "simple": { "limit": 5, "period": 60 }
  }]
}
```

管理页 CSP 由 `public/_headers` 下发（无内联脚本）：

```
/admin*
  Content-Security-Policy: default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; img-src 'self' data:; base-uri 'none'; frame-ancestors 'none'
  X-Content-Type-Options: nosniff
  Cache-Control: no-store
```

要点：

- `observability.enabled = false` —— Workers Logs 默认开启且
  invocation log 含完整 URL，订阅 token 在路径里，必须关。
- Rate Limiting binding（period=60）——管理 API 限速（所有 admin 请求计数，30 次/60 秒/IP）
  （key 用 cf-connecting-ip；binding 无「只查不计数」接口，
  对所有 admin 请求计数，低频无碍）。
- KV / D1 binding 名称与 Worker 代码一致。
- Custom Domain 绑定到你的域名（如 `tvs.example.com`）。

部署后验证：`curl https://tvs.example.com/healthz`
（首次刷新前 meta 缺失，返回空状态属正常；adult/all 在 meta
缺失时默认拒绝，fail closed）。

## 3. 创建私有部署仓（Actions 刷新）

1. GitHub 新建**私有**仓（种子配置与日志不公开）。
2. 放入模板 `.github/workflows/refresh.yml`、
   `.github/workflows/weekly-upgrade.yml`、`upload.py`
   （部署仓根目录，refresh 直接调用）与 `VERSION` 文件（pin 的 tvs-mobile 版本，写带 `v` 前缀的 tag，如 `v0.1.6`；refresh 直接用它 `gh release download`，不带 `v` 会下载失败）。
3. 配置 Secrets（Settings → Secrets and variables → Actions）：

   | Secret | 内容 |
   |---|---|
   | `TVS_CONFIG_TOML` | 完整 config.toml（种子、adult/probe 开关） |
   | `CF_API_TOKEN` | §1.3 的 KV API token |
   非机密项放 Variables（Settings → Secrets and variables →
   Actions → Variables）：`CF_ACCOUNT_ID`、`CF_KV_NAMESPACE_ID`
   （ID 不是机密，不必进 Secrets）。

4. config.toml 要点（CF 形态）：
   - `probe.enabled = false`（首版定版：境外探活会把拒绝境外 IP
     的源判 dead 并从 family 主订阅剔除；`--probe-no-drop`
     后续版本再开启测速分档）。
   - `adult.enabled` 按需，默认关；开启后 adult/all 文档生成，
     关闭后下轮刷新自动清理 KV 残留且 Worker 侧闸门拒绝。
   - 种子 tier/subtract 规则与自托管完全一致；`non_adult` 是
     信任声明，见 README 分组规则。
5. 部署仓 Settings → Actions → General → Workflow permissions
   开启 **Allow GitHub Actions to create and approve pull
   requests**（默认关闭；每周升级 PR 由 GITHUB_TOKEN 创建，
   不开则开不了 PR）。
6. 手动触发一次：Actions → refresh → Run workflow。
   日志只应出现聚合计数；种子 URL 经 `--quiet-seeds` 脱敏 +
   `::add-mask::` 兜底，不应出现在日志中——首次运行请人工核查。

workflow 每轮做的事：下载 `VERSION` 对应 Release 二进制 →
校验 sha256 + `gh attestation verify` → `export --quiet-seeds`
→ 上传文档到 KV（每文档内容哈希存 key metadata 作 ETag）→
列 `docs/` 前缀删残留（删除失败 job 失败）→ 写 meta
（计数、adult_enabled、版本、时间）。全种子失败则 job 失败、
KV 旧文档不动。

定时（POSIX cron，UTC，最短间隔 5 分钟，跑默认分支最新提交）：

```yaml
on:
  schedule:
    - cron: '17 */6 * * *'
  workflow_dispatch:
permissions:
  contents: read    # 刷新 job；回写 VERSION 的 job 单独 write
concurrency: refresh
```

非整点避高峰；Actions cron 可能延迟几分钟，6 小时周期无碍。
私有仓不受 60 天无活动停用影响（该规则只针对公开仓）。
二进制校验命令：`gh attestation verify <asset> -R WTFGEDelphia/tvs-mobile`；
查最新版：`gh api repos/WTFGEDelphia/tvs-mobile/releases/latest --jq .tag_name`。

## 4. 签发 token 与客户端导入

1. 打开 `https://tvs.example.com/admin`，输入 admin token
   （只存 sessionStorage，关页失效）。
2. 按 scope 签发 token（family / adult / all 精确隔离，
   family token 取不了 adult/all），一次性显示订阅 URL 列表
   与映匣深链，立即保存；列表页只显示掩码。
3. 客户端导入对应 URL（LibreTV / TVBox / 映匣 / LunaTV / DRPY（PandaTv）格式
   各一份，含 -fast 时另有子集；首版关探活无 -fast）。
4. 吊销：管理页吊销即软吊销（revoked_at），立即生效。

## 5. 版本升级

两种模式，部署仓 `VERSION` 文件控制：

**模式一（默认）：pin 版本 + 每周升级 PR**
`VERSION` 固定，weekly workflow 查新版并开 PR 改 `VERSION`
（附 Release notes 链接，单独声明 `pull-requests: write`）；
你审阅合并后下轮刷新生效。成人隔离是硬约束，升级必须人工
确认——逻辑回退（如家庭档分组放宽）不会让 job 失败，只会
生成格式合法、内容错误的订阅，自动跟随会在 6 小时内把回退
上线到 family。

**模式二（可选）：自动跟随最新版**（无现成模板，需自行实现）
refresh 每轮查最新 Release，有新版自动升级并回写 `VERSION`。
仅在同时满足两条件时启用：Release 发布满 7 天才升；该版本
未被标记回退（Release 正文不含约定标记串
`<!-- tvs:rollback -->`，脚本据此判断）。风险自担：逻辑
回退仍可能自动上线，config 格式变更则 job 失败、旧文档保留。

权限拆分（两模式通用）：刷新 job 只给 `contents: read`
（它持有 CF token 与种子 Secret 并运行下载的二进制）；
回写 `VERSION` 的 job 单独拿 `contents: write` 且不挂
任何 Secrets。

回滚：把 `VERSION` 改回旧版并手动触发 refresh；KV 文档随之
回退。D1 schema 用 `wrangler d1 migrations` 管理，迁移随
Worker 升级执行。版本错位防护：meta 带 schema 版本，Worker
遇到不认识的版本拒绝 adult/all（fail closed，family 照常），二进制与 Worker
必须同版升级。

Worker 本身升级：只从 `VERSION` 对应的 tag 同步
`deploy/cloudflare/`（不从 dev 同步，防版本错位触发 schema
闸门或带入未发版代码），同步后 `npx wrangler deploy` 并跑
`wrangler d1 migrations apply`；或给部署仓加 workflow 在
VERSION 变化时自动 wrangler deploy（需额外 CF API token
权限 Workers Scripts Edit，模板可选段）。

## 6. 日常运维

- 健康检查：`/healthz` 看 snapshot 时间与 groups 计数；
  超过 12 小时未更新查 Actions 运行记录。
- 改种子/开关：改 `TVS_CONFIG_TOML` Secret 后手动触发 refresh。
- 额度：Workers 10 万请求/天、KV 写约 52/天（限 1000）、
  D1 token 表个位数行、Actions 约 240 分钟/月——全部数量级余量，
  超额阻断不扣款（全程免绑卡）。
- 安全清单：日志关闭（模板默认）、admin token 32 字节随机、
  KV API token 最小权限、部署仓保持私有、种子 URL 不进日志
  （首次运行人工核查）。

## 7. 故障排查

| 症状 | 查 |
|---|---|
| 订阅 401 | token 已吊销或 scope 不符（family 取 adult/all） |
| adult/all 404 | adult 未开启，或 meta 缺失 fail-closed，先跑一轮 refresh |
| 文档不更新 | Actions job 失败（全种子失败保留旧文档）或 cron 延迟 |
| 国内拉取慢/失败 | 确认用自有域名而非 workers.dev；CF 线路问题无解时回自托管 |
| family 源变少 | 探活被误开（境外 dead 剔除），关 `probe.enabled` |
| 管理页限速 | 30 次/60 秒/IP（所有 admin 请求计数），等一分钟 |

## 8. 与自托管的取舍

无种子管理 UI、无 override、无手动刷新按钮（dispatch 代替）、
首版无探活/-fast。精细管理与本地探活口径仍用 Docker/二进制
自托管；本形态定位「配好就忘」的零成本部署。
