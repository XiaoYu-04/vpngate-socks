# 架构

本文描述 M0/M1/M2/M3 与住宅网关（M4）已实现的设计。M1 是前台单隧道；M2 的 `serve`/CRUD/池/TTL/健康/LRU/对账/systemd/metrics/logs 已实现，8 并发已验收；M3 的 IPv4 UDP ASSOCIATE、RFC1929、PAC、节点预热、指标面板、告警、多实例隔离和可选 HTTP API bearer token 认证已实现。M4 在启动时抓取全量节点，后台经真实隧道逐节点访问 ippure 做住宅检测，只把住宅 IP 暴露为本地按需 SOCKS 网关；节点选择使用进程内 EWMA 成功率评分。

## 目标与非目标

目标：

- 从 VPN Gate API 维护一个可过滤的节点目录。
- 每个活跃隧道暴露一个本地 SOCKS5 端点。
- 隧道之间强隔离；断线时 fail closed，不回落物理网卡。
- Linux 单机、按需隧道（物理 slot 上限 254）、systemd 部署。
- Rust 负责控制面、SOCKS5、DNS、健康检查；OpenVPN 用系统二进制。

v1 非目标：

- 纯 Rust 重写 OpenVPN。
- WireGuard（VPN Gate 不提供）。
- macOS/Windows。
- 预热门节点、IPv6 UDP、GUI、商业多租户。
- 把公共节点当匿名或可信出口。

## 关键决策

| 决策 | 选择 | 理由 |
|---|---|---|
| 隧道实现 | 系统 `openvpn` 2.6+ 子进程（实测 2.7.0） | VPN Gate 只提供 OpenVPN/L2TP/SSTP；Rust 无成熟 OpenVPN 客户端 |
| 隔离 | 每隧道一个 netns + veth | 断线即无默认路由；DNS 在 ns 内解析，不泄漏 |
| 数据面 | `vpngate-socks agent`，SOCKS5 CONNECT + UDP ASSOCIATE + RFC1929 | 每 ns 一个进程，控制 DNS/错误/指标 |
| 入口 | 默认 `127.0.0.1:2000N` 薄 relay（TCP + UDP） | 兼容只认 `localhost:port` 的工具；直连地址保留 |
| 控制面 | M1 `tunnel up` 前台；M2 `serve` + axum | M2 已有 CRUD/池/TTL/健康/LRU/对账/systemd/metrics/logs；8 并发已验收 |
| 控制面认证 | 可选 bearer token 文件；默认关闭 | 不引入用户库/会话；loopback 默认，token 只保护 `/v1/*`（PAC 除外） |
| DNS | hickory-resolver + OpenVPN pushed DNS | 查询走 tun，不碰宿主 resolver |
| 进程事件 | OpenVPN management unix socket | `CONNECTED` 是权威信号；流量字节由 agent 读 ns 内 `/proc/net/dev` 的 tun0 计数 |
| 部署 | Linux；M1 root 前台，M2 systemd | netns 需要 `CAP_NET_ADMIN`/`CAP_SYS_ADMIN` |
| 规模 | M1 前台单隧道；M2 8 个并发；M3 启动预热 top-N 国家、多实例 | 先验证稳定性；M2 按需创建，M3 可选预热/分片 |
| 多实例 | 独立实例名、全局 slot 区间、运行目录 | 地址/netns/端口/NAT 由 slot 派生，不共享 slot |
| 住宅网关 | 每住宅节点固定 SOCKS/VLESS 端口；面板选择并连接后才建隧道；取消 8 个上限 | 用户显式选择节点；订阅只含 running 节点；VLESS 不改变底层 OpenVPN 节点 |
| 住宅检测 | 启动 + 每 24 小时经真实隧道请求 ippure | 只保留 `isResidential=true`；检测结果持久化，扫描期间保留旧列表 |
| 协议 | TCP CONNECT + IPv4 UDP ASSOCIATE；可选 RFC1929；动态 PAC；可选 API token | UDP/认证/PAC/API token 已实现 |

## M0：节点目录

```text
VPN Gate API
    │  HTTPS (reqwest, gzip, 30s timeout, 8 MiB cap)
    ▼
CSV reader (csv crate)
    │  跳过 *vpn_servers / #header / *
    │  15 列，最后一列 base64 .ovpn
    ▼
配置解析
    │  base64 decode
    │  提取 proto / remote / cipher
    │  跳过 <ca>/<cert>/<key> 内联块
    ▼
SQLite 事务
    │  DELETE nodes → INSERT nodes + node_configs → INSERT fetch_runs
    ▼
CLI: nodes list / nodes stats
```

关键不变量：

- 抓取结果为空时拒绝替换缓存（`fetch_nodes` 和 `Db::replace_all` 双重保护）。
- 替换在单个 SQLite 事务里完成；失败回滚，旧目录保留。
- schema 版本用 `PRAGMA user_version` 管理；数据库比二进制新时拒绝打开。
- `node_configs` 保存原始 base64，M1 直接读取，不需要重新抓取。
- `nodes.id = ip:remote_port`；同一 `ip:port` 在本次抓取中后写覆盖先写。

## M1：单隧道（已实现）

- `tunnel up <node-id>` 前台创建 netns/veth，启动 openvpn 和 agent，退出时清理。
- 模块：`openvpn`（配置白名单）、`netns`（netns/veth/NAT）、`tunnel`（生命周期）、`socks5`（agent）、`relay`。
- 已真实验收：入口 `219.100.37.9`，SOCKS5 出口 `219.100.37.233`；pushed DNS `10.233.254.254`；tun down 后请求失败；SIGTERM 清理 netns/veth/iptables/运行目录。
- M1 只支持一个前台进程；M2 已加 serve/CRUD/池/TTL/健康检查/启动对账。

## M2：控制面（已实现）

- `serve` 是 axum HTTP 控制面；CLI 默认 `127.0.0.1:8080`，当前 systemd 部署示例为 `0.0.0.0:8080`。
- 已实现：`GET /healthz`、`GET /v1/nodes`、`GET/POST /v1/tunnels`、`DELETE /v1/tunnels/{id}`。
- 已实现：内存 manager、slot/relay 池（最多 8）、按 `node_id` 或 `country` 选节点、watch/oneshot 启停、SIGTERM 全局清理。
- 已实现：`ttl_sec`（默认 3600，1..86400）和后台 reaper；到期后停止隧道并清理。
- 已实现：每 10 秒通过 ns 内 agent 探测 `api.ipify.org:80` 并读取出口 IP（HTTP 失败回退 443 CONNECT）；连续 2 次失败或 openvpn 退出后，黑名单当前节点 10 分钟并在同 slot/relay 端口重建，最多 3 次替代。
- 已实现：达到 `max_tunnels` 时淘汰 `last_used_at` 最旧的运行中隧道；relay 客户端接入更新 activity，健康探测走直连不参与 LRU。
- 已实现：启动对账按实例 slot 区间/运行目录/`/proc` cmdline 清理残留，TERM/KILL 并删除规则/链接/目录，不影响其他实例。
- 已实现：`packaging/vpngate-socks.service`，专用 `vpngate-socks` 用户 + ambient `CAP_NET_ADMIN`/`CAP_SYS_ADMIN`；`StateDirectory`、共享 `/run/vpngate-socks`、私有 xtables lock、`/run/netns` 权限、systemd 停机和崩溃重启。
- 已实现：`GET /metrics` 暴露隧道状态、黑名单、创建/删除/LRU/TTL/换节点/健康探测计数。
- 已实现：每隧道 500 行 openvpn/agent 日志 ring；`GET /v1/tunnels/{id}/logs?limit=N` 返回最近 N 行（默认 200）。
- 已实现：agent statistics socket 除 active/last_error 外上报 ns 内 `tun0` 的 `rx_bytes`/`tx_bytes`；控制面每 10 秒随健康探测采样，按 delta 累计到 `TunnelRecord`，替换节点后继续累加。API DTO 暴露 `rx_bytes`/`tx_bytes`，`/metrics` 暴露 `vpngate_socks_tunnel_bytes_total{tunnel,direction}`。计数只在内存，进程重启丢失。
- 已验收：API 创建、SOCKS5 出口、DELETE、TTL、健康换节点/黑名单、LRU 淘汰、SIGKILL 后重启对账、SIGTERM 清理、systemd 启停/重启、metrics/logs 查询、8 隧道并发。
- 已实现：进程内 EWMA 成功率评分，健康探测成功/失败更新；`country` 选节点和 replacement 优先最高分候选（初值 0.5，`alpha=0.3`）。
- 已实现：可选 bearer token 控制面认证，详见 M3 和 API 章节。

## 拓扑（M1/M2/M3/M4 已实现）

```mermaid
flowchart LR
  C["客户端"]
  subgraph HOST["宿主 Linux"]
    R["relay TCP<br/>127.0.0.1:2000N"]
    RU["relay UDP<br/>127.0.0.1:2000N"]
    CTL["serve / tunnel up<br/>netns / openvpn / relay"]
    subgraph NS["netns vgN"]
      A["agent TCP<br/>10.200.N.2:1080"]
      AU["agent UDP<br/>10.200.N.2:1081"]
      T["tun0"]
      O["openvpn"]
      V["veth eth0<br/>10.200.N.2/30"]
    end
    VH["veth vgN<br/>10.200.N.1/30"]
    NAT["MASQUERADE<br/>10.200.N.0/30"]
    W["物理网卡"]
  end
  N["VPN Gate 节点"]
  C -->|"SOCKS5 TCP"| R
  C -.->|"SOCKS5 UDP 数据"| RU
  R -->|"TCP"| A
  RU -.->|"UDP"| AU
  A -->|"默认路由 dev tun0"| T
  AU -.->|"目标 UDP"| T
  O --- T
  O -.->|"外层 TCP/UDP"| V
  V --- VH
  VH --> NAT --> W
  O ==>|"加密隧道"| N
  CTL -.->|"netns / 进程 / 路由"| A
```

M1 的 `tunnel up`、M2 的 `serve` 和 M3 的 UDP/认证数据面共用图中的 relay、agent、netns 和 openvpn。UDP 关联只在 TCP `CMD=3` 期间存在；RFC1929 在建链前完成。

## M3：UDP ASSOCIATE、RFC1929、PAC、预热、面板、告警、多实例与 API 认证（已实现）

### UDP ASSOCIATE

- 控制面：客户端在 TCP SOCKS5 连接发 `CMD=3`；agent 在 ns 内 bind `10.200.N.2:1081`，回复 `BND=127.0.0.1:2000N`。
- 数据面：host relay 在 `127.0.0.1:2000N/UDP` 收客户端带 SOCKS5 UDP 头的报文，用绑 `10.200.N.1` 的 socket 转发到 agent `10.200.N.2:1081`。
- agent 解析 `RSV/FRAG/ATYP/DST.ADDR/DST.PORT`，域名用 pushed DNS 解析；目标 socket 绑 `0.0.0.0:0`，由路由选择 tun0 源地址，避免显式 veth 源地址被 VPN 丢弃。
- 目标响应按源地址封装回客户端；host relay 记住最近 UDP 客户端并回发。UDP 客户端报文也更新 LRU activity。
- TCP 控制连接关闭 → association 退出，固定 UDP 端口释放。

已实测：同一 association 访问本机 echo、pushed DNS、`1.1.1.1:53`、`8.8.8.8:53` 均收到响应。限制：IPv4 only、`FRAG=0`、每个隧道同一时间一个 UDP association。

### RFC1929

- credentials 文件格式：单行 `username:password`，UTF-8，各字段 1..255 字节；密码可含冒号，`serve`/`tunnel up` 通过 `--auth-file` 或 `VPNGATE_SOCKS_AUTH_FILE` 启用。
- agent 只提供/接受 method `0x02`；客户端未提供用户名密码方法时返回 `0xFF`，密码错误返回 RFC1929 `[1,1]`，不回退无认证。
- 用户名和密码做常量时间比较，错误日志不包含凭据。
- `serve` 启动时加载 credential，并把同一文件路径传给新 agent；健康探测也先完成 RFC1929，避免启用认证后误判节点不健康。
- HTTP API 使用独立的可选 bearer token 认证；systemd 示例 bind `0.0.0.0` 时建议启用 token 和防火墙。

已实测：无认证客户端被拒绝、错误密码返回 `[1,1]`、正确密码完成 TCP CONNECT 和 UDP DNS、`/metrics` 探测 2 次失败 0 次。

### API 认证

- `serve --api-token-file PATH`（或 `VPNGATE_SOCKS_API_TOKEN_FILE`）读取单行 token；未设置时行为不变。空文件/超过 1024 字节启动失败。
- 中间件保护所有 `/v1/*` 路径，唯一例外是 `/v1/pac`；`/healthz`、`/metrics`、`/dashboard` 和 `/` 始终公开。
- 客户端发送 `Authorization: Bearer <token>`；缺失/错误返回 401 JSON `{"error":"missing or invalid API token"}` 和 `WWW-Authenticate: Bearer`。
- token 比较使用常量时间实现；token 只在启动时加载，轮换需重启。
- systemd 服务用户读取 `root:vpngate-socks 0640` 文件；手动 root 前台可用 `0600`。API token 与 SOCKS5 RFC1929 credentials 独立。
- dashboard 在 401 时弹窗索取令牌，存 `sessionStorage`（不落盘），顶部“令牌”按钮可替换/清除。
- 已实测：无 token 401、带 token 200/创建/删除/日志成功；`/healthz`/`/metrics`/`/dashboard` 200；`/v1/pac` 未配置时 409（未被 401 拦截）；带 token 面板加载隧道和告警。

### PAC

- `serve --pac-file PATH`（或 `VPNGATE_SOCKS_PAC_FILE`）加载 JSON：`default` 为 `DIRECT`/tunnel id，`rules[]` 把域名后缀映射到 tunnel id。
- `GET /v1/pac` 每次从当前 running 隧道生成 `FindProxyForURL`；`Content-Type: application/x-ns-proxy-autoconfig`、`Cache-Control: no-store`。
- 规则先用精确 host 匹配，再用 `dnsDomainIs(host, ".suffix")`；域名小写，支持 `*.example.com` 写法。
- 规则目标或默认 tunnel 不在 running 时返回 `SOCKS5 127.0.0.1:1`（fail closed），不回落直连；未匹配且 default=DIRECT 才直连。
- RFC1929 启用时 PAC 返回 409：PAC 无法安全携带凭据，避免把无认证 SOCKS5 暴露给浏览器。
- 已实测：空规则下目标全部 fail-closed；创建 t1/t2 后动态变为 20001/20002；auth+PAC 返回 409。

### 节点预热

- `serve --prewarm N`（或 `VPNGATE_SOCKS_PREWARM`）在 HTTP listener 启动后后台执行，不阻塞 `/healthz`。
- 默认按缓存节点数选取 top-N 国家；`--prewarm-country JP,US` 可显式指定。每国创建一个隧道，最多占用 `max_tunnels`。
- 预热使用 `create_lock` 串行化，但不调用 LRU 驱逐；容量被用户占满时停止预热。
- 每国最多尝试 3 个节点；初始化失败节点进入 600 秒黑名单，下一次尝试选择同国下一节点。
- 预热隧道是普通记录，查询、PAC、TTL、健康检查和 DELETE 行为一致。

### 住宅网关与面板（M4）

- SQLite schema v2 新增 `node_checks`（最近检测结果）和 `gateway_ports`（节点到本地端口的稳定映射）；`nodes`/`node_configs` 仍由抓取事务替换。`node_checks` 不随 `nodes` 删除，扫描期间可继续展示上一轮结果。
- `scan_loop` 在服务启动后立即执行一轮，之后每 24 小时；`POST /v1/scan` 可手动触发。扫描先抓取全量 VPN Gate 节点并替换目录，读取每个节点，默认 6 个并发（可通过 `--scan-concurrency`/`VPNGATE_SOCKS_SCAN_CONCURRENCY` 或 `POST /v1/scan/concurrency` 调整；并发数不超过 `max_tunnels`）创建临时隧道（`evict=false`）、经 SOCKS5 请求 `https://my.ippure.com/v1/info`、保存 `node_checks`，再停止临时隧道。完成前旧检测结果仍保留；`GET /v1/scan/status` 暴露 phase/total/completed/current/residential。
- 检测成功时 `residential = isResidential`，保存出口 IP、国家、ASN、组织、欺诈分；失败记录 `reachable=false` 和错误。控制台只从 `/v1/residential` 读取 `residential=1` 且仍在 `nodes` 中的行，并按 IP 去重。
- `gateway_ports` 为每个住宅节点分配 `31000..31253` 的稳定端口；启动/扫描中/扫描结束都会刷新映射。`serve` 在启动时绑定整个端口段（127.0.0.1），每个 listener 按当前端口映射查节点。
- 首次有客户端连到某端口时，`gateway_endpoint` 在 `create_lock` 下复用该节点 running 隧道或创建新隧道（TTL 3600，容量满时 LRU 驱逐），客户端字节被双向转发到隧道的 SOCKS5 relay。一次导入 62 个节点不会预先启动 62 条隧道。
- `GET /v1/subscription` 输出 Base64 编码的换行分隔 `socks://<Host>:<port>#<country>-<ip>`（仅 running）；`GET /v1/subscription/clash` 输出 Clash YAML（proxies + select 组 + MATCH）；`GET /v1/subscription/vless` 输出 VLESS TCP 链接，`GET /v1/subscription/clash-vless` 输出 VLESS Clash YAML；`GET /v1/nodes/{id}/subscription` 输出单节点链接。Host 取自 HTTP 请求，v2rayN/Clash 可分别导入。
- `GET /dashboard` 返回重写后的中文 `assets/dashboard.html`（编译时嵌入，无外部资源）：只显示住宅节点池、扫描进度、活跃隧道数、订阅 URL、已连接节点列表、节点表、独立“测延迟”动作与排序字段/升降序箭头（默认延迟升序）、连接/断开操作、勾选复制和单节点复制；TCP/UDP 节点有协议标记；TCP 节点用 TCP 握手测入口延迟，UDP 节点发送 OpenVPN `P_CONTROL_HARD_RESET_CLIENT_V2` 控制报文并测量 server reset 响应 RTT；不再展示原始节点 CRUD、隧道创建或告警面板。API token 启用时面板在 401 后弹窗并把 token 存在 `sessionStorage`。
- 实测：启动扫描 98 个节点时旧住宅表仍可展示；`/v1/residential` 返回 34 个去重住宅节点；通过 `127.0.0.1:31022` 首次 SOCKS5 连接约 9 秒建链并返回 `isResidential=true`；Base64 订阅可解码为全部住宅节点链接；带/不带 token 的 `/v1/residential` 分别为 200/401。

### 告警与出口 IP

- 内存 ring 保存最近 200 条告警，`GET /v1/alerts?limit=N` 返回 JSON；`/metrics` 增加 `vpngate_socks_alerts_total`。
- 事件：`health_failures`（连续 2 次）、`node_replaced`、`replacement_exhausted`/`replacement_limit`、`node_start_failed`、`capacity_eviction`/`capacity_blocked`、`prewarm_exhausted`、`exit_ip_changed`、`exit_ip_mismatch`。
- 健康探测优先 CONNECT `api.ipify.org:80` 并发 HTTP GET，解析出口 IP；失败时回退到 443 CONNECT 健康检查且本次不产生 exit IP。
- 首次观测到出口 IP 且与节点 IP 不同 → `exit_ip_mismatch`（warning，提示节点侧 NAT），不判失败；后续成功探测变化 → `exit_ip_changed`。换节点时清空，避免旧出口误报。
- 每次探测成功/失败更新 `NodeScores` 的 EWMA（`alpha=0.3`，初值 0.5）；`country` 选节点和 replacement 使用该分数。仅进程内，重启丢失。
- 告警消息在入 ring 前截断到 800 字符，日志同样使用截断后的消息。
- 已实测：capacity eviction 告警、节点启动失败告警、exit IP 写入 DTO、`exit_ip_mismatch`（节点 `219.100.37.88`/出口 `219.100.37.238`）、面板显示告警；62 个测试。
- 流量计数已实测：真实隧道经 SOCKS5 下载 200000 字节后，`rx_bytes` 226921、`tx_bytes` 11585，`/metrics` 同名 counter 与面板 RX/TX 一致；节点替换后累计值继续增长。

### 多实例隔离

- `serve --instance NAME --slot-base N` 为实例分配全局 slot 区间 `N..N+max_tunnels-1`；不同实例必须不重叠。
- 由于 netns/veth 名称、`10.200.<slot>.1/2` 地址、relay `20000+slot` 和 per-slot iptables 都由全局 slot 派生，区间不重叠即地址/端口/NAT 隔离。
- 默认实例 `default` 运行目录仍为 `/run/vpngate-socks/t/<slot>`；其他实例为 `/run/vpngate-socks/instances/<name>/t/<slot>`。
- 启动对账只扫描本实例的 slot 区间/运行目录，进程 cmdline 必须匹配本实例运行目录；因此一个实例重启不会杀另一个实例的 netns/进程。
- API、dashboard、PAC 和指标各自属于实例自己的 HTTP 监听端口；tunnel ID 为全局 `t<slot>`。
- 已实测：a/slot 1 与 b/slot 9 同时运行，slot/dir/netns/port 隔离；SIGKILL a 后重启只清 vg1，b 的 vg9 和 SOCKS5 出口保持可用；62 个测试。

## 地址与端口规划

| 项 | 值 |
|---|---|
| slot | `1..254`；每个实例独占一段不重叠区间 |
| 宿主 veth | `10.200.<slot>.1/30` |
| ns veth | `10.200.<slot>.2/30` |
| agent TCP | `10.200.<slot>.2:1080` |
| agent UDP | `10.200.<slot>.2:1081`（关联期间） |
| 默认 relay | `127.0.0.1:20000 + slot`（TCP + UDP） |
| 住宅网关 | `127.0.0.1:31000..31253`（按需 SOCKS5） |
| 隧道设备 | 每个 ns 内固定 `tun0` |
| 默认实例运行目录 | `/run/vpngate-socks/t/<slot>/` |
| 多实例运行目录 | `/run/vpngate-socks/instances/<name>/t/<slot>/` |
| 状态库 | `/var/lib/vpngate-socks/vpngate.db` |

`vpngate-socks` 二进制用 `current_exe()` 的绝对路径通过 `ip netns exec` 启动 agent，避免 PATH/`/proc/self/exe` 解析错误。

## 路由与 kill switch

每个隧道：

```bash
ip netns add vgN
ip link add vgN type veth peer name eth0 netns vgN
ip addr add 10.200.N.1/30 dev vgN && ip link set vgN up
ip netns exec vgN ip link set lo up
ip netns exec vgN ip addr add 10.200.N.2/30 dev eth0
ip netns exec vgN ip link set eth0 up
ip netns exec vgN ip route add <nodeIP>/32 via 10.200.N.1
# openvpn 在 ns 内启动；CONNECTED 后：
ip netns exec vgN ip route add default dev tun0
```

不变量：

- ns 内 **没有** 经 veth 的默认路由；只有到 VPN 服务器 IP 的 `/32`。
- OpenVPN 外层 TCP/UDP 从 `10.200.N.2` 出 veth，宿主 MASQUERADE 到物理网卡。
- 数据流量默认路由指向 `tun0`；tun 消失/断开时没有默认路由，连接直接失败。
- ns 内关闭 IPv6，避免另一条出口。
- agent TCP/UDP listener 只 bind veth 地址；UDP 目标 socket 绑 `0.0.0.0:0` 以选择 tun0 源地址；relay 只 bind `127.0.0.1`。

宿主：

```bash
sysctl -w net.ipv4.ip_forward=1
iptables -t nat -A POSTROUTING -s 10.200.0.0/16 -o <wan> -j MASQUERADE
iptables -A FORWARD -i vg+ -o <wan> -j ACCEPT
iptables -A FORWARD -i <wan> -o vg+ -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT
```

生产环境使用独立 chain，启动/停止时只操作自己的规则；Docker 宿主需要把规则插到 Docker 的 FORWARD 规则之前。

## 组件

### `vpngate-socks serve`（M2/M3，已实现）

- axum HTTP API；CLI 默认 bind `127.0.0.1:8080`，systemd 示例 `0.0.0.0:8080`。
- 内存 manager：`starting` / `running` / `stopping`，最多 254 个隧道。
- slot/relay 池：`10.200.<slot>.0/30`、`127.0.0.1:(20000+slot)`；同一节点不允许重复活跃。
- `POST /v1/tunnels` 支持 `node_id` 或 `country`，可选 `proto`、`slot`、`ttl_sec`；创建需要 root。
- SIGTERM 停止 HTTP server，然后停止所有隧道并清理。
- 健康探测：每 10 秒 SOCKS5 `CONNECT api.ipify.org:80` + HTTP 读取出口 IP；HTTP 失败回退 443 CONNECT。连续 2 次失败或 openvpn 退出 → 黑名单 10 分钟 → 同 slot/relay 重建，最多 3 次。
- API DTO 暴露 `last_used_at`、`exit_ip`、`health_failures`、`last_probe_at`、`last_error`、`rx_bytes`、`tx_bytes`；换节点期间状态为 `starting`。
- LRU：满 8 个时淘汰 `last_used_at` 最旧的运行中隧道；relay TCP/UDP 接入更新 activity。
- 启动对账：按实例 slot 区间和运行目录扫描 netns/`/proc`，清理本实例上次崩溃残留。
- 预热：启动后按国家创建最多 N 个隧道，失败节点短黑名单并重试。
- 面板：`/dashboard` 自包含 HTML，每 5 秒拉取隧道 JSON、Prometheus 文本和最近告警；表格显示 RX/TX，支持创建和删除隧道。
- 告警：health/replacement/capacity/exit-IP 事件写入 200 条 ring。
- 流量：agent 从 ns 内 `/proc/net/dev` 读 tun0 rx/tx，经 stats socket 上报；控制面采样并累计，API 和 `/metrics` 暴露。
- systemd：`User=vpngate-socks`、ambient caps、`StateDirectory`、私有 `XTABLES_LOCKFILE`；`ExecStartPre` 创建共享 `/run/vpngate-socks` 并把 `/run/netns` 交给服务用户，避免单实例停止时删除其他实例运行目录。
- 停机：并行通知所有隧道停止，最多等待 25 秒；unit `TimeoutStopSec=45`。
- 观测：`/metrics` 是手写 Prometheus 文本（无额外依赖）；每隧道日志由 250ms 轮询 openvpn/agent 文件写入 500 行 ring，API 按 `limit` 取尾部。
- 已验收：8 个隧道同时 running，8 个 SOCKS5 并发出口成功，42 次健康探测全部成功；DELETE 后全部清理。
- 已实现：EWMA 成功率评分、可选 bearer token 控制面认证。

已实现 API：

```text
GET    /dashboard
GET    /
GET    /healthz
GET    /metrics
GET    /v1/pac
GET    /v1/alerts?limit=100
GET    /v1/nodes?country=JP&proto=tcp&limit=20
POST   /v1/nodes/fetch
GET    /v1/residential
GET    /v1/scan/status
POST   /v1/scan
GET    /v1/nodes/{id}/subscription
GET    /v1/nodes/{id}/latency
GET    /v1/vpngate/latency
GET    /v1/subscription        # Base64 SOCKS links, all residential nodes
GET    /v1/subscription/clash  # Clash YAML, SOCKS nodes
GET    /v1/subscription/vless  # Base64 VLESS links, ports 32000..32253
GET    /v1/subscription/clash-vless  # Clash YAML, VLESS nodes
GET    /v1/tunnels
POST   /v1/tunnels        {node_id? | country?, proto?, slot?, ttl_sec?}
DELETE /v1/tunnels/{id}
GET    /v1/tunnels/{id}/logs?limit=200
```

`ttl_sec` 默认 3600，范围 1..86400；到期由后台 reaper 停止并清理。未知字段会被拒绝。配置 `--api-token-file` 后，除 `/v1/pac` 外的 `/v1/*` 需要 `Authorization: Bearer <token>`；`/healthz`、`/metrics`、`/dashboard`、`/` 保持公开。

### `vpngate-socks agent`（M1，已实现）

- 在 ns 内运行，监听 TCP `10.200.N.2:1080`；UDP ASSOCIATE 期间 bind UDP `1081`。
- 手写 SOCKS5：greeting / CONNECT / UDP ASSOCIATE / reply；可选 RFC1929 用户名密码认证。
- CONNECT 支持 ATYP=domain（socks5h）、IPv4、IPv6；UDP 只支持 IPv4 目标。
- 域名用 hickory-resolver，显式 nameserver，查询从 ns 走 tun；优先 IPv4。
- UDP 关联解析 `FRAG=0` 的 SOCKS5 UDP 头，目标 socket 绑 `0.0.0.0:0`，按源地址封装响应。
- 通过 `/run/vpngate-socks/t/N/agent.sock` 上报活跃连接数和最后错误。
- 不校验客户端来源；RFC1929 是可选认证；HTTP API 使用独立的可选 bearer token。

### relay（M1，已实现）

- TCP：`127.0.0.1:2000N` → `10.200.N.2:1080` 的纯字节转发，不解析 SOCKS5。
- UDP：`127.0.0.1:2000N` 收 SOCKS5 UDP 报文，经绑 `10.200.N.1` 的 socket 转发到 agent `:1081`；返回报文发给最近客户端。
- TCP/UDP 接入都更新 LRU activity。

### openvpn（M1，已实现）

- 每隧道一个进程，在 ns 内运行。
- 读取归一化后的配置；固定 `tun0`。
- `--route-nopull`：不接收 pushed 路由，默认路由由控制面添加。
- `--management /run/vpngate-socks/t/N/mgmt.sock unix`：读取 `CONNECTED` 状态；字节数采集留给 M2。
- `--script-security 1`：只允许 OpenVPN 内建脚本，不执行配置里的用户脚本。

## 生命周期（M1 前台 + M2 目标）

```text
Requested → NsReady → VpnStarting → Connected → AgentReady → Healthy
                                                   │
                                                   ├─ probe failure → Degraded
                                                   └─ fatal → Failed
Failed/Degraded → 重启 ≤2 次（指数退避）→ 仍失败则黑名单 + 换节点
任意状态 → Stopping → 清理
```

- M1/M2 的状态只有 Starting → Connected → Running → Stopping；M2 健康失败会自动重建并换节点，`Degraded` 作为独立状态尚未暴露。
- 就绪信号：management socket 的 `>STATE:...,CONNECTED,SUCCESS`。
- M1/M2 写 `openvpn.log`/`agent.log`；M2 同时维护 500 行内存 ring，并通过 `GET /v1/tunnels/{id}/logs` 暴露尾部。
- 握手超时 30 秒；健康探测（M2）超时 5 秒。
- 清理顺序：relay → agent → openvpn 进程组（TERM/KILL）→ 删除 iptables 规则 → 删除 veth/netns → 删除运行目录。
- netns 里还有进程时，`ip netns del` 不会杀进程；必须先杀 pgid。
- M1 前台进程崩溃可能留下 netns/规则，需要手工清理；M2 `serve` 启动时按 netns/运行目录/`/proc` cmdline 对账清理。

## DNS

- 从 openvpn 日志的 `PUSH_REPLY` 解析 `dhcp-option DNS`；M1 实测节点返回 `10.233.254.254`。
- agent 用 hickory-resolver，显式指定该 DNS；查询 socket 在 ns 内，走 `tun0`。
- 拿不到 pushed DNS 时 fallback `1.1.1.1`，仍走 tun。
- 不使用 `getaddrinfo`：宿主 `/etc/resolv.conf` 常见 `127.0.0.53`（systemd-resolved），在 ns 内不可达；即使可达也是宿主解析。
- 客户端应使用 `socks5h` 语义（curl `--socks5-hostname`），把域名交给 agent。

## 节点配置安全

VPN Gate API 返回的 `.ovpn` 视为不可信输入。M1 已实现：

1. base64 解码后按行解析，**不直接** `openvpn --config` 原始内容。
2. 重写 `remote` 为 API 节点 IP，`dev tun0`，限制 `proto tcp|udp`。
3. 只允许白名单指令：
   `client`、`dev`、`proto`、`remote`、`cipher`、`data-ciphers`、`auth`、
   `nobind`、`persist-key`、`persist-tun`、`resolv-retry`、`verb`、
   内联 `<ca>/<cert>/<key>`。
4. 拒绝 `plugin`、`up`、`down`、`ipchange`、`route-up`、`script-security`、
   `management`、`daemon`、`log`、`log-append`、`writepid`、`config`、
   `setenv`、`chroot`、`user`、`group`、`cd`、`tmp-dir`、`status`、
   `auth-user-pass`、`pkcs12` 等。
5. 配置目录 `0700`，文件 `0600`；management socket 权限同样收紧。
6. `management` 由控制面在命令行显式加，不从节点配置读取。

采样观察（数量会变）：当前 API 配置的 `cipher` 为 `AES-128-CBC`，已带
`data-ciphers AES-128-CBC`，没有 `comp-lzo`/`tls-auth`/脚本/plugin，CA 为
ISRG Root X1。按这个 profile，OpenVPN 2.6+ 可直接连接（实测 2.7.0）；仍要
pin 版本并做 smoke test。多数节点是 TCP（采样中 90+/97），TCP-over-TCP 在
丢包下性能会塌，批量流量优先 UDP 节点。

## 节点选择与健康（M2：已实现）

M2 已实现按 `country`/`proto` 从缓存选节点、每 10 秒健康探测、连续失败自动换节点、10 分钟黑名单，以及进程内 EWMA 成功率评分。M1 由用户手动选节点。

- 缓存 API 的 `Score`、`Ping`、`Speed`、`NumVpnSessions`、`Uptime`。
- 过滤：国家、协议、端口 443、最低 Speed、最高 Ping、失败黑名单。
- 排序：先用 API `Score` 取前 100 个候选，再按进程内 EWMA 成功率选择最高分；未观测节点初值 0.5，成功/失败按 `alpha=0.3` 更新。`Speed` 单位未明确，只做相对排序；历史评分不持久化。
- 探测：通过该隧道的 SOCKS5 访问 `http://api.ipify.org`（443 CONNECT fallback），记录出口 IP 和延迟；首次出口 IP != 节点 IP 发 `exit_ip_mismatch`，后续变化发 `exit_ip_changed`；出口 IP 不等于节点 IP 视为可能的节点 NAT，不作为失败。
- 连续 2 次失败 → 黑名单 TTL + 换节点。
- 预热可选；未预热的节点首个请求仍承担握手延迟。

## 故障与泄漏分析

| 故障 | 预期行为 |
|---|---|
| openvpn 退出 | tun 消失，ns 内无默认路由；连接失败，不回落到物理网卡 |
| tun 被 down | 默认路由失效；已有连接断开，新连接失败 |
| agent 崩溃 | tunnel 进程收到退出事件；M2 黑名单当前节点并换节点重建 |
| 健康探测连续失败 | M2 黑名单当前节点，同 slot/relay 换节点重建（最多 3 次） |
| 控制面崩溃 | M2 `serve` 重启时按实例 slot/运行目录对账清理残留；M1 需手工清理 |
| serve SIGTERM | 停止所有隧道，删除 iptables/veth/netns/运行目录（已验收） |
| Ctrl-C / SIGTERM | 停止 relay/agent/openvpn，删除 iptables/veth/netns/运行目录 |
| API 返回空/格式变 | 解析为空 → 拒绝替换；旧缓存保留 |
| DNS 查询失败 | SOCKS5 返回错误；不回退宿主 resolver |
| NAT 规则丢失 | 外层 OpenVPN 连接失败或数据不通；fail closed |
| relay 端口冲突 | 启动失败/换端口；不静默复用错误端口 |

## 限制

- M1：一个前台隧道；M2：最多 254 个并发，slot 1..254。
- 支持 SOCKS5 CONNECT（TCP）、IPv4 UDP ASSOCIATE 和可选 RFC1929；HTTP API 可选 bearer token。
- UDP 不支持 `FRAG!=0`、IPv6 目标；每个隧道同一时间一个 UDP association。
- PAC 只支持 SOCKS5 代理串，不支持在 PAC 中携带 RFC1929 凭据；因此启用认证时 PAC 端点禁用。
- 预热是 best-effort，不保证每个国家都有可用节点；失败原因写入日志，可通过 API 重试。
- 预热只在启动时执行，不覆盖后续新增国家；未预热节点首次连接延迟高。
- 面板 HTML 公开且可管理，数据/写请求受可选 API token 保护；与 API 一样依赖 loopback bind。无 token 时本机访问者可创建/删除隧道。
- 面板每 5 秒轮询，Prometheus 解析失败时状态计数回退到隧道 JSON。
- 告警只在内存中，进程重启后丢失；没有 webhook/持久化。API 可选 bearer token，但 `/healthz`、`/metrics`、`/dashboard` 和 `/v1/pac` 始终公开。
- 流量计数每 10 秒采样一次，精度受采样间隔限制；计数只在内存中，重启丢失，不能当计费数据。
- 8 并发已实测；启动对账只覆盖本实例 slot/运行目录/已知 cmdline，未知残留需手工清理。
- 日志 ring 只在内存中，进程重启后丢失；磁盘日志仍按隧道运行目录保留，DELETE 时删除。
- systemd 单元会把 `/run/netns` chown 给 `vpngate-socks`；专用主机适用，和别的 netns 工具共用时需调整权限。
- M1 无 `tunnel down/list`；M2 通过 HTTP DELETE 停止。
- Linux only；netns/veth/MASQUERADE 是硬依赖。
- 单机可运行多个实例，但必须使用不同实例名、不重叠 slot 区间和不同 HTTP 端口；不支持两个实例共享 slot 区间。
