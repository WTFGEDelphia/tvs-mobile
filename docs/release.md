# 发布流程

产物：dist 多平台二进制（linux musl x86_64/aarch64、windows x86_64、
macOS aarch64/x86_64，附 shell/PowerShell 安装器与 SHA256 校验和、
GitHub attestation）+ GHCR 多架构镜像
`ghcr.io/wtfgedelphia/tvs-mobile:<version>`（distroless、非 root，
附 SBOM 与 provenance attestation）。

## 发版步骤

1. 日常开发在 `dev`；每次发版后 `dev` squash 晋升 `main`
   （main 承载最新发布版代码），再 merge 回 `dev` 保持同步。
   workflow 文件变更先经 PR 合入 `main`、再 merge 回 `dev`
   （tag 指向 dev 提交，workflow 必须存在于被打 tag 的提交里）。
2. release-plz 在 dev push 后自动开/更新 release PR
   （版本号 + CHANGELOG）。维护者审阅后合并该 PR；
   不自动合并、不自动发版。
3. 合并后 release-plz 给 cli 包打 `v{{ version }}` tag
   （single-tag：只有 tvs-mobile 一个 tag，不发 crates.io，
   不建 GitHub Release——Release 由 dist 建）。
4. tag 触发 `release.yml`（dist 生成，勿手改；改配置改
   `dist-workspace.toml` 后跑 `dist generate`，action SHA 在
   `[dist.github-action-commits]` 里 pin，Renovate custom.regex
   负责提示升级）和 `docker.yml`（buildx 多架构 build+push GHCR，
   SBOM + attestation）。
5. 发版后核对：GitHub Release 资产齐全（各平台包、安装器、
   sha256.sum）、GHCR manifest 含 amd64/arm64、镜像可
   `docker run` 起服务且 HEALTHCHECK 转 healthy。
6. 核对通过后开 dev→main PR squash 晋升，再 merge 回 `dev`。

## 文档同步（每次发版必查）

发版不只是打 tag。合并 release PR 前逐项核对，文档与新版本一致
才合并（README 曾停在旧版本数版，靠此清单防漏）：

- `README.md`：最新版指向、Quick start 的 docker 镜像 tag、
  功能/规则说明（分组、成人隔离、种子管理等行为变化）、
  Acknowledgements 源项目清单有无增减。
- `CHANGELOG.md`：本版条目齐全（纯 library crate 提交靠
  `changelog_include` 收录，漏记时手动补 Added/Fixed）。
- `docs/serve.md` / `config/config.example.toml`：新配置项、
  默认值、部署形态变化同步。
- GitHub Release 正文：有行为回退或不兼容时加升级提示
  （如 v0.1.4 的家庭档隔离警告），并由维护者在标记回退时
  手动在该版 Release 正文加入机器可读标记串
  `<!-- tvs:rollback -->`（CF 免费档自动升级模式据此跳过
  该版本；v0.1.4 已补）。

## 仅 deploy/ 变更的 patch 发版（手动 bump）

`deploy/`（CF Worker/模板）不属于任何 crate，release-plz 只在
crate 打包文件变化时开 release PR，`changelog_include` 也只
接受包名——只改 deploy/ 不会开 PR、不会打 tag。Worker 热修
走 patch 版时优先用省事办法：给 `crates/cli` 顺带一个真实
改动（如递增模板版本常量 `DEPLOY_TEMPLATE_VERSION`——它即
meta 的 schema 版本，唯一版本号，Worker 模板同步同值），用 `fix:` 提交——release-plz 照常
开 release PR、bump 版本、打 tag，避开手动 tag 与改 lock。

手动 bump 为兜底：

1. dev 上改 workspace 版本（根 `Cargo.toml`）为下一 patch，
   跑 `cargo update -w` 同步 `Cargo.lock` 并一并提交
   （CI 全 `--locked`，只改 Cargo.toml 会让 clippy/test
   直接失败），CHANGELOG 补条目，PR 合并。
2. 在合并提交上手动打 `v<version>` tag 并推送（用有权限的
   token，勿用默认 GITHUB_TOKEN，否则不触发下游 workflow）。
   窗口期提醒：bump 合并到推 tag 之间 release-plz 可能自己
   开出 release PR（未实测），推 tag 前先看一眼，有则关掉。
3. tag 触发 dist + docker，核对资产后照常 dev→main 晋升。
   注意 release-plz 的 tag 门控只管它自己的打 tag 行为，
   手动 tag 不受影响；下一轮 release-plz 以新 tag 为基线。

干跑（不发版）：`dist plan` 本地看产物清单；
`docker.yml` 手动 dispatch 只 build 不 push；
`release.yml` 的 PR 模式为 skip，靠本地 `dist plan` +
`dist generate --check` 验证。

## 一次性配置：RELEASE_PLZ_TOKEN（必须）

用默认 `GITHUB_TOKEN` 打的 tag 不会触发 `release.yml` /
`docker.yml`（GitHub 防递归规则：`GITHUB_TOKEN` 引发的事件不创建
新的 workflow run，仅 workflow_dispatch/repository_dispatch 例外）。
所以 release-plz 必须用一个独立 token 打 tag：

- 推荐 fine-grained PAT：仅限本仓库，权限 Contents: Read and
  write + Pull requests: Read and write，设过期时间并记录轮换。
  或 GitHub App（contents + pull-requests write）生成的
  installation token。
- 在仓库 Settings → Secrets and variables → Actions 里建
  secret `RELEASE_PLZ_TOKEN`，值为上述 token。不要写进仓库文件。
- 未配置时 workflow 回退 `GITHUB_TOKEN` 并在 run summary 里
  警告：仓库未允许 Actions 创建 PR 时 release PR 开不出来；
  即使开出来，合并后打的 tag 也不会触发下游发版。

## 回滚

- 二进制：GitHub Release 保留旧版本资产，下载旧版替换即可；
  数据目录（SQLite）与配置格式向后兼容时无需迁移。
- 镜像：部署 pin 版本 tag + digest，回滚即改回旧 digest 重启；
  不要用 `latest` 部署。
- 已发布的 tag/Release 不删除重打；有问题发新 patch 版本。

## 注意

- 公开仓 scheduled workflow（security.yml 周检）60 天无仓库活动
  会被 GitHub 自动停用且不发通知，项目稳定后定期看 Actions 页
  确认它还在跑（见 security.yml 注释）。
- 仓库零默认种子：release 资产与镜像不含任何源清单/token，
  配置与种子由部署者自备，真实 config.toml 永不入库。

## 首次发布门控（2026-12-18 事故）

`release_always = false` 单独不够。release-plz 的
`should_release` 只检查 HEAD 是否关联到分支名以 `release-plz-`
开头的 PR，不检查该 PR 是否已合并；而 action 默认在同一 job
先跑 `release-pr`（新建/更新的 release PR 分支包含 HEAD）再跑
`release`，于是 2026-12-18 开 PR #12 的同一次 run 直接打了
`v0.1.0` tag 并触发 Release/Docker。处置：两条流水线已取消、
tag 已删除、无 GitHub Release 产生，PR #12 保留待审。

修复后 workflow 拆成两个 job：先跑 release，但仅当 HEAD 关联
到**已合并**的 `release-plz-*` PR（base 为 dev）时才执行；
再跑 release-pr 开/更新 PR。普通 dev push 只更新 release PR，
绝不打 tag；只有合并 release PR 的那次 push 才打 tag 发版。
