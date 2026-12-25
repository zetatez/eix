# eix — Project 设计（提案）

> 状态：**P0–P4 已实现**（`projects` 表与根解析、`sessions.project_id` / `role`、
> `/projects` 按真项目分组、协调者自动创建、`project.inbox` 投影、`tasks` / `task_leases` /
> `path_owners`、`task.*` 派发与租约、per-worktree `index_lock`、路由排序与自动 fork、
> `task.assign` 真正提交 turn、`.eix/PROJECT.md` 按项目根注入、`.eix/project.toml` 的
> `write_owners` / `test_command` / `shared_target`、非 git 目录的按文件并发、协调者工具面
> `spawn_task` / `route_task` / `cancel_task` / `report`、`/tasks` 任务板、`project.*` 与 `task.*` 的 REST 路由）。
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
├── Session B ── task 2 ── 共享主 worktree（写集不相交，靠租约 + 文件锁并行）
└── Session C ── task 3 ── 共享主 worktree（任务永远不自动建 worktree）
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
     ③ 全部候选忙、写集不重叠           -> 给最佳候选开同目录 companion session 并行
     ④ affinity = 0 且有无冲突空闲 session -> 投递（共享主 worktree）
     ⑤ 无可用/无不冲突候选              -> 留在 Queued；项目没有 worker 时协调者用 `spawn_task(worker: true)` 建 worker
     ⑥ coordinator 永不被投递
```

任务派发**永远不建 worktree、不建/切分支**。worktree 隔离了分支，但协调者没有任何读文件
工具，看不到里面的结果，任务完成后还会留下一条需要单独合并的分支——自动制造隔离的人应该
自动拆除隔离，所以任务一律在项目目录内跑。并行靠 sibling session + `task_leases` +
per-file `WriteLocks` 保证写集不冲突；git 索引操作由 `index_lock` 串行化。需要分支隔离时由
用户显式用 `--worktree` / `/new-worktree` 把 session 放进 worktree。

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

协调者不再对 `exec_command` 另设只读硬门：它和普通 session 走同一套权限管线（Plan 模式
仍只读，其它模式按审批规则执行）。§5.4 的判据只用于任务路由（ReadTask vs WriteTask），
不再用于限制协调者自己的 shell。

协调者的常规调查也走这个判据：需要一个事实才能写下一段任务时，创建一个 `write_set` 为空、
命令全是只读的探针任务，由 worker 读取并给出一行结论（附它用过的路径）。探针和已知的独立
任务在**同一轮并发派发**，协调者只消费报告，不把文件内容或命令输出带进自己的上下文。只有
任务 blocked/failed 且报告不足以判断、或已完成的报告自相矛盾时，协调者才做一次自己的只读
检查，然后据此改派修复任务。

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

**协调者转发，不做二次判断**。worker 进入审批/提问时，协调者会收到一次 `Act` 唤醒，唤醒文本
直接带上卡片的 kind、持有者 `session_id`、卡片 id、工具摘要，以及问题的选项。协调者可以：

- 用 `answer {action: "approval", session_id, approval_id, decision, reason?, hunks?}` 原样转交用户的答复；
- 用 `answer {action: "question", session_id, input_id, answers}` 原样转交用户的选择。

这两个工具只是 `approval.respond` / `input.respond` 的薄包装，参数用**持有者的** session id，
所以卡片仍然只有一个来源：在 worker 处回答和在协调者处回答解析的是同一个 pending 请求。
工具会拒绝把卡片答到协调者自己身上或答到别的项目：模型给的 id 必须先通过
`require_project_worker`，不能凭信任使用。协调者不应替 worker 决定批准与否，也不应改写答案；
若用户已在 worker session 里答过，工具返回 `accepted=false`，协调者直接结束即可。

## 8. 协调者

- **自动创建**：项目里出现**第一个 session** 时，为该 project 建好协调者，写进
  `projects.coordinator_id`。用户不需要额外动作；已有协调者时不再重复创建。
- **也可以显式创建**：`/projects` 里对没有协调者的项目提供「创建协调者」入口
  （`project.coordinator` RPC），用于自动创建失败或用户删掉了协调者的情形。
  两条路径幂等：`coordinator_id` 非空就直接复用。
- **删除行为**：删掉协调者 session 只清空 `projects.coordinator_id`，不连带删项目；
  下一次建 session 或显式创建时再补一个。
- **在全局 session 列表中可见**（与 §10 一致）：协调者是普通 session，带 `◆` 标记，
  可搜索、可开 pane、可对话；不再按 agent 规则隐藏。
- **完整工具面 + 路由优先**：协调者和普通 session 拿到同一套工具（编辑、shell、web、
  图片、`tool_search` 等），另加路由工具 `spawn_task` / `route_task` / `cancel_task` /
  `list_tasks` / `task_report` / `update_task` / `report` / `answer`（`spawn_task(worker: true)` 负责建 worker）。能力齐全才能读懂报告、解除阻塞、回收卡住的任务；
  但它的职责是路由而不是亲自执行。role prompt 要求：先理解并拆解用户需求，把独立任务在
  **一轮内并发派发**，用户的每条新指令都变成任务，而不是排在协调者自己的工具调用之后；
  读取也是工作：需要事实才能写任务时先派只读探针，探针与独立任务同轮并发，协调者只消费
  一行结论；自己的工具只用于读板、在任务卡住或报告矛盾时做一次核对、或恢复卡住的任务；
  worker 报告到达后，由协调者汇总结果并向用户交付。角色约束是 prompt 策略，不是把工具
  藏起来的硬门；路由工具仍然只对协调者开放。
  协调者用 `memory` 维护项目级持久事实（约定、构建/测试怪癖、常用验证命令），用
  `report` 记录当前任务状态；二者职责分开。
  协调者的 `exec_command` 走普通 session 的权限管线，没有额外的只读硬门；Plan 模式仍然是
  只读沙箱，其它模式按审批规则执行。
  协调者使用独立的 role prompt，而不是 Plan 模式的通用指令；Plan 仅作为只读沙箱上限，
  不会触发 planning pass，也不会切到 `plan` 模型。协调者的回复面向人：不叙述工具调用、
  不贴命令行/diff/原始输出、不逐步描述 worker 的执行过程，详细运行过程留在 worker
  transcript 里。stable prompt 不列出 `spawn_agent` 的 sub-agents，也不注入 available
  skills 目录（为省 token）；这些能力仍可通过 `tool_search` 发现。
  知识类问题由协调者直接回答，不为了配图去建任务；数学/科学问题给的是推导而不是概要：
  先声明对象与假设，逐步给出理由（展开的代数、被满足条件的有名定理），关键步骤用
  `$$...$$` display math，最后精确陈述结论，不把问题路由给 worker。简单的结构关系用
  `mermaid` fenced block 或 TikZ/pgfplots 的 `$$...$$` display-math block，由 TUI 渲染成图片。需要真实数据、计算图或
  自定义 raster 时，协调者不写文件也不跑渲染器，而是建**一个**小任务：在 task body 里给出
  `.eix/figures/` 下的精确输出路径、数据/规格和渲染器，把同一路径放进 write set，要求 worker
  验证 PNG 可解码并报告相对路径；本轮先解释概念，wake 携带报告时在**同一条汇总**里用
  `![alt](relative/path.png)` 贴出图片并配一行 caption。协调者不默认退化成 ASCII 图，
  也不把“描述图片”当成“交付图片”；内联 TikZ 要短，否则会先耗尽输出预算、在闭合前被截断。
- **提交契约可闭环**：`spawn_task` / `route_task` 返回 `{task_id, state, session_id?}`，
  失败返回 `{error: {code, message}}`。容量检查（项目是否有 worker）在落盘之前完成，
  `spawn_task` 失败不留下行；同一标题 + 同一 write set（或同一 `conflict_group` + 同一
  write set）+ 同一 `depends_on` 的未完成任务直接返回既有 id，重复提交不会让任务板单调增长。
  write set 为空的提交不按标题去重——共享标题不足以证明是同一件事。`cancel_task`
  取消 queued/running 任务并释放租约。`list_tasks` 让板面可查询，`spawn_task(worker: true)` 在没有
  worker 时补一个空闲 session。
- **验收命令随任务走**：`spawn_task` / `update_task` 接受 `commands`，持久化在 `Task` 上，
  注入 worker prompt 的 "Verification commands" 段；prompt 同时要求 worker 结束时报告
  改了哪些文件、跑了哪些命令、各自的退出码。结果文本是证据，不是 daemon 代做的验证。
- **任务尽量端到端**：一个任务应当让 worker 在同一个 turn 内完成「理解 → 修改 → 验证 → 汇报」。
  协调者要把目标、上下文、约束、验收标准与验证命令一次写进 `body`，而不是拆成
  「只读调查 → 协调者判断 → 再派修改」。只有结果暴露出真正的新决策、或验证失败时，才创建
  后续任务，并把失败证据写进新 body。worker 已运行验证命令并报告退出码时，不再额外派一个
  “复验”任务。worker prompt 同样明确：不要只收集信息或只给计划就停下。
- **依赖是硬门**：`depends_on` 只接受同项目内已存在的任务 id（创建时校验）。任一依赖未
  `Done` 时 `assign_task` 不派发，只把 `blocked_reason` 写成 `waiting on ...` 并推
  `task.updated`；依赖全部 `Done` 才开门，开门后清掉这条等待原因。Cancelled/Failed 的依赖
  永远不会开门——是否重派或放弃由协调者决定。dispatcher 不会把依赖等待误清成普通可派发。
- **写集在落盘前执法**：`apply_patch` 解析出的目标路径按 session 自己的 checkout 归一化后，
  若不在任务声明的 write set 内，直接以 `out_of_scope` 拒绝，而不是事后才在结果里补警告。
  shell 命令不受此限——构建、格式化会合法写入声明之外的文件。
- **终态与结果回流**：任务完成时把 worker 最后一条 assistant 消息记为 `result_summary`，
  成功、失败、取消都写入项目事件并唤醒空闲协调者；任务板展示 queued/running 之外的
  最近 Done/Failed/Cancelled 及结果。`Done` 仍表示「worker turn 正常结束」。实际写入超出
  声明的 write_set（或只读任务发生写入）时，`result_summary` 追加 scope 警告并在完成通知中
  标记，作为兜底审计。worker prompt 要求最终消息自包含（outcome / changes / verification /
  notes），因为协调者只看到这一条；报告最多保留 8000 字符，超过时保留原文并显式标注截断位置和
  worker session，绝不让协调者把残缺报告当成完整证据。
- **队列自驱**：`spawn_task` 创建的任务带 `auto_dispatch`，由后台 dispatcher 在租约释放或
  依赖满足后自动继续派发；它自己不轮询进度。`task.create` 默认不开，保留手动派发语义。
- **只在终态汇报，不按定时器轮询**：任务进入终态时先写入项目事件；`Done` 只在项目没有
  任何 queued/running 任务时才唤醒协调者，因此一批任务只产生一次 turn，而不是每个任务醒来
  一次。失败/放弃的终态立即唤醒；自动重试中的 `Queued` 不通知，避免重试噪声。daemon 其余
  时间不读任务板；用户开口时 `coordinator_turn_notice` 在 turn 开始注入当前任务板，这就是
  「用户问进度」的路径。角色提示与任务板结尾都明确要求：下发后结束 turn，不要在同一 turn
  里反复 `list_tasks`，也不要派生“等待/轮询”任务；`list_tasks` 只用于用户主动要求板外细节。
  全部任务 `Done` 后直接汇总结束，不再为已完成的 worker 另开一轮复验。
- **协调者忙时不丢报告**：任务在协调者已有 turn 运行时结束，wake 先记入 `pending_wakes`；
  该 turn 的 `turn.completed` 再把报告重新投递。之前 busy 分支直接 `return`，如果用户 turn 在
  任务结束前就已开始，注入的任务板看不到新结果，报告就永久丢失，只能等用户下次开口。
- **汇报 turn 自带结果，且不能派生验证**：自动唤醒的 prompt 不再只说「看任务板」，而是把本批
  终态任务的 `result_summary`、状态、声明命令和 session 直接内联，协调者不需要再 `list_tasks`。
  每批最多内联 16 份报告，超出时按完成时间先旧后新分批发 wake，并在上一轮结束后自动续投，避免
  旧报告被静默丢弃。汇报 prompt 明确：用户没看过 worker 原文，协调者的消息就是唯一汇报；逐任务
  给出 outcome、改动、验证命令与退出码、真实 blocker/follow-up，不粘贴原文、不虚构、不把部分
  完成或失败说成成功；报告里带 PNG 路径时必须把图片嵌进该任务的小结。任务头同时带上 daemon
  解析出的 `mode` 与来源，协调者按它汇报，不能从自己的 Plan 模式推断 worker 也是 plan。
  干净 `Done` 的唤醒是 **report-only turn**：daemon 通过 `report_only_turns` 记录该 turn，
  代码直接拒绝 `list_tasks`、`route_task`、`update_task`、`cancel_task`，以及
  没有写集的 `spawn_task`（这种任务只是对已交付结果再做一轮检查），只能把已有报告转述给用户
  后结束。报告揭示了真实后续工作时仍可 `spawn_task`，但必须声明写集；这样新增工作与二次验证
  被区分开。写集越界、失败、取消则走可决策的 `Act` 唤醒，仍可在检查证据后派生后续任务。
  这样「worker 已完成」与「是否还要再查一轮」被彻底解耦：成功结果不会触发任何二次检查，
  只有真正的失败/歧义才进入协调者决策。
  可选的 `[projects] task_timeout_secs`（默认 0 = 关）是停滞保护：
  超过时限的 running 任务走既有取消路径并以 `timed out after Ns` 通知协调者，不是进度轮询。
- **可随时切过去对话**：`/project` 页面 `Tab` 在「子会话条 → 收件箱 → 输入框」之间循环，
  `Enter` 或点击子会话框把那个 session 开到新 pane；底部输入框直接给它发 prompt。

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
- **协调者就是一个普通 session**，这一点是硬约束：它出现在 session 列表与 `/sessions`
  picker 里，可以按名字搜索，可以开成 pane，可以对话、可以 `/close`。唯一的区别是列表行
  与 pane 标题上多一个 `◆` 标记（`COORDINATOR_MARK`），说明它是协调者。
  早期实现把协调者藏在项目页里、从全局列表过滤掉，那是错的：它让协调者变成了二等公民，
  用户既搜不到也开不出来。
- **没有独立的项目页**。`/project` 只是一个快捷方式：找到当前 session 所属项目的协调者，
  用与 `/sessions` 完全相同的路径 `open_or_focus_session_id` 把那个 pane 打开或聚焦。
  它不画任何自己的界面，因此也不存在「悬浮页」与 session 模式两套外观的问题。
- 协调者的历史就是它自己的会话记录：它开成 pane 后由普通 transcript 管线渲染，
  工具调用、结果、diff、推理一应俱全；不需要另存一份 `coordinator_events`。
- `/tasks` picker 保留，读同一份 `task.list`。`Space a` 的审批收件箱在项目语境下等价于
  `project.inbox`。
- 现有 pane、布局、picker、快捷键完全不动。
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

§8 的汇报已落地为「只在终态汇报」：没有周期任务板，也没有按时间轮询进度。任务进入终态时
写事件并通过 wake channel 启动协调者 turn（2 秒去抖、合并同批完成）；唤醒 prompt 内联本批
结果，干净 `Done` 的 turn 被标记为 report-only，拒绝一切派活/查板工具。用户开口时由
`coordinator_turn_notice` 在 turn 开始注入当前任务板，覆盖「用户先问进度」的顺序。
`[projects] task_timeout_secs`（默认 0）只作为停滞保护，超时任务走既有取消路径并通知
协调者。

## 12. 决策记录

1. **协调者创建时机**：建 session 就自动创建（保证项目永远有协调者），
   同时保留显式创建入口作为兜底。见 §8。
2. **写集相交时**：按冲突性质分派，不是全局二选一——
   - 同一功能需求（`conflict_group` 相同）→ **必须排队**，即使写的是不同文件；
   - 只碰同一文件的不同区段（`ranges` 不相交）→ 开 companion session 并行；
   - 写不同文件 → 开 companion session 并行；
   - 区间未知或相交 → 排队。见 §5.5。
   - companion 与原 session **同目录**（写锁隔离）；任务派发不创建 worktree。理由见 §5.1。
3. **只读判据**：`write_set` 为空且每条命令都被分类器判为读且无副作用
   （`grep`、`rg`、`nl`、`cat` 等）才算只读；判不出来按写任务处理。见 §5.4。
4. **同目录并发的隔离**：这是所有项目的默认路径，不再只适用于非 git 项目。隔离由
   **按文件写锁**提供——写集不相交时在同一目录开兄弟会话并行
   （`sibling_worker_for_task` + `command_lock_paths`），写集相交才排队；git 索引操作由
   `index_lock` 串行化。结果是任务产出直接落在用户/协调者看得见的工作区，不需要合并。
   「复制整个目录」作为隔离手段**明确不做**：成本高，且文件锁已经给出了需要的保证。
