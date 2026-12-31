# mac-everything

macOS 上的 Everything：自建全盘文件名索引（`getattrlistbulk` 并行爬取 + mmap 持久化 + FSEvents 增量），本地回环 HTTP 给 uTools 插件用，菜单栏图标常驻。不依赖 Spotlight / `mdfind`。

设计与可行性分析见 `../docs/mac-everything-analysis.md`（§13–§15 为实测与实现记录）。

## 状态

| 能力 | 状态 |
|---|---|
| 并行爬取（`getattrlistbulk`，目录 fd 随任务传递 + `openat`） | ✅ 2.89M 条 / ~13s（M1 Max，无 FDA，冷索引） |
| 持久化索引（mmap 单文件 **203MB**，格式 v3） | ✅ 流式写盘，保存 0.1s；冷启动到首查 26ms；构建峰值 RSS 520MB |
| 查询引擎（小写 arena SIMD 扫描 + 打分 + top-k） | ✅ p50 2.4ms；≥3 字符 1.4–2.8ms |
| **FSEvents 增量**（目录级事件 → 幂等 diff → overlay + journal） | ✅ 增/删/改名/子树删除 **12–160ms** 可见（latency 0.15s） |
| **后台重建 + 原子切换**（`/rebuild`） | ✅ 重建 13s 期间查询照常（p50 2.9ms），结束后一次性换新索引、重置 overlay/journal |
| **FSEvents 丢事件自动重建**（`MustScanSubDirs` 等） | ✅ 置 `rescan_needed` 并在后台重建（30s 限频）；重建期间事件缓存、换完重放 |
| 重启恢复（journal 回放 + `last_event_id` 续传） | ✅ overlay 与拼音列一起恢复，不漏事件 |
| **拼音首字母**（`sjbg` → 审计报告） | ✅ 索引列 + overlay 新名实时生成；纯字母单词查询生效，排序低于同级别字面命中 |
| 本地 HTTP API（127.0.0.1 + Bearer token） | ✅ `/search` `/health` `/stats` `/pause` `/resume` `/rebuild` |
| uTools 插件（`over` 任意输入匹配、防抖、键盘操作） | ✅ 需在 uTools 开发者工具导入 `plugin/` |
| 菜单栏图标（Swift/AppKit，无 Dock 图标） | ✅ 状态、暂停/继续、后台重建、打开数据目录 |
| 登录项常驻（两个 LaunchAgent：daemon + tray） | ✅ `scripts/install.sh` |

## 快速开始

```sh
sh scripts/install.sh
```

脚本会：`cargo build --release` → `swiftc` 编译托盘 → 安装 `~/.local/bin/{me,me-tray}` → 写两个 LaunchAgent 并启动。之后：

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
| `in:~/Downloads` | 限定目录（大小写不敏感；走子树枚举，0.2ms；`in:~/Downloads ext:pdf` 同理） |
| `type:file|dir|link` | 类型 |
| `^pre` / `suf$` | 名前缀 / 后缀 |
| `!draft` | 排除 |
| `re:` 正则 | 未实现 |

排序：精确 > 前缀 > 词首 > 字面子串 > 拼音首字母前缀 > 字面更次级命中。`total` 为全部匹配条目数（不含过滤/已删除）。

拼音：只对**单个纯 ASCII 字母/数字关键词**生效（`sjbg`→审计报告、`jt`→截图）。中文多字查询（`截图`）走字面子串。带排除词/多词组合暂不走拼音。

## HTTP API

绑定 `127.0.0.1` 随机端口；`{port, token}` 写在 `~/Library/Application Support/mac-everything/endpoint.json`（0600）。所有请求带 `Authorization: Bearer <token>`。

```
GET /search?q=readme&limit=20   → {"took_ms":2.0,"total":21074,"names":396,"hits":[{"name","path","kind","size","mtime"}]}
GET /health                     → {"ok":true,"entries","names","built_at","unreadable_dirs","overlay_entries","overlay_names",
                                    "journal_bytes","paused","rescan_needed","rebuilding","last_event_id","roots"}
GET /stats                      → {"rss_mb","uptime_s","queries","p50_ms","p95_ms"}
GET /pause | /resume            → 暂停/恢复 FSEvents 增量处理
GET /rebuild                    → 触发后台重建（立即返回；不影响查询）
```

## 数据文件（`~/Library/Application Support/mac-everything/`）

| 文件 | 作用 |
|---|---|
| `index.bin` | 基础索引（mmap 只读，203MB / 2.89M 条；v3：含 child CSR、sorted_names、py_arena/py_off） |
| `journal.bin` | 增量日志（追加写；重启回放） |
| `state.txt` | `last_event_id journal_len`：FSEvents 续传位置 + journal 有效长度 |
| `endpoint.json` | 端口 + token（0600） |
| `rebuild.flag` | 存在则下次启动重建（兼容旧流程；托盘现走 `/rebuild`） |
| `instance.lock` | 单实例 flock |

启动规则：`rebuild.flag` 存在 / 索引不存在或打不开（旧格式损坏）/ journal > 32MB → 全量重建；否则 mmap + 回放 journal + 从 `last_event_id` 续接 FSEvents。
旧格式索引会自动触发重建（不会崩），报错只出现在 stderr。

## 目录

```
src/sys.rs      getattrlistbulk FFI 与记录解析
src/crawl.rs    并行爬取：任务队列 + 本地 DFS 栈 + 目录 fd 传递 + 局部名字驻留
src/index.rs    v3 索引格式、mmap、流式写盘、LiveIndex(base+overlay)、scan_arena
src/overlay.rs  overlay（新增条目/墓碑/更新/拼音列）+ journal 编解码 + pinyin_initials
src/watch.rs    FSEvents 回调（重建期间缓存事件）→ apply_batch → 目录重列 → 幂等 diff
src/query.rs    查询解析、打分、单关键词/拼音扫描、in: 子树枚举、top-k
src/server.rs   HTTP 服务、生命周期、journal 回放、后台重建与原子切换
src/main.rs     CLI、默认根/排除规则、FDA 探测
tray/Tray.swift 菜单栏控制器（AppKit，~190 行）
plugin/         uTools 插件（plugin.json + index.html，零依赖）
scripts/        LaunchAgent 安装/卸载
```

## 已知限制 / 下一步

1. **1 字符查询**：`r` 18ms / `a` 45ms（60 万+ 候选逐个打分），2 字符 ~5.5ms，≥3 字符 1.4–2.8ms；`ext:` 单独用 15ms。已满足 uTools 28ms 防抖下手感。
2. **重建期间查询可用但结果略旧**（13s）；期间新变更会被缓冲并在换完索引后重放（有过缓冲区满 20 万条则改为下次再触发重建）。
3. **拼音范围**：仅单关键词纯字母查询；`in:`/`type:` 组合不走拼音；多音字取首个读音首字母。
4. **内存**：常驻冷启 48–80MB；连续查询后 200–270MB（mmap 热页可回收）；构建峰值 520MB（爬取阶段数据 + 索引数组并存）。
5. **`in:/`** 全盘枚举 170ms（要遍历全部条目）；正常 `in:子目录` 0.2ms。
6. 托盘是独立 Swift 小进程（~86KB 二进制），通过 HTTP 控制 daemon，无 Dock 图标。
7. FSEvents 批量处理超过 150ms 会往 stderr 打一行（便于诊断积压）。
