<div align="center">

<img src="assets/icon-256.png" width="128" alt="Flash Search 应用图标">

# Flash Search · 闪电搜索

**macOS 上的极速、私密全盘文件名搜索工具 —— 纯 Rust 打造。**
*不依赖 Spotlight 的 Everything 式搜索：极快、极省内存、对磁盘友好。*

[![平台](https://img.shields.io/badge/platform-macOS%2013%2B-black?logo=apple&logoColor=white)](#安装)
[![语言](https://img.shields.io/badge/language-Rust-orange?logo=rust&logoColor=white)](https://www.rust-lang.org)
[![许可](https://img.shields.io/badge/license-MIT-blue)](LICENSE)
[![状态](https://img.shields.io/badge/status-早期预览-yellow)](#路线图)

[English](README.en.md) · [简体中文](README.md)

</div>

![Flash Search](assets/screenshots/launcher.png)

<div align="center"><sub><a href="assets/screenshots/settings.png">设置界面</a> · 默认启动器 · 290 万条目索引 · 约 0.1 ms 查询 · daemon 物理内存约 6–15 MB</sub></div>

---

## 特性

- **极速文件名搜索**：1–12 字节 n-gram 倒排索引 + 按文件类型（kind）分层的加速槽。含过滤条件在内，服务端典型查询延迟 **约 0.1 ms**。
- **原生小体积界面**：基于 [CPUI](https://cpui.io)，纯 CPU 渲染、无 GPU 上下文，可执行文件约 4 MB。悬浮搜索面板支持虚拟结果列表、按类型区分图标、命中词高亮、右键菜单与完整键盘操作。
- **实时增量索引**：FSEvents → 目录级 diff → 内存 overlay + 追加式 journal。新建/改名/删除约 0.1 秒内可搜。journal 满 32 MB 自动归档轮转（不重爬）；overlay 达到阈值后在内存中合并压缩（约 4.4 秒，不扫盘）。
- **极低资源占用**：daemon 空闲物理 footprint 约 6–15 MB；约 368 MB 的索引以只读 mmap 映射，干净文件页不计入内存压力。只有文件系统真的发生变化才写盘。
- **空闲零轮询**：daemon 阻塞在 FSEvents 上；界面仅在可见时每秒读取 `/stats`。
- **完整查询语法**：`in:` 范围、`type:` 类型、`ext:` 扩展名、`^前缀`、`后缀$`、`!排除`、`"短语"`。
- **完整启动器体验**：全局快捷键（默认 `⌃⌥Space`，可自定义）、菜单栏图标、可选 Dock 图标、设置窗口（快捷键/结果上限/提示文案/状态栏显示项/Dock 开关）、可选 uTools 插件。
- **自愈能力**：非阻塞 watcher 工作线程合并突发事件；FSEvents 丢事件时防抖后台重扫，期间查询仍保持约 0.1 ms 响应。

## 性能实测

Apple M1 Max，290 万条目 / 约 94 万唯一文件名，macOS 15：

| 指标 | 数值 |
|---|---:|
| 索引体积 | ~368 MB（`FSIDX13` mmap 格式） |
| 查询延迟（40 类查询） | **p50 0.12 ms · p95 0.30 ms** |
| keep-alive HTTP 端到端（含 JSON） | p50 ~0.3 ms |
| 启动到可用（daemon 就绪） | 进程启动 ~8 ms；首查 < 1 ms |
| 增量可见（新建/改名/删除） | 80–150 ms |
| 全量构建（冷爬取 + n-gram） | ~16.5 s（仅后台；峰值 RSS ~800 MB） |
| 内存合并压缩（不爬盘） | ~4.4 s |
| daemon 物理内存 footprint | 4–15 MB（典型） |
| UI 空闲内存 | ~30 MB（CPUI） |

## 截图

| 默认面板 | 设置 |
|---|---|
| ![默认面板](assets/screenshots/launcher.png) | ![设置](assets/screenshots/settings.png) |

## 安装

### macOS（本地构建）

需要 macOS 13 或更高版本。

```sh
git clone https://github.com/ifzm/flash-search.git
cd flash-search

# 构建 dist/Flash Search.app（含 daemon、界面与图标）
sh scripts/build-app.sh

# 可选：安装到 ~/Applications 并注册 LaunchAgent（com.flashsearch.*）
sh scripts/install.sh

open "~/Applications/Flash Search.app"   # 或：open "dist/Flash Search.app"
```

首次启动时，如果 daemon 未运行，界面会自动拉起应用包内的 daemon。

> **完全磁盘访问权限（推荐）**：在「系统设置 → 隐私与安全性 → 完全磁盘访问」中添加 `Flash Search.app/Contents/MacOS/flashsearch`，以便索引 `~/Library` 等受保护目录。

### 从源码运行

```sh
# 依赖：最新稳定版 Rust 工具链、Xcode Command Line Tools（macOS）
cargo build --release                 # daemon：target/release/flashsearch
(cd ui && cargo build --release)     # 界面：ui/target/release/flashsearch-ui

./target/release/flashsearch index   # 首次建立索引（也可交给 daemon 自动完成）
./target/release/flashsearch serve   # 启动常驻服务
```

## 使用

### 快捷键

| 按键 | 作用 |
|---|---|
| `⌃⌥Space`（默认，可自定义） | 呼出 / 收起搜索面板 |
| 直接输入 | 即时搜索 |
| `↑` / `↓` | 上下选择结果 |
| `↵` | 打开文件 / 文件夹 |
| `⌘↵` | 在 Finder 中显示 |
| `Esc` | 收起并清空 |

也可以通过菜单栏图标或 Dock 图标呼出。单击结果即打开，右键菜单提供 **打开 / 在 Finder 中显示 / 复制路径**。打开结果后自动收起并清空；失焦（有短暂宽限）也会自动隐藏。

### 查询语法

| 示例 | 含义 |
|---|---|
| `readme` | 名称包含 `readme`（多个词为 AND） |
| `"foo bar"` | 精确短语 |
| `in:~/Downloads` · `in:/usr/share` | 限定目录子树 |
| `type:dir` · `type:file` · `type:link` | 按类型过滤 |
| `ext:pdf,md` | 按扩展名过滤 |
| `^config` | 以 `config` 开头 |
| `readme$` | 以 `readme` 结尾 |
| `!draft` | 排除包含 `draft` 的结果 |
| `in:~/Downloads type:file ext:pdf` | 组合条件 |

排序优先级：完全匹配 > 前缀 > 词首 > 子串，同级更短的名字优先。

### 设置

从搜索框右侧的齿轮按钮或菜单栏菜单打开设置：

- **快捷键**：预设 `⌃⌥Space` / `⌥⇧Space` / `⌘⇧Space`，也可录制任意 `⌘/⌃/⌥ + 按键` 组合（或 `F1–F12`）。
- **搜索结果**：结果上限（`100 / 200 / 500` 条）与输入框提示文案。
- **状态栏**：索引数 / 磁盘占用 / 内存占用 的显示开关（右侧实时显示当前值）。
- **入口**：是否在 Dock 显示图标（菜单栏拥挤时的备用入口）。

设置保存在 `~/Library/Application Support/Flash Search/ui-config.json`：

```json
{
  "shortcut": "ctrl-alt-space",
  "limit": 200,
  "placeholder": "搜索文件名…  试试 in:Downloads · type:dir · ext:pdf · ^config",
  "show_index": true,
  "show_disk": true,
  "show_mem": true,
  "show_dock": true
}
```

## 架构

```text
┌──────────────────────────────┐        本机回环 HTTP（keep-alive）        ┌───────────────────────────────┐
│ flashsearch-ui（CPUI）        │  GET /search?q=&limit=   ───────────────▶ │ flashsearch（daemon, Rust）    │
│  搜索面板 · 托盘 · 设置       │ ◀───────────────────────  JSON hits      │  并行爬取器                    │
│  虚拟列表 · 全局热键          │  GET /stats · /health                     │  FSIDX13 索引（mmap）          │
│  右键菜单 · 打开/显示文件     │                                           │  n-gram + 加速槽               │
└──────────────────────────────┘                                           │  FSEvents → overlay + journal │
                                                                          │  免爬盘内存合并压缩            │
                                                                          └───────────────────────────────┘
```

- **`flashsearch`**：基于 `getattrlistbulk(2)` 的并行爬取（worker 间传递目录 fd）；单文件紧凑 mmap 索引（名字、条目、各类 CSR、前缀表、n-gram 倒排与加速槽）；内存 overlay + 追加式 journal 处理增量；支持后台重建与内存合并压缩。
- **`flashsearch-ui`**：单个 CPUI 二进制，包含搜索面板、菜单栏图标、全局快捷键与设置窗口。通过带 token 的本机回环 HTTP 与 daemon 通信；搜索请求在后台线程执行，不阻塞界面。
- **数据目录**（`~/Library/Application Support/Flash Search/`）：`index.bin`（只读 mmap）、`journal.bin` + `journal.N.bin`（增量段）、`state.txt`、`endpoint.json`（随机端口 + token，权限 0600）、`ui-config.json`。

### 命令行

```text
flashsearch serve [--port N] [--rebuild] [--root P]...   启动常驻服务
flashsearch index [--root P]...                          重建索引并重置 journal/state
flashsearch search <query> [--limit N]                   单次命令行查询
flashsearch diffquery --n N                              新旧引擎差分对拍
flashsearch qstat <term>...                              查看词项倒排规模与稳态耗时
flashsearch verify | bench | attrs | roots               诊断与开发工具
```

### HTTP API

仅监听 `127.0.0.1` 随机端口，`{port, token}` 写入 `endpoint.json`。请求需带 `Authorization: Bearer <token>`。

```text
GET /search?q=readme&limit=20   → {"took_ms":0.12,"total":21074,"names":396,"hits":[{"name","path","kind","size","mtime"}]}
GET /health                     → entries, overlay_entries, journal_bytes, rebuilding, rescan_needed, ...
GET /stats                      → rss_mb, footprint_mb, rss_peak_mb, uptime_s, queries, p50_ms, p95_ms
GET /rebuild | /pause | /resume
```

## 路线图

- [ ] **Windows 版本**：`ReadDirectoryChangesW` / USN Journal 监听、`FindFirstFileExW` 爬取、`ShellExecute` / 剪贴板集成、`%LOCALAPPDATA%` 数据目录、macOS + Windows CI 矩阵。
- [ ] 丢事件时按子树精准重扫（而非全盘），以及构建目录忽略列表。
- [ ] Quick Look 预览、拖拽、多选。
- [ ] 磁盘增量段（LSM 风格）取代合并时整写。
- [ ] 发布打包：macOS 签名/公证、Windows 安装包。

## 参与贡献

欢迎提交 Issue 与 Pull Request。提交前请运行 `flashsearch diffquery` 和 `cargo build --release`；较大的改动请先开 Issue 讨论设计。

## 许可

[MIT](LICENSE) © 2026 Jim

## 致谢

使用 [CPUI](https://cpui.io)（CPU 渲染 UI）、[`pinyin`](https://crates.io/crates/pinyin)、[`memchr`](https://crates.io/crates/memchr) 与 [`libc`](https://crates.io/crates/libc) 构建。Logo 与品牌资源见 [`assets/`](assets)。
