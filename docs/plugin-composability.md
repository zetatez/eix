# Reconsidering the plugin system against spatiotemporal composability

Source: *A Programming Paradigm for Spatiotemporal Composability* (Shi, Zhang,
Cui — Cordis). The paper is kept locally under `refs/`, which is not tracked.

This is an analysis, not a shipped design. It reads the paper's two dimensions
against what `crates/eixd/src/plugin/` does today, names the four places the
current design breaks its own promises, and proposes a migration that keeps the
out-of-process boundary the paper does not have.

## 1. What the paper actually claims

Two orthogonal dimensions, each a runtime mechanism rather than a type-system
annotation:

- **Temporal composability** — unloading a component restores the shared
  environment. Effects are pairs `(f, g)` of context transformations where the
  runtime holds the inverse `g`; `ctx.effect(callback)` folds every yielded
  inverse into one accumulator and `dispose()` runs it **LIFO**. Tracking and
  recovery are one mechanism, so `activate` and `deactivate` cannot drift apart.
- **Spatial composability** — components declare the keys they need (`inject`)
  and the keys they install (`provide`); every context change is classified
  against that specification as activating / deactivating / neutral, and drives
  the component's own activation. A component never reads an absent binding.
- **Unified context** — one entity carries state, the effect accumulator and the
  dependency table; every interaction passes through it, which buys an
  observational equivalence and, under independence, interleaving without
  interference.
- **Fiber lifecycle** — `target` is recomputed from the store; a transition in
  flight is *inertial* (completes before the next one starts); a provider that
  enters `UNLOADING` stops providing **before** its inverses run, so dependents
  tear down first.
- **Declarative loader** — a tree of entries (`id`, `url`, `config`,
  `disabled`, `isolate`, `intercept`), reconciled by keyed diff: `id`/`url`
  rebuild, `config` is handed to the component, `disabled` unloads.
- **Isolation and interception** — the same key resolves to different values in
  different realms; per-key metadata (not a global capability bit) constrains
  how a dependency is invoked, and can change at runtime without a reload.

The paper's own §6 is candid about the parts it does not solve: versioning and
key collision (§6.6), cycles (§6.5, decorable by splitting components), and
sandboxing (§6.3 — language-level control is not a security boundary).

## 2. Where eix stands

 | Paper concept                            | eix today                                                                          | Verdict                                                      |
 | ---                                      | ---                                                                                | ---                                                          |
 | `ctx.effect` / `dispose` (LIFO inverses) | `clear_contributions` (`plugin/mod.rs:928`) — a hand-written `retain` per registry | **missing**: teardown is a list, not a mechanism             |
 | Coeffect `inject` / `provide`            | none; `host.rpc.call` + `plugins.<name>.rpc_allow` (`host_api.rs:589`)             | **missing**: dependency is discovered at call time           |
 | `notify` → activating / deactivating     | none; a stopped provider's RPC simply starts failing                               | **missing**                                                  |
 | Fiber `target` + inertial transitions    | `degraded` after 3 failures (`plugin/mod.rs:56`), backoff restart                  | **partial**: crash recovery, no dependency-driven activation |
 | Entry tree + reconciliation              | flat `[plugins.<name>]`, diff reload                                               | **partial**: no tree, no stable id, no per-field dispatch    |
 | `isolate` (realms)                       | none                                                                               | **missing**                                                  |
 | `intercept` (per-key metadata)           | `PluginCapability` enum (`plugin.rs:45`) + config allowlist                        | **coarser substitute**                                       |
 | Out-of-process components                | process / dylib backends                                                           | **eix is stronger** than the paper here                      |

### 2.1 The four defects this exposes

1. **Teardown is a list to maintain, not a guarantee.** `stop_one`
   (`plugin/mod.rs:945`) calls `clear_contributions` (`plugin/mod.rs:928`),
   which prunes tools, commands, hooks and UI with four `retain` calls, removes
   the plugin's RPC methods and its event subscription, and refreshes one flag.
   Every future contribution point has to be added there by hand; nothing else
   a plugin acquired is reverted. This is
   exactly the `deactivate`-far-from-`activate` locality problem the paper
   raises against VSCode (§1.2.1).
2. **Nothing a plugin acquired is explicitly reclaimed.** `host_api.rs:67`
   keeps `JoinHandle<()>` per job; `job_register` (`host_api.rs:638`)
   `tokio::spawn`s a ticker. On stop the map is dropped, and dropping a
   `JoinHandle` **detaches** rather than aborts, so no task is ever cancelled.
   The ticker does end on its own — it only notices when `send` fails
   (`host_api.rs:667`), which happens once the writer task has exited and
   dropped the receiver — but that is one interval later, up to the 86,400 s
   cap. A daily job therefore stays resident for a day after its plugin is
   gone, and no other acquisition (subscriptions, streams, storage keys,
   panels) is reverted at all.
3. **No declared dependencies, so no ordering.** `rpc_allow` is consulted when
   the call is made. Nothing stops plugin A from using B, B being disabled
   later, and A failing mid-turn with an opaque error. There is also no cycle
   detection: a mutual `rpc.call` pair is only discovered by stack depth
   (`MAX_RPC_DEPTH`).
4. **Capability is global and static.** `PluginCapability::WorkspaceWrite` says
   a plugin may write *somewhere*; it cannot say *where*, and it cannot be
   narrowed per call, per key, or at runtime without a reload. The paper's
   interception is the finer instrument: metadata travels on the key, the
   provider consults it per invocation.

## 3. Proposed shape

Keep the process boundary. The paper composes in one address space; eix does
not, and should not: a plugin crash must not take the daemon down
(`docs/plugins.md` §2.2). The bridge is the paper's own answer for untrusted
components (§6.3): a bridge fiber on the host side whose capabilities are
attenuated, reached through the existing NDJSON host API.

### 3.1 Temporal: one primitive, then everything goes through it

```rust
// crates/eixd/src/plugin/mod.rs
/// Inverses a plugin acquired, run LIFO on stop. Algorithm 1, host side.
struct Disposal(Mutex<Vec<Box<dyn FnOnce() + Send>>>);

impl Disposal {
    fn push(&self, undo: impl FnOnce() + Send + 'static);
    fn run(&self);           // drain in reverse; idempotent
}
```

Every host acquisition pushes its inverse at the point it is made, and nothing
is cleaned anywhere else:

 | Acquisition                                        | Inverse                               |
 | ---                                                | ---                                   |
 | `job.register`                                     | `handle.abort()` — **fixes defect 2** |
 | `plugins.*.events` subscription                    | remove the subscription               |
 | `storage.set` with `scope = "plugin"`              | delete the key (opt-in per call)      |
 | `ui.render` panel                                  | drop the panel                        |
 | `net.request` stream                               | close the stream                      |
 | tools / commands / hooks / rpc / ui registry entry | remove the entry                      |

`clear_contributions` then becomes one `disposal.run()` in `stop_one`, and the
registry removals become pushes rather than a separate list. New contribution
points cannot forget to clean up, because there is nothing to remember.

For plugin-author-defined resources the host gains one call pair:
`host.effect` returns an id, and the plugin's dispose closure travels with it;
unknown ids are dropped at stop. This is `ctx.effect` minus the in-process
closure, and it is deliberately optional — the built-in acquisitions already
cover the common case.

### 3.2 Spatial: declared keys, then activation

Manifest additions (new optional tables under the current `schema = 1` —
decide when implementing):

```toml
[plugins.markdown-lint]
provides = ["plugin.markdown-lint.linter"]     # keys this plugin installs
inject   = ["plugin.workspace.files"]          # keys it must see before running
```

The loader builds the graph at load time and answers the paper's two questions
before anything starts:

- **cycles** are visible from the declarations alone (§6.5), so they are a load
  error with the cycle named, not a runtime `MAX_RPC_DEPTH` abort;
- **absence** keeps a fiber `INACTIVE` instead of starting it and failing on the
  first call. `plugin.list` reports `waiting on <key>`.

Provider withdrawal is ordered the way §5.1.3 requires: mark `UNLOADING`
(stops providing) → `notify` dependents → wait for them → run the disposal.
`host.rpc.call` stays as the transport, but its allowlist becomes derivable
from `inject`: a plugin may call exactly the plugins whose keys it declares.

### 3.3 Loader: entries, not a flat table

`[plugins.<name>]` gains `id` (stable across renames) and optionally nests under
a group table. Reconciliation dispatches per field, as §5.2.1 prescribes:

 | Field changed         | Operation                                       |
 | ---                   | ---                                             |
 | `id`, `manifest`      | rebuild the fiber                               |
 | `config`              | hand to the plugin; it decides (today: restart) |
 | `provides` / `inject` | recompute target, activate or deactivate        |
 | `enabled`             | unload / load                                   |

This is what makes `/reload` answerable: today it restarts everything, which
discards every plugin's in-memory state and any turn waiting on a hook.

### 3.4 Isolation and interception, in that order

- **Isolation** is what makes multi-workspace and test harnesses honest: two
  entries providing `plugin.markdown-lint.linter` with `isolate = true` each get
  a private realm, so a test can substitute a fake linter without touching the
  real one. It is also the only way to run two variants of the same plugin
  against different config in one daemon.
- **Interception** replaces the coarse capability for the cases that matter:
  `filesystem` metadata carrying a path allowlist, `network` carrying domains,
  `secrets` carrying variable names. Metadata lives on the key, the provider
  checks it per call, and narrowing it needs no reload. The `PluginCapability`
  enum stays as the coarse gate; interception is the fine one under it.

## 4. What not to take

- **HMR (§5.2.2).** It is the payoff for in-process components. eix plugins
  are processes; the equivalent is "restart the child", which already exists.
  Worth revisiting only if a hosted runtime lands.
- **In-process dylib as a default.** §6.3 says language-level control is not a
  sandbox. `plugin-dylib.md` already treats it as opt-in and fully trusted;
  keep it that way.
- **The metatheory, as code.** The theorems justify the design; they do not
  need transcribing. The one that earns a test is the ordering property:
  dependents unload before providers, and disposal is LIFO.
- **Key namespacing by package (§6.6).** eix keys are already namespaced by
  plugin name; versioning stays a package-manager concern, as Cordis itself
  concluded.

## 5. Migration, smallest first

 | Phase | Change                                                                                              | Fixes                             | Cost |
 | ---   | ---                                                                                                 | ---                               | ---  |
 | P0    | `Disposal` registry; jobs (and future host resources) tracked at acquisition                        | defect 2                          | S    |
 | P1    | `inject` in the manifest; activation gate; cycle check at load; registry pruning through `Disposal` | defect 1, defect 3                | M    |
 | P2    | Ordered withdrawal (mark unload → notify → dispose)                                                 | partial P1                        | S    |
 | P3    | Entry `id` + per-field reconciliation for `/reload`                                                 | reload discards state             | M    |
 | P4    | `isolate` realms                                                                                    | test/multi-workspace substitution | M    |
 | P5    | Per-key interception metadata for fs/net/secrets                                                    | defect 4                          | L    |
 | P6    | Group entries: a branch node that scopes its children                                               | flat config cannot scope a set    | S    |

P0 alone is worth doing on its own: it is a bug fix (detached job tickers
outliving their plugin) that happens to be the paper's core primitive.

### 5.1 What P0 actually landed

- `plugin/disposal.rs`: `Disposal` holds the inverses a plugin acquired and
  runs them newest-first, exactly once. `push` after `run` is ignored, so a
  late acquisition cannot leave an undo nobody will call.
- Each started plugin gets one accumulator, held in `PluginManager::disposals`
  rather than in the backend: a crashed backend still has to give back what it
  took.
- `host.job.register` records a cancel. This is the observable fix: dropping a
  `JoinHandle` only detaches, so before this a job with a one-day interval
  stayed resident for a day after its plugin was gone.
- Every path that ends a plugin runs the inverses: graceful `stop`, config
  disable, crash (`drop_backend`), and a failed start (both the `initialize`
  and `commit_runtime` error branches). A restart runs the *previous*
  incarnation's inverses before the new one records its own.
- Found while wiring this: `stop_one` returned early when a plugin had no
  backend, so stopping a **declarative** plugin (manifest commands only) left
  its commands in the registry forever. Teardown now runs whether or not a
  backend was running.

Registry pruning was still a hand-written list at that point; P1 folded it in
(§5.2).

### 5.2 What P1 actually landed

- `PluginManifest::inject` (`crates/eix-core/src/plugin.rs`): a dependency is a
  plugin name. A plugin provides itself under its own name, so `provides` stays
  implicit — that is also how `host.rpc.call` already routes, and it keeps the
  manifest from having to predict runtime RPC method names. Validation rejects
  an invalid name, a self-dependency and a duplicate.
- `PluginSpec::inject`, and each entry is added to that plugin's `rpc_allow`.
  A declared dependency that cannot be called would only order the start while
  the first call still failed.
- `dependency_order` (Kahn, ties broken by name) and `start_in_dependency_order`:
  `load` now resolves every changed spec first, then starts in dependency order.
  A cycle is reported at load time naming its members — the paper's point in
  §6.5 that a cycle is decidable from the declarations alone — instead of
  surfacing as a refused RPC or a depth abort.
- A plugin whose dependency is not an enabled plugin, not running, or stuck
  behind a cycle stays `stopped` with `waiting on <name>: …` on its status row
  and a log line, rather than starting and failing on its first call.
- `lazy` no longer defers a plugin that something else injects: a declaration
  outranks a startup preference.
- `eix plugins start` / `/plugins restart` check the declared dependencies
  first and name the missing one.
- Registry pruning is now an inverse: `record_registry_prune` pushes a closure
  that calls `clear_contributions`, reached through `PluginManager::me`, a
  `Weak` set once in `new`. An `Arc` there would keep the manager alive for
  every plugin that never stops.

Not done in P1: activation is computed once per `load`, not reactively. Turning
a provider off while the daemon runs does not yet deactivate its dependents —
that ordering (mark unload → notify → dispose) is P2.

### 5.3 What P2 actually landed

The paper's withdrawal order is mark unload, notify the dependents, then run the
provider's own inverses. eix had the last step only (§5.1), so stopping a
provider left anything that injected it running against a backend that no
longer existed.

- `dependents_of` collects who injects a plugin, transitively, and returns them
  deepest first. The set is then ordered with the same `dependency_order` used
  for startup and reversed, so the answer comes from the declarations rather
  than from a name sort — a name sort happens to put `alpha` before `zeta` for
  the wrong reason.
- `dependency_order` now treats an edge that leaves the map as satisfied. That
  is what lets teardown order a subset of the graph: the provider being
  withdrawn is deliberately outside it, and treating that edge as unsatisfied
  would report every teardown as a cycle.
- `withdraw` marks the provider out of service first, stops its dependents, then
  runs the provider's inverses. Marking first means nothing new binds to a
  plugin whose dependents are being taken down.
- Every path that ends a plugin's life goes through it: a config removal, a
  changed-and-reloaded provider, a disable, `plugins stop`, `restart`, and
  `stop_all` at shutdown. `stop_all` orders the whole graph in reverse instead
  of draining the backend map, which was unordered.
- `restart` takes the dependents down with the provider and starts them again
  afterwards through `start_in_dependency_order`, so a dependent does not stay
  stopped with no explanation after its provider came back.
- A dependent is recognised by `is_running`: a live backend, or the registry
  rows a declarative plugin committed. A declarative plugin has no backend and
  still holds a binding into the provider.

A crash used to be the one teardown this ordering missed: `drop_backend` removed
the dead backend and scheduled its restart, but every consumer kept running
against a binding that no longer resolved. It now goes through the same
`stop_dependents`, with the reason on each consumer's row, and the supervisor
replays them through `resume_dependents` once the provider is back. The replay
adds the recovered provider to the ready set explicitly — it is deliberately
outside the replayed subset, so without that every consumer's edge to it would
read as unsatisfied and the replay would silently do nothing.

A deliberate `stop` clears the pending replay: an operator who stopped the
provider on purpose does not want its consumers resurrected on the next
supervisor tick.

### 5.4 What P3 actually landed

`/reload` used to treat a plugin as one opaque blob: the whole `PluginConfig`
was serialized as a fingerprint, and any difference in it tore the fiber down
and started a new one. That contradicted the daemon's own `plugin.settings.set`,
which sends `config.changed` to a live plugin precisely so it does not have to
restart, and a manual edit of the same key took the opposite path.

- `PluginConfig::id` is the reconciliation key from §5.2.1, defaulting to the
  plugin name so existing configs need no change. Validation rejects an invalid
  id and, more importantly, two entries sharing one: reconciling a collision
  would fold two fibers into each other.
- `EntryRecord` replaces the fingerprint and splits the entry into `material`
  (every field but `id` and `settings`) and `settings` alone. `entry_change`
  compares them and answers with the least disruptive operation.
- `load` dispatches on that answer:

 | Change     | Operation                                                              |
 | ---        | ---                                                                    |
 | nothing    | leave the fiber exactly as it is, including a failed or lazy one       |
 | `settings` | update the spec, then `config.changed` to the running backend          |
 | `material` | withdraw (dependents first, §5.3) and rebuild                          |
 | `id`       | the entry moved: retire the old name's rows, rebuild under the new one |

  A settings edit reaches a stopped plugin through the spec, so its next
  `initialize` carries the new values either way.
- Reconciliation is keyed by `id`, so renaming an entry is one entry moving
  rather than a removal and an unrelated addition. The rows are still rebuilt —
  a host context and every registry key capture the plugin name — but the move
  is logged as a rename instead of showing up as two entries.

Two things P3 deliberately left alone at the time have since landed: `isolate`
(§5.5) and `intercept` (§5.6), and neither is mapped onto `rebuild` — both are
their own entry in the dispatch table because the running fiber can absorb them.
The group case has since landed too (§5.7), so the per-field dispatch now
reaches children the way §5.2.1's recursion describes.

### 5.5 What P4 actually landed

Substitution needs two things: a name for the thing being substituted, and a
scope that decides which provider answers. P1–P3 had neither — `inject` named a
plugin, and every registry table was keyed by plugin name, so "two providers of
one service" was not even a representable state.

- `PluginManifest::provides` names extra keys a package installs. Its own name
  is always implicit, so existing manifests are unchanged. Validation applies
  the same naming rules as `inject`.
- `PluginConfig::isolate` is the §5.1.2 annotation: `true` for a realm private
  to the entry and tagged by its `id`, a string for a realm every entry naming
  it shares, absent for the root realm. It is deserialized by hand because
  `toml` cannot read an untagged enum — it has no way to try `bool` and fall
  back to `string`.
- `bind_keys` rewrites every spec's `inject` from declared *keys* to the plugin
  that owns each key in the consumer's realm. A key resolves in the consumer's
  own realm first, then in the root. The root cannot see a realm's provider:
  otherwise a substitute would silently take over the real consumer.
- The resolved owner is what goes into `inject` and `rpc_allow`, not the key.
  Ordering, teardown and the call allowlist therefore all agree on one owner,
  which is the property that matters — the key itself is not callable.
- Two providers of one key in one realm is a configuration error, not a choice:
  binding would otherwise pick by alphabet. The consumer stays `stopped` with
  `waiting on <key>: provided by a, b in one realm`, and both providers are
  named on the load log.
- A consumer that injects a key it provides itself binds to nothing rather than
  to itself; the alternative reports a cycle on a legal config.

### 5.6 What P5 actually landed

`PluginCapability` is a coarse gate: `network` says a plugin may reach the
network, not where. Narrowing that meant editing the config field and
restarting, because the allowlists were copied into the backend when it
started. §3.2.3's interception is the same narrowing done per call, so it needs
no restart and no second mechanism.

- `PluginConfig::intercept` carries three lists: `filesystem` (workspace-relative
  subtrees), `network` (hosts), `secrets` (variable names). Each is optional and
  an empty list means "no extra narrowing", so every existing config behaves
  exactly as before.
- Interception only ever narrows. `host.net.request` still checks
  `network_allow` and then the interception; `host.secrets.get` still checks
  `secrets` and then the interception; `host.fs.*` still runs the workspace jail
  and then the subtree check. A path has to satisfy both, which is why
  `fs_intercept_allows` compares lexically — the jail already rejected `..`.
- The metadata lives behind an `Arc<RwLock<_>>` shared by the spec and the
  running backend, not copied into it. That is the whole reason interception can
  be updated in place: it is read per call, so replacing the value is enough.
- `entry_record` therefore keeps `intercept` out of `material` and compares it
  separately, so a reload that only narrows produces
  `Reconfigure { intercept: true }` rather than `Rebuild` — the fiber keeps
  running, along with everything it holds in memory.
- Both backends enforce it. `HostContext` and `DylibHost` hold the same shared
  cell and call the same `fs_intercept_allows`, so a process plugin and an
  in-process dylib cannot disagree about which path is allowed.

What is deliberately absent: `intercept` cannot grant anything, and the
capability gate still decides whether a method is available at all. Narrowing is
enforced two ways, because the lists do not all fail the same way:

- `secrets` must be a subset of `secrets`. Anything else can never be permitted
  — the coarse check denies first — so it is a load error rather than a
  fine-grained list that silently matches nothing.
- `network` and `filesystem` are intersected at call time, which is the shape
  that lets a reload narrow without a restart (§5.2.1). Their entries are still
  validated at load for shape (`..`, a URL instead of a host), since those
  mistakes would otherwise read as a policy that refuses everything.

### 5.7 What P6 actually landed

§5.2.1 describes a configuration *tree* — a branch node whose config is its list
of children, reconciling as a keyed diff over child ids that recurses into each
surviving child. eix had only the leaf half: a flat map of `<name> →
PluginConfig`.

- `PluginConfig::children` makes an entry a group. A non-empty list means the
  entry instantiates nothing and exists to scope what it names, so validation
  rejects a group that also declares `command`, `library` or `manifest` —
  otherwise that component would be silently ignored.
- `flatten_plugin_groups` resolves the tree to the flat map the loader already
  works with. Every registry in the daemon is keyed by plugin name, so resolving
  once here is the same trade §5.5 made for `inject`: one resolution instead of
  threading a tree through nine tables.
- A group contributes `enabled` and `isolate`. `enabled` is conjoined down the
  chain, so disabling a group disables its whole subtree. For `isolate`, the
  nearest group wins, but only for a child that named no realm of its own; and a
  group's `isolate = true` becomes a realm tagged by the *group's* id, because
  children of one group are meant to share a realm — tagging each child with its
  own id would leave the group unable to scope anything.
- A child may belong to one group. Two parents would make "which realm am I in"
  ambiguous, which is a shape §5.2.1's tree never has.
- Cycles are checked over *every* entry that has a parent, not just the leaves.
  A cycle made only of groups (`a` names `b` names `a`) has no leaf beneath it,
  so a leaves-only walk never reaches it — the first version of this had exactly
  that hole and the test caught it.
- `load`, `start` and `restart` all read the flattened map. Reconciling by `id`
  (§5.4) then applies unchanged: a group edit is a diff over its children, and
  each child re-enters the same per-field dispatch, which is the recursion
  §5.2.1 describes.

## 6. Open questions

- **Key vocabulary.** `plugin.<name>.<service>` is a guess. The alternative is
  to key on the capability (`workspace.files`) with the provider as metadata,
  which allows several providers of one service — closer to OSGi (§6.2) but
  adds an arbitration rule the paper only sketches.
- **Out-of-process coeffect granularity.** A declared key is cheap to check at
  load; the binding itself is a host RPC. Do we re-check satisfaction per turn,
  or only at transitions?
- **Project-layer plugins.** Still forbidden outright (`docs/plugins.md:92`,
  `docs/plugins.md:379`). Isolation realms are the missing piece that would let
  a project supply a plugin scoped to its own sessions; that decision should
  follow P4, not precede it.
