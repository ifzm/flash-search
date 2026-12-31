# mac-everything

macOS 上的 Everything：自建全盘文件名索引（`getattrlistbulk` 并行爬取 + mmap 持久化 + FSEvents 增量），本地回环 HTTP 给 uTools 插件用，菜单栏图标常驻。不依赖 Spotlight / `mdfind`。

设计与可行性分析见 `../docs/mac-everything-analysis.md`（§13–§14 为实测与实现记录）。

## 状态

| 能力 | 状态 |
|---|---|
| 并行爬取（`getattrlistbulk`，目录 fd 随任务传递 + `openat`） | ✅ 2.89M 条 / ~13s（M1 Max，无 FDA，冷索引） |
| 持久化索引（mmap 单文件 199MB） | ✅ 保存 60ms；冷启动到首查 26ms |
| 查询引擎（小写 arena SIMD 扫描 + 打分 + top-k） | ✅ p50 2.4ms；3 字符以上 1.4–3.7ms |
| **FSEvents 增量**（目录级事件 → 幂等 diff → overlay + journal） | ✅ 增/删/改名/整棵子树删除 0.25–0.33s 可见 |
| **重启恢复**（journal 回放 + `last_event_id` 续传） | ✅ 重启后 overlay 恢复、不漏事件 |
| 本地 HTTP API（127.0.0.1 + Bearer token） | ✅ `/search` `/health` `/stats` `/pause` `/resume` |
| uTools 插件（`over` 任意输入匹配、防抖、键盘操作） | ✅ 需在 uTools 开发者工具导入 `plugin/` |
| **菜单栏图标**（Swift/AppKit，无 Dock 图标） | ✅ 状态、暂停/继续、重建、打开数据目录 |
| 登录项常驻（两个 LaunchAgent：daemon + tray） | ✅ `scripts/install.sh` |
| 拼音首字母、内容搜索 | ⏳ 规划中（按分析文档为 v2） |

## 快速开始

```sh
sh scripts/install.sh
```

脚本会：`cargo build --release` → `swiftc` 编译托盘 → 安装 `~/.local/bin/{me,me-tray}` → 写两个 LaunchAgent 并启动。
之后：

1. **完全磁盘访问**：系统设置 → 隐私与安全性 → 完全磁盘访问 → 加入 `~/.local/bin/me`（只能手动；不加也能用，但 `~/Library/Containers`、`Mail` 等被跳过，`/health.unreadable_dirs` 会如实计数）。
2. **uTools**：开发者工具导入 `plugin/` 目录 → 输入任意文字 → 选「全盘搜索」。

## CLI

```
me serve [--port N] [--rebuild] [--root P]...   常驻服务（首次自动建索引；之后 mmap + journal 回放 + FSEvents）
me index [--root P]...                          重建索引（同时清空 journal、记录当前 FSEvents 位置）
me search [--limit N] <query>                   一次性搜索（开发用，每次全量重建）
me bench [root]                                 只测爬取吞吐/内存
me verify <dir>                                 爬取结果与 std::fs 对账（名字/类型/大小/mtime）
me attrs <dir>                                  打印 getattrlistbulk 原始解析结果
me roots                                        打印搜索范围
```

## 查询语法

| 写法 | 含义 |
|---|---|
| `readme` | 名字子串，不区分大小写；空格分隔 = 同时满足 |
| `"foo bar"` | 带空格的短语 |
| `ext:pdf,md` | 扩展名 |
| `in:~/Downloads` | 限定目录（大小写不敏感；`in:~/Downloads ext:pdf` 走子树枚举，0.2ms） |
| `type:file|dir|link` | 类型 |
| `^pre` / `suf$` | 名前缀 / 后缀 |
| `!draft` | 排除 |
| `re:` 正则 | 未实现 |

排序：精确 > 前缀 > 词首 > 子串（同分短名优先）。`total` 为全部匹配条目数（不含被过滤/已删除的）。

## HTTP API

绑定 `127.0.0.1` 随机端口；`{port, token}` 写在 `~/Library/Application Support/mac-everything/endpoint.json`（0600）。所有请求带 `Authorization: Bearer <token>`。

```
GET /search?q=readme&limit=20   → {"took_ms":2.0,"total":21073,"names":396,"hits":[{"name","path","kind","size","mtime"}]}
GET /health                     → {"ok":true,"entries","names","built_at","unreadable_dirs","overlay_entries",
                                    "overlay_names","journal_bytes","paused","rescan_needed","last_event_id","roots"}
GET /stats                      → {"rss_mb","uptime_s","queries","p50_ms","p95_ms"}
GET /pause | /resume            → 暂停/恢复 FSEvents 增量处理
```

## 数据文件（`~/Library/Application Support/mac-everything/`）

| 文件 | 作用 |
|---|---|
| `index.bin` | 基础索引（mmap 只读，199MB / 2.89M 条） |
| `journal.bin` | 增量日志（追加写，16B–22B/条；重启回放） |
| `state.txt` | `last_event_id journal_len`：FSEvents 续传位置 + journal 有效长度 |
| `endpoint.json` | 端口 + token（0600） |
| `rebuild.flag` | 存在则下次启动重建索引（托盘「重建索引」用） |
| `instance.lock` | 单实例 flock |

启动规则：`rebuild.flag` 存在 / 索引不存在 / journal > 32MB → 全量重建；否则 mmap + 回放 journal + 从 `last_event_id` 续接 FSEvents。
`rescan_needed=true` 表示 FSEvents 报事件丢弃（`MustScanSubDirs` 等），需要 `me index` 重建。

## 目录

```
src/sys.rs      getattrlistbulk FFI 与记录解析（4 字节对齐，字段顺序见文件头注释）
src/crawl.rs    并行爬取：任务队列 + 本地 DFS 栈 + 目录 fd 传递 + 局部名字驻留
src/index.rs    索引格式（arena/entries/rank+ids/child CSR/sorted_names）、mmap、LiveIndex（base+overlay）
src/overlay.rs  overlay（新增条目/墓碑/更新）+ journal 编解码
src/watch.rs    FSEvents 回调 → 目录重列 → 幂等 diff → overlay/journal
src/query.rs    查询解析、打分、SIMD arena 扫描、in: 子树枚举、top-k
src/server.rs   HTTP 服务、生命周期、journal 回放、状态文件
src/main.rs     CLI、默认根/排除规则、FDA 探测
tray/Tray.swift 菜单栏控制器（AppKit，~180 行）
plugin/         uTools 插件（plugin.json + index.html，零依赖）
scripts/        LaunchAgent 安装/卸载
```

## 实现中踩过的坑（都有注释）

1. `ATTR_DIR_ENTRYCOUNT` 在 APFS 上不可靠（`/usr/share/snmp` 26 个子项报 0）→ 不做叶子剪枝。
2. `open(path)` ~250µs vs `openat(fd, name)` ~3.4µs（70×）→ 目录 fd 随任务传递；`setrlimit(NOFILE, 65536)` + 本地 DFS 栈 + 队列溢出防 fd 爆炸。
3. 无 FDA 时 `~/Library/Containers`、`Group Containers` 的 open 阻塞数秒（TCC 等弹窗）→ 探测 FDA 后跳过，计入 `unreadable_dirs`。
4. **watcher 自触发环**：数据目录在索引范围内，写 journal/state 触发 FSEvents → 又写 journal……→ 数据目录加进索引排除表 + 事件按路径前缀过滤。
5. `in:` 过滤逐条走祖先链 + 分配 Vec → 2.88M 条时 700ms；改为解析到目录后走 child CSR 子树枚举 → 0.2ms。
6. `scan_arena` 每个匹配做一次二分查找名字 id → 1 字符查询 90ms；改为按偏移线性推进 → 28–62ms。

## 已知限制 / 下一步

1. **许可**：`me index` 全量重建约 13s（含 2.9M 条）；期间服务不可用（重建走 `me index` + 重启）。后续可做后台重建 + 原子切换。
2. **托盘**是独立 Swift 小进程（约 2MB），通过 HTTP 控制 daemon；「重建索引」= 写 flag + `launchctl kickstart`。
3. **1 字符查询** r 28ms / a 62ms（60 万+ 候选，每个都要打分），2 字符 ~9ms，≥3 字符 1.4–3.7ms；`ext:` 单独用 15ms。已满足 uTools 输入防抖 28ms 下的手感，后续可做字符位图预过滤。
4. **内存**：冷启动 48–72MB；连打几十次查询后 mmap 热页 + overlay 可到 200–270MB（page cache 可回收）。
5. **首次构建峰值 RSS** ~700MB（含 199MB 序列化缓冲，可流式化）。
6. FSEvents 丢弃事件时只置 `rescan_needed` 标记，不自动重建。
7. 外置盘/OneDrive 作为独立根已纳入；不索引 `/System/Volumes`、`~/.Trash`、`~/Library/Caches`、`/private/var/folders` 等。
