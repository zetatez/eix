# eix — Project 设计（提案）

> 状态：**P0–P4 已实现**（`projects` 表与根解析、`sessions.project_id` / `role`、
> `/projects` 按真项目分组、协调者自动创建、`project.inbox` 投影、`tasks` / `task_leases` /
> `path_owners`、`task.*` 派发与租约、per-worktree `index_lock`、路由排序与自动 fork、
> `task.assign` 真正提交 turn、`.eix/PROJECT.md` 按项目根注入、`.eix/project.toml` 的
> `write_owners` / `test_command` / `shared_target`、非 git 目录的按文件并发、协调者工具面
> `spawn_task` / `route_task` / `report`、`/tasks` 任务板、`project.*` 与 `task.*` 的 REST 路由）。
> 未实现见 §11 末尾。行号引用以写作时的 `master` 为准。

## 1. 目标

给 eix 增加一个**以 project 为第一视角**的交互层：

1. 用户向 project 发送任务，project 自动决定由哪个 session 执行。
2. 同一 project 下多 session 并发写、并发读，写入不互相破坏。
3. 协调者（coordinator）负责调度与汇报，自己不改代码。
4. 现有 session 语义与窗口布局完全保留，两套逻辑并存。

非目标：不引入「流程引擎」，不做跨机器编排，不替换 session/pane 模型。

## 2. 概念

```
Project  (root = git common dir 的父目录 / 目录自身)
├── Coordinator session   role = coordinator，只调度、只汇报
├── Session A ── task 1 ── 共享主 worktree
├── Session B ── task 2 ── 共享主 worktree（写集不相交）
└── Session C ── task 3 ── 独立 worktree（与 A 写集相交，fork 而来）
```

| 概念 | 角色 |
| --- | --- |
| Project | **归属与调度单元**：任务板、并发视图、项目约定 |
| Session | **执行与隔离单元**：事件日志、快照、worktree、审批（语义不变） |
| Task | **可路由的工作项**：有写集、状态、归属 session |
| Coordinator | 一个 `role = coordinator` 的普通 session |

三条原则：

- **单源真相，多处投影**。审批/提问只在 daemon 内存里存一份；协调者视图是投影，不是副本，所以「一处处理完另一处消失」不需要同步代码。
- **协调者是 session**，不是第六种实体。日志、压缩、快照、导出、审批模型全部复用。
- **项目是归属键**，不是执行单元。执行仍是 session，隔离仍是 worktree。

## 3. 项目标识

```rust
enum ProjectRoot {
    Git(PathBuf),  // git common dir 的父目录
    Dir(PathBuf),  // 非 git：目录自身
}

async fn resolve_root(cwd: &Path) -> Option<ProjectRoot> {
    if let Some(repo) = worktree::main_repo(cwd).await {   // worktree.rs:72
        return Some(ProjectRoot::Git(repo));
    }
    Some(ProjectRoot::Dir(cwd.canonicalize().ok()?))
}
```

规则：

1. git 仓库（含 linked worktree）一律归到 `main_repo()`，因此 `~/git/eix`、`~/git/eix/src`、
   `~/git/eix/.worktrees/feat` 是**同一个** project。
2. 非 git 目录**就是它自己**，绝不向上寻找 `AGENTS.md` 或 `.eix/`：隐式上溯会让项目边界不可预测。
3. 符号链接、相对路径、`~/x` 一律 `canonicalize()`，避免同一个目录出现两个 project。

`projects.root` 为 `UNIQUE`，`id` 用短 hash（`prj_xxxx`）便于日志与 URL。

## 4. 数据模型

```sql
CREATE TABLE projects (
  id             TEXT PRIMARY KEY,
  root           TEXT NOT NULL UNIQUE,
  kind           TEXT NOT NULL,          -- git | dir
  name           TEXT NOT NULL,
  coordinator_id TEXT,                   -- 项目对话的 session id
  created_at     INTEGER NOT NULL,
  updated_at     INTEGER NOT NULL
);

ALTER TABLE sessions ADD COLUMN project_id TEXT;   -- NULL = 未归属，行为与今天一致
ALTER TABLE sessions ADD COLUMN role TEXT;         -- worker | coordinator

CREATE TABLE tasks (
  id          TEXT PRIMARY KEY,
  project_id  TEXT NOT NULL,
  title       TEXT NOT NULL,
  body        TEXT NOT NULL,
  state       TEXT NOT NULL,             -- queued | running | done | failed | cancelled
  session_id  TEXT,                      -- 派给谁；排队时为空
  write_set   TEXT NOT NULL DEFAULT '[]',-- JSON: 预计写入的路径
  read_set    TEXT NOT NULL DEFAULT '[]',-- JSON: 需要读的路径
  priority    INTEGER NOT NULL DEFAULT 0,
  attempts    INTEGER NOT NULL DEFAULT 0,
  created_at  INTEGER NOT NULL,
  started_at  INTEGER,
  finished_at INTEGER
);

-- 「同类任务发往同类 session」的观测来源，由 apply_patch 成功后写入
CREATE TABLE path_owners (
  project_id TEXT NOT NULL,
  path       TEXT NOT NULL,
  session_id TEXT NOT NULL,
  hits       INTEGER NOT NULL DEFAULT 0,
  last_at    INTEGER NOT NULL,
  PRIMARY KEY (project_id, path, session_id)
);

-- 写入租约：路由决策之外的最终兜底
CREATE TABLE task_leases (
  project_id TEXT NOT NULL,
  path       TEXT NOT NULL,
  task_id    TEXT NOT NULL,
  session_id TEXT NOT NULL,
  PRIMARY KEY (project_id, path)
);
```

关键：`sessions.project_id` 可空。不填就不影响任何现有代码路径。
**回填不放进 migration**（迁移里跑 `git` 会卡启动），而是在首次列项目时按需解析并缓存。

## 5. 路由算法

不按「同类任务」路由——「同类」无法可靠判定。改用可判定的不变量：

> 两个任务可以并发，当且仅当**写集不相交**，且不同时操作同一 git 索引。

「同类发往同类」是这条不变量的**观测结果**，不是输入。

### 5.1 判定顺序

```
route(task, project):
  1. 分类
     write_set 为空 且 plan 里每条命令都判为只读 -> ReadTask，否则 WriteTask
     只读判据见 5.4：grep / rg / nl / cat 这类读且无副作用的命令算只读

  2. 冲突集
     busy_writes = ∪ { 运行中任务的 write_set }
     same_group  = 与某运行中任务 conflict_group 相同（同一功能需求）
     conflict    = task.write_set ∩ busy_writes（路径 + 区间，见 5.5）

  3. 候选人
     ReadTask : 全部 session 都可（只读可插队）
     WriteTask: 需要某 worktree 上无运行任务的写集与之相交（区间重叠或未知）

  4. 排序（全序，保证可测试的确定性）
     a. affinity 降序 = path_owners 中 write_set 各路径的 hits 加权和（按 last_at 半衰）
     b. load     升序 = 该 session 运行 + 排队任务数
     c. locality 升序 = 与 read_set 的重叠度（上下文是否已预热）
     d. session_id 升序 = 打破平局

  5. 决策
     ⓪ same_group                       -> 一律排队（同一功能需求的改动必须串行，见 5.5）
     ① affinity > 0 且空闲              -> 直接投递
     ② affinity > 0 且忙、写集重叠       -> 投该 session 的队列（保上下文，串行）
     ③ affinity > 0 且忙、写集不重叠     -> fork 它到新 worktree，投给新 session
     ④ affinity = 0 且有无冲突空闲 session -> 投递（P2 共享主 worktree）
     ⑤ affinity = 0 且无空闲            -> 新建 session；git 项目且已有并发写者时开 worktree
     ⑥ coordinator 永不被投递
```

### 5.2 租约兜底

投递前在一个事务里对 `write_set` 写 `task_leases`（`INSERT ... ON CONFLICT DO NOTHING`）。
任一冲突则回到第 3 步重选，**不等待**。任务结束释放。这样即使路由有 race（两个任务同时到达），
也不会真的并发写同一文件。

### 5.3 失败回退

任务以失败或冲突终止时 `attempts + 1`，回队列，并把该 session 加入本任务的排除集，
避免同一处反复撞墙；`attempts` 超过阈值时上报协调者等待人工决定。

已实现：排除集落在 `tasks.excluded_sessions`（JSON 数组）。`retry_task` 在回队列前记下刚
失败的 session，放弃时不计；`assign_task` 的候选过滤跳过它们。显式传 `session_id` 时忽略
排除集——那是用户点名要的 worker。

### 5.4 只读判据

一个任务算只读，当且仅当：`write_set` 为空，**并且**它要执行的每条命令都被现有分类器
（`risk.rs::assess_command`）判为「读且无副作用」——`grep`、`rg`、`nl`、`cat`、`head`、
`wc`、`sort`、`git log/diff/show` 这类。判据复用已有的风险评估结果，不引入新的
`read_only` 布尔：模型自称只读不作数，分类器说了才算。

新增 `RiskAssessment::is_read_only()`：类别只含 `Read` / `SecretRead` / `ExecSafe`
才算只读；出现 `WriteLocal`、`WriteExternal`、`GitPublish`、`GitRewrite`、`Destructive`、
`Network` 或 `hard_deny` 中任意一项就不是。命令里带 `>` 重定向、`sed -i`、`tee`、
`xargs rm` 一律不算只读——这也是把它们排除在并行的最省事办法。

判不出来（分类器给出 `ExecUnknown`）时按写任务处理：偏保守，不会误并行。

### 5.5 同一功能需求必须串行

只比路径不够：同一个文件里改两个不同函数，路径相等但字节区间不相交，可以并行；
而同一功能需求的两次改动即使落在不同文件，也必须串行（否则两次改动互相看不见对方的中间态）。

所以写集带区间，任务带分组：

```rust
struct WriteIntent {
    path: PathBuf,
    /// 已知的改动行区间（`apply_patch` 的 hunk 或显式声明）；`None` = 整文件，未知即冲突。
    ranges: Option<Vec<(u32, u32)>>,
}

struct Task {
    // ...
    /// 同一功能需求共用一个分组名（协调者建任务时填，例如 `feat-login`）。
    /// 同组任务永不并行，即使写集完全不相交。
    conflict_group: Option<String>,
}
```

判定顺序（可判定、确定性、可测试）：

1. `conflict_group` 相同 → 冲突，排队。这是用户的显式声明，优先级最高。
2. 分区组不同或为空时，按 `WriteIntent` 判：
   - 路径不同 → 不冲突（可以 fork 或投给别的 session）。
   - 路径相同、两边 `ranges` 都存在且**不相交** → 不冲突（同一文件不同函数，走 fork）。
   - 路径相同、任一侧 `ranges` 缺失、或区间相交 → 冲突，排队。
3. 协调者填不出 `ranges` 又不填 `conflict_group` 时，退化为整文件冲突 → 排队（保守）。

这条规则把「同功能需求串行、同文件不同函数并行」变成两个字段的比较，不需要语义理解。

## 6. 并发（P2 级）

现有基础：`WriteLocks`（`server.rs:932`）按 canonical cwd 一把 `RwLock`，外加按文件的 mutex；
只传路径的调用走共享读锁。需要补齐三件事：

| 问题 | 处置 |
| --- | --- |
| 两个 turn 同时写同一 worktree 的不同文件 | 已有 per-file mutex，但必须**按路径排序后逐把获取**，否则 A 写 f1→f2、B 写 f2→f1 会死锁。锁粒度是**单次工具调用**，不跨 turn 持有。 |
| git 索引是共享的 | 新增 per-worktree `index_lock`，只在 `git add/commit/stash/checkout/rebase` 期间持有。文件可并行写，索引操作必须串行。 |
| `target/` 之类构建产物互相踩 | 不致命但会慢。项目约定可声明 `shared_target = true`，让所有 worktree 共用一个 `CARGO_TARGET_DIR`。 |
| 快照 / rewind | 已按 session 存，天然隔离，无需改动。 |

**并发任务数不设上限**：只在 `task_leases` 和 `index_lock` 上排队，不设守卫计数。

## 7. 审批与提问上浮

**不复制状态**。新增一个只读 RPC：

```rust
"project.inbox" => // 该项目下所有 session 的 approvals + inputs（含排队中的）
// 每项带 owning session_id / approval_id / kind / risk / summary
```

- 协调者视图渲染这个投影。用户在协调者处按回车 → 调用**现有的** `approval.respond`
  （`server.rs:5541`）或 `input.respond`（`server.rs:5546`），参数用**持有者的** `session_id`。
- 在具体 session 处回答走同一条路径。所以「任意一处处理完，另一处自动移除」是免费的。
- 必须覆盖 `approval_queue`（`server.rs:1065`，每 session 一次只显示一张）：投影要列出排队的，
  回答时走现有 `resolve_approval` 自动弹下一张。
- 协调者上下文每个 turn 注入一次瞬态「任务板 + 待处理卡片」块，复用现有 transient notice 机制，
  不进缓存前缀。
- `interrupt` 策略不变：上浮只影响**可见性**，不改变是否抢占焦点。

已实现：积压卡片逐条出现在 `project.inbox` 的 `items` 里并带 `queued = true`（不再只有总数）；
协调者的每个 turn 由 `coordinator_turn_notice` 注入任务板与待处理卡片，作为 transient 消息
进 provider 上下文、不写入事件日志。

## 8. 协调者

- **自动创建**：项目里出现**第一个 session** 时，为该 project 建好协调者，写进
  `projects.coordinator_id`。用户不需要额外动作；已有协调者时不再重复创建。
- **也可以显式创建**：`/projects` 里对没有协调者的项目提供「创建协调者」入口
  （`project.coordinator` RPC），用于自动创建失败或用户删掉了协调者的情形。
  两条路径幂等：`coordinator_id` 非空就直接复用。
- **删除行为**：删掉协调者 session 只清空 `projects.coordinator_id`，不连带删项目；
  下一次建 session 或显式创建时再补一个。
- **在全局 session 列表中默认隐藏**（沿用 agent session 的隐藏规则，`session.rs:143`），
  但在该项目的 `/projects` 下钻列表中出现，所以用户仍可切过去对话。
- **工具面收窄为三个**：`spawn_task` / `route_task` / `report`。
  不给 `apply_patch`，不给 `exec_command`——从工具定义层杜绝它改代码。
- **可随时切过去对话**：`/project` 页面 `Tab` 在「子会话条 → 收件箱 → 输入框」之间循环，
  `Enter` 或点击子会话框把那个 session 开到新 pane；底部输入框直接给它发 prompt。
- **持续汇报**：两条互补的路径。`[projects] report_interval_secs`（默认 600，0 关闭）驱动
  `project_report_loop`，在项目有未完成任务且协调者空闲时投一条任务板快照；协调者每个 turn
  开始时再由 `coordinator_turn_notice` 注入一次瞬态任务板，覆盖「用户先开口」的顺序。
  任务进入终态时另有 `note_project_task` 立即通知。

## 9. 项目约定

复用现有指令层级（`context.rs:1894`，从仓库根逐层加载 `AGENTS.md`），不新造机制。
新增一个文件名 **`.eix/PROJECT.md`**，加入默认 `instructions_files` 列表：

| 层级 | 文件 | 作用域 |
| --- | --- | --- |
| 全局 | `~/.config/eix/AGENTS.md` | 所有项目 |
| **项目** | `<root>/.eix/PROJECT.md` | 协调者 + 该项目全部 session（含 worktree 内） |
| 子目录 | `<sub>/AGENTS.md` | 该目录下的 session |

关键：`PROJECT.md` 按 **project root** 注入，不按 session cwd，这样 worktree 里的 session 也能拿到；
协调者 cwd 就是 root，天然命中。

机器可读部分放 `.eix/project.toml`（可选）：

```toml
shared_target = true
test_command  = "cargo test"
[write_owners]              # 给路由当 affinity 先验
"src/api/**" = "api"
```

它遵守现有分层规则：项目层只能收紧策略，不能放宽权限。

## 10. 界面

- `/projects` 从「按 cwd 分组」升级为真项目列表：行详情 `3 sessions · 2 running · 1 queued · ⚠1`。
- `/project` 复用 session 模式自身的布局，只把**当前聚焦 pane 的边框内**换成分区内容，
  自下而上仍是 pane 边框、composer、状态栏原样。分区自上而下：
  1. **项目标题行**：项目名 + `N queued · M running`。
  2. **子会话条**：每个框一个 session，画在 pane 边框**内部**；只显示活跃（running /
     awaiting）或最近 24 小时更新过的，活跃的排在前面，框边框与状态符号按状态着色
     （⚠/error 危险色、运行中警告色）。框宽至少 18 列，装不下用 `Ctrl-h` / `Ctrl-l`
     翻页。`Enter` 或**鼠标点击**框会在新 pane 打开该 session 并聚焦。
  3. **卡片 + 协调者对话**：先列 `project.inbox` 的待处理卡片，再渲染协调者会话；
     最后一行固定为按键提示。
- **协调者有自己的会话记录**：协调者是普通 session，通常**不会**被开成 pane，所以页面
  自己持有一份 `coordinator_events`——打开时用 `session.attach` 取它自己的日志尾部，
  之后按 `session.event` 实时追加。不能从 `views` 里找协调者，否则最常见的状态下页面是空的。
- **composer 就是 session 自己的那个**：`Tab` 把键盘焦点移到它（自动进 insert 模式），
  `Enter` 把草稿发给协调者而不是当前 session；其余按键交给真实编辑器，项目页不另造
  一个弱化输入框。代价是发给协调者前必须先把当前 pane 未发出的草稿挪走
  （`ProjectView::saved_draft`），离开输入焦点或关闭页面时还原，否则会误发、误清。
- 真实 overlay（`/tasks`、`/help`、审批收件箱）必须画在项目页**之上**并且**先**拿到按键；
  否则「打开看不见、按键没反应」。
- `/tasks` picker 保留，读同一份 `task.list`；任务板不再占用项目页的一半。
  `Space a` 的审批收件箱在项目语境下等价于 `project.inbox`。
- 现有 pane、布局、picker、快捷键完全不动。项目页只是往已经画好的聚焦 pane 里填内容，
  不是新的布局引擎，也不接管全屏。
- 并发可见性：`/projects` 行详情 + `/tasks` 看板 + 现有 `/ps` 三处一致。

## 11. 实施阶段

| 阶段 | 内容 | 风险 |
| --- | --- | --- |
| P0 | `projects` 表、根解析、`session.project_id`、`/projects` 改用真项目 | 低（纯读、可回滚） |
| P1 | `project.inbox` 投影 + 协调者自动创建 + 项目视图 | 低（复用现有审批） |
| P2 | `tasks` 表 + 手动派发 + 租约 + `index_lock` | 中 |
| P3 | 路由算法 + `path_owners` + 自动 fork | 中高 |
| P4 | `.eix/PROJECT.md` 按项目根注入；`.eix/project.toml` 的 `write_owners`（默认 conflict_group）、`test_command`、`shared_target`（`CARGO_TARGET_DIR`） | 低 |

已落地但超出原表的部分：非 git 目录的兄弟会话并发（`sibling_worker_for_task`）+ 按文件写锁
（`command_lock_paths`）、协调者工具面收窄、`/tasks` 任务板、`/projects` 行计数、
`project.*` / `task.*` 的 REST 路由。

§10 的项目页已作为独立 overlay 落地：`/project` 打开「顶部子会话条 / 中部协调者对话 /
底部输入框」三段式页面，`Ctrl-h`/`Ctrl-l` 翻子会话条、`Enter` 或点击框打开该 session、
`Tab` 切到输入框、`Enter` 发送给协调者、`PgUp`/`PgDn` 滚历史、`Esc` 关闭。
`/tasks` picker 保留并读同一份 `task.list`，派发与取消在那里（`r` / `x`）。

§8 的周期汇报已落地：`[projects] report_interval_secs`（默认 600，0 关闭）控制节奏，
daemon 的 `project_report_loop` 只在项目有未完成任务、协调者空闲、且距上次汇报超过一个
interval 时，把任务板快照作为普通 user message 交回协调者；任务进入终态时仍通过
`note_project_task` 另行通知。

## 12. 决策记录

1. **协调者创建时机**：建 session 就自动创建（保证项目永远有协调者），
   同时保留显式创建入口作为兜底。见 §8。
2. **写集相交时**：按冲突性质分派，不是全局二选一——
   - 同一功能需求（`conflict_group` 相同）→ **必须排队**，即使写的是不同文件；
   - 只碰同一文件的不同区段（`ranges` 不相交）→ **fork** 到新 worktree 并行；
   - 写不同文件 → **fork** 并行；
   - 区间未知或相交 → 排队。见 §5.5。
3. **只读判据**：`write_set` 为空且每条命令都被分类器判为读且无副作用
   （`grep`、`rg`、`nl`、`cat` 等）才算只读；判不出来按写任务处理。见 §5.4。
4. **非 git 项目的并发**：没有 worktree 可开，隔离改由**按文件写锁**提供——写集不相交时在
   同一目录开兄弟会话并行（`sibling_worker_for_task` + `command_lock_paths`），写集相交才排队。
   「复制整个目录」作为隔离手段**明确不做**：成本高，且文件锁已经给出了需要的保证。
