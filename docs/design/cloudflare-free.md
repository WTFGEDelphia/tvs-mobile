# 设计：Cloudflare 免费档部署（方案 A）

状态：草案，待维护者审核。分支 `cf-free`。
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
│  GET /healthz            → meta.json 摘要                   │
│  GET /s/<token>/sub/<client>/<scope>[-fast].<ext>           │
│       → 查 D1 token 表验 scope → KV 取文档 → ETag/304      │
│  /admin（静态页）+ /api/v1/*（token 管理，admin 鉴权）       │
│  D1：tokens 表（哈希、scope、掩码、吊销、last_used）        │
└────────────────────────────────────────────────────────────┘
```

与现有形态的关系：新增**第三种部署形态**，不改 core/adapters/probe/
store/server 任何逻辑。export 已是现成命令；新增物只有 Worker 代码、
Actions workflow 模板与部署文档。Docker/二进制自托管形态不变。

## 3. 组件设计

### 3.1 Actions 刷新（计算侧）

- 部署者建**私有**仓（种子配置与日志不公开），放入本仓提供的
  `deploy/cloudflare/refresh.yml` 模板。私有仓免费 2,000 分钟/月；
  一轮约 2 分钟、每天 4 轮 ≈ 240 分钟/月。
- 种子配置整份存 Actions Secret `TVS_CONFIG_TOML`，运行时写临时文件，
  用后即弃；日志只打印聚合计数（export 现有输出），不打印种子 URL
  ——需核查 export 的 warning 是否带 URL，带则在模板里过滤或给 export
  加 `--quiet-seeds` 选项（见 §7 待决）。
- 二进制来源：下载 GitHub Release 的 linux x86_64 资产并校验 sha256
  （模板内 pin 版本，升级改一行）；不现场编译，省分钟数。
- 上传：CF API 写 KV，凭据为 scoped API token（Workers KV Storage
  Edit，仅限该 namespace），存 Secrets。选 KV 不选 R2：R2 启用须绑
  支付方式且超额直接扣款，KV 免费档免绑卡；代价是最终一致
  （传播约 60 秒），6 小时刷新周期下无碍，成人档关闭删文档亦然。
- 全种子失败时 export 返回非零，workflow 失败告警，KV 旧文档不动
  （与 serve「全失败保留旧快照」语义一致）。
- cron 用非整点分钟（如 `17 */6 * * *`）避开高峰延迟；延迟几分钟无碍。

### 3.2 KV 文档布局

```
docs/<client>-<scope>[-fast].<ext>   # 与 export 输出同名，12 份以内
meta.json                            # {generated_at, groups, family,
                                     #  adult, unknown, version}
```

成人档关闭时 export 不产 adult/all 文档，上传步骤须**删除** KV 中对应
残留 key（复用 `stale_documents` 的清单语义，模板逐 key DELETE）。
Worker 对不存在的文档返回 404，与 serve 成人关 404 一致。

### 3.3 Worker 分发（CF 侧）

路由与 serve 公开面完全一致，客户端无感知：

- `GET /healthz`：读 meta.json 返回 `{status, groups, snapshot_at}`。
- `GET /s/<token>/sub/<client>/<scope>[-fast].<ext>`：
  先验 token（D1 按 SHA-256 哈希查，scope 精确匹配，family token
  取不了 adult/all），无效一律 401；再取 KV 文档，缺失 404；
  ETag 用文档内容哈希（meta 中随附），支持 If-None-Match 304。
- 不记录请求日志中的 token：Workers Logs 默认可能记录 URL，
  部署文档须要求关闭或确认日志保留策略（见 §5）。
- CPU：一次 D1 查询 + 一次 KV 读取，远低于 10ms。

### 3.4 Token 管理与管理面（简化版）

- D1 表结构对齐 store 的 tokens（id、hash、scope、label、created_at、
  last_used_at、revoked）。签发时一次性返回明文与订阅 URL 列表，
  列表只给掩码，吊销即删行——语义与 serve 一致。`last_used_at`
  照 serve 做 60 秒节流，避免每次拉取都写 D1 吃写额度。
- 管理 API：`/api/v1/tokens`（GET/POST/DELETE）+ `/api/v1/status`，
  鉴权用 `TVS_ADMIN_TOKEN` Worker Secret，Bearer 头；不做 cookie
  session（免费档管理面低频使用，Bearer 足够，省 CSRF 面）。
  登录限速靠 CF 免费 WAF rate limiting 规则（部署文档给出配置），
  或 Worker 内简单计数（D1 表，5 次/60 秒/IP，对齐 serve）。
- 管理页：复用现有 admin.html 的 token/状态部分做静态页
  （Workers Static Assets，CSP nonce 头对齐 serve 管理页；
  admin token 只存 sessionStorage，关页即失效），种子管理与
  override 页**不提供**：
  种子改 Actions Secret，override 暂不支持（见 §6 取舍）。
  主题三档等 UI 特性保留。

### 3.5 探活观测点

runner 在 GitHub 机房（美/欧），`vantage = "github"`。测速分档反映
runner→源站速度，与自托管 oci/本地口径不同，文档须明示：-fast 子集
是「对 runner 快」，家庭宽带实际体验可能不同。这是免费档的主要妥协。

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
- token 只存哈希、scope 精确、吊销即时（D1 强一致，无 KV 的
  最终一致窗口——故选 D1 不选 KV）。
- Worker 日志可能含订阅 URL（token 在路径）：部署文档要求关闭
  Workers Logs 或设最短保留；与自托管 Caddy `log_skip /s/*` 同理，
  CF 侧日志不可完全消除，文档明示此残余风险。
- admin token 为 Worker Secret；KV API token 最小权限（单 namespace）。
- 成人隔离在 export 侧由类型系统保证，与自托管同一代码路径；
  成人档默认关，开启需改 Secret 配置（与 config 同语义）。

## 6. 取舍（相对自托管 serve）

- 无种子管理 UI、无 override、无手动刷新按钮（可手动 dispatch
  workflow 代替）、无源列表浏览（meta.json 只有计数）。
  ——定位是「配好就忘」的零成本形态，精细管理仍用自托管。
- 刷新周期受 Actions cron 延迟影响（分钟级），最短 5 分钟间隔。
- 探活 vantage 为 github，见 §3.5。
- 依赖 GitHub + Cloudflare 两家免费政策；任一收紧都可能失效，
  自托管形态不受影响。

## 7. 待决问题（请维护者拍板）

1. ~~export 日志是否含种子 URL~~ 已实查：会漏（种子拉取错误带
   完整 URL、探活警告打印 api_url 全址，且不在 Secrets 内不会被
   掩码）。**定版：日志脱敏为必需项**——export 加 `--quiet-seeds`
   （错误只报种子名与错误类别，不报 URL），模板默认开启。
2. 管理页范围：只做 token+状态，还是连源计数/探活摘要一起
   （meta.json 扩展字段即可，成本低）。
3. 二进制获取：模板下载 Release 资产（pin 版本+sha256）vs
   `cargo install` 现场编译（慢、耗分钟数）。倾向前者。
4. 是否同时提供「公开仓 + family-only 静态 Pages」极简变体
   （无 token、成人档强制关）作为入门选项，还是只做方案 A 全量。
5. Worker 语言：TypeScript（生态/文档最好）vs Rust workers-rs
   （与项目同语言但多一层构建）。Worker 逻辑简单，倾向 TS，
   仓库内 `deploy/cloudflare/worker/` 独立目录，不进 workspace。

## 8. 实施计划（审核通过后）

1. export 加 `--quiet-seeds` 日志脱敏 + 单测（dev 先行，独立可用）。
2. `deploy/cloudflare/`：Worker（TS）+ wrangler.toml 模板 +
   D1 schema + admin 静态页（裁剪版）+ refresh.yml 模板。
3. 本地验证：wrangler dev + 本地 KV/D1 模拟，token scope/401/404/
   304 用例；Actions 模板在测试私有仓实跑一轮。
4. 真实部署验证（维护者 CF 账号）：签发 token、映匣/ltv 导入、
   成人关 404、吊销即时生效。
5. 文档：`docs/cloudflare-free.md` 部署指南（建仓、Secrets、KV/D1
   创建、WAF 限速、日志关闭）；README 部署形态加一行。
6. 按发版清单同步文档，随下一版发布；分支合并回 dev。

## 9. 不做的事

- 不做纯 Workers 刷新（§1）、不做 Pages 变体（除非 §7.4 拍板）、
  不改现有 serve/store/server、不引入新 Rust 依赖。
