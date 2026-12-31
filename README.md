# mac-everything

macOS 上的 Everything：自建全盘文件名索引（`getattrlistbulk` + 并行爬取 + mmap 持久化），本地回环 HTTP 给 uTools 插件用。不依赖 Spotlight / `mdfind`。

设计与可行性分析见 `../docs/mac-everything-analysis.md`。

## 当前状态（M0–M1 已完成）

| 能力 | 状态 |
|---|---|
| 并行爬取（`getattrlistbulk`，fd 传递 `openat`） | ✅ 2.89M 条 / ~12.5s（Apple M1 Max，无 FDA、冷索引） |
| 内存/持久化索引（mmap 单文件，172MB） | ✅ 保存 50ms；重启直接 mmap |
| 查询引擎（SIMD arena 扫描 + 打分 + 分片 top-k） | ✅ p50 ≈ 2.6ms（单进程内 3.9ms 实测 2.89M 条） |
| 本地 HTTP API（127.0.0.1 + Bearer token） | ✅ `/search` `/health` `/stats` |
| uTools 插件（`over` 任意输入匹配、防抖、键盘操作） | ✅ 代码就绪，需在 uTools 开发者工具里导入 `plugin/` |
| 登录项常驻（LaunchAgent） | ✅ `scripts/install.sh` |
| FSEvents 增量更新 | ⏳ 未做（当前变更需 `me index` / 重建） |
| 菜单栏图标（NSStatusItem） | ⏳ 未做（先由 launchd 静默常驻） |
| 拼音首字母、内容搜索 | ⏳ 规划中（按分析文档为 v2） |

## 快速开始

```sh
# 构建 + 安装登录项（~/.local/bin/me + ~/Library/LaunchAgents/com.maceverything.daemon.plist）
sh scripts/install.sh

# 或手动
cargo build --release
./target/release/me index          # 建索引并落盘
./target/release/me serve          # 常驻服务（首次自动建索引）

# uTools：开发者工具导入 plugin/ 目录 → 任意输入 → 选择「全盘搜索」
```

首次使用建议先给 `~/.local/bin/me` 授予 **完全磁盘访问**（系统设置 → 隐私与安全性 → 完全磁盘访问），
否则 `~/Library/Containers`、`Mail` 等目录会被跳过（`/health` 里的 `unreadable_dirs` 会如实计数）。

## CLI

```
me serve [--port N] [--rebuild] [--root P]...   常驻服务（首次自动建索引）
me index [--root P]...                          建索引并落盘后退出
me search [--limit N] <query>                   一次性搜索（开发用，每次重建索引）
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
| `in:~/Downloads` | 限定目录前缀 |
| `type:file|dir|link` | 类型 |
| `^pre` / `suf$` | 名前缀 / 后缀 |
| `!draft` | 排除 |
| `re:` 正则 | 未实现 |

排序：精确 > 前缀 > 词首 > 子串（同分短名优先）。

## HTTP API

绑定 `127.0.0.1` 随机端口，`{port, token}` 写在
`~/Library/Application Support/mac-everything/endpoint.json`（0600）。
所有请求需 `Authorization: Bearer <token>`。

```
GET /search?q=readme&limit=20   → {"took_ms":3.9,"total":21071,"names":396,"hits":[{"name","path","kind","size","mtime"}]}
GET /health                     → {"ok":true,"entries":...,"names":...,"built_at":...,"unreadable_dirs":...,"roots":[...]}
GET /stats                      → {"rss_mb":48.1,"uptime_s":...,"queries":...,"p50_ms":...,"p95_ms":...}
```

## 目录

```
src/sys.rs      getattrlistbulk 的 FFI 与记录解析（4 字节对齐，字段顺序见文件头注释）
src/crawl.rs    并行爬取：任务队列 + 本地 DFS 栈 + 目录 fd 传递 + 局部名字驻留
src/index.rs    索引格式：arena / entries / rank+ids / names_blob，写入与 mmap 读取
src/query.rs    查询解析、打分、SIMD arena 扫描、CSR 展开
src/server.rs   本地 HTTP（3 线程 accept、token 鉴权、健康/统计）
src/main.rs     CLI 与默认根/排除规则、FDA 探测
plugin/         uTools 插件（plugin.json + index.html，零依赖）
scripts/        LaunchAgent 安装/卸载
```

## 已知问题 / 下一步

1. **FSEvents 增量**：目前索引是快照，文件变动后需 `me index` 重建（12s）。下一步：FSEvents dir-level 事件 + 目录级幂等 diff + overlay/journal。
2. **菜单栏图标**：当前靠 LaunchAgent 静默常驻；托盘（暂停/重建/状态）尚未做。
3. **无 FDA 时**：`Containers`、`Group Containers` 会因 TCC 阻塞（每次 open 数秒），代码在未探测到 FDA 时会跳过它们，并在 `/health.unreadable_dirs` 报告其余被拒目录（实测 209 个）。
4. **短查询 p95**：1–2 字符查询（如 `re`）p95 ~30ms，长查询 p50 ~2.6ms；后续用字符位图预过滤优化。
5. **首次构建峰值内存**：~690MB（2.89M 条，含序列化缓冲）；常驻后 mmap 启动 48MB。
6. 外置卷 / OneDrive 已纳入（`/Volumes/*` 与 `~/Library/CloudStorage/*` 作为独立根）。
