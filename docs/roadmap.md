# Roadmap

## M0：节点目录（已完成）

- [x] VPN Gate API 抓取（HTTPS、超时、响应大小上限）
- [x] CSV 装饰行/表头/末尾 `*` 处理
- [x] 15 列解析，最后一列 base64 `.ovpn`
- [x] 提取 `proto`、`remote`、`cipher`，跳过内联 `<ca>/<cert>/<key>`
- [x] SQLite schema v1：`nodes`、`node_configs`、`fetch_runs`
- [x] 单事务原子替换；空抓取拒绝；失败回滚
- [x] CLI：`nodes fetch/list/show/stats`，过滤/排序/limit
- [x] 真实 API smoke：抓取 90–100 个节点，列表/统计正常

## M1：单隧道（已完成，前台模式）

目标：一个真实 VPN Gate 节点 → 一个可用的本地 SOCKS5 端点，kill switch 可验证。

- [x] `tunnel up <node-id> [--slot N] [--relay-port PORT]` 前台命令
- [x] netns/veth 创建与清理；`/run/vpngate-socks/t/<slot>/` 目录
- [x] 配置白名单归一化：`remote` 重写为节点 IP、`dev tun0`、拒绝脚本/plugin/management
- [x] 在 ns 内启动 openvpn；management unix socket；等待 `CONNECTED,SUCCESS`
- [x] 添加 `default dev tun0`；确认 ns 内没有 veth 默认路由
- [x] `vpngate-socks agent`：SOCKS5 greeting/CONNECT、IPv4/IPv6/domain、错误码、超时
- [x] hickory-resolver + pushed DNS；fallback 1.1.1.1；不使用 `getaddrinfo`
- [x] relay `127.0.0.1:20000+slot`；直连 `10.200.N.2:1080` 保留
- [x] agent stats socket：活跃连接数、最后错误
- [x] 清理：SIGINT/SIGTERM → TERM/KILL 进程组 → 删除 iptables 规则 → `ip netns del`
- [x] 测试：本地 TCP echo + SOCKS5；配置白名单；DNS 解析
- [x] 真实节点验收：SOCKS5 出口 IP、kill switch、SIGTERM 清理

M1 验收结果（真实节点）：

```bash
sudo vpngate-socks --db /var/lib/vpngate-socks/vpngate.db tunnel up 219.100.37.9:443
# socks5: 127.0.0.1:20001
curl --socks5-hostname 127.0.0.1:20001 https://api.ipify.org
# 219.100.37.233（入口 219.100.37.9，出口可不同）

sudo ip netns exec vg1 ip link set tun0 down
curl --socks5-hostname 127.0.0.1:20001 https://api.ipify.org
# 失败；不返回宿主公网 IP

sudo kill -TERM <control-pid>
# netns/veth/iptables/运行目录全部清理
```

M1 未做（移入 M2）：

- 常驻 daemon 与 HTTP API：M2 已实现。
- 启动对账/孤儿清理：M2 已实现。
- TTL/LRU、健康检查、systemd、metrics/logs、8 并发：M2 已实现。

## M2：控制面（已实现）

目标：常驻 `serve`、最多 8 个隧道、健康检查、systemd、metrics/logs。

已实现：

- [x] `serve`：axum HTTP，默认 bind `127.0.0.1:8080`
- [x] `GET /healthz`、`GET /metrics`、`GET /v1/nodes`、`GET /v1/tunnels`、`POST /v1/tunnels`、`DELETE /v1/tunnels/{id}`、`GET /v1/tunnels/{id}/logs`
- [x] slot/relay 池；最多 8 个活跃；同一节点不重复活跃
- [x] 按 `node_id` 或 `country`（可选 `proto`、`slot`）创建
- [x] 内存 manager：starting/running/stopping；oneshot 停止信号
- [x] SIGTERM 停止 server 后清理所有隧道；DELETE 清理 netns/veth/iptables
- [x] `ttl_sec`（默认 3600）和后台 reaper；到期停止并清理
- [x] 健康探测：每 10 秒读取 `api.ipify.org:80` 出口 IP（443 CONNECT fallback）；连续 2 次失败或 openvpn 退出后换节点
- [x] 失败节点黑名单 10 分钟；同 slot/relay 端口重建，最多 3 次替代
- [x] LRU：满 8 个时淘汰 `last_used_at` 最旧的运行中隧道；relay 接入更新 activity
- [x] 启动对账：扫描 `vg*`/运行目录/`/proc`，TERM/KILL 残留进程并清理规则
- [x] systemd unit + ambient caps + NAT 参考 chain；`LimitNOFILE=65536`；停机并行等待
- [x] Prometheus `/metrics` + 每隧道 500 行日志 ring + logs API
- [x] 真实 API 验收：创建、SOCKS5、DELETE、TTL、健康换节点、LRU 淘汰、SIGKILL 后重启对账、SIGTERM 清理、metrics/logs
- [x] systemd 验收：专用用户 + caps 创建隧道、`systemctl restart`、SIGKILL 主进程自动重启且无残留
- [x] 8 个隧道并发：8 个 SOCKS5 出口成功，42 次健康探测 0 失败，DELETE 全部清理
- [x] 61 个测试；`cargo fmt --check`、严格 clippy
- [x] EWMA 成功率评分（进程内，探测成功/失败更新）与 `exit_ip_mismatch` 告警
- [x] 可选控制面 bearer token 认证（`--api-token-file`）
- [x] 每隧道流量计数：agent 读 ns 内 tun0，控制面累计，API/metrics/面板暴露

M2 当前验收：

1. 已验收：API 创建真实隧道、SOCKS5 出口、DELETE 清理。
2. 已验收：`serve` SIGTERM 后无 netns/veth/iptables 残留。
3. 已验收：控制面默认只 bind `127.0.0.1`。
4. 已验收：TTL 到期回收（10 秒 TTL，API 列表清空，netns/iptables 清理）。
5. 已验收：删除 ns 默认路由后健康探测失败，自动换节点且 relay 端口不变；旧节点黑名单。
6. 已验收：`--max-tunnels=1` 创建第二个隧道触发 LRU，新隧道复用 slot/port。
7. 已验收：SIGKILL 服务后重启，启动对账清理残留 netns/openvpn/agent/iptables。
8. 已验收：systemd 专用用户 + caps、启停、重启和 SIGKILL 自动重启清理。
9. 已验收：`/metrics` 计数和 `/v1/tunnels/{id}/logs` 尾部日志。
10. 已验收：8 个隧道并发 running、8 个 SOCKS5 并发出口、42 次探测 0 失败、DELETE 全清理。

## M3：增强（已实现）

- [x] SOCKS5 UDP ASSOCIATE（IPv4）：agent 在 ns 内 bind UDP，host relay 同端口转发，按 SOCKS5 UDP 头转发；已实测 DNS
- [x] RFC1929 用户名/密码认证：credentials 文件、method 0x02、TCP/UDP/健康探测共用；已实测
- [x] PAC：JSON 域名后缀 → tunnel id，`GET /v1/pac` 动态生成，未运行目标 fail-closed；auth 时 409
- [x] 节点预热：启动后 top-N 国家各建一个隧道，最多 3 节点重试，不驱逐已有隧道
- [x] 指标面板：`/dashboard` 自包含 HTML，5 秒刷新隧道与 Prometheus 计数器；可选 token 弹窗
- [x] 告警：出口 IP 变化、`exit_ip_mismatch`、连续失败、换节点、节点启动失败、容量和 prewarm；`/v1/alerts` + 面板
- [x] 多实例隔离：独立实例名、不重叠 slot 区间、运行目录和 scoped reconcile；已实测双实例
- [x] EWMA 节点评分：探测成功/失败更新进程内分数，`country` 选择/replacement 优先高分
- [x] 可选 API bearer token：`--api-token-file`，保护除 `/v1/pac` 外的 `/v1/*`；已实测 401/200 与面板 token
- [x] 每隧道流量计数：tun0 rx/tx 经 agent 上报，API + Prometheus + 面板；已实测下载 200000 字节
- [x] 初版 Web 管理面板（节点列表、批量创建、隧道 CRUD、Clash YAML）；M4 已替换为住宅节点池面板

## M4：住宅网关（已实现）

- [x] 启动时抓取全量 VPN Gate 节点；每 24 小时自动扫描，`POST /v1/scan` 手动触发
- [x] 经真实隧道访问 `my.ippure.com`，只保留 `isResidential=true`；结果写 SQLite `node_checks`
- [x] 扫描期间保留上一轮结果；`/v1/scan/status` 暴露进度；并发可通过 CLI/env 或面板调整
- [x] 住宅节点按 IP 去重；`/v1/residential` 返回出口 IP、ASN、组织、欺诈分和本地端口
- [x] `gateway_ports` 持久化 31000..31253 稳定端口；绑定整个端口段，无映射端口关闭
- [x] 首次连接按需建隧道（取消 8 个限制，最多 254 个 slot，LRU 驱逐），TCP 双向转发到隧道 SOCKS5；TTL 3600
- [x] v2rayN Base64 聚合订阅（`/v1/subscription`）、Clash YAML 订阅（`/v1/subscription/clash`）和单节点分享链接（`/v1/nodes/{id}/subscription`）
- [x] 新中文住宅面板：扫描进度、住宅表、延迟测试/排序、勾选/单节点复制、订阅 URL/内容、Token
- [x] 实测：住宅列表 34 条、端口 31022 首次连接约 9 秒、订阅可解码、API token 401/200
- [x] 61 个测试；fmt/clippy

## v1 非目标

- 纯 Rust OpenVPN 实现
- WireGuard（VPN Gate 不提供）
- macOS/Windows
- GUI
- 商业多租户/计费
- 把公共节点当匿名或可信出口

## 决策记录

| 决策 | 选择 | 备注 |
|---|---|---|
| 隧道 | 外置 `openvpn` 2.6+ | 实测 2.7.0；纯 Rust 不务实；VPN Gate 无 WireGuard |
| 隔离 | 每隧道 netns + veth | 断线即无默认路由；DNS 不泄漏 |
| 规模 | M2 起按需隧道（物理上限 254 slot）；M3 多实例分片 slot | M1 每次前台一个 |
| 预热 | 启动时 top-N 国家；默认关闭 | 每个国家一个隧道，失败重试/短黑名单 |
| 协议 | TCP CONNECT + IPv4 UDP + 可选 RFC1929 + PAC | 已实现 |
| 认证 | SOCKS5 可选 RFC1929；HTTP API 可选 bearer token | PAC 依赖无认证 SOCKS5；token 不替代 TLS，仍只 bind loopback/veth |
| 部署 | M1 root 前台；M2 systemd | netns 需要 caps |
| 入口 | `127.0.0.1:2000N` relay + 直连 | relay 兼容 localhost:port |
