# vpngate-socks

把 VPN Gate 公共节点变成本地 SOCKS5 端口的服务。当前处于 **M0：节点目录**。

M0 已完成：抓取 VPN Gate API、解析 CSV 和每节点内嵌的 OpenVPN 配置、写入 SQLite、提供过滤/排序/统计 CLI。M0 **不创建隧道、不监听 SOCKS5、不需要 root**。隧道和 SOCKS5 从 M1 开始。

## 状态

| 里程碑 | 内容 | 状态 |
|---|---|---|
| M0 | API 抓取、CSV/配置解析、SQLite、CLI | 已完成 |
| M1 | 单隧道 netns + openvpn + SOCKS5，kill switch | 未开始 |
| M2 | 控制面、8 隧道池、relay、健康检查、systemd | 未开始 |
| M3 | UDP ASSOCIATE、RFC1929、PAC、指标 | 未开始 |

设计决策：外置 `openvpn` 二进制、每隧道一个 netns、v1 只做 TCP CONNECT、无认证、不预热、8 个并发隧道、systemd 部署。理由见 [docs/architecture.md](docs/architecture.md)。

## 快速开始

依赖：Rust 1.85+；抓取需要网络。Debian/Ubuntu 构建依赖：

```bash
sudo apt-get install -y build-essential pkg-config libssl-dev
```

```bash
cargo build --release

# 抓取并原子替换缓存
./target/release/vpngate-socks nodes fetch

# 过滤 + 排序
./target/release/vpngate-socks nodes list --country JP --proto tcp --limit 10
./target/release/vpngate-socks nodes list --proto udp --sort ping --limit 5

# 统计
./target/release/vpngate-socks nodes stats
```

示例输出（节点数和顺序会随时间变化）：

```text
fetched 97 nodes in 2927 ms
cached to vpngate.db
```

```text
ID                    CC PROTO   PING        SPEED      SCORE   SESS  HOST
219.100.37.9:443      JP tcp        8    240887128    2848258     84  public-vpn-45
219.100.37.64:443     JP tcp       22    274396112    2766597     99  public-vpn-131
```

默认数据库是当前目录的 `vpngate.db`。用 `--db PATH` 或环境变量 `VPNGATE_SOCKS_DB` 覆盖：

```bash
VPNGATE_SOCKS_DB=/var/lib/vpngate-socks/vpngate.db ./target/release/vpngate-socks nodes list --country KR
```

## CLI

全局选项：

| 选项 | 说明 |
|---|---|
| `--db PATH` | SQLite 路径；默认 `vpngate.db`，可用 `VPNGATE_SOCKS_DB` |
| `-h, --help` | 帮助 |
| `-V, --version` | 版本 |

### `vpngate-socks nodes fetch`

抓取 API，解析全部节点，在一个事务里替换缓存。

| 选项 | 说明 |
|---|---|
| `--source URL` | 默认 `https://www.vpngate.net/api/iphone/` |
| `--timeout SECS` | HTTP 超时，默认 30 秒 |

失败时保留旧缓存；解析到 0 个节点会拒绝替换。

### `vpngate-socks nodes list`

| 选项 | 说明 |
|---|---|
| `--country CC` | ISO 国家码，大小写不敏感，例如 `JP` |
| `--proto tcp\|udp` | 按隧道协议过滤；未知协议不会匹配 |
| `--min-speed N` | 最小 API `Speed` 原始值，仅用于相对比较 |
| `--max-ping MS` | 最大 API `Ping`，毫秒 |
| `--sort score\|ping\|speed` | 默认 `score` 降序 |
| `--limit N` | 默认 20；`0` 表示全部 |

### `vpngate-socks nodes stats`

显示总数、最近一次抓取、按国家/协议分布。

## 数据模型

SQLite schema 版本为 `PRAGMA user_version = 1`，包含：

| 表 | 内容 |
|---|---|
| `nodes` | 节点元数据 + 从 OpenVPN 配置提取的 `proto/remote_host/remote_port/cipher` |
| `node_configs` | 每个节点的原始 base64 OpenVPN 配置，供 M1 使用 |
| `fetch_runs` | 每次抓取的时间、来源、节点数、耗时 |

抓取流程是单事务：`DELETE FROM nodes` → 插入节点和配置 → 记录 `fetch_runs` → commit。任一插入失败会回滚，旧目录不会被半成品覆盖。

## API 解析说明

VPN Gate API 是带装饰的 CSV：

- 首行 `*vpn_servers`，末尾一行 `*`，表头以 `#` 开头；
- 数据行 15 列，最后一列是 base64 编码的 `.ovpn`；
- 用 CSV parser 处理带引号的字段，不按逗号 split；
- 配置解析只提取 `proto`、`remote`、`cipher`，并跳过 `<ca>/<cert>/<key>` 内联块；
- base64 损坏时保留节点元数据，但 `proto` 为空（该节点不能用于建隧道）；
- `Speed` 单位未在 API 文档中明确，排序只用相对值。

建议抓取频率 10–15 分钟；一次响应约 1.3 MB。

## 构建与检查

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

当前测试覆盖：CSV 装饰行、带引号逗号、CRLF、内联配置块、无效 base64、SQLite 原子替换、空抓取拒绝、过滤/排序/limit、配置级联删除、schema 版本保护。

## 文档

- [docs/architecture.md](docs/architecture.md) — 目标拓扑、netns/路由、DNS、配置安全、生命周期
- [docs/operations.md](docs/operations.md) — M0 运维、systemd、NAT、验收测试、故障排查
- [docs/roadmap.md](docs/roadmap.md) — M1–M3 任务、验收标准、决策记录

## 安全与合规

M0 没有网络监听，也不会执行节点配置。M1 之后：

- 公共节点不可信：出口能看到流量元数据、明文 HTTP/DNS、SNI，能注入/钓鱼；HTTPS 内容仍是端到端加密，但不要把公共节点当匿名或可信出口。
- 只绑定 `127.0.0.1` 和隧道 veth 地址；v1 无认证，不要暴露到 LAN/公网。
- 不执行节点配置里的脚本或插件；配置必须经过白名单归一化。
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
│   ├── model.rs     # 共享数据类型
│   ├── cli.rs       # clap 定义
│   └── output.rs    # 表格/统计输出
└── docs/
    ├── architecture.md
    ├── operations.md
    └── roadmap.md
```
