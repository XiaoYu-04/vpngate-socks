# 运维

M0 是无特权的节点目录工具；M1 是前台单隧道，需要 root/capabilities、netns 和 NAT；M2 起是常驻服务 + systemd；M4 增加后台住宅扫描和按需 SOCKS 网关。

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

## M1：单隧道（前台，已实现）

### 运行

依赖：Linux、root（或 `CAP_NET_ADMIN` + `CAP_SYS_ADMIN`）、`openvpn` 2.6+（实测 2.7.0）、`iptables`、`/dev/net/tun`。

```bash
DB=/var/lib/vpngate-socks/vpngate.db
sudo mkdir -p /var/lib/vpngate-socks

sudo vpngate-socks --db "$DB" nodes fetch
sudo vpngate-socks --db "$DB" nodes list --country JP --proto tcp --limit 5
sudo vpngate-socks --db "$DB" tunnel up 219.100.37.9:443
```

另一个终端：

```bash
curl --socks5-hostname 127.0.0.1:20001 https://api.ipify.org
```

`tunnel up` 默认取第一个空闲 slot，relay 端口为 `20000+slot`；可用 `--slot`、`--relay-port` 覆盖。Ctrl-C 或 SIGTERM 停止。

### 数据库权限

M1 的 `tunnel up` 以 root 运行。建议把数据库放在 root 可写的目录（如 `/var/lib/vpngate-socks`），避免 root 创建 `-wal`/`-shm` 后普通用户无法写。M2 单元改用专用 `vpngate-socks` 用户 + capabilities，见下文。

### 生命周期与日志

- slot 1..254；netns/veth 名称 `vg<slot>`；地址 `10.200.<slot>.1/30`、`10.200.<slot>.2/30`。
- 运行目录 `/run/vpngate-socks/t/<slot>/`，包含 `client.ovpn`、`openvpn.log`、`agent.log`、`mgmt.sock`、`agent.sock`。
- 正常退出删除运行目录；失败时保留日志并在 stderr 打印路径。
- `tunnel up` 自动添加/删除 per-slot NAT、FORWARD、INPUT、OUTPUT 规则，不需要手工 chain。
- 停止顺序：relay → agent → openvpn 进程组（TERM/KILL）→ iptables → veth → netns。
- M1 没有 `tunnel down/list`；用前台进程的 Ctrl-C/SIGTERM。

### 验收（已跑通）

真实节点 `219.100.37.9:443`：

- `127.0.0.1:20001` 和 `10.200.1.2:1080` 都返回出口 `219.100.37.233`；
- pushed DNS `10.233.254.254`；
- `ip netns exec vg1 ip link set tun0 down` 后，SOCKS5 请求失败（curl exit 97），没有返回宿主公网 IP；
- SIGTERM 后 `ip netns list`、`ip link show vg1`、per-slot iptables 规则、运行目录全部清理；
- 宿主网络恢复正常。

## M2：服务化（已实现）

控制面 CRUD/池/TTL/健康/LRU/对账/metrics/logs/8 并发已验收；systemd 单元已提供；EWMA 节点评分和可选 API bearer token 认证已实现（API 认证属 M3）。

### 控制面（已实现）

```bash
DB=/var/lib/vpngate-socks/vpngate.db
sudo vpngate-socks --db "$DB" serve --listen 0.0.0.0:8080

# 另一个终端
curl -sS http://127.0.0.1:8080/healthz
curl -sS 'http://127.0.0.1:8080/v1/nodes?country=JP&proto=tcp&limit=2'
curl -sS -X POST http://127.0.0.1:8080/v1/tunnels \
  -H 'content-type: application/json' \
  -d '{"node_id":"219.100.37.9:443"}'
curl -sS http://127.0.0.1:8080/v1/tunnels
curl -sS -X DELETE http://127.0.0.1:8080/v1/tunnels/t1
```

- 示例/systemd 绑定 `0.0.0.0:8080`；如只需本机访问，改回 `127.0.0.1:8080`。手动前台创建隧道需要 root，systemd 单元用专用用户 + caps；`/healthz`、`/v1/nodes` 不需要 root。
- 可选 `--api-token-file PATH`（`VPNGATE_SOCKS_API_TOKEN_FILE`）：启用后除 `/v1/pac` 外的 `/v1/*` 需要 `Authorization: Bearer <token>`，否则返回 401 + `WWW-Authenticate: Bearer`；`/healthz`、`/metrics`、`/dashboard`、`/` 和 `/v1/pac` 保持公开。token 只在启动时读取，轮换需重启。
- 最多 254 个活跃隧道（物理 slot 上限；不再限制 8 个）；slot/relay 端口自动分配；同一节点不重复活跃。
- `POST` 支持 `node_id` 或 `country`，可选 `proto`、`slot`、`ttl_sec`（默认 3600，1..86400）。
- 健康探测每 10 秒通过 ns 内 agent 读取 `api.ipify.org:80`（HTTP 失败回退 443 CONNECT）；连续 2 次失败或 openvpn 退出后，黑名单当前节点 10 分钟并在同一 slot/relay 端口重建，最多 3 次。
- API 记录包含 `last_used_at`、`exit_ip`、`health_failures`、`last_probe_at`、`last_error`、`rx_bytes`、`tx_bytes`；换节点期间 `state=starting`。
- 达到 `--max-tunnels` 时淘汰 `last_used_at` 最旧的运行中隧道；relay 客户端接入更新 activity。
- `serve` 启动时只扫描本实例 slot 区间、本实例运行目录和匹配的 `/proc` cmdline；默认实例使用 `/run/vpngate-socks/t/*`，多实例使用 `/run/vpngate-socks/instances/<name>/t/*`。
- 停止：Ctrl-C/SIGTERM 先停 HTTP，再停止所有隧道并删除 netns/veth/iptables/运行目录。
- `GET /metrics` 提供 Prometheus 文本，包含每隧道 `vpngate_socks_tunnel_bytes_total{tunnel,direction}`；`GET /v1/tunnels/{id}/logs?limit=200` 返回该隧道 500 行内存 ring 的尾部。
- 流量：agent 从 ns 内 `/proc/net/dev` 读取 tun0 rx/tx，随 10 秒健康探测上报；控制面按增量累计，换节点后继续累加，重启丢失。

### 系统用户与目录

```bash
sudo useradd --system --user-group \
  --home /var/lib/vpngate-socks --shell /usr/sbin/nologin vpngate-socks
sudo install -d -o vpngate-socks -g vpngate-socks -m 0700 /var/lib/vpngate-socks
```

运行时每个隧道使用 `/run/vpngate-socks/t/<slot>/`（配置、management socket、agent stats socket、日志）。netns 名称 `vg<slot>`，宿主 veth 同名。

### systemd（已实现）

安装：

```bash
sudo install -m 0755 target/release/vpngate-socks /usr/local/bin/vpngate-socks
sudo useradd --system --user-group \
  --home /var/lib/vpngate-socks --shell /usr/sbin/nologin vpngate-socks
sudo install -d -o vpngate-socks -g vpngate-socks -m 0700 /var/lib/vpngate-socks
sudo -u vpngate-socks /usr/local/bin/vpngate-socks nodes fetch \
  --db /var/lib/vpngate-socks/vpngate.db
sudo install -D -m 0644 packaging/vpngate-socks.service \
  /etc/systemd/system/vpngate-socks.service
sudo systemctl daemon-reload
sudo systemctl enable --now vpngate-socks
curl -sS http://127.0.0.1:8080/healthz
```

单元关键设置（完整文件见 `packaging/vpngate-socks.service`）：

- `User=vpngate-socks`、`AmbientCapabilities=CAP_NET_ADMIN CAP_SYS_ADMIN`、`CapabilityBoundingSet` 只保留这两项，`NoNewPrivileges=yes`。
- `StateDirectory=vpngate-socks` + `VPNGATE_SOCKS_DB=/var/lib/vpngate-socks/vpngate.db`。
- `ExecStartPre=+` 创建共享 `/run/vpngate-socks`，并确保 `/run/netns` 存在、属于服务用户、权限 0755；unit 的 `ReadWritePaths` 包含两者。共享 runtime 根不被单个 unit 停止清除，多实例可共存。
- `VPNGATE_SOCKS_INSTANCE` / `VPNGATE_SOCKS_SLOT_BASE` 可为每个实例设置独立的名称和 slot 区间。
- `XTABLES_LOCKFILE=/run/vpngate-socks/xtables.lock`，服务用户不需要写全局 `/run/xtables.lock`。
- `RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6 AF_NETLINK`、`ProtectSystem=strict`、`ProtectHome=yes`、`PrivateTmp=yes`、`LimitNOFILE=65536`。
- `KillMode=mixed`：systemd 只向主进程发 SIGTERM，服务并行停止所有隧道；`TimeoutStopSec=45`。
- `Restart=on-failure`、`RestartSec=2`。
- 可选 `EnvironmentFile=-/etc/vpngate-socks/service.env`，用于设置 `VPNGATE_SOCKS_AUTH_FILE`、`VPNGATE_SOCKS_PAC_FILE`、`VPNGATE_SOCKS_API_TOKEN_FILE`、`VPNGATE_SOCKS_PREWARM`/`VPNGATE_SOCKS_PREWARM_COUNTRIES`、`VPNGATE_SOCKS_INSTANCE`/`VPNGATE_SOCKS_SLOT_BASE`。
- API token 文件必须可被服务用户读取：手动前台可用 root-only `0600`；systemd 用 `root:vpngate-socks`、`0640`。文件只含一行 token，最大 1024 字节；空文件启动失败。

```bash
sudo install -d -m 0750 /etc/vpngate-socks
sudo sh -c 'openssl rand -hex 32 > /etc/vpngate-socks/api.token'
sudo chown root:vpngate-socks /etc/vpngate-socks/api.token
sudo chmod 0640 /etc/vpngate-socks/api.token
# service.env:
# VPNGATE_SOCKS_API_TOKEN_FILE=/etc/vpngate-socks/api.token
curl -sS -o /dev/null -w '%{http_code}\n' http://127.0.0.1:8080/v1/tunnels          # 401
curl -sS -H "Authorization: Bearer $(sudo cat /etc/vpngate-socks/api.token)" \
  http://127.0.0.1:8080/v1/tunnels                                                  # 200
```

未启用 token 时行为不变；即使启用，也不要把 API 暴露到公网，token 不是 TLS。

验证：

```bash
systemctl show -p AmbientCapabilities -p CapabilityBoundingSet vpngate-socks
# cap_net_admin cap_sys_admin
curl -sS -X POST http://127.0.0.1:8080/v1/tunnels \
  -H 'content-type: application/json' -d '{"node_id":"219.100.37.9:443"}'
curl -sS --socks5-hostname 127.0.0.1:20001 https://api.ipify.org
ip netns list
sudo iptables -S | grep -E 'vg[0-9]'
```

启用 RFC1929：

```bash
sudo install -d -m 0755 /etc/vpngate-socks
printf 'alice:s3cret\n' | sudo tee /etc/vpngate-socks/socks.auth >/dev/null
sudo chown root:vpngate-socks /etc/vpngate-socks/socks.auth
sudo chmod 0640 /etc/vpngate-socks/socks.auth
printf 'VPNGATE_SOCKS_AUTH_FILE=/etc/vpngate-socks/socks.auth\n' \
  | sudo tee /etc/vpngate-socks/service.env >/dev/null
sudo chmod 0644 /etc/vpngate-socks/service.env
sudo systemctl restart vpngate-socks

curl -sS --proxy-user alice:s3cret --socks5-hostname 127.0.0.1:20001 \
  https://api.ipify.org
# 无认证客户端返回 "No authentication method was acceptable."
```

凭证文件是单行 `username:password`，密码可含冒号，用户名/密码各 1..255 字节；启用后 agent 只接受 method `0x02`，健康探测也会带认证。HTTP API 是独立的可选 bearer token 认证，与 SOCKS5 credentials 无关。

说明：

- `ip netns add/exec` 需要 `CAP_SYS_ADMIN`（挂载 `/run/netns` 和 `setns`）；veth/tun/路由/iptables 需要 `CAP_NET_ADMIN`。
- `openvpn` 和 agent 由服务用户启动，自动继承 ambient caps；`/dev/net/tun` 必须是服务用户可读写（本机为 0666）；若发行版是 root:tun 0660，需把服务用户加入 `tun` 组或调整 udev。
- unit 会把 `/run/netns` chown 给 `vpngate-socks`；专用主机适用，和别的 netns 工具共用时需改用 ACL/组权限。
- `systemctl restart` 会并行停止隧道并清理 netns/veth/iptables；SIGKILL 主进程后 `Restart=on-failure` 自动重启，systemd 清理 cgroup，启动对账再清理 netns/规则残留。
- 如果使用 Docker，netns 需要 `CAP_SYS_ADMIN`/privileged、`/dev/net/tun`、共享 `/run/netns`，比裸机麻烦；v1 不推荐。
- 不要在 unit 里加 `PrivateMounts=yes`：netns 的命名挂载会随服务 mount namespace 消失，孤儿清理会变复杂。

### 内核与 NAT

M1 的 `tunnel up` 已自动管理 per-slot 规则；下面是 M2 服务化时的参考 chain（`10.200.0.0/16` 聚合、`vg+` 通配）。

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

### M2 验收

当前已验收：

- API 创建真实隧道，返回 `id/socks5/direct/dns`；SOCKS5 出口可用。
- `GET /v1/tunnels` 列出运行中隧道；`DELETE` 返回 204 并清理 netns/veth/iptables。
- `country` 参数已走通选节点路径；本次节点 auth failure 时清理正确，成功建链待复测。
- 同一节点重复创建由 manager 拒绝（代码路径，未做并发压测）。
- `ttl_sec=10` 的隧道到期后从 API 列表消失，netns/veth/iptables 清理。
- 删除 ns 默认路由后，健康探测失败并在同 slot/relay 端口自动换到另一节点；旧节点被黑名单。
- `--max-tunnels=1` 时创建第二个隧道，日志出现 `evicted LRU tunnel`，新隧道复用 slot/port 并可用。
- SIGKILL 服务后重启，日志出现 `reconciled stale tunnels count=1`，残留 netns/openvpn/agent/iptables 全部清理。
- `serve` SIGTERM 后停止所有隧道，无 netns/veth/iptables/运行目录残留。
- systemd 单元以 `vpngate-socks` + ambient caps 启动，`CapEff` 含 `CAP_NET_ADMIN`/`CAP_SYS_ADMIN`；openvpn/agent 成功建链，SOCKS5 出口可用。
- `systemctl restart` 有活跃隧道时正常停止并清理；SIGKILL 主进程后 systemd 自动重启，无 netns/进程/iptables 残留。
- `/metrics` 返回 `vpngate_socks_tunnels{state=...}`、创建/删除/探测计数和每隧道字节计数；`/v1/tunnels/{id}/logs` 返回 openvpn/agent 尾部日志。
- 8 个隧道同时 running，8 个 SOCKS5 并发出口成功，42 次健康探测 0 失败；DELETE 后全部清理。
- systemd 示例 bind `0.0.0.0:8080`；如只需本机访问，改回 `127.0.0.1:8080`。

待验收：

- 8 个隧道同时探测的握手延迟分布（失败率已测为 0）。

## M3：UDP ASSOCIATE、RFC1929、PAC、预热、面板、告警、多实例与 API 认证（已实现）

> M4 已把旧管理面板替换为住宅节点池；节点 CRUD/隧道表单/告警面板不再出现在 dashboard，API 仍保留。

客户端流程：

1. 和普通 SOCKS5 一样连接 `127.0.0.1:2000N/TCP`，完成 greeting；启用认证时先完成 RFC1929。
2. 发 `CMD=3`（UDP ASSOCIATE），目标地址可填 `0.0.0.0:0`。
3. 读取成功 reply 的 `BND.ADDR:BND.PORT`，即 `127.0.0.1:2000N`。
4. 把 SOCKS5 UDP 报文（`RSV=0, FRAG=0, ATYP, DST, PORT, DATA`）发到该 UDP 端口；TCP 控制连接保持打开。
5. 关闭 TCP 控制连接即结束关联。

实现路径：

- host relay 在同一端口同时 bind TCP/UDP；UDP 用绑 `10.200.N.1` 的 socket 转发到 ns 内 agent `10.200.N.2:1081`。
- agent 在 `CMD=3` 时 bind `1081`，解析 UDP 头，目标 socket 绑 `0.0.0.0:0`（让内核选择 tun0 源地址），把响应按源地址封装回 relay。
- relay 记录最近 UDP 客户端，把 agent 返回报文发回给它；UDP 报文也更新 LRU activity。

### RFC1929

- 通过 `--auth-file PATH` 或 `VPNGATE_SOCKS_AUTH_FILE=/path` 启用；文件单行 `username:password`，权限建议 `0600`/`0640`。
- agent 选择 method `0x02`，校验用户名和密码；失败返回 `[1,1]`，不提供服务。
- `serve` 启动时校验文件，并把同一路径传给每个 agent；健康探测会先认证，避免认证启用后误判不健康。
- `tunnel up` 和 `serve` 都支持；HTTP API 使用独立的可选 `--api-token-file` 认证。

### PAC

`serve --pac-file PATH`（或 `VPNGATE_SOCKS_PAC_FILE`）使用如下 JSON：

```json
{
  "default": "DIRECT",
  "rules": [
    {"domain": "*.example.com", "tunnel": "t1"},
    {"domain": "netflix.com", "tunnel": "t2"}
  ]
}
```

- `GET /v1/pac` 返回 `application/x-ns-proxy-autoconfig`，每次请求从 running 隧道取 `127.0.0.1:2000N`。
- 域名先精确匹配，再匹配子域；`*.example.com` 等同 `example.com`。
- 规则目标或默认 tunnel 不在 running 时返回 `SOCKS5 127.0.0.1:1`，fail closed，不回退 DIRECT。
- 未匹配域名按 `default`；默认可以是 `DIRECT` 或 tunnel id。
- 启用 RFC1929 时 `/v1/pac` 返回 409；PAC 不支持安全携带凭据。
- 浏览器 PAC URL：`http://127.0.0.1:8080/v1/pac`。规则文件变更需重启 `serve`。

systemd 可在 `/etc/vpngate-socks/service.env` 同时配置：

```bash
VPNGATE_SOCKS_AUTH_FILE=/etc/vpngate-socks/socks.auth
VPNGATE_SOCKS_PAC_FILE=/etc/vpngate-socks/pac.json
VPNGATE_SOCKS_API_TOKEN_FILE=/etc/vpngate-socks/api.token
```

注意：同时启用 SOCKS5 认证时 PAC 会返回 409；需要 PAC 时不要设置 auth file。API token 与 PAC 独立，配置 token 后 `/v1/pac` 仍公开。

### 节点预热

```bash
sudo ./target/release/vpngate-socks --db /var/lib/vpngate-socks/vpngate.db \
  serve --max-tunnels 4 --prewarm 2
# 或指定国家：
# serve --prewarm 2 --prewarm-country JP,US
```

- `--prewarm N` 在 HTTP listener 启动后后台按缓存节点数选 top-N 国家，每国建一个隧道；最多占 `max_tunnels`，不驱逐已有隧道。
- `--prewarm-country CC,...` 覆盖自动选国；仍需 `--prewarm` 数量限制。
- 每国最多尝试 3 个节点；初始化失败节点进入 600 秒黑名单。
- 预热隧道是普通隧道，可通过 `GET /v1/tunnels` 或 PAC 使用；TTL、健康检查、DELETE 一致。
- 可通过 `VPNGATE_SOCKS_PREWARM` / `VPNGATE_SOCKS_PREWARM_COUNTRIES` 注入 systemd `service.env`。

### 多实例

```bash
# 实例 A：slot 1..2，API 18080
sudo ./target/release/vpngate-socks serve --instance a --slot-base 1 \
  --max-tunnels 2 --listen 127.0.0.1:18080
# 实例 B：slot 3..4，API 18081
sudo ./target/release/vpngate-socks serve --instance b --slot-base 3 \
  --max-tunnels 2 --listen 127.0.0.1:18081
```

- 实例名用于运行目录 `/run/vpngate-socks/instances/<name>`；slot 区间必须不重叠，地址/netns/relay/iptables 由全局 slot 派生。
- 启动对账只清理本实例的 slot 和运行目录；不同实例的 API/dashboard/PAC/指标互相独立。
- systemd 多实例：每个实例使用独立 unit/drop-in，设置 `VPNGATE_SOCKS_INSTANCE`、`VPNGATE_SOCKS_SLOT_BASE`、不同的 `ExecStart --listen` 和不同的 `service.env`；共享 `/var/lib/vpngate-socks` 数据库和 `/run/vpngate-socks` 根。
- 默认实例 `default` 保持旧运行目录布局；不要复用实例名或 slot 区间。

### 告警

- `GET /v1/alerts?limit=N` 返回最近 200 条内存告警；`/metrics` 暴露 `vpngate_socks_alerts_total`。
- 事件包括 `health_failures`、`node_replaced`、`replacement_exhausted`/`replacement_limit`、`node_start_failed`、`capacity_eviction`/`capacity_blocked`、`prewarm_exhausted`、`exit_ip_changed`、`exit_ip_mismatch`。
- 健康探测经 `api.ipify.org:80` 读取出口 IP；首次观测时若出口 IP 与节点 IP 不同，发 `exit_ip_mismatch`（warning，提示节点侧 NAT），不判失败；后续变化发 `exit_ip_changed`。443 CONNECT 作为 HTTP 失败时的健康回退。
- 探测成功/失败同时更新进程内 EWMA 成功率（`alpha=0.3`，初值 `0.5`），供 `country` 选节点和 replacement 排序使用；重启后丢失。
- 告警只在内存 ring，重启丢失；无 webhook/持久化。`/dashboard` 显示最近 8 条。

### 住宅网关与面板（M4）

中文界面。浏览器打开：

```text
http://<服务器IP>:8080/dashboard
```

- `/` 会 307 重定向到 `/dashboard`；页面 HTML/CSS/JS 全部内嵌，无 CDN/外部资源。
- 启动后立即在后台抓取全量节点，并以最多 6 个并发（不超过 `max_tunnels`）经真实隧道访问 `https://my.ippure.com/v1/info`；只把 `isResidential=true` 的节点写入 `node_checks`。之后每 24 小时自动扫描；面板“立即扫描”调用 `POST /v1/scan`，扫描期间保留上一轮住宅列表。
- `/v1/residential` 返回住宅节点、出口 IP、ASN/组织、欺诈分、检测时间和本地端口；同一 IP 只保留一行。已连接节点列表显示节点、状态、SOCKS/VLESS 端口、连接/到期时间和断开按钮。节点表支持扫描并发选择框（1..max-tunnels；下一轮扫描生效，当前进程内有效，重启回 CLI/env 默认）、独立“测延迟”（TCP 握手或 UDP OpenVPN 控制报文 RTT；只测速，不自动改排序）、排序字段下拉框（延迟/国家/欺诈分）和升降序箭头，默认按延迟升序、勾选和“复制选中”、单行“复制单节点”。UDP 节点会标记为 UDP，“测延迟”发送 OpenVPN 控制硬重置报文并测量响应 RTT；这不是 ICMP，也不影响它作为 OpenVPN UDP 节点经网关代理。
- 每个住宅节点固定分配 `127.0.0.1:31000..31253` 的端口；端口映射存 SQLite `gateway_ports`，重启保持稳定。`serve` 启动时绑定整个端口段，但没有映射的端口直接关闭。
- 面板提供 v2rayN/Clash 的 SOCKS 与 VLESS 订阅；订阅只包含当前 running 节点。先在节点表勾选并“连接选中”（或单行“连接”），再复制/更新订阅。两者都使用请求 Host 生成节点地址（浏览器通过服务器 IP/域名访问时即该地址）。v2rayN 得到 Base64 SOCKS/VLESS 链接，Clash 得到 YAML proxies/select/MATCH。VLESS 端口为 32000..32253，需要单独放行；VLESS 使用 UUID + 明文 TCP（security=none），没有 TLS，仅适合受防火墙保护的链路。连接隧道 TTL 由面板发起时设为 24 小时。订阅本身不建隧道；面板连接后控制面创建该节点隧道（最多 254 个，容量满 LRU 驱逐），再把它当普通 SOCKS5/VLESS 转发。首次连接可能需要数秒到数十秒。`/v1/nodes/{id}/subscription` 是单节点链接。
- 页面每 4 秒刷新 `/v1/scan/status`，每 15 秒刷新住宅列表，每 10 秒统计 `/v1/tunnels` 的 running 数量；不再有节点 CRUD、隧道创建/删除或告警面板。
- 启用 API token 时 `/v1/residential`、`/v1/scan`、`/v1/subscription` 同样需要 token。面板收到 401 会弹窗索取并存入 `sessionStorage`；v2rayN 不能携带 Authorization，推荐在无 token 的 loopback 部署使用订阅 URL，或在面板“复制订阅内容”后手动导入。
- 已实测：部署后 `/v1/residential` 返回 34 个去重住宅节点；通过端口 31022 首次 SOCKS5 连接约 9 秒建链，`my.ippure.com` 返回 `isResidential=true`；订阅 Base64 解码出全部链接；API token 下未认证 401、认证 200。


限制：

- 只支持 IPv4 UDP 目标；IPv6 UDP 目标会被丢弃。
- 只处理 `FRAG=0`；分片 UDP 不转发。
- 每个隧道同一时间只支持一个 UDP 关联；第二个 `CMD=3` 返回失败。TCP CONNECT 不受影响。
- SOCKS5 认证可选；未启用时仍是无认证本地代理。

M3 已验收：

- `127.0.0.1:2000N` TCP `CMD=3` 返回 `BND=127.0.0.1:2000N`。
- 同一 UDP 关联访问 host echo、pushed DNS（节点实际地址）、`1.1.1.1:53`、`8.8.8.8:53` 均收到正确响应。
- 关闭 TCP 控制连接后 UDP 关联释放；无 netns/进程/iptables 残留。
- agent 日志（debug）显示 `UDP ASSOCIATE opened`、`UDP target send`、`UDP target reply`。
- RFC1929：无认证/错误密码被拒绝，正确密码完成 TCP 和 UDP；`serve` 健康探测 2 次成功、0 失败，无节点误换。
- PAC：无活动隧道时规则 fail-closed；创建 t1/t2 后动态返回 20001/20002；auth+PAC 返回 409。
- 预热：`--prewarm 2` 启动后自动创建 t1/t2，端口 20001/20002；无 netns/iptables 残留。
- Web 管理：`/dashboard` 浏览器打开后显示 running 计数、黑名单、探测计数和隧道行；表单创建 t1、删除后回到 No tunnels；带 API token 时 POST/DELETE 正常；无 JS/console 错误。
- 告警：`/v1/alerts` 记录 capacity eviction 和 node_start_failed；健康探测写入 `exit_ip`；节点 IP `219.100.37.88`、出口 `219.100.37.238` 触发 `exit_ip_mismatch`，面板显示最近告警。
- 流量计数：真实隧道经 SOCKS5 下载 200000 字节后，`/v1/tunnels` 的 `rx_bytes` 从 773 增至 226921、`tx_bytes` 从 949 增至 11585；`/metrics` 与面板 RX/TX 一致；节点替换后累计值继续增长。
- EWMA：`serve::tests::ewma_moves_toward_probe_outcomes` 验证成功/失败更新；进程内评分用于 `country` 候选和 replacement。
- API 认证：未配置 token 时 `/v1/tunnels` 200；配置后无 token 401（JSON + `WWW-Authenticate: Bearer`），带 token 200/创建/删除/日志成功；`/healthz`、`/metrics`、`/dashboard` 保持 200；`/v1/pac` 未配置 PAC 时返回 409 而非 401，证明认证豁免；面板从 `sessionStorage` 读取 token 后加载隧道和告警。
- 多实例：a/slot 1 与 b/slot 9 同时运行，`vg1`/`vg9`、`20001`/`20009`、独立运行目录；SIGKILL a 重启只清理 vg1，b 的隧道和出口仍可用。
- 住宅扫描：启动/手动扫描 98 个节点，旧检查结果在扫描期间保留；`/v1/scan/status` 更新 completed/current/residential。
- 按需网关：端口 31022 无预先隧道，首次 `curl --socks5-hostname` 触发创建，约 9 秒后返回住宅出口；订阅/单节点链接格式正确。
- 去重：同一住宅 IP 的多个 VPN Gate 配置只保留一行，聚合订阅也不重复。
- 端口持久化：重启后 `gateway_ports` 不变；扫描新增住宅节点自动分配空闲端口。
- 新面板：住宅表、延迟测试/排序、复制单节点/选中、订阅 URL/内容、扫描进度和 Token 按钮；API token 下数据请求需要认证。

## 观测（M2 已实现）

- `/metrics`：隧道状态、黑名单、创建/删除/LRU/TTL/换节点/健康探测/告警计数，以及每隧道 `vpngate_socks_tunnel_bytes_total{tunnel,direction}`。
- `/v1/alerts`：最近告警 ring，面板显示最近 8 条。
- `/v1/tunnels`：`rx_bytes`/`tx_bytes` 为累计 tun0 收发字节，10 秒采样；面板显示 RX/TX。
- 每隧道 500 行 openvpn/agent 内存 ring；`GET /v1/tunnels/{id}/logs?limit=N`。
- 日志字段：`tunnel_id`、`slot`、`node_ip`、`country`、`state`。

### 升级与回滚

1. 先停止创建新隧道，等待或主动断开旧连接。
2. 备份数据库（如果 schema 会迁移）。
3. 停止服务；确认没有残留 `vg*` netns 和 openvpn 进程。
4. 替换二进制；启动；观察对账日志。
5. 回滚时换回旧二进制；如果数据库 schema 已升级，旧二进制会拒绝打开（这是有意的保护）。

## 安全清单

- 当前 systemd 示例中 HTTP API、relay（TCP+UDP）和住宅网关 SOCKS/VLESS 端口 bind `0.0.0.0`，agent 只 bind veth 地址；M0 没有监听。住宅网关 SOCKS 端口没有认证，VLESS 仅靠 UUID 且没有 TLS；必须用防火墙/安全组限制来源；只允许本机时改回 `--listen 127.0.0.1:8080`。
- SOCKS5 可启用 RFC1929；PAC 端点仍依赖无认证 SOCKS5，启用 SOCKS5 认证时禁用。HTTP API 可启用 bearer token，但 `/healthz`、`/metrics`、`/dashboard` 和 `/v1/pac` 始终公开；未启用 token 时不要暴露到 LAN/公网。token 不是 TLS，公网暴露仍需反向代理或防火墙。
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
| 隧道建立但无流量 | NAT/FORWARD 规则缺失或被 Docker 覆盖 | M1 检查 per-slot 规则；M2 检查 `VPNGATE_SOCKS_NAT`/`VPNGATE_SOCKS_FWD` 顺序 |
| API `409` | slot 已用、同一节点已活跃、达到 254 个 slot 上限 | 换 slot/node 或先 DELETE |
| API `504` | 启动/停止超时 | 检查 openvpn 日志和残留 netns；DELETE 重试 |
| 端口冲突 | relay 端口被占用 | 换 slot/端口；启动失败要显式报错 |
| M1 前台崩溃/清理失败 | 未收到 SIGINT/SIGTERM，或进程组未杀干净 | 手工杀 pgid，删除 `vg*` netns/veth 和 per-slot iptables 规则；M2 启动对账 |
| `/v1/residential` 为空 | 首次扫描尚未完成，或旧检查节点 ID 已被新抓取替换 | 看 `/v1/scan/status`；等待/触发扫描；扫描期间旧列表会保留 |
| 订阅端口连接被关闭 | 端口无映射（非住宅/扫描未完成）或 31000..31253 被占用 | 检查 `/v1/residential` 的 port；`ss -ltnp` 查端口；重启后端口持久化 |
| 首次连接很慢 | 按需启动 OpenVPN 隧道 | 正常可能数秒到数十秒；看 `/v1/tunnels`/日志；节点失败会返回关闭连接 |
| 扫描一直停住 | 节点启动超时/网络/DNS/ippure 不可达 | 查看 `/v1/scan/status` current 和 openvpn 日志；`POST /v1/scan` 重试；检查节点黑名单/容量 |
