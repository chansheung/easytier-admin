# EasyTier Admin-agent — 半中心化虚拟组网管理面板

## 目录

- [项目背景](#项目背景)
  - [为什么二次开发](#为什么二次开发)
  - [半中心化协作架构](#半中心化协作架构)
    - [为什么仅有 admin 端白名单不够](#为什么仅有-admin-端白名单不够)
    - [角色与职责](#角色与职责)
    - [关键时序](#关键时序)
    - [关键设计：预置默认白名单（解决鸡生蛋问题）](#关键设计预置默认白名单解决鸡生蛋问题)
- [核心特性](#核心特性)
- [截图示例](#截图示例)
- [Admin 节点部署](#admin-节点部署)
  - [用途](#用途)
  - [快速开始](#快速开始)
  - [core.toml 示例](#coretoml-示例)
  - [IP 白名单机制](#ip-白名单机制)
  - [设备管理](#设备管理)
  - [流量配额](#流量配额)
  - [临时访客密钥](#临时访客密钥)
  - [环境变量](#环境变量)
- [Agent 节点部署](#agent-节点部署)
  - [用途](#用途-1)
  - [与 admin 的关系](#与-admin-的关系)
  - [虚拟 IP 命名约定（.1 后缀）](#虚拟-ip-命名约定1-后缀)
  - [agent 端 core.toml 示例](#agent-端-coretoml-示例)
  - [白名单同步机制](#白名单同步机制)
  - [启动流程](#启动流程)
  - [环境变量](#环境变量-1)
  - [构建与启动](#构建与启动)
  - [重新生成默认白名单](#重新生成默认白名单)
- [兼容性与版本](#兼容性与版本)
- [构建镜像](#构建镜像)
- [一键脚本](#一键脚本)
- [目录结构](#目录结构)
- [常见问题（FAQ）](#常见问题faq)
- [已修复的Bug](#已修复的-bug)
- [许可与致谢](#许可与致谢)

## 项目背景

### 为什么二次开发

本项目是 [EasyTier](https://github.com/EasyTier/EasyTier) （v2.4.5）的二次发行版，基于团队实际运维需求进行了深度定制。

**典型场景**：团队内部成员可通过 easytier 访问内网资源，偶有外部人员需临时使用团队本地服务器。

**管理诉求**：
- 需要一个集中化的 admin 白名单系统，控制哪些 IP 能接入 easytier
- 需要对关键本地设备（如4090服务器、NAS等）进行安全管理，确保即使在无 admin 参与的情况下，本地也能阻断未授权接入
- 单纯依赖 admin 端白名单无法覆盖所有安全场景（详见下文）

原始项目 EasyTier 遵循 LGPL-3.0 许可证，本项目为衍生作品。

### 半中心化协作架构

#### 为什么仅有 admin 端白名单不够

EasyTier 本质上是 P2P 去中心化架构，白名单在节点本地执行（`peer_manager.rs` 的连接入口检查），不具备全局连接准入控制能力。以下是在实际部署中观察到的两个现象：

**现象一：仅 admin 时，白名单外 IP 可绕过**

admin 可以禁止白名单外 IP 与自己建立P2P连接，但当白名单内的其他设备也拥有公网 IPv4/IPv6 时，白名单外的 IP 可以绕过 admin，直接通过公网 IP 与内网设备建立P2P连接，并以此为中介访问其他设备。因为白名单只在配置了 `IP_WHITELIST_FILE` 的 admin 节点上执行，普通节点不做任何检查，会接受任何连接。

```
仅 admin 模式：
  白名单外 IP ──直接公网 IP──→ 节点 A（无白名单检查） ✓ 建立连接
  白名单外 IP ──直接公网 IP──→ Admin 节点（有白名单） ✗ 拒绝连接
```

**现象二：加入 agent 后，非白名单 IP 无法连接任何设备**

加入 agent 后，非白名单 IP 无法与 admin 和 agent 建立连接，也无法与任何其他设备建立连接。原因是：

- admin 和 agent 都在本地执行白名单检查，发现非白名单 IP 后会 `block_peer()` + `close_peer()` 断开连接
- agent 断开连接后，会从自己的 OSPF 路由表中删除与该对等节点相关的路由
- 路由删除通过 OSPF 协议广播到全网，其他节点的路由表也随之更新
- 由于 agent 通常部署在内网关键服务器上，是 NAT 后节点的唯一中继路径，阻塞后所有经 agent 的路径断裂
- 即使目标节点愿意接受连接，白名单外的 IP 也因路由表中没有路径而无法到达

```
Admin + Agent 模式：
  白名单外 IP ──中继经 Agent──→ 节点 B（NAT 后，无白名单）  ✗
  白名单外 IP ──直连──→ 节点 B（NAT 后，无公网 IP）          ✗
  原因：Agent 阻塞 → OSPF 路由级联删除 → 所有路径断裂
```

**根本原因**：白名单是本地节点级访问控制，而非分布式全局策略。admin 和 agent 的本地阻断操作通过 OSPF 路由扩散产生了"全局隔离"的效果。

**解决方案**：二次开发"半中心化" admin + agent 架构：
- **admin**：部署在云端，集中管控白名单
- **agent**：部署在每个关键本地设备上，从 admin 拉取白名单，本地阻断非法接入
- 即便有人通过公网 IP 直连 agent 设备，agent 也会拒绝非白名单连接

#### 角色与职责

| 角色 | 部署位置 | 职责 |
|------|----------|------|
| admin | 云端公网服务器（如腾讯云） | 集中管理 IP 白名单、设备状态；提供 Web UI；对外公开接入点 |
| agent | 内网关键服务器 × N | 从 admin 拉取白名单；本地执行白名单拦截；运行 easytier-core |
| 客户端 | 内部成员设备 / 外来人员设备 | 可通过官方 easytier 客户端接入虚拟内网 |

#### 关键时序

1. admin 启动，监听 `0.0.0.0:11211`
2. 客户端 / 外来设备尝试连接 admin → admin 检查白名单 → 通过 / 拒绝
3. agent 启动 → 预置默认白名单（admin IP 兜底）→ 启动 easytier-core
4. core 与 admin 建立 P2P 连接 → agent 定时从 admin 拉取白名单
5. 客户端尝试直接连接 agent → agent 本地检查白名单 → 通过 / 拒绝

#### 关键设计：预置默认白名单（解决鸡生蛋问题）

- agent 第一次启动时，`ip_whitelist.json` 不存在
- 入口脚本自动写入 `[{ip: "<admin虚拟IP>", hostname: null}]` 作为兜底
- 这样 core 不会阻断 admin，P2P 连接能立即建立
- sync-daemon 第一次拉取成功后，会用 admin 真实白名单覆盖默认值

## 核心特性

- **半中心化架构**：admin 集中管控 + agent 本地执行，双重白名单防护
- **单镜像融合**：`easytier-core` + `easytier-web` + 自定义 Admin UI，一个容器搞定一切
- **官方客户端兼容**：实测 `easytier` 官方客户端 `2.3.2` 及 `2.4.5` 均可正常连接与管理
- **IP 白名单机制**：仅允许指定 IP 的客户端建立连接，详见下文
- **设备管理**：实时查看在线设备、系统/版本、心跳时间
- **登录鉴权**：管理员账号 + JWT Token 认证
- **流量配额**：按虚拟 IP 限制周期流量（小时/日/周/月），限额按「合计」（上传+下载）判断，超额进入封禁状态（凭据不吊销），新周期自动解禁或手动解禁
- **流量用量**：由 agent 侧节点按内层 IPv4 记账，按「普通用户 IP ↔ agent 本机（其自身虚拟 IP）」口径分列上传 / 下载 / 合计；按小时粒度时序统计，时间窗口任选（预设 24 小时/7 天/30 天/半年，或自选起止日期时间），按 IP 排序，附设备备注列，默认保留 180 天
- **审计日志**：封禁/自动解禁/手动解禁全记录，默认保留 90 天
- **临时访客密钥**：限时网络密钥签发与自动过期，agent 经加密通道同步访客密钥集；可按密钥限定允许接入的 agent，范围外的 agent 不持有该密钥
- **多阶段构建**：Rust 编译 + pnpm 前端构建 + rust_embed 静态资源嵌入

## 截图示例

### IP 白名单管理

![IP 白名单](eg/ip-whitelist.png)

*IP 白名单管理界面：默认首页，可添加 / 删除白名单 IP，支持主机名绑定与解绑*

### 设备管理

![设备管理](eg/devices.png)

*设备列表：展示已通过白名单接入的设备，包含机器 ID、主机名、虚拟 IP 和在线状态*

## Admin 节点部署

### 用途

Admin 节点是半中心化架构的控制中心，部署在公网可达的服务器（如腾讯云）上。它负责：
- 提供管理 Web UI（IP 白名单管理、设备管理）
- 作为中介节点，连接各 agent 和客户端
- 对外公开接入点，通过白名单过滤非法连接

### 快速开始

最小启动命令：

```bash
docker run -d --restart=unless-stopped --privileged \
  --name easytier-admin \
  --network host \
  -v $(pwd)/core.toml:/etc/easytier/core.toml \
  -v $(pwd)/data:/data \
  -e ET_ADMIN_PASSWORD=your-strong-password \
  easytier-admin:2.4.5
```

参数说明：

| 参数 | 说明 |
|------|------|
| `--privileged` | `easytier-core` 需要创建 TUN 设备，必须使用特权模式 |
| `--network host` | VPN 流量直接走主机网络栈 |
| `-v .../core.toml` | `easytier-core` 的配置文件（需提前准备好） |
| `-v .../data` | 持久化数据库和运行时数据 |
| `-e ET_ADMIN_PASSWORD` | Admin 管理员密码，**请务必修改** |
| `-e ET_ADMIN_SECRET` | JWT 签名密钥，建议设置（默认值为 `change-me-to-a-random-string`，不安全） |

### core.toml 示例

`core.toml` 是 easytier-core 的主配置文件，挂载到容器的 `/etc/easytier/core.toml`。最简配置示例：

```toml
ipv4 = "10.0.10.1/24"
listeners = [
    "tcp://0.0.0.0:11010",
    "udp://0.0.0.0:11010",
]

[network_identity]
network_name = "your-network-name"       # ← 占位符，请改为自定义名称
network_secret = "change-me-to-a-random-string"  # ← 占位符，请改为强随机密钥

[flags]
private_mode = true
```

字段说明：

- `ipv4` — 本节点在虚拟网络中的 IP 与子网长度（同子网内的客户端可以直接互通）
- `listeners` — easytier-core 监听的协议与端口，客户端通过这些地址连接
- `network_name` — 虚拟网络名称，同一网络的节点必须一致
- `network_secret` — 虚拟网络密钥（用于加密通信），请改成强随机字符串
- `private_mode` — 私有模式

更多字段（如 `peers` 主动连接的节点、`rpc_portal` 管理 API 端口等）请参考 [easytier 官方文档](https://github.com/EasyTier/easytier)。

启动后访问 Admin UI：`http://<your-server-ip>:11211/admin`

### IP 白名单机制

在公网部署 EasyTier 节点时，任何知道连接地址的客户端都可以尝试接入。IP 白名单用于限制只有被授权 IP 的客户端才能与本地节点建立连接，防止未授权访问。

#### 使用方式

登录 Admin UI 后，侧边栏默认进入「IP 白名单」页面。点击「＋ 添加 IP」按钮，在弹出框中输入目标客户端的 easytier 虚拟 IP 地址和备注（可选），即可将该 IP 加入白名单，建议手动分配客户端 IP。

#### 可选字段

- **备注（comment）**：方便标识该 IP 对应的客户端，如"白宫"。

#### 主机名绑定

当某 IP 的客户端首次连接到节点时，Admin 界面会自动将该客户端的主机名（hostname）绑定到对应的白名单条目，方便运维人员辨认。如需清除绑定，点击该条目的「解绑」按钮即可。**注：IP 与 hostname 初次绑定后，后续修改客户端 hostname 需在建立连接前解绑，否则被认定为非白名单 IP ，无法建立连接。**

**行为说明**：

| 场景 | 行为 |
|------|------|
| 设备首次连接，白名单条目无主机名 | 自动绑定设备主机名到白名单条目 |
| 设备在线，admin 解除主机名绑定 | 核心会重新自动绑定（需先断开设备再解绑） |
| 设备断开，admin 解除主机名绑定 | 解绑成功后主机名保持为空，不会重新绑定 |
| 设备重连（已解绑状态） | 重新自动绑定主机名 |


#### 删除

通过白名单列表中的「删除」按钮移除条目。被移除的 IP 将无法再建立新的连接。

#### 存储

白名单数据保存在 SQLite 数据库（`/data/et.db`，即 `DB_PATH` 默认值）中，随容器 `/data` 卷持久化。容器重启后白名单不会丢失。

#### 工作原理

EasyTier 的 IP 白名单实际生效在**网络连接建立时**，由 `easytier-core` 强制执行：

- `easytier-web`（即管理面板后端）只负责白名单的 CRUD 管理 API
- `entrypoint.sh` 每 30 秒将 SQLite 中的 `ip_whitelist` 表导出为 `/tmp/ip_whitelist.json`
- `easytier-core` 启动时通过 `IP_WHITELIST_FILE` 环境变量加载该 JSON 文件
- 当任意 peer 尝试建立连接时，`easytier-core` 检查对方虚拟 IP 是否在白名单内
- 命中白名单 → 正常握手；未命中 → 拒绝握手并记录日志
- 定时任务（每 30 秒）会检测已连接的非白名单设备并主动断开
- admin 容器启动时 entrypoint.sh 自动从 core.toml 读取自身 IP，INSERT OR IGNORE 写入白名单（附带 hostname、created_by、created_at），确保 admin 自身 IP 始终在白名单中，避免 agent 反复触发 auto-bind

#### 注意事项

- 白名单变更后，定时任务（每 30 秒）会自动检测并断开已建立连接的非白名单设备。
- 白名单为空时，所有连接将被阻止（已修复此前的放行问题）。

### 设备管理

Admin UI 提供设备管理功能，实时展示已通过白名单接入的设备信息：

- 机器 ID、主机名
- 虚拟 IP 地址
- 系统版本、easytier 版本
- 心跳时间、在线状态

### 流量配额

流量配额功能用于限制特定虚拟 IP 在指定时间周期内的流量使用量。超额后该 IP 进入**封禁状态**（保留在白名单表中、标记 `banned`，凭据不吊销），导出与同步链路排除封禁行，复用白名单机制实现全网隔离；新周期用量回落或配额上调后**自动解禁**，也可在面板手动解禁。

#### 使用方式

登录 Admin UI 后，点击侧边栏「📊 流量配额」进入流量配额页面。该页面包含两部分：

- **配额管理**：点击「＋ 添加配额」，输入虚拟 IP、选择周期类型（每小时/每天/每周/每月）和流量限额（支持 MB/GB/TB 单位），即可为该 IP 创建配额规则。表格的「限额 / 用量」列以进度条显示本周期已用流量 / 限额与百分比，并在进度条下方显示剩余时间与重置时刻，达到或超过限额时转为红色并显示「已达限额 / 已超 x」；状态列在该 IP 被封禁时显示「封禁」，超限的配额会追加「超额 N%」。
- **流量用量**：按小时粒度聚合的时序视图，时间窗口任选——预设按钮（近 24 小时 / 7 天 / 30 天 / 半年）或自选起止「日期+时间」；结果按 IP 地址升序排列，每个 IP 分列显示**上传 / 下载 / 合计**，附「备注」列（取自白名单备注/主机名，方便识别设备）。限额判断按「合计」（上传+下载）。

#### 工作原理

1. **流量采集**：agent 侧节点的 `easytier-core`（`TRAFFIC_ACCOUNTING=1` 时开启）按内层 IPv4 记账，只统计「普通用户 IP ↔ agent 本机（其自身虚拟 IP）」之间的流量；上传 = 用户发给 agent，下载 = agent 发给用户。p2p 与经 admin 中继两条路径口径一致。每 30 秒通过 `ADMIN_API_URL` 增量上报用量（`usage` 字段，附带 HMAC-SHA256 签名（`TRAFFIC_REPORT_SECRET`）防伪造），上报成功（2xx）后才扣减本地计数；admin 处理失败（返回错误）时增量保留到下周期，若 admin 已入库但响应丢失，下一周期可能重复计一次（窄窗口，已知取舍）
2. **用量入库**：admin 只接受在 agent_nodes 中已登记的 agent 上报的用量（上报方与登记的虚拟 IP 比对），未登记节点的上报会被丢弃并记日志；字节归入 admin 入库时刻的小时行
3. **配额检查**：每次上报后检查该 IP 各启用周期的累计流量（上传+下载合计）是否超过限额
4. **超额封禁**：超过限额 → `ip_whitelist` 置 `banned` 标记（条目保留、凭据不吊销）→ entrypoint 导出与 agent 同步排除封禁行 → 复用白名单封禁链路（双端 block_peer → OSPF 路由扩散全网隔离），同时写入审计日志（`quota_ban`）
5. **自动解禁**：后台每 60 秒巡检，若封禁 IP 的所有启用配额窗口用量已低于限额（新周期滚动 / 配额上调 / 配额删除）→ 清除封禁并记录 `quota_auto_unban`
6. **手动解禁**：「IP 白名单」页面对封禁条目点「解禁」→ 清除封禁 + 清空该 IP 全部用量记录（否则粘性配额会立即重新封禁），记录 `quota_manual_unban`

#### 计量说明

| 项目 | 说明 |
|------|------|
| 计量粒度 | 按虚拟 IP，不区分用户/设备 |
| 计量口径 | 由 agent 侧节点按内层 IPv4 包记账，只统计「普通用户 IP ↔ agent 本机（其自身虚拟 IP）」之间的流量；上传 = 用户发给 agent，下载 = agent 发给用户，限额按合计（上传+下载）判断 |
| 统计范围 | admin 中继流量不计；agent 后面的局域网网段不计；只支持 IPv4（IPv6 不计）；p2p 与经 admin 中继两条路径口径一致 |
| 计量前提 | 记账要求 agent 节点有静态配置的虚拟 IPv4；DHCP 动态分配到地址后才获得虚拟 IPv4 的节点不会补建记账 |
| 不记账路径 | no_tun / 用户态协议栈（udp/icmp/kcp proxy）路径的流量不记账 |
| 控制面流量 | agent 与 admin 之间的控制面流量（白名单同步、用量上报）不计入用量：admin 的上报目标地址在计量侧被排除，已登记 agent 的虚拟 IP 在 admin 侧也会被过滤 |
| 开关 | core 侧环境变量 `TRAFFIC_ACCOUNTING=1` 显式开启（默认关闭，关闭时行为与旧版一致）；agent 部署的 `docker-compose.agent.yml` 已开启，admin 侧不开启 |
| 上报校验 | admin 只接受在 agent_nodes 中已登记的 agent 上报的用量（上报方与登记的虚拟 IP 比对），未登记节点的上报会被丢弃并记日志 |
| 精度 | 30 秒增量上报粒度；admin 处理失败（返回错误）时 core 保留增量到下周期；若 admin 已入库但响应丢失，下一周期可能重复计一次（窄窗口，已知取舍） |
| 封禁延迟 | 最长约 90 秒（上报 30s + 白名单导出 30s + core 检查 30s） |
| 数据保留 | 小时粒度用量行默认保留 180 天（`TRAFFIC_RETENTION_DAYS`），过期行由巡检任务自动清理 |
| 已知取舍 | relay 场景下 admin 侧无法校验内层源 IP 是否与真实发送者一致（内层 src 可伪造） |

#### 周期类型

底层统一按小时行（`period_type = 'hour'`，key 如 `2026-06-23T14`）累计；各周期配额检查按窗口起点对小时行求和：

| 周期 | 窗口起点 key | 重置时机 |
|------|--------------|----------|
| 每小时 | `2026-06-23T14` | 每整点 |
| 每天 | `2026-06-23T00` | 每日 0 点 |
| 每周 | `2026-06-22T00`（周一日期） | 每周一 0 点 |
| 每月 | `2026-06-01T00` | 每月 1 号 0 点 |

一个 IP 可同时配置多个周期上限（如每天 10GB + 每月 200GB），任一周期超额即封禁。

> **注意**：超额封禁后可自动恢复：新周期用量回落、配额上调或配额删除后，后台巡检会清除封禁并记录 `quota_auto_unban`（见上文「自动解禁」）；也可在面板手动解禁。

#### 升级迁移（旧口径数据作废）

本版本用量口径由「按直连连接统计」改为「agent 按 IP 记上下行」。**admin 启动时会自动清空现有 `traffic_usage`（旧口径数据作废）并解封当前被封禁的 IP，此操作不可逆**。升级前请备份数据库（`/data/et.db`，即 `DB_PATH` 默认值）。

建议上线顺序：先升级 admin（完成迁移并支持新上报格式），再升级 agent 并开启 `TRAFFIC_ACCOUNTING=1`。窗口期不记用量；顺序颠倒（新 agent + 旧 admin）时用量上报会被旧 admin 忽略，无数据但无故障。

### 审计日志

面板侧边栏「📜 审计日志」记录所有配额相关的管理动作，字段：时间 / 事件 / IP / 操作者 / 详情。

| 事件 | 含义 |
|------|------|
| `quota_ban` | 流量超限，系统自动封禁 |
| `quota_auto_unban` | 周期滚动/配额调整后自动解禁 |
| `quota_manual_unban` | 管理员手动解禁（操作者=登录账号） |

默认保留 90 天（`AUDIT_RETENTION_DAYS`），时区敏感的 RFC3339 比较，过期自动清理。

### 临时访客密钥

面向"外来人员临时使用"的场景：给访客签发一把限时密钥，访客在**官方 EasyTier 客户端**里开启「私有模式」，填入与本网络相同的网络名称和这把密钥，节点地址填 admin 公网地址即可接入，不用改动客户端。

#### 使用方式

登录 Admin UI，侧边栏「🔑 临时访客密钥」→「＋ 签发密钥」，填备注、有效时长（留空长期有效），可选填访客虚拟 IP（自动加入白名单，主机名不绑定）。签发后弹窗展示密钥，点击复制发给访客。

**允许接入的 agent**：默认「全部 agent」。取消后可勾选具体 agent，只有勾选的 agent 会拿到这把密钥；其它 agent 不下发，访客连不上它们。已签发的密钥可点「改范围」调整，不用重新签发，agent 下次同步（约 30 秒）后生效。

#### 访客能访问谁

| 目标 | 能否访问 | 原因 |
|------|----------|------|
| admin | 能 | admin 是入口，持有全部有效密钥 |
| 范围内的 agent | 能 | agent 经加密通道同步到这把密钥 |
| 范围外的 agent | 不能 | agent 没有这把密钥：直连握手被拒，中转包解不开 |
| 普通成员设备 | 不能 | 官方客户端只认通用密钥，且数据加密密钥对不上 |
| 同一密钥的另一台访客设备 | 能 | 两台设备密钥相同，握手身份一致、加密密钥一致 |

访客设备之间要互通，必须用**同一把**密钥（同一台设备换虚拟 IP 也一样）。

#### 工作原理

1. **签发**：`network_secrets` 表新增一行（密钥、过期时间、`allowed_agents` 范围），若填了虚拟 IP 则同步写入白名单并关联该密钥
2. **admin 自身**：`entrypoint.sh` 每 30 秒把全部有效（未过期、未吊销）密钥导出到 `EXTRA_SECRETS_FILE`，core 据此接受访客身份并用访客密钥加解密
3. **agent 同步**：sync-daemon 每 30 秒向 `/api/v1/agent/secrets` 拉取密钥集（请求体经 HMAC 签名、响应经 AES-GCM 加密），请求体带本机虚拟 IP，admin 只返回范围为空（全部 agent）或包含该 IP 的密钥；agent 写入本地 `EXTRA_SECRETS_FILE`，core 每 2 秒重读
4. **过期 / 吊销**：导出与下发都过滤掉过期、已吊销的密钥；core 每 30 秒复核已连接对端的身份，失效的连接被关闭（访客一分钟内断开）
5. **范围收窄**：agent 不再拿到某把密钥后，core 重建密钥表，该访客发来的包解密失败被丢弃、反向也发不出；若此前有直连，复核时一并关闭

#### 注意事项

- **agent 需升级到支持范围同步的版本**（sync-daemon 会上报 `AGENT_VIRTUAL_IP`）。旧版 agent 的请求不带身份，admin 只下发「全部 agent」范围的密钥，勾选了具体 agent 的密钥它拿不到，访客连不上它。agent 启动日志会打印 `agent virtual ip: x.x.x.x`，没有则检查 `core.toml` 的 `ipv4` 或显式设置 `AGENT_VIRTUAL_IP`
- 范围内的 agent 必须已在「agent 管理」登记，才能在签发弹窗里勾选；范围里出现「未登记」标记的 IP 表示该 agent 后来被删除，保存前请确认是否保留
- 访客路由表里仍能看到范围外 agent 的 IP（路由全网广播），只是连不上；agent 日志里的 `decrypt failed` 属正常现象
- 白名单按 IP 放行，与密钥范围是两套独立机制：访客虚拟 IP 仍在全网白名单里，范围只决定哪些 agent 持有密钥
- 面板「客户端配置」只为签发时自动加入白名单的 IP 生成带访客密钥的配置；手动添加的 IP 生成的是通用密钥配置，需要手动替换
- 访客与 agent 之间的流量计入用量、受配额限制；访客设备之间互通的流量不计入、不受配额限制

### 环境变量

| 变量 | 默认值 | 说明 |
|------|--------|------|
| `IP_WHITELIST_FILE` | `/tmp/ip_whitelist.json` | IP 白名单文件路径 |
| `BLOCKED_PEERS_FILE` | `/tmp/blocked_peers.json` | 被阻止 peer 持久化文件路径 |
| `IP_HOSTNAME_AUTO_FILE` | `/tmp/ip_hostname_auto.json` | 主机名自动绑定文件路径 |
| `ET_ADMIN_PASSWORD` | — | Admin 管理员密码（**强烈建议设置**） |
| `ET_ADMIN_SECRET` | `change-me-to-a-random-string` | JWT 签名密钥（建议修改） |
| `TRAFFIC_REPORT_SECRET` | 默认同 `ET_ADMIN_SECRET` | 流量上报 / agent 密钥同步的 HMAC 签名密钥，agent 端需设为相同值 |
| `CLIENT_PEER_URI` | （建议设置） | 面板「客户端配置」生成的官方客户端导入配置所用的节点地址（host 取自此值），如 `udp://your-public-host:11010` |
| `TRAFFIC_RETENTION_DAYS` | `180` | 小时粒度流量用量行的保留天数 |
| `AUDIT_RETENTION_DAYS` | `90` | 审计日志保留天数 |

> **host 网络 admin 容器务必在 core.toml 显式设置 `hostname`，且与白名单中该 IP 的主机名绑定一致**。否则容器继承宿主机名，白名单主机名校验会把 admin 自己判定为不匹配而互相拉黑（曾导致生产互锁事故）。

> **强烈建议所有节点开启 `private_mode = true`**。EasyTier 的 foreign network 特性默认（`relay_network_whitelist = "*"`）允许任何陌生网络名+密钥的节点把你的公网监听当免费中继，白白消耗带宽且不进任何统计；`private_mode` 对不同网络名的握手直接拒绝，自有网络不受影响。

## Agent 节点部署

### 用途

对于"半中心化"部署：在关键内网服务器上部署 agent 容器，由 admin 统一管控 IP 白名单。即使该服务器或其他设备有公网 IP，也只允许 admin 授权的设备访问。

### 与 admin 的关系

- admin 部署在云端（或公网可达的服务器），运行 `easytier-web`
- agent 部署在内网关键服务器上，运行 `easytier-core` + `easytier-whitelist-sync`
- agent 从 admin 拉取白名单，本地阻断白名单外的设备

### 虚拟 IP 命名约定（.1 后缀）

**admin 必须使用 `.1` 后缀**，agent 使用其他后缀：

| 角色 | 虚拟 IP | 说明 |
|------|---------|------|
| admin | `10.0.10.1/24` | 固定为子网的 `.1` |
| agent #1 | `10.0.10.2/24` | 内网服务器 1 |
| agent #2 | `10.0.10.3/24` | 内网服务器 2 |
| 普通客户端 | `10.0.10.x` | 其他设备 |

agent 启动时会从自己的 `core.toml` 读取 `ipv4` 字段（如 `10.0.10.2/24`），自动取前三段（`10.0.10`）拼上 `.1` → 得到 admin 的默认 IP（`10.0.10.1`），写入默认白名单。

### agent 端 core.toml 示例

```toml
ipv4 = "10.0.10.2/24"
listeners = [
    "tcp://0.0.0.0:11010",
    "udp://0.0.0.0:11010",
]

[network_identity]
network_name = "your-network-name"       # ← 占位符，必须与 admin 端一致
network_secret = "change-me-to-a-random-string"  # ← 占位符，必须与 admin 端一致

[[peer]]
uri = "tcp://<admin公网IP>:11010"

[[peer]]
uri = "udp://<admin公网IP>:11010"

[flags]
private_mode = true
```

字段说明：
- `ipv4`：agent 自己的虚拟 IP，**必须与 admin 同子网**，且不能是 `.1`
- `[[peer]]`：admin 的公网/内网 IP + easytier 端口（官方默认 11010）
- `network_name` / `network_secret`：必须与 admin 端完全一致

### 白名单同步机制

```
1. 读取 core.toml 的 ipv4 → 自动配置 admin 默认 IP（.1 后缀）
2. 写入 /data/ip_whitelist.json 作为预置白名单
3. 启动 whitelist-sync-daemon（向 admin 拉取真实白名单）
4. 启动 easytier-core
5. core 每 30s 检测白名单 + 阻断非白名单设备
6. sync-daemon 每 30s 拉取 admin 白名单覆盖本地文件
```

**admin 失联时的行为**：
- sync-daemon 检测到 admin 不可达 → **不修改本地白名单文件**
- core 继续使用最后一次同步成功的白名单
- 安全性不降低（不会因为 admin 失联而放行新设备）

### 启动流程

agent 完整启动流程：

1. 入口脚本读取 `core.toml` 的 `ipv4`，自动推算 admin IP（`.1` 后缀）
2. 若 `/data/ip_whitelist.json` 不存在，写入默认白名单（仅含 admin IP）
3. 启动 `whitelist-sync-daemon` 后台进程
4. 启动 `easytier-core`
5. core 建立与 admin 的 P2P 连接
6. sync-daemon 定时从 admin 拉取白名单，覆盖本地文件

### 环境变量

| 变量 | 默认值 | 说明 |
|------|--------|------|
| `WHITELIST_SYNC_URL` | （必填）| admin 虚拟 IP **（非公网 IP）**，如 `http://10.0.10.1:11211/api/v1/public/whitelist.json` |
| `IP_WHITELIST_FILE` | `/data/ip_whitelist.json` | 本地白名单文件路径 |
| `WHITELIST_SYNC_INTERVAL` | `30` | 拉取间隔（秒）|
| `WHITELIST_DEFAULT_IPS` | 自动检测 | 预置白名单的 IP 列表（逗号分隔），默认从 core.toml 自动配置 admin 的 `.1` 后缀 |
| `CORE_CONFIG` | `/etc/easytier/core.toml` | core 配置文件路径 |
| `RUST_LOG` | `easytier=error` | tracing 日志级别，只输出 ERROR；Format 2 日志（`[uuid] message`）不受此影响 |
| `ADMIN_API_URL` | （需配置） | admin 管理面板地址，如 `http://10.0.10.1:11211`，用于上报流量用量数据；**缺省时该 agent 的流量统计为盲区** |
| `TRAFFIC_ACCOUNTING` | `0` | 设为 `1` 时开启按 IP 的上下行流量记账（agent 部署的 `docker-compose.agent.yml` 已默认设置）；关闭时行为与旧版一致 |
| `TRAFFIC_REPORT_SECRET` | `easytier-admin-secret-change-me` | 流量上报 HMAC 签名密钥，需与 admin 端一致 |
| `SECRETS_SYNC_URL` | （可选） | 访客密钥集同步地址，如 `http://10.0.10.1:11211/api/v1/agent/secrets`，配合 `AGENT_SYNC_SECRET` 使用 |
| `AGENT_SYNC_SECRET` | 缺省回落 `TRAFFIC_REPORT_SECRET` | agent 密钥同步 HMAC 签名 + AES-GCM 加密密钥的派生种子，需与 admin 端 `TRAFFIC_REPORT_SECRET` 一致 |
| `AGENT_VIRTUAL_IP` | 自动探测 | 本机虚拟 IP，入口脚本默认从 `core.toml` 的 `ipv4` 读取并导出给 sync-daemon；sync-daemon 把它放进签名请求体，admin 据此只下发范围包含本机的访客密钥。探测不到时 admin 只下发「全部 agent」范围的密钥 |

### 构建与启动

```bash
# 1. 构建 agent 镜像
docker build -t easytier-agent:2.4.5 -f agent.Dockerfile .

# 2. 准备 core.toml（见上节示例）

# 3. 启动 agent 容器
docker run -d \
  --name easytier-agent \
  --restart unless-stopped \
  --network host \
  --privileged \
  -v $(pwd)/core.toml:/etc/easytier/core.toml \
  -v $(pwd)/data:/data \
  -e WHITELIST_SYNC_URL=http://<admin-virtual ip>:11211/api/v1/public/whitelist.json \
  -e WHITELIST_SYNC_INTERVAL=30 \
  easytier-agent:2.4.5

# 4. 验证
docker logs -f easytier-agent
# 应看到：
#   [agent] auto-detected admin IP from core.toml: 10.0.10.1 (agent=10.0.10.2)
#   [agent] initializing default whitelist (kills chicken-and-egg)
#   [agent] default whitelist: [{"ip":"10.0.10.1","hostname":null}]
#   whitelist-sync-daemon starting: ...
#   Whitelist synced: N entries
```

### 重新生成默认白名单

如果需要重新触发默认白名单逻辑（例如网络重命名），删除数据卷：

```bash
docker stop easytier-agent
docker rm easytier-agent
docker volume rm easytier-agent-data
# 然后重新 docker run
```

## 兼容性与版本

本镜像内置的 `easytier-core` 与 `easytier-web` 与官方版本保持一致，仅以下文件有定制修改：

- `easytier-web/admin-frontend/index.html` — 自定义管理 UI（IP 白名单、设备管理、时间本地化）
- `Dockerfile` — 增加了 `tzdata` 和 `ENV TZ=Asia/Shanghai` 配置

实测兼容的官方客户端版本（包括Windows amdx64、Linux amdx64，Mac M系列）：

| 客户端版本 | 状态 |
|-----------|------|
| 2.3.2     | 正常 |
| 2.4.5     | 正常 |

## 构建镜像

本镜像采用 Docker 多阶段构建：

1. **Builder 阶段**：Rust 1.89 编译 `easytier-core` 和 `easytier-web`；pnpm 编译前端（`frontend-lib` + `frontend`）；`rust_embed` 将 `admin-frontend/index.html` 嵌入二进制
2. **Runtime 阶段**：`debian:bookworm-slim` 基础镜像，安装运行时依赖，复制编译产物

构建命令：

```bash
docker build --platform linux/amd64 -t easytier-admin:2.4.5 .
```

首次构建需要下载 Rust crate 依赖并完整编译，耗时约 10–30 分钟（视网络和机器性能而定）。后续构建会利用 Docker 层缓存，仅重新编译变更部分。

## 一键脚本

仓库根目录提供 `build-and-run.sh`（Linux amd64），支持一键构建并启动容器：

```bash
./build-and-run.sh                                                      # 默认参数
./build-and-run.sh --tag 2.4.5 --password your-password --container my-easytier
```

所有可调参数：

| 参数 | 说明 | 默认值 |
|------|------|--------|
| `--image` | 镜像名称 | `easytier-admin` |
| `--tag` | 镜像标签 | `2.4.5` |
| `--container` | 容器名称 | `easytier-admin` |
| `--password` | Admin 密码 | `changeme-please` |
| `--web-port` | Admin UI 端口（仅显示用） | `11211` |
| `--vpn-port` | 监听端口（仅显示用） | `11010` |
| `--no-cache` | 不使用 Docker 构建缓存 | 关闭 |

## 目录结构

```
.
├── Dockerfile              # 多阶段构建文件
├── agent.Dockerfile       # agent 节点镜像（半中心化部署）
├── entrypoint.sh           # 容器入口脚本
├── build-and-run.sh        # 一键构建运行脚本
├── README.md               # 本文档
├── .gitignore
├── LICENSE                 # 上游 LGPL-3.0 许可证
├── Cargo.toml              # Rust workspace 根配置
├── Cargo.lock
├── pnpm-workspace.yaml     # pnpm monorepo 配置
├── pnpm-lock.yaml
├── easytier/               # easytier-core 源码
│   ├── Cargo.toml
│   └── src/
├── easytier-rpc-build/     # protobuf RPC 编译辅助
│   ├── Cargo.toml
│   └── src/
├── easytier-web/           # 管理后台源码
│   ├── Cargo.toml
│   ├── src/                # Rust 后端（REST API、IP 白名单、SQLite）
│   ├── admin-frontend/     # 自定义管理 UI（HTML+JS，被 rust_embed 嵌入二进制）
│   ├── frontend/           # 官方 Web 前端（Vue+TS，编译后作为依赖）
│   └── frontend-lib/       # 前端组件库
├── vendor/                 # 离线构建的 vendored Rust 依赖
└── .cargo/                 # Cargo 构建配置
```

## 常见问题（FAQ）

**Q: Admin 默认账号是什么？**
A: 用户名 `admin`，密码由 `ET_ADMIN_PASSWORD` 环境变量设置。首次启动后通过 Admin UI 注册。

**Q: 忘记密码怎么办？**
A: 删除 `/data/et.db` 文件后重启容器，系统会重新初始化（**注意：会丢失所有 IP 白名单和设备数据**）。

**Q: 容器内时区是什么？**
A: 已设为 `Asia/Shanghai`，Admin UI 中所有时间显示为北京时间（UTC+8）。

**Q: 如何升级 easytier-core 版本？**
A: 更新 `easytier/Cargo.toml` 中的版本号，然后重新构建镜像。

**Q: 为什么需要 `--privileged`？**
A: `easytier-core` 需要创建 TUN 网络设备。

**Q: agent 无法同步白名单怎么办？**
A: 检查 `WHITELIST_SYNC_URL` 是否正确、admin 是否可达。admin 失联时 agent 会使用最后一次同步的白名单，不会放行新设备。

**Q: 日志中反复出现 `[BIND_DEBUG] auto-bound hostname` 是什么意思？**
A: 该调试打印已从代码中移除，自动绑定行为本身不变（某白名单条目的 hostname 为空时，核心仍会自动将当前连接设备的主机名绑定到该 IP）。排查自动绑定问题时，看 `info` 级别日志中的白名单执法日志（绑定/拦截事件）即可，自动绑定路径本身没有更详细级别的日志。

**Q: 为什么日志里看不到直连重试、打洞、OSPF 会话重置类消息了？**
A: 这些消息（如 `udp connect`、`hole punching task`、`session id mismatch`、`stop ospf sync session`、`sync_route_info failed`）中的传输错误/超时分支已降为 `debug` 级别（协议层拒绝分支仍为 `error`），重试与会话重建行为本身不变，默认日志级别下不再输出；排查连接问题时可将 `RUST_LOG` 调到 `debug` 级别查看。

## 已修复的 Bug

1. **空白名单放行所有连接**：当白名单文件为空时，原本会跳过所有拦截检查。现已修复为空白名单=阻止所有连接。

2. **blocked_peers 内存状态未持久化**：被阻止的 peer 列表仅存储在内存中，容器重启后丢失。现已持久化到磁盘文件，重启后保留阻止状态。

3. **白名单文件非原子写入**：`sqlite3 ... > file` 写入时会先截断文件，造成竞态条件。现已改为 `> file.tmp && mv file.tmp file` 原子写入。

4. **自动绑定追踪去重阻止重新绑定**：入口脚本中的追踪文件 `/tmp/auto_bound_pairs.json` 永久记录已处理的 (ip, hostname) 对，导致 admin 解绑后无法重新绑定。现已移除追踪去重逻辑。

5. **自动绑定文件持久化导致离线设备重新绑定**：自动绑定文件 `/tmp/ip_hostname_auto.json` 未及时清理，导致已断开连接的设备被反复绑定。现已改为处理后立即删除文件，由核心根据设备在线状态决定是否重建。

6. **先封禁后跳过连接清理导致存活连接残留**：当事件驱动任务先封禁 peer 后，定时任务因检测到 peer 已 blocked 而跳过关闭连接的操作，导致已建立的 UDP 隧道残留，非白名单设备仍能访问其他节点。现已修复为无论 peer 是否已标记 blocked，始终尝试关闭所有剩余连接。
7. **admin 自身 IP 静默插入失败**：`entrypoint.sh` 的 `INSERT OR IGNORE` 缺少 NOT NULL 字段 `created_by`/`created_at`，导致 admin 自身 IP 无法写入白名单。agent 每 30 秒发现 admin IP 无 hostname，反复触发 `[BIND_DEBUG] auto-bound hostname` 日志。现已补全字段。
8. **close_peer_conn 使用默认连接 ID 导致关闭静默失败**：peer 有多连接时 `default_conn_id` 被后台任务清零为全零，`close_peer_conn(零ID)` 静默跳过。现已改用 `close_peer` 直接移除整个 peer。
9. **admin 容器重启重复插入自身 IP 到白名单**：`ip_whitelist` 表主键是自增 `id`（非 `ip`），`INSERT OR IGNORE` 只在主键冲突时跳过，每次重启都插入新行。修复：INSERT 前先 SELECT 检查 IP 是否已存在，已存在则跳过 INSERT。

10. **agent 镜像 EXPOSE 22020 死声明误导多容器端口显示**：`agent.Dockerfile` 声明了 `EXPOSE 22020`，但 agent 容器仅运行 `easytier-core`（监听 `core.toml` 配置的端口，如 22022 / 11010 / 21010），22020 从未被任何进程监听。配合 `--network host` 模式，`docker ps` 会照搬镜像元数据，使每个 agent 容器都显示 22020，造成「多 agent 容器端口冲突」的误导。修复：从 `agent.Dockerfile` 移除 `EXPOSE 22020`。注：admin 镜像（`Dockerfile`）保留 `EXPOSE 11211 22020`，因其 `easytier-admin` 进程确实在 22020 上监听 config-server tunnel 连接。

11. **解密失败日志刷屏**：未授权访客经中继发来的每个数据包都解密失败并逐包打 ERROR，导致日志大量刷屏（如单机单日 40 万行级别）。现改为：每轮失败最多打 2 条 WARN（首条告警与断开时各 1 条，含 peer ID 与路由 IPv4），其余失败静默丢弃。标记断开需同一轮内失败 ≥20 次且时间跨度 ≥10s（避免容器启动时的短暂突发误判）；标记后中继路径在数据面直接丢包、直连则被关闭；标记后静默 10 分钟再次失败才开启新一轮（重新告警）；断开满 5 分钟后复核放行，若失败仍在持续会再次进入新一轮（重新告警与断开）；访客密钥范围变化（版本号变化）时立即清空全部标记恢复通信。三档日志消息均含 `decrypt failed` 字样，便于运维 grep 统计。

## 许可与致谢
本项目基于 [EasyTier](https://github.com/EasyTier/EasyTier) 进行二次开发，遵循上游 [LGPL-3.0](LICENSE) 许可证。

感谢 EasyTier 开源社区提供的优秀组网方案。
