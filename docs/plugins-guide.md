# eix 插件体系：使用与开发

本文面向两类读者：想把插件用起来的用户，和想写一个插件的开发者。设计依据与论文对照见
[`plugin-composability.md`](plugin-composability.md)，逐字段的协议规范见
[`plugins.md`](plugins.md)，进程内原生插件见 [`plugin-dylib.md`](plugin-dylib.md)。

---

## 1. 插件能做什么

一个插件是一个**贡献点集合**，宿主把它们并入自己已有的注册表，之后内置功能与插件走完全相同的
权限检查、钩子路由和 UI 模型。

| 形态           | 需要独立进程             | 适合                                              |
| ---            | ---                      | ---                                               |
| 服务型（进程） | 是                       | 工具、钩子、事件、RPC、网络、文件、密钥、后台任务 |
| 原生（dylib）  | 否，载入 `eixd` 地址空间 | 追求性能的工具/命令、深度扩展                     |
| UI 型（进程）  | 是                       | 面板、状态、选择器、通知、视图树                  |
| 声明式         | 否                       | 命令、技能、子代理、主题、键位、MCP、权限规则     |

一个包可以同时包含声明式与服务型贡献，共用一个 manifest、一套授权。`components.server` 与
`components.dylib` 互斥。

可贡献的六类：**tools**（模型工具）、**commands**（斜杠命令）、**hooks**（管线拦截）、 **events**（订阅守护进程通知）、**ui**（TUI 表面）、**rpc**（供其他插件调用的方法）。

---

## 2. 快速上手

### 2.1 启用一个现成的包

在全局配置 `~/.config/eix/config.toml` 里加一段：

```toml
[plugins.echo]
enabled = true
manifest = "examples/plugins/echo/eix-plugin.toml"
capabilities = ["tools", "commands", "events", "storage"]
```

`manifest` 相对路径按配置文件的 cwd 解析。也可以不用 manifest，直接指定入口：

```toml
[plugins.local]
command = "python3"
args = ["plugin.py"]
env = { LOG_LEVEL = "debug" }
cwd = "plugins"
```

### 2.2 确认它活着

TUI 里：

```
/plugins                # 列表与状态
/plugins logs echo      # 该插件的日志尾部
/plugins doctor         # 自检
/plugins restart echo
/plugins stop echo
```

协议侧对应的方法名为 `plugin.list`、`plugin.logs`、`plugin.doctor`、`plugin.start`、
`plugin.stop`、`plugin.restart`、`plugin.enable`、`plugin.disable`、`plugin.settings`（读取）、
`plugin.settings.set`、`plugin.uninstall`。

状态取值：`disabled` / `starting` / `ready` / `degraded` / `failed` / `stopped`。连续三次后端失败
进入 `degraded`，一次成功回到 `ready`。

---

## 3. 运行时行为

理解这几条能省掉大部分排查时间。

**启动顺序**。依赖声明在 manifest 的 `inject` 里，加载器按拓扑序启动，provider 先于消费者。声明
成环在加载期报错并点名成员，不会拖到第一次调用。

**依赖未就绪**。消费者不会"先起来再失败"，而是停在 `stopped`，状态行写
`waiting on <key>: …`。同理，`/plugins start` 与 `/plugins restart` 会直接指出缺失的依赖。

**卸载顺序**。停一个 provider 会先停掉所有注入它的插件（传递闭包，深的先走），把 provider 标出
服务，然后才跑 provider 自己的逆操作。

**崩溃**。provider 崩溃时消费者会被一并停下（状态行说明是"因某人崩溃"），provider 由 supervisor
按 1/2/4/8/16/16 秒退避重启，连续 6 次失败后放弃（此后需显式 `start`）；重启成功后消费者按依赖序
自动回来。主动 `stop` 会取消这次重放。

**逆操作**。插件通过宿主取得的每样东西（job、订阅、注册表项）都在取得的当下登记了逆操作，停止时
按后进先出执行一次。崩溃路径与优雅停止跑的是同一套，所以崩溃不会漏掉清理。

---

## 4. 开发一个进程插件

### 4.1 目录与 manifest

```
examples/plugins/echo/
├── eix-plugin.toml
└── plugin.py
```

```toml
schema = 1
name = "echo"                    # 必须与 config 里的 [plugins.<name>] 一致
version = "0.1.0"
description = "Example eix server plugin."
api_version = 1                  # 宿主只接受 1
capabilities = ["tools", "commands", "events", "storage"]

[components.server]
command = "python3"
entry = "plugin.py"

[[contributes.commands]]         # 声明式命令：不需要进程参与
name = "triage"
description = "Ask the model to triage an issue."
args = "<issue>"
prompt = "Triage the following issue:\n\n$ARGUMENTS"

[[contributes.commands]]         # action 命令：回调插件的 commands/run
name = "count"
args = "<text>"
action = "count"
```

清单字段一览：

| 字段                     | 说明                                                  |
| ---                      | ---                                                   |
| `schema` / `api_version` | 均为 `1`                                              |
| `name`                   | 必须等于配置键                                        |
| `capabilities`           | 请求的能力；配置只能收窄，不能放宽                    |
| `components.server`      | `command` + 可选 `entry`/`args`                       |
| `components.dylib`       | `path` 或 `artifact`，与 server 互斥                  |
| `components.ui`          | 打包声明；文本表面仍由服务端 `initialize.ui` 提供     |
| `contributes.commands`   | `prompt`（本地展开）或 `action`（回调），二者恰有其一 |
| `inject`                 | 声明的依赖 key，见 §9                                 |
| `provides`               | 额外安装的 key，自身名字始终隐式                      |
| `settings`               | 设置 JSON Schema 的相对路径                           |
| `abi`                    | dylib ABI 版本                                        |
| `package`                | 发布者、签名、校验和；有 `[package]` 的包会被强制验签 |

### 4.2 传输协议

JSON-RPC 2.0，**NDJSON**：stdin/stdout 每行一个 JSON 对象。宿主可能并发发多个请求，所以响应靠
`id` 匹配，不能靠顺序。通知（事件、`$/cancel`、`shutdown`）不带 `id`。

宿主 → 插件：

| 方法             | 用途                                                 |
| ---              | ---                                                  |
| `initialize`     | 握手，返回贡献；`params.protocol_version` 必须为 `1` |
| `tools/call`     | 调用工具，`{tool, arguments}`                        |
| `commands/run`   | 运行 action 命令                                     |
| `hooks/run`      | 运行一个钩子点                                       |
| `rpc.call`       | 另一个插件调用你，附带 `caller` 与 `depth`           |
| `config.changed` | 设置被就地更新（见 §9）                              |

插件 → 宿主：`host.*`，见 §5。

错误码：`-32601` method not found、`-32602` invalid params、`-32001` unauthorized、
`-32003` timeout、`-32004` cancelled。

### 4.3 最小可用插件

完整可运行的版本见 [`examples/plugins/echo/plugin.py`](../examples/plugins/echo/plugin.py)，它演示了
工具、命令、事件订阅、KV 存储和 host 请求。骨架如下：

```python
import json, sys

def send(v):
    sys.stdout.write(json.dumps(v, separators=(",", ":")) + "\n")
    sys.stdout.flush()

def main():
    for line in sys.stdin:
        msg = json.loads(line)
        method, rid, params = msg.get("method"), msg.get("id"), msg.get("params") or {}
        if method and rid is None:          # 通知
            if method == "shutdown":
                return
            continue
        if method == "initialize":
            send({"jsonrpc": "2.0", "id": rid, "result": {
                "name": "echo", "version": "0.1.0", "api_version": 1,
                "features": ["content_blocks", "cancel", "command_actions"],
                "tools": [{
                    "name": "word_count",
                    "description": "Count words in a string.",
                    "input_schema": {"type": "object",
                                     "properties": {"text": {"type": "string"}},
                                     "required": ["text"]},
                    "read_only": True,
                }],
                "commands": [], "events": [],
            }})
        elif method == "tools/call":
            text = str((params.get("arguments") or {}).get("text", ""))
            send({"jsonrpc": "2.0", "id": rid, "result": {
                "ok": True,
                "content": [{"type": "text", "text": f"{len(text.split())} word(s)"}],
            }})

main()
```

工具返回**内容块数组**而非裸字符串：`[{"type": "text", "text": …}]`，可选
`{"type": "image", …}`。失败时返回 `{"ok": false, "is_error": true, "content": [...]}`。

### 4.4 声明式命令不需要进程

`contributes.commands` 里带 `prompt` 的命令由前端本地展开，只有带 `action` 的才回调插件。所以一个
纯提示词的包可以是单个 TOML 文件——`[components.server]` 都可以不写。

---

## 5. Host API

单一 `host.*` 命名空间，每个方法先过能力检查。

| 方法                                   | 能力              | 说明                                             |
| ---                                    | ---               | ---                                              |
| `host.log` / `info` / `ping`           | —                 | 日志、自述、探活                                 |
| `host.storage.get/set/delete/list`     | `storage`         | 按 global/workspace 分区，键 ≤512 B，值 ≤1 MB    |
| `host.fs.read` / `list`                | `workspace_read`  | 仅工作区，拒 `..`、越界与符号链接，单文件 ≤1 MiB |
| `host.fs.write`                        | `workspace_write` | 同上，父目录必须存在                             |
| `host.net.request`                     | `network`         | 仅 https，域名白名单，不跟随重定向，禁 URL 凭据  |
| `host.secrets.get`                     | `secrets`         | 只能读 `plugins.<name>.secrets` 列出的环境变量   |
| `host.session.get` / `list`            | `sessions_read`   | 只读会话元数据                                   |
| `host.notify`                          | `ui`              | 发 `plugin.notify`，TUI 弹提示                   |
| `host.ui.open/update/close`            | `ui`              | 面板与状态事件，可带文本或视图树                 |
| `host.rpc.call`                        | `rpc`             | 调另一个插件，目标须在 `rpc_allow`               |
| `host.blob.put/get`                    | `storage`         | 内容寻址（SHA-256），≤8 MiB                      |
| `host.job.register/trigger/unregister` | `jobs`            | ≤32 个任务，间隔 1..=86400 s                     |

能力清单：`tools`、`commands`、`events`、`storage`、`hooks`、`rpc`、`ui`、`network`、
`workspace_read`、`workspace_write`、`secrets`、`jobs`、`sessions_read`。

**空列表即拒绝**。`network_allow`、`secrets`、`rpc_allow` 默认都是空的，必须显式列出。

---

## 6. 钩子

钩子点是一个封闭集合，拼错会在启动时报错而不是静默失效：

`tool.before`、`tool.after`、`prompt.build`、`turn.stop`、`turn.end`、`compact.before`、
`compact.after`、`session.start`。

按 `priority` 升序执行，同优先级按插件名。每个钩子可单独设 `timeout_ms`（`0` 表示用插件超时）。
`tool.before` 有否决权（`action`/`decision` 为 `deny`，或 `deny: true`，或 `allow: false`）；
`turn.stop` 用 `block` 阻断收尾（也可以用 `action`/`decision` 写 `block`），`reason` 会作为系统
提醒注入下一轮，且一轮最多阻断两次。`tool.after` 返回的 `output` 会替换当前输出；
`prompt.build` 返回的 `prompt` 会替换提示词；`turn.end` 的返回值被忽略。

每个钩子还要声明 `on_error`，决定它失败时怎么办：`allow`（放行继续）、`deny`（拒绝该次调用）、
`ignore`（保留原值继续）。超时同样按这个策略处理。钩子可以否决、附注、要求重新审批，但**永远
不能批准**一次工具调用——审批权始终在用户。

---

## 7. UI 贡献

三种表面：`panel`（面板）、`status`（状态片段）、`picker`（选择器）。内容是一棵声明式视图树
（`UiNode`），深度与节点数有上限，避免一个插件拖垮渲染。

按钮与表单提交会变成 `/plugins act <action>` 回到插件；`/plugins open`、`/plugins pick`、
`/plugins action` 分别打开面板、拉选择器、直接触发动作。

---

## 8. 开发 dylib 插件

原生插件跑在 `eixd` 地址空间，**完全可信**：一次崩溃会拖垮守护进程，能力系统只约束 `host.*`
调用，不管直接 `libc`。只在确有性能需求时使用。

用 `eix-plugin-sdk` 只需实现 `Plugin` trait 并挂上宏：

```rust
use eix_plugin_sdk::prelude::*;

#[derive(Default)]
struct Hello;

impl Plugin for Hello {
    fn describe(&self) -> Descriptor {
        Descriptor::new("hello")
            .version(env!("CARGO_PKG_VERSION"))
            .capabilities(["tools", "commands"])
            .tool(Tool::new("echo", json!({
                "type": "object",
                "properties": {"text": {"type": "string"}},
                "required": ["text"],
            })).description("Echo text back").read_only())
            .command(Command::action("sync", "sync"))
    }

    fn call_tool(&mut self, ctx: &mut Ctx<'_>, name: &str, args: Value) -> Result<Value> {
        match name {
            "echo" => {
                let text = args.get("text").and_then(Value::as_str).unwrap_or_default();
                ctx.log("info", &format!("echo: {text}"))?;
                Ok(json!({"content": [{"type": "text", "text": text}]}))
            }
            other => Err(Error::UnknownMethod(other.into())),
        }
    }
}

eix_plugin!(Hello);
```

可选实现的 trait 方法：`initialize`、`call_tool`、`run_command`、`run_hook`、`rpc`、
`render_ui`、`ui_action`、`event`、`config_changed`、`start`、`stop`。

完整示例见 [`examples/plugins/hello-dylib/src/lib.rs`](../examples/plugins/hello-dylib/src/lib.rs)。
构建后通过 `library` 或 manifest 的 `components.dylib` 加载：

```toml
[plugins.hello-dylib]
library = "target/release/libeix_plugin_hello_dylib.so"
capabilities = ["tools", "commands"]
```

---

## 9. 组合：依赖、隔离、拦截、分组

这四个字段互相配合，是插件体系区别于"一堆并列子进程"的部分。

### 9.1 `inject` / `provides`：声明依赖

```toml
# provider 的 manifest
provides = ["linter"]

# consumer 的 manifest
inject = ["linter"]
```

插件以自身名字隐式提供自己，`provides` 只是额外声明的 key。消费者声明的是 **key**，它在**消费者
所在 realm** 内解析成具体 owner：先看本 realm，再回落 root，root 看不到 realm 内的 provider。
解析出的 owner 会被自动加入 `rpc_allow`，所以声明的依赖一定调得通。

同一个 realm 内一个 key 有两个 provider 属于配置错误，会报错而不是按字母择一。

### 9.2 `isolate`：把一组插件放进同一个域

```toml
[plugins.fake-linter]
isolate = "test"        # 与写同一字符串的条目共享一个 realm

[plugins.caller]
isolate = "test"        # 它 inject 的 "linter" 会解析到 fake-linter
```

`true` 是以条目 id 命名的私有域，字符串是共享域，缺省留在 root。

### 9.3 `intercept`：按次调用的细粒度收窄

```toml
[plugins.acme.intercept]
filesystem = ["notes"]                    # 只允许工作区内的 notes/ 子树
network = ["api.example.com"]             # 必须已包含在 network_allow 中
secrets = ["ACME_TOKEN"]                  # 必须是 secrets 的子集
```

只能收窄，不能授予。空列表表示"不额外收窄"。因为它在每次调用时读取，改这段配置**不需要重启**
——reload 会就地替换元数据。写了超出粗粒度授权的条目会在加载期报错，而不是变成一个永远拒绝的
策略。

### 9.4 `children`：分组条目

```toml
[plugins.test]
isolate = "test"
children = ["fake-linter", "caller"]
```

组本身不实例化任何东西，只划定作用域：`enabled` 沿链向下合取（禁用组即禁用整棵子树），
`isolate` 被子条目继承（子条目自己声明了 realm 则保留自己的）。所以组不能同时声明
`command`/`library`/`manifest`。一个条目只能属于一个组，成环是配置错误。

---

## 10. 配置字段速查

```toml
[plugins.<name>]
id = "stable-id"             # reload 的协调键，缺省用插件名
enabled = true
lazy = false                 # 推迟到显式 start
command = "python3"          # 或 library / manifest
args = ["plugin.py"]
env = { KEY = "value" }
cwd = "plugins"
manifest = "eix-plugin.toml"
library = "libfoo.so"
capabilities = ["tools"]     # 只能收窄 manifest 的请求
timeout_secs = 30
require_signature = false
sandbox = false              # Linux: no_new_privs + rlimits + Landlock
allowed_tools = ["word_*"]
denied_tools = ["remember"]  # deny 优先
network_allow = ["api.example.com", "*.cdn.example.com"]
secrets = ["ACME_TOKEN"]
rpc_allow = ["other-plugin", "*"]
isolate = "test"             # 或 true
children = ["child-a"]       # 非空即分组

[plugins.<name>.settings]    # 自由表单，传给 initialize
repo = "acme"

[plugins.<name>.intercept]
filesystem = ["notes"]
network = ["api.example.com"]
secrets = ["ACME_TOKEN"]
```

`id` 让**重命名**变成"一个条目移动"而不是"删一个加一个"。`settings` 的改动会通过
`config.changed` 就地送达运行中的插件；企业级字段（入口、能力、allowlist、sandbox）改动才会重建
fiber。

---

## 11. 排查

| 现象                            | 先看                                                                          |
| ---                             | ---                                                                           |
| 状态 `stopped` + `waiting on …` | 依赖没起来、key 没人提供，或同一 realm 内有两个 provider                      |
| 状态 `failed`                   | `/plugins logs <name>`；通常是 `initialize` 返回错误或握手版本不符            |
| 状态 `degraded`                 | 连续三次调用失败，错误写在状态行                                              |
| 工具没出现在模型里              | 能力没给 `tools`、`allowed_tools` 过滤掉了，或 `read_only` 之外的审批策略拦了 |
| RPC 被拒                        | 目标不在 `rpc_allow`，或目标没在 `initialize.rpc` 里导出该方法                |
| 网络请求被拒                    | `network_allow` 为空（空即拒绝），或路径不在 `intercept.network` 内           |
| 改了配置没生效                  | `settings`/`intercept` 就地生效；入口或 allowlist 改动需 reload               |

---

## 12. 安全模型与已知边界

- 插件默认无权限。每个 `host.*` 方法都要对应能力，allowlist 空即拒绝。
- 进程插件不是 OS 沙箱：默认以守护进程用户身份运行。`sandbox = true` 才启用 no_new_privs、
  rlimits 与 Linux Landlock。
- dylib 完全可信，`capabilities` 只管 `host.*`。
- 有 `[package]` 的包强制验签；`require_signature` 可以要求所有包都签。
- **项目层不能授权插件**：合并时整个 `plugins` 表会被丢弃并给出警告，克隆来的仓库无法借此注入
  代码。分组条目同样在 `plugins` 表下，一并失效。
- 细粒度策略只有 allow 列表，没有 deny 列表或优先级。需要"显式拒绝某些目标"时要靠把 allow
  列表写窄，而不是叠加规则。

---

## 13. 相关文档

| 文档                                                              | 内容                                                 |
| ---                                                               | ---                                                  |
| [`plugins.md`](plugins.md)                                        | 协议、清单、Host API、钩子、UI、生命周期的逐字段规范 |
| [`plugin-dylib.md`](plugin-dylib.md)                              | ABI v1、SDK 映射、同步 host API                      |
| [`plugin-composability.md`](plugin-composability.md)              | 论文对照：逆操作、依赖、协调、隔离、拦截             |
| [`examples/plugins/echo`](../examples/plugins/echo)               | 进程插件完整示例（Python）                           |
| [`examples/plugins/hello-dylib`](../examples/plugins/hello-dylib) | dylib 插件完整示例（Rust）                           |
| [`examples/plugins/repo-guard`](../examples/plugins/repo-guard)   | 声明式命令 + 钩子示例                                |
