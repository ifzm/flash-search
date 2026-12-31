# Flash Search（闪电搜索）

> 原 flash-search，现已更名为 **Flash Search**（中文名：闪电搜索）。macOS 版本已可用；Windows 版本与开源准备进行中。

macOS 上的 Everything：自建全盘文件名索引（`getattrlistbulk` 并行爬取 + mmap 持久化 + FSEvents 增量），本地回环 HTTP 给 uTools 插件用，菜单栏图标常驻。不依赖 Spotlight / `mdfind`。

设计与实测记录见 `../docs/flash-search-analysis.md`（§13–§20）。

## 性能摘要（2.89M 条目 / 928k 唯一名 / M1 Max / 无 FDA）

| 查询（进程内 `took_ms` 中位数） | 旧引擎（线性扫描） | 现引擎（n-gram 加速槽/倒排） | 倍数 |
|---|---:|---:|---:|
| `a` / `r`（1 字节） | 45ms / 18ms | **0.045ms / 0.046ms** | ~1000× / ~400× |
| `re`（2 字节） | 5.5ms | **0.038ms** | ~145× |
| `read` / `readme` | 2.4ms / 2.0ms | **0.032ms / 0.118ms** | 75× / 17× |
| `截图` / `设计报告` / `审计报告` | 1.6ms / 1.4ms / — | **0.029ms / 0.014ms / 0.018ms** | 55–100× |
| `sjbg`（拼音首字母） | 1.8ms | **0.011ms** | ~160× |
| `^re`（前缀） | 5.3ms | **0.162ms** | ~33× |
| `ext:pdf` | 15ms | **0.071ms** | ~210× |
| `照片 2024`（多词） | 1.4ms | **0.005ms** | ~280× |
| `!test readme` | 2.1ms | **0.128ms** | ~16× |
| `config`（6530 个真实匹配名，5/6 字节槽） | 2.3ms | **0.042ms** | ~55× |
| `type:dir config` | 2.8ms | **0.015ms** | ~190× |
| `type:dir readme` | 2.8ms | **0.146ms** | ~19× |
| `type:dir a` / `type:file a` | 89ms（旧引擎稳态） | **0.027ms / 0.029ms** | ~3000× |
| `in:~/Downloads` / `in:~/Downloads ext:pdf` | 0.21ms / — | **0.086ms / 0.036ms** | — |
| `in:/`（2.89M 条全盘）/ `in:/Applications` | 167ms / — | **0.050ms / 0.058ms** | ~3300× |
| `in:/usr` / `in:/usr/share` / `in:/opt/homebrew/Cellar` | — | **0.118 / 0.082 / 0.042ms** | — |
| `in:/System/Library/Fonts` / `in:/private/var/log` | — | **0.035 / 0.017ms** | — |
| `package.json` / `config.json` / `readme.txt`（7–12 字节长词槽） | 2–9ms | **0.094 / 0.322 / 0.332ms** | 10–60× |
| `type:dir package.json`（7–12 字节 + kind 槽） | — | **0.190ms** | — |
| `in:/ type:dir` / `type:file` / `type:link`（O(1) 计数） | 38–44ms（流式） | **0.120 / 0.110 / 0.106ms** | **~320–400×** |
| `in:/Users/ifzm type:dir` / `in:/usr type:file` | 23ms / — | **0.119 / 0.065ms** | **~200–350×** |
| **全部查询（40 类 × 30 次，服务端 took_ms）** | p50 2.41ms / p95 5.96ms | **p50 0.119ms / p95 0.301ms**（max 0.517ms） | **20× / 20×** |

端到端（keep-alive HTTP 回环，含请求解析、JSON、线程唤醒）：`in:/` 70µs、`config` 65µs、`in:/Users` 75µs、`readme` 126µs；绝大多数查询 p50 在 40–130µs。

其它：进程冷启动 ~7ms 到 endpoint 可读、~8ms 可应答、首查端到端 ~0.7ms（实测见 `../docs/runtime-bench.md`）；启动后 RSS 31–47MB，查询后 RSS ~76–125MB（其中绝大部分是 mmap 索引的干净文件页 + 共享库，物理 footprint 仅 **6–12MB**，Activity Monitor 口径）；FSEvents 增量可见 83–150ms；后台重建 ~17s（爬取 12.5s + 8 线程 n-gram/长词 3.4s + 写盘 0.2s）期间查询 p50 0.12ms 不中断，峰值 RSS ~916MB；重建/首建完成后用只读 mmap 替换内存中的构建索引（常驻 RSS 回落到 ~396MB、物理 footprint ~4MB）；索引 382.8MB（v13 分区表）；二进制 1.2MB。

**现在**：所有 25 类查询（单/多词、类型过滤、前缀/后缀/否定、扩展名、拼音、`in:` 任意范围）全部亚毫秒（p50 0.062ms / p95 0.28ms / max 0.57ms）；相对旧引擎 p50 39×、p95 21×，短词/类型/in 类 100–3300×。剩余延迟主要在 HTTP/uTools 侧（端到端 40–130µs）。

## 引擎结构（v13 分区表索引）

```
header 128B + section table（每节 8 字节对齐）
ARENA/ARENA_OFF        小写名字扁平字节串（NUL 分隔）
PY_ARENA/PY_OFF        拼音首字母列（小写，NUL 分隔）
NAMES_BLOB/NAMES_OFF   仅混合大小写原名（72.7% 纯小写名字直接用 ARENA 切片，sentinel 共享）
ENTRIES                [Entry; n] 24B 定长
RANK/IDS               名字 CSR（entries_for_name）
CHILD_RANK/CHILD_IDS   父目录 CSR（目录 diff / in: 子树枚举）
SORTED_NAMES           原大小写排序（精确查找）
LC_SORTED/LC_COUNT     小写排序 + 条目数前缀和（^前缀 区间 O(log n)）
K_RANK/K_IDS           按 (kind, name) 分组的条目 CSR（type: 过滤 O(1) 计数/只扫目标类型）
SUB_COUNT / ORD        DFS 子树条目数 + DFS 先序序号（目录子树 = 连续区间，in: 总数 O(1)）
LEN_SORTED             名字按 (长度升序, id 降序) 排列（无词查询的排名顺序）
DIR_ORD / SUBK         目录序号 + 每目录子树按 kind 的条目数（in:+type: 总数 O(1)）
GRAM_* 的槽            total / overlap / [4 种 kind 的 total] / 3 层排名 id（1–12 字节高频 gram）
GRAM_BYTEK             单字节词的按 kind 分层排名表（256 字节 × 4 kind × 3 层 × 200）
GRAM_*                 名字的 1..4 字节 n-gram 倒排 + 高频 gram 加速槽 + 5..12 字节长词槽
PY_GRAM_*              拼音首字母的同一套 n-gram 索引
```

单关键词查询（无过滤）的路径选择：

1. **加速槽**（1–4 字节且是高频 gram，含全部出现的字节、top-2048 二元组、top-4096 三元组、top-2048 四元组）：每个槽预存三个层级的排序名 id（前缀/词首/子串，各 200 个）与总条数；命中即 O(limit) 出结果，不再扫任何名字。
2. **倒排相交**（其余 ≥2 字节）：取词内 4-gram 倒排（若已为高频四元组存储），否则退化为三元组对；最小列表起步交叉求交，候选再验证一次子串。
3. **前缀**（`^pre`）：`LC_SORTED` 上二分出区间，`LC_COUNT` 前缀和直接得总数。
4. **拼音**：纯 ASCII 小写字母词同时查 `PY_GRAM`（结构与名字索引相同，按 id 降序排名）；两路候选按旧引擎的打包排序键合并去重，拼音槽另存「字面∩拼音」重叠计数保证 union 总数精确。
5. **Overlay 增量**：新名字不在 base 索引里，走 overlay 自己的 arena/py arena 扫描补齐；`Overlay.delta`（按名字 id 的 live 计数增减）与 `delta_kind`（按名字+类型）让总数始终等于「live 条目数」。
6. **`type:` 过滤**：1–4 字节高频词直接用加速槽的「每 kind total + 分层排名表」出结果（单字节用 `BYTEK` 按 kind 的排名表）；`type:dir a` 0.035ms、`type:dir per` 0.029ms。分层表被截断或短词走倒排时，用完整倒排 + `K_RANK` 的 (kind,name) CSR + `delta_kind` 精确计数；overlay 匹配名按自身层级并入同一排名。
7. **长词槽（5..12 字节）**：高频 5..12-gram 以"全部 4-gram 窗口都在 top-2048 四元组集合内"为门控（滑动窗口 `run[]` 一次扫描算出），容量 `[1024, 1024, 384×6]`；`config` 0.123ms、`package.json` 0.094ms、`type:dir package.json` 0.190ms；更冷的长词回落 4-gram/trigram 倒排完整求交（`config.json` 0.322ms）。
8. **`in:` 无词查询**：总数 = `SUB_COUNT`（O(1)；带 `type:` 时用 `DIR_ORD`/`SUBK` 的每 kind 子树计数 O(1)）− 子树内墓碑 + overlay 新增；命中用 `LEN_SORTED` 或 `K_RANK` 的 by-name/by-kind 排名序扫描；命中用 `LEN_SORTED` 按排名序扫描并做 O(1) 的 DFS 区间归属判断，overlay 条目按 key 合并；小/稀疏子树（≤2 万条）走流式遍历。`in:/` 0.050ms。`in:`+`ext:` 走扩展名倒排。
9. 其余（多词、否定、组合过滤、后缀等）走遗留通用路径，但锚点词也改用倒排取候选；`in:`+`kind:`+扩展名等组合也走快速路径（`overlay_scope_pairs` 按层合并 overlay）；其余走流式 Top-K（有界堆，total 精确）。

分层依据：`SORTED_NAMES`/`LC_SORTED` 给前缀与精确；n-gram 给子串/词首；加速槽把最热的短词（也是旧引擎最慢的一类）变成预计算答案。所有加速槽的排名排序键与旧引擎逐位一致（`score, 调整后长度, id`），`flashsearch diffquery` 对拍 1398 项（含 overlay 增删改、7–12 字节长词、`in:`+`type:` 组合）全部零差异；`in:` / `in:`+`type:` / `in:`+`ext:` 快路径与参考流式遍历（`FS_NO_IN_FAST=1`）74 组查询逐字段零差异（except 活文件数随 FS 变动）。

## 状态

| 能力 | 状态 |
|---|---|
| 并行爬取（`getattrlistbulk`、fd 传递 `openat`） | ✅ 2.89M 条 ~12.5s（syscall/IO 下限，见分析文档） |
| 索引构建（多线程 n-gram，8 线程） | ✅ 总计 ~16.5–16.9s（爬取 12.5s + gram/长词 3.4s）；写盘 0.2s；峰值 RSS ~790–840MB |
| 查询引擎（加速槽 1–12 字节 / 倒排 / 前缀 / 拼音 / kind 加速 / in: 与 in:+kind O(1) / 精确总数） | ✅ 见上表；`flashsearch diffquery` 1398 项零差异 |
| FSEvents 增量 + overlay/journal | ✅ 增删改名/子树 0.12–0.33s；重启回放 |
| 后台重建 + 原子切换、丢事件自愈 | ✅ `/rebuild`；重建期间查询不中断 |
| HTTP API（keep-alive、TCP_NODELAY、单次写） | ✅ `/search` `/health` `/stats` `/pause` `/resume` `/rebuild` |
| 拼音首字母（含 overlay 新名） | ✅ `sjbg` → 审计报告 |
| uTools 插件（over 匹配、防抖 12ms、键盘） | ✅ `plugin/` |
| 原生搜索面板 UI（CPUI，LSUIElement 菜单栏 App、无 Dock 图标） | ✅ `ui/`（`flashsearch-ui`，全局快捷键 ⌃⌥Space、虚拟列表、右键菜单、状态条） |
| 菜单栏托盘（旧 Swift，5s 轮询） | ✅ `tray/Tray.swift`（已被 flashsearch-ui 内置 Tray 取代） |
| App 打包与 LaunchAgent 安装 | ✅ `scripts/build-app.sh` / `scripts/install.sh`（`dist/Flash Search.app`） |

## 快速开始

```sh
sh scripts/build-app.sh    # 构建 dist/Flash Search.app（含 daemon 与 CPUI 界面，6.8MB）
sh scripts/install.sh      # 安装到 ~/Applications + 两个 LaunchAgent（com.flashsearch.*）
# 或直接：open dist/Flash Search.app
# 系统设置 → 隐私与安全性 → 完全磁盘访问 → 加入 ~/Applications/Flash Search.app/Contents/MacOS/flashsearch
# uTools 开发者工具导入 plugin/ 目录
```

## CLI

```
flashsearch serve [--port N] [--rebuild] [--root P]...   常驻服务（首次自动建索引）
flashsearch index [--root P]...                          重建索引并重置 journal/state
flashsearch diffquery [--n N]                            新旧引擎对拍（需已有索引，1396 项）
flashsearch qstat <term>...                              打印词项倒排规模与稳态耗时（诊断）
flashsearch search / bench / verify / attrs / roots      开发与回归工具
```

## 查询语法

`readme`（子串，多词 AND）、`"foo bar"`、`ext:pdf,md`、`in:~/Downloads`（子树枚举）、`type:file|dir|link`、`^pre`、`suf$`、`!draft`（排除）。排序：精确 > 前缀 > 词首 > 字面子串 > 拼音前缀 > 拼音子串。`total` 为 live 条目数。

## HTTP API

`127.0.0.1` 随机端口，`{port, token}` 在 `~/Library/Application Support/flash-search/endpoint.json`（0600），请求带 `Authorization: Bearer <token>`。持久连接（keep-alive）可复用。

```
GET /search?q=readme&limit=20  → {"took_ms":0.118,"total":21074,"names":396,"hits":[{"name","path","kind","size","mtime"}]}
GET /health                    → entries / overlay_entries / journal_bytes / rebuilding / rescan_needed / last_event_id / roots ...
GET /stats                     → rss_mb（当前 RSS）/ footprint_mb（物理占用）/ rss_peak_mb（峰值 RSS）/ uptime_s / queries / p50_ms / p95_ms
GET /pause | /resume | /rebuild
```

## 数据文件

`index.bin`（v13 分区表，382.8MB）· `journal.bin`（varint 增量活动段）+ `journal.<n>.bin`（归档段，满 32MB 轮转）· `state.txt`（event id + 活动 journal 有效长度）· `endpoint.json` · `rebuild.flag` · `instance.lock`。旧版本/损坏索引启动时自动重建；journal 越界记录回放时截断，不 panic。

## 目录

```
src/sys.rs      getattrlistbulk FFI 与记录解析
src/crawl.rs    并行爬取（任务队列、目录 fd 传递、局部名字驻留）
src/ngram.rs    n-gram 构建（FxHash、1..4 字节倒排、1–12 字节加速槽、BYTEK、拼音重叠计数）与只读视图
src/index.rs    v13 分区表格式、mmap、构建、前后缀表、kind CSR、DFS/子树/每 kind 子树/LEN 序、LiveIndex
src/overlay.rs  overlay（添加/墓碑/更新/拼音/delta）+ journal 编解码与越界截断
src/watch.rs    FSEvents 回调（重建期缓存事件）→ apply_batch → 幂等 diff
src/query.rs    v4 快路径（加速槽/倒排/前缀/拼音）+ 遗留通用引擎（多词/过滤）
src/server.rs   keep-alive HTTP、生命周期、journal 回放、后台重建与原子切换
src/main.rs     CLI、默认根/排除、FDA 探测、diffquery/qstat
ui/             原生搜索面板（flashsearch-ui，CPUI + cpui-desktop；assets/AppIcon.icns）
tray/Tray.swift 旧 Swift 菜单栏控制器（已被 flashsearch-ui 内置 Tray 取代）
plugin/         uTools 插件（plugin.json + index.html）
scripts/        build-app.sh 打包 / install.sh 安装 / uninstall.sh 卸载
```

## 已知限制

1. **构建峰值内存 ~790–840MB**：爬取自身峰值 489MB（worker 条目/名字表）与 n-gram 构建（线程堆/倒排缓冲 ~340MB）虽在阶段边界做压力释放，仍会叠加；彻底解决需边构建边写盘的分段落盘。时间 ~16.5s；`FS_NGRAM_THREADS=4` 可压低峰值、慢约 1s。
2. **长词高扇出查询**：`config`（6530 匹配名）0.52ms 是逐名验证/打分的内存下限；`type:dir per`（高频 2–3 字节词 + 类型过滤）为了精确总数放弃加速槽走完整倒排，1.2ms。
3. **归档压缩走内存合并**：journal 归档段超 128MB 或 overlay >30 万条时后台 `BuiltIndex::from_live`（~4.4s，不爬盘）重建；丢事件/手动 `/rebuild` 仍全量重爬（~16.5s）。
4. **`in:` 到符号链接目录（如 `in:/tmp`、`in:/etc`）**：根目录在索引里是 symlink 而非 dir，解析不中后回落通用扫描，会给出整库级 `names` 计数；纯 `in:` 数字目录不受影响。
4. `flashsearch index` 在 daemon 运行时自动转成对 `/rebuild` 的请求并等待完成；`flashsearch serve` 第二次启动会直接退出（单实例锁）；`/pause` 期间丢失的变更仍需下次事件或重建补齐。
5. 拼音仅对单关键词纯 ASCII 小写字母生效；`^`/`$`/过滤/多词不走拼音。
6. 托盘 5s 轮询 `/health`；`/pause` 期间丢失的变更需等该目录下次事件或重建补齐。
