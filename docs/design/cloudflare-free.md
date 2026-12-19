# 设计：Cloudflare 免费档部署（方案 A）

状态：已实施（`deploy/cloudflare/`），待真实部署验证。
目标：在**零月费**下提供与自托管 `serve` 等价的订阅服务——成人隔离、
探活测速、token scope 鉴权全部保留。重活（拉种子、聚合、探活）放在
GitHub Actions，Cloudflare 免费档只做存储与分发。

## 1. 为什么不能纯 Workers 免费档

Workers Free：CPU 10ms/次、外部子请求 50/次、请求 10 万/天。
一轮刷新要拉十余个种子、探活数十个源（每源多次请求），解析与聚合的
CPU 也远超 10ms。分片状态机（每分钟 Cron 处理一小批）理论可行，但
10ms CPU 对百源 JSON 解析/AES 解包没有余量，超限即 1102，脆弱且难调试。
Pages Functions 没有 Cron Trigger，单独更不行。

方案 A 把计算移到免费的 Actions runner，CF 侧只剩「验 token + 取文件」，
CPU 远低于 10ms，全部落在免费额度内。

## 2. 架构

**前提条件**：需要一个托管在 Cloudflare 的自有域名。
`*.workers.dev` 在中国大陆被 DNS 污染 + SNI 阻断（2026-12 实测），
国内客户端拉不到订阅；Custom Domain 是必需步骤，不是可选项。
注意：自有域名只是改善国内访问，CF 国内线路仍可能慢，
部署文档须说明。
（`*.pages.dev` 同样被墙，Pages 变体因此不做，见 §7.4。）

```
┌─ GitHub Actions（私有部署仓，cron 每 6 小时）─────────────┐
│  secrets: TVS_CONFIG_TOML（种子配置）、CF KV API token        │
│  1. 下载 tvs-mobile release 二进制（或 cargo build）        │
│  2. tvs-mobile export --config config.toml --out out/      │
│     （拉种子→聚合→成人隔离→探活测速→渲染 12 份文档）       │
│  3. 上传 out/ 到 Workers KV（CF API），写 meta（时间/计数）  │
└────────────────────────────────────────────────────────────┘
                              │ KV（免费 1GB，写 1000 次/天，免绑卡）
┌─ Cloudflare Workers Free ───▼──────────────────────────────┐
│  Worker（TypeScript，约 150 行）                             │
│  GET /healthz            → meta 摘要                   │
│  GET /s/<token>/sub/<client>/<scope>[-fast].<ext>           │
│       → 查 D1 token 表验 scope → KV 取文档 → ETag/304      │
│  /admin（静态页）+ /api/v1/*（token 管理，admin 鉴权）       │
│  D1：tokens 表（哈希、scope、掩码、吊销、last_used）        │
└────────────────────────────────────────────────────────────┘
```

与现有形态的关系：新增**第三种部署形态**。不改 serve 形态的任何
行为；新增的 export 开关（`--quiet-seeds`、后续 `--probe-no-drop`）
默认关闭，自托管路径零影响。新增物为 Worker 代码、Actions workflow
模板与部署文档。

## 3. 组件设计

### 3.1 Actions 刷新（计算侧）

- 部署者建**私有**仓（种子配置与日志不公开），放入本仓提供的
  `deploy/cloudflare/refresh.yml` 模板。私有仓免费 2,000 分钟/月；
  一轮约 2 分钟、每天 4 轮 ≈ 240 分钟/月。
- 种子配置整份存 Actions Secret `TVS_CONFIG_TOML`，运行时写临时文件，
  用后即弃；日志只打印聚合计数（export 现有输出），不打印种子 URL
  ——export 日志脱敏（`--quiet-seeds`）为必需项，见 §7.1。
- 二进制来源：下载 GitHub Release 的 linux x86_64 资产，校验
  sha256 并 `gh attestation verify`（sha256 与资产同源，防护
  有限；attestation 为独立签名链）。模板 pin 版本，升级改一行；
  不现场编译，省分钟数。
- 上传：CF API 写 KV，凭据为 scoped API token（Workers KV Storage Edit；已实查：该权限为账户级，
  不能限定单 namespace，Account Resources 只选本账户），存 Secrets。选 KV 不选 R2：R2 启用须绑
  支付方式且超额直接扣款，KV 免费档免绑卡；代价是最终一致
  （传播约 60 秒），6 小时刷新周期下无碍，成人档关闭删文档亦然。
- 全种子失败时 export 返回非零，workflow 失败告警，KV 旧文档不动
  （与 serve「全失败保留旧快照」语义一致）。
- cron 用非整点分钟（如 `17 */6 * * *`）避开高峰延迟；延迟几分钟无碍。

### 3.2 KV 文档布局

```
docs/<client>-<scope>[-fast].<ext>   # 与 export 输出同名，12 份以内
meta                                 # export 产出 meta.json 后上传：
                                     # {schema, generated_at, groups,
                                     #  family, adult, unknown, version,
                                     #  adult_enabled}
```

成人档关闭时 export 不产 adult/all 文档，清理方式：列出 KV `docs/`
前缀全部 key，删除本轮 out 目录中不存在的（不在 YAML 里照抄
`stale_documents` 清单，防与代码漂移）；删除失败 job 必须失败
（不得静默留残留成人文档）。双保险：Worker 按 meta 的
`adult_enabled` 拒绝 adult/all 请求（404），不依赖清理成功；
meta 缺失或读取失败时默认拒绝 adult/all（fail closed）。
上传非原子：一轮中途失败会新旧混用，每份文档自成一体，
不影响成人隔离。

### 3.3 Worker 分发（CF 侧）

路由与 serve 公开面完全一致，客户端无感知：

- `GET /healthz`：读 meta 返回 `{status, groups, snapshot_at}`。
- `GET /s/<token>/sub/<client>/<scope>[-fast].<ext>`：
  先验 token（D1 按 SHA-256 哈希查，scope 精确匹配，family token
  取不了 adult/all），无效一律 401；再取 KV 文档，缺失 404；
  ETag 用文档内容哈希，存每个文档 key 自己的 KV metadata，
  `getWithMetadata` 一次读出——不得放 meta（两 key 最终一致下
  可能版本错位，304 判断出错）。支持 If-None-Match 304。
- Workers Logs **默认开启**且 invocation log 含完整 request.url
  （token 在路径里，URL 脱敏仅启发式；无「最短保留」选项）。
  wrangler.toml 模板直接写 `observability.enabled = false`，
  不靠文档提醒（见 §5）。
- CPU：一次 D1 查询 + 一次 KV 读取，远低于 10ms。

### 3.4 Token 管理与管理面（简化版）

- D1 表结构对齐 store 的 tokens（id、hash、scope、label、created_at、
  last_used_at、revoked_at）。签发时一次性返回明文与订阅 URL 列表，
  列表只给掩码，吊销为软吊销（置 revoked_at）——与 serve 一致。`last_used_at`
  照 serve 做 60 秒节流，避免每次拉取都写 D1 吃写额度。
- 管理 API：`/api/v1/tokens`（GET/POST/DELETE）+ `/api/v1/status`，
  鉴权用 `TVS_ADMIN_TOKEN` Worker Secret，Bearer 头；不做 cookie
  session（免费档管理面低频使用，Bearer 足够，省 CSRF 面）。
  登录限速用 Workers Rate Limiting binding（period=60，按节点
  近似计数，5 次/60 秒/IP 对齐 serve；key 用 cf-connecting-ip；
  binding 无只查不计数，对所有 admin 请求计数）；WAF 免费档只有 1 条规则
  且周期/封禁固定 10 秒、表达式仅 Path，不够用。
- 管理页：复用现有 admin.html 的 token/状态部分做静态页
  （Workers Static Assets；静态资源不经 Worker，CSP nonce 做不到，
  改无内联脚本 + `_headers` 下发 CSP（`script-src 'self'`
  即可，无需固定 hash）；拆内联脚本只改 CF 版裁剪副本，
  不动 serve 的 admin.html（守「不改 serve 行为」）；
  admin token 只存
  sessionStorage，关页即失效），种子管理与
  override 页**不提供**：
  种子改 Actions Secret，override 暂不支持（见 §6 取舍）。
  主题三档等 UI 特性保留。

### 3.5 探活观测点与 dead 剔除（重要）

runner 在 GitHub 机房（美/欧），`vantage = "github"`。影响不止测速
分档：`render_filtered` 对**所有**文档剔除探活判定 dead 的源
（rank ≤ -500,000），含 family 主订阅。国内源站拒绝境外 IP 或超时
即被判 dead，从主订阅消失——家庭档会缩水甚至误删可用源。

定版：CF 形态**首版默认关闭探活**（config 模板
`probe.enabled=false`，不出 -fast 文档）；`--probe-no-drop`
（只测速分档、不剔除 dead）留后续版本再允许开启。
文档须明示此取舍，不得只写「-fast 口径不同」。

## 4. 免费额度核算（个人规模）

| 资源 | 免费额度 | 本方案用量 |
|---|---|---|
| Workers 请求 | 10 万/天 | 订阅拉取，个人远低于 |
| Workers CPU | 10ms/次 | 验 token + 取文件，<2ms |
| KV 存储/写/读 | 1GB / 1000 写/天 / 10 万读/天 | 文档 <1MB；写约 52/天 |
| D1 | 5GB，读 500 万行/天，写 10 万行/天 | token 表个位数行 |
| Actions（私有仓） | 2,000 分钟/月 | 约 240 分钟/月 |

全部留有数量级余量，且全程免绑卡：Workers/KV/D1 免费档超额是
阻断而非扣款（R2 因此被排除，见 §3.1）。

## 5. 安全

- 种子清单只存在于 Actions Secrets 与 runner 临时文件；私有仓日志
  不公开。KV namespace 不公开，只经 Worker 读取。
- token 只存哈希、scope 精确、吊销即时（D1 在不启用读副本/Sessions API 时强一致，无 KV 的
  最终一致窗口——故选 D1 不选 KV；模板不得启用 Sessions）。
- Worker 日志含订阅 URL（token 在路径）：模板默认
  `observability.enabled = false` 关日志；部署者自行开启即自担
  token 进日志的风险，文档明示。
- admin token 为 Worker Secret；KV API token 已实查：Workers KV Storage Edit 为账户级权限，
  不能限定单 namespace；最小权限 = 该权限 + Account Resources
  只选本账户，部署文档已写明。
- 成人隔离在 export 侧由类型系统保证，与自托管同一代码路径；
  成人档默认关，开启需改 Secret 配置（与 config 同语义）。

## 6. 取舍（相对自托管 serve）

- 无种子管理 UI、无 override、无手动刷新按钮（可手动 dispatch
  workflow 代替）、无源列表浏览（meta 只有计数）。
  ——定位是「配好就忘」的零成本形态，精细管理仍用自托管。
- 刷新周期受 Actions cron 延迟影响（分钟级），最短 5 分钟间隔。
- 探活 vantage 为 github，见 §3.5。
- 依赖 GitHub + Cloudflare 两家免费政策；任一收紧都可能失效，
  自托管形态不受影响。

## 7. 决策记录

1. ~~export 日志是否含种子 URL~~ 已实查：会漏（种子拉取错误带
   完整 URL、探活警告打印 api_url 全址，且不在 Secrets 内不会被
   掩码）。**定版：日志脱敏为必需项**——export 加 `--quiet-seeds`
   覆盖三处输出（种子拉取警告、aggregate error/note、探活警告），
   错误只报种子名与错误类别；模板默认开启并加 `::add-mask::`
   对种子 URL 兜底掩码。
2. 管理页范围：**已定** token + 状态 + 计数摘要（meta 扩展字段）。
3. 二进制获取：**已定**下载 Release 资产（pin 版本 + sha256 +
   attestation，见 §3.1）。
4. Pages 极简变体：**已定不做**（pages.dev 被墙 + 公开仓违背
   种子私用）。
5. Worker 语言：**已定 TypeScript**，仓库内
   `deploy/cloudflare/worker/` 独立目录，不进 workspace。
6. 探活策略（§3.5）：**已定**首版默认关闭探活；
   `--probe-no-drop` 留后续版本（§8.7）。

## 8. 实施计划（审核通过后）

1. export 加 `--quiet-seeds` 日志脱敏 + 单测（dev 先行，独立可用）。
2. `deploy/cloudflare/`：Worker（TS）+ wrangler.toml 模板 +
   D1 schema + admin 静态页（裁剪版）+ refresh.yml 模板。
3. 本地验证：wrangler dev + 本地 KV/D1 模拟，token scope/401/404/
   304 用例；Actions 模板在测试私有仓实跑一轮。
4. 真实部署验证（维护者 CF 账号）：Custom Domain 绑定、签发
   token、映匣/ltv 导入、**国内网络拉取订阅**、成人关 404、
   吊销即时生效。
5. 文档：`docs/cloudflare-free.md` 部署指南（建仓、Secrets、KV/D1
   创建、Custom Domain 绑定、Rate Limiting binding、日志关闭）；
   README 部署形态加一行。
6. 按发版清单同步文档，随下一版发布；分支合并回 dev。
7. （可选，后续版本）export `--probe-no-drop`：只测速分档、
   不剔除 dead，允许 CF 形态开启探活出 -fast。

## 9. 不做的事

- 不做纯 Workers 刷新（§1）、不做 Pages 变体（§7.4 已定）、
  不改 serve 形态行为、不引入新 Rust 依赖。

## 10. 仓库与版本策略（2026-12-19 定版）

同仓、一条版本线，不单独编号、不长期保留分支：

- 两种形态共享 core/adapters/probe 一份核心（成人隔离不分叉）；
  自托管入口为 store/server/cli `serve`，CF 入口为
  `deploy/cloudflare/` 模板（Worker TS + workflow），不进 Cargo
  workspace、不进二进制、不影响现有 CI 必过检查。
- 实施在 cf-free 分支，完成后合并回 dev 并删分支，随正常发版
  交付；部署仓 `VERSION` pin 主项目版本号，升级默认人工合并
  PR（§5/指南），meta 带 version 与 schema 版本。形态区分靠 README/Release notes
  标注，不靠版本号。
- 部署者只从 `VERSION` 对应的 tag 同步 `deploy/cloudflare/`，
  不从 dev 同步（dev 的 Worker 可能比 pin 的二进制新，触发
  schema 闸门 fail-closed 或把未发版代码带进生产）；Worker
  热修走 patch 版本发布，与二进制同版。
- 升级默认 pin 版本 + 每周 PR 人工合并（成人隔离硬约束：
  逻辑回退不让 job 失败，自动跟随会把回退上线）；自动模式
  须满足发布满 7 天 + 未标记回退（机器可读依据：Release 正文
  约定标记串 `<!-- tvs:rollback -->`，自动模式脚本查此串；
  维护者标记回退时在该版 Release 正文加入）。刷新 job `contents: read`，
  回写 VERSION 的 job 单独 write 且不挂 Secrets。
- meta 带 schema 版本，Worker 不认识即拒绝（fail closed）；
  版本号只有一个：cli 里 `DEPLOY_TEMPLATE_VERSION`（整数）
  即 meta 的 schema 版本，export 写入 meta，Worker 模板内
  写死同一值比对；模板有不兼容变更时递增它并同步 Worker，
  不另设第二个版本号。
  D1 schema 用 wrangler d1 migrations 管理。
- 模板目录保持自包含（自己的 package.json/wrangler 配置），
  TS 检查为可选 CI，不污染 Rust 流水线。
- 不选独立仓库（版本同步靠人工、双份 CI/发版）与长期分支
  （与 dev 漂移、cherry-pick 易漏）。
