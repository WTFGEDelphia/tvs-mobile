# serve 使用说明

`tvs-mobile serve --config config.toml` 启动两个监听：

- 公开面（`[server] public_addr`，默认 `127.0.0.1:8911`）：
  `GET /healthz` 与订阅
  `GET /s/<token>/sub/<client>/<scope>[-fast].<ext>`，
  client ∈ `libretv|tvbox|lunatv|plain|drpy`，scope ∈ `family|adult|all`。
  token 按 scope 分档，family token 不能取 adult/all；成人档未启用时
  adult/all 返回 404；响应带 ETag，`If-None-Match` 命中返回 304。
- 管理面（`[server] admin_addr`，默认 `127.0.0.1:8912`，保持 loopback、
  经 SSH 隧道访问）：`GET /admin` 嵌入式管理页与 `/api/v1`
  （login/status/sources/refresh/subscriptions/tokens/overrides）。

管理员 token 从环境变量 `TVS_ADMIN_TOKEN` 读取；未设置时首次启动生成
随机 token，哈希存入数据库，明文只打印一次。登录换取
HttpOnly + SameSite=Strict 的 session cookie，变更请求另需 CSRF 头；
API 也支持 `Authorization: Bearer <admin token>`。

启动先载入 `[server] data_dir`（默认 `./data`）里 SQLite 的上次快照
立即提供订阅，然后刷新一次（拉种子 → 聚合 → 应用 override →
探活测速（若启用）→ 持久化），之后按 `refresh_hours`（默认 6）
周期刷新；管理页/API 的 refresh 触发同一路径，single-flight 防并发。

`tvs-mobile healthcheck [--addr 127.0.0.1:8911 | --config config.toml]`
真实探测公开面 `/healthz`，供 Docker HEALTHCHECK 使用；改了
`public_addr` 端口时用 `--config` 读配置（或手动传 `--addr`）。
进程处理 SIGTERM 与 Ctrl-C 并优雅退出，`docker stop` 不会等满
kill 超时。`refresh_hours` 必须是有限正数（上限 168），非法值
启动时报错退出。

订阅 token 在管理页签发，完整 URL 只在签发时显示一次（库里只有
SHA-256 哈希），丢了只能吊销重签。TVBox 订阅 URL 旁有映匣
`yingxia://import` 深链按钮。

## 反向代理与订阅 token 日志

订阅 token 在 URL 路径里（`/s/<token>/sub/...`）。本服务自身不记
请求日志，但前置反向代理的 access log 默认会记下完整 URI，等于
把 token 写进日志文件。部署时必须对订阅路径关闭或脱敏访问日志，
例如 Caddy：

```caddyfile
src.example.com {
    # 订阅路径含 token，不进 access log
    log_skip /s/*
    reverse_proxy 127.0.0.1:8911
}
```

`log_skip` 需要 Caddy 2.8+；旧版可用 `log` 的 `format filter`
把 `request>uri` 字段删除/改写，或干脆对整个站点关闭 access log。
管理面保持 loopback + SSH 隧道，不要经反向代理公开。
