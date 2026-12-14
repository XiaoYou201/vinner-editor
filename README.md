# vinner-editor

基于 Rust 与 [gpui-kit](https://github.com/longbridge/gpui-kit)（GPUI）构建的极简、低内存原生代码编辑器（macOS）。

专注于日常高频的**文件浏览、轻量编辑、大文件查看、Markdown 预览、全局搜索与 Git 工作流**；刻意不做 LSP、全量项目索引、插件系统、内置终端与 AI，从而保持极快的冷启动速度、近乎 0% 的空闲 CPU 占用以及可控的内存开销。

---

## 核心特性

### 浏览与编辑
- **轻量多标签与多窗口**：支持文件夹项目窗口、单文件轻量窗口及单实例 IPC 复用（从 Finder 或命令行打开路径时自动路由到已有实例）。
- **懒加载文件树**：按目录展开懒加载，遵守 `.gitignore`，自然排序，实时监听工作区与 `.git` 元数据变更（FSEvents + 200ms 合并防抖）。
- **安全 I/O**：原子写入（临时文件 + `sync_all` + rename）并保留文件权限、BOM 与换行符风格（LF / CRLF / Mixed）；支持空闲自动保存与外部修改冲突检测。
- **精选语法高亮**：内置 25 种常用 tree-sitter 语法（Rust、Python、Go、Java、Kotlin、Scala、JavaScript、TypeScript、TSX、HTML、CSS、SQL、JSON、YAML、TOML、Markdown、Bash/Shell、C、C++、Ruby、PHP、Lua、Makefile、Diff、XML），支持 shebang 与常见 dotfiles 识别，不打包臃肿的全量语言包。
- **文件类型彩色图标**：文件树、标签页、单文件标题栏、Quick Open 与全局搜索结果均内置 30+ 种常见后缀的纯矢量彩色图标（Python、Java、Rust、Go、JS/TS/React、Kotlin、Scala、SQL、Markdown、JSON/YAML/TOML、Shell、Docker、Git 等），一眼区分文件类型。

### Markdown 原生解析与预览
- 单标签内支持 **Source / Split / Preview** 三态切换（标签栏右侧与单文件标题栏右侧均有按钮，或使用 `⇧⌘V` / `⌘K V`）。
- 基于 GPUI 原生渲染（不引入 WebView）：支持 GFM 标题、列表、引用、横向可滚动表格、YAML Frontmatter、跟随当前主题的代码块语法高亮与一键复制、本地相对路径图片 / `data:` URL、相对链接直接打开文件、以及点击任务列表复选框回写源码（支持撤销）。
- 内存保护：默认以 `Source` 模式打开（零额外内存）；编辑采用 250ms 防抖刷新；超过 `2 MiB` 自动禁用预览；切回源码、切换标签或关闭标签时立即释放预览 AST。

### 超大文件只读查看
- 超过阈值（默认 `20 MiB`，可在 `settings.toml` 调整）的文件自动进入恒定内存只读查看器（`LargeFileView`）。
- 采用定长块缓存与位置读（避免 `mmap` 在文件截断时触发 `SIGBUS`），后台流式构建稀疏行号索引，支持流式前/后查找与按行号或百分比跳转，GB 级日志/JSONL 文件可秒开。

### 多字符编码支持
- 自动识别并支持无损往返编辑与保存：UTF-8（含/不含 BOM）、UTF-16 LE/BE、GBK、GB18030、Big5、Shift_JIS、EUC-JP、EUC-KR、Windows-1252 及其他 WHATWG 编码。
- 状态栏与命令面板支持 **Reopen with Encoding…** 与 **Save with Encoding…**，存在无法表示字符时拒绝写入并定位到行列号，避免静默乱码。

### 全局搜索与快速打开
- **Quick Open & 命令面板（`⌘P`）**：基于 `nucleo` 的路径感知模糊文件跳转；输入 `>` 切换至命令面板。
- **工作区全文检索（`⌘⇧F`）**：支持大小写敏感、整词匹配、正则表达式、include/exclude glob 过滤、遵守 `.gitignore`，并自动跳过二进制与超大文件。

### 内置 Git 工作流
- 直接调用系统 `git` CLI，配合常驻 `git cat-file --batch` 读取对象，与本地 hooks、凭据、签名、LFS、worktree 行为保持一致且不长期缓存对象。
- 支持变更面板、文件树状态着色、编辑器行号栏（Gutter）与概览标尺实时改动标记。
- 支持 **Side-by-Side / Unified** 双模式 Diff 视图（含行内词级高亮、未改动区域折叠），以及**按文件 / 按 hunk 暂存、取消暂存、丢弃改动**。
- 支持提交与 `--amend`、分支切换与新建、Fetch / Pull / Push 实时进度与取消、仓库与单文件提交历史（Log）、状态栏当前行 Blame 与侧栏全文件 Annotate。

### 主题与个性化
- 内置多套精选明暗主题（Tokyo Night、Tokyo Night Light、Catppuccin Mocha / Latte、Gruvbox Dark / Light、Nord、One Dark、Ayu Dark / Light 等），支持 `⌘K ⌘T` 实时预览切换。
- 支持在 `~/.config/vinner-editor/themes/*.json` 放置自定义主题并热加载。

---

## 快捷键

| 功能 | 快捷键 |
| --- | --- |
| 打开文件（支持多选） | `⇧⌘O` |
| 打开文件夹 | `⌘O` |
| 快速打开文件 / 命令面板（`>`） | `⌘P` |
| 保存 | `⌘S` |
| 关闭标签页 / 关闭窗口 | `⌘W` / `⇧⌘W` |
| 新建窗口 / 切换窗口 | `⇧⌘N` / `⌘\`` |
| 切换标签页 | `⇧⌘]` / `⇧⌘[` 或 `⌃Tab` / `⌃⇧Tab` |
| 文件内查找 / 替换 | `⌘F` / `⌥⌘F` |
| 工作区全局搜索 | `⇧⌘F` |
| 显示/隐藏侧栏 | `⌘B` |
| 聚焦文件树 / 在文件树定位当前文件 | `⇧⌘E` / `⇧⌘R` |
| 聚焦 Git 面板 / 开关底部 Git 工具窗口 | `⇧⌘G` / `⌘9` |
| Markdown 预览 / 分屏预览 | `⇧⌘V` / `⌘K V` |
| 切换颜色主题 | `⌘K ⌘T` |
| 打开配置文件 `settings.toml` | `⌘,` |

---

## 构建与安装

### 环境要求
- macOS 13.0+
- Rust 工具链（`rust-toolchain.toml` 已固定为 `1.100.0`）
- 系统已安装 `git`（用于内置 Git 功能）

### 本地开发与测试

```bash
# 运行全部单元测试与集成测试
cargo test --workspace

# 静态检查
cargo clippy --workspace --all-targets

# 开发模式启动（可传目录或文件路径）
cargo run -p vinner-editor -- .
```

### 打包安装 macOS `.app`

```bash
# 编译 release、打包 Vinner Editor.app 并安装到 /Applications
./scripts/package_app.sh --install

# 可选：同时生成 .dmg 安装镜像
./scripts/package_app.sh --dmg
```

安装后可在 Finder、Launchpad 或终端启动，也可创建 `ve` 命令行软链：

```bash
mkdir -p ~/.local/bin
ln -sf "/Applications/Vinner Editor.app/Contents/MacOS/vinner-editor" ~/.local/bin/ve
```

如需将 Vinner Editor 设为特定后缀（如 `json`、`jsonl`、`md`、`toml` 等）的默认打开方式：

```bash
./scripts/set_default_editor.sh json jsonl md toml yaml
```

### 内存与性能回归测量

```bash
# 测量单次启动时间、空闲 CPU 与 macOS phys_footprint
./scripts/measure_mem.sh .

# 运行多场景内存与空闲 CPU 回归套件
./scripts/mem_regression.sh
```

---

## 配置与数据目录

配置和会话文件默认位于 `~/.config/vinner-editor/`：

- `settings.toml`：编辑器配置（首次启动自动生成带注释的默认文件，修改后保存即热生效）。
- `session.json`：窗口、打开的标签页及布局状态持久化。
- `themes/*.json`：自定义 JSON 主题目录（支持热加载）。

默认 `settings.toml` 示例：

```toml
theme = "Default Dark"
ui_font_family = ".SystemUIFont"
ui_font_size = 16.0
mono_font_family = "Menlo"
mono_font_size = 15.0
tab_size = 4
hard_tabs = false
show_hidden_files = true
show_ignored_files = false
extra_ignore_globs = []
large_file_threshold_mb = 20
auto_save = true
auto_save_delay_ms = 1000
```

---

## 项目结构

核心逻辑与 UI 层解耦，workspace 包含 5 个 crate：

```text
crates/
├── core/    # UI 无关核心：文件树、FSEvents 监听、文档与多编码 I/O、大文件查看、模糊索引、设置与会话
├── git/     # UI 无关 Git 层：系统 git CLI 封装、porcelain v2 解析、cat-file --batch、hunk patch、log、blame
├── diff/    # UI 无关 Diff 层：基于 imara-diff / similar 的行级与词级 diff、Unified/Side-by-Side 布局、gutter 标记
├── search/  # UI 无关全局搜索：基于 ignore / grep-searcher 的并行检索、glob 过滤与结果裁剪
└── app/     # GPUI Kit 桌面应用：窗口管理、Dock 布局、标签页、Markdown 预览、Diff/Log/Blame 视图、主题与 IPC
scripts/     # 打包安装、默认编辑器关联、文件图标刷新与内存回归测试脚本
```

---

## License

Dual-licensed under [MIT](https://opensource.org/licenses/MIT) or [Apache-2.0](https://www.apache.org/licenses/LICENSE-2.0).
