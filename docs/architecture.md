# 架构

本文描述 M0 已实现的部分，以及 M1 之后的目标设计。M1 之前的内容标注为“设计”；不要把设计当成已实现功能。

## 目标与非目标

目标：

- 从 VPN Gate API 维护一个可过滤的节点目录。
- 每个活跃隧道暴露一个本地 SOCKS5 端点。
- 隧道之间强隔离；断线时 fail closed，不回落物理网卡。
- Linux 单机、8 个并发隧道起步、systemd 部署。
- Rust 负责控制面、SOCKS5、DNS、健康检查；OpenVPN 用系统二进制。

v1 非目标：

- 纯 Rust 重写 OpenVPN。
- WireGuard（VPN Gate 不提供）。
- macOS/Windows。
- 预热门节点、UDP ASSOCIATE、SOCKS5 认证、GUI、商业多租户。
- 把公共节点当匿名或可信出口。

## 关键决策

| 决策 | 选择 | 理由 |
|---|---|---|
| 隧道实现 | 系统 `openvpn` 2.6 子进程 | VPN Gate 只提供 OpenVPN/L2TP/SSTP；Rust 无成熟 OpenVPN 客户端 |
| 隔离 | 每隧道一个 netns + veth | 断线即无默认路由；DNS 在 ns 内解析，不泄漏 |
| 数据面 | `vpngate-socks agent`，SOCKS5 CONNECT | 每 ns 一个进程，控制 DNS/错误/指标 |
| 入口 | 默认 `127.0.0.1:2000N` 薄 relay | 兼容只认 `localhost:port` 的工具；直连地址保留 |
| 控制面 | `vpngate-socks serve`，axum + SQLite | 单二进制；REST/CLI |
| DNS | hickory-resolver + OpenVPN pushed DNS | 查询走 tun，不碰宿主 resolver |
| 进程事件 | OpenVPN management unix socket | `CONNECTED`/字节数是权威信号，不抓日志 |
| 部署 | Linux + systemd | netns 需要 `CAP_NET_ADMIN`/`CAP_SYS_ADMIN` |
| 规模 | 8 个并发隧道，不预热 | 先验证稳定性；按需创建，TTL/LRU 回收 |
| 协议 | v1 只做 TCP CONNECT，无认证 | 先打通数据面；UDP/认证后置 |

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

## 目标拓扑（M1 起）

```mermaid
flowchart LR
  C["客户端"]
  subgraph HOST["宿主 Linux"]
    R["vpngate-socks relay<br/>127.0.0.1:2000N"]
    API["vpngate-socks serve<br/>axum + SQLite"]
    subgraph NS["netns vgN"]
      A["vpngate-socks agent<br/>10.200.N.2:1080"]
      T["tun0"]
      O["openvpn"]
      V["veth eth0<br/>10.200.N.2/30"]
    end
    VH["veth vgN<br/>10.200.N.1/30"]
    NAT["MASQUERADE<br/>10.200.0.0/16"]
    W["物理网卡"]
  end
  N["VPN Gate 节点"]
  C -->|"SOCKS5"| R
  R -->|"TCP"| A
  A -->|"默认路由 dev tun0"| T
  O --- T
  O -.->|"外层 TCP/UDP"| V
  V --- VH
  VH --> NAT --> W
  O ==>|"加密隧道"| N
  API -.->|"netns / 进程 / 路由"| A
```

M1 先实现单隧道（可以没有 relay/HTTP API）；M2 补齐池、relay、健康检查和 systemd。

## 地址与端口规划

| 项 | 值 |
|---|---|
| slot | `1..254`，最多 8 个活跃 |
| 宿主 veth | `10.200.<slot>.1/30` |
| ns veth | `10.200.<slot>.2/30` |
| agent 监听 | `10.200.<slot>.2:1080` |
| 默认 relay | `127.0.0.1:20000 + slot` |
| 隧道设备 | 每个 ns 内固定 `tun0` |
| 运行目录 | `/run/vpngate-socks/t/<slot>/` |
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
- agent 只 bind veth 地址；relay 只 bind `127.0.0.1`。

宿主：

```bash
sysctl -w net.ipv4.ip_forward=1
iptables -t nat -A POSTROUTING -s 10.200.0.0/16 -o <wan> -j MASQUERADE
iptables -A FORWARD -i vg+ -o <wan> -j ACCEPT
iptables -A FORWARD -i <wan> -o vg+ -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT
```

生产环境使用独立 chain，启动/停止时只操作自己的规则；Docker 宿主需要把规则插到 Docker 的 FORWARD 规则之前。

## 组件

### `vpngate-socks serve`（M2）

- REST API，bind `127.0.0.1:8080`。
- 管理隧道状态机、slot/IP 池、端口分配、TTL/LRU。
- 每个隧道的 relay listener。
- 启动对账：扫描 `vg*` netns、进程 cmdline/starttime，清理孤儿。
- SQLite 只做节点缓存和历史；活跃状态以 netns/进程为准。

计划中的 API：

```text
POST   /v1/tunnels        {country?, node_id?, ttl_sec?}
GET    /v1/tunnels
DELETE /v1/tunnels/{id}
GET    /v1/nodes?country=JP&proto=tcp&limit=20
GET    /healthz
```

### `vpngate-socks agent`（M1）

- 在 ns 内运行，监听 `10.200.N.2:1080`。
- 手写 SOCKS5：greeting / optional auth / CONNECT / reply，`copy_bidirectional`。
- 支持 ATYP=domain（socks5h）、IPv4、IPv6；v1 只支持 CONNECT。
- 域名用 hickory-resolver，显式 nameserver，查询从 ns 走 tun。
- 通过 `/run/vpngate-socks/t/N/agent.sock` 上报活跃连接数和最后错误。
- 只接受来自 `10.200.N.1` 的连接（可选加固）。

### relay（M2）

- `127.0.0.1:2000N` → `10.200.N.2:1080` 的纯 TCP 字节转发。
- 不解析 SOCKS5，避免两份协议逻辑。
- 统计活跃连接，供 LRU 使用；agent 的 stats socket 仍是权威来源。

### openvpn（M1）

- 每隧道一个进程，在 ns 内运行。
- 读取归一化后的配置；固定 `tun0`。
- `--route-nopull`：不接收 pushed 路由，默认路由由控制面添加。
- `--management /run/vpngate-socks/t/N/mgmt.sock unix`：读取状态和字节数。
- `--script-security 1`：只允许 OpenVPN 内建脚本，不执行配置里的用户脚本。

## 生命周期

```text
Requested → NsReady → VpnStarting → Connected → AgentReady → Healthy
                                                   │
                                                   ├─ probe failure → Degraded
                                                   └─ fatal → Failed
Failed/Degraded → 重启 ≤2 次（指数退避）→ 仍失败则黑名单 + 换节点
任意状态 → Stopping → 清理
```

- 就绪信号：management socket 的 `>STATE:...,CONNECTED,SUCCESS`。
- 日志只做 ring buffer，用于 PUSH DNS、排障和 `GET /v1/tunnels/{id}/logs`。
- 握手超时 30 秒；探测超时 5 秒。
- 清理顺序：SIGTERM 进程组 → 等 5 秒 → SIGKILL → `ip netns del` → 删除 NAT/forward 规则。
- netns 里还有进程时，`ip netns del` 不会杀进程；必须先杀 pgid。
- 控制面崩溃后，启动对账清理残留；SQLite 不保存“运行中”作为事实。

## DNS

- 从 openvpn stderr 的 `PUSH_REPLY` 解析 `dhcp-option DNS`（M1 需实测各节点行为）。
- agent 用 hickory-resolver，显式指定该 DNS；查询 socket 在 ns 内，走 `tun0`。
- 拿不到 pushed DNS 时 fallback `1.1.1.1`，仍走 tun。
- 不使用 `getaddrinfo`：宿主 `/etc/resolv.conf` 常见 `127.0.0.53`（systemd-resolved），在 ns 内不可达；即使可达也是宿主解析。
- 客户端应使用 `socks5h` 语义（curl `--socks5-hostname`），把域名交给 agent。

## 节点配置安全

VPN Gate API 返回的 `.ovpn` 视为不可信输入。M1 必须：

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
ISRG Root X1。按这个 profile，OpenVPN 2.6 应可直接连接；仍要 pin 版本并做
smoke test。多数节点是 TCP（采样中 91/97），TCP-over-TCP 在丢包下性能会塌，
批量流量优先 UDP 节点。

## 节点选择与健康

- 缓存 API 的 `Score`、`Ping`、`Speed`、`NumVpnSessions`、`Uptime`。
- 过滤：国家、协议、端口 443、最低 Speed、最高 Ping、失败黑名单。
- 排序：API 指标 + 历史成功率 EWMA + 握手耗时。
- `Speed` 单位未明确，只做相对排序。
- 探测：通过该隧道的 SOCKS5 访问 `https://api.ipify.org`（带 fallback），
  记录出口 IP 和延迟；出口 IP != 节点 IP 只告警（可能节点 NAT）。
- 连续 2 次失败 → 黑名单 TTL + 换节点。
- v1 不预热；首个请求承担握手延迟。

## 故障与泄漏分析

| 故障 | 预期行为 |
|---|---|
| openvpn 退出 | tun 消失，ns 内无默认路由；连接失败，不回落到物理网卡 |
| tun 被 down | 默认路由失效；已有连接断开，新连接失败 |
| agent 崩溃 | relay 连接断开；控制面重启 agent 或标记隧道失败 |
| 控制面崩溃 | 子进程可能残留；启动对账按 cmdline/starttime 清理 |
| API 返回空/格式变 | 解析为空 → 拒绝替换；旧缓存保留 |
| DNS 查询失败 | SOCKS5 返回错误；不回退宿主 resolver |
| NAT 规则丢失 | 外层 OpenVPN 连接失败或数据不通；fail closed |
| relay 端口冲突 | 启动失败/换端口；不静默复用错误端口 |

## 限制

- 8 个并发隧道，slot 1..254。
- v1 只支持 SOCKS5 CONNECT（TCP），无认证。
- 无预热；首次连接延迟高。
- Linux only；netns/veth/MASQUERADE 是硬依赖。
- 单机单实例；多实例需要独立的地址/端口/NAT 命名空间。
