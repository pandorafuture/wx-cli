---
name: wx-cli
description: Use when the user asks about their WeChat messages, contacts, conversations, chat history, or needs to decrypt/search WeChat data. Provides structured CLI commands for querying encrypted WeChat macOS databases.
---

# wx-cli — WeChat 数据查询工具

## Overview

`wx-cli` 解密并查询 WeChat macOS 加密数据库。零参数即可运行——自动检测账号、密钥和数据目录。

**核心原则：** 用 `--format json` 获取结构化数据供分析；用默认 text 格式展示给用户。

## When to Use

- 用户问"最近跟谁聊了什么"、"某人发过什么消息"
- 用户要搜索聊天记录中的关键词
- 用户要查看联系人信息
- 用户要解密数据库或图片
- 用户提到 WeChat / 微信相关数据需求

## Quick Reference

| 需求 | 命令 |
|------|------|
| 当前状态 | `wx-cli status` |
| **密钥提取（推荐）** | `wx-cli key extract` |
| 手动设置数据库密钥 | `wx-cli key set <account_id> <hex_key>` |
| 手动设置图片密钥 | `wx-cli key set-image <account_id> <image_key>` |
| 已存密钥列表 | `wx-cli key list` |
| 解密数据库 | `wx-cli decrypt` |
| 增量解密 | `wx-cli decrypt --incremental` |
| 解密图片（自动推导密钥）| `wx-cli decode-image <路径> -d <data_dir>` |
| 解密图片（手动 V2 key）| `wx-cli media decrypt-dat <路径> --v2-key <key>` |
| 解密图片（KeyStore）| `wx-cli decode-image <路径> --account <account_id>` |
| 提取语音 | `wx-cli media extract-voice --media-dir <dir> <svr_id>` |
| 提取语音（原始 SILK）| `wx-cli media extract-voice --media-dir <dir> <svr_id> --raw` |
| 解密视频号视频 | `wx-cli media decrypt-video <文件> --seed <seed>` |
| 查询 hardlink 路径 | `wx-cli media resolve-path --db <hardlink.db> <key>` |
| 检查 DB 文件 | `wx-cli info <db_file>` |
| 版本信息 | `wx-cli --version` |
| 最近会话列表 | `wx-cli sessions` |
| **预览所有会话的最近消息（默认 24 小时）** | `wx-cli timeline` |
| 最近 2 小时的私聊消息 | `wx-cli timeline --since 2h --chat-type private` |
| 查看系统路径 | `wx-cli paths` |
| 查看系统路径（JSON） | `wx-cli paths --json` |
| 忽略隐藏配置查看完整会话列表 | `wx-cli sessions --show-hidden` |
| 搜索联系人 | `wx-cli contacts --search <关键词>` |
| 忽略隐藏配置搜索联系人 | `wx-cli contacts --search <关键词> --show-hidden` |
| 查某人的消息 | `wx-cli query <联系人名/账号ID>` |
| 忽略隐藏配置查看消息 | `wx-cli query <联系人> --show-hidden` |
| 定位某条消息上下文 | `wx-cli query <联系人> --around-sort-seq <seq> --context 10` |
| 按 server_id 定位上下文 | `wx-cli query <联系人> --around-server-id <id> --context 10` |
| 增量拉取新消息 | `wx-cli query <联系人> --after-sort-seq <seq> --limit 20` |
| 全局搜索关键词 | `wx-cli search <关键词>` |
| 只搜最近 30 天的群聊 | `wx-cli search <关键词> --since 30d --chat-type group` |
| 只搜某个会话 / 某个发送人 | `wx-cli search <关键词> --in <联系人或群> --from <发送人>` |
| 只搜自己发出的消息 | `wx-cli search <关键词> --from-me` |
| 关键词在哪些会话各出现几次 | `wx-cli search <关键词> --count-by talker` |
| 按时间范围查消息 | `wx-cli query <联系人> --since 7d --until 2026-12-01` |
| **导出会话（TXT，默认并行）** | `wx-cli export <联系人> -o <目录> --all` |
| **导出会话（JSON，默认并行）** | `wx-cli export <联系人> -o <目录> --all --format json` |
| 忽略隐藏配置导出会话 | `wx-cli export <联系人> -o <目录> --all --show-hidden` |
| 导出（无媒体） | `wx-cli export <联系人> -o <目录> --all --no-media` |
| **导出朋友圈 HTML 备份** | `wx-cli moments export -o <目录>` |
| 只导出自己的朋友圈 | `wx-cli moments export --me-only -o <目录>` |
| **启动 HTTP API** | `wx-cli server run` |
| 查看 HTTP 服务状态 | `wx-cli server status` |
| 停止 HTTP 服务 | `wx-cli server stop` |
| 重启 HTTP 服务 | `wx-cli server restart` |
| HTTP API（远程） | `wx-cli server run --host 0.0.0.0 --token <secret>` |
| 实时监听会话变化 | `wx-cli watch` |
| 实时监听（忽略隐藏配置） | `wx-cli watch --show-hidden` |
| 实时监听（轮询） | `wx-cli watch --poll --poll-ms 3000` |
| 实时监听（文件事件模式） | `wx-cli watch --fsnotify` |
| 前置条件检查 | `wx-cli doctor` |
| 前置条件检查 + 修复建议 | `wx-cli doctor --fix` |

## 前置条件

密钥提取**需要 SIP 禁用**，通常不需要 sudo。SIP enabled 时 `task_for_pid` 被内核拒绝（kern_return=5），即使 root 也不行。检查 SIP 状态：`csrutil status`。禁用需在 Recovery Mode 执行 `csrutil disable`。

## 常用工作流

### 0. 首次使用：提取密钥并解密

WeChat 数据库是加密的，查询前必须先有密钥。**需要 SIP 禁用**（SIP enabled 时 `task_for_pid` 被内核拒绝）：

```bash
# LLDB hook 提取密钥 — 会重启 WeChat，需要 LLDB + python3，通常不需要 sudo
wx-cli key extract --timeout 120
```

`key extract` 拿到的是完整数据库密钥，**覆盖所有数据库**。后续多数查询可直接读取加密数据库，无需先执行 `decrypt`。

提取后验证：

```bash
# 查看已存密钥（`raw=yes` 表示已保存完整数据库密钥）
wx-cli key list

# 有完整数据库密钥时：query/sessions/search/contacts/server run/watch 可直接读取加密数据库，无需先 decrypt

# 如需明文导出
wx-cli decrypt
wx-cli decrypt --incremental
```

手动设置密钥：

```bash
wx-cli key set <account_id> 0123456789abcdef...       # 数据库密钥（32 字节 hex）
wx-cli key set-image <account_id> abcdefghijklmnop     # 图片 AES 密钥（V2 格式）
```

**密钥类型说明：**

| 密钥 | 用途 | 提取方式 | 覆盖范围 |
|------|------|---------|---------|
| 完整数据库密钥（`raw_key`） | 解密 SQLite 数据库 | `key extract`（LLDB hook） | 所有 DB |
| Image key（16 bytes） | 解密 V2 格式 .dat 图片 | `decode-image -d <data_dir>` 自动推导 | — |

### 1. 查看最近聊天

```bash
wx-cli sessions --limit 10
# 返回按时间倒序的会话列表，含联系人显示名和最后一条消息摘要
```

### 2. 查找某人并读消息

```bash
# 先搜联系人（支持昵称、备注、wxid、微信号、手机号等模糊匹配）
wx-cli contacts --search 张三

# 用搜到的名字或 wxid 查消息
wx-cli query 张三 --limit 20

# 用 JSON 获取结构化数据
wx-cli query 张三 --format json --limit 50
```

### 2a. 联系人隐藏规则

配置文件：`~/Library/Application Support/wx-cli/config/settings.toml`

```toml
[accounts."<account_id>"]
ignore_contacts = ["wxid_hidden_contact"]
ignore_tags = ["同事"]
```

- `query` / `sessions` / `contacts` / `timeline` / `export` / `watch` 支持 `--show-hidden` 忽略隐藏配置
- `search` 当前**不会自动应用隐藏配置**
- **隐私优先：** 当输出里出现 `[消息已隐藏]`，除非用户明确要求，agent 不应主动追加 `--show-hidden`

### 3. 全局搜索关键词

```bash
wx-cli search 周末 --limit 20
# 优先查询 WeChat 自带的全文索引库，搜索通常在亚秒级完成

wx-cli search ultra --since 30d --chat-type group   # 最近 30 天、只搜群聊
wx-cli search kyc --in 产品群 --from 张三            # 限定会话和发送人
wx-cli search 合同 --from-me --order asc            # 只看自己发的，时间正序
wx-cli search kyc --since 7d --count-by talker      # 各会话命中数，先看分布再细查
```

**过滤参数（都在索引查询里完成，`paging.total` 是过滤后的总数）：**

| 参数 | 说明 |
|------|------|
| `--since` / `--until` | 时间范围，写法见下方「时间参数」 |
| `--in <联系人或群>` | 只搜这个会话；解析方式与 `query <联系人>` 一致（名字、备注、wxid、群 ID），可重复 |
| `--from <发送人>` | 只看这个人发的消息，可重复 |
| `--from-me` | 只看自己发出的消息（不能与 `--from` 同用） |
| `--chat-type private\|group` | 只搜私聊或只搜群聊 |
| `--order asc\|desc` | 按时间排序，默认 `desc`（最新在前） |
| `--count-by talker` | 不返回消息，改为返回每个会话的命中数和最近一次命中时间，按命中数从多到少排 |

`--count-by talker` 时 `--limit/--offset` 翻的是会话，JSON 结构为：

```json
{
  "items": [
    { "talker": "123@chatroom", "talker_display_name": "产品群（123@chatroom）",
      "chat_type": "group", "hits": 12, "last_create_time": 1790000000 }
  ],
  "paging": { "limit": 20, "offset": 0, "returned": 1, "has_more": false, "total": 1 },
  "stats": { "scanned": 0, "skipped": 0, "elapsed_ms": 20 },
  "total_hits": 12
}
```

`paging.total` 是命中的会话数，`total_hits` 是命中的消息总数。

**推荐用法：** 关键词命中很多时，先 `--count-by talker` 看分布，再用 `--in <会话>` 加 `--since` 缩小范围读具体消息；需要上下文时用命中结果的 `sort_seq` 调 `query <会话> --around-sort-seq <seq>`。

**搜索语义：**
- 中文按字拆分；英文支持 Porter stemming
- 多词搜索为 AND 逻辑
- `stats.scanned=0` 表示走微信内置全文索引；`stats.scanned>0` 表示退回到全量扫描（两条路径的过滤行为一致）

### 3a. 预览所有会话的最近消息（timeline）

```bash
wx-cli timeline                                     # 最近 24 小时，所有会话，最新在前
wx-cli timeline --since 2h --chat-type private      # 最近 2 小时的私聊
wx-cli timeline --since 2026-12-01 --until 2026-12-01 --order asc   # 某一天，按时间正序
wx-cli timeline --since 7d --type image --limit 100 --format json
```

一次调用跨全部会话按时间读取消息，不需要先 `sessions` 再逐个 `query`。

| 参数 | 说明 |
|------|------|
| `--since` / `--until` | 时间范围；默认 `--until` 为现在，`--since` 为 `--until` 之前 24 小时 |
| `--chat-type private\|group` | 只看私聊或只看群聊 |
| `--type` | 消息类型：text/image/voice/video/emoji/app/system/revoke 或数字 |
| `--order asc\|desc` | 默认 `desc`（最新在前） |
| `--limit` / `--offset` | 分页，默认 50 条；`paging.has_more` 为 true 时继续翻页 |
| `--show-hidden` | 忽略隐藏配置（默认遵守隐藏规则，同 `query`） |

文本输出每行一条：私聊为 `时间  [会话] << 内容`（`<<` 收到，`>>` 自己发出），群聊为 `时间  [群「群名」] 发送人: 内容`。

### 4. 按条件过滤消息

```bash
wx-cli query 张三 --type text           # 按类型：text/image/voice/video/emoji/app/system/revoke
wx-cli query 张三 --since 7d            # 最近 7 天
wx-cli query 张三 --since 2026-12-01 --until 2026-12-01T18:00   # 本机时区的日期/时间
wx-cli query 张三 --since 1772600000 --until 1772700000         # Unix 秒
```

**时间参数（`query`、`search`、`timeline`、`export` 的 `--since/--until` 通用）：**

| 写法 | 例子 | 含义 |
|------|------|------|
| Unix 秒 | `1772600000` | 原有写法，继续可用 |
| 相对时间 | `90m`、`12h`、`30d`、`2w`（另有 `s`） | 从现在往前推 |
| 关键字 | `now`、`today`、`yesterday` | |
| 日期 | `2026-12-01` | 本机时区；用在 `--since` 是当天 00:00:00，用在 `--until` 是当天 23:59:59 |
| 日期时间 | `2026-12-01T08:00`、`2026-12-01 08:00:30` | 本机时区 |
| 带时区 | `2026-12-01T08:00:00+08:00` | RFC 3339 |

写错会直接报错并列出可用写法，不会被悄悄忽略。

### 4b. 锚点上下文查询

```bash
wx-cli query 张三 --around-sort-seq 1773421188000 --context 10    # 按 sort_seq 定位前后 10 条
wx-cli query 张三 --around-server-id 5455993825313690274 --context 10  # 按 server_id 定位
wx-cli query 张三 --after-sort-seq 1773421188000 --limit 20       # 增量拉取新消息
```

**行为规则：**
- 锚点查询始终按升序返回，`--order desc` 会被忽略
- `--context` 默认 50，仅对 `around-*` 有效
- `around-*` 参数与 `--since`/`--until`/`--all` 互斥
- `--around-sort-seq`、`--around-server-id`、`--after-sort-seq` 三者互斥

### 5. 群聊查询

```bash
wx-cli query 18819405230@chatroom --limit 10   # 群聊 ID
wx-cli query 周末爬山群                          # 或群名模糊匹配
```

### 6. 导出会话

```bash
wx-cli export 张三 -o /tmp/export/ --all                        # TXT 格式，全部消息
wx-cli export 张三 -o /tmp/export/ --all --format json           # JSON 格式
wx-cli export 张三 -o /tmp/export/ --all --no-media              # 跳过媒体文件
wx-cli export 张三 -o /tmp/export/ --all --show-emoji            # 显示表情细节
```

**排序默认 `asc`**（时间正序），与 `query` 默认 `desc` 相反。

### 6a. 导出朋友圈备份

```bash
wx-cli decrypt                                            # 前提：已解密缓存中存在 sns.db
wx-cli moments export -o /tmp/moments                     # 全部朋友圈 → 可搜索 HTML
wx-cli moments export --me-only -o /tmp/moments           # 只导出自己的
wx-cli moments export --limit 100 -o /tmp/moments         # 限制条数
```

数据源为 wx-cli 解密缓存中的 `db_storage/sns/sns.db`，输出 `moments.js` + `index.html`（自包含静态页，支持全文搜索、作者筛选、仅自己切换；点击卡片展开全文、媒体链接、赞和评论）。作者显示名取 contact.db 的备注/昵称，可用 `--names <json>` 覆盖。

### 7. 图片解密与转码

```bash
# 推荐：-d 自动推导 V2 密钥
wx-cli decode-image input.dat -d <account_data_dir> -o output.png

# 批量目录
wx-cli decode-image /path/to/dat_dir/ -d <account_data_dir> -o /tmp/output/

# 直接传入 V2 AES key
wx-cli media decrypt-dat input.dat --v2-key abcdefghijklmnop -o output.png
```

### 8. 语音提取

```bash
wx-cli media extract-voice --media-dir <dir> <svr_id> -o voice.mp3    # 默认 MP3（需 ffmpeg）
wx-cli media extract-voice --media-dir <dir> <svr_id> --raw -o voice.silk  # 原始 SILK
```

### 8b. Hardlink 路径查询

```bash
wx-cli media resolve-path --db /path/to/hardlink.db <md5_key>                    # 图片
wx-cli media resolve-path --db /path/to/hardlink.db --media-type video <key>     # 视频
wx-cli media resolve-path --db /path/to/hardlink.db --media-type file <key>      # 文件
```

### 9. 视频号视频解密

```bash
wx-cli media decrypt-video encrypted.bin --seed 2105122989 -o video.mp4      # 十进制 seed
wx-cli media decrypt-video encrypted.bin --seed 0x7d844e8d -o video.mp4      # 十六进制 seed
```

### 10. HTTP API 服务

```bash
wx-cli server run                                          # 本地启动（默认 127.0.0.1:9100）
wx-cli server run --host 0.0.0.0 --token mysecret          # 远程访问（必须设 token）
wx-cli server status / stop / restart                      # 管理服务
```

### 10a. CLI 自动复用已运行的 server

`sessions`、`contacts`、`query`、`search`、`timeline` 默认会先尝试连接本机 `http://127.0.0.1:9100`，如果 server 可用就走 HTTP，否则回退到本地直查。

`search` 的过滤参数和 `timeline --chat-type` 需要 server 支持（`/api/v1/health` 的 `capabilities` 含 `search_filters` / `timeline_filters`）。连到不支持的旧版 server 时，CLI 会在 stderr 提示并改走本地直查，不会返回未过滤的结果；加了 `--server-only` 则直接报错。重启 server 到当前版本即可恢复走 HTTP。

| 参数 | 说明 |
|------|------|
| `--server-url <url>` | 覆盖默认地址 |
| `--server-token <token>` | Bearer token |
| `--server-only` | 只走远程，不回退 |
| `--no-server` | 强制本地查询 |

### 10b. REST 端点（只读）

| 端点 | 说明 | 关键参数 |
|------|------|---------|
| `GET /api/v1/health` | 健康探测（返回 `capabilities`） | 无 |
| `GET /api/v1/sessions` | 会话列表 | `limit`, `offset`, `order`, `show_hidden` |
| `GET /api/v1/contacts` | 联系人列表 | `limit`, `offset`, `search`, `show_hidden` |
| `GET /api/v1/messages` | 消息查询 | `contact`（必填）, `limit`, `offset`, `since`, `until`, `type`, `order`, `around_sort_seq`, `around_server_id`, `after_sort_seq`, `context`, `show_hidden` |
| `GET /api/v1/timeline` | 跨全部会话按时间批量读取消息 | `since`（默认 `until` 前 24 小时）, `until`（默认现在）, `limit`, `offset`, `type`, `chat_type=private\|group`, `order`, `show_hidden` |
| `GET /api/v1/media` | 媒体内容直出 | `server_id`（必填）, `talker`（必填）, `format=ogg\|mp3`（仅语音） |
| `GET /api/v1/search` | 全文搜索 | `q`（必填）, `limit`, `offset`, `since`, `until`, `in`（可重复）, `from`（可重复）, `from_me=1`, `chat_type=private\|group`, `order=asc\|desc`, `count_by=talker` |
| `GET /api/v1/events` | SSE 事件流 | 无 |

`messages`、`timeline`、`search` 的 `since` / `until` 与 CLI 接受同样的写法（Unix 秒、`30d`、`2026-12-01`、`2026-12-01T08:00`，按 server 本机时区）。`search` 遇到不认识的参数或非法取值返回 `400 {"error": "..."}`，不会静默忽略；`count_by=talker` 的返回结构见「全局搜索关键词」一节。

```bash
curl 'http://127.0.0.1:9100/api/v1/timeline'                                  # 最近 24 小时
curl 'http://127.0.0.1:9100/api/v1/timeline?since=2h&chat_type=private'
curl 'http://127.0.0.1:9100/api/v1/search?q=kyc&since=7d&count_by=talker'
curl -G 'http://127.0.0.1:9100/api/v1/search' --data-urlencode 'q=合同' --data-urlencode 'in=产品群' -d since=30d
```

图片响应会携带 `X-Wechat-Media-Quality: full|thumbnail`。服务会优先返回本机已有的高清/原图文件；若微信只下载过缩略图，则返回 `thumbnail`，调用方不应长期缓存，并可在微信下载原图后重试。

**认证：** 带 `--token` 启动时须携带 `Authorization: Bearer <token>`。`--host` 不是本机地址时 `--token` 必填。

当前 HTTP API 为**只读**，没有 send/reply/webhook 等写接口。

### 11. 实时监听

```bash
wx-cli watch                          # 默认启动
wx-cli watch --poll --poll-ms 5000    # 自定义轮询间隔
wx-cli watch --format json            # JSON 格式（每行一个 JSON 对象）
wx-cli watch --show-hidden            # 忽略隐藏配置
```

### 12. 前置条件检查

```bash
wx-cli doctor           # 列出各项检查结果（SIP、DevToolsSecurity、_developer、lldb、python3）
wx-cli doctor --fix      # 对 FAIL 项输出修复命令
```

## 错误自动恢复

**`error: no key for account <account_id>`**

```bash
wx-cli status                           # 1. 确认 WeChat 状态
wx-cli key extract --timeout 120        # 2. 提取密钥
wx-cli key list                         # 3. 验证密钥
wx-cli sessions                         # 4. 重试查询
```

**`task_for_pid failed (kern_return=5)`** — SIP 启用，需在 Recovery Mode 执行 `csrutil disable`。

**`warning: ffmpeg not found`** — 安装 ffmpeg：`brew install ffmpeg`，或 `FFMPEG_PATH=/path/to/ffmpeg wx-cli ...`

## JSON 输出结构

所有查询命令加 `--format json` 返回统一信封：

```json
{
  "items": [...],
  "paging": { "offset": 0, "limit": 20, "returned": 20, "total": 103, "has_more": true },
  "stats": { "scanned": 103, "skipped": 0, "elapsed_ms": 3 }
}
```

| 命令 | item 关键字段 |
|------|-------------|
| sessions | `username`, `display_name`, `avatar_url?`, `summary`, `sort_timestamp`, `direction?` |
| query | `sort_seq`, `server_id`, `msg_type`, `sender`, `content`, `direction` |
| timeline（命令与 API） | `sort_seq`, `server_id`, `msg_type`, `sender`, `sender_display_name`, `talker`, `talker_display_name`, `create_time`, `direction`, `snippet`；统一按时间跨会话排序 |
| contacts | `user_name`, `alias`, `remark`, `nick_name`, `avatar_url?`, `phone`, `labels` |
| search | `server_id`, `talker`, `talker_display_name`, `sender`, `sender_display_name`, `direction`, `create_time`, `sort_seq`, `snippet`, `hit_type` |
| search `--count-by talker` | `talker`, `talker_display_name`, `chat_type`, `hits`, `last_create_time`；信封另有 `total_hits` |

**易混淆字段：**
- contacts 用 `user_name`（下划线），sessions 用 `username`（无下划线）
- `avatar_url` 优先取微信小头像地址，缺失时回退大头像地址；本地没有记录时不输出
- message 的 `sender` 才是消息级 self/other 判断依据
- `/api/v1/health` 的 `current_account.wxid` 是判断"我发的"的主事实源

**JSON 编程使用：** JSON 走 stdout，诊断信息走 stderr。分离采集才能正确解析：

```bash
OUTPUT=$(wx-cli query 张三 --format json --limit 5)
echo "$OUTPUT" | python3 -c "import sys,json; d=json.load(sys.stdin); print(len(d['items']))"
```

## 分页与排序

```bash
wx-cli query 张三 --format json --limit 10 --offset 0    # 第一页
wx-cli query 张三 --format json --limit 10 --offset 10   # 第二页
wx-cli query 张三 --order asc                             # 时间正序
wx-cli query 张三 --all                                   # 获取全部消息（上限 20,000）
```

## 消息类型标签（type=49 结构化解析）

| 变体 | sub_type | 输出 |
|------|----------|------|
| Link | 4, 5, 7, 92 | `[链接] <标题>` |
| File | 6 | `[文件] <文件名>` |
| MiniProgram | 33, 36 | `[小程序] <名称>` |
| MergedMessages | 19 | `[聊天记录] <标题>` |
| Quote | 57 | `[引用 @发送者: 原文] 回复文本` |
| Transfer | 2000 | `[转账] ¥金额` |
| RedEnvelope | 2001, 2003 | `[红包] <标题>` |
| ChannelVideo | 51, 63 | `[视频号] <标题>` |
| Pat | 62 | `[拍一拍]` |

JSON `content` 字段为 tagged union：外层 key 是变体名，值是结构化字段。

## 文件路径

| 类别 | 路径（macOS） | 用途 |
|------|---------------|------|
| Config | `~/Library/Application Support/wx-cli/config/` | 密钥、设置 |
| Cache | `~/Library/Caches/wx-cli/` | 解密后数据库 |
| State | `~/Library/Application Support/wx-cli/state/` | 服务运行时 |
| Logs | `~/Library/Logs/wx-cli/` | 服务日志 |
| Temp | `$TMPDIR/wx-cli/` | 密钥提取临时文件 |

使用 `wx-cli paths` 查看所有路径。

## 注意事项

- 所有命令自动检测账号和密钥，通常无需 `--account` 或 `--key`
- `query` 支持 wxid、chatroom ID、filehelper，也支持中文名模糊匹配
- `search` 直接查询 WeChat 自带 `message_fts.db`，无需单独建索引
- `search` 当前不会自动应用隐藏配置，也没有 `--show-hidden`；但 `--in` / `--from` 指向被隐藏的联系人时会按「找不到」处理
- `timeline` 默认遵守隐藏配置（隐藏的会话和群内被隐藏的发送人都不出现）
- `--all` 覆盖 `--limit`（当前上限 20,000）；`export --all` 会按批次拉完全部结果
- `--limit 0` 会退回到该命令的默认值
- `server run` 启动后会自动增量刷新解密缓存

## 诊断策略

当查询返回空结果时，**不要反复换参数重试**：

```bash
# 1. 检查 stats.skipped
wx-cli query <contact> --all --format json 2>/dev/null | \
  python3 -c "import json,sys; d=json.load(sys.stdin); print(f'items={len(d[\"items\"])}, skipped={d[\"stats\"][\"skipped\"]}')"

# 2. skipped > 0 → 重新解密
wx-cli decrypt

# 3. items=0 且 skipped=0 → 检查联系人
wx-cli contacts --search <name> --format json
```
