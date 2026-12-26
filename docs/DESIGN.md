# eix — AI Agent 交互设计

> 状态：v0.4（2026-11-06）
> 定位：面向 vim / dwm / Arch 工作流的 coding agent；本文件是交互与技术契约，随实现修订。
> 名字：`eix`，取自欧拉公式 `e^{ix} = cos x + i·sin x`；加泰罗尼亚语中意为「轴」。
> v0.2 变更：命名统一为 `eix`（`g:eix_prompt` / `:Eix` / `eix pick`）；补充实测的 redraw/linegrid 契约；修正 `<leader>ac` 键位冲突；加入实现状态快照。
> v0.3 变更：README 收敛为项目级介绍；TUI 完整键位、工具/沙箱参考、扩展系统、HTTP/远程 attach 与实现清单合并为 §19–§20。
> v0.4 变更：键位、键位文案与配置模板统一到 §7 / §19.1 的单一来源；§16 的四个实现快照压缩为阶段结论表加设计转向；
> §20 只保留结论并链到细节章节。

## 目录

1. [目标与非目标](#1-目标与非目标)
2. [核心决策](#2-核心决策)
3. [架构](#3-架构)
4. [Session 模型](#4-session-模型)
5. [输入层：自研 Vim 风格编辑器](#5-输入层自研-vim-风格编辑器)
6. [布局与焦点](#6-布局与焦点)
7. [键位总表](#7-键位总表)
8. [Picker 规格](#8-picker-规格)
9. [审批与工作区](#9-审批与工作区)
10. [自动上下文管理](#10-自动上下文管理)
11. [事件与协议](#11-事件与协议草案)
12. [持久化](#12-持久化)
13. [通知](#13-通知)
14. [安全](#14-安全)
15. [风险](#15-风险)
16. [Roadmap 与演进史](#16-roadmap-与演进史)
17. [待定](#17-待定)
18. [命名](#18-命名)
19. [实现参考](#19-实现参考)
20. [实现状态](#20-实现状态)

> 阅读顺序：§1–§15 是设计与约束，§16 是里程碑与设计转向记录，§19 是操作 / 配置参考，
> §20 是当前实现清单与已知限制。三者冲突时以代码和 `crates/eix-core/src/protocol.rs` 为准。

## 1. 目标与非目标

**目标**

- 与 codex 同级的 coding agent（工具调用、补丁、审批、上下文管理）。
- 多 session 是一等公民：常驻、可 attach/detach、可并行、可模糊切换。
- 输入框是**自研的 Vim 风格编辑器**：常用 vim 键位与编辑语义，无子进程、无配置加载。
- fzf 式体验贯穿所有选择面：session、文件、命令、diff hunk。
- 与 dwm / tmux / rofi / dmenu / dunst 自然协作，不要求换工作流。

**非目标（v1）**

- GUI / Web 前端；多人实时协作；插件市场。

## 2. 核心决策

| 决策 | 选择 | 理由 | 代价 |
| --- | --- | --- | --- |
| 形态 | daemon + TUI/CLI 主前端，编辑器插件走协议 | session 需跨终端/崩溃存活；前端可替换 | 协议先行，工程量最大 |
| 语言 | Rust | 渲染性能、单二进制、类型化协议 | 开发速度慢于 TS |
| session | append-only 事件日志，SQLite 持久化 | rewind/fork/审计/搜索都是推论 | 需处理"工作区不可重放" |
| 多 session | pane 多开 + 全局 fzf picker + dwm 全局跳转 | 同屏并行与秒切并存 | pane 布局与焦点管理 |
| 输入 | 一个 client 一个内置模态编辑器，对准聚焦 pane | 零启动/按键延迟；模态语义自持 | 只覆盖常用 vim 子集 |
| 内核 | 从零手写 | 上下文与工具策略完全可控 | 工作量与质量风险 |
| provider | OpenAI 兼容为主，显式支持 Anthropic / Gemini 原生协议 | 一套 OpenAI adapter 覆盖 Ollama / vLLM / OpenRouter 等；`kind` 只为协议差异分叉，不为厂商写特例 | 各家非标准字段需归一 |
| leader | `<Space>`（可配置；输入框 normal / 转录区） | 单字母主要留给 vim；TUI 动作走 leader，少量窗口动作（`q`/`Z`/`<`/`>`/Tab）是 normal 默认 | insert 下 TUI 键不可用，全局键用 `Ctrl-*` / `F1` 补充 |
| 转录 | ratatui 自绘 + 对话式布局 + 可折叠块 | 流式 reasoning/工具/审批卡片可见，性能可控 | 需维护一套只读导航键位 |
| 审批 | propose → stage → apply | hunk 级审批才有意义；可回滚 | 需虚拟工作区/补丁暂存 |
| 上下文 | 内部自动管理的 context ledger | 不需要用户维护 | 中等额外工作量 |

## 3. 架构

```
┌────────────────────────── client (Rust / ratatui) ──────────────────────────┐
│  pane 1 (session A transcript)   pane 2 (session B transcript)              │
│  ┌────────────────────────────────────────────────────────────────────────┐ │
│  │ 全局输入条：内置模态编辑器（normal/insert/visual），随聚焦 pane 切换   │ │
│  └────────────────────────────────────────────────────────────────────────┘ │
│  statusline / tabline / overlays（picker、diff、context、help）             │
└───────────────▲──────────────────────────────────┬──────────────────────────┘
                │ 事件流（notifications）           │ 命令（requests）
                │  Unix socket / JSON-RPC           ▼
┌────────────────────────────── daemon (Rust / tokio) ────────────────────────┐
│ session registry · event log (SQLite) · agent runtime · context builder     │
│ tool exec · staging workspace · approval engine · provider adapters         │
│ worktree manager · notification bus · FTS index                             │
└─────────────────────────────────────────────────────────────────────────────┘
```

- daemon 首次调用自动拉起；client 崩溃/退出不影响运行中的 session。
- 协议传**结构化事件**（message delta、tool call、patch、status），不传渲染文本；为外部前端保留全部信息。
- 前端能力握手：`protocol: 1` + `capabilities`。

## 4. Session 模型

### 4.1 定义

一个 session = 持久化实体：

- **事件日志**：user/assistant 消息、工具调用、补丁、审批、状态变化、压缩。
- **工作区绑定**：cwd、可选 git worktree、branch、权限级别。
- **运行时**：正在跑的任务、后台进程、子 agent、待审批项。
- **元数据**：第一轮对话后由模型总结自动命名（保留英文词间空格、去标点、≤32 字符含空格；手动命名优先）、标签、pin、frecency。

### 4.2 状态机

```
idle ──submit──> running ──tool──> tool_running ──> running ──done──> idle
                   │                    │
                   ├──approval──────────> awaiting_approval ──respond──> running
                   ├──question──────────> awaiting_input ──submit──> running
                   └──error─────────────> error
```

状态符号：`○ idle`、`● running`、`⚠ approval`、`◐ waiting`、`✗ error`、`◌ paused`。
statusline 左侧对 idle / running 只显示图标：idle 为静态空心方块 `□`（数学证毕的 QED 符号），
running 为逐帧旋转的 opencode
风格盲文点 `⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏`（每帧 100 ms，约 1 秒一圈；有 session 运行时事件循环把 tick
缩短到 100 ms，避免动画卡顿）。

### 4.3 attach / detach / 所有权

- session 常驻 daemon；client attach 只是订阅 + 渲染。
- TUI / `chat` / `send` 未指定 session 时，按启动目录选择最近更新的 user session attach；
  当前目录没有 session 则新建。其他只读 CLI 命令找不到当前目录 session 时回退到最近 session。
- TUI 启动时按启动目录所属 workspace 从 `<data_dir>/workspaces.json` 加载 pane 状态；workspace
  在 Git 仓库内是仓库根目录（仓库内任意子目录和 linked worktree 都归到主仓库根），仓库外是当前
  目录的规范路径。退出（以及周期保存）时按每个 session / 协调者对话自己的 `cwd` 所属 workspace
  分组保存 pane 顺序、焦点与 layout，因此启动在 A 的工作区布局不会被记到 B，也不会从其他目录
  启动时恢复 A 的布局。`Ctrl-C` / `Ctrl-D` / `Z` / `/q` / `/exit` 退出时保存；
  `:q` / `:qa` / `:wq` / `:x` 或最后一个 pane 的 `/close` 退出时清除启动目录和当前 pane 的
  workspace 记录。`workspaces.json` 里其他 workspace 的未失效 session 在恢复时会按当前
  workspace 过滤。没有保存的 pane 状态时，启动先解析启动目录所属项目（必要时创建）并打开其
  协调者；记录为空或 session 已失效时回退到该目录最近更新的 user session；旧记录缺少
  layout，或旧格式（没有 `schema` 标记）里写着已删除的 `grid` 时按 fibonacci 处理。
  `[layout] enabled` 同时决定启用哪些 layout 和 `Space l` 的遍历顺序（大小写不敏感，`_` 可代替
  `-`）；保存的 layout 已被禁用时回退到列表中的第一个。显式 session 参数忽略保存的 pane、焦点
  与 layout。颜色主题也按同一 workspace key 存放在 `<data_dir>/prefs.json` 的 `workspaces`
  映射里；启动时优先用当前 workspace 的主题，没有时才回退到全局 `theme`。因此在 A 目录选的
  主题不会覆盖 B 目录。
- 同一 session 可被多 client 观察，但**只有一个输入所有者（controller）**。
- 所有者断开 → 自动转移给最早的 watcher；显式抢占用 `<leader>a C`（claim）。
- draft 由 daemon 持有，client 只是视图；所有权切换时重新加载 draft。
- 新建 session 在首次输入前只是空壳：TUI 在每条退出路径（`Ctrl-C` / `Ctrl-D`、终端 EOF、
  绘制或输入错误）对本次创建且无输入的空 session 调用 `session.delete_if_empty`；若退出时
  `session.create` 仍在途中，先等它返回拿到 id。daemon 用单条 SQL 原子检查“无事件、无草稿、
  无 worktree”后删除，避免污染历史列表；有草稿或 worktree 的 session 保留。空壳也不会写进
  `workspaces.json`，下次启动不会把它当成要恢复的 pane。

### 4.4 切换与去重

- 同一 client 内，一个 session 只在一个 pane 打开；picker 选中已打开的 session 时**聚焦该 pane**，不重复打开。
- picker 排序：attention（待审批/待输入）置顶，其余按 frecency。
- 支持多选 session → 一次打开多个 pane（`Tab` 选择，`Enter` 打开）。

### 4.5 fork / rewind

- **fork**：复制前缀到新 session，命名 `name~2`（源是协调者时改为 `worker · <project>~N`，因为 fork 永远是 worker）；header 显示 `name ← name~2`；只复制对话，不回退文件。
- **rewind**：`session.rewind {session_id, at_seq?, name?}` 先按 `at_seq`（`None` = 末尾）fork，再把工作区回滚到切点：
  daemon 在每个会改文件的工具调用前抓快照，rewind 时取 `seq >= at_seq` 的快照，按 seq **倒序**恢复（最新的先撤，才能回到更早的状态）。
- **诚实性约束**：事件日志不能重放工作区。rewind 是**尽力而为**：返回
  `RewindResult { restored, snapshots, files_restored, files_removed, files_missing, warnings }`，
  `restored = false` 表示有快照恢复失败或文件缺失；被保留策略 prune 的旧快照、快照上限之外的大文件、
  以及 eix 之外的改动都无法察觉，`warnings` 里逐条说明，绝不假装成功。
- busy 的 session 拒绝 rewind（`session_busy`）。
- **turn 级 revert**：`session.revert {session_id, at_seq}` 删除 `at_seq` 这一条提问及其回复，
  并只撤销该 turn 引入的文件改动；该 turn 不必是最后一条，后续 turn 及其文件改动全部保留。
  daemon 用该 turn 内的快照还原 pre-image，用「之后第一个提到该文件的快照」还原 turn 结束时的
  post-image，再把 `pre -> post` 的 diff 反向套用到当前文件；hunk 在当前文件里不再唯一匹配
  （后续改动重叠）时跳过并告警，绝不覆盖。对话通过 `events.undone` 隐藏，重新加载后仍是被删短
  的历史。被删的 user message 原文随结果返回，TUI 放回输入框供编辑。
  写文件前先抓整个工作区快照并记录 undo round，`/redo` 可恢复。旧 turn 的快照被 prune 后无法 revert。
- `/revert` 打开可搜索的用户输入历史 picker，选中某条后先确认，再调用 `session.revert`。
  包含 commit 的 turn 默认拒绝回退文件（`commit_in_window`），显式 `allow_commit_window` 才只删
  对话、不动文件；eix 永不改写历史。
- 已实现（2026-10-18）：`session.fork` 仅复制历史，`session.rewind` 组合 fork + 快照回滚；
  CLI `eix rewind [--session ID] [--at SEQ] [--name NAME]` 走 rewind，`F` / `f` 仍是纯 fork。
  fork 默认共享源工作区；只有显式 `worktree: true` / `--worktree` 才同时起 worktree（见下）。

### 4.6 worktree

- 默认绑定 cwd 并共享当前工作区。`eix new --worktree` 新建隔离 session；TUI 的
  `<Space>n` 在当前 session 有 worktree 时于同一 worktree 新建 session（新 session 只共享
  目录，不持有 worktree 标记），否则共享其 cwd，不创建新 worktree；`/new-worktree` /
  `<Space>W` 则把**当前 session** 移入
  `.worktrees/<slug>`，已有 worktree 时只提示、不重复创建。
  worktree 从**执行命令时 cwd 所在的分支**拉出，而不是固定从 `master`；`worktree.base`
  或 per-repo `base` 显式设置时覆盖。**eix 从不自动创建或切换分支**：没有 `worktree.auto`，
  首条 prompt 不会触发创建，`--shared` / 不传 `worktree` 始终共享工作区。
- repo 内 fork 默认共享源工作区；只有显式 `worktree: true` / `--worktree` 才建 worktree；
  `eix fork --shared` / `session.fork worktree=false` 显式共享。
- worktree 与 session 生命周期解耦：session 归档不自动删除 worktree，需显式确认。
- 已实现（2026-10-18）：`eixd/src/worktree.rs` shell out 给 git，`git worktree add -b eix/<slug> .worktrees/<slug>`；
  main repo 用 `git rev-parse --git-common-dir` 解析并 canonicalize（支持 subdir 和 linked worktree），
  `.worktrees` 已在快照排除表里；创建时也会写入 `.git/info/exclude`，避免未提交
  `.gitignore` 的仓库把 worktree 目录显示成 untracked 并卡住合并。删除走
  `eix worktree remove SESSION [--force]`（`session.worktree.remove`）：
  先算出主仓库，`git worktree remove [--force]`，成功后把 session cwd 重置回仓库根并清空 worktree 字段；
  工作区有未提交改动时 git 会拒绝，除非显式 `--force`（dirty 删除返回 `removed:false` 并给出提示）。

### 4.7 集成队列

- session 的 `pending → ready → syncing → rebasing → testing → merging → merged` 状态存在
  `session_integrations` 表；`retrying` 带 `next_retry_at` 和指数退避，不设硬 blocked。
- `eix ready`（`session.ready`）检查：无 turn、worktree 干净；默认
  `auto_commit = true` 会先提交 dirty worktree（设为 false 则要求先手动提交）。如果存在
  残留 rebase，用户侧 `ready` 会先把冲突/暂存内容备份到 `.git/eix/recovery/`、创建
  `refs/eix/recovery/<stamp>`，再 abort 并继续；agent turn 内调用 `ready` 且仍有冲突或
  暂存修改时则返回明确错误，要求先 `rebase --continue` 或 `rebase --abort`，避免误丢
  正在解决的冲突。agent turn 内也可以用无审批的 `ready` 工具提前置为 ready，队列会等
  turn 结束。
  默认 `auto_ready = false`，`/ready` 只由用户触发；显式设为 `true` 时才扫描空闲
  session（无 turn/审批/输入、草稿为空、至少一条 user message、worktree 干净，且
  `idle_secs` 内无更新）。
- 单个 daemon worker 串行处理队列：基分支是 session 创建时所在的分支；用
  `git worktree list --porcelain` 找到该分支实际 checkout 的 worktree（可能是主 worktree，
  也可能是用户自己的 linked worktree），在它干净时 `fetch` + `pull --ff-only`（本地 feature
  无 upstream 时跳过 pull），把 session 分支 rebase 到基分支，运行 `integration.test`
  （`auto` 识别 Cargo/npm/Go/Python/Make；也支持子目录项目，优先 session cwd 所属项目，
  多候选不猜；没有测试命令则拒绝合并），确认基分支 SHA 未变化后在**这个基 worktree** 里
  `merge --ff-only`。`push=false` 默认只更新本地基分支，不会自动合并 master；feature →
  master 由用户自己控制。worktree 在合并后保留。同一 feature 上的多个 session 串行合并，
  后合并者会 rebase 到包含前者的新 feature HEAD。
- 队列里程碑写为 `integration` 事件（queued / syncing / rebasing / testing / merging /
  merged / retrying / repairing），包含实际执行的 git / 测试命令和输出尾部；transcript
  和 `eix log` 可见，不进入 provider 的 chat context。
- rebase 冲突、测试失败、无测试命令、dirty base 或 merge 失败把错误注入 session
  （`repairing`），agent 在 worktree 内解决、跑测试、再次 `eix ready`，需要人工决定时可用
  `request_user_input`。失败发生在 agent 当前 turn 尚未结束时先标记 `repair pending`，等 turn 结束后
  再注入。`conflict_repair=false` 时只重试并通知。
- 连续失败达到 `notify_after` 发 `integration.attention`；`pause_after>0` 时暂停等待
  `integration.continue`；同一错误连续 3 次也会自动暂停，避免重复无效重试。
- 残留 rebase 是 recoverable 状态，而不是硬 blocked：`ready`、队列尝试、repair watchdog
  和 daemon 重启都会先备份（patch、变更文件副本、`refs/eix/recovery/<stamp>`）再 abort；
  `conflict_repair=false` 的冲突重试同样先清理 rebase。daemon 重启时把遗留的 active 行
  恢复成 `retrying`，避免队列永久卡住。

## 5. 输入层：自研 Vim 风格编辑器

这是交互的核心。输入框**不启动子进程、不加载用户 Neovim 配置**，而是 `eix-tui` 内的
一个模态编辑器（`crates/eix-tui/src/tui/editor.rs`），按键直接改本地 buffer。只实现写
prompt 需要的常用 vim 子集，换取零启动成本与零按键往返。

### 5.1 模式与按键

| 模式 | 进入 | 主要按键 |
| --- | --- | --- |
| insert | `i a I A o O` / 聚焦输入框 | 文本输入、`Backspace`/`Delete`、方向键、`Home`/`End`、`Tab`（4 空格）、`Ctrl-w/u/k/a/e`；`Ctrl-J` / `Shift-Enter` / `Alt-Enter` 换行；`Ctrl-V` 粘贴系统剪贴板（图片直接作为附件）；`Enter` 提交 |
| normal | `Esc` | `h j k l w W b B e E 0 ^ $ gg G f F t T ; ,`；`d c y` + motion / `dd cc yy` / `iw aw`；`x X D C s S r ~ J p P u Ctrl-r`；`v`/`V`；`Tab` 正向循环 Chat → Plan → Build → Auto → Full，`Shift-Tab` 反向循环 |
| visual / v-line | `v` / `V` | 同 normal 的 motion；`d x y c p ~ o`，选区反色 |

- 计数（`3w`、`2dd`）、preferred column（`j/k`）、`;`/`,` 重复 find 均按 vim 习惯实现。
- 撤销是快照栈：一次 insert 会话、一次 `dd`/`p` 各算一步；`u` / `Ctrl-r`。
- 未命名寄存器保存最近一次 yank/delete；`p`/`P` 区分字符与整行；寄存器为空时读取
  系统剪贴板（鼠标选中的转录文本可直接粘贴），且外部粘贴不覆盖内部寄存器。
  `y`/`yy`/`Y`/visual `y` 以及删除（`dd`/`dw`/`D`/visual `d`）同时自动写入系统剪贴板
  （native helper，失败时 OSC 52）；`c` 与字符级删除（`x`/`X`/`Backspace`）只进寄存器。
- leader 前缀默认 `<Space>`，可通过 `[keys].leader` 修改；输入框 normal 与转录区共用同一映射：
  `n` 新建 session 并开新 pane（当前 session 有 worktree 时复用）、`W` 当前 session 移入 worktree、
  `o` 打开 session picker（已打开的 session 直接聚焦其 pane，否则放进新 pane；只列普通/worktree
  session，不列子 agent）、`f` 文件、
  `s` 文件内容（类似 rg）、`c` colorscheme、
  `g` git（worktrees + branches）、`h` 用户输入 timeline、
  `b` 进程、`a` 审批 inbox、`x` 取消、
  `v`/`t`/`r`/`l` 布局。单字母默认留给 vim；转录区裸
  `q` 关闭当前 pane（最后一个 pane 保持打开），裸 `Z` 退出，保留 `i`（聚焦输入框）、
  `j/k`/`g/G` 等导航、`/`/`?`/`#` 当前对话搜索和 `Ctrl-P`。
- 全局 / TUI 动作和 leader 组合都可通过 `[keys]` 覆盖；配置某个动作会替换它的默认绑定，
  不会保留旧键作为别名。值可以用逗号分隔多个键，例如 `quit = "Ctrl-c, Ctrl-d, Z"`；leader 组合写成
  `new_session = "leader n"`。裸字母对 normal / 转录区动作安全；可配置为全局的动作
  （`quit`、`help`、`sessions`、`models`、`timeline`、`cycle_reasoning`、`tab_N`）配成裸字母时
  自动降级为 normal / 转录区专用。overlay 内部导航键固定。
- 输入框 normal 模式复用转录区的 TUI 动作：leader、`/`/`?`/`#` 当前对话搜索、翻页/滚动和
  `[keys]` 绑定行为一致；`j/k` 行移动、`Tab` / `Shift-Tab` 循环执行模式等 vim/编辑器键仍归输入框。
- `<` / `>`（即 `Shift+,` / `Shift+.`）在转录区和输入框 normal 模式线性切换上一个 / 下一个 pane。
- 在转录区和输入框 normal 模式，1 秒内连续按两次 `Ctrl-W` 聚焦下一个 pane；最后一个 pane 会回绕到第一个。
  insert 模式的 `Ctrl-W` 仍用于删除前一个词。
- `Ctrl-J`/`Ctrl-K` 上下翻转录历史（`j`/`k`、`3j`、`dj`、`↑`/`↓` 是草稿内行移动）。
- 输入框 normal 模式与转录区的 `Tab` 按 Chat → Plan → Build → Auto → Full → Chat 正向循环，
  `Shift-Tab` 反向循环（Build → Plan → Chat → Full → Auto）。`/perm` 仍打开完整 picker 直接选择某个模式。输入框下方 statusline 左侧显示当前模式；本地立即更新以支持
  连续切换，daemon 的 session 事件负责最终校正。
- `Esc`：insert/visual → normal 并保持焦点；normal 下 500ms 内再按一次回到转录区。
- `Enter` 在 insert 提交；normal 模式把当前 pane 的 session 提到第一位。
- `@`（insert，行首/空白后）打开文件 picker；`<Space>o` / `<Space>h` 在 normal / 转录区打开
  session picker / 用户输入 timeline；`<C-g>` 切换 git 窗口。
- picker：`Ctrl-J`/`Ctrl-K`（或 `↑`/`↓`）上下选择。
- 不再有 `[input] backend` / `minimal` 配置，也没有外部编辑器回退路径。

### 5.2 buffer 与 draft

- 一个 client 一个 buffer，随聚焦 pane 切换；切换时先保存旧 session 的 draft，再
  `draft.get` 回填新 session。
- 编辑变化在 200ms tick 内同步到 `draft.set`（只写真实变化）；提交失败会把 draft 放回。
- 粘贴：TUI 启动时开启 bracketed paste，终端把整段粘贴作为一次事件送达，`\r\n` / `\r` 归一为 `\n`
  后整段插入输入框；粘贴文本里的换行不会变成 `Enter` 提交，命令行打开时换行折叠为空格。
  `Ctrl-V` 也会读取系统剪贴板，剪贴板里是图片时存成附件而不是文本；终端拦截了 Ctrl-V 只发空粘贴事件时同样适用。normal 模式裸 `Ctrl-V` 仍是块选择，`p` 在没有寄存器内容时按同样的规则粘贴。

### 5.3 输入条布局

```
╭───────────────────────────────────────────────────────────╮
│   把登录改成 JWT，并补测试                               │
│                                                           │
│                                                           │
╰───────────────────────────────────────────────────────────╯
 N · Build · ○ · deepseek-v4.1-flash · deepseek · medium     ~/git/eix · master
```

- 默认 3 行内容 + 上下边框（共 5 行）；短终端优先让给转录区；长草稿最多到 10 行内容
  （总 12 行）后开始滚动。
- 输入框只保留正文和边框，不再有底部信息行；拒绝理由会临时占用顶部边框，错误则显示在
  居中的浮动对话框里，按 `Esc` / `Enter` / `q` 关闭。
- 输入框下方保留一条 Vim 风格 statusline：左侧依次是 `N/I/V/VL · SessionMode · <状态图标> ·
  模型 · provider · reasoning`（模式徽标 `I` 绿 / `N` 蓝 / `V` 琥珀，命令行激活时显示 `C`；
  失焦时降低对比度；
  Chat 青色、Plan 琥珀、Build 蓝色、Auto 淡橙、Full 粉红；idle 显示 `□`（turn 已结束），用户还没看过的
  完成 pane 用橙色，看过之后转为绿色；running 显示蓝色的盲文点旋转动画，其他状态显示符号和状态名；
  四处（statusline、pane 标题、tab、session picker）共用同一套图标配色；五种模式固定 5 列宽
  （Build 最长），切换时状态栏不位移）。
  右侧靠右显示 `cwd（~ 缩写） · git 分支`；
  worktree/图片数、运行中的 integration 状态，以及多 pane 时的 `当前/总数`、排队数和 attention
  数在空间允许时出现在中部或右侧，变窄时优先保留 cwd/branch。只有没有其他可见反馈的失败、
  后台 attention、复制确认和 `/reload` 完成使用右上角浮动通知；单条约 1.5–3 秒，最长 3 秒。
  多条同时存在时逐条堆叠，最新消息立即显示，不设置最低等待时长。成功的命令反馈（`/reload`
  除外）、进度和 picker/弹窗内容不再重复通知，因此状态栏不会随命令消息跳动。
- 终端高度足够时，statusline **下方**常驻一行空白命令行；normal 模式按 `:` 激活并显示
  `:` 前缀 + 文本 + 光标，`Enter` 执行；`Esc` 先收起命令菜单并保留输入，再按一次关闭命令行；
  `↑`/`↓` 浏览历史，`Tab` 显示并补全命令名；
  菜单打开后 `Ctrl-J`/`Ctrl-K`、`Ctrl-N`/`Ctrl-P` 上下选择匹配项，`Enter` 执行选中项。命令行接受 `/命令`
  的同一套名字（不带 `/`），并额外支持 `:q` 关闭 pane、`:qa` 退出、`:w` 保存草稿、
  `:wq`/`:x` 保存并关闭、`:!cmd` 执行 shell、`:r!cmd` / `:r !cmd` 读取输出并插入输入框。
  shell 走与 prompt `!` 相同的沙箱、快照和只读限制；命令行打开时不改动 prompt 草稿；insert / visual 模式里的
  `:` 仍是普通字符。
- 输入框底边保持普通边框，不挂模式徽标，也不堆叠快捷键提示。
- 正文左侧留 1 格内边距；不再显示 `❯` 输入槽和占位文案，空输入时只保留光标。
- 视觉选区逐字符判断并反色渲染；终端光标跟随实际字符位置。

### 5.4 Neovim 插件（外部实现）

eix 不内置 Vim/Neovim 前端，也不管理 buffer、窗口或键位。Neovim 插件是普通 daemon client：
通过 Unix socket（或 TCP + token）说同一套换行 JSON-RPC，自己决定怎么渲染和交互。

- 协议、常用请求/通知、重连补洞和最小 Lua 传输层见 [`docs/nvim.md`](nvim.md)。
- 插件用 `session.subscribe` 只订阅自己的 session，用 `session.events` 补历史，用
  `message.delta` 做流式刷新；`stream.lagged` 表示需要补拉。
- 每个 nvim 进程是独立 client，共享同一 daemon；daemon 串行化同一 session 的 turn，忙时拒绝。
- eix 仓库不再包含 `eix nvim` 命令或内嵌 Lua 前端；是否发布独立插件由插件作者决定。

## 6. 布局与焦点

- pane 树：水平/垂直分割，每个 leaf 显示一个 session 的转录。
- 布局模式：`horizontal`（单列，第一个 pane 固定占 55% 高度；pane 超过 5 个
  时只渲染第一个 pane + 后续 4 个，其余隐藏，焦点移入隐藏 pane 时窗口滑动；空间不足时压缩为
  标题行/单行内容，不退回 tabby）、`tabby`（输入框
  上方显示 tab，只渲染当前 session；每个 tab 前带该 session 的状态图标，运行中的 tab 显示
  旋转 spinner，所以后台 session 的进度不用切过去也能看到）、`fibonacci`（默认；左/上/右/下循环切分的螺旋分屏，每次按 50% 对半切分，不显示 tab）、
  `fibonacci-diagonal`（另一种 fibonacci 分屏：每刀取剩余矩形的左上 50%，pane 向右下收缩）、
  `grid`（居中网格：`ceil(sqrt(n))` 列，最后一行不足时整体右移居中）、
  `stack-hori` / `stack-vert`（顶部一个 master pane 占 50% 高度，其余 pane 在下方按行 / 列均分）、
  `buttom`（`stack-vert` 的上下翻转：master 仍为 pane 1，但占据底部 50% 高度，其余 pane 在上方排成一行）、
  `hacker`（dwm 风格的层叠卡片：每块占窗口 4/5 宽高，最新 pane 在左上偏移处，其余向后下方逐级错开，
  放不下的卡片落到中央；focused pane 始终画在最上层）。用 leader
  `<Space>v/t/r/d` 切换，`<Space>l` 按 fibonacci → fibonacci-diagonal → grid → stack-hori → stack-vert →
  buttom → hacker → tabby → horizontal 循环；`fibonacci-diagonal` / `grid` / stack 布局没有直接快捷键。`Ctrl-1` … `Ctrl-9` 聚焦第 N 个已打开 session，
  在 `tabby` 下即切换到第 N 个 tab。TUI 启动时请求 kitty 键盘协议（CSI-u），否则传统终端
  会把 `Ctrl-2`/`Ctrl-3` 等编码成 NUL/Esc，也分不清 `Shift-Enter` 和 `Enter`（tmux 里需要
  `set -s extended-keys on` 才会转发 CSI-u）；不支持该协议时用 `<` / `>` 或 `Ctrl-W Ctrl-W`
  移动焦点，换行用 `Ctrl-J` 或 `Alt-Enter`。
- session 顺序：`views` 是稳定顺序（可视为双向链表），pane 打开后保持位置。发送任务、turn
  完成、等待审批/输入都不会移动 session；焦点只改变当前节点，不改变 `views` 顺序。
  normal 模式按 `Enter` 会把当前 pane 的 session 主动提到第一位；用 `<` / `>`（`Shift+,` /
  `Shift+.`）或 1 秒内连续两次 `Ctrl-W` 在前后节点间移动，`Ctrl-1` … `Ctrl-9` 直接跳到对应 session。
- 不再有独立顶部 header 行，输入框也不再有底部信息行；输入框下方保留一行 statusline，
  左侧按 `N/I/V/VL · SessionMode · 状态图标 · 模型 · provider · reasoning` 排列，右侧靠右显示
  cwd（`~` 缩写）和 git 分支；worktree/图片数、运行中的 integration 状态、pane 位置、prompt
  队列和 attention 信息在空间允许时出现在中部或右侧，变窄时优先保留 cwd/branch。只有没有
  其他可见反馈的失败、后台 attention、复制确认和 `/reload` 完成显示在右上角浮动通知中，
  多条可同时堆叠、最新一条在上方，不占用 statusline 中部。
- 焦点：`<` / `>`（`Shift+,` / `Shift+.`）线性切换 pane；转录区按 `i` 聚焦输入并进入 insert；
  `Ctrl-1` … `Ctrl-9` 直接跳到对应 session。协调者顶部 worker 磁贴条内容固定 4 行（加边框共
  6 行），默认占满 pane 内宽：最多 5 个 worker 时按数量平分列宽，超过 5 个时每列固定 1/5 宽度，
  用 `[` / `]`（或磁贴条上的滚轮、触摸板横向滚动）左右滑动；全部放得下时不移动。聚焦 pane 使用
  更亮的虚线边框、聚焦 session 名加粗并带下划线；非聚焦 pane 保持低对比实线灰，attention 仍用警示色。
  后台 session 的 turn 正常结束时，其 tab / pane 标题改用成功色并追加 `•`，直到用户聚焦该
  pane 才清除；失败和取消不置位（分别由 attention 标记和用户主动中断表达）。
- `Esc`：insert/visual 下先回到 normal 并保持输入框焦点；normal 模式下 500ms 内连按两次才把
  焦点交回转录区（已实现）。
- 输入条默认显示 3 行内容（加边框共 5 行；短终端优先让给转录区），长草稿会向上生长到
  10 行内容（总 12 行），让长命令和换行文本尽量完整可见；超过上限后在框内滚动。
  左侧不再有常驻 session 栏，session 只经浮动 picker 打开。
- 输入条复用转录区的圆角面板与低对比度调色：正文左侧留 1 格内边距；底边保持普通边框，
  模式徽标、`Plan/Build`、执行状态、模型/provider/reasoning 和 cwd/分支都在下方 statusline，
  不堆叠快捷键提示或占位文案。`/` 补全菜单使用同一套面板样式，选中行整行高亮。

## 7. 键位总表

> 本节是键位的唯一权威来源：内置编辑器与转录区共用一套可配置键位；leader 前缀默认 `<Space>`，
> 可用 `[keys].leader` 修改（下表 `<Space>` 即 leader）。prompt 命令与审批卡片键见 §19.1，
> picker 键见 §8，编辑器 motion / operator 见 §5。

**分层规则**：全局键（`F1`、`Ctrl-*`、`Esc Esc Esc`）在任意焦点可用；窗口动作（`q`、`Z`、`<` / `>`、
`Ctrl-W Ctrl-W`、`Tab`、`Shift-Tab`）是 normal / 转录区默认键；其余 TUI 动作统一走 leader，
单字母留给 vim 编辑。insert 模式下 TUI 键不可用。

**全局与窗口**

| 键 | 行为 |
| --- | --- |
| `F1` | 任意模式：打开/关闭可搜索帮助（已打开时再次按下关闭） |
| `<C-t>` | 任意模式：reasoning low → medium → high → low（默认 medium） |
| `<C-m>` | 任意模式：切换听写（同 `/voice`）；按住说话需在 `[keys] voice` 显式绑定（如 `Space m`） |
| `<C-/>` / `<C-_>` / `<C-7>` | 任意模式：模型 picker |
| `Ctrl-1…9` | 聚焦第 N 个已打开 session（`tabby` 下为第 N 个 tab；需 kitty 键盘协议；`Ctrl-7` 通常留给模型 picker） |
| `<` / `>` | 转录区 / 输入框 normal：上一个 / 下一个 pane |
| `Ctrl-W Ctrl-W` | 1 秒内连按两次：聚焦下一个 pane，最后一个回绕到第一个 |
| `Esc Esc Esc` | normal 模式：中止运行中的 turn，或进入转录区 |
| `q` | 转录区 / 输入框 normal：关闭当前 pane（最后一个 pane 保持打开） |
| `Z` | normal / 转录区：退出 |
| `Ctrl-C` / `Ctrl-D` | 任意模式：保存草稿并退出 |
| `<Space>v` / `t` / `r` / `d` | horizontal / tabby / fibonacci / hacker 布局 |
| `<Space>l` | 循环 fibonacci → fibonacci-diagonal → grid → stack-hori → stack-vert → buttom → hacker → tabby → horizontal |
| `<Space>c` | colorscheme picker（实时预览；`Enter` 应用，`Esc` 还原） |
| `<Space>x` | 取消当前 turn |
| `<Space>a` | 跨 session 审批收件箱 |

**leader 入口（picker / 窗口）**

| 键 | 行为 |
| --- | --- |
| `<Space>o` | session picker：已打开则聚焦，否则开新 pane |
| `<Space>n` | 新建 session（有 worktree 则复用） |
| `<Space>W` | 把当前 session 移入新的 git worktree |
| `<Space>f` | 工作区文件 picker（插入 `@path`） |
| `<Space>s` | 内容 picker：搜索 workspace 文件内容，插入 `@path:line` |
| `<Space>w` | 切换 `/stats` 侧栏（不抢键盘焦点） |
| `<Space>m` | 按住听写，松开停止并转写（无按键释放事件时退化为按一下开、再按一下关） |
| `<C-g>` | 切换 git 变更窗口：整个 frame 换成四个 band（files / branches / commits / stash）加 diff 预览；files 面板里 `Space` 与 lazygit 一样是 stage 开关（已全部暂存则取消暂存，否则暂存剩余部分，`u` 仍可单独取消暂存） |
| `<Space>h` | 当前 session 的 user-input timeline |
| `<Space>b` | 后台进程列表 |

**输入条（内置编辑器）**

| 键 | 行为 |
| --- | --- |
| `<CR>` | insert 提交（turn 运行中进入 prompt 队列）；normal 把当前 pane 的 session 提到第一位 |
| `<C-j>` / `<S-Enter>` / `<M-Enter>` | 换行（仅 insert）。`<C-j>` 不依赖终端扩展；`<S-Enter>` 需 kitty 键盘协议（tmux 下还需 `extended-keys on`），`<M-Enter>` 走传统 ESC 前缀；`<C-Enter>` 等同 `<CR>` 发送 |
| `@` | 文件 picker（行首/空白后） |
| `Esc` | insert/visual → normal；normal 下 500ms 内再按一次：有 turn 在跑时中断它，否则回到转录区 |
| `:` | normal：激活 statusline 下方的命令行（补全、历史与 `:!cmd` / `:r!cmd` 见 §5.3） |
| `/` / `?` / `#` | normal：在当前 session 对话中搜索（`/` 向前，`?` / `#` 向后）；`n` / `N` 跳匹配，`Esc` 清除高亮 |
| `Ctrl-J` / `Ctrl-K` | normal：浏览已提交的 prompt 历史（newer / older） |
| `Ctrl-P` | normal / insert / 转录区：命令面板（按常用 / 功能分组；插入模式也不会改草稿） |
| `Tab` / `Shift-Tab` | normal：Chat → Plan → Build → Auto → Full 循环 / 反向循环 |
| `j` / `k` | normal：在草稿内上下行移动（`3j`、`dj`、方向键同样可用） |
| `i a I A o O x X D C s S r ~ J p P u C-r` | 常用 vim 编辑 |
| `d c y` + motion / `dd cc yy` / `iw aw` | 操作符 |
| `v V` + `d x y c p ~ o` | visual |

**转录区**

| 键 | 行为 |
| --- | --- |
| 鼠标左键 / 右键 / 滚轮 | 聚焦 pane；拖拽选择转录文本并在松开时自动复制（右上角 `Copied N chars`）；点击 `Thinking` / 工具块折叠或展开；点击用户消息打开 revert / rewind / fork 菜单（每行可直接点击）；协调者顶部的活跃 worker 磁贴显示当前工具与耗时，hover 高亮，点击在新 pane 打开该 session；worker 多到当前 pane 宽度放不下时，在磁贴条上滚动滚轮可左右滑动；滚轮滚动转录 |
| `j/k`、`PgUp/PgDn`、`<C-u>` / `<C-f>` / `<C-b>`、`gg/G` | 滚动（`Ctrl-D` 保留给退出） |
| `/`、`n` / `N` | 搜索 transcript |
| `za`、`zR` / `zM` | 折叠当前 / 全部 |
| `y` / `Y` / `v` | 复制当前块 / 整条消息 / 可视选择 |
| `gf` / `gx` | 打开路径 / URL |
| `i` | 聚焦输入框并进入 insert |

## 8. Picker 规格

统一的 `查询 → 过滤 → 预览 → 动作` overlay，provider 可插拔：

- 规划：sessions / files(`@`) / grep（文件内容） / history / commands / models / git（worktrees + branches）/ diff hunks / context items。
- 已实现（2026-10-18，统一 picker 体系）：
  - TUI 用单一 `Picker`（`kind` + `query` + `selected` + `items`）承载所有 provider，左侧列表、右侧预览。
    session 的预览会随选中项通过 `picker.preview` 拉取最近对话（you / assistant / tool / error）；
    session picker 只列普通 session 和 worktree session，`origin = agent` 的子 session 不进入列表，
    只能从父 transcript 的 subagent 卡片打开；child transcript 底部提供可点击的
    `← parent agent`；`/subagents` 在父 session 有子 agent 时打开实时 subagent picker
    （按名字搜索，右侧预览 child 事件、工具调用/结果、流式 thinking 和 answer，`Enter` 在
    pane 中打开 child session），没有子 agent 时回退到并发上限 picker；worktree 标记 `⑂` 单独占一列，
    紧跟 session id 前；
    files 的预览按需读取文件内容并加行号，超过 64 KiB 或 400 行时截断，避免初始列表携带大 payload；
    grep 的预览直接使用匹配行（含 `path:line`），查询防抖后由 daemon 做大小写不敏感的字面量搜索。
  - 入口：`<Space>o`（sessions，已打开则聚焦，否则开新 pane）、`<Space>h`（timeline）、
    `<Space>f`（files）、`<Space>s`（grep，文件内容）、`Ctrl-P`（commands，命令面板；转录区、输入框
    normal 与 insert 模式都可用）、prompt 内 `@`（files）、`/grep [query]`、`Eix pick` 经独立前端选择；
    git 变更窗口走 `<C-g>`；worktrees / branches picker 没有斜杠命令和默认按键，需要时把
    `git` action 绑到某个键。
  - provider 由 daemon 的 `picker.query {kind}` 提供：`files`（workspace 相对路径）、`images`
    （按 png/jpg/jpeg/gif/webp 过滤的 workspace 图片，默认最多 5000 行）、`grep`
    （大小写不敏感的字面量内容搜索，返回 `path:line`，跳过二进制/派生目录/4 MiB 以上文件）、`git`
    （worktrees + branches，worktree 行在前，detail 标注 `worktree` / `branch`）、`worktrees`
    （`git worktree list --porcelain`）、`branches`（`git branch`）、`context`（值为 entry id）。
    默认 500、上限 5000；跳过 `.git` / `target` 等派生目录。
  - 动作：files → 在 prompt 光标处插入 `@path`；grep → 插入 `@path:line`；git → 插入 worktree 路径或分支名；sessions → 切换/新 pane；
    commands → 执行（session / files / grep / git /
    processes / approvals / new / fork / abort / help / q）。
- 已补（2026-11-25）：prompt 里 `\@` 插入字面 `@`（行首/空白后的 `@` 仍开文件 picker）；
  文件 / 图片 / grep / skills / session picker 用 `Tab` 勾选，`Enter` 一次插入多个 `@path`，
  或为勾选的 session 各开一个 pane（已经打开的 pane 不重复开）。`Tab` 不占用空格，所以
  文件名和 grep 查询里的空格仍可正常输入。
- 已实现：daemon 的 files picker 按 `picker-frecency.json` 排序，TUI 在空查询时保持该顺序；
  右侧文件预览用 syntect 语法高亮。
- 已补（2026-11-25）：picker 查询以 `#` 开头时，去掉 `#` 后正常模糊过滤，并在每行右侧显示
  匹配分数（例如 `#main`）；grep / plugin 的查询仍由 daemon 排序，`#` 按字面量处理。
- 仍待做：外挂 `agent pick`/`fzf`。
- 已补（2026-11-06）：`/diff` 的 hunk 行——每个文件行后跟它的每个 hunk 行，`Space` 勾选、
  `Enter` 把选中的 hunk 一并 `git apply --cached`（`/diff staged` 则反向着取消暂存）。
  同一个 picker 里勾选方向不能混用；勾选行消失时拒绝执行而不是悄悄少暂存。
- 已补（2026-10-19）：`/model` 打开客户端生成的模型 picker（含 `id#variant` 行），
  `/agents` 打开 primary agent picker；两者都复用同一个 overlay，数据来自
  `model.list` / `agent.list`，选中后发 `session.model` / `session.agent`；`/model-plan`
  复用同一个模型 picker，选中后发 `session.plan_model`。
- 已补（2026-10-22）：`[providers.<name>]` 注册多个 OpenAI 兼容 provider；恰好一个
  设置 `default = true`，表名即模型选择前缀。`model.list` 并发拉取每个 provider 的
  `GET /models`，失败只降级为该 provider 的 warning，默认 provider 的 model /
  `[[models]]` 始终保留。健康结果缓存 5 分钟，有失败时 30 秒后重试，`/reload` 清空缓存。
- 已补（2026-10-28）：`/model global [id]` 与 `eix model use` 设置 **daemon 运行时默认模型**
  （不写回配置），`/model global default` 恢复；原来的 `/model` 仍只 pin 当前 session。
  `model.list` 附带 `default_model` 和每个 provider 的认证来源，前端能在发请求前解释
  “缺少凭据”。
- 模糊匹配用 `fuzzy-matcher`（skim 算法）；不做自研打分。

## 9. 审批与工作区

### 9.1 执行模型

- **propose → stage → apply**：agent 的写操作先进入 staging 视图（补丁/影子目录），用户批准后才落到真实工作区。
- agent 的读操作看到的是 `真实工作区 + 已 stage 改动` 的合并视图，避免"自己改了什么自己不知道"。
- shell 命令无法 stage：写操作走审批门禁 + 执行前快照（git stash 或目录快照），风险等级单独标注。
- 只读 shell 命令（`grep` / `rg` / `fd` / `find` / `cat` / `head` / `tail` / `wc` /
  `ls` / `stat` / `diff` / `uniq` / `tr` / `cut` / `sed -n` / 纯 `print`/`printf` 的
  `awk` / `git status` 等）由统一风险分析判为 `ExecSafe`，不弹审批、不抓快照。
  工作区内的 `cd` 也直接放行；离开工作区、动态目标或 `cd -` 仍询问，避免后续相对路径
  被误判为工作区内读取。`env` / `timeout` / `nice` / `command` 等包装器只按实际执行的
  命令判断，只有 `sudo` / `doas` 额外计入提权；`env` 设置 `PATH` / `LD_PRELOAD` /
  `GIT_*` 等可改变命令查找、动态加载或工具配置的变量时仍视为动态环境，普通 `FOO=1`
  不影响。`xargs` 仅在内层是 `wc` / `ls` / `stat` 等只报告名称、元数据或计数的命令时
  放行，内容读取器和 `-a` / `--arg-file` 保持询问；例外是下一段是 `wc` 的计数管道，
  `xargs cat` / `head` / `tail` / `grep` / `strings` / `od` 只把内容交给计数，不输出原文。

  `< file` 记为输入读取，`> file` / `>> file` 才记为写入。命令替换 `$(...)` / 反引号
  递归分析内部命令；内部安全时允许，但替换结果作为路径、脚本、`cd` 目标、`xargs`
  内层命令，或作为非纯输出命令的普通参数（可能变成 `git` / `date` / `grep` 的选项）
  时仍走动态目标审批。静态 `for` 循环（工作区内的字面量/通配符列表）会先展开再逐条
  分析，`n=$(...)` 等小写局部赋值按无副作用赋值处理，`printf -v` 只信任小写局部变量
  名；绝对外部路径、`..`、隐藏文件通配符、嵌套控制流、首段无字面前缀的通配符（如裸
  `*.rs`）以及循环体内的未知/写入命令仍询问。动态列表
  `for f in $(...)` 只在列表恰好是一个未加引号的命令替换、生成命令本身可放行，且循环体
  只把变量用于输出/测试或带字面相对前缀的路径（如 `"./$f"`）时展开；命令替换的分词
  可能产生以 `-` 或 `/` 开头的片段，因此 `cat "$f"` / `sort "$f"` 仍保持询问。生成命令
  只接受工作区路径列表（`find` 工作区路径、`git diff --name-only`、`git ls-files`、
  `git ls-tree -r --name-only`、`rg --files` / `-l`）和保持整行的 `grep` / `head` /
  `tail` / 简单 `sort` 过滤；写入、网络、secret、外部读取、未知生成命令、带引号/多词
  列表、循环体写入或把输出送入 `sh` / `xargs` 等执行器时仍询问。重定向、
  后台运行、子 shell、`find -exec` / `-delete` / `-files0-from`、`rg --pre`、`fd -x`、
  `sed -i`、`awk` 的 `system`/重定向、`date -s`、`ss -K`、`sort -o` / `-T` /
  `--files0-from`、`diff --paginate`、`xxd` / `uniq` 的第二个文件参数、`wc` / `du
  --files0-from` 以及所有未知命令仍按风险处理（unknown 默认 ask），避免被 shell 语法
  绕过。`jq` 读取 `env` / `$ENV` 视为 secret 读取并硬拒绝，`jq -f` / `--from-file` 等
  外部脚本保持询问。构建命令判为 `ExecSandboxed`，优先在沙箱内执行。

### 9.2 审批 UI

内联卡片（已实现，选项式 picker）：

```
⚠ exec_command: cargo test                     [shell]
- [x] Approve  ★ recommended
- [ ] Review diff
- [ ] Open file
- [ ] Deny
- [ ] Deny with reason…
Ctrl-J/K or j/k select · Enter confirm · 1-9 jump · y/n · x abort
```

- 卡片把动作排成 Markdown checkbox 列表（`- [ ]` / `- [x]`），`[x]` 是当前高亮项（单选），
  首个选项是推荐项；`Ctrl-J`/`Ctrl-K`（或 `j`/`k`、`C-n`/`C-p`）移动、
  `Enter` 执行、`1-9` 直选。卡片键盘在 prompt/transcript 聚焦以及 `tabby` 布局下都优先路由给
  卡片。`y`/`n` 仍是批准/拒绝快捷方式，
  `d`/`e`/`o`/`r` 也保留。
  shell 审批显示完整命令行（按卡片宽度换行），而不是 daemon 摘要里的截断版本。
- `e`：把 staged 的新内容写到临时文件，交给 `$VISUAL`/`$EDITOR`，保存后走
  `patch.revise` 重算 diff/hunks 再审批（工作区在此前不动）。
- `o`：在编辑器里打开工作区中的真实文件（仅查看/对照；写操作仍走审批）。
- `r`：输入拒绝理由，随 `approval.respond` 记录并回传给模型。
- 风险级别：`exec_command` → `[shell]`，`apply_patch` → `[workspace-write]`，
  `spawn_agent` → `[agent]`，只读工具 → `[read]`。
- `Space a` 打开跨 session 审批 inbox；`eix approvals [--json]` 是无头等价物。

全量 diff 视图（`d`）：

- 左右分栏：左侧旧文件、右侧新文件；行号与 `-`/`+` 标记分列，增删行带绿/红背景。
- syntect 按目标文件扩展名选择语法；深色/浅色主题分别使用对应的高亮配色。
- `[`/`]`（或 `J`/`K`）跳 hunk，`Space` 选中，`a` 全选/全不选。
- `y` 应用选中（未选中则全部），`n` 拒绝。
- 冲突检测：文件在 stage 后被外部修改 → 标红并要求重新 stage。

### 9.2.1 request_user_input（已实现）

模型可调用 `request_user_input {questions: [{id, header, question, options}]}`，1-3 个问题、
每题 2-3 个互斥选项（第一项为推荐项），用于需求歧义、破坏性选择或无法推断的偏好。
daemon 追加 `input_required` 事件、广播 `input.required`、把 session 切到 `awaiting_input`
并阻塞 turn；TUI 在 pane 底部显示卡片。

- TUI 每个问题一个 tab：`Tab` / `←→` 切换，`j`/`k` 移动，`Enter` 确认并跳到下一个未答
  问题，`1-9` 直选，`x` 取消整个 turn。tab 标题带 `✓` / `·` 表示是否已答。
- 每题选项后自动追加一行 `Other…`；`Enter` 进入自由输入，`Esc` 退出编辑，`Enter` 提交。
- 全部问题答完后一次性提交；daemon 追加 `input_answered`，把每题答案（选项 label，
  有 description 时附在 `—` 后）作为 tool result 回给模型，状态切回 `running`。
- 协议：`input.respond {session_id, input_id?, answers: {<question id>: [value]}}`；
  空 `input_id` 表示当前请求，缺答或有未知 id 时返回 `accepted: false` 并保持等待。
  旧的 `option_index`（0 基）仍被接受，只映射到第一个问题。
  `eix answer <id>=<value>...` 是无头等价物；单问题请求也可用 `eix answer N`。
- ACP 没有 tab：按问题顺序逐个发 `session/request_permission`，收齐后一次
  `input.respond`；任一问题取消则取消整个 turn。
- 子 agent 不能提问（没有 UI，会阻塞父 turn）。

### 9.3 权限策略

权限按四层处理，层与层之间没有隐式跳过：

1. **执行模式**：session 的 `chat` / `plan` / `build` / `auto` / `full`，存于
   `sessions.mode`（旧库从 `(permission, agent)` 自动迁移，新会话默认 `full`；改名前的
   `bypass` 值一次性改写为 `full`，不留解析别名）。`session.create`
   可带 `mode`；`session.mode` 可在运行时切换，`temporary: true` 只存内存并在事件日志
   留下 `mode` 事件，daemon 重启后回到持久值。子 agent 永远按只读处理。
   - `chat`：仅聊天。只提供 `web_fetch` / `web_search` / `update_plan` /
     `get_context_remaining` / `request_user_input`；运行时拒绝其他一切调用，显式 allow
     规则也不能放宽。不加载 `AGENTS.md`、workspace summary、memory、skills / agents，
     不运行 git 状态查询，也不提供 `exec_command` 或任何文件读写工具。
   - `plan`：硬只读。隐藏 `apply_patch` / `write_stdin`；运行时拒绝
     所有写入、危险执行、网络 MCP 和 `ExecUnknown`。保留 `exec_command`，以便 `git status`
     / `cat` / `rg` 等只读检查；写重定向和 `rm` 仍会被拒绝。
   - `build`：默认模式，workspace-write，路径限制在 workspace 内。工作区内的低/中风险
     `apply_patch` 默认直接应用（保留 snapshot 和 auto-patch 记录）；
     `[tools] auto_apply_workspace_edits = false` 可改回逐次审批。外部/secret 路径、
     高风险写入和 shell 写操作按风险、规则和模式默认值决定。
   - `auto`：workspace-write。未命中规则且风险默认为 `ask` 的调用先过静态规则筛，只有被
     判定为有风险的 call 才交给意图分类器。静态筛先跑硬拒绝、显式规则、工作区 auto-apply
     路径和风险分析；显式 `ask` 规则（`force_ask`）不进入分类器，直接询问用户；剩余 ask 中，
     静态低风险（level 为 `low`）直接询问用户，不花模型调用；
     secret read/exfil、external write、destructive、plugin、privilege 和 `apply_patch`
     一律不进入模型；只有风险分析器给出 `medium` / `high` 的 ask 才由模型复核。
     分类器固定启用，始终使用 session 当前模型（没有 session model 时用默认模型），不暴露
     配置；内置 6 秒超时、最低置信度 `0.8`、最高自动放行风险 `high`、allow 缓存 10 分钟、
     上下文/参数上限 6000 字符。分类器只能把 `ask` 改成 `allow`，不能创建 `deny`。
     超时、非法 JSON、低置信度或无用户意图都保持 `ask`。它不会像 `full` 一样解除外部路径限制。
   - `full`：近似 Claude Code 的 `bypassPermissions`：解除 workspace 路径限制、默认 ask
     直接放行；没有 sandbox 时构建命令也直接执行。仍然执行硬拒绝、secret 路径保护、`deny` /
     显式 `ask` 规则。
   - Agent 不再叠加能力：`AgentSpec` 只有 prompt / model / role，execution capability 只由
     session mode 决定。
2. **风险分析**：`eix-core/src/risk.rs` 对具体调用分类：`Read` / `SecretRead` / `WriteLocal` /
   `WriteExternal` / `ExecSafe` / `ExecUnknown` / `ExecSandboxed` / `Destructive` / `Network` /
   `GitPublish` / `GitRewrite` / `McpWrite` / `Privilege` / `SecretExfil`，并给出 low/medium/
   high/critical。shell tokenizer 拆 segment、重定向、wrapper 和嵌套 shell；只读路径、secret
   路径、构建命令、网络命令和 Git 写操作分别归类。不可恢复的灾难命令（`rm -rf /`、块设备
   `dd`、`mkfs`、关机、fork bomb）、私钥读取、网络/命令/MCP 中的 secret 占位符进入
   `hard_deny`。
3. **规则**：`[[tools.rules]]`，字段 `id` / `tool` / `path` / `command` / `command_regex` /
   `signature` / `action = allow|ask|deny|sandbox`。`deny` 先全局扫描，任意来源的 deny 都
   胜出；其余规则按具体度选择，平局按 `Session > User > Project > Builtin`。`command` 是
   argv token 前缀；`deny` 在任一 shell segment 命中时生效（`echo hi && rm -rf build` 命中
   `command = ["rm"]`），非 deny 规则要求所有 segment 都满足，且带重定向的命令不会命中
   `command` 前缀，避免 `cargo test && rm` 或 `echo hi > /etc/passwd` 被 allow。
4. **模式默认值 / sandbox**：`Mode` 只决定未命中规则的默认 ask 如何处理：`build` 询问；
   `auto` 先做静态风险筛，只有被判为有风险的 ask 才交给分类器，低风险 ask 直接询问；分类器
   低置信度 / 超时 / 非法输出仍询问；`full` 直接放行。分类器
   输入包含最近用户意图、工具名与参数、静态风险等级 / categories / reasons、workspace；
   输出严格 JSON `{decision, confidence, reason}`，只接受 `allow` 且 confidence
   ≥ `0.8`，其余全部按 `ask`。相同 session + 意图 + 参数 + 模型 + 风险 + categories
   的 allow 判决复用 600 秒；key 包含 session、workspace、意图、工具、参数、
   模型、风险等级和 categories。参数超出 6000 字符时不分类，保持询问。
   `auto` 仍然 workspace-write；`full` 另外允许
   外部路径写入和无 sandbox 的构建命令。三者都不绕过硬拒绝、显式 deny、能力上限或“需要沙箱
   但沙箱不可用”（`full` 的 unsandboxed fallback 除外）。`sandbox = "auto" | "required" |
   "off"` 只决定在哪执行：构建命令默认 sandbox；bwrap 不可用时 auto 降级为强制审批，
   required 直接阻断。

项目层 `.eix/config.toml` 只能收紧：`sandbox = "off"`、
`sandbox_network = true`、`external_directory`、`network_allow`、额外
sandbox 只读/可写路径会被忽略；项目 `allow` / `sandbox` 规则降级为 `ask`；
`snapshots = false` 被忽略。
分类器使用固定内置策略，不参与项目配置。`[compations]` 默认全关，
项目层只能关闭、不能开启其他 agent 的资源加载；所有拒绝都写入 `Config::security_warnings`。

审批卡片显示风险等级、原因、解析后的命令、命中规则及来源、沙箱状态和可用 scope。
`HIGH` / `CRITICAL` 不提供 `Always`，服务端也会拒绝将其升级为持久规则；`Once` 不记忆，
`Session` 只存在内存，`User` 追加到用户配置。每次决策写 `permission_evaluated` 审计事件
（action、risk、categories、reasons、rule、rule_source、sandbox；`auto` 分类器还会带
`classifier` 的 decision / confidence / reason / model / cached / latency），网络 URL query 脱敏。

`web_fetch` / `web_search` 归入 network 风险，但属于只读 GET：默认 allow；配置非空
`network_allow` 后只 allow 命中域名。已注册的 MCP `get_*` / `list_*` / `read_*` / `search_*`
类工具也按只读放行，其余 MCP 工具仍 ask。secret 占位符只对本地文件工具还原；shell、
网络和 MCP 参数中的占位符会触发 `secret-exfil` 硬拒绝。

## 10. 自动上下文管理

context ledger 是 daemon 内部机制，不提供用户命令或全屏编辑界面；它按 sector 分组。
预算由 `BudgetPlan::for_budget`（`crates/eix-core/src/context.rs`）从预算推出，按 128k–1M
分档，而不是一组写死的百分比：固定 sector 用绝对 token 上限（系统提示、AGENTS.md、目录列表
不会因为模型变大而变长），history 固定 30%，tools 拿剩下的空间：

| sector | 内容 | 预算（B = 本次请求预算） |
| --- | --- | --- |
| system | 系统提示 | `clamp(B/48, 4096, 8192)`（仅告警阈值，不截断） |
| instructions | AGENTS.md（仓库根 → cwd）、项目约定、技能目录 | `clamp(B/16, 8192, 32768)` |
| workspace | 文件树、选中文件 | `clamp(B/64, 1024, 8192)` |
| environment | cwd、OS、shell、日期/时区、git 状态、sandbox、mode | `clamp(B/128, 512, 4096)` |
| history | 对话历史 | `0.30 × B` |
| tools | 工具输出（可截断/引用 blob） | 余量，至少 `B/4` |
| memory | 跨 session 记忆 + 当前任务列表 | `clamp(B/32, 4096, 16384)` |

典型取值（1M 窗口，B = 983616）：system 8192（0.8%）、instructions 32768（3.3%）、
workspace 8192（0.8%）、environment 4096（0.4%）、memory 16384（1.7%）、history 295084
（30%）、tools 618900（63%）。128k 窗口（B = 111616）：system 4096、instructions 8192、
workspace 1744、environment 872、memory 4096、history 33484、tools 59132。

system 一行是唯一的例外：系统提示**从不截断**。它描述 agent 的工作契约，静默截短会丢掉其中
一部分而模型无从得知。超过该档位时由 `eix doctor` 报出实际 token 与阈值，提示词仍完整发送。
上限对齐同行的实际体积：codex 主提示约 5.4–6k token，opencode 各变体 0.6–2.2k；eix 自身
基座加 directives 加 25 个技能的目录实测约 3.5k。

- 请求布局固定为“稳定前缀 → 历史 → 易变后缀”：system、instructions（含 `<available_skills>`，
  预算 2% 或 8 KiB，先截短 description，再省略 skill）、workspace、memory 与工具 schema 不随
  工具轮次变化；`tasks` 与 `environment` 每轮重建并追加在历史之后，避免破坏 provider 前缀缓存。
  易变段使用 user role 加 XML 标签，兼容只允许首条 system 的 provider。
- 基座之后按需追加稳定的工具与权限 fragment：工具说明只列本次请求实际存在的 schema
  （无 `spawn_agent` 就不提子代理），权限说明按模式渲染 workspace/read-only/writable roots、
  network allowlist、显式 allow/deny 规则，以及命令分段匹配规则；`persistent_mode` 打开时
  再追加“无新用户消息时如何续接”的契约。
- 裁剪后的用量达到压缩触发点再加 2%（封顶 98%）时追加一条 `<context>` 压力提示，提醒模型收敛
  读取范围；触发点之前不提示，否则模型会在压缩尚未运行时提前收尾。提示比较的是裁剪后的请求
  （trim 总会把它压到 ≤ 100%），所以阈值必须留在预算以内。压缩摘要带续接前缀，说明这是既有任务的延续。
- 条目的 token 成本只用于内部预算和自动裁剪。
- 工具结果先按 `tools.max_output_bytes` 截断，再按 `context.tool_output_tokens` 对 provider
  视图做 head/tail 省略；完整输出保留在事件日志。
- 运行时另有 inspection 守卫：同一文件第 3 次读取，或连续 10 次只读调用 / 5 轮没有编辑时，
  在下一轮请求注入 `Action check` 提醒，要求模型直接用 `apply_patch` 修改或说明缺失的事实。
  它只提醒、不终止 turn，因此问题、review 和 Plan 这类只读任务仍可正常结束；编辑成功后计数清零。
  这补上了 doomloop 只识别“完全相同批次”的盲区：不断换参数重读同一文件的模型不会被原守卫拦住。
- `tools` / `history` 的 sector 比例只在**总预算超限时**生效；请求仍有空闲预算时不会把
  工具输出裁到 10%，否则模型会反复重读刚看过的文件。超预算时保留最新 4 条；若总预算仍超，
  emergency trim 只保护当前 user 消息和最新工具结果，避免一轮大输出让后续请求永久失败。
- 压缩是**显式事件**：历史里出现 `compacted 12 messages → summary`，可展开查看原文。
- 自动压缩在每个工具批次后也会检查；provider 报 context-length / 413 时强制压缩并重试。
  压缩只由上下文压力触发，不按轮数定期执行。保留窗口按
  `auto_compact_keep_tokens`（默认跟随窗口：预算的八分之一，下限 16000、上限 24000，接近
  Codex 约 20k 的近期消息保留量）计算，裁剪点只落在 user turn 边界并始终保留最新
  user turn；不再有最少轮数下限。`context.budget_tokens = 0`（默认）按模型窗口减去固定
  预留 `context.reserve_tokens`（默认 16384）来定预算，因此 200k 模型得到 183616、1M 模型
  得到 983616；窗口未知时回退 32000，避免小模型被塞入大 prompt。窗口已知时仍会参考 learned
  budget：一旦真实请求因 context-length 失败而学到更小的上限，就用它与窗口预算取 `min`，
  避免 provider 虚报窗口导致反复超限。自动压缩比较的是**裁剪前**的
  ledger 用量，触发点为预算的 `auto_compact_threshold`（默认 0.85，早于预算本身），
  避免 trim 悄悄丢掉旧输出后反而看不到压力。自动压缩是滚动摘要且**分段**进行：单次最多折叠
  约 `budget/4`（夹在 32k–128k）的历史，较早出现压力时产出多次较小的摘要，而不是一次巨大的
  摘要调用；新摘要会带上旧摘要继续更新，旧摘要不再重复发送；摘要复用当前 session 模型和同一套
  工具，以便命中 provider 的 prompt 缓存。正常路径下摘要请求在后台运行并立即返回，下一个工具
  轮次或下一个 turn 重建 ledger 时自动加载；只有 provider 已经报 context-length 的恢复路径会
  同步等待，因为重试前必须先缩小请求。手动 `/compact` 同样异步受理，运行中的重复请求合并为
  一个 pending job。摘要失败、返回空摘要或几乎不缩小历史时，改用确定性的 rollover 摘要（原文
  仍在事件日志、最新轮次保持完整），并由压缩守卫阻止每轮重复失败。
- provider 重试按错误类型分派：瞬时故障使用抖动指数退避（默认 8 次、250ms 起）；429 优先
  `Retry-After`，没有时至少 500ms 起步；quota/auth/config 直接失败。`turn.retrying` 带
  `kind`，TUI 用简短标签显示原因。
- 删除/pin 是 session 级策略，可保存为项目默认。
- 系统提示按“紧凑基座 + 条件 fragment”组织。基座保持 <840 tokens，并直接采用 codex 的
  工作契约：端到端完成、默认用户要的是实现而不是提案、不猜、验证先窄后宽、ambition vs
  precision（新项目放开、存量代码外科手术式）、脏工作区与意外改动保护、AGENTS.md 作用域、
  不重复读已 patch 的文件；规划沿用 codex 的门槛（多阶段或模糊任务，跳过直接任务和单步计划）。
  同时借鉴 OpenCode 的紧凑写法：Harness 上下文（`<environment>`/`<tasks>` 不是用户消息）、
  分组工具调用的简短 preamble、独立工作主动用 sub-agent 并行加速（给全任务、避免重复非幂等外写）而不是
  只在用户点名时使用、破坏性操作先问、超出请求不自行扩权，
  以及“最终答复先给结果、自包含”。Communication 约定 review 先列 findings、最终答复四段且
  <70 行；Continuity 约定压缩后继续，以及“无新请求时只收尾不发明工作”。
- 基座不写死工具清单：`tool_note` 根据本次请求实际发送的 schema 生成 `## Tools`，只描述
  `exec_command` / `apply_patch` / `write_stdin` / `tool_search` / `spawn_agent` / `use_skill` /
  `update_plan` 等存在的工具。读取、搜索、列目录优先 `cat` / `sed` / `awk` / `nl` / `rg` /
  `fd` / `ls`；编辑用 `apply_patch`；批量改写可用 shell/Python；不重复上下文中已有的
  `ls` / `git status`。
- `permissions_note` 按 Plan/Build/Auto/Full 渲染模式、sandbox、network、writable/read-only
  roots、network allowlist、显式 allow/deny 规则和 escalation 规则；命令分段匹配（`|`、`&&`、
  `||`、`;`、subshell）与“重定向/替换/环境变量前缀/通配符不参与 allow 前缀匹配”写进提示词，
  避免模型提出无效或过宽的 `prefix_rule`。
- `persistent_mode = true` 时追加 codex 的 Proactivity：无新用户消息只做直接支持已完成工作的
  follow-up，先确定范围、目标结果、证据和停止条件；记录目标、最后状态、停止条件和下次检查；
  优先等待机制，否则 1-3 分钟起步并退避，保留用户指定的节奏；需要新授权的外部动作先征求同意。
  默认关闭，因为 eix 的普通 turn 结束即结束。
- review 仍默认输出人类可读的 findings-first；需要 CI/机器可读时，内置 `review` skill 要求只输出
  一个 JSON 对象（findings / confidence_score / priority / code_location /
  overall_correctness / overall_confidence_score），并按位置与缺陷去重。
- 前端设计和更细的工程判断不放进基座，改为内置 `frontend` / `engineering` skill，由模型按任务
  需要加载；`frontend` 覆盖设计方向、控件与布局、dev server 启动和 Playwright 视觉验证。
  工具批次按只读段并发：`view_image` / `web_fetch` / `web_search` 和风险分析判定低风险只读、
  权限放行的 `exec_command` 可以在段内同时执行。`apply_patch`、非只读命令、审批和交互调用
  作为屏障，写后的读取仍在写入完成后执行，避免读到半应用状态。快照创建/裁剪串行化以保护
  回滚目录，但实际文件写入仍可并发。结果始终按调用顺序回填。
  内置工具描述保持短句；`tests` 用 token 上限防止提示词和 schema 重新膨胀。

### 10.1 turn 循环增强（借鉴 Codex）

- **daemon 侧 prompt 队列**：`prompt.submit` 在 session 已有 turn 运行时不再返回 `busy`，而是把
  输入放进该 session 的 FIFO 队列并立即返回 `queued: true`（`turn_id` 为空）。当前 turn 结束后
  由 daemon 依次启动排队项，每轮都重新做权限、worktree 与 context 准备；`prompt.cancel` 同时
  清空队列并广播 `prompt.cancelled`（带 `dropped`），让其他客户端结束“排队中”的界面。TUI
  自己的客户端队列仍保留，daemon 队列主要覆盖跨客户端与 turn 边界竞态。
  `prompt.queued` 通知带队列位置，启动失败时发 `prompt.failed` 而不是静默丢弃。TUI 消费这三个
  通知：更新排队位置、在失败时显示错误、在队列被清空时退出排队状态。
  队列本身存在 SQLite 的 `queued_prompts` 表（按 `session_id, position` 排序，`ON DELETE
  CASCADE`），入队、出队与取消都直接写库，因此 daemon 重启不会丢掉用户已经提交的 prompt：
  启动时 `recover()` 之后按 session 重新 `pump` 队列，`session.attach` 也会带回仍在排队的
  文本。前端别把它当成本地队列回填：消费由 daemon 负责，重新提交会把同一条 prompt 跑两遍；
  TUI 只把它显示在状态栏（`attached · N prompt(s) queued at the daemon`）。
- **流式工具预取**：OpenAI 兼容流里，某个 tool call 的 `index` 升高或收到 `finish_reason` 时，
  其参数已经完整。daemon 对**连续只读前缀**（`web_fetch` / `web_search`）立即启动执行，等流
  结束、工具批次开始时再按调用顺序回收结果；写入、交互、审批类调用或参数解析失败会截断前缀。
  只预取单调用与并行读都走 `tools::execute_in` 的工具；`exec_command` 因单调用走进程注册表
  （输出格式、后台续跑、沙箱升级不同）而不预取。预取只执行策略已自动放行的调用，不写事件、
  不开审批卡；重试或 `finish_reason=length` 丢弃该次尝试的结果，剩余任务随批次 drop 一并
  `abort`，不会留下后台工作。事件仍由正常批次路径统一记录。
- **输出上限截断的纯文本回答**：provider 以 `finish_reason=length` 结束时，正文可能停在句子中间或
  未闭合的 `$$` / 代码围栏里；TUI 会把这段残缺文本当成已完成的 turn 渲染，图就“消失”了。提高
  `max_output_tokens` 只是推迟同一问题（reasoning 也计入输出预算；`[[models]]` 可按模型覆盖该值，
  reasoning 模型应给得比普通 chat 模型更大），daemon 因此**续写**而不是重答：
  把已输出片段作为模型自己的 assistant 消息附加到下一次请求，再给一条 transient 提醒要求“从断点
  继续、不要重复”，让每轮都拿到新的输出预算，客户端流不重置；最终 assistant 消息是各轮片段拼接
  的完整文本。被截断的一轮若把预算花在 reasoning 上（`reasoning_tokens > 0`），续写请求会把
  reasoning effort 降到 `low`；若那一轮连一个可见字符都没产出，OpenAI 兼容路由改发
  `reasoning_effort = "none"`，让下一轮预算全部用于正文（路由使用默认档位时；用户显式选了档位则
  尊重用户选择）。否则模型每一轮都会重新推导同一个计划，正文几乎不增长。最多续写 8 轮；
  连续 3 轮没有产出任何可见文本时提前停止（模型没有进展）；
  仍被截断时在正文末尾追加
  `…[reply truncated at the output token limit; ask again for the rest]`，绝不把残片当成完整回答。
- **沙箱拒绝后的升级重试**：`exec_command` 在 `SandboxMode::Auto` 下被 `bwrap` 拒绝（`bwrap:`
  或 `Read-only file system` 且非零退出）时，daemon 弹一次审批；批准后以
  `sandbox_permissions=require_escalated` 免沙箱重试一次，拒绝则保留原始沙箱错误。`Required`
  模式永不升级。
- **`turn.stop` 插件钩子**：模型给出最终回答后、`turn.completed` 之前运行；返回
  `block` 时把 `reason` 作为提醒注入下一轮，同一 turn 最多阻塞 2 次，子 agent 不运行。
  用于“测试必须通过才能停”这类团队策略。
- **预算软提醒**：只在裁剪后的 ledger 用量超过压缩触发点加 2%（封顶 98%）且模型窗口已知时注入一次
  提醒；32k 回退值不触发。自动压缩在预算处触发，触发点之前的提醒会让模型提前放弃或重组仍有
  充足空间的任务，甚至赶在后台摘要落地前结束 turn；提醒文案明确说明压缩会保留最近 turn，
  让模型继续当前任务。
- **`turn.diff`**：turn 开始时用 `git stash create` 生成一个 dangling commit 作为基线（不修改
  index 与工作区；干净树退回 HEAD），结束时广播相对基线的 tracked 文件 unified diff，
  超过 256 KiB 截断。untracked 文件不在其中。
- **`turn.metrics`**：结构化广播 `rounds` / `tool_calls` / `tokens` / `auto_compactions` /
  `context_recoveries` / `context_tokens` / `context_budget` / `duration_ms`，`turn.completed`
  也带 `rounds`，便于外部前端做统计与回归对比。

## 11. 事件与协议（草案）

**daemon → client（notification）**

- `session.created|updated|status`、`session.attention`
- `integration.updated`、`integration.merged`、`integration.attention`
- `turn.started`、`message.delta`、`reasoning.delta`、`message.reset`、`turn.retrying`、`message.completed`
- `turn.diff`、`turn.metrics`、`prompt.queued`、`prompt.failed`、`prompt.cancelled`
- `tool.requested`、`tool.approval_required`、`input.required`、`tool.started`、`tool.output`、`tool.completed`
- `patch.proposed`、`patch.applied`、`patch.rejected`、`patch.conflict`
- `process.started|output|exited`
- `context.updated`、`context.compacted`
- `model.updated`（`model.use` 改变 daemon 运行时默认模型后广播；`default: true`）
- 广播可按连接收窄（`session.subscribe`）；`session.updated` 用 `id` 判定归属，其余事件用
  `session_id`，两者都没有的事件（如 `stream.lagged`）发给所有订阅者。

**client → daemon（request）**

- `hello`（版本握手）
- `auth {token}`（仅 TCP：必须是第一个请求）
- `session.list|create|attach|detach|rename|archive|delete|fork|rewind|revert`
- `session.export|import`、`session.timeline|rewind_to|undo|redo|todos`
- `session.diff`、`doctor.report`、`config.reload`、`context.info`
- `session.worktree.create {session_id, name?}`
- `session.worktree.remove {session_id, force?}`
- `session.ready {session_id, auto_commit?}`
- `integration.list {session_id?}`、`integration.continue {session_id}`
- `session.subscribe {session_ids?}`（连接级广播过滤；`null` = 全部）
- `prompt.submit|cancel|queue`
- `approval.respond|list`、`input.respond`、`patch.apply|reject|get|revise`
- `draft.get|set`（按 session 的未发送输入；空文本删除）
- `context.compact|clear`（自动压缩与 `/compact` / `/clear` 内部使用）
- `process.list|output|kill`
- `model.list {null}`（配置模型 + 自动目录 + `warnings` + `default_model` + `providers`）
- `model.use {model?}`（`null` / 空 / `default` 恢复配置默认；返回生效的模型）
- `picker.query {kind, session_id?, query?, limit?}`（provider：`files` / `images` / `grep` / `git` / `worktrees` / `branches` / `context`；
  返回 `{value, label, detail?, preview?}` 行；`grep` 的 value 是 `path:line`；`context` 的 value 是 entry id）
- `picker.preview {kind, session_id?, value, limit?}`（`files` 读取 workspace 文件内容；`sessions` 读取目标
  session 的最近对话事件；返回 `{kind, value, text}`，供 picker 右侧懒加载）
- `client.claim`（输入所有权；planned，供任何外部前端使用）

所有事件带 `id`、`session_id`、`seq`、`ts`、`type`、`payload`；协议版本握手。

**传输**：默认 Unix socket（0600）。`[server] tcp = "host:port"` 同时监听 TCP，此时 `token` 必填；
TCP client 的首个请求必须是 `auth {token}`，通过前不返回数据/事件，失败返回 `unauthorized` 并断开。
`[server] http = "host:port"` 另开一个轻量 HTTP surface：`GET /health`（免认证）、`GET /stats`、
`POST /rpc`（Bearer token，单请求单响应）、`GET /events`（SSE，Bearer token，可用
`?session_id=` 重复/逗号分隔过滤，无 session 的全局 notification 仍送达）。HTTP 与 TCP 共用
`server.token`（配置了 HTTP/TCP 就必须非空），body 上限 8 MB；所有响应和错误带 CORS 头，
`OPTIONS` 预检免认证。SSE 直接订阅 `bus`，因此与 Unix/TCP 的广播语义一致；`eix-sdk` 提供
类型化 Rust client 和 notification stream。Unix 连接视为已认证。CLI/TUI 用 `--tcp` / `--token`（或 `EIX_TCP` / `EIX_TCP_TOKEN`）选择端点；
TCP/HTTP 端点不会自动拉起本地 daemon。

## 12. 持久化

- SQLite（WAL）：`sessions`、`events`、`messages`、`drafts`、`approvals`、`patches`、`frecency`、`plugin_kv`。
- 大输出/补丁走内容寻址 blob；prompt 图片走 `<data>/blobs/<sha256 前两位>/<sha256>`（自动去重、保留/GC 策略见上文）。
- 文件权限：目录 0700、文件 0600；日志写入前做密钥脱敏（API key、token、`.env` 内容）。
- 事件日志天然是回放测试夹具：record/replay 用于集成测试。

## 13. 通知

- TUI：只有没有其他 UI 反馈的失败、复制确认、布局切换、后台 attention 和 `/reload` 完成
  显示在右上角浮动通知中（失败 / attention 约 3 秒，复制 / 布局 / `/reload` 约 1.5 秒；
  多条同时存在时逐条堆叠，最新消息立即显示，不设置最低等待时长），不会移动 statusline；
  成功的命令反馈（`/reload` 除外）、进度和 picker/弹窗内容不重复通知；可选终端 bell，
  不弹桌面通知。
- 桌面：`notify-send`（dunst），可通过配置替换命令。
- dwmblocks：`agent status --json` 输出 `{running, approval, error}`。
- 仅在状态跃迁时通知；当前聚焦 session 不通知；冷却时间可配。
- 外部命令：daemon 在 attention 时以 `sh -c` 执行 `[notifications] command`，并传入
  `EIX_SESSION_ID` / `EIX_SESSION_NAME` / `EIX_SESSION_CWD` / `EIX_STATUS`；同一 session 在
  `cooldown_secs` 内不重复触发，TUI 内提醒只显示在右上角浮动通知（`bell = true` 可加响铃）。

## 14. 安全

- 工具沙箱：bubblewrap。工作区 rw，`/tmp` tmpfs，不挂载整个 home，缓存目录按需只读挂载，网络开关。
- 环境变量白名单；密钥不进入 daemon 日志。
- 发往 provider 的消息在 `Provider::stream_chat` 边界做可逆脱敏：密码、API key、token、
  Bearer、URL 凭据、PEM 私钥和敏感赋值替换为 per-provider salt 哈希出的占位符；模型返回的
  tool-call 参数和文本在本地执行/持久化前还原。映射不离开进程，事件日志和 TUI 保留原文。
  图片不做文本脱敏。
- Web GET 默认放行；被 allowlist 限制的网络请求和破坏性命令按风险审批；只读 shell 命令的风险分类见 §9.1。
- 配置文件与日志权限收紧；不把 API key 写进项目目录。

## 15. 风险

1. **按键路由/键盘协议差异**（`S-CR`、`C-j`、IME、bracketed paste）。
2. **中文 FTS** 的短词问题。
3. **staging 工作区**与 agent 读视图的一致性。
4. **上下文质量**决定产品上限，UI 只决定下限。
5. **rewind 的诚实性**，一次说谎就失去信任。
6. **范围膨胀**：UI 复杂度吃掉内核打磨时间。

## 16. Roadmap 与演进史

> 本节只记录阶段目标、落地结论与导致现状的设计转向；当前能力清单见 §20，键位以 §7 为准，
> 实现细节见 §19。下面带日期的条目是决策记录，不是待办。

| 阶段 | 目标 | 结论 |
| --- | --- | --- |
| Spike（弃用） | 把 Neovim `--embed` 成完整前端（linegrid 渲染 + 按键转发） | 放弃，改为内置 TUI + 协议插件，见 §5.4 和 [`docs/nvim.md`](nvim.md) |
| Phase 0 | daemon + SQLite + OpenAI 兼容流式 + 单 session + attach/detach | 完成，见 §20「内核与协议」 |
| Phase 1 | 多 session、picker、pane 分屏、attention 队列、通知、dwm/tmux 集成 | 完成，见 §20「TUI 与输入层」 |
| Phase 2 | 工具执行、staging、审批、diff hunk、沙箱、自动上下文管理、process view | 完成，见 §20「工具、沙箱与审批」「Session 与上下文」 |
| Phase 3 | rewind / fork、worktree、子 agent、编辑器插件接口、远程 attach、扩展系统 | 完成，见 §20「扩展系统」「客户端、API 与集成」 |
| 之后 | 插件 TUI widget host、picker 增强、开放问题 | 见 §20.1、§17 |

**设计转向**

- **2026-10-18 前端形态**：放弃把 Neovim 嵌成前端，改为内置 TUI（自研 Vim 模态输入框，按键
  零往返）加外部 Neovim 插件走 JSON-RPC；`eix nvim`、内嵌 Lua 前端与 headless e2e 已于
  2026-10-27 移除，daemon 保留 `session.subscribe` / `session.events`，见 §5.4。
- **2026-10-18 布局**：移除左侧常驻 session 栏，pane 占满 body；历史 session 只经浮动 picker
  打开。normal 模式的单键编辑命令全部留给编辑器，TUI 动作一律走 leader（默认 `Space`）。
- **2026-10-18 工具面收敛**：读和检索统一 `exec_command`（`rg` / `find` / `sed` / `cat`），写统一
  `apply_patch`，独立的读 / 写工具移除。staging store 只服务历史 pending 补丁，新的模型编辑不再
  生成 staged patch。
- **2026-10-19 P0 补齐**：commands / agents、`[providers.<name>]` + `[model_roles]`、MCP、
  插件、session 管理（archive / delete / export / import / timeline）进入主线。
- **2026-10-25 git picker**：worktrees（`Space w`）与 branches（`Space b`）合并为 `Space g`，
  daemon 新增 `git` provider。
- **2026-10-26 内容搜索**：daemon 新增 `grep` provider，TUI 用 `Space s`；leader 连带调整
  （sessions → `Space g`、timeline → `Space h`、git → `Space G`）。
- **2026-10-28 审批默认值**：`build` / `auto` 下工作区内的低 / 中风险 `apply_patch` 直接应用，
  仍保留快照与 patch 记录；TUI 审批改用 side-by-side diff，窄宽回退 unified。
- **2026-10-30 入口合并**：sessions 与「新建」合并为 `Space o`（已打开则聚焦），git 回到
  `Space g`；`/files` 更名 `/fzf`；`Space c` 改为 colorscheme picker，关闭 pane 用 `q`；
  `Space m` 解绑，模式切换只留 `Tab` / `Shift-Tab` 与 `/perm`；subagent 不再占用 leader 键。
- **2026-11-06 侧栏**：`/stats` 固定在 `Space w`，内容搜索保持 `Space s`（`Space e` 不再绑定）。
- **2026-11-06 git 窗口**：`Space g` 移到 `Ctrl-g`，从 normal / 转录区直接切换；`Ctrl-r` 轮转与
  状态栏的 interrupt 徽标取消，策略只由 `/interrupt` 设置。

## 17. 待定

- 内置 fallback provider 已定为 OpenAI 兼容端点 `https://api.openai.com/v1` + `gpt-4o-mini`，
  凭据来自 `OPENAI_API_KEY`；没有任何 `[providers.*]` 时使用它，用户配置始终覆盖。
- `@` 触发已定为「行首或空白后」，其余位置插入字面 `@`；行首/空白后需要字面 `@` 时写 `\@`（反斜杠被吃掉），见 §8。
- 是否启用鼠标。
- session 自动命名规则（第一轮对话后总结 / 手动重命名优先；名称只保留字母数字和英文词间空格）。
- 远程 attach 的广播范围：保持默认全部 session，`session.subscribe` 是显式收窄入口。目前没有
  客户端会自动订阅，改成「只订阅自己打开的 session」会让远程 attach 静默收不到事件；等客户端
  都先订阅后再把白名单设为默认。
- worktree 外的主仓库只读访问仍待定：候选是所属主仓库根（如 `/home/shiyi/git/test/**`）或全部
  `/home/shiyi/git/**`；在确认前继续走审批，不默认放开。

## 18. 命名

**项目名：`eix`**（读作 "eks"）

- 出处：欧拉公式 `e^{ix} = cos x + i·sin x`。实数轴上的一点，乘上虚数单位 `i`，便落到复平面的单位圆上——**换一个维度看同一个东西**，正如在多个 session / 视角之间穿梭。
- 双关：加泰罗尼亚语中 `eix` =「轴 / 轴线」。
- 记号也顺：`e`（内核）、`i`（输入）、`x`（可执行文件）。

**已知识别冲突**

- Gentoo 有同名工具 `app-portage/eix`（portage 包搜索）。你在 Arch 下基本遇不到，领域也不相干；若哪天在意，可只用 `eix` 作项目名，二进制另起（或 daemon 用 `eixd` 区分）。

**命名约定**

- 仓库 / crate 前缀：`eix-*` → `eix-core`、`eixd`、`eix-tui`。
- 二进制：`eix`（TUI + CLI）、`eixd`（daemon，通常由 `eix` 自动拉起）。
- 路径：配置统一 `~/.config/eix/`（macOS 同样；含 `skills/`、`commands/`、`agents/`）；数据在平台
  data-local 目录下的 `eix/`（Linux 通常 `~/.local/share/eix/`，macOS
  `~/Library/Application Support/eix/`）；socket 优先 `$XDG_RUNTIME_DIR/eix.sock`，没有 runtime
  dir 时回退到平台 cache 目录的 `eix/eix.sock`（Linux 通常 `~/.cache/eix/eix.sock`，macOS
  `~/Library/Caches/eix/eix.sock`）。

## 19. 实现参考

本节是从 README 合并过来的详细操作与实现参考，补充前文的设计决策；两者冲突时以代码和
`crates/eix-core/src/protocol.rs` 为准。

### 19.1 prompt 命令与卡片键位

键位总表见 §7（全局、输入条、转录区、leader），picker 键见 §8；本小节只保留参考型内容：
审批 / 问题卡片的键、命令行快捷键，以及 prompt 命令全表。

#### 审批 / 问题卡片

| 快捷键 | 功能 |
| --- | --- |
| `y` / `n` | 批准 / 拒绝 |
| `a` | Always allow；批准并记住同类调用 |
| `j` / `k`、`Ctrl-J` / `Ctrl-K`、`Ctrl-N` / `Ctrl-P` | 移动选项 |
| `Enter` | 执行当前选项 / 回答 |
| `1` … `9` | 直接选择对应选项 |
| `d` | 全屏审阅 diff；`Space` 勾选 hunk |
| `e` / `o` | 编辑 staged 内容 / 打开真实文件 |
| `r` | 输入理由并拒绝 |
| `Space a` | 跨 session 审批收件箱 |

#### Picker / 浮层通用

| 快捷键 | 功能 |
| --- | --- |
| 直接输入 | 搜索 / 过滤 |
| `Ctrl-J` / `Ctrl-K`、`Ctrl-N` / `Ctrl-P` | 下一条 / 上一条 |
| `Ctrl-B` / `Ctrl-F` | 大跳 10 条 |
| `Enter` | 选择 / 打开 / 执行 |
| `Esc` | 关闭 |

#### 命令行

| 快捷键 / 命令 | 功能 |
| --- | --- |
| `:` | 打开命令行 |
| `Tab` | 打开并补全命令菜单 |
| `Ctrl-J` / `Ctrl-K`、`Ctrl-N` / `Ctrl-P` | 菜单上下选择 |
| `↑` / `↓` | 浏览命令历史 |
| `Esc` | 先关菜单，再退出命令行 |
| `:q` | 保存并关闭当前 pane |
| `:qa` | 保存并退出 |
| `:w` | 保存草稿 |
| `:wq` / `:x` | 保存并关闭当前 pane |
| `:!cmd` | 直接执行 shell |
| `:r!cmd` | 把 shell 输出插入输入框 |

#### 鼠标

| 操作 | 功能 |
| --- | --- |
| 左键 / 右键点击 | 聚焦 pane；点击 `Thinking` / 工具块折叠或展开；点击用户消息打开 revert / rewind / fork 菜单（每行可直接点击）；点击协调者顶部活跃 worker 磁贴在新 pane 打开该 session（磁贴显示当前工具与耗时并支持 hover 高亮）；点击 subagent 卡片打开子 session；点击子 session 底部 `← parent agent` 返回 |
| 拖拽选择 | 复制转录文本，右上角显示 `Copied N chars` |
| 滚轮 | 滚动转录；在协调者 worker 磁贴条上滚动时，worker 超出当前 pane 宽度则左右滑动磁贴 |

#### prompt 命令

在输入框里把 `/命令` 作为整条消息发送（不会传给模型）。输入 `/` 时会在输入框上方弹出
补全菜单：`↑`/`↓` 或 `Ctrl-N`/`Ctrl-P` 选择，`Tab` 补全，`Enter` 直接执行。
normal 模式下的 `:` 命令行接受同样的命令名（不带 `/`），并保留当前草稿；另外提供
`:q` / `:q!`（关闭 pane）、`:qa` / `:qa!`（退出）、`:w`（保存草稿）、`:wq` / `:x`（保存并关闭）、
`:!<cmd>`（直接执行 shell）和 `:r!<cmd>` / `:r !<cmd>`（读取输出并插入输入框）。

| 命令 | 行为 |
| --- | --- |
| `/help [query]` | 打开可搜索帮助（命令、快捷键、notes，按常用 / 主题分组）；可带初始查询 |
| `/new` | `/sessions` 的别名：打开 session picker，已打开则聚焦，否则开新 pane（同 `<Space>o`） |
| `/new-worktree [name]` | 把当前 session 移入独立 git worktree；已有 worktree 时只提示，不重复创建 |
| `/ready` | 把当前 worktree 交给 daemon 做 rebase / 测试 / ff merge |
| `/integrate` | 显示当前 session 的集成队列状态与最近错误 |
| `/clear` | 清空模型上下文（更早的 turn 仍留在转录和事件日志里，只是不再发给模型） |
| `/compact` | 无参数，异步让模型压缩当前会话，用摘要替换历史；生成的 summary 在对话中显示 |
| `/btw <question>` | 用一次性上下文回答旁支问题；不写入事件日志，也不进入主对话；`Esc` 关闭 |
| `/side [session-id\|off]` | 在浮层里只读查看某个子 agent 的转录（省略 id 时取当前 session 最近的子 agent）；`j/k` 滚动、`r` 刷新、`C-c` 复制最后一条回答、`Esc` 关闭 |
| `/copy [all]` | 把最后一条回答（或 `all`：整段转录）复制到剪贴板 |
| `/cd [path]` | 切换当前 session 的 cwd（支持 `~` 和相对路径）；输入路径前缀时列出匹配的子目录，`Tab` 补全、`Enter` 切换；省略时显示当前路径 |
| `/init` | 生成一份 AGENTS.md 初始化 prompt，放进输入框供你审阅后再发送 |
| `/sessions` | 打开 session picker：已打开的 session 直接聚焦，否则开新 pane |
| `/projects` | 按工作目录浏览 session：项目按最新 session 时间倒序，进入项目后可在目录内搜索并选择 session |
| `/fzf` | 文件 picker，选中后插入 `@path`（旧名 `/files` 仍可用） |
| `/grep [query]` | 内容 picker：搜索 workspace 文件内容，选中后插入 `@path:line`；可直接带初始查询 |
| ~~`/git`~~ | 已移除；worktrees / branches picker 改为把 `git` action 绑到自定义按键 |
| `/processes` / `/approvals` | 背景进程列表 / 审批收件箱 |
| `/abort` | 中止运行（同时丢弃该 session 的排队 prompt） |
| `/model [id]` | 打开可搜索的模型 picker：合并默认 provider 的 model、所有 `providers.*` 自动拉取的 `/models` 和 `models:`（含变体行）；直接 `/model provider/model#variant` 可固定到某个模型 |
| `/model-plan [id]` | 为当前 session 固定 Plan 模式模型（同样支持 picker 与 `id#variant`）；`default` 清除，回退到 `model_roles.plan` 或 `/model` |
| `/agents [name]` | 选择当前 session 的 primary agent；`build` / `plan` 是内置的 |
| `/subagents [n\|limit]` | 有子 agent 时打开实时 picker（搜索 child，右侧预览事件/工具调用/流式 thinking 与 answer，`Enter` 在新 pane 打开）；`limit` 或 `<n>` 调整 daemon 当前运行时的 `spawn_agent` 并发上限（默认 32，可选 2/4/8/16/32/64/128/256，仅本次 daemon 生命周期，`/reload` 或重启后回到配置文件默认值） |
| `/mcp` | 打开 MCP server picker（搜索 server，右侧显示命令、工具数、错误；`Space` 在启用/停用之间切换并写回配置） |
| `/reload` | 重新读取 daemon 的分层配置（等价于 `config.reload` RPC），并重新加载自定义 Markdown 命令 |
| `/colorscheme` | 打开 colorscheme picker：`↑`/`↓` 或 `Ctrl-J`/`Ctrl-K` 实时预览，`Enter` 应用并在退出时按当前 workspace 保存，下次在同一 workspace 启动时自动恢复，`Esc` 取消并恢复原配色 |
| `/skills [name] [args]` | 打开 skill picker（右侧预览正文）；选中后插入 `@name`；带名字时插入 `@name`，额外参数附在后面 |
| `/todos` | 打开任务列表 picker（搜索任务，显示状态和详情；内存态，daemon 重启后清空） |
| `/image [path\|clear]` | 不带参数时打开可搜索的图片 picker（png / jpg / jpeg / gif / webp），`Enter` 把图片挂到下一条 prompt 并插入 `@路径`；带路径直接挂载（最多 4 张、每张 8 MB），`/image clear` 清空；也支持直接粘贴或拖入路径 / `file://` URI |
| `/timeline` | 当前 session 用户输入历史，按时间倒序；带时间戳、搜索和完整预览，`Ctrl-J/K` 或 `Ctrl-N/P` 选择，`Enter` 跳到对应消息位置（`Space h` 同效） |
| `/archive` | 归档当前 session（从 picker/列表隐藏，事件保留） |
| `/delete` | 立即删除当前 session（不再二次确认） |
| `/rewind [n\|both\|chat\|files]` | 回滚到第 n 个 user turn（从最新倒数）或 `e<seq>`：`both` 隐藏对话并回滚工作区文件，`chat` 只隐藏对话，`files` 只恢复文件；不带参数打开 checkpoint picker，选中后再选范围。`/undo` 是兼容别名 |
| `/revert [n\|e\<seq>]` | 打开可搜索的用户输入历史 picker，选中并确认后删除该次提问及其回复，只回退它引入的文件改动；后续提问与全部对话保留，原文放回输入框。带参数时直接按倒数序号或 `e<seq>` 定位并确认 |
| `/redo` | 恢复最近一次 rewind 隐藏的对话和/或文件 |
| `/context [all]` | 在 overlay 中显示 token 总量/预算、各 sector 占用和自动裁剪数；`all` 附带逐条 entry |
| `/effort [low\|medium\|high]` | 不带参数打开 low/medium/high picker 并预选当前档位；带参数直接设置当前 session 的 reasoning effort |
| `/branch [name]` | 分叉当前 session 并把当前 pane 切到新分支（原 session 保留在 picker） |
| `/rename <name>` | 重命名当前 session |
| `/diff [staged]` | 打开 changed-files picker：搜索文件，右侧按 `vim -d` 风格左右分栏预览该文件的 diff（旧行在左、新行在右，两侧各自 syntax highlight；太窄时退回 unified 高亮），`Enter` 在可滚动 overlay 中打开；`staged` 只比较 index 与 HEAD；untracked 文件与截断以 notes 行提示 |
| `/doctor` | 在 overlay 中显示 daemon socket / data / config、模型、沙箱、snapshot、规则和 session 数；按 paths / runtime / model / tools / context 分区并对齐，与 `eix doctor` 共用渲染 |
| `/goal [text\|done\|reopen\|clear]` | 设置一个跨轮持久化并注入上下文的 goal；`done` 后不再注入 |
| `/loop <interval> <prompt>` | session 空闲时按间隔重复 prompt（`30s` / `10m` / `1h30m`）；`/loop stop` 清除 |
| `/schedule <+duration\|HH:MM> <prompt>` | 在指定时间运行一次 prompt；`/schedule stop [id]` 清除 |
| `/code-review [focus]` | 内置 prompt：审查当前 diff 的正确性、回归和测试缺口 |
| `/security-review [focus]` | 内置 prompt：按注入、路径、secret、SSRF、授权等维度审计当前 diff |
| `/simplify [scope]` | 内置 prompt：在不改变行为的前提下精简改动 |
| `/verify [scope]` | 内置 prompt：跑格式化、构建、测试并实际验证改动，要求给出证据 |
| `/fork [name]` | 不带参数打开用户消息 picker，选中后 fork 到该消息之前（末行可选整段对话）；带名字时 fork 当前 session（默认共享工作区；显式 `--worktree` 才建 worktree） |
| `/perm` | 弹窗搜索并选择执行模式：`chat` / `plan` / `build` / `auto` / `full`；也可直接 `/perm <mode>` |
| `/exit` / `/q` | 保存草稿并退出整个 eix 客户端（不关闭 session pane；旧名 `/quit` 仍可用） |
| `/close` | 保存草稿并关闭当前 session；如果它是最后一个 pane，同时退出 eix |

在 prompt 里以 `!` 开头（例如 `!cargo test`）会直接在当前 session 的 cwd 里执行 shell：走同样的
沙箱；写命令先抓 tree snapshot，只读 session 只允许风险分析判为只读的命令。命令和输出以 tool
卡片的形式留在转录里。

### 19.2 工具、审批与沙箱

daemon 向模型暴露这些工具。下表的“默认审批”按默认配置概述；`build` 模式下工作区内的
低/中风险 `apply_patch` 默认直接应用（仍保留 snapshot 和 patch 记录），
`tools.auto_apply_workspace_edits = false` 或显式规则要求时才改用审批卡片。

| 工具 | 行为 | 默认审批 |
| --- | --- | --- |
| `apply_patch` | Codex 语义：`input` 字段承载 `*** Begin Patch` 文档，完成 Add / Update / Delete 文件，Update 可带 `*** Move to:`，支持 `*** End of File`；严格校验（Add 每行必须 `+`、目标不可重复、exact → rstrip → trim 匹配）后统一写入 | 工作区内低/中风险直接应用（保留 snapshot）；其余审批 |
| `exec_command` | 在 cwd 内执行命令（默认 `$SHELL -lc`，可传 `shell` / `login: false` / `tty`）；`yield_time_ms` 提前让出输出，`timeout_ms` 是硬超时（到点 kill 进程组），`max_output_tokens` 限制输出；`sandbox_permissions` / `additional_permissions` 可临时放宽沙箱。读文件用 `cat` / `sed -n 'a,bp'` / `nl -ba` / `awk` / `rg -n` / `fd` / `ls`；输出截断时提示从第几行继续，二进制输出改报摘要 | 只读命令放行；构建在沙箱内放行；`require_escalated` 或额外权限强制询问；未知/破坏性命令询问或拒绝 |
| `write_stdin` | 向仍在运行的 `exec_command` 会话写 stdin；空 `chars` 只轮询增量输出 | 轮询自动放行；写入随原命令审批结果 |
| `view_image` | 读取工作区图片（png / jpg / jpeg / gif / webp / bmp，≤ 10 MiB），tool result 之后追加一条带图 user message | 自动放行 |
| `use_skill` | 按名字加载内置或 `.eix/skills` 里的 Markdown skill 正文 | 自动放行 |
| `update_plan` | 整表替换当前 session 的计划（`explanation?` + `plan[{step,status}]`，状态 pending / in_progress / completed，最多一个 in_progress） | 自动放行 |
| `memory` | 读写当前仓库的跨 session 记忆（`add` / `replace`（可带 `old` 做唯一子串替换）/ `clear`）；sub-agent 的 `add` 只写 staging | 自动放行（只改 daemon 数据目录） |
| `web_fetch` | 抓取 http(s) URL 并转成纯文本（HTML 去标签，约 100 KB 上限） | 默认放行（只读 GET）；配置 `network_allow` 后只放行命中域名 |
| `web_search` | DuckDuckGo HTML 搜索，返回标题和链接（无需 API key） | 默认放行；配置 `network_allow` 时需包含 `duckduckgo.com` |
| `spawn_agent` | 起一个子 agent 并发处理独立任务，可用 `agent` 指定自定义 agent；子 agent 与父 session 共享工作区，写操作串行化，需要审批时显示在父 session 的卡片上并标注子 agent 名字 | 自动放行（子 agent 的写/询问由父 session 审批） |
| `send_message` | 给相关的子 agent 发一条消息（父 ↔ 子、同父兄弟）；以 `<agent-message from=…>` 形式进入对方的 prompt 队列，忙碌的 turn 在下一步折入 | 自动放行（只允许父子/兄弟关系） |
| `interrupt_agent` | 停止自己创建的子 agent：取消其运行中的 turn 并丢弃排队消息；已返回的结果不受影响 | 自动放行（只能停自己的子 agent） |
| `list_agents` | 列出本 session 创建的子 agent：`agent_id` / 名称 / 运行状态 / agent 类型 / 模型；用于并行 spawn 后找回 id | 自动放行（只读 daemon 状态） |
| `wait_agent` | 等待指定的子 agent 离开忙碌状态或超时返回；不阻塞父 turn 之外的调度 | 自动放行（只读 daemon 状态） |
| `followup_task` | 给已创建且空闲的子 agent 再跑一轮并等待结果；复用其历史与工作区，比重新 spawn 更省；忙碌或非亲生 child 会被拒绝 | 自动放行（写入由子 agent 自己的 turn 审批） |
| `context` | `action=new` 在下一轮开始时写入 `ContextCleared` 边界（旧消息仍留 transcript 但不再发给模型，本轮不受影响）；`action=remaining` 查询剩余 token 预算 | 自动放行（只改 daemon 状态） |
| `request_user_input` | 1-3 个问题，每题 2-3 个互斥选项；TUI 每问一个 tab，客户端自动追加 Other 自由输入 | 交互，不修改文件 |
| `tool_search` | 用 BM25 在 MCP / 插件 / 可选内置工具里检索，命中的 schema 加入本 turn 后续请求；plan 不可见；sub-agent 只检索可选内置工具 | 自动放行（只读元数据） |
| `mcp__*` | MCP server 暴露的工具 | 默认询问；已注册的只读类工具（`get_*` / `list_*` / `read_*` / `search_*`）自动放行；resource/prompt 只读 |
| `plugin__*` | 外部插件暴露的工具 | 默认询问（显式 allow / full 例外）；plan/sub-agent 不可见；执行前快照 |

所有路径默认都会做 workspace 沙箱检查（拒绝 `..` 和 symlink 逃逸；`full` 会解除 workspace
路径限制，但仍执行硬拒绝和 secret 保护）；工具输出先按
`max_output_bytes` 截断，进入 provider 上下文时再按 `context.tool_output_tokens` 做 head/tail
省略，完整输出仍保留在事件日志。一个工具批次里连续的只读工具（`view_image` /
`web_fetch` / `web_search`）以及风险分析判定为低风险只读且权限已放行的 `exec_command`
会并发执行（上限 16）。`apply_patch`、非只读命令、审批和交互调用是分段屏障，写后读取在
写入完成后执行；结果按调用顺序回填。子 agent 可以写：同一 workspace 内用 daemon 的写锁
串行化（覆盖快照、写入和 formatter），acquire / release 通过 `agent.lock` 通知父 session；
锁的粒度是一次工具调用，不是它启动的进程：命令超时让出（dev server、watcher）时立即释放，
不会把整个 workspace 锁到该进程退出；
需要人工决定的调用转发到父 session 的审批卡，多个子 agent 的请求排队逐个显示，摘要以
`sub-agent <name>:` 开头；`request_user_input` 不对子 agent 开放。

#### 工具发现（tool_search）

内置工具始终在请求里；MCP 与插件工具的 schema 默认不注入，只有 `tool_search {query, limit?}`
会把命中的 schema 加进本 turn 后续请求的工具列表（下一轮 provider 调用即可见）。检索用
BM25（对 name + description 分词，`mcp__server__tool` 的 `__` 会被拆成词），无命中的查询
不会暴露任何 schema；`limit` 默认 8、上限 20。这样接入多个 MCP server 时，每轮请求不必为
全部工具描述付 token。plan session 不暴露 `tool_search`，也拿不到延迟工具；sub-agent 可以
用 `tool_search`，但只检索可选内置工具（web / 图片 / LSP / 子 agent / memory），
MCP 与插件 schema 仍不可见。刷新仍走 MCP/插件自己的 `list_changed` 与 catalog 缓存。

`exec_command` 使用统一风险分析：shell tokenizer 会拆出每个命令段、输入/输出重定向、
`sudo`/`env` 等包装器、嵌套 `sh -c` 和命令替换。`git status`、`cat`、`grep`、`ls`、
`sed -n`、纯 `print`/`printf` 的 `awk`、`uniq`、`tr`、`cut`、`sort` 等只读过滤/查询命令
直接放行；工作区内的 `cd`（以及 `cd <workspace> && ...`）也直接放行，离开工作区的 `cd`
仍询问。相对路径经 `..` 或 symlink 离开 workspace 时，按边界逃逸直接拒绝（不再只是询问），
只有 `tools.external_directory` 显式列出的目标才放行；绝对路径和 `~` 仍是普通的站外读取，
按风险询问。`env` / `timeout` / `nice` / `command` 等包装器按实际执行的命令判断，只有
`sudo` / `doas` 额外标记提权；`env` 设置 `PATH`、`LD_PRELOAD`、`GIT_*` 等能改变命令
查找/加载/配置的变量时仍询问，普通 `FOO=1` 之类不受影响。`xargs` 仅在内层是 `wc` /
`ls` / `stat` 等只报告名称、元数据或计数的命令时放行，内容读取器和 `-a` / `--arg-file`
保持询问，但 `find ... | xargs cat | wc -l` 这类由下一段 `wc` 消费内容的管道可以放行
（只输出计数）。

`< file` 按读取处理，不会误判成写入；`> file` / `>> file` 仍按写入审批。命令替换
`$(...)` 和反引号会递归分析内部命令：内部只读时，`echo "$(find crates -name '*.rs' |
wc -l)"` 可直接放行；但命令替换的结果一旦被当作路径、脚本、`cd` 目标，或作为
非纯输出命令的普通参数（例如 `git` / `date` / `grep` 的选项），仍会询问。
静态、工作区内的 `for` 循环（字面量或通配符列表，如
`for f in crates/*/Cargo.toml; do ...; done`）会展开后逐条分析，`n=$(...)` 这类小写
局部变量赋值也不会再被当成未知命令；`printf -v` 仅允许写入小写局部变量。列表含绝对
外部路径、`..`、隐藏文件通配符，或循环体本身是未知/写入/嵌套控制流时仍会询问；通配符
首段需要字面前缀（`crates/*` 可以，裸 `*` / `*.rs` 会询问，避免展开成 `-o` 之类的选项）。

动态列表 `for f in $(...); do ...; done` 也会先判断生成命令的风险。生成命令必须是只读
且可放行的，例如 `find <工作区路径>`、`git diff --name-only`、`git ls-files`、
`git ls-tree -r --name-only`、`rg --files` / `rg -l`；管道后只允许 `grep` / `head` /
`tail` / 简单 `sort` 这类保持整行路径的过滤。循环体只把 `$f` 用于输出/测试
（`echo`、纯数据 `printf`、`test` / `[` / `true` / `false` / `:`），或用于带字面相对
前缀的路径，如 `cat "./$f"`、`sed -n '1p' "./$f"`、`wc -l "./$f"`（变量未使用也
可以）。`echo "$f"`、`printf '%s\n' "$f"` 和 `for f in $(find crates -name '*.rs'); do
echo "$f"; done | sort | head` 可直接放行。

路径参数必须带安全相对前缀，是因为命令替换会按空白拆分：路径片段可能以 `-` 或 `/`
开头，`cat "$f"` / `sort "$f"` 可能变成选项或外部绝对路径；`cat "./$f"` 则始终留在
当前工作区内。生成命令写到文件/网络/secret、读取工作区外、未知命令、带引号的
`"$(...)"` 列表、多个列表词、嵌套控制流、以及循环体写入或把输出接入 `sh` / `xargs` /
`sed` / `awk` 等执行器时仍会询问。`cargo test` / `npm test` 等构建命令默认在沙箱内
执行；`rm`、写入重定向、未知程序、脚本解释器、`find -exec`、网络命令等按风险询问。
`rm -rf /`、块设备 `dd`、`mkfs`、关机、fork bomb、私钥读取以及把 secret 占位符送进
网络/命令/MCP 调用会硬拒绝，`auto` / `full` 和任何 `allow` 规则都不能绕过。
`git push --force` 视为高风险，默认询问；`sed -i`、`awk` 的 `system`/重定向、`date -s`、
`ss -K`、`sort -o`/`-T`/`--files0-from`、`diff --paginate`、`find -files0-from`、
`xxd`/`uniq` 的第二个文件参数、`wc`/`du --files0-from` 等带副作用或动态文件集的选项同样
不会自动放行。`jq` 读取 `env`/`$ENV` 会硬拒绝，`jq -f` / `--from-file` 等无法检查的外部
脚本保持询问。

隐私边界：daemon 在把消息发给 provider 之前，会把密码、`sk-…` / Stripe / GitHub / Slack
等 token、Bearer、URL 凭据、PEM 私钥和 `password=` / `api_key:` 等赋值替换成带随机 salt 的
占位符。占位符只在本地工具（`apply_patch` / `view_image` / `update_plan` /
`memory` / `request_user_input` / `tool_search` / `use_skill`）的参数和最终文本里还原；`exec_command`、`write_stdin`、
`web_fetch`、`web_search` 和 MCP 参数不会还原，一旦出现占位符会被判定为 `secret-exfil`
并硬拒绝。URL 在审批卡片和审计事件里只保留 `?…` 之前的部分。占位符映射只在当前 provider
进程内保存；本地事件日志和 TUI 仍显示原文，方便审阅。图片内容不做文本脱敏，敏感截图不要上传。

`apply_patch` 会先生成 unified diff 和逐 hunk 预览，TUI 审批卡片、`eix chat` 和 `eix log`
都会显示；在 TUI 里用 `d` 全屏审阅可以按 hunk 选择应用，命令行用
`eix approve --hunks 0,2`（不带参数或空选择 = 整文件）。策略由 `tools:` 配置控制：

```toml
[tools]
max_output_bytes = 20000
command_timeout_secs = 60
max_parallel_subagents = 32  # 2/4/8/16/32/64/128/256；大规模任务可按需调高
sandbox = "auto"             # auto / required / off
sandbox_network = true       # false: no outbound connectivity in the jail
sandbox_read_paths = ["~/.cargo", "~/.rustup", "~/.cache", "~/.npm"]
sandbox_writable_roots = []
snapshots = true
external_directory = ["/tmp/eix-shared", "~/.cache/eix/**"]
network_allow = ["docs.rs", "*.github.com"]
```

显式规则按“具体度”选择，`deny` 全局优先，不会被 `auto` / `full` 绕过：

```toml
[[tools.rules]]
id = "block-rm"
tool = "exec_command"
command_regex = "^rm "
action = "deny"

[[tools.rules]]
id = "cargo-sandbox"
tool = "exec_command"
command = ["cargo", "test"]  # argv token 前缀，不是整条 shell 字符串
action = "sandbox"

[[tools.rules]]
id = "review-src"
tool = "apply_patch"
path = "src/**"
action = "ask"

[[tools.rules]]
id = "docs-allow"
tool = "web_fetch"
path = "https://docs.rs/**"
action = "allow"
```

- 规则字段是 AND 关系；`tool = "*"` 可匹配任意工具。`path` 对文件工具是 workspace 相对
  glob（`apply_patch` 从 patch 文档里的目标文件取），对 `web_fetch` 是 URL；`command` 是
  argv token 前缀（`exec_command` 读 `cmd`）。`deny` 只要**任一** shell
  段命中就拒绝（`echo hi && rm -rf build` 会命中 `command = ["rm"]`）；`allow` / `ask` /
  `sandbox` 要求**每个** shell 段都满足，所以 `cargo test && rm -rf /` 不会命中
  `command = ["cargo", "test"]`。带重定向的 shell 命令不会命中非 deny 的 `command` 前缀规则，
  避免 `echo hi` 的 allow 覆盖 `echo hi > /etc/passwd`。`signature` 匹配规范化后的完整参数。
  `command_regex` 用于复杂表达式，但更适合 `deny` 而不是 `allow`。
- `allow` 只放行风险分析本来会 ask 的调用；硬拒绝和命令中的危险段仍然优先。`sandbox` 表示
  必须在沙箱内执行，bwrap 不可用时转为 `ask`（只有 `full` 会直接放行）。`action = "deny"` 最先
  扫描所有来源，哪怕更具体的规则是 `allow`。
- 规则来源优先级为 `session > user > project > builtin`；具体度相同时越靠近当前 session 的
  来源胜出。项目 `.eix/config.toml` 只能收紧：`sandbox = "off"`、
  `sandbox_network = true`、`external_directory`、`network_allow`、额外
  sandbox 路径会被忽略，`allow` / `sandbox` 规则会降级为 `ask`，并写入
  `security_warnings`（`eix doctor` 可见）。
- 审批卡片上的 `a`（`Always allow`）只在中低风险出现：session scope 只存在内存，user scope
  追加到用户配置；文件工具按路径、shell 按单段 argv 前缀、其它工具按精确参数收窄。`HIGH` /
  `CRITICAL` 不提供 Always，服务端也会拒绝把它升级成持久规则。
- 每次工具决策都会写入 `permission_evaluated` 审计事件（action、风险等级、分类、命中规则
  及来源、沙箱状态；`auto` 分类器还会记录 decision / confidence / reason / model /
  cached / latency）；自动批准的写入仍会快照，`patch_applied` message 会带命中的规则 id。
- `web_fetch` / `web_search` 是只读 GET 类网络工具：默认放行；配置非空 `network_allow`
  后只放行命中域名。URL query 在展示和日志中脱敏，网络工具不会收到还原后的 secret。

`exec_command` 在沙箱模式下用 bubblewrap 隔离：系统目录只读，`/tmp` 是私有 tmpfs，
session workspace 可写；`sandbox_read_paths` 里的工具链缓存逐个只读挂载，整个 `$HOME`
不再默认暴露。网络默认关闭；`sandbox_writable_roots` 可额外开放工作区外目录。
`bwrap` 未安装时 `sandbox = "auto"` 会把需要沙箱的命令降级为强制审批，`required` 直接
阻断，`off` 完全关闭沙箱。`eix doctor` 会显示规则数量、网络和 bwrap 状态。

`build` 对未命中规则的默认 `ask` 仍然询问；`auto` 先把这些调用过静态风险筛：低风险 ask
直接询问，被风险分析器判为 `medium` / `high` 的才交给意图分类器，只有高置信度、与当前请求
直接相关的安全步骤才放行，超时 / 非法输出 / 低置信度仍然询问；`full` 直接放行。
三者都不会绕过硬拒绝、`deny` / 显式 `ask` 规则、`plan` 的只读上限或“必须沙箱”的失败路径
（`full` 在无 sandbox 时是例外）。一次 turn 不设固定工具往返上限，由模型自行结束
或用户中断；重复工具批次仍会被 doomloop 守卫终止。

#### 补丁审批与 staging

`apply_patch` 是唯一的写入入口。`ask` 决策下它阻塞在审批卡片上，卡片展示完整 diff 并支持
逐 hunk 选择；`build` 模式下工作区内低/中风险补丁默认直接落盘，只保留 snapshot 和
`patch_applied` 记录。模型侧只有 `apply_patch` 一个写入入口，编辑不会先 stage 到
shadow workspace。

daemon 仍保留 staging store，用于读取旧 pending 补丁并支持 `patch.apply` / `patch.reject`
（`patch.proposed` 事件、`<data-dir>/staging/<session>/<patch_id>.json`、应用前的冲突校验与
单文件快照）。这部分只服务历史数据，新的模型编辑不会再生成 staged 补丁。因为
`exec_command` 直接读写真实工作区，同一 turn 里先审批补丁、再跑 shell 时，shell 看到的是
已落盘内容；被拒绝的补丁则保持旧内容。

#### 执行前快照

`apply_patch`（直接写入或应用 pending 补丁时）和 `exec_command`（执行前）会先做一次快照，
落在 `<data-dir>/snapshots/<session>/<snapshot>/`：

- `apply_patch`：只复制它要改的那些文件；新增文件也会记下“原本不存在”（回滚时删除）。
- `exec_command`：复制整个 workspace（session 的 `cwd`），因为 shell 能改任何东西。
  `.git`、`target`、`node_modules`、`.venv`、`dist` 等派生目录不复制；单文件 > 8 MB、
  总量 > 200 MB、条目 > 5 万时跳过并计数；符号链接跳过。
- 每次快照写一条 `snapshot` 事件（`eix log` 显示为 `snap> file before call_1 — 1 file(s),
  0 skipped`），记录文件数、字节数和跳过数；抓取失败也会记 `ok = false`，并在工具输出里
  附一行 `[snapshot failed: ...]`。每个 session 保留最近 20 份，更早的自动清理。
- 快照字节只存在 `snapshots/` 目录，事件日志只做索引。`Snapshotter::restore` 已接进
  `session.rewind`：`eix rewind` 会按 `seq >= at` 倒序恢复快照并返回
  新 session。回滚是尽力而为的，恢复失败、缺失文件、被 prune 的旧快照都会在结果的
  `warnings` 里列出，`restored = false` 表示工作区没有完全回到切点。
- 大仓库可以设 `tools.snapshots = false` 关掉；关闭后不再记录 `snapshot` 事件。
  `eix doctor` 会显示当前开关。

### 19.3 Provider 自动重试

每轮 provider 调用失败后，daemon 会先判断错误类型再决定是否重试：

| 类型 | 例子 | 行为 |
| --- | --- | --- |
| 瞬时故障 | 连接重置/DNS/超时、HTTP 408/409/425、5xx、流被截断 | 抖动指数退避重试 |
| 限流 | HTTP 429、`overloaded` / `try again` | 有 `Retry-After` 时按它等待；否则至少 500ms 起步，再抖动指数退避 |
| 空响应 | 模型只返回空内容或空 reasoning | 视为瞬时故障重试，并在通知里标记 `empty_response` |
| 上下文超限 | HTTP 413、`context_length_exceeded`、`prompt is too long` | 先强制压缩上下文，再从压缩后的上下文重试 |
| 套餐/余额 | `insufficient_quota`、402、billing/credit 类错误 | 不重试，直接报错并保留草稿 |
| 鉴权/配置 | 400/401/403/404/422、无效 key、错误的 base URL | 不重试 |

- `retry_attempts` 是首次请求之外的额外次数，默认 8 次；瞬时故障从 `retry_base_ms`
  开始按 1x → 2x → 4x 增长（默认 250ms → 500ms → 1s → 2s …），加入最多 25% 抖动，
  单次不超过 `retry_max_secs`（默认 20s）。早期重试更密，后期等待更长，兼顾快速恢复和
  避免持续打满上游。
- `turn.retrying` 会带 `kind`（`transient` / `rate_limited` / `empty_response`），
  TUI 状态栏会显示“upstream error”“rate limited”或“empty response”。
- 重试发生在当前工具轮次内部，不会把整轮对话重新跑一遍；已经进入上下文的事件不变。
- 如果失败前已经向 TUI 流式输出了部分文本，daemon 会先发 `message.reset` 清掉这部分，
  再发 `turn.retrying` 显示“第几次重试/等待多久”；重试成功后不会重复显示旧内容。
- 中止（`Esc` / `eix abort`）会立即打断退避等待；重试耗尽后才把 session 标为 error。
- `/btw` 和自动摘要目前不参与这套 turn 级重试。

### 19.4 扩展系统

#### 其他 agent 兼容

默认只读取 eix 自己的 `.eix` / `~/.config/eix`。需要复用其他 agent 的资源时，在
`compations:` 中逐项打开：

| 开关 | 读取内容 |
| --- | --- |
| `claude_code` | `~/.claude` 与项目 `.claude` 下的 skills、commands、agents，以及 `CLAUDE.md` |
| `opencode` | `~/.config/opencode` 与项目 `.opencode` 下的 skills、commands、agents，以及 `AGENTS.md` |
| `codex_cli` | `$CODEX_HOME`（默认 `~/.codex`）与项目 `.codex` 下的 skills、prompts，以及 `AGENTS.md` |
| `gemini_cli` | `~/.gemini` 与项目 `.gemini` 下的 skills、commands（TOML）、agents，以及 `GEMINI.md`；也读 `.agents/skills` |
| `pi` | `$PI_CODING_AGENT_DIR`（默认 `~/.pi/agent`）与项目 `.pi` 下的 skills、prompts，以及 `AGENTS.md` / `CLAUDE.md`；也读 `.agents/skills` |

- 同一目录下原生 `.eix` 资源优先；更靠近 cwd 的项目层覆盖外层。
- 项目 `.eix/config.toml` 只能关闭兼容开关，不能开启；尝试开启会被忽略并写入 `security_warnings`。
- 只读取资源文件，不导入其他 agent 的 permissions、hooks、settings、provider 或 MCP 配置。
- Gemini 的 `{{args}}` 会转换成 eix 的 `$ARGUMENTS`；其他 agent 的命名占位符只保证原样保留。
- 兼容 agent 定义时只读取 Markdown 正文和 eix 支持的 frontmatter；Claude/Gemini 的工具列表不会被解释成 eix 权限。

#### Skills

原生和兼容来源如下（越靠近项目越优先；同一目录下 `.eix` > `.opencode` > `.claude`）：

```text
~/.config/eix/skills/<name>/SKILL.md          # 始终加载
<project>/.eix/skills/<name>/SKILL.md         # 始终加载

~/.claude/skills/<name>/SKILL.md              # claude_code
<project>/.claude/skills/<name>/SKILL.md
~/.config/opencode/skills/<name>/SKILL.md     # opencode
<project>/.opencode/skills/<name>.md
$CODEX_HOME/skills/**/SKILL.md                 # codex_cli
<project>/.codex/skills/**/SKILL.md
~/.gemini/skills/**/SKILL.md                   # gemini_cli
<project>/.gemini/skills/**/SKILL.md
~/.pi/agent/skills/**/SKILL.md                 # pi
<project>/.pi/skills/**/SKILL.md
~/.agents/skills/**/SKILL.md                   # gemini_cli 或 pi
<project>/.agents/skills/**/SKILL.md
```

内置 `frontend`（UI 设计指导）和 `engineering`（重构、数据模型、抽象边界、测试范围）两个
skill；用户或项目里的同名 skill 会覆盖它们。frontmatter 支持 `name`、`description`、
`allowed-tools`；正文是完整指令，可使用 `$ARGUMENTS`（全部参数）和 `$1`..`$9`（最高位
占位符吃掉剩余参数）。daemon 在 system prompt 里只列名字和描述，模型需要时调用
`use_skill {name, arguments}` 取正文，所以 skill 库很大也不会占用上下文。

`allowed-tools` 用逗号或空格分隔，支持 `*` / `?` 通配；加载该 skill 后，本 turn 内只允许
这些工具（多个 skill 的允许列表取并集，`use_skill` 自身始终可用）。Claude 风格的工具名
（`Read`、`Write`、`Edit`、`Bash`、`Grep`、`Glob`、`Task` 等）会映射到 eix 的对应工具。
限制在下一轮 user prompt 时清空。TUI 里 `/skills` 打开带正文预览的 picker，选中后插入
`@skill-name`（不再展开正文）；`/skills <name> [args]` 同样插入 `@name` 和额外参数。

#### 自定义命令与 agent

原生命令与 agent 始终加载；外部来源由 `compations:` 控制：

```text
~/.config/eix/commands/*.md           # 全局命令（旧 cmds/ 目录已不再读取）
<project>/.eix/commands/*.md          # 项目命令（可嵌套，team/name.md → /team/name）

~/.config/opencode/commands/*.md     # opencode
~/.claude/commands/*.md              # claude_code
$CODEX_HOME/prompts/*.md             # codex_cli
~/.gemini/commands/**/*.toml         # gemini_cli（{{args}} → $ARGUMENTS）
$PI_CODING_AGENT_DIR/prompts/*.md    # pi
<project>/.opencode/commands/*.md
<project>/.claude/commands/*.md
<project>/.codex/prompts/*.md
<project>/.gemini/commands/**/*.toml
<project>/.pi/prompts/*.md

~/.config/eix/agents/*.md            # 全局 agent
<project>/.eix/agents/*.md           # 项目 agent
~/.claude/agents/*.md                # claude_code
<project>/.claude/agents/*.md
~/.config/opencode/agents/*.md       # opencode
<project>/.opencode/agents/*.md
~/.gemini/agents/*.md                # gemini_cli
<project>/.gemini/agents/*.md
```

自定义命令在启动时自动加载一次；修改或新增命令文件后执行 `/reload` 重新加载，不会在每次
打开命令菜单时扫描磁盘。

命令本质上就是提示词模板：`~/.config/eix/commands/review.md` 会出现在 `/` 命令菜单里，输入
`/review <args>` 即展开模板并发送到当前 session。frontmatter 支持 `description`、`agent`、`model`；正文是模板，支持
`$ARGUMENTS`（全部参数）和 `$1`..`$9`（最高位占位符吃掉剩余参数）。没有占位符时参数
追加到末尾。例：

```markdown
---
description: Review a path
agent: reviewer
model: openai/gpt-5#high
---
Review $ARGUMENTS for bugs. Report file:line and a concrete fix.
```

agent 的 frontmatter 支持 `description`、`role`（`primary` / `subagent` / `both`）和
`model`；正文追加到 system prompt。Agent 不再携带权限或模式，执行能力由 session mode 决定。

`/agents` 只列 primary-capable agent；`spawn_agent` 的 `agent` 参数可指定
subagent-capable agent（模型会在 system prompt 里看到列表）。

#### 图片附件

`eix send --image shot.png "这个报错怎么修"`、TUI 里 `/image shot.png`，或直接把文件拖进
终端 / 粘贴路径后再发送。路径可以是相对/绝对路径、带引号或多个文件，也可以是
`file://` URI；TUI 只在所有 token 都是存在的图片时才接管粘贴，否则按普通文本处理。

TUI 在 transcript 中把 user 附件、assistant Markdown 里的本地图片、`file://`、
`data:image/...;base64,...` 内联图片，以及 provider 原生返回的 image part 渲染为终端缩略图
（Kitty / Sixel / iTerm2）。远程 `http(s)` 图片由后台线程下载（15 秒超时、单张 32 MiB 上限），
渲染路径只读内存缓存并在下载完成后重排，不会联网阻塞界面；没有图形协议或图片无法解码时
保留编号文字占位（按该消息/附件列表的 1-based 顺序为 `[image 1]`、`[image 2]`…）。
provider 返回的内联
base64 直接写入 assistant 事件，URL 形式保留为链接。

图片按 OpenAI 多模态 `content` 数组（`text` + `image_url` data URL）发送。原始字节存在
`<data>/blobs/<hash 前两位>/<sha256>`（内容寻址、自动去重），user 事件里只保留 hash、
MIME 和大小，所以回放/重连仍能看到同一张图，即使原文件被移动。旧 session 的内联 base64
仍然可读；`session.export` 会把 blob 内联进 JSON 以便跨机器导入，导入时再重新写入本地 blob。

路径同样受 workspace / `external_directory` 限制，默认最多 4 张、每张 8 MB。daemon 启动、
删除 session 时以及后台每 6 小时会清理没有被任何事件引用的 blob；默认保留 30 天
（`images.retention_days`），目录超过 `images.max_store_bytes` 时优先淘汰最旧的无引用 blob。
turn 运行中建议先等它结束再挂图片。

#### 语言服务器（LSP）

LSP 默认覆盖 bash、cpp、css、go、html、json、lua、markdown、python、rust、sql、toml、
typescript、yaml，无需配置；对应扩展名的文件第一次写入后懒启动相应 stdio server。daemon
发送 `initialize` / `initialized` / `didOpen` / `didChange`，收集
`textDocument/publishDiagnostics`，并把 `error/warning/... file:line:col` 附在写入工具的
结果后面（最多 50 条）。并行写段会先把同一 server 的所有目标文件一起打开，再收集一次诊断，
避免每个文件重复等待收集窗口。没有匹配 server 的文件完全不受影响；server 启动失败只附一条
`[lsp: ...]`（未安装的可执行文件同样如此），不会回滚写入。需要覆盖内置项或添加其他语言时，
可写 `[lsp.servers.<name>]`；显式条目会与内置列表合并，同名项覆盖。模型也可以主动调用只读
工具 `lsp`（`action=diagnostics` 或只读导航 `definition` / `references` / `hover` /
`document_symbols`）。

daemon 仍提供 `lsp.workspace` RPC，可扫描整个 workspace 并聚合 diagnostics（默认最多 200 个
文件、上限 2000，跳过 `.git` / `target` / `node_modules` 等目录）。配置热重载会清掉缓存的
server 进程，下一条写入重新启动。

#### MCP

`[mcp.servers.<name>]` 配置的 stdio server 会在首次 turn 时懒启动、握手，并读取
`tools/list`、`resources/list`、`resources/templates/list`、`prompts/list`（后三者由 server
能力决定）。工具以 `mcp__<server>__<tool>` 暴露。已注册的只读类工具（如 `get_*`、`list_*`、
`read_*`、`search_*`）默认放行；其余 MCP 工具仍需要审批，执行前会捕获一次工作区树快照。
`plan` session 和 sub-agent 看不到 MCP 工具；普通 session 也要先经 `tool_search` 发现。

资源、resource template 与 prompt 通过三个只读 meta-tool 暴露，不需要审批；它们和其他
optional 工具一样经 `tool_search` 发现（未配置 MCP 时不出现在目录里）：

- `mcp {action: list_resources|read_resource|list_prompts|get_prompt, server?, templates?, uri?, name?, arguments?}`

`templates: true` 列出 RFC 6570 `uriTemplate`，由模型展开参数后再用
`mcp action=read_resource` 读取。`resources/list`、`resources/templates/list`、`resources/read`、
`prompts/list`、`prompts/get` 都支持分页 cursor；二进制
resource 只报告 MIME 和大小，不会把 base64 塞进上下文。server 发来的
`notifications/{tools,resources,prompts}/list_changed` 会标记缓存失效，下一次 turn 或
`/mcp` 时重新读取。每个 server 可用 `allowed_tools` / `denied_tools` 过滤工具（`*` 和 `?`
通配，deny 优先；allowed 为空表示全部）；被过滤的工具既不出现在模型工具表里，也无法调用。
`/mcp` 显示 server 状态、工具/资源/prompt 数量和错误；`Space` 调用 `mcp.set_enabled`
启用或停用选中的 server，写入 `enabled` 并清空连接缓存，下一次 turn 或列表刷新时重新加载。

#### 插件（out-of-process）

插件是独立子进程，不是 Rust `dylib`，因此崩溃或死循环不会拖垮 daemon。`eixd` 通过
stdin/stdout 的 newline-delimited JSON-RPC 2.0 与插件通信，协议版本是独立的
`PLUGIN_API_VERSION = 1`。每个 `[plugins.<name>]` 条目最多启动一个 server 进程；
只有 `[[contributes.commands]]` 的声明式包不启动进程。

```toml
[plugins.echo]
enabled = true
manifest = "examples/plugins/echo/eix-plugin.toml"
timeout_secs = 30
```

`manifest` 指向 `eix-plugin.toml`，其中声明 `schema = 1`、`name`、`version`、
`api_version = 1`、`capabilities`、`[components.server]` 入口和可选的声明式命令。
也可以直接写 `command` / `args` 跳过 manifest。manifest 的 capability 是“申请”，
配置里的 `capabilities` 是“授权”；配置可以收窄，不能扩大 manifest 的申请。没有
manifest 且未写 `capabilities` 时默认只授予 `tools` + `commands`。`schema`、
`api_version`、`abi` 三个版本号互相独立，各自校验，不匹配即拒绝，没有回退路径。

启动握手：

1. daemon 启动子进程，发送 `initialize`（协议版本、插件名、host 版本、授权能力、
   workspace、数据目录和 `settings`）。请求是多路复用的，握手期间也能接收 host 调用。
2. 插件返回 `tools`、`commands`、`events`、`features` 和 `api_version`。
3. daemon 校验名称、能力、schema 和数量；未授权却声明贡献会启动失败，而不是静默放大权限。
   `hooks` / `ui` / `rpc` 已实现：hook 点、`UiNode` 视图树与插件 RPC 都按 capability 授权。
4. 工具以 `plugin__<plugin>__<tool>` 暴露，命令以 `plugin/<plugin>/<command>` 合并进
   TUI 的 `/` 菜单；提示词命令支持 `$ARGUMENTS` / `$1..$9`，声明了 `action` 的命令走
   `plugin.command.run`，由前端触发。

插件工具**默认需要审批**（显式 `allow` 规则或 `full` 模式除外），风险类别为
`plugin`，执行前会抓工作区快照；`auto` 模式的分类器不会替插件工具放行。`plan` session
和 sub-agent 看不到插件工具。插件命令不会覆盖内置命令或用户 Markdown 命令。
`allowed_tools` / `denied_tools` 支持 `*` / `?`，deny 优先。

能力边界：

- `tools`：注册模型工具；结果使用 content blocks（text/image/resource/diff/json）。
- `commands`：注册提示词命令，可来自 manifest 或运行时握手。
- `events`：订阅 daemon 通知（如 `session.*`、`tool.completed`）。投递是 fire-and-forget，
  慢插件不会阻塞 turn。
- `storage`：使用 host 管理的 SQLite KV（`global` 或 `workspace:<path>`，按插件名隔离）。
- `hooks` / `rpc` / `ui`：插件可声明 hook 点、跨插件 RPC 和 `panel` / `status` / `picker`
  文本界面；`UiNode` 由 TUI 渲染为文本 overlay，按钮/表单通过 `/plugins act` 驱动，
  `ui.pick` 打开插件 picker。
- `network` / `workspace_read` / `workspace_write` / `secrets` / `jobs` / `sessions_read`：
  按 capability 与 allowlist 授权，具体边界见 `docs/plugins.md`。

**安全边界**：能力校验限制的是 host API，不是操作系统。插件仍以 daemon 用户身份运行，
可以直接读写该用户可访问的文件，因此只应安装可信插件。需要强隔离时应使用单独的
用户/容器运行 daemon；项目配置永远不能添加插件。

相关 RPC：`plugin.list`（状态 `disabled` / `starting` / `ready` / `degraded` / `failed` /
`stopped`、工具/命令数、错误）、`plugin.commands`（TUI 命令目录）、
`plugin.restart {name}`（重启单个插件）。`/reload` 会重新读取插件配置并重启全部插件。
`plugin.list`、工具目录和命令刷新时会检查子进程：意外退出会标记为 `failed`，移除它的
工具和命令，`plugin.restart` 可以重新拉起。daemon 正常退出时发送 `shutdown` 通知并短暂
等待，不响应的插件会被强制回收。`storage` 每个插件最多 10,000 行 / 16 MiB，超限的
`host.storage.set` 返回错误，需要删除旧键释放空间。完整示例见
`examples/plugins/echo/`。目标架构（更多贡献点、hooks、UI、细粒度授权、分发与路线图）
见 `plugins.md`。

### 19.5 HTTP API 与远程 attach

除 Unix socket / TCP 外，还可以只开一个 HTTP 端口给脚本、SDK 或 Web 前端用：

```toml
[server]
http = "127.0.0.1:7778"   # 或用 EIX_HTTP
token = "..."             # 与 TCP 共用；开 http 时必填
```

- `GET /health`：无需认证，返回 `{"ok":true,"version":"..."}`。
- `GET /openapi.json`：无需认证，返回 OpenAPI 3.1 文档（所有路由、认证方式、请求/响应
  schema），可直接生成客户端或导入 Swagger UI。
- `GET /stats`：daemon 统计（version / uptime / sessions / events / db_bytes / blob 数量与
  大小 / skills / MCP server 数 / 默认模型），需要认证。
- `POST /rpc`：body 是一个 JSON-RPC 请求，返回一个 JSON 响应；认证头为
  `Authorization: Bearer <token>` 或 `X-Eix-Token: <token>`。
- `POST /pair`：无需认证，body `{"code":"...","name":"..."}`，把 `eix pair` 生成的一次性配对码
  兑换成持久客户端 token（响应 `{"token":"...","client":{...}}`）。code 忽略大小写和连字符，
  5 分钟有效且只能用一次；daemon 只存 token 的 SHA-256。60 秒窗口内 20 次失败返回 429，
  其余无效/过期 code 返回 401。
- `GET /events`：同样认证，Server-Sent Events 流；每条 `data: {notification}`。
  可加 `?session_id=<id>`（可重复或逗号分隔）只接收该 session 的 notification；没有
  `session_id` 的全局 notification 仍会送达。`?all=1` 或不带参数接收全部。

所有响应（包括错误和 SSE）都带 CORS 头，浏览器可直接调用；`OPTIONS` 预检无需 token，
返回 204。HTTP 是一次请求一条连接（SSE 除外）；body 上限 8 MB，`/health`、`/openapi.json`
和 `/pair` 不需要 token。

静态 `server.token` 仍是给脚本/服务端用的共享凭证；交互式客户端走配对更安全：

```sh
eix pair --name laptop        # 打印 1a2b-3c4d-... 和到期时间
curl -s localhost:7778/pair -H 'content-type: application/json' \
  -d '{"code":"1A2B3C4D5E6F7A8B"}'
eix pair list                 # id / name / created / last used / status
eix pair revoke <id>          # 立即生效（HTTP 与 TCP 认证都查同一张表）
```

`pair.create` / `pair.list` / `pair.revoke` 只能通过本地 Unix socket 调用；已配对客户端不能
再生成或撤销其他客户端。

所有响应（包括错误和 SSE）都带 CORS 头，浏览器可直接调用；`OPTIONS` 预检无需 token，
返回 204。HTTP 是一次请求一条连接（SSE 除外）；body 上限 8 MB，`/health` 不需要 token。

```sh
curl -s localhost:7778/health
curl -s localhost:7778/stats -H "Authorization: Bearer $EIX_TOKEN"
curl -s localhost:7778/rpc -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"method":"session.list","params":{}}'
curl -N "localhost:7778/events?session_id=$SESSION_ID" \
  -H "Authorization: Bearer $EIX_TOKEN"
```

Rust 项目可以直接依赖 `crates/eix-sdk`（`eix-sdk`），它封装了 health/stats/session.create/
prompt.submit/cancel/approval.respond，并把 `/events` 变成 `Stream<Item = Notification>`：

```rust
use futures_util::StreamExt;

let client = eix_sdk::Client::new("http://127.0.0.1:7778", std::env::var("EIX_TOKEN")?);
let stats = client.stats().await?;
let mut events = client.events(&[session_id.as_str()]).await?;
while let Some(notification) = events.next().await {
    let notification = notification?;
    // ...
}
```

TypeScript / 浏览器侧使用 `clients/ts`（无依赖，`fetch` + 自己解析 SSE）：`health` / `stats` /
`openapi` / `pair` / `events` / `rpc`，以及 `createSession` / `attach` / `prompt` /
`promptStream` / `approve` / `always` / `deny` / `answer` 等类型化封装。
`promptStream` 先订阅 `/events` 再提交 prompt，避免漏掉开头的 delta；`events()` 是
`AsyncGenerator<Notification>`，可直接配合 `for await`。

默认只监听 Unix socket（0600，靠文件系统权限保护）。要跨机器用，在配置里打开 TCP：

```toml
[server]
tcp = "127.0.0.1:7777"    # 或用 EIX_TCP
http = "127.0.0.1:7778"   # 可选；或用 EIX_HTTP
token = "..."             # 打开 tcp/http 时必填，非空
```

设置 `tcp` 后 token 是强制的（配置校验会拒绝空 token）。TCP 连接必须把 `auth {token}`
作为**第一个**请求：校验通过前不会返回任何数据或事件，失败则返回 `unauthorized` 并断开。
认证接受静态 `server.token` 或任一未撤销的配对 token（同样只比对 SHA-256 哈希）；静态 token
比较不会在第一个不同字节短路。Unix socket 仍然不需要 auth。

```sh
eix --tcp 127.0.0.1:7777 --token "$EIX_TOKEN" ls
eix --tcp 127.0.0.1:7777 --token "$EIX_TOKEN" tui
```

CLI/TUI 的 `--tcp`（或 `EIX_TCP`）会改用 TCP，`--token`（`EIX_TCP_TOKEN`）带上凭证；
TCP 端点是远端，`eix` 不会尝试在本地拉起 daemon。Unix 连接默认收到所有 session 的广播；
任何连接（含认证后的 TCP）都可以用 `session.subscribe {session_ids}` 把广播收窄到指定
session（`null` 恢复全部）；外部 client attach 后应只订阅自己打开的 session。

### 19.6 Neovim 插件集成

eix 不提供内置 Neovim 前端。Neovim 插件是普通 daemon client，通过 Unix socket（或 TCP + token）
使用同一套换行 JSON-RPC；buffer、窗口、键位和 picker 都由插件自己实现。

- 传输、认证、消息格式、常用请求/通知和最小 Lua 传输层见 [`docs/nvim.md`](nvim.md)。
- 插件用 `session.subscribe` 收窄广播，用 `session.events` 补历史，用 `message.delta` 做流式刷新；
  收到 `stream.lagged` 时应重新拉取缺失的 `seq`。
- 每个 Neovim 进程是独立 client，共享同一个 daemon；同一 session 的 turn 由 daemon 串行化。
- HTTP/SSE 也可作为插件传输方式，见 §19.4。

### 19.7 Agent Client Protocol（ACP）

`eix acp` 在 stdio 上实现 ACP v1，编辑器（Zed 等）把它当普通 agent 子进程启动。适配器只做协议
翻译，session、事件日志、worktree、MCP 和审批仍由 daemon 持有，避免把编辑器状态塞进 daemon：

- session：`session/new` 用 `session.create`（`worktree:false`，cwd 来自客户端），`session/load` 用
  `session.attach` 回放全部事件，`session/close` 取消并释放。
- prompt：`session/prompt` → `prompt.submit`；`message.delta` / `reasoning.delta` 转成
  `agent_message_chunk` / `agent_thought_chunk`，`turn.completed` 决定 `stopReason`
  （`end_turn` / `cancelled`）。取消走 `session/cancel` → `prompt.cancel`。
- 工具与审批：`session.event` 的 tool call/result 映射为 `tool_call` / `tool_call_update`；
  `tool.approval_required` 映射为 `session/request_permission`，编辑器选择回写
  `approval.respond`（`allow-always` → `Always` + session scope）。`request_user_input` 没有
  tab，按问题顺序逐个发 permission 请求，收齐后一次 `input.respond`；拒绝即取消 turn。
- 模式：`chat` / `plan` / `build` / `auto` / `full`，`session/set_mode` 映射 `session.mode`。
- 只声明已实现能力：文本 prompt、`resource_link`、内嵌文本、`loadSession`、`session/close`；
  不声明图片/音频和 MCP over ACP。客户端传入的 `mcpServers` 会被忽略并在 stderr 提示。

### 19.8 Provider 协议、凭据与运行时模型

**协议**：`[providers.<name>] kind` 取值 `openai`（默认，含所有兼容端点）、`anthropic`、
`gemini`；`[[models]] kind` 可按模型覆盖。`Config::route` 返回 `provider`（凭据查找 key）、
`kind`、`endpoint`、`model`，daemon 按 `kind` 分派：

| kind | 请求 | 认证头 | 备注 |
| --- | --- | --- | --- |
| `openai` | `POST <base>/chat/completions`，SSE | `Authorization: Bearer` | 沿用原 adapter |
| `anthropic` | `POST <base>/v1/messages`，SSE | `x-api-key` + `anthropic-version` | system 独立字段、`tool_result` 合并进 user、`max_tokens` 取路由的 `max_output_tokens`（`[[models]]` 覆盖优先，否则 `provider_runtime`） |
| `gemini` | `POST <base>/v1beta/models/<model>:streamGenerateContent?alt=sse` | `x-goog-api-key` | `functionCall` / `functionResponse` 转换、Gemini 不接受的 JSON Schema 关键字剔除、`thought` 映射 reasoning |

模型目录按同样协议读取 `/models`：Anthropic 用 `data[].id/display_name`，Gemini 用
`models[]` 并过滤不支持 `generateContent` 的条目。目录失败只产生 warning。

**凭据**：解析顺序为 config 内联 `api_key` → `api_key_env` → `<data_dir>/auth/<provider>.json`。
凭据文件 0600，写入用临时文件 + rename；daemon 每次请求按需读取，所以 `eix auth login/logout`
立即生效，不需要重启或 `config.reload`。`eix auth list` 和 `model.list` 只暴露来源标签
（`config` / `env:NAME` / `store:api-key` / `store:oauth` / `missing`），不返回密钥。
OAuth 为配置驱动：`[providers.<name>.oauth]` 提供 authorization/token endpoint、client id/secret、
scopes、redirect URI 和额外参数，走 authorization-code + PKCE + loopback 回调；token 响应中的
`refresh_token` 会保留，过期前 60 秒自动 refresh 后写回。

**运行时默认模型**：`model.use` 设置 `ArcSwap<Option<String>>` 覆盖，只影响没有 `session.model`
pin 的 session；`config.reload` 保留覆盖，daemon 重启或 `model.use` 传 `default` / 空值恢复配置
默认。这样切换模型不修改配置文件，也不影响正在固定模型的 session。

## 20. 实现状态

> 只列结论；实现细节见 §19，阶段计划与设计转向见 §16。这不是稳定 API 承诺，
> 以代码和 `crates/eix-core/src/protocol.rs` 为准。

| 领域 | 已落地 |
| --- | --- |
| 内核与协议 | `eixd` daemon（SQLite 事件日志、attach / detach、广播、被 `eix` 自动拉起）；OpenAI 兼容流式（SSE / 取消 / 错误）；按连接订阅过滤（`session.subscribe`）；TCP + token 远程 attach |
| TUI 与输入层 | 多 pane 自动平铺与焦点切换；自研 Vim 输入框（normal / insert / visual、motion + operator + count、undo、复制到剪贴板）；转录 Markdown / 公式 / 图片渲染，选择即复制、块折叠、`gf` / `gx`、revert / rewind / fork 菜单；统一 picker（sessions / files / grep / git / worktrees / branches / images / context）；草稿持久化、`@` 补全、自适应高度；attention 与通知；`[theme]` 与可配置键位；内嵌面板 `/stats`（`<Space>w`）、`/context`、`/timeline`、`/doctor` |
| 工具、沙箱与审批 | 工具面收敛为 `apply_patch` + `exec_command` + `write_stdin` / `view_image` / `update_plan` / `web_fetch` / `web_search`；workspace 沙箱（`..` / symlink 拒绝、bubblewrap）；审批门禁（mode × rules、风险分析、`auto` 分类器、deny 优先）；side-by-side diff 审批、hunk 勾选、编辑 / 打开 / 拒绝；staging store；执行前快照、写入后 formatter、prompt `!<cmd>` |
| Session 与上下文 | 五种执行模式；sector 预算与 token 记账、AGENTS.md 注入、自动 drop / pin / compact；fork / rewind / revert / redo 与工作区回滚；git worktree；集成队列（rebase → 测试 → ff merge）；session archive / delete / export / import / timeline / undo / redo；`request_user_input` |
| 项目与协调者 | `projects` 表与会话归属（`sessions.project_id`，可空，缺省行为不变）；项目根解析（git 归主仓、非 git 目录自身，不向上寻找）；建 session 自动创建只读协调者（Plan 模式、全局列表隐藏）；`project.list` / `project.coordinator` / `project.inbox`（待审批与提问的只读投影，处理复用 `approval.respond` / `input.respond`）；`RiskAssessment::is_read_only` 供并发判定；`.eix/PROJECT.md` 按项目根注入（worktree 内 session 同样生效，`.eix/project.toml` 待做）。设计见 `DESIGN-projects.md` |
| 任务编排 | `tasks` / `task_leases` / `path_owners` 三张表；`task.create` / `task.list` / `task.assign` / `task.cancel`；派发按「同需求分组 → 写集（路径 + 行区间）」判冲突，候选按 idle ↓ / affinity ↓ / locality ↓ / load ↑ / session_id ↑ 全序挑选，派发只是放置，不预留文件：与某运行中任务的写集重叠就投给同一个 worker 排队（冲突任务跑完再执行），写集不相交则交给空闲 worker 并行，全部忙碌且互不重叠时开同目录 sibling session 并行（不建 worktree/branch），都不满足就继续排队、从不报错；`apply_patch` 成功后记录 `path_owners` 供 affinity/locality 排序；文件锁按单个文件在写入前取得、写入结束（成功、失败、取消）立即释放，锁内只做这一次写入；多文件一次全取或全不取（不会持有一半再等另一半），同一持有者重入只加引用计数；每把锁带 TTL，超时由后台 reaper 或下一次取锁就地回收并记录持有者，任务落到终态或会话消失时立即释放，因此某个持有者死掉最多让该文件短暂不可写；按 worktree 的 `index_lock` 只串行化改写索引的 git 命令（`add` / `commit` / `checkout` / `reset` / `restore` / `stash` / `rebase` / `merge` / `worktree add\|remove\|prune`），其余 git 读命令保持并行；`task.assign` 真正提交 turn（写集作为边界写进 prompt），turn 结束按成功/取消/失败把任务置 done/failed 并释放租约 |
| 扩展系统 | 子 agent（`spawn_agent`）；Skills（原生 + 五种兼容）；Markdown 命令与 agent；MCP（stdio + HTTP、OAuth、`mcp__*` 审批）；外部插件（`eix-plugin.toml`、`plugin__*`、插件存储）；编辑器插件协议（`session.subscribe` / `session.events`）；LSP diagnostics；图片附件 |
| Provider 与模型 | 多 provider 命名 endpoint 与 `/models` 自动拉取；`openai` / `anthropic` / `gemini` 原生协议；`eix auth` 与 OAuth 凭据（0600）；`model.use` 运行时默认模型（`ArcSwap`） |
| 客户端、API 与集成 | CLI 子命令族；HTTP API（`/health`、`/openapi.json`、`/pair`、`/stats`、`POST /rpc`、SSE `/events`）；客户端配对与撤销；SDK（Rust / TypeScript）；ACP 适配器；Neovim 插件文档 |
| 工程 | 配置分层 + 占位符 + 热重载 + `cli.json`；日志脱敏；GitHub Actions CI（fmt / clippy `-D warnings` / test） |

### 20.1 尚未实现

- [x] 外部插件的 TUI widget host 与 action command（文本 overlay host、`ui.render` /
      `ui.action` / `ui.pick` 与 manifest `action` 命令均已落地，见 §19.4 与 `docs/plugins.md`）
- [ ] picker：外挂 `agent pick`/`fzf`（diff hunks、多选、frecency、`#` 匹配度与文件语法
      高亮预览已落地，见 §8）
- [ ] 开放问题：worktree 外主仓库的只读范围（默认模型端点与远程广播默认已定，见 §17）
