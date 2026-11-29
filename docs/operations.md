# 运维

M0 与 M1+ 的运维边界很清楚：M0 只是一个无特权的节点目录工具；M1 之后才需要 root/capabilities、netns、NAT 和 systemd。本文把两者分开，避免把未实现的功能当成现成能力。

## M0：节点目录

### 运行

```bash
# 默认写 ./vpngate.db
vpngate-socks nodes fetch

# 指定数据库
vpngate-socks nodes fetch --db /var/lib/vpngate-socks/vpngate.db

# 过滤/排序
vpngate-socks nodes list --db /var/lib/vpngate-socks/vpngate.db --country JP --proto tcp --limit 20
vpngate-socks nodes stats --db /var/lib/vpngate-socks/vpngate.db
```

M0 不监听端口、不需要 root、不执行节点配置。

### 抓取频率

建议 10–15 分钟一次；API 响应约 1.3 MB。失败时旧缓存保留。用 cron：

```cron
*/15 * * * * VPNGATE_SOCKS_DB=/var/lib/vpngate-socks/vpngate.db /usr/local/bin/vpngate-socks nodes fetch >>/var/log/vpngate-socks-fetch.log 2>&1
```

或 systemd timer。M2 的 `vpngate-socks serve` 会在进程内调度，不再需要外部定时器。

### 数据库

- 默认 `vpngate.db`，可用 `--db` 或 `VPNGATE_SOCKS_DB`。
- schema 版本在 `PRAGMA user_version`；二进制拒绝打开更新版本的数据库。
- WAL 模式；会生成 `-wal`/`-shm` 文件。
- 单次抓取在事务内完成；不要同时运行两个 `nodes fetch` 写同一路径（`busy_timeout` 是 5 秒，不是并发写方案）。
- 备份：

```bash
sqlite3 /var/lib/vpngate-socks/vpngate.db ".backup '/var/backups/vpngate.db'"
```

没有 `sqlite3` 时，停止写入后复制 `vpngate.db`、`vpngate.db-wal`、`vpngate.db-shm`。

### 日志与排错

默认日志级别 `warn`；需要细节时：

```bash
RUST_LOG=vpngate_socks=debug vpngate-socks nodes fetch
```

| 现象 | 处理 |
|---|---|
| `HTTP error` / 403 / 502 | API 侧限流或网络问题；稍后重试，缓存不受影响 |
| `API returned no parseable nodes` | API 格式可能变了；保留旧缓存，检查原始响应和解析日志 |
| `database schema version ... newer` | 数据库来自更新版本的二进制；换回匹配版本或迁移 |
| `database is locked` | 另一个进程在写；停止它，等 5 秒重试 |
| `nodes: 0` | 还没有成功抓取过；先执行 `nodes fetch` |
| 列表为空但 `nodes` 非 0 | 过滤器过严；放宽 `--country/--proto/--min-speed/--max-ping` |

## M1/M2：服务化

以下内容尚未实现，是 M1/M2 的部署目标。

### 系统用户与目录

```bash
sudo useradd --system --home /var/lib/vpngate-socks --shell /usr/sbin/nologin vpngate-socks
sudo install -d -o vpngate-socks -g vpngate-socks -m 0700 /var/lib/vpngate-socks /run/vpngate-socks
```

运行时每个隧道使用 `/run/vpngate-socks/t/<slot>/`（配置、management socket、agent stats socket、日志 ring buffer）。netns 名称 `vg<slot>`，宿主 veth 同名。

### systemd unit（M1 后启用）

```ini
[Unit]
Description=vpngate-socks VPN Gate SOCKS5 service
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=vpngate-socks
Group=vpngate-socks
ExecStart=/usr/local/bin/vpngate-socks serve
Restart=on-failure
RestartSec=2
LimitNOFILE=65536
TimeoutStopSec=20

RuntimeDirectory=vpngate-socks netns
RuntimeDirectoryMode=0700
StateDirectory=vpngate-socks
StateDirectoryMode=0700

AmbientCapabilities=CAP_NET_ADMIN CAP_SYS_ADMIN
CapabilityBoundingSet=CAP_NET_ADMIN CAP_SYS_ADMIN
NoNewPrivileges=yes
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes
RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6 AF_NETLINK
ReadWritePaths=/run/netns /run/vpngate-socks /var/lib/vpngate-socks

[Install]
WantedBy=multi-user.target
```

说明：

- `ip netns add/exec` 需要 `CAP_SYS_ADMIN`（挂载 `/run/netns` 和 `setns`）；veth/tun/路由/iptables 需要 `CAP_NET_ADMIN`。
- 先用 root 跑通，再切到 `User=vpngate-socks` + ambient caps；systemd 版本较旧时要确认 ambient caps 生效。
- 如果使用 Docker，netns 需要 `CAP_SYS_ADMIN`/privileged、`/dev/net/tun`、共享 `/run/netns`，比裸机麻烦；v1 不推荐。
- `ProtectSystem=strict` 下 `/run/netns`、`/run/vpngate-socks`、`/var/lib/vpngate-socks` 必须可写。
- 不要在 unit 里加 `PrivateMounts=yes`：netns 的命名挂载会随服务 mount namespace 消失，孤儿清理会变复杂。

### 内核与 NAT

```bash
echo 'net.ipv4.ip_forward=1' | sudo tee /etc/sysctl.d/90-vpngate-socks.conf
sudo sysctl --system
```

独立 chain，避免 `iptables -F` 影响宿主机：

```bash
WAN=eth0

sudo iptables -t nat -N VPNGATE_SOCKS_NAT 2>/dev/null || true
sudo iptables -t nat -F VPNGATE_SOCKS_NAT
sudo iptables -t nat -A VPNGATE_SOCKS_NAT -s 10.200.0.0/16 -o "$WAN" -j MASQUERADE
sudo iptables -t nat -C POSTROUTING -j VPNGATE_SOCKS_NAT 2>/dev/null || \
  sudo iptables -t nat -A POSTROUTING -j VPNGATE_SOCKS_NAT

sudo iptables -N VPNGATE_SOCKS_FWD 2>/dev/null || true
sudo iptables -F VPNGATE_SOCKS_FWD
sudo iptables -A VPNGATE_SOCKS_FWD -i vg+ -o "$WAN" -j ACCEPT
sudo iptables -A VPNGATE_SOCKS_FWD -i "$WAN" -o vg+ -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT
sudo iptables -C FORWARD -j VPNGATE_SOCKS_FWD 2>/dev/null || \
  sudo iptables -I FORWARD 1 -j VPNGATE_SOCKS_FWD

# 可选：宿主有严格 INPUT 策略时，放行 ns 返回流量
sudo iptables -C INPUT -i vg+ -j ACCEPT 2>/dev/null || \
  sudo iptables -A INPUT -i vg+ -j ACCEPT
```

- `WAN` 换成实际默认出口接口。
- Docker 会插入自己的 FORWARD 规则；`-I FORWARD 1` 确保 vpngate-socks 规则先匹配。
- 停止服务时只删除 `VPNGATE_SOCKS_NAT`/`VPNGATE_SOCKS_FWD` 的跳转和 chain，不要清空全局规则。
- 只支持 IPv4；ns 内关闭 IPv6，避免旁路。

### 验收测试

M1 单隧道：

1. 抓取并选一个节点：`vpngate-socks nodes list --country JP --proto tcp --limit 5`。
2. 启动隧道（M1 CLI，计划）：`vpngate-socks tunnel up <node-id>`。
3. 通过返回的 SOCKS5 端点访问：

```bash
curl --socks5-hostname 127.0.0.1:2000N https://api.ipify.org
```

返回的 IP 应为节点出口 IP；记录与节点 IP 不一致时只告警（节点可能 NAT）。

kill switch：

```bash
ip netns exec vgN ip link set tun0 down
curl --max-time 5 --socks5-hostname 127.0.0.1:2000N https://api.ipify.org
# 必须失败，不能返回宿主公网 IP
```

失败关闭：

```bash
# 找到该隧道的 openvpn 进程组并终止
kill -TERM -<pgid>
# 隧道应进入 Failed；ns 内无默认路由；新连接失败
```

清理与重启：

```bash
systemctl restart vpngate-socks
ip netns list | grep '^vg'        # 应为空
ip link show | grep '^.*vg[0-9]'  # 应为空
sudo iptables -t nat -S VPNGATE_SOCKS_NAT   # 只剩 MASQUERADE 规则，无 per-tunnel 残留
```

8 隧道：

- 创建 8 个隧道，确认 relay 端口和 ns 地址不冲突。
- 第 9 个按策略拒绝或触发 LRU；不要静默复用已有 slot。
- 8 个隧道同时探测，记录握手延迟和失败率；据此调整上限。

### 观测

M2 计划：

- `/metrics`：隧道状态、握手秒数、探测成功/延迟、字节数、失败原因。
- 每个隧道保留最近 N 行 openvpn stderr；`GET /v1/tunnels/{id}/logs`。
- management socket 的 `bytecount` 提供每隧道流量。
- 日志字段：`tunnel_id`、`slot`、`node_ip`、`country`、`state`。

### 升级与回滚

1. 先停止创建新隧道，等待或主动断开旧连接。
2. 备份数据库（如果 schema 会迁移）。
3. 停止服务；确认没有残留 `vg*` netns 和 openvpn 进程。
4. 替换二进制；启动；观察对账日志。
5. 回滚时换回旧二进制；如果数据库 schema 已升级，旧二进制会拒绝打开（这是有意的保护）。

## 安全清单

- M0 不监听端口；M1 以后 relay 只 bind `127.0.0.1`，agent 只 bind veth 地址。
- v1 无 SOCKS5 认证；不要暴露到 LAN/公网。需要暴露时先加 RFC1929 和防火墙。
- 公共节点不可信：明文 HTTP/DNS/SNI 会暴露，恶意节点可注入/钓鱼；HTTPS 内容仍端到端加密。
- 节点配置白名单；禁止 `plugin`/`up`/`down`/脚本；`--script-security 1`。
- 只给服务 `CAP_NET_ADMIN` + `CAP_SYS_ADMIN`，不要给完整 root；配置/密钥文件 `0600`。
- 定期检查 `ip netns list`、`ip link`、iptables 规则和 openvpn 进程，确认没有孤儿。

## 故障排查（M1+）

| 现象 | 可能原因 | 处理 |
|---|---|---|
| `ip netns add` permission denied | 缺 `CAP_SYS_ADMIN` 或 `/run/netns` 不可写 | 检查 unit caps/目录权限 |
| openvpn 一直 `RECONNECTING` | 节点下线、端口被墙、TCP 超时 | 换节点；优先 443；看 management 状态 |
| `AUTH_FAILED` | 节点配置过期 | 重新抓取；换节点 |
| `CONNECTED` 但探测失败 | 节点限制探测目标、DNS 失败 | 换 probe fallback；检查 pushed DNS |
| curl 返回宿主 IP | 默认路由/relay 绑定错误，kill switch 失效 | 立即停止隧道；检查 ns 路由和 relay 目标 |
| 隧道建立但无流量 | NAT/FORWARD 规则缺失或被 Docker 覆盖 | 检查 `VPNGATE_SOCKS_NAT`/`VPNGATE_SOCKS_FWD` 顺序 |
| 端口冲突 | relay 端口被占用 | 换 slot/端口；启动失败要显式报错 |
| 重启后残留 | 清理顺序错误 | 先杀 pgid，再 `ip netns del`；启动对账 |
