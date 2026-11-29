# vpngate-socks

把 VPN Gate 公共节点变成本地 SOCKS5 端口的服务。**M1/M2 核心和 M3 列出的功能均已完成**。

- **M0**：抓取 VPN Gate API、解析 CSV 和每节点内嵌的 OpenVPN 配置、SQLite 缓存、过滤/排序 CLI。
- **M1**：`tunnel up` 在 netns 内启动 openvpn + SOCKS5 agent，暴露 `127.0.0.1:2000N` 和直连 `10.200.N.2:1080`；kill switch、pushed DNS、SIGINT/SIGTERM 清理。
- **M2**：`serve` 已支持 `/healthz`、`/metrics`、`/v1/nodes`、`/v1/tunnels` create/list/delete/logs、slot/relay 池（最多 8）、TTL 自动回收、健康探测/自动换节点、LRU 淘汰、启动对账，并带 systemd 单元；8 并发已实测，EWMA 节点评分已实现并单测。
- **M3**：SOCKS5 UDP ASSOCIATE（IPv4）、RFC1929、动态 PAC、节点预热、指标面板、告警、多实例隔离和可选 HTTP API bearer token 认证已实现。SOCKS5 认证通过 0600/0640 credentials 文件启用；API token 通过 `--api-token-file`/`VPNGATE_SOCKS_API_TOKEN_FILE` 启用；PAC 按域名后缀映射到 running 隧道端口；prewarm 在启动后预热 top 国家；`/dashboard` 提供实时控制台、创建/删除管理和 token 保存；`/v1/alerts` 记录健康、容量和出口 IP mismatch 事件；每个实例使用独立 slot 区间和运行目录。

## 状态

| 里程碑 | 内容 | 状态 |
|---|---|---|
| M0 | API 抓取、CSV/配置解析、SQLite、CLI | 已完成 |
| M1 | 单隧道 netns + openvpn + SOCKS5，kill switch | 已完成（前台） |
| M2 | 控制面、8 隧道池、健康检查、systemd | 已完成：serve/CRUD/池/TTL/健康/LRU/对账/metrics/logs/unit/8 并发/EWMA |
| M3 | UDP ASSOCIATE、RFC1929、PAC、预热、面板、告警、多实例、API 认证 | 已完成 |

M1 每次进程只管理一个隧道，Ctrl-C 或 SIGTERM 退出；M2 的 `serve` 常驻管理最多 8 个隧道，提供 HTTP create/list/delete/logs、Prometheus metrics、TTL 回收、健康探测/自动换节点、LRU 淘汰和启动对账。systemd 单元在 `packaging/vpngate-socks.service`；8 并发已实测。节点选择使用进程内 EWMA 成功率评分；HTTP API 可用 bearer token 保护。

设计决策：外置 `openvpn` 二进制、每隧道一个 netns、支持 TCP CONNECT + IPv4 UDP ASSOCIATE、可选 RFC1929、启动时可预热 top-N 国家、8 个并发隧道（M2）、systemd 部署（M2）。理由见 [docs/architecture.md](docs/architecture.md)。

## 快速开始

构建依赖（Debian/Ubuntu）：

```bash
sudo apt-get install -y build-essential pkg-config libssl-dev
```

M1 运行依赖：Linux、root 或 `CAP_NET_ADMIN` + `CAP_SYS_ADMIN`、`openvpn`（实测 2.7.0，2.6+ 预期可用）、`iptables`、`/dev/net/tun`。

```bash
cargo build --release

# M0：节点目录（不需要 root）
./target/release/vpngate-socks nodes fetch
./target/release/vpngate-socks nodes list --country JP --proto tcp --limit 5
./target/release/vpngate-socks nodes show 219.100.37.9:443

# M1：单隧道（需要 root；前台运行）
sudo ./target/release/vpngate-socks --db /var/lib/vpngate-socks/vpngate.db nodes fetch
sudo ./target/release/vpngate-socks --db /var/lib/vpngate-socks/vpngate.db tunnel up 219.100.37.9:443

# 另一个终端
curl --socks5-hostname 127.0.0.1:20001 https://api.ipify.org
```

典型输出：

```text
tunnel up: slot 1
node: 219.100.37.9:443 (JP) proto tcp
socks5: 127.0.0.1:20001
direct: 10.200.1.2:1080
dns: 10.233.254.254 (pushed)
logs: /run/vpngate-socks/t/1
press Ctrl-C to stop
```

实测这个节点入口是 `219.100.37.9`，出口是 `219.100.37.233`；出口 IP 不一定等于入口 IP（节点侧可能有 NAT/转发）。

M2 控制面（当前部分）：

```bash
sudo ./target/release/vpngate-socks --db /var/lib/vpngate-socks/vpngate.db \
  serve --listen 127.0.0.1:8080

# 另一个终端
curl -sS http://127.0.0.1:8080/healthz
curl -sS 'http://127.0.0.1:8080/v1/nodes?country=JP&proto=tcp&limit=2'
curl -sS -X POST http://127.0.0.1:8080/v1/tunnels \
  -H 'content-type: application/json' \
  -d '{"node_id":"219.100.37.9:443","ttl_sec":3600}'
# 返回 {"id":"t1","socks5":"127.0.0.1:20001",...}
curl -sS http://127.0.0.1:8080/v1/tunnels
curl -sS -X DELETE http://127.0.0.1:8080/v1/tunnels/t1
```

`POST /v1/tunnels` 支持 `{"node_id":...}` 或 `{"country":"JP","proto":"tcp","slot":2}`。手动前台运行需要 root；systemd 单元用专用用户 + caps 创建 netns/openvpn。`/healthz` 和 `/v1/nodes` 不需要 root。SIGINT/SIGTERM 会停止所有隧道并清理。设置 `--api-token-file` 后，除 `/v1/pac` 外的 `/v1/*` 都需要 `Authorization: Bearer <token>`；`/healthz`、`/metrics`、`/dashboard` 和 `/` 保持公开。

默认数据库是当前目录的 `vpngate.db`，用 `--db PATH` 或环境变量 `VPNGATE_SOCKS_DB` 覆盖。手动前台运行需要 root；`packaging/vpngate-socks.service` 使用专用 `vpngate-socks` 用户 + ambient `CAP_NET_ADMIN`/`CAP_SYS_ADMIN`，安装步骤见 [docs/operations.md](docs/operations.md)。

## CLI

全局选项：

| 选项 | 说明 |
|---|---|
| `--db PATH` | SQLite 路径；默认 `vpngate.db`，可用 `VPNGATE_SOCKS_DB` |
| `-h, --help` | 帮助 |
| `-V, --version` | 版本 |

### `nodes fetch`

抓取 API，解析全部节点，在一个事务里替换缓存。失败保留旧缓存；解析到 0 个节点拒绝替换。

| 选项 | 说明 |
|---|---|
| `--source URL` | 默认 `https://www.vpngate.net/api/iphone/` |
| `--timeout SECS` | HTTP 超时，默认 30 秒 |

### `nodes list`

| 选项 | 说明 |
|---|---|
| `--country CC` | ISO 国家码，大小写不敏感，例如 `JP` |
| `--proto tcp\|udp` | 按隧道协议过滤；未知协议不会匹配 |
| `--min-speed N` | 最小 API `Speed` 原始值，仅用于相对比较 |
| `--max-ping MS` | 最大 API `Ping`，毫秒 |
| `--sort score\|ping\|speed` | 默认 `score` 降序 |
| `--limit N` | 默认 20；`0` 表示全部 |

### `nodes show <NODE_ID>`

显示节点元数据和白名单归一化后的 `.ovpn`（不执行配置）。用于在 `tunnel up` 前确认配置可用。

### `nodes stats`

显示总数、最近一次抓取、按国家/协议分布。

### `serve`

运行本地 HTTP 控制面。

| 选项 | 说明 |
|---|---|
| `--listen ADDR` | 默认 `127.0.0.1:8080` |
| `--max-tunnels N` | 1..8，默认 8 |
| `--auth-file PATH` | 可选 RFC1929 credentials；也可用 `VPNGATE_SOCKS_AUTH_FILE` |
| `--pac-file PATH` | 可选 PAC 规则 JSON；也可用 `VPNGATE_SOCKS_PAC_FILE` |
| `--prewarm N` | 启动后预热 top-N 国家，默认 0；可用 `VPNGATE_SOCKS_PREWARM` |
| `--prewarm-country CC,...` | 指定预热国家；也可用 `VPNGATE_SOCKS_PREWARM_COUNTRIES` |
| `--instance NAME` | 实例名，默认 `default`；非默认实例独立运行目录/对账 |
| `--slot-base N` | 本实例第一个全局 slot，默认 1；各实例区间必须不重叠 |

已实现端点：

| 方法/路径 | 说明 |
|---|---|
| `GET /dashboard` | Web 管理控制台：状态、创建隧道、删除隧道（`/` 307 重定向到此处） |
| `GET /healthz` | 健康检查 |
| `GET /metrics` | Prometheus 文本指标 |
| `GET /v1/pac` | 动态 PAC（需 `--pac-file`；RFC1929 启用时 409） |
| `GET /v1/alerts?limit=100` | 最近告警（默认 100，最多 200）；配置 API token 时需认证 |
| `GET /v1/nodes?country=JP&proto=tcp&limit=20` | 查询节点缓存 |
| `POST /v1/nodes/fetch` | 从 VPN Gate API 重新抓取并原子替换节点缓存 |
| `GET /v1/subscription` | 运行中隧道的聚合订阅（Clash 兼容 SOCKS5 YAML） |
| `GET /v1/nodes/{id}/latency` | 到节点 IP:端口的 TCP 连接耗时（返回 `latency_ms` 或 `error`） |
| `GET /v1/vpngate/latency` | 本服务器到 VPN Gate API 的 HTTPS 首字节耗时（含 DNS/TCP/TLS） |
| `GET /v1/tunnels` | 列出隧道与端点 |
| `POST /v1/tunnels` | 创建隧道 |
| `DELETE /v1/tunnels/{id}` | 停止并清理隧道 |
| `GET /v1/tunnels/{id}/logs?limit=200` | 该隧道最近日志（默认 200，最多 500 行） |

API token 是可选功能：`serve --api-token-file PATH` 从单行文件读取 token（`VPNGATE_SOCKS_API_TOKEN_FILE` 同义）；未设置时行为不变。启用后保护除 `/v1/pac` 外的所有 `/v1/*`，返回 `401` + `WWW-Authenticate: Bearer`；token 只在启动时读取，轮换需重启。手动运行用 root-only `0600` 文件；systemd 服务用户读取时用 root:vpngate-socks `0640`：

```bash
sudo install -d -m 0750 /etc/vpngate-socks
sudo sh -c 'openssl rand -hex 32 > /etc/vpngate-socks/api.token'
sudo chown root:vpngate-socks /etc/vpngate-socks/api.token
sudo chmod 0640 /etc/vpngate-socks/api.token
curl -H "Authorization: Bearer $(sudo cat /etc/vpngate-socks/api.token)" \
  http://127.0.0.1:8080/v1/tunnels
```

`POST` body 支持 `node_id` 或 `country`，可选 `proto`、`slot`、`ttl_sec`（1..86400，默认 3600）。最多 8 个并发隧道，slot/relay 端口自动分配；响应包含 `created_at`/`expires_at`/`last_used_at`/`exit_ip`/`health_failures`/`last_probe_at`/`last_error`/`rx_bytes`/`tx_bytes`。TTL 到期的隧道由后台 reaper 停止并清理。

健康探测每 10 秒通过 ns 内 agent 读取 `api.ipify.org:80` 的出口 IP（HTTP 失败时回退到 443 CONNECT）。每次探测结果更新进程内 EWMA 成功率（`alpha=0.3`，初值 `0.5`）；按 `country` 选节点和换节点时优先选择当前分数最高的候选（仍受 API 排序和 100 个候选上限约束）。连续 2 次失败或 openvpn 退出时：把当前节点加入 10 分钟黑名单，在同一 slot/relay 端口上重建，最多尝试 3 个替代节点；换节点期间 API `state` 为 `starting`，成功后恢复 `running`，客户端端口不变。

达到 `--max-tunnels` 时，新创建会淘汰 `last_used_at` 最旧的运行中隧道；relay 客户端接入会更新 `last_used_at`，健康探测走直连不会污染 LRU。`serve` 启动时只扫描本实例 slot 区间、本实例运行目录和匹配的进程 cmdline，清理上次崩溃残留，不触碰其他实例。

流量：agent 在 ns 内读取 `/proc/net/dev` 的 `tun0` 收发字节，控制面随健康探测每 10 秒采样一次，按增量累计（换节点后继续累加），通过 `/v1/tunnels` 的 `rx_bytes`/`tx_bytes` 和 `/metrics` 的 `vpngate_socks_tunnel_bytes_total{tunnel,direction}` 暴露。计数只存在内存，重启丢失，精度受 10 秒采样间隔限制。

每个隧道在内存中保留 openvpn/agent 日志 ring（500 行，行前缀 `openvpn:`/`agent:`）；`GET /v1/tunnels/{id}/logs` 返回 JSON `{id, lines}`。`/metrics` 暴露隧道状态、黑名单、创建/删除/LRU/TTL、换节点、健康探测计数和每隧道 `vpngate_socks_tunnel_bytes_total{tunnel,direction}`。

UDP ASSOCIATE 使用同一 SOCKS5 端口：TCP 控制连接发 `CMD=3`，回复的 `BND.ADDR:BND.PORT` 就是 `127.0.0.1:2000N`；客户端随后把带 SOCKS5 UDP 头的报文发到该 UDP 端口。v1 支持 IPv4、要求 `FRAG=0`，每个隧道同时只支持一个 UDP 关联。

可选 RFC1929：credentials 文件格式为单行 `username:password`（UTF-8，密码可含冒号，各不超过 255 字节）；`tunnel up`/`serve` 用 `--auth-file PATH` 或 `VPNGATE_SOCKS_AUTH_FILE` 启用，客户端用 SOCKS5 username/password。启用后健康探测也会认证；HTTP API 是独立的可选 bearer token 认证。

PAC 规则文件把域名后缀映射到 tunnel id，`GET /v1/pac` 每次按当前 running 隧道端口生成脚本：

```json
{"default":"DIRECT","rules":[
  {"domain":"*.example.com","tunnel":"t1"},
  {"domain":"netflix.com","tunnel":"t2"}
]}
```

```bash
sudo ./target/release/vpngate-socks --db /var/lib/vpngate-socks/vpngate.db \
  serve --pac-file /etc/vpngate-socks/pac.json
# 浏览器 PAC URL: http://127.0.0.1:8080/v1/pac
```

未匹配域名走 `default`（`DIRECT` 或 tunnel id）；规则目标不在 running 状态时返回不可用代理（fail closed），不会回落直连。启用 RFC1929 时 PAC 端点返回 409，避免把无认证 SOCKS5 暴露给浏览器。

节点预热：`serve --prewarm 2` 启动后按缓存节点数选择 top-2 国家，每国创建一个隧道（也可 `--prewarm-country JP,US` 指定）；预热最多占 `--max-tunnels`，不驱逐已有隧道。每个国家最多尝试 3 个节点，失败节点进入 10 分钟黑名单。预热隧道就是普通 `t1...` 隧道，可直接通过 `GET /v1/tunnels` 或 PAC 使用。

控制台：浏览器打开 `http://127.0.0.1:8080/dashboard`（`/` 自动重定向）。界面为中文，页面内嵌 HTML/CSS/JS，无外部资源，每 5 秒拉取 `/v1/tunnels`、`/metrics` 和 `/v1/alerts`；顶部只保留运行/启动/停止、黑名单和告警，其他计数在 `/metrics`。隧道表显示端口、出口 IP、RX/TX、TTL、错误和最近告警。“VPN Gate 节点”面板从 `/v1/nodes` 加载本地缓存，支持国家/协议/排序/数量筛选，点“从 VPN Gate 获取”会调用 `POST /v1/nodes/fetch` 重新抓取并替换缓存；`API Ping` 是 VPN Gate 缓存值，`连接延迟` 是服务端对节点 IP:端口的 TCP 握手耗时（不是 ICMP；UDP 节点不支持）。点“测连接”测单行；“一键测连接”并发（最多 6 个）检测当前列表并汇总成功/失败数量；节点面板右上角“测 VPN Gate”测本服务器到 `https://www.vpngate.net/api/iphone/` 的 HTTPS 首字节耗时并显示 HTTP 状态；节点表支持勾选/全选，最多选 8 个后“批量添加”依次创建隧道（容量不足会按 LRU 淘汰旧隧道），完成后显示成功/失败数量；隧道面板右上角“复制聚合订阅”调用 `GET /v1/subscription`，复制所有运行中隧道的 Clash SOCKS5 YAML（RFC1929 启用时包含凭据）；点“选用”会把节点 ID 填入创建表单；“新建隧道”表单支持按国家或精确节点 ID 创建（可选协议、TTL、slot），每行有“删除”按钮；写操作走同一套 `/v1` API 和 token。配置 API token 后，页面在 401 时弹窗索取令牌，存放在 `sessionStorage`（不落盘）；顶部“令牌”按钮可替换/清除。面板 HTML 本身公开，数据请求受 API token 保护。

告警：`/v1/alerts` 保留最近 200 条，包含健康失败达到阈值、换节点/换节点耗尽、节点启动失败、容量淘汰/阻塞、prewarm 耗尽、出口 IP 变化和 `exit_ip_mismatch`。健康探测经 `api.ipify.org:80` 读取出口 IP；首次观测到出口 IP 时若与节点 IP 不同，发 `exit_ip_mismatch`（warning），提示节点侧可能是 NAT，不判失败；后续变化发 `exit_ip_changed`。HTTP 探测失败会回退到 443 CONNECT 健康检查。

多实例：每个 `serve` 用 `--instance NAME --slot-base N` 占用一段不重叠的全局 slot，地址、netns/veth、relay 端口和 iptables 规则都由 slot 派生；实例默认运行目录 `/run/vpngate-socks/instances/<name>`，启动对账只清理自己的 slot/运行目录，不会清理其他实例。示例：

```bash
# 实例 A：slot 1..2，API 18080
sudo ./target/release/vpngate-socks serve --instance a --slot-base 1 \
  --max-tunnels 2 --listen 127.0.0.1:18080
# 实例 B：slot 3..4，API 18081
sudo ./target/release/vpngate-socks serve --instance b --slot-base 3 \
  --max-tunnels 2 --listen 127.0.0.1:18081
```

不同实例必须使用不同 `--instance`、不同 slot 区间和不同 HTTP 端口；默认实例 `default` 仍使用旧 `/run/vpngate-socks/t/<slot>` 布局。

### `tunnel up <NODE_ID>`

前台创建单个隧道。需要 root；Ctrl-C 或 SIGTERM 触发清理。

| 选项 | 说明 |
|---|---|
| `--slot N` | netns/slot 编号 1..254；默认取第一个空闲 slot |
| `--relay-port PORT` | 本地 relay 端口；默认 `20000 + slot` |

输出两个 SOCKS5 端点：

- `127.0.0.1:2000N`：进程内薄 relay，兼容只认 `localhost:port` 的工具；
- `10.200.N.2:1080`：ns 内 agent 直连，绕过 relay。

M1 不支持 `tunnel down` / `tunnel list`；停止前台进程即可。

## M1 行为

- 每隧道一个 netns `vgN` + veth；宿主侧 `10.200.N.1/30`，ns 侧 `10.200.N.2/30`。
- ns 内只有到节点 IP 的 `/32` 路由；openvpn `CONNECTED` 后添加 `default dev tun0`。tun down/退出时没有默认路由，流量 fail closed。
- 宿主自动加 per-slot NAT/FORWARD/INPUT/OUTPUT 规则，退出时删除；脚本使用 `iptables -w` 等锁。
- openvpn 读取归一化配置：`remote` 重写为节点 IP、`dev tun0`、`route-nopull`、`script-security 1`；拒绝 plugin/脚本/management 等指令。
- agent 在 ns 内解析域名，使用 openvpn `PUSH_REPLY` 的 `dhcp-option DNS`（取不到则 fallback `1.1.1.1`）；不使用宿主 `getaddrinfo`。
- 日志：`/run/vpngate-socks/t/<slot>/openvpn.log`、`agent.log`；失败时保留，干净退出时删除。
- 停止顺序：relay → agent → openvpn 进程组（TERM/KILL）→ 删除 iptables 规则 → 删除 netns/veth → 删除运行目录。

## 数据模型

SQLite schema 版本为 `PRAGMA user_version = 1`，包含：

| 表 | 内容 |
|---|---|
| `nodes` | 节点元数据 + 从 OpenVPN 配置提取的 `proto/remote_host/remote_port/cipher` |
| `node_configs` | 每个节点的原始 base64 OpenVPN 配置，供 `tunnel up` 使用 |
| `fetch_runs` | 每次抓取的时间、来源、节点数、耗时 |

抓取流程是单事务：`DELETE FROM nodes` → 插入节点和配置 → 记录 `fetch_runs` → commit。任一插入失败会回滚。

## API 解析说明

- 首行 `*vpn_servers`，末尾一行 `*`，表头以 `#` 开头；
- 数据行 15 列，最后一列是 base64 编码的 `.ovpn`；
- 用 CSV parser 处理带引号的字段，不按逗号 split；
- 配置解析只提取 `proto`、`remote`、`cipher`，并跳过 `<ca>/<cert>/<key>` 内联块；
- base64 损坏时保留节点元数据，但 `proto` 为空；
- `Speed` 单位未在 API 文档中明确，排序只用相对值。

建议抓取频率 10–15 分钟；一次响应约 1.3 MB。

## 构建与检查

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

当前 58 个测试，覆盖 CSV 装饰行/引号/CRLF、配置白名单、SQLite 原子替换、SOCKS5 CONNECT/UDP ASSOCIATE/RFC1929/错误码、TCP/UDP relay、PAC 域名匹配/fail-closed、告警 ring、EWMA 评分、API token 常量时间比较、流量计数/重置、`/proc/net/dev` 解析、多实例 slot 区间/运行目录、netns 地址规划、slot/TTL/黑名单/LRU 校验、日志 ring、DNS 解析、schema 版本保护。

## 文档

- [docs/architecture.md](docs/architecture.md) — 拓扑、netns/路由、DNS、配置安全、生命周期
- [docs/operations.md](docs/operations.md) — M0/M1 运维、systemd（M2）、NAT、验收测试、故障排查
- [docs/roadmap.md](docs/roadmap.md) — M1 完成项、M2/M3 任务、决策记录

## 安全与合规

M0 没有网络监听，也不会执行节点配置。M1/M2/M3：

- relay/API 默认只 bind `127.0.0.1`，agent 只 bind veth 地址；SOCKS5 可启用 RFC1929，HTTP API 可启用 bearer token。未启用 token 时不要暴露到 LAN/公网；`/healthz`、`/metrics`、`/dashboard` 和 `/v1/pac` 始终公开。
- 公共节点不可信：出口能看到流量元数据、明文 HTTP/DNS、SNI，能注入/钓鱼；HTTPS 内容仍是端到端加密，但不要把公共节点当匿名或可信出口。
- 节点配置白名单；禁止 `plugin`/`up`/`down`/脚本；`--script-security 1`。
- VPN Gate 是志愿者实验项目；商用或滥用可能违反其条款，并受当地法律约束。

## 仓库结构

```text
.
├── Cargo.toml
├── src/
│   ├── main.rs      # CLI 入口
│   ├── lib.rs
│   ├── api.rs       # API 抓取 + CSV/配置解析
│   ├── db.rs        # SQLite schema + 事务/查询
│   ├── openvpn.rs   # 配置白名单/归一化
│   ├── netns.rs     # netns/veth/路由/NAT
│   ├── tunnel.rs    # 前台隧道生命周期
│   ├── socks5.rs    # ns 内 SOCKS5 agent
│   ├── relay.rs     # 127.0.0.1 -> agent relay
│   ├── model.rs
│   ├── cli.rs
│   └── output.rs
└── docs/
    ├── architecture.md
    ├── operations.md
    └── roadmap.md
```
