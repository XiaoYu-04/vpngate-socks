# Roadmap

## M0：节点目录（已完成）

- [x] VPN Gate API 抓取（HTTPS、超时、响应大小上限）
- [x] CSV 装饰行/表头/末尾 `*` 处理
- [x] 15 列解析，最后一列 base64 `.ovpn`
- [x] 提取 `proto`、`remote`、`cipher`，跳过内联 `<ca>/<cert>/<key>`
- [x] SQLite schema v1：`nodes`、`node_configs`、`fetch_runs`
- [x] 单事务原子替换；空抓取拒绝；失败回滚
- [x] CLI：`nodes fetch/list/stats`，过滤/排序/limit
- [x] 14 个单元测试；`cargo fmt --check`、严格 clippy、`cargo test`
- [x] 真实 API smoke：抓取 97 个节点，列表/统计正常

M0 验收命令：

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
vpngate-socks nodes fetch
vpngate-socks nodes list --country JP --proto tcp --limit 5
vpngate-socks nodes stats
```

## M1：单隧道

目标：一个真实 VPN Gate 节点 → 一个可用的本地 SOCKS5 端点，kill switch 可验证。

任务：

- [ ] `tunnel` CLI：`up <node-id> [--slot N]`、`down <slot|id>`、`list`
- [ ] netns/veth 创建与清理；`/run/vpngate-socks/t/<slot>/` 目录
- [ ] 配置白名单归一化：`remote` 重写为节点 IP、`dev tun0`、拒绝脚本/plugin/management
- [ ] 在 ns 内启动 openvpn；management unix socket；等待 `CONNECTED,SUCCESS`
- [ ] 添加 `default dev tun0`；确认 ns 内没有 veth 默认路由
- [ ] `vpngate-socks agent`：SOCKS5 greeting/CONNECT、IPv4/IPv6/domain、错误码、超时
- [ ] hickory-resolver + pushed DNS；fallback 1.1.1.1；不使用 `getaddrinfo`
- [ ] 可选 relay `127.0.0.1:20000+slot`；直连 `10.200.N.2:1080` 保留
- [ ] agent stats socket：活跃连接数、最后错误
- [ ] 清理：SIGTERM pgid → SIGKILL → `ip netns del` → 删除 NAT 规则
- [ ] 启动对账：清理孤儿 netns/进程
- [ ] 测试：本地 TCP echo + SOCKS5；配置白名单；DNS 解析

验收：

1. `curl --socks5-hostname 127.0.0.1:2000N https://api.ipify.org` 返回节点出口 IP。
2. `ip netns exec vgN ip link set tun0 down` 后同一请求失败，不能返回宿主 IP。
3. kill openvpn 后隧道 Failed，ns 内无出口；重启后无残留。
4. 节点配置中的 `plugin`/`up`/`script-security` 被拒绝。

## M2：服务化

目标：8 个并发隧道、控制面、健康检查、systemd。

任务：

- [ ] `vpngate-socks serve`：axum REST，bind `127.0.0.1:8080`
- [ ] `POST/GET/DELETE /v1/tunnels`；`GET /v1/nodes`
- [ ] slot/IP/端口池；TTL + LRU；第 9 个隧道按策略拒绝/回收
- [ ] relay 每隧道一个 listener；只 bind loopback
- [ ] 健康探测：SOCKS5 → ipify/fallback；出口 IP 告警；2 次失败黑名单
- [ ] 失败重启 ≤2 次，指数退避，再失败换节点
- [ ] 启动对账、优雅关闭、规则清理
- [ ] systemd unit + caps + NAT 规则；`LimitNOFILE`
- [ ] Prometheus 指标 + 每隧道日志 ring buffer
- [ ] 控制面 API 测试 + 端到端测试（本地假 openvpn 或真实节点）

验收：

1. 同时创建 8 个隧道，端点都可访问且互不串流。
2. 删除/过期隧道后 netns、veth、iptables 规则全部清理。
3. 杀掉一个 openvpn，健康检查标记失败并换节点，其余隧道不受影响。
4. `systemctl restart vpngate-socks` 后无孤儿，自动对账成功。
5. 控制面 bind 仅 `127.0.0.1`。

## M3：增强

- [ ] SOCKS5 UDP ASSOCIATE（agent 在 ns 内 bind UDP，按 SOCKS5 UDP 头转发）
- [ ] RFC1929 用户名/密码认证
- [ ] PAC 文件：按域名映射到隧道端口
- [ ] 节点预热（常用国家 top-K）
- [ ] 指标面板 / 告警
- [ ] 多实例隔离（独立地址池/端口/NAT chain）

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
| 隧道 | 外置 `openvpn` 2.6 | 纯 Rust 不务实；VPN Gate 无 WireGuard |
| 隔离 | 每隧道 netns + veth | 断线即无默认路由；DNS 不泄漏 |
| 规模 | 8 个并发 | 先验证稳定性，之后按实测调整 |
| 预热 | 不做 | 首个请求承担握手延迟 |
| 协议 | v1 只 TCP CONNECT | UDP/认证放 M3 |
| 认证 | v1 无 | 只 bind loopback/veth，不暴露 |
| 部署 | Linux + systemd | netns 需要 caps |
| 入口 | `127.0.0.1:2000N` relay + 直连 | relay 兼容 localhost:port |
