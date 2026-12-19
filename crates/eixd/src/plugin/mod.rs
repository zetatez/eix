//! Out-of-process plugin host.
//!
//! One child process per enabled server plugin. The wire format is JSON-RPC
//! 2.0 over newline-delimited JSON, with a protocol version independent from
//! the daemon's own RPC ([`eix_core::plugin::PLUGIN_API_VERSION`]).
//!
//! The host enforces the capability grant from config and builds a single
//! registry of tools, commands and event subscriptions. Declarative plugins
//! (manifest commands only) never spawn a process.

mod backend;
mod client;
mod command_hook;
mod disposal;
mod dylib;
mod host_api;
mod logs;
mod process;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use eix_core::plugin::{
    flatten_plugin_groups, valid_hook_point, valid_plugin_name, valid_tool_name, valid_ui_surface,
    ManifestCommand, PluginCapability, PluginCommand, PluginCommandInfo, PluginCommandList,
    PluginCommandRunResult, PluginConfig, PluginDoctorCheck, PluginDoctorEntry, PluginDoctorResult,
    PluginHook, PluginInfo, PluginInitializeResult, PluginIntercept, PluginListResult,
    PluginLogsParams, PluginLogsResult, PluginManifest, PluginRpc, PluginSettingsResult,
    PluginState, PluginTool, PluginToolCallParams, PluginToolCallResult, PluginUi,
    PluginUiActionParams, PluginUiActionResult, PluginUiListResult, PluginUiPickParams,
    PluginUiPickResult, PluginUiRenderParams, PluginUiRenderResult, PluginUiSurface,
    PLUGIN_COMMAND_PREFIX, PLUGIN_TOOL_PREFIX,
};
use eix_core::redact::redact;
use eix_core::{Config, Notification, ToolDefinition};
use serde_json::Value;
use tokio::sync::{broadcast, mpsc, Mutex};

use crate::store::Store;
use crate::tools::ToolOutcome;

use backend::{BackendFuture, ExtensionBackend};
use command_hook::CommandHookBackend;
use disposal::Disposal;
use host_api::RpcCallRequest;

const DEFAULT_CAPABILITIES: &[PluginCapability] =
    &[PluginCapability::Tools, PluginCapability::Commands];
const MAX_PLUGIN_OUTPUT: usize = 1_000_000;
const MAX_TOOL_DESCRIPTION: usize = 2048;
const MAX_COMMAND_PROMPT: usize = 256 * 1024;
const MAX_EVENT_PATTERN: usize = 128;
const MAX_SETTINGS_SCHEMA: usize = 256 * 1024;
/// Consecutive backend failures before `plugin.list` reports `degraded`.
/// A plugin that returns a normal tool `is_error` result is not counted: only
/// transport/protocol failures mean the backend itself is unhealthy.
const DEGRADED_AFTER_FAILURES: u32 = 3;
/// Synthetic backend name prefix for `[[hooks]]` entries. Invalid as a plugin
/// name (colons are rejected), so a real plugin cannot shadow one.
const CONFIG_HOOK_PREFIX: &str = "config-hook:";
static HOOK_RUN_SEQ: AtomicU64 = AtomicU64::new(1);
const MAX_HOOK_OUTPUT_CHARS: usize = 4096;

#[derive(Debug, Clone)]
struct PluginEvent {
    method: String,
    params: Value,
}

/// Host-side view of one advertised tool.
#[derive(Debug, Clone)]
struct ToolRef {
    exposed: String,
    plugin: String,
    tool: String,
    description: String,
    schema: Value,
}

/// Host-side view of one command, runtime or declarative.
#[derive(Debug, Clone)]
struct CommandRef {
    plugin: String,
    exposed: String,
    args: String,
    description: String,
    prompt: String,
    /// `Some(action)` for commands that call `commands/run` instead of
    /// submitting a prompt.
    action: Option<String>,
}

/// One registered hook callback.
#[derive(Debug, Clone)]
struct HookRef {
    plugin: String,
    point: String,
    priority: i32,
    timeout: Option<Duration>,
    on_error: String,
}

/// One static UI surface declared at initialize.
#[derive(Debug, Clone)]
struct UiRef {
    plugin: String,
    surface: String,
    id: String,
    title: String,
}

/// Everything needed to start one plugin.
#[derive(Clone)]
struct PluginSpec {
    name: String,
    version: String,
    description: String,
    command: String,
    args: Vec<String>,
    /// Native library when this package uses `components.dylib` or
    /// `plugins.<name>.library`. Mutually exclusive with `command`.
    library: Option<PathBuf>,
    env: BTreeMap<String, String>,
    cwd: PathBuf,
    data_dir: PathBuf,
    timeout: Duration,
    capabilities: Vec<PluginCapability>,
    allowed_tools: Vec<String>,
    denied_tools: Vec<String>,
    settings: BTreeMap<String, Value>,
    settings_schema: Option<Value>,
    sandbox: bool,
    network_allow: Vec<String>,
    secrets: Vec<String>,
    rpc_allow: Vec<String>,
    /// Plugin names this one needs running first, from the manifest. Each name
    /// is also added to `rpc_allow`, so a declared dependency can be called.
    inject: Vec<String>,
    /// The keys the manifest declared, before realm resolution. `inject` holds
    /// the owners those keys resolved to; a key that nothing provides stays
    /// here unresolved, which is what the `waiting on …` row quotes.
    inject_keys: Vec<String>,
    /// Declared keys this realm (and root) cannot satisfy. Kept apart from
    /// `inject` so a plugin with an unsatisfied key never starts.
    unresolved: Vec<String>,
    /// Extra keys this plugin installs. Its own name is always one of them.
    provides: Vec<String>,
    /// Realm the entry lives in. `None` is the root realm, where a key has
    /// exactly one provider.
    realm: Option<String>,
    /// `rpc_allow` as the config wrote it. Binding adds the resolved owner to
    /// `rpc_allow`, so the base has to survive a rebind that changes owners.
    rpc_allow_declared: Vec<String>,
    /// Interception metadata, shared with the running backend rather than
    /// copied into it. §5.2.1 updates `intercept` in place because it is read
    /// per call; a copy taken at spawn would need a restart to narrow.
    intercept: Arc<std::sync::RwLock<PluginIntercept>>,
    has_server: bool,
    declarative_commands: Vec<ManifestCommand>,
}

impl PluginSpec {
    /// Every key this plugin installs: its own name, then the declared extras.
    fn provided_keys(&self) -> Vec<String> {
        let mut keys = Vec::with_capacity(self.provides.len() + 1);
        keys.push(self.name.clone());
        for key in &self.provides {
            if !keys.contains(key) {
                keys.push(key.clone());
            }
        }
        keys
    }

    fn allows_tool(&self, name: &str) -> bool {
        if self
            .denied_tools
            .iter()
            .any(|pattern| wildcard(pattern, name))
        {
            return false;
        }
        self.allowed_tools.is_empty()
            || self
                .allowed_tools
                .iter()
                .any(|pattern| wildcard(pattern, name))
    }
}

/// Crash-restart bookkeeping for one plugin that has been started.
#[derive(Debug, Clone, Default)]
struct Lifecycle {
    /// Consecutive automatic restarts since the last successful start.
    attempts: u32,
    /// When the supervisor may try again.
    next_start: Option<Instant>,
    /// Set when backoff is exhausted; only an explicit start clears it.
    gave_up: bool,
}

/// Automatic restarts are capped so a plugin that never initializes cannot
/// spin forever.
const MAX_RESTART_ATTEMPTS: u32 = 6;
const MAX_RESTART_BACKOFF: Duration = Duration::from_secs(30);

#[derive(Clone)]
struct PluginStatus {
    name: String,
    version: String,
    description: String,
    enabled: bool,
    command: String,
    state: PluginState,
    tools: usize,
    commands: usize,
    hooks: usize,
    ui: usize,
    rpc: usize,
    events: Vec<String>,
    capabilities: Vec<PluginCapability>,
    /// `process`, `dylib` or `declarative`.
    backend: String,
    /// Consecutive backend failures; reset by a successful call.
    failures: u32,
    error: Option<String>,
    settings_schema: Option<Value>,
}

impl PluginStatus {
    fn info(&self) -> PluginInfo {
        PluginInfo {
            name: self.name.clone(),
            version: self.version.clone(),
            description: self.description.clone(),
            enabled: self.enabled,
            command: self.command.clone(),
            state: self.state,
            tools: self.tools,
            commands: self.commands,
            hooks: self.hooks,
            ui: self.ui,
            rpc: self.rpc,
            events: self.events.clone(),
            capabilities: self.capabilities.clone(),
            failures: self.failures,
            error: self.error.clone(),
        }
    }
}

/// The daemon's plugin registry.
pub struct PluginManager {
    store: Arc<Store>,
    data_dir: PathBuf,
    /// One backend per running plugin instance. Process and dylib plugins
    /// share this map and the same registry.
    backends: Arc<Mutex<BTreeMap<String, Arc<dyn ExtensionBackend>>>>,
    /// Event patterns per running plugin, copied from `initialize`.
    subscriptions: Arc<Mutex<BTreeMap<String, Vec<String>>>>,
    tools: Mutex<Vec<ToolRef>>,
    commands: Mutex<Vec<CommandRef>>,
    hooks: Mutex<Vec<HookRef>>,
    ui: Mutex<Vec<UiRef>>,
    /// RPC methods per plugin, copied from `initialize`.
    rpc_methods: Arc<Mutex<BTreeMap<String, BTreeSet<String>>>>,
    statuses: Mutex<BTreeMap<String, PluginStatus>>,
    /// Log ring buffer shared with process, dylib and host API paths.
    logs: Arc<logs::PluginLogs>,
    /// Resolved specs of configured plugins, kept so the supervisor can
    /// restart a crashed backend without re-reading the config.
    specs: Mutex<BTreeMap<String, PluginSpec>>,
    /// Crash-restart state for plugins that have been started at least once.
    lifecycle: Mutex<BTreeMap<String, Lifecycle>>,
    /// Dependents a crashed provider took down, keyed by that provider. The
    /// supervisor replays these once the provider is back, so a crash does not
    /// silently leave a consumer stopped forever.
    awaiting: Mutex<BTreeMap<String, BTreeSet<String>>>,
    /// What each entry declared at the last `load`, so a reload can apply only
    /// what changed instead of rebuilding every fiber.
    entries: Mutex<BTreeMap<String, EntryRecord>>,
    /// Inverses each running plugin acquired through the host. Held here, not
    /// in the backend, because stopping a plugin must reclaim them even when
    /// the backend already died.
    disposals: Mutex<BTreeMap<String, Arc<Disposal>>>,
    /// Weak self handle, set once in [`PluginManager::new`]. A registry prune
    /// recorded as a plugin's inverse needs to reach the manager, but holding
    /// an `Arc` there would keep every plugin's manager alive forever.
    me: OnceLock<Weak<PluginManager>>,
    /// Set during shutdown so the supervisor does not restart anything.
    shutting_down: AtomicBool,
    event_tx: mpsc::Sender<PluginEvent>,
    rpc_tx: mpsc::Sender<RpcCallRequest>,
    bus: broadcast::Sender<Notification>,
    /// False when no running plugin subscribed to any event. `publish` is
    /// called for every daemon notification, so this keeps the common case
    /// cheap.
    has_event_subscribers: AtomicBool,
    has_hooks: AtomicBool,
}

impl PluginManager {
    pub fn new(
        store: Arc<Store>,
        data_dir: PathBuf,
        bus: broadcast::Sender<Notification>,
    ) -> Arc<Self> {
        // Bounded so a plugin event storm cannot grow memory without bound.
        // `publish` drops events under backpressure; events are best-effort
        // notifications, not durable state.
        let (event_tx, mut event_rx) = mpsc::channel::<PluginEvent>(1024);
        let backends: Arc<Mutex<BTreeMap<String, Arc<dyn ExtensionBackend>>>> =
            Arc::new(Mutex::new(BTreeMap::new()));
        let subscriptions = Arc::new(Mutex::new(BTreeMap::<String, Vec<String>>::new()));
        let event_backends = Arc::clone(&backends);
        let event_subscriptions = Arc::clone(&subscriptions);
        tokio::spawn(async move {
            while let Some(event) = event_rx.recv().await {
                let targets: Vec<_> = {
                    let backends = event_backends.lock().await;
                    let subscriptions = event_subscriptions.lock().await;
                    backends
                        .iter()
                        .filter(|(name, backend)| {
                            !backend.is_closed()
                                && subscriptions.get(*name).is_some_and(|patterns| {
                                    patterns
                                        .iter()
                                        .any(|pattern| wildcard(pattern, &event.method))
                                })
                        })
                        .map(|(_, backend)| Arc::clone(backend))
                        .collect()
                };
                for backend in targets {
                    if let Err(err) = backend.notify(&event.method, event.params.clone()).await {
                        crate::log_error!(
                            "eixd: plugin {} event {} failed: {}",
                            backend.name(),
                            event.method,
                            redact(&format!("{err:#}"))
                        );
                    }
                }
            }
        });

        let (rpc_tx, mut rpc_rx) = mpsc::channel::<RpcCallRequest>(64);
        let rpc_backends = Arc::clone(&backends);
        let rpc_methods = Arc::new(Mutex::new(BTreeMap::<String, BTreeSet<String>>::new()));
        let router_methods = Arc::clone(&rpc_methods);
        tokio::spawn(async move {
            while let Some(request) = rpc_rx.recv().await {
                let result = route_rpc(&request, &rpc_backends, &router_methods).await;
                // The caller gave up (its own timeout fired, or the UI moved
                // on). Log it: without this line the plugin side looks healthy
                // while the request it was answering never reaches anyone.
                if request.reply.send(result).is_err() {
                    crate::log_warn!("eixd: plugin rpc reply dropped; the caller stopped waiting");
                }
            }
        });

        let log_buffer = Arc::new(logs::PluginLogs::new());
        let manager = Arc::new(Self {
            store,
            data_dir,
            backends,
            subscriptions,
            tools: Mutex::new(Vec::new()),
            commands: Mutex::new(Vec::new()),
            hooks: Mutex::new(Vec::new()),
            ui: Mutex::new(Vec::new()),
            rpc_methods,
            statuses: Mutex::new(BTreeMap::new()),
            logs: Arc::clone(&log_buffer),
            specs: Mutex::new(BTreeMap::new()),
            lifecycle: Mutex::new(BTreeMap::new()),
            awaiting: Mutex::new(BTreeMap::new()),
            entries: Mutex::new(BTreeMap::new()),
            disposals: Mutex::new(BTreeMap::new()),
            me: OnceLock::new(),
            shutting_down: AtomicBool::new(false),
            event_tx,
            rpc_tx,
            bus,
            has_event_subscribers: AtomicBool::new(false),
            has_hooks: AtomicBool::new(false),
        });

        let _ = manager.me.set(Arc::downgrade(&manager));

        // A crashed process or dylib backend is detected here rather than on
        // the next RPC. Backoff keeps a plugin that dies during initialize
        // from respawning in a tight loop.
        let weak = Arc::downgrade(&manager);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(1));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticker.tick().await;
                let Some(manager) = weak.upgrade() else {
                    break;
                };
                manager.supervise().await;
            }
        });

        manager
    }

    /// Start enabled plugins, restarting only entries whose configuration
    /// changed since the previous load.
    pub async fn load(&self, config: &Config) {
        self.shutting_down.store(false, Ordering::Relaxed);
        // A group entry is a branch node: it instantiates nothing and scopes the
        // entries it names. Resolving the tree here, once, keeps every registry
        // below keyed by plugin name — the same reason `inject` is resolved to
        // owners before anything starts.
        let desired: BTreeMap<String, PluginConfig> = match flatten_plugin_groups(&config.plugins) {
            Ok(flat) => flat,
            Err(err) => {
                // A malformed tree is a config error, not a plugin failure:
                // report it once and leave whatever is running untouched.
                let message = redact(&err);
                self.logs.push("<plugins>", "error", &message);
                crate::log_info!("eixd: {message}");
                return;
            }
        };

        // Config hooks are declarative and live outside `plugins`, so they are
        // reconciled here instead of in the plugin tree.
        self.sync_config_hooks(&config.hooks).await;

        // Reconciliation key (§5.2.1) is the entry `id`, not its name, so a
        // rename stays one entry moving instead of an unrelated removal and
        // addition.
        let mut keyed: BTreeMap<String, (String, PluginConfig)> = BTreeMap::new();
        for (name, plugin) in &desired {
            keyed.insert(
                plugin.entry_id(name).to_string(),
                (name.clone(), plugin.clone()),
            );
        }

        let previous: BTreeMap<String, EntryRecord> = self.entries.lock().await.clone();
        let mut id_by_name: BTreeMap<String, String> = previous
            .iter()
            .map(|(id, record)| (record.name.clone(), id.clone()))
            .collect();
        let renames: Vec<(String, String)> = previous
            .iter()
            .filter_map(|(id, record)| {
                let (name, _) = keyed.get(id)?;
                (name != &record.name).then(|| (record.name.clone(), name.clone()))
            })
            .collect();

        // Names that still hold state. A spec without a record is possible
        // (`plugins start` before the first reload), and a renamed entry leaves
        // its spec under the old name.
        let mut present: BTreeSet<String> = {
            let specs = self.specs.lock().await;
            specs.keys().cloned().collect()
        };
        present.extend(id_by_name.keys().cloned());

        // Retire what the config no longer enables, plus every name an entry
        // moved away from: those rows would otherwise keep serving a plugin the
        // config no longer names.
        for name in present {
            let stays = match id_by_name.get(&name) {
                Some(id) => keyed
                    .get(id)
                    .is_some_and(|(new_name, plugin)| plugin.enabled && new_name == &name),
                None => desired.get(&name).is_some_and(|plugin| plugin.enabled),
            };
            if stays {
                continue;
            }
            self.withdraw(&name, PluginState::Stopped).await;
            self.specs.lock().await.remove(&name);
            self.lifecycle.lock().await.remove(&name);
            if let Some(id) = id_by_name.remove(&name) {
                self.entries.lock().await.remove(&id);
            }
        }
        self.statuses
            .lock()
            .await
            .retain(|name, _| desired.contains_key(name));
        for (old, new) in &renames {
            // The host context and every registry key capture the name, so the
            // fiber is rebuilt under the new one. What the id buys is that this
            // is reported as a rename rather than as two unrelated entries.
            self.logs
                .push(new, "info", &format!("renamed from {old}; rebuilding"));
        }

        // Specs resolved by this load. Only these may be (re)started: a plugin
        // whose config did not change is left exactly as it is.
        let mut restart: BTreeSet<String> = BTreeSet::new();
        for (id, (name, plugin)) in &keyed {
            if !plugin.enabled {
                self.set_disabled(name, plugin).await;
                continue;
            }
            let next = entry_record(name, plugin);
            let known = self.specs.lock().await.contains_key(name);
            let change = match previous.get(id) {
                // A moved entry has a new registry key, so there is nothing to
                // reconcile against even if every other field matches.
                Some(record) if known && &record.name == name => entry_change(record, &next),
                _ => EntryChange::Rebuild,
            };

            match change {
                // Keep an unchanged plugin exactly as it is: running, failed
                // (no retry loop on reload) or waiting for a lazy start.
                EntryChange::Nothing => {
                    if let Some(status) = self.statuses.lock().await.get_mut(name) {
                        if status.state == PluginState::Disabled {
                            status.state = PluginState::Stopped;
                            status.enabled = true;
                        }
                    }
                }
                // §5.2.1 hands `config` to the component rather than rebuilding
                // it, and updates `intercept` in place because the metadata is
                // consulted at read time. Neither needs a new fiber.
                EntryChange::Reconfigure {
                    settings,
                    intercept,
                } => {
                    if settings {
                        self.apply_settings_in_place(name, &plugin.settings).await;
                    }
                    if intercept {
                        self.apply_intercept_in_place(name, &plugin.intercept).await;
                    }
                    self.entries.lock().await.insert(id.clone(), next);
                }
                EntryChange::Rebuild => {
                    // Stopping a provider takes its dependents down with it, so
                    // any of them that were running have to come back.
                    for dependent in self.dependents_of(name).await {
                        if desired.get(&dependent).is_some_and(|plugin| plugin.enabled)
                            && self.is_running(&dependent).await
                        {
                            restart.insert(dependent);
                        }
                    }
                    self.withdraw(name, PluginState::Stopped).await;
                    match resolve_spec(name, plugin, &config.load_cwd, &self.data_dir) {
                        Ok(spec) => {
                            self.specs.lock().await.insert(name.clone(), spec);
                            self.entries.lock().await.insert(id.clone(), next);
                            restart.insert(name.clone());
                        }
                        Err(err) => {
                            self.insert_unresolved_status(name, plugin).await;
                            self.mark_failed(name, plugin, &err).await;
                        }
                    }
                }
            }
        }

        // Keys are declared; owners are computed. Doing it once, after every
        // spec for this load exists, means a consumer and its provider are
        // bound from the same graph rather than from a half-built one.
        for conflict in self.rebind().await {
            self.logs.push("<plugins>", "error", &conflict);
        }
        self.start_in_dependency_order(&desired, restart).await;
    }

    /// Hand new settings to a running plugin instead of restarting it.
    ///
    /// The spec is updated either way, so a plugin that is not running picks
    /// the new values up with the next `initialize`.
    async fn apply_settings_in_place(&self, name: &str, settings: &BTreeMap<String, Value>) {
        if let Some(spec) = self.specs.lock().await.get_mut(name) {
            spec.settings = settings.clone();
        }
        let Some(backend) = self.backends.lock().await.get(name).cloned() else {
            return;
        };
        let notification = serde_json::json!({
            "plugin": name,
            "settings": serde_json::to_value(settings).unwrap_or_default(),
        });
        if let Err(err) = backend.notify("config.changed", notification).await {
            // The reload itself succeeded; a plugin that cannot take the update
            // picks it up on its next start.
            let message = redact(&format!("{err:#}"));
            self.logs
                .push(name, "warn", &format!("config.changed failed: {message}"));
        } else {
            self.logs.push(name, "info", "settings applied in place");
        }
    }

    /// Update interception metadata in place.
    ///
    /// The backend holds the same `Arc<RwLock<_>>` the spec does, so writing
    /// through it reaches a running plugin immediately. That is what lets
    /// narrowing take effect without a restart (§5.2.1): the metadata is read
    /// per call, so replacing the value is enough.
    async fn apply_intercept_in_place(&self, name: &str, intercept: &PluginIntercept) {
        let shared = {
            let specs = self.specs.lock().await;
            specs.get(name).map(|spec| Arc::clone(&spec.intercept))
        };
        // No spec yet means the next load resolves a fresh one carrying this
        // value, so there is nothing to update here.
        let Some(shared) = shared else {
            return;
        };
        *shared
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = intercept.clone();
        self.logs
            .push(name, "info", "interception updated in place");
    }

    /// Recompute every key→owner binding from the current specs.
    ///
    /// Returns the realm collisions, which are a configuration mistake rather
    /// than a per-plugin one: no consumer can decide between two providers of
    /// one key in one realm, so both stay out of service until it is fixed.
    async fn rebind(&self) -> Vec<String> {
        // One lock: binding reads every spec and writes every spec, so a
        // second acquisition could interleave a resolve that sees half a graph.
        let mut specs = self.specs.lock().await;
        bind_keys(&mut specs)
    }

    /// Start everything in `restart`, providers before their dependents.
    ///
    /// Two things this buys over starting in name order. A cycle is visible
    /// from the declarations alone, so it is reported at load time instead of
    /// surfacing as a refused RPC later. And a plugin whose declared
    /// dependency is not running yet stays stopped with the reason on its
    /// status row, rather than starting and failing on its first call.
    async fn start_in_dependency_order(
        &self,
        desired: &BTreeMap<String, PluginConfig>,
        restart: BTreeSet<String>,
    ) {
        let specs = self.specs.lock().await.clone();
        // Enabled plugins that should be running after this load.
        let mut runnable: BTreeMap<String, PluginSpec> = specs
            .iter()
            .filter(|(name, _)| desired.get(*name).is_some_and(|plugin| plugin.enabled))
            .map(|(name, spec)| (name.clone(), spec.clone()))
            .collect();

        // A declared dependency has to be startable, and nothing may depend on
        // a plugin the config does not enable. Dropping one can orphan the
        // plugins that needed it, so repeat until nothing changes.
        loop {
            let blocked: Vec<(String, String)> = runnable
                .iter()
                .filter_map(|(name, spec)| {
                    // An unresolved key has no owner to wait for, so it is a
                    // reason on its own rather than a missing plugin name.
                    spec.unresolved
                        .first()
                        .cloned()
                        .or_else(|| {
                            spec.inject
                                .iter()
                                .find(|dependency| !runnable.contains_key(*dependency))
                                .map(|missing| format!("waiting on {missing}: no such plugin"))
                        })
                        .map(|reason| (name.clone(), reason))
                })
                .collect();
            if blocked.is_empty() {
                break;
            }
            for (name, reason) in blocked {
                runnable.remove(&name);
                self.insert_waiting_status(&name, &reason).await;
            }
        }

        let order = match dependency_order(&runnable) {
            Ok(order) => order,
            Err(cycle) => {
                for name in runnable.keys() {
                    self.insert_waiting_status(name, &cycle).await;
                }
                self.logs.push("<plugins>", "error", &cycle);
                return;
            }
        };

        // What already provides itself: a running backend, or a declarative
        // plugin whose commands were committed on an earlier load.
        let mut ready: BTreeSet<String> = {
            let backends = self.backends.lock().await;
            let statuses = self.statuses.lock().await;
            runnable
                .keys()
                .filter(|name| {
                    !restart.contains(*name)
                        && (backends.contains_key(*name)
                            || statuses
                                .get(*name)
                                .is_some_and(|status| status.state == PluginState::Ready))
                })
                .cloned()
                .collect()
        };

        for name in order {
            if !restart.contains(&name) {
                continue;
            }
            let spec = runnable[&name].clone();
            let plugin = desired[&name].clone();
            if let Some(missing) = spec
                .inject
                .iter()
                .find(|dependency| !ready.contains(*dependency))
            {
                let reason = format!("waiting on {missing}: not running");
                self.insert_waiting_status(&name, &reason).await;
                continue;
            }
            // A dependency pulls its provider up: `lazy` cannot win over a
            // declaration that something else needs.
            let needed_by_other = runnable
                .iter()
                .any(|(other, candidate)| other != &name && candidate.inject.contains(&name));
            if plugin.lazy && !needed_by_other {
                self.insert_lazy_status(&spec).await;
                continue;
            }
            self.lifecycle
                .lock()
                .await
                .insert(name.clone(), Lifecycle::default());
            match self.start_one(&spec).await {
                Ok(()) => {
                    ready.insert(name);
                }
                Err(err) => self.mark_failed(&name, &plugin, &err).await,
            }
        }
    }

    /// A plugin that is deliberately not running because the context does not
    /// satisfy what it declared.
    async fn insert_waiting_status(&self, name: &str, reason: &str) {
        let reason = redact(reason);
        self.logs.push(name, "warn", &reason);
        if let Some(status) = self.statuses.lock().await.get_mut(name) {
            status.state = PluginState::Stopped;
            status.error = Some(reason);
            status.tools = 0;
            status.commands = 0;
            status.hooks = 0;
            status.ui = 0;
            status.rpc = 0;
            return;
        }
        self.statuses.lock().await.insert(
            name.to_string(),
            PluginStatus {
                name: name.to_string(),
                version: String::new(),
                description: String::new(),
                enabled: true,
                command: String::new(),
                state: PluginState::Stopped,
                tools: 0,
                commands: 0,
                hooks: 0,
                ui: 0,
                rpc: 0,
                events: Vec::new(),
                capabilities: Vec::new(),
                backend: String::new(),
                failures: 0,
                error: Some(reason),
                settings_schema: None,
            },
        );
    }

    async fn insert_lazy_status(&self, spec: &PluginSpec) {
        if let Some(status) = self.statuses.lock().await.get_mut(&spec.name) {
            status.state = PluginState::Stopped;
            status.enabled = true;
            status.error = Some("lazy: not started yet".into());
            return;
        }
        self.statuses.lock().await.insert(
            spec.name.clone(),
            PluginStatus {
                name: spec.name.clone(),
                version: spec.version.clone(),
                description: spec.description.clone(),
                enabled: true,
                command: spec.command.clone(),
                state: PluginState::Stopped,
                tools: 0,
                commands: 0,
                hooks: 0,
                ui: 0,
                rpc: 0,
                events: Vec::new(),
                capabilities: spec.capabilities.clone(),
                backend: backend_kind(spec),
                failures: 0,
                error: Some("lazy: not started yet".into()),
                settings_schema: spec.settings_schema.clone(),
            },
        );
    }

    async fn insert_unresolved_status(&self, name: &str, plugin: &PluginConfig) {
        self.statuses.lock().await.insert(
            name.to_string(),
            PluginStatus {
                name: name.to_string(),
                version: String::new(),
                description: String::new(),
                enabled: plugin.enabled,
                command: plugin.command.clone(),
                state: PluginState::Starting,
                tools: 0,
                commands: 0,
                hooks: 0,
                ui: 0,
                rpc: 0,
                events: Vec::new(),
                capabilities: plugin.capabilities.clone(),
                backend: if plugin.library.is_some() {
                    "dylib".into()
                } else {
                    "process".into()
                },
                failures: 0,
                error: None,
                settings_schema: None,
            },
        );
    }

    async fn set_disabled(&self, name: &str, plugin: &PluginConfig) {
        self.withdraw(name, PluginState::Disabled).await;
        self.specs.lock().await.remove(name);
        self.lifecycle.lock().await.remove(name);
        self.statuses.lock().await.insert(
            name.to_string(),
            PluginStatus {
                name: name.to_string(),
                version: String::new(),
                description: String::new(),
                enabled: false,
                command: plugin.command.clone(),
                state: PluginState::Disabled,
                tools: 0,
                commands: 0,
                hooks: 0,
                ui: 0,
                rpc: 0,
                events: Vec::new(),
                capabilities: plugin.capabilities.clone(),
                backend: "disabled".into(),
                failures: 0,
                error: None,
                settings_schema: None,
            },
        );
    }

    async fn start_one(&self, spec: &PluginSpec) -> Result<()> {
        let declarative = self.declarative_commands(spec)?;
        // A start replaces whatever the previous incarnation of this plugin
        // acquired: run its old inverses first, then track the new ones.
        let disposal = Arc::new(Disposal::new());
        if let Some(previous) = self
            .disposals
            .lock()
            .await
            .insert(spec.name.clone(), Arc::clone(&disposal))
        {
            previous.run().await;
        }
        if !spec.has_server {
            self.commit_declarative(spec, declarative, &disposal)
                .await?;
            return Ok(());
        }

        let backend = self.start_backend(spec, &disposal).await?;
        let init = match backend.initialize(spec).await {
            Ok(init) => init,
            Err(err) => {
                backend.shutdown().await;
                disposal.run().await;
                return Err(err);
            }
        };
        match self
            .commit_runtime(spec, &backend, &init, declarative, &disposal)
            .await
        {
            Ok(()) => Ok(()),
            Err(err) => {
                backend.shutdown().await;
                disposal.run().await;
                Err(err)
            }
        }
    }

    /// Build the backend selected by the spec: a native library or a child
    /// process. Both expose the same contribution protocol.
    async fn start_backend(
        &self,
        spec: &PluginSpec,
        disposal: &Arc<Disposal>,
    ) -> Result<Arc<dyn ExtensionBackend>> {
        if let Some(library) = &spec.library {
            let backend = dylib::DylibBackend::load(
                library,
                spec,
                Arc::clone(&self.store),
                self.bus.clone(),
                Arc::clone(&self.logs),
            )
            .await
            .with_context(|| format!("plugin {} failed to start", spec.name))?;
            return Ok(backend);
        }
        let backend = process::ProcessBackend::spawn(
            spec,
            Arc::clone(&self.store),
            self.bus.clone(),
            self.rpc_tx.clone(),
            Arc::clone(&self.logs),
            Arc::clone(disposal),
        )
        .await
        .with_context(|| format!("plugin {} failed to start", spec.name))?;
        Ok(backend)
    }

    /// Commands declared in the manifest, validated against the capability
    /// grant and the registry's namespace rules.
    fn declarative_commands(&self, spec: &PluginSpec) -> Result<Vec<CommandRef>> {
        if spec.declarative_commands.is_empty() {
            return Ok(Vec::new());
        }
        if !spec.capabilities.contains(&PluginCapability::Commands) {
            bail!(
                "plugin {} declares commands but was not granted `commands`",
                spec.name
            );
        }
        let mut out = Vec::new();
        for command in &spec.declarative_commands {
            validate_command_name(&command.name)?;
            let action = command
                .action
                .as_deref()
                .map(str::trim)
                .filter(|action| !action.is_empty());
            let has_prompt = !command.prompt.trim().is_empty();
            if has_prompt == action.is_some() {
                bail!(
                    "plugin {} command {:?} needs exactly one of `prompt` or `action`",
                    spec.name,
                    command.name
                );
            }
            if let Some(action) = action {
                validate_rpc_name(action)?;
                if !spec.has_server {
                    bail!(
                        "plugin {} command {:?} uses an action but has no server",
                        spec.name,
                        command.name
                    );
                }
            }
            if command.prompt.len() > MAX_COMMAND_PROMPT {
                bail!(
                    "plugin {} command {:?} prompt is too long",
                    spec.name,
                    command.name
                );
            }
            out.push(CommandRef {
                plugin: spec.name.clone(),
                exposed: format!("{PLUGIN_COMMAND_PREFIX}{}/{}", spec.name, command.name),
                args: command.args.clone(),
                description: command.description.clone(),
                prompt: command.prompt.clone(),
                action: action.map(str::to_string),
            });
        }
        Ok(out)
    }

    async fn commit_declarative(
        &self,
        spec: &PluginSpec,
        commands: Vec<CommandRef>,
        disposal: &Arc<Disposal>,
    ) -> Result<()> {
        self.check_command_conflicts(&commands).await?;
        let count = commands.len();
        self.commands.lock().await.extend(commands);
        self.record_registry_prune(&spec.name, disposal);
        self.statuses.lock().await.insert(
            spec.name.clone(),
            PluginStatus {
                name: spec.name.clone(),
                version: spec.version.clone(),
                description: spec.description.clone(),
                enabled: true,
                command: String::new(),
                state: PluginState::Ready,
                tools: 0,
                commands: count,
                hooks: 0,
                ui: 0,
                rpc: 0,
                events: Vec::new(),
                capabilities: spec.capabilities.clone(),
                backend: "declarative".into(),
                failures: 0,
                error: None,
                settings_schema: spec.settings_schema.clone(),
            },
        );
        Ok(())
    }

    async fn commit_runtime(
        &self,
        spec: &PluginSpec,
        backend: &Arc<dyn ExtensionBackend>,
        init: &PluginInitializeResult,
        declarative: Vec<CommandRef>,
        disposal: &Arc<Disposal>,
    ) -> Result<()> {
        let capabilities: BTreeSet<PluginCapability> = spec.capabilities.iter().copied().collect();

        if !init.hooks.is_empty() && !capabilities.contains(&PluginCapability::Hooks) {
            bail!(
                "plugin {} declares {} hook(s) but was not granted `hooks`",
                spec.name,
                init.hooks.len()
            );
        }
        if !init.ui.is_empty() && !capabilities.contains(&PluginCapability::Ui) {
            bail!(
                "plugin {} declares UI contributions but was not granted `ui`",
                spec.name
            );
        }
        if !init.rpc.is_empty() && !capabilities.contains(&PluginCapability::Rpc) {
            bail!(
                "plugin {} declares RPC methods but was not granted `rpc`",
                spec.name
            );
        }
        if !init.tools.is_empty() && !capabilities.contains(&PluginCapability::Tools) {
            bail!(
                "plugin {} advertises {} tool(s) but was not granted `tools`",
                spec.name,
                init.tools.len()
            );
        }
        if !init.commands.is_empty() && !capabilities.contains(&PluginCapability::Commands) {
            bail!(
                "plugin {} advertises {} command(s) but was not granted `commands`",
                spec.name,
                init.commands.len()
            );
        }
        if !init.events.is_empty() && !capabilities.contains(&PluginCapability::Events) {
            bail!(
                "plugin {} subscribes to events but was not granted `events`",
                spec.name
            );
        }

        let events = validate_events(spec, &init.events)?;
        let tools = validate_tools(spec, &init.tools)?;
        let hooks = validate_hooks(spec, &init.hooks)?;
        let ui = validate_ui(spec, &init.ui)?;
        let rpc = validate_rpc(spec, &init.rpc)?;
        let mut commands = declarative;
        commands.extend(validate_commands(spec, &init.commands)?);

        self.check_tool_conflicts(&tools).await?;
        self.check_command_conflicts(&commands).await?;

        let tool_count = tools.len();
        let command_count = commands.len();
        let hook_count = hooks.len();
        let ui_count = ui.len();
        let rpc_count = rpc.len();
        self.tools.lock().await.extend(tools);
        self.commands.lock().await.extend(commands);
        self.hooks.lock().await.extend(hooks);
        self.ui.lock().await.extend(ui);
        self.rpc_methods.lock().await.insert(spec.name.clone(), rpc);
        self.backends
            .lock()
            .await
            .insert(spec.name.clone(), Arc::clone(backend));
        // Recorded at the point the entries are installed, so a contribution
        // point added here later gets its inverse in the same place.
        self.record_registry_prune(&spec.name, disposal);
        {
            let mut subscriptions = self.subscriptions.lock().await;
            if events.is_empty() {
                subscriptions.remove(&spec.name);
            } else {
                subscriptions.insert(spec.name.clone(), events.clone());
            }
            self.has_event_subscribers
                .store(!subscriptions.is_empty(), Ordering::Relaxed);
        }
        self.refresh_has_hooks().await;
        self.statuses.lock().await.insert(
            spec.name.clone(),
            PluginStatus {
                name: spec.name.clone(),
                version: spec.version.clone(),
                description: spec.description.clone(),
                enabled: true,
                command: spec.command.clone(),
                state: PluginState::Ready,
                tools: tool_count,
                commands: command_count,
                hooks: hook_count,
                ui: ui_count,
                rpc: rpc_count,
                events,
                capabilities: spec.capabilities.clone(),
                backend: backend_kind(spec),
                failures: 0,
                error: None,
                settings_schema: spec.settings_schema.clone(),
            },
        );
        Ok(())
    }

    async fn refresh_has_hooks(&self) {
        let has_hooks = !self.hooks.lock().await.is_empty();
        self.has_hooks.store(has_hooks, Ordering::Relaxed);
    }

    /// Reconcile the `[[hooks]]` array from the trusted config. Each entry gets
    /// a synthetic plugin name so it shares the plugin hook registry, ordering
    /// and error handling; the name is not a valid plugin name, so it cannot
    /// collide with a real extension.
    async fn sync_config_hooks(&self, hooks: &[eix_core::HookConfig]) {
        {
            let mut registry = self.hooks.lock().await;
            registry.retain(|hook| !hook.plugin.starts_with(CONFIG_HOOK_PREFIX));
        }
        {
            let mut backends = self.backends.lock().await;
            backends.retain(|name, _| !name.starts_with(CONFIG_HOOK_PREFIX));
        }
        if !hooks.is_empty() {
            let mut registry = self.hooks.lock().await;
            let mut backends = self.backends.lock().await;
            for (index, hook) in hooks.iter().enumerate() {
                let name = format!("{CONFIG_HOOK_PREFIX}{index}");
                let on_error = match hook.on_error.trim() {
                    "" => "allow",
                    other => other,
                };
                registry.push(HookRef {
                    plugin: name.clone(),
                    point: hook.point.clone(),
                    priority: hook.priority,
                    timeout: (hook.timeout_ms > 0).then(|| Duration::from_millis(hook.timeout_ms)),
                    on_error: on_error.to_string(),
                });
                backends.insert(
                    name.clone(),
                    Arc::new(CommandHookBackend::new(
                        name,
                        hook.command.clone(),
                        hook.args.clone(),
                    )),
                );
            }
        }
        self.refresh_has_hooks().await;
    }

    async fn check_tool_conflicts(&self, tools: &[ToolRef]) -> Result<()> {
        let existing = self.tools.lock().await;
        let mut seen = BTreeSet::new();
        for tool in tools {
            if existing
                .iter()
                .any(|existing| existing.exposed == tool.exposed)
                || !seen.insert(tool.exposed.clone())
            {
                bail!("duplicate plugin tool {:?}", tool.exposed);
            }
        }
        Ok(())
    }

    async fn check_command_conflicts(&self, commands: &[CommandRef]) -> Result<()> {
        let existing = self.commands.lock().await;
        let mut seen = BTreeSet::new();
        for command in commands {
            if existing
                .iter()
                .any(|existing| existing.exposed == command.exposed)
                || !seen.insert(command.exposed.clone())
            {
                bail!("duplicate plugin command {:?}", command.exposed);
            }
        }
        Ok(())
    }

    async fn mark_failed(&self, name: &str, plugin: &PluginConfig, err: &anyhow::Error) {
        let message = redact(&format!("{err:#}"));
        crate::log_info!("eixd: plugin {name}: {message}");
        self.logs.push(name, "error", &message);
        if let Some(status) = self.statuses.lock().await.get_mut(name) {
            status.state = PluginState::Failed;
            status.error = Some(message);
            status.tools = 0;
            status.commands = 0;
            status.failures = 0;
        } else {
            self.statuses.lock().await.insert(
                name.to_string(),
                PluginStatus {
                    name: name.to_string(),
                    version: String::new(),
                    description: String::new(),
                    enabled: plugin.enabled,
                    command: plugin.command.clone(),
                    state: PluginState::Failed,
                    tools: 0,
                    commands: 0,
                    hooks: 0,
                    ui: 0,
                    rpc: 0,
                    events: Vec::new(),
                    capabilities: plugin.capabilities.clone(),
                    backend: if plugin.library.is_some() {
                        "dylib".into()
                    } else {
                        "process".into()
                    },
                    failures: 0,
                    error: Some(message),
                    settings_schema: None,
                },
            );
        }
    }

    /// Track consecutive backend failures and move a plugin between `ready`
    /// and `degraded`. Never overrides `failed`, `stopped` or `disabled`.
    async fn record_result(&self, name: &str, ok: bool, error: Option<&str>) {
        let mut statuses = self.statuses.lock().await;
        let Some(status) = statuses.get_mut(name) else {
            return;
        };
        if ok {
            status.failures = 0;
            let recovered = status.state == PluginState::Degraded;
            if recovered {
                status.state = PluginState::Ready;
                status.error = None;
            }
            drop(statuses);
            if recovered {
                self.logs
                    .push(name, "info", "recovered from degraded state");
            }
            return;
        }
        status.failures = status.failures.saturating_add(1);
        if matches!(status.state, PluginState::Ready | PluginState::Degraded)
            && status.failures >= DEGRADED_AFTER_FAILURES
        {
            status.state = PluginState::Degraded;
            let message =
                eix_core::truncate_ellipsis(error.unwrap_or("repeated backend failures"), 4096);
            status.error = Some(message.clone());
            drop(statuses);
            self.logs.push(name, "warn", &message);
        }
    }

    /// Detect backends that stopped without a request in flight.
    async fn refresh(&self) {
        let backends = { self.backends.lock().await.clone() };
        for (name, backend) in backends {
            if let Some(reason) = backend.exit_reason().await {
                self.drop_backend(&name, &backend, Some(reason)).await;
            }
        }
    }

    async fn drop_backend(
        &self,
        name: &str,
        backend: &Arc<dyn ExtensionBackend>,
        error: Option<String>,
    ) -> bool {
        let removed = {
            let mut backends = self.backends.lock().await;
            match backends.get(name) {
                Some(current) if Arc::ptr_eq(current, backend) => {
                    backends.remove(name);
                    true
                }
                _ => false,
            }
        };
        if !removed {
            return false;
        }
        backend.shutdown().await;
        self.release_disposal(name).await;
        self.clear_contributions(name).await;
        let message = error
            .as_deref()
            .map(redact)
            .unwrap_or_else(|| "plugin stopped unexpectedly".to_string());
        self.logs.push(name, "error", &message);
        if let Some(status) = self.statuses.lock().await.get_mut(name) {
            status.state = PluginState::Failed;
            status.error = Some(message.clone());
            status.tools = 0;
            status.commands = 0;
            status.hooks = 0;
            status.ui = 0;
            status.rpc = 0;
            status.failures = 0;
            status.events.clear();
        }
        // A consumer must not keep calling a backend that just died, and it
        // should not stay down for good either. Stop it here, then remember it
        // so the supervisor can replay the start once this provider is back.
        let reason = format!("stopped: depends on {name}, which crashed");
        let stopped = self.stop_dependents(name, Some(&reason)).await;
        if !stopped.is_empty() {
            self.awaiting
                .lock()
                .await
                .entry(name.to_string())
                .or_default()
                .extend(stopped);
        }
        self.schedule_restart(name).await;
        true
    }

    /// Remove every registry entry owned by `name`. Shared by a crash, a
    /// graceful stop and a reload that only restarts one plugin.
    async fn clear_contributions(&self, name: &str) {
        self.tools.lock().await.retain(|tool| tool.plugin != name);
        self.commands
            .lock()
            .await
            .retain(|command| command.plugin != name);
        self.hooks.lock().await.retain(|hook| hook.plugin != name);
        self.ui.lock().await.retain(|ui| ui.plugin != name);
        self.rpc_methods.lock().await.remove(name);
        self.refresh_has_hooks().await;
        let mut subscriptions = self.subscriptions.lock().await;
        subscriptions.remove(name);
        self.has_event_subscribers
            .store(!subscriptions.is_empty(), Ordering::Relaxed);
    }

    /// Run the inverses of everything the plugin acquired through the host
    /// (jobs, streams, storage keys) and forget the accumulator. Called on
    /// every path that ends a plugin's life, so a crash reclaims exactly what
    /// a graceful stop does.
    async fn release_disposal(&self, name: &str) {
        let disposal = self.disposals.lock().await.remove(name);
        if let Some(disposal) = disposal {
            disposal.run().await;
        }
    }

    /// Plugins that declared `inject` on `name`, transitively, deepest first.
    ///
    /// A provider may only run its inverses once nobody depends on it any
    /// more, so its dependents have to go first. The result is ordered so a
    /// plugin always appears before the plugin it injects.
    async fn dependents_of(&self, name: &str) -> Vec<String> {
        let specs = self.specs.lock().await;
        let mut found: BTreeSet<String> = BTreeSet::new();
        let mut frontier = vec![name.to_string()];
        while let Some(current) = frontier.pop() {
            for (candidate, spec) in specs.iter() {
                if spec.inject.iter().any(|dep| dep == &current) && found.insert(candidate.clone())
                {
                    frontier.push(candidate.clone());
                }
            }
        }
        if found.is_empty() {
            return Vec::new();
        }
        // Order the dependents among themselves, then flip it: dependencies
        // inside this set now read "stopped first". A name order would put a
        // provider before its consumer whenever the alphabet agreed with it.
        let subset: BTreeMap<String, PluginSpec> = specs
            .iter()
            .filter(|(candidate, _)| found.contains(*candidate))
            .map(|(candidate, spec)| (candidate.clone(), spec.clone()))
            .collect();
        let mut order = dependency_order(&subset).unwrap_or_else(|_| found.into_iter().collect());
        order.reverse();
        order
    }

    /// Stop every running dependent of `name`, deepest first.
    ///
    /// Each one is stopped directly rather than through [`withdraw`], because
    /// the list is already transitive: stopping a dependent here would walk its
    /// own dependents a second time.
    ///
    /// `reason` replaces the row's error text, which a crash uses to say why the
    /// consumer is down; a deliberate stop leaves it empty.
    async fn stop_dependents(&self, name: &str, reason: Option<&str>) -> Vec<String> {
        let mut stopped = Vec::new();
        for dependent in self.dependents_of(name).await {
            // A declarative plugin holds commands and no backend, and those
            // rows are a binding into the provider all the same.
            if self.is_running(&dependent).await {
                self.logs
                    .push(&dependent, "info", &format!("stopping: depends on {name}"));
                self.stop_one(&dependent, PluginState::Stopped).await;
                if let Some(reason) = reason {
                    self.insert_waiting_status(&dependent, reason).await;
                }
                stopped.push(dependent);
            }
        }
        stopped
    }

    /// Whether a plugin currently provides what it declares: a live backend,
    /// or the registry rows a declarative plugin committed on start.
    async fn is_running(&self, name: &str) -> bool {
        let has_backend = {
            let backends = self.backends.lock().await;
            backends.contains_key(name)
        };
        if has_backend {
            return true;
        }
        self.statuses
            .lock()
            .await
            .get(name)
            .is_some_and(|status| status.state == PluginState::Ready)
    }

    /// The first declared dependency this spec needs that is not up yet.
    ///
    /// A declared dependency has to be running before the first call, not after
    /// it fails, so `plugins start` and `plugins restart` name the gap instead
    /// of starting a plugin whose first RPC would be refused.
    async fn first_unready_dependency(&self, spec: &PluginSpec) -> Option<String> {
        for dependency in &spec.inject {
            if !self.is_running(dependency).await {
                return Some(dependency.clone());
            }
        }
        None
    }

    /// Stop `name` and, before it runs any inverse, stop everything that
    /// depends on it.
    ///
    /// The order matters: a dependent still holding a binding into a provider
    /// that has already torn down would be reading from a dead backend. This
    /// marks the provider out of service first, so a dependents' own stop sees
    /// an unsatisfied context rather than a half-reverted one.
    async fn withdraw(&self, name: &str, state: PluginState) -> bool {
        // Out of service before any inverse is scheduled, so nothing new binds
        // to it while the dependents below are being taken down.
        if let Some(status) = self.statuses.lock().await.get_mut(name) {
            if !matches!(status.state, PluginState::Stopped | PluginState::Disabled) {
                status.state = PluginState::Stopped;
            }
        }
        self.stop_dependents(name, None).await;
        self.stop_one(name, state).await
    }

    /// Record "drop this plugin's registry rows" as an inverse.
    ///
    /// The registry tables are the manager's own bookkeeping, so the undo has
    /// to reach the manager — through a `Weak`, never an `Arc`, or the map
    /// holding the undo would keep the manager alive for every plugin that
    /// never stops.
    fn record_registry_prune(&self, name: &str, disposal: &Arc<Disposal>) {
        let Some(manager) = self.me.get().and_then(Weak::upgrade) else {
            return;
        };
        let name = name.to_string();
        disposal.push(move || {
            Box::pin(async move {
                manager.clear_contributions(&name).await;
            })
        });
    }

    /// Stop one plugin without treating it as a crash. Returns whether a
    /// backend was running.
    ///
    /// Teardown below runs either way: a declarative plugin installs commands
    /// without ever having a backend, and stopping it has to remove them too.
    async fn stop_one(&self, name: &str, state: PluginState) -> bool {
        let backend = self.backends.lock().await.remove(name);
        if let Some(backend) = &backend {
            backend.shutdown().await;
        }
        self.release_disposal(name).await;
        self.clear_contributions(name).await;
        // A deliberate stop supersedes crash bookkeeping: anything waiting for
        // this plugin to come back must not be replayed later on.
        self.awaiting.lock().await.remove(name);
        if let Some(status) = self.statuses.lock().await.get_mut(name) {
            status.state = state;
            status.tools = 0;
            status.commands = 0;
            status.hooks = 0;
            status.ui = 0;
            status.rpc = 0;
            status.failures = 0;
            status.events.clear();
            if state == PluginState::Stopped {
                status.error = None;
            }
        }
        backend.is_some()
    }

    /// Schedule a restart with 1s/2s/4s/8s/16s/30s backoff.
    async fn schedule_restart(&self, name: &str) {
        if self.shutting_down.load(Ordering::Relaxed) {
            return;
        }
        let Some(spec) = self.specs.lock().await.get(name).cloned() else {
            return;
        };
        if !spec.has_server {
            return;
        }
        let mut lifecycle = self.lifecycle.lock().await;
        let entry = lifecycle.entry(name.to_string()).or_default();
        if entry.gave_up {
            return;
        }
        entry.attempts = entry.attempts.saturating_add(1);
        if entry.attempts > MAX_RESTART_ATTEMPTS {
            entry.gave_up = true;
            entry.next_start = None;
            drop(lifecycle);
            self.logs.push(
                name,
                "error",
                "crash-restart budget exhausted; use /plugins restart to retry",
            );
            return;
        }
        let delay =
            Duration::from_secs(1u64 << (entry.attempts - 1).min(4)).min(MAX_RESTART_BACKOFF);
        entry.next_start = Some(Instant::now() + delay);
        drop(lifecycle);
        self.logs
            .push(name, "warn", &format!("restarting in {}s", delay.as_secs()));
    }

    /// Background supervisor: detect dead backends and retry due restarts.
    async fn supervise(&self) {
        if self.shutting_down.load(Ordering::Relaxed) {
            return;
        }
        self.refresh().await;
        let due: Vec<PluginSpec> = {
            let mut lifecycle = self.lifecycle.lock().await;
            let now = Instant::now();
            let mut due = Vec::new();
            for (name, entry) in lifecycle.iter_mut() {
                if entry.gave_up || entry.next_start.is_none_or(|at| at > now) {
                    continue;
                }
                if !self.specs.lock().await.contains_key(name) {
                    continue;
                }
                entry.next_start = None;
                if let Some(spec) = self.specs.lock().await.get(name) {
                    due.push(spec.clone());
                }
            }
            due
        };
        for spec in due {
            // A plugin may have been started explicitly while the supervisor
            // was waiting.
            if self.backends.lock().await.contains_key(&spec.name) {
                continue;
            }
            self.logs.push(&spec.name, "info", "restarting after crash");
            match self.start_one(&spec).await {
                Ok(()) => {
                    let mut lifecycle = self.lifecycle.lock().await;
                    lifecycle.insert(spec.name.clone(), Lifecycle::default());
                    drop(lifecycle);
                    self.logs.push(&spec.name, "info", "restarted");
                    self.resume_dependents(&spec.name).await;
                }
                Err(err) => {
                    let message = redact(&format!("{err:#}"));
                    self.logs
                        .push(&spec.name, "error", &format!("restart failed: {message}"));
                    self.mark_failed(&spec.name, &PluginConfig::default(), &err)
                        .await;
                    self.schedule_restart(&spec.name).await;
                }
            }
        }
    }

    /// Start the dependents a crashed provider took down with it.
    ///
    /// Without this a crash would be permanent from the consumer's point of
    /// view: the provider comes back on its own schedule, but the consumer was
    /// stopped with an error explaining someone else's failure and nothing
    /// would ever start it again.
    ///
    /// Ordering comes from the same helper the rest of the lifecycle uses, so a
    /// chain of consumers comes back provider-first.
    async fn resume_dependents(&self, provider: &str) {
        let Some(waiting) = self.awaiting.lock().await.remove(provider) else {
            return;
        };
        // Only what still exists: a dependent disabled or removed while the
        // provider was down must stay down, and its spec is already gone.
        let specs = self.specs.lock().await.clone();
        let subset: BTreeMap<String, PluginSpec> = specs
            .iter()
            .filter(|(name, _)| waiting.contains(*name))
            .map(|(name, spec)| (name.clone(), spec.clone()))
            .collect();
        if subset.is_empty() {
            return;
        }
        self.logs.push(
            provider,
            "info",
            &format!(
                "restarting {} dependent(s): depends on this plugin",
                subset.len()
            ),
        );
        // Ordering among the dependents comes from the same helper the rest of
        // the lifecycle uses: edges that leave this subset (to the provider that
        // just came back) count as satisfied.
        let order = dependency_order(&subset).unwrap_or_else(|_| subset.keys().cloned().collect());
        let mut ready: BTreeSet<String> = {
            let backends = self.backends.lock().await;
            subset
                .keys()
                .filter(|name| backends.contains_key(*name))
                .cloned()
                .collect()
        };
        // The provider this replay is for is running by now, but it is
        // deliberately outside `subset`, so every consumer's edge to it would
        // read as unsatisfied and the whole replay would do nothing.
        ready.insert(provider.to_string());
        for name in order {
            let spec = &subset[&name];
            if let Some(reason) = spec.unresolved.first() {
                self.insert_waiting_status(&name, reason).await;
                continue;
            }
            if let Some(missing) = spec.inject.iter().find(|dep| !ready.contains(*dep)) {
                let reason = format!("waiting on {missing}: not running");
                self.insert_waiting_status(&name, &reason).await;
                continue;
            }
            match self.start_one(spec).await {
                Ok(()) => {
                    self.lifecycle
                        .lock()
                        .await
                        .insert(name.clone(), Lifecycle::default());
                    self.logs.push(&name, "info", "restarted with its provider");
                    ready.insert(name);
                }
                Err(err) => {
                    let message = redact(&format!("{err:#}"));
                    self.logs
                        .push(&name, "error", &format!("restart failed: {message}"));
                    self.mark_failed(&name, &PluginConfig::default(), &err)
                        .await;
                    self.schedule_restart(&name).await;
                }
            }
        }
    }

    /// Stop every running backend before the registry is rebuilt.
    ///
    /// Dependents go first even here: shutdown is the one teardown with no
    /// supervisor left to notice an inverse that ran against a live consumer.
    async fn stop_all(&self) {
        let specs = self.specs.lock().await.clone();
        let mut order =
            dependency_order(&specs).unwrap_or_else(|_| specs.keys().cloned().collect());
        order.reverse();
        for name in order {
            self.stop_one(&name, PluginState::Stopped).await;
        }
    }

    pub async fn list(&self) -> PluginListResult {
        self.refresh().await;
        let statuses = self.statuses.lock().await;
        PluginListResult {
            plugins: statuses.values().map(PluginStatus::info).collect(),
        }
    }

    /// Fetch ring-buffer logs. `since` is the `next` value from a previous
    /// call.
    pub fn logs(&self, params: &PluginLogsParams) -> PluginLogsResult {
        self.logs
            .snapshot(params.name.as_deref(), params.since, params.limit)
    }

    pub fn clear_logs(&self, name: Option<&str>) {
        self.logs.clear(name);
    }

    /// Per-plugin diagnostics for `plugin.doctor`.
    pub async fn doctor(&self) -> PluginDoctorResult {
        self.refresh().await;
        let statuses = self.statuses.lock().await.clone();
        let mut plugins = Vec::with_capacity(statuses.len());
        for status in statuses.into_values() {
            let mut checks = Vec::new();
            checks.push(PluginDoctorCheck {
                name: "enabled".into(),
                ok: status.enabled,
                detail: if status.enabled {
                    "plugin is enabled".into()
                } else {
                    "plugin is disabled in config".into()
                },
            });
            checks.push(PluginDoctorCheck {
                name: "state".into(),
                ok: matches!(status.state, PluginState::Ready | PluginState::Stopped),
                detail: format!("state is {:?}", status.state).to_lowercase(),
            });
            checks.push(PluginDoctorCheck {
                name: "backend".into(),
                ok: status.backend != "disabled",
                detail: format!("{} backend", status.backend),
            });
            checks.push(PluginDoctorCheck {
                name: "failures".into(),
                ok: status.failures < DEGRADED_AFTER_FAILURES,
                detail: format!("{} consecutive failure(s)", status.failures),
            });
            let errors = self.logs.error_count(&status.name);
            checks.push(PluginDoctorCheck {
                name: "logs".into(),
                ok: errors == 0,
                detail: format!("{errors} error line(s) buffered"),
            });
            if let Some(schema) = &status.settings_schema {
                let valid = schema.get("type").and_then(Value::as_str) == Some("object");
                checks.push(PluginDoctorCheck {
                    name: "settings_schema".into(),
                    ok: valid,
                    detail: if valid {
                        "settings schema is an object".into()
                    } else {
                        "settings schema is not a JSON object schema".into()
                    },
                });
            }
            let last_log = self.logs.last(&status.name).map(|entry| entry.message);
            plugins.push(PluginDoctorEntry {
                name: status.name.clone(),
                state: status.state,
                enabled: status.enabled,
                version: status.version.clone(),
                backend: status.backend.clone(),
                failures: status.failures,
                error: status.error.clone(),
                tools: status.tools,
                commands: status.commands,
                hooks: status.hooks,
                ui: status.ui,
                rpc: status.rpc,
                events: status.events.clone(),
                capabilities: status.capabilities.clone(),
                log_lines: self.logs.len(&status.name),
                last_log,
                checks,
            });
        }
        PluginDoctorResult { plugins }
    }

    /// Start one configured plugin by name. Used by `plugin.start` and the
    /// TUI after `plugin.enable`.
    pub async fn start(&self, name: &str, config: &Config) -> Result<()> {
        // Read the flattened entry, not the raw one: a group may disable this
        // plugin or put it in a realm, and neither is visible in `config`.
        let flat = flatten_plugin_groups(&config.plugins).map_err(|err| anyhow::anyhow!(err))?;
        let plugin = flat.get(name).with_context(|| {
            // A group is configured but has nothing to start, and saying
            // "unknown" would send the reader looking for a typo.
            if config.plugins.get(name).is_some_and(PluginConfig::is_group) {
                format!("plugin {name:?} is a group; start one of its children")
            } else {
                format!("unknown plugin {name:?}")
            }
        })?;
        if !plugin.enabled {
            bail!("plugin {name:?} is disabled");
        }
        if self.backends.lock().await.contains_key(name) {
            return Ok(());
        }
        let spec = resolve_spec(name, plugin, &config.load_cwd, &self.data_dir)?;
        // Binding is computed across every spec, so this one has to be present
        // for the realm resolution below; `previous` restores it if the checks
        // that follow reject the start.
        let previous = self
            .specs
            .lock()
            .await
            .insert(name.to_string(), spec.clone());
        // The realm a key resolves in depends on every spec, so the binding is
        // recomputed before anything is checked against it.
        for conflict in self.rebind().await {
            self.logs.push("<plugins>", "error", &conflict);
        }
        let spec = self.specs.lock().await.get(name).cloned().unwrap_or(spec);
        // A declared dependency has to be up before the first call, not after it
        // fails, and an unbound key has no owner to wait for at all. Both are
        // reported the same way `load` reports them, and neither may leave a
        // half-registered spec behind: another plugin could bind to it.
        let refusal = match spec.unresolved.first() {
            Some(reason) => Some(reason.clone()),
            None => self
                .first_unready_dependency(&spec)
                .await
                .map(|dependency| format!("needs {dependency:?}, which is not running")),
        };
        if let Some(reason) = refusal {
            match previous {
                Some(previous) => {
                    self.specs.lock().await.insert(name.to_string(), previous);
                }
                None => {
                    self.specs.lock().await.remove(name);
                }
            }
            self.insert_waiting_status(name, &reason).await;
            bail!("plugin {name:?} {reason}");
        }
        // `plugins start` writes the entry down too, so the next reload sees it
        // as already reconciled rather than as a first-time appearance.
        self.entries.lock().await.insert(
            plugin.entry_id(name).to_string(),
            entry_record(name, plugin),
        );
        self.lifecycle
            .lock()
            .await
            .insert(name.to_string(), Lifecycle::default());
        self.statuses.lock().await.remove(name);
        match self.start_one(&spec).await {
            Ok(()) => {
                self.logs.push(name, "info", "started");
                Ok(())
            }
            Err(err) => {
                self.insert_unresolved_status(name, plugin).await;
                self.mark_failed(name, plugin, &err).await;
                Err(err)
            }
        }
    }

    /// Stop one plugin without disabling it in the config.
    pub async fn stop(&self, name: &str) -> Result<()> {
        self.lifecycle.lock().await.remove(name);
        // `withdraw` tears down contributions and status whether or not a
        // backend was running, so there is no separate declarative path here.
        // It also stops anything that injects `name` first.
        self.withdraw(name, PluginState::Stopped).await;
        self.logs.push(name, "info", "stopped");
        Ok(())
    }

    /// Stop one plugin and mark it disabled.
    pub async fn disable(&self, name: &str, plugin: &PluginConfig) {
        self.lifecycle.lock().await.remove(name);
        self.specs.lock().await.remove(name);
        self.set_disabled(name, plugin).await;
        self.logs.push(name, "info", "disabled");
    }

    /// Drop all state for a plugin that is being removed. The caller removes
    /// it from the config and deletes the installed files.
    pub async fn forget(&self, name: &str) {
        self.stop(name).await.ok();
        self.specs.lock().await.remove(name);
        self.lifecycle.lock().await.remove(name);
        self.entries
            .lock()
            .await
            .retain(|_, record| record.name != name);
        self.statuses.lock().await.remove(name);
        self.logs.clear(Some(name));
    }

    pub async fn tool_definitions(&self) -> Vec<ToolDefinition> {
        self.refresh().await;
        self.tools
            .lock()
            .await
            .iter()
            .map(|tool| {
                ToolDefinition::function(
                    tool.exposed.clone(),
                    tool.description.clone(),
                    tool.schema.clone(),
                )
            })
            .collect()
    }

    pub async fn knows(&self, exposed: &str) -> bool {
        self.tools
            .lock()
            .await
            .iter()
            .any(|tool| tool.exposed == exposed)
    }

    pub async fn commands(&self) -> PluginCommandList {
        self.refresh().await;
        let commands = self.commands.lock().await;
        PluginCommandList {
            commands: commands
                .iter()
                .map(|command| PluginCommandInfo {
                    plugin: command.plugin.clone(),
                    name: command.exposed.clone(),
                    args: command.args.clone(),
                    description: command.description.clone(),
                    prompt: command.prompt.clone(),
                    action: command.action.is_some(),
                })
                .collect(),
        }
    }

    /// Declared text surfaces. The TUI uses these to label plugin panels and
    /// to decide whether a `plugin.ui.open` event is expected.
    pub async fn ui_surfaces(&self) -> PluginUiListResult {
        self.refresh().await;
        PluginUiListResult {
            surfaces: self
                .ui
                .lock()
                .await
                .iter()
                .map(|surface| PluginUiSurface {
                    plugin: surface.plugin.clone(),
                    surface: surface.surface.clone(),
                    id: surface.id.clone(),
                    title: surface.title.clone(),
                })
                .collect(),
        }
    }

    /// Ask a plugin for the current body of one of its declared surfaces.
    pub async fn render_ui(&self, params: &PluginUiRenderParams) -> Result<PluginUiRenderResult> {
        if !valid_ui_surface(&params.surface) {
            bail!("unknown UI surface {:?}", params.surface);
        }
        let backend = self
            .backends
            .lock()
            .await
            .get(&params.plugin)
            .cloned()
            .with_context(|| format!("plugin {} is not running", params.plugin))?;
        let value = backend
            .request(
                "ui/render",
                serde_json::json!({"surface": params.surface, "id": params.id}),
            )
            .await?;
        let result: PluginUiRenderResult =
            serde_json::from_value(value).context("invalid ui/render result")?;
        if let Some(node) = &result.node {
            node.validate().map_err(|err| anyhow::anyhow!(err))?;
        }
        if result.body.len() > MAX_PLUGIN_OUTPUT {
            bail!("ui/render body is too large");
        }
        self.record_result(&params.plugin, true, None).await;
        Ok(result)
    }

    /// Forward a button/form action to the owning plugin.
    pub async fn ui_action(&self, params: &PluginUiActionParams) -> Result<PluginUiActionResult> {
        let backend = self
            .backends
            .lock()
            .await
            .get(&params.plugin)
            .cloned()
            .with_context(|| format!("plugin {} is not running", params.plugin))?;
        let value = backend
            .request(
                "ui/action",
                serde_json::json!({
                    "id": params.id,
                    "action": params.action,
                    "values": params.values,
                }),
            )
            .await;
        let value = match value {
            Ok(value) => value,
            Err(err) => {
                self.record_result(&params.plugin, false, Some(&format!("{err:#}")))
                    .await;
                return Err(err);
            }
        };
        let result: PluginUiActionResult =
            serde_json::from_value(value).context("invalid ui/action result")?;
        if let Some(node) = &result.node {
            node.validate().map_err(|err| anyhow::anyhow!(err))?;
        }
        if result
            .body
            .as_ref()
            .is_some_and(|body| body.len() > MAX_PLUGIN_OUTPUT)
        {
            bail!("ui/action body is too large");
        }
        self.record_result(&params.plugin, true, None).await;
        Ok(result)
    }

    /// Ask a plugin picker provider for its rows.
    pub async fn ui_pick(&self, params: &PluginUiPickParams) -> Result<PluginUiPickResult> {
        let backend = self
            .backends
            .lock()
            .await
            .get(&params.plugin)
            .cloned()
            .with_context(|| format!("plugin {} is not running", params.plugin))?;
        let value = backend
            .request(
                "ui/pick",
                serde_json::json!({"id": params.id, "query": params.query}),
            )
            .await?;
        let result: PluginUiPickResult =
            serde_json::from_value(value).context("invalid ui/pick result")?;
        if result.items.len() > 1000 {
            bail!("ui/pick returned more than 1000 items");
        }
        for item in &result.items {
            if item.id.is_empty() || item.id.len() > 128 {
                bail!("ui/pick item id must be 1..=128 bytes");
            }
        }
        self.record_result(&params.plugin, true, None).await;
        Ok(result)
    }

    pub async fn run_command(
        &self,
        name: &str,
        arguments: &str,
        session_id: &str,
        cwd: &Path,
    ) -> Result<PluginCommandRunResult> {
        let command = self
            .commands
            .lock()
            .await
            .iter()
            .find(|command| command.exposed == name)
            .cloned()
            .with_context(|| format!("unknown plugin command {name:?}"))?;
        let action = command
            .action
            .clone()
            .with_context(|| format!("plugin command {name:?} submits a prompt directly"))?;
        let backend = self
            .backends
            .lock()
            .await
            .get(&command.plugin)
            .cloned()
            .with_context(|| format!("plugin {} is not running", command.plugin))?;
        let value = match backend
            .request(
                "commands/run",
                serde_json::json!({
                    "command": action,
                    "arguments": arguments,
                    "session_id": session_id,
                    "workspace": cwd,
                    "cwd": cwd,
                }),
            )
            .await
        {
            Ok(value) => {
                self.record_result(&command.plugin, true, None).await;
                value
            }
            Err(err) => {
                let message = redact(&format!("{err:#}"));
                self.record_result(&command.plugin, false, Some(&message))
                    .await;
                return Err(err)
                    .with_context(|| format!("plugin {} command {name} failed", command.plugin));
            }
        };
        let mut result: PluginCommandRunResult = match serde_json::from_value(value) {
            Ok(result) => result,
            Err(err) => {
                self.record_result(&command.plugin, false, Some("invalid command result"))
                    .await;
                return Err(err).context("invalid plugin command result");
            }
        };
        if let Some(prompt) = &result.prompt {
            if prompt.len() > MAX_COMMAND_PROMPT {
                bail!("plugin command {name:?} returned an oversized prompt");
            }
        }
        if let Some(output) = &result.output {
            if output.len() > MAX_PLUGIN_OUTPUT {
                bail!("plugin command {name:?} returned oversized output");
            }
        }
        if !result.ok {
            result.ok = false;
        }
        Ok(result)
    }

    pub async fn settings(&self, name: &str, config: &Config) -> Result<PluginSettingsResult> {
        let status = self
            .statuses
            .lock()
            .await
            .get(name)
            .cloned()
            .with_context(|| format!("unknown plugin {name:?}"))?;
        let plugin = config
            .plugins
            .get(name)
            .with_context(|| format!("unknown plugin {name:?}"))?;
        Ok(PluginSettingsResult {
            plugin: name.to_string(),
            schema: status.settings_schema.clone(),
            values: serde_json::to_value(&plugin.settings).unwrap_or(Value::Null),
        })
    }

    /// Apply a shallow settings update, persist it and notify the running
    /// plugin. `null` removes a key; validation uses the manifest schema.
    pub async fn set_settings(
        &self,
        name: &str,
        updates: &Value,
        config: &Config,
    ) -> Result<PluginSettingsResult> {
        let status = self
            .statuses
            .lock()
            .await
            .get(name)
            .cloned()
            .with_context(|| format!("unknown plugin {name:?}"))?;
        let plugin = config
            .plugins
            .get(name)
            .with_context(|| format!("unknown plugin {name:?}"))?;
        let updates = updates
            .as_object()
            .context("plugin.settings.set needs an object `values`")?;
        let mut merged = plugin.settings.clone();
        for (key, value) in updates {
            if value.is_null() {
                merged.remove(key);
            } else {
                merged.insert(key.clone(), value.clone());
            }
        }
        let values = serde_json::to_value(&merged)?;
        if let Some(schema) = &status.settings_schema {
            let values_for_validation = values.clone();
            eix_core::plugin::validate_plugin_settings(schema, &values_for_validation)
                .map_err(|err| anyhow::anyhow!("invalid settings for {name}: {err}"))?;
        }
        let path = config.write_plugin_settings(name, &merged)?;

        if let Some(backend) = self.backends.lock().await.get(name).cloned() {
            let notification = serde_json::json!({
                "plugin": name,
                "settings": values,
                "path": path,
            });
            if let Err(err) = backend.notify("config.changed", notification).await {
                // Persisting succeeded; a plugin that cannot take the update
                // will pick it up on the next restart.
                crate::log_error!(
                    "eixd: plugin {name} config.changed failed: {}",
                    redact(&format!("{err:#}"))
                );
            }
        }
        Ok(PluginSettingsResult {
            plugin: name.to_string(),
            schema: status.settings_schema,
            values,
        })
    }

    /// Run a notification-only hook point. The result cannot change the turn;
    /// failures are logged (and counted) so a broken observer is visible without
    /// failing the work it was watching.
    pub async fn run_notice(&self, point: &str, payload: Value) {
        if !self.has_hooks.load(Ordering::Relaxed) {
            return;
        }
        let session_id = payload
            .get("session_id")
            .and_then(Value::as_str)
            .map(str::to_string);
        for hook in self.hook_refs(point).await {
            let Some(backend) = self.hook_backend(&hook).await else {
                continue;
            };
            match self
                .run_hook_traced(&backend, &hook, payload.clone(), session_id.as_deref())
                .await
            {
                Ok(_) => self.record_result(&hook.plugin, true, None).await,
                Err(err) => {
                    let message = redact(&format!("{err:#}"));
                    crate::log_error!(
                        "eixd: plugin {} hook {point} failed: {message}",
                        hook.plugin
                    );
                    self.record_result(&hook.plugin, false, Some(&message))
                        .await;
                }
            }
        }
    }

    /// Run `context.section` hooks and collect their contributed context text.
    /// This is the contributor extension point: a plugin can add a prompt
    /// section without advertising tools or owning a turn. Text only, so it
    /// cannot widen permissions.
    pub async fn run_context_sections(
        &self,
        session_id: &str,
        mode: &str,
        cwd: &Path,
    ) -> Vec<String> {
        if !self.has_hooks.load(Ordering::Relaxed) {
            return Vec::new();
        }
        let mut sections = Vec::new();
        for hook in self.hook_refs("context.section").await {
            let Some(backend) = self.hook_backend(&hook).await else {
                continue;
            };
            let request = serde_json::json!({
                "point": "context.section",
                "session_id": session_id,
                "mode": mode,
                "workspace": cwd,
            });
            match self
                .run_hook_traced(&backend, &hook, request, Some(session_id))
                .await
            {
                Ok(value) => {
                    self.record_result(&hook.plugin, true, None).await;
                    let text = value
                        .get("section")
                        .or_else(|| value.get("text"))
                        .or_else(|| value.get("content"))
                        .and_then(Value::as_str);
                    if let Some(text) = text.map(str::trim).filter(|text| !text.is_empty()) {
                        sections.push(format!("{}: {text}", hook.plugin));
                    }
                }
                Err(err) => {
                    let message = redact(&format!("{err:#}"));
                    crate::log_error!(
                        "eixd: plugin {} hook context.section failed: {message}",
                        hook.plugin
                    );
                    self.record_result(&hook.plugin, false, Some(&message))
                        .await;
                }
            }
        }
        sections
    }

    /// Run `tool.before` hooks. Returns a denial reason when a hook vetoes the
    /// call. Hooks can never approve a tool that normal policy asks about.
    pub async fn run_tool_before(
        &self,
        session_id: &str,
        turn_id: &str,
        tool: &str,
        arguments: &Value,
        cwd: &Path,
    ) -> Option<String> {
        if !self.has_hooks.load(Ordering::Relaxed) {
            return None;
        }
        let hooks = self.hook_refs("tool.before").await;
        for hook in hooks {
            let Some(backend) = self.hook_backend(&hook).await else {
                continue;
            };
            let request = serde_json::json!({
                "point": "tool.before",
                "session_id": session_id,
                "turn_id": turn_id,
                "tool": tool,
                "arguments": arguments,
                "workspace": cwd,
                "cwd": cwd,
            });
            match self
                .run_hook_traced(&backend, &hook, request, Some(session_id))
                .await
            {
                Ok(value) => {
                    self.record_result(&hook.plugin, true, None).await;
                    let deny = value.get("action").and_then(Value::as_str) == Some("deny")
                        || value.get("decision").and_then(Value::as_str) == Some("deny")
                        || value.get("deny").and_then(Value::as_bool) == Some(true)
                        || value.get("allow").and_then(Value::as_bool) == Some(false);
                    if deny {
                        let reason = value
                            .get("reason")
                            .and_then(Value::as_str)
                            .filter(|reason| !reason.trim().is_empty())
                            .unwrap_or("denied by plugin hook");
                        return Some(eix_core::truncate_ellipsis(reason, 4096));
                    }
                }
                Err(err) => {
                    let message = redact(&format!("{err:#}"));
                    crate::log_error!(
                        "eixd: plugin {} hook tool.before failed: {message}",
                        hook.plugin
                    );
                    self.record_result(&hook.plugin, false, Some(&message))
                        .await;
                    if hook.on_error == "deny" {
                        return Some(format!("plugin {} hook failed", hook.plugin));
                    }
                }
            }
        }
        None
    }

    /// Run `tool.after` hooks. The last non-empty `output` replacement wins.
    #[allow(clippy::too_many_arguments)]
    pub async fn run_tool_after(
        &self,
        session_id: &str,
        turn_id: &str,
        tool: &str,
        ok: bool,
        denied: bool,
        output: &str,
        cwd: &Path,
    ) -> Option<String> {
        if !self.has_hooks.load(Ordering::Relaxed) {
            return None;
        }
        let hooks = self.hook_refs("tool.after").await;
        let mut current = output.to_string();
        let mut replaced = false;
        for hook in hooks {
            let Some(backend) = self.hook_backend(&hook).await else {
                continue;
            };
            let request = serde_json::json!({
                "point": "tool.after",
                "session_id": session_id,
                "turn_id": turn_id,
                "tool": tool,
                "ok": ok,
                "denied": denied,
                "output": current,
                "workspace": cwd,
                "cwd": cwd,
            });
            match self
                .run_hook_traced(&backend, &hook, request, Some(session_id))
                .await
            {
                Ok(value) => {
                    self.record_result(&hook.plugin, true, None).await;
                    if let Some(output) = value.get("output").and_then(Value::as_str) {
                        current = eix_core::truncate_ellipsis(output, MAX_PLUGIN_OUTPUT);
                        replaced = true;
                    }
                }
                Err(err) => {
                    let message = redact(&format!("{err:#}"));
                    crate::log_error!(
                        "eixd: plugin {} hook tool.after failed: {message}",
                        hook.plugin
                    );
                    self.record_result(&hook.plugin, false, Some(&message))
                        .await;
                }
            }
        }
        replaced.then_some(current)
    }

    /// Run `prompt.build` hooks sequentially. Each hook may return `prompt`;
    /// the value is size-checked before the next hook sees it.
    pub async fn run_prompt_build(&self, session_id: &str, prompt: &str) -> String {
        if !self.has_hooks.load(Ordering::Relaxed) {
            return prompt.to_string();
        }
        let mut current = prompt.to_string();
        for hook in self.hook_refs("prompt.build").await {
            let Some(backend) = self.hook_backend(&hook).await else {
                continue;
            };
            let request = serde_json::json!({
                "point": "prompt.build",
                "session_id": session_id,
                "prompt": current,
            });
            match self
                .run_hook_traced(&backend, &hook, request, Some(session_id))
                .await
            {
                Ok(value) => {
                    self.record_result(&hook.plugin, true, None).await;
                    if let Some(prompt) = value.get("prompt").and_then(Value::as_str) {
                        if prompt.trim().is_empty() {
                            continue;
                        }
                        if prompt.len() > MAX_COMMAND_PROMPT {
                            crate::log_info!(
                                "eixd: plugin {} hook prompt.build returned an oversized prompt",
                                hook.plugin
                            );
                            continue;
                        }
                        current = prompt.to_string();
                    }
                }
                Err(err) => {
                    let message = redact(&format!("{err:#}"));
                    crate::log_error!(
                        "eixd: plugin {} hook prompt.build failed: {message}",
                        hook.plugin
                    );
                    self.record_result(&hook.plugin, false, Some(&message))
                        .await;
                }
            }
        }
        current
    }

    /// Run `compact.before` hooks. A denial keeps the history intact: the
    /// caller skips this compaction and lets the ledger trim instead.
    pub async fn run_compact_before(
        &self,
        session_id: &str,
        turn_id: &str,
        from_seq: u64,
        to_seq: u64,
        messages: usize,
        tokens: usize,
    ) -> Option<String> {
        if !self.has_hooks.load(Ordering::Relaxed) {
            return None;
        }
        for hook in self.hook_refs("compact.before").await {
            let Some(backend) = self.hook_backend(&hook).await else {
                continue;
            };
            let request = serde_json::json!({
                "point": "compact.before",
                "session_id": session_id,
                "turn_id": turn_id,
                "from_seq": from_seq,
                "to_seq": to_seq,
                "messages": messages,
                "tokens": tokens,
            });
            match self
                .run_hook_traced(&backend, &hook, request, Some(session_id))
                .await
            {
                Ok(value) => {
                    self.record_result(&hook.plugin, true, None).await;
                    if let Some(reason) = hook_denial(&value) {
                        return Some(eix_core::truncate_ellipsis(&reason, 4096));
                    }
                }
                Err(err) => {
                    let message = redact(&format!("{err:#}"));
                    crate::log_error!(
                        "eixd: plugin {} hook compact.before failed: {message}",
                        hook.plugin
                    );
                    self.record_result(&hook.plugin, false, Some(&message))
                        .await;
                    if hook.on_error == "deny" {
                        return Some(format!("plugin {} hook failed", hook.plugin));
                    }
                }
            }
        }
        None
    }

    /// Run `compact.after` hooks. The last non-empty `summary` replacement
    /// wins, so a plugin can pin decisions the default prompt dropped.
    pub async fn run_compact_after(
        &self,
        session_id: &str,
        turn_id: &str,
        summary: &str,
    ) -> String {
        if !self.has_hooks.load(Ordering::Relaxed) {
            return summary.to_string();
        }
        let mut current = summary.to_string();
        for hook in self.hook_refs("compact.after").await {
            let Some(backend) = self.hook_backend(&hook).await else {
                continue;
            };
            let request = serde_json::json!({
                "point": "compact.after",
                "session_id": session_id,
                "turn_id": turn_id,
                "summary": current,
            });
            match self
                .run_hook_traced(&backend, &hook, request, Some(session_id))
                .await
            {
                Ok(value) => {
                    self.record_result(&hook.plugin, true, None).await;
                    if let Some(replacement) = value.get("summary").and_then(Value::as_str) {
                        if !replacement.trim().is_empty() {
                            current = eix_core::truncate_ellipsis(replacement, MAX_PLUGIN_OUTPUT);
                        }
                    }
                }
                Err(err) => {
                    let message = redact(&format!("{err:#}"));
                    crate::log_error!(
                        "eixd: plugin {} hook compact.after failed: {message}",
                        hook.plugin
                    );
                    self.record_result(&hook.plugin, false, Some(&message))
                        .await;
                }
            }
        }
        current
    }

    /// Run `session.start` hooks. Notification only: a plugin cannot veto a
    /// session, but it can seed memory or log the workspace it was opened in.
    pub async fn run_session_start(&self, session: &eix_core::Session) {
        if !self.has_hooks.load(Ordering::Relaxed) {
            return;
        }
        for hook in self.hook_refs("session.start").await {
            let Some(backend) = self.hook_backend(&hook).await else {
                continue;
            };
            let request = serde_json::json!({
                "point": "session.start",
                "session_id": session.id,
                "workspace": session.cwd,
                "cwd": session.cwd,
                "mode": session.mode.as_str(),
            });
            match self
                .run_hook_traced(&backend, &hook, request, Some(&session.id))
                .await
            {
                Ok(_) => self.record_result(&hook.plugin, true, None).await,
                Err(err) => {
                    let message = redact(&format!("{err:#}"));
                    crate::log_error!(
                        "eixd: plugin {} hook session.start failed: {message}",
                        hook.plugin
                    );
                    self.record_result(&hook.plugin, false, Some(&message))
                        .await;
                }
            }
        }
    }

    /// Run `turn.stop` hooks before a turn is allowed to finish. A hook that
    /// returns `{"block": true, "reason": "..."}` keeps the turn alive: the
    /// daemon feeds the reason back to the model and samples again. This is
    /// for team policies such as "tests must pass before you stop".
    pub async fn run_turn_stop(
        &self,
        session_id: &str,
        turn_id: &str,
        message: &str,
        cwd: &Path,
    ) -> Option<String> {
        if !self.has_hooks.load(Ordering::Relaxed) {
            return None;
        }
        for hook in self.hook_refs("turn.stop").await {
            let Some(backend) = self.hook_backend(&hook).await else {
                continue;
            };
            let request = serde_json::json!({
                "point": "turn.stop",
                "session_id": session_id,
                "turn_id": turn_id,
                "message": message,
                "workspace": cwd,
                "cwd": cwd,
            });
            match self
                .run_hook_traced(&backend, &hook, request, Some(session_id))
                .await
            {
                Ok(value) => {
                    self.record_result(&hook.plugin, true, None).await;
                    if let Some(reason) = turn_stop_reason(&value) {
                        return Some(eix_core::truncate_ellipsis(&reason, 4096));
                    }
                }
                Err(err) => {
                    let message = redact(&format!("{err:#}"));
                    crate::log_error!(
                        "eixd: plugin {} hook turn.stop failed: {message}",
                        hook.plugin
                    );
                    self.record_result(&hook.plugin, false, Some(&message))
                        .await;
                    if hook.on_error == "deny" {
                        return Some(format!("plugin {} hook failed", hook.plugin));
                    }
                }
            }
        }
        None
    }

    /// Fire-and-forget `turn.end` notification. Turn completion must not wait
    /// on plugin bookkeeping.
    pub fn run_turn_end(
        self: &Arc<Self>,
        session_id: &str,
        turn_id: &str,
        ok: bool,
        error: Option<String>,
    ) {
        if !self.has_hooks.load(Ordering::Relaxed) {
            return;
        }
        let manager = Arc::clone(self);
        let session_id = session_id.to_string();
        let turn_id = turn_id.to_string();
        tokio::spawn(async move {
            for hook in manager.hook_refs("turn.end").await {
                let Some(backend) = manager.hook_backend(&hook).await else {
                    continue;
                };
                let request = serde_json::json!({
                    "point": "turn.end",
                    "session_id": session_id,
                    "turn_id": turn_id,
                    "ok": ok,
                    "error": error,
                });
                match manager
                    .run_hook_traced(&backend, &hook, request, Some(session_id.as_str()))
                    .await
                {
                    Ok(_) => manager.record_result(&hook.plugin, true, None).await,
                    Err(err) => {
                        let message = redact(&format!("{err:#}"));
                        crate::log_error!(
                            "eixd: plugin {} hook turn.end failed: {message}",
                            hook.plugin
                        );
                        manager
                            .record_result(&hook.plugin, false, Some(&message))
                            .await;
                    }
                }
            }
        });
    }

    /// Run one hook while keeping the UI informed. A live notification lets
    /// the TUI reveal a slow hook after a delay; only failures and hooks that
    /// actually returned output become persistent transcript events.
    async fn run_hook_traced(
        &self,
        backend: &Arc<dyn ExtensionBackend>,
        hook: &HookRef,
        request: Value,
        session_id: Option<&str>,
    ) -> Result<Value> {
        let hook_id = format!("hook-{}", HOOK_RUN_SEQ.fetch_add(1, Ordering::Relaxed));
        if let Some(session_id) = session_id {
            let _ = self.bus.send(eix_core::Notification::new(
                "hook.started",
                serde_json::json!({
                    "session_id": session_id,
                    "hook_id": hook_id,
                    "plugin": hook.plugin,
                    "point": hook.point,
                }),
            ));
        }
        let started = Instant::now();
        let result = call_hook(backend, hook, request).await;
        let duration_ms = started.elapsed().as_millis() as u64;
        let (ok, output, error) = match &result {
            Ok(value) => (true, hook_result_output(value), None),
            Err(err) => (false, None, Some(redact(&format!("{err:#}")))),
        };
        if let Some(session_id) = session_id {
            if !ok || output.is_some() {
                let payload = serde_json::json!({
                    "hook_id": hook_id,
                    "plugin": hook.plugin,
                    "point": hook.point,
                    "ok": ok,
                    "output": output,
                    "error": error,
                    "duration_ms": duration_ms,
                });
                match self
                    .store
                    .append_event_async(session_id, eix_core::EventKind::HookRun, payload)
                    .await
                {
                    Ok(event) => {
                        let _ = self
                            .bus
                            .send(eix_core::Notification::new("session.event", event));
                    }
                    Err(err) => crate::log_error!(
                        "eixd: cannot record hook {} at {session_id}: {}",
                        hook.point,
                        redact(&format!("{err:#}"))
                    ),
                }
            }
            let _ = self.bus.send(eix_core::Notification::new(
                "hook.finished",
                serde_json::json!({
                    "session_id": session_id,
                    "hook_id": hook_id,
                    "plugin": hook.plugin,
                    "point": hook.point,
                    "ok": ok,
                    "output": output,
                    "error": error,
                    "duration_ms": duration_ms,
                }),
            ));
        }
        result
    }

    async fn hook_refs(&self, point: &str) -> Vec<HookRef> {
        let mut hooks: Vec<_> = self
            .hooks
            .lock()
            .await
            .iter()
            .filter(|hook| hook.point == point)
            .cloned()
            .collect();
        hooks.sort_by(|left, right| {
            left.priority
                .cmp(&right.priority)
                .then_with(|| left.plugin.cmp(&right.plugin))
        });
        hooks
    }

    async fn hook_backend(&self, hook: &HookRef) -> Option<Arc<dyn ExtensionBackend>> {
        let backend = self.backends.lock().await.get(&hook.plugin).cloned()?;
        (!backend.is_closed()).then_some(backend)
    }

    pub async fn call(
        &self,
        exposed: &str,
        args: &Value,
        session_id: &str,
        cwd: &Path,
        max_output_bytes: usize,
    ) -> ToolOutcome {
        let started = Instant::now();
        let Some(tool) = self
            .tools
            .lock()
            .await
            .iter()
            .find(|tool| tool.exposed == exposed)
            .cloned()
        else {
            return ToolOutcome {
                ok: false,
                output: format!("unknown plugin tool {exposed:?}"),
                duration_ms: started.elapsed().as_millis() as u64,
            };
        };
        let Some(backend) = self.backends.lock().await.get(&tool.plugin).cloned() else {
            return ToolOutcome {
                ok: false,
                output: format!("plugin {} is not running", tool.plugin),
                duration_ms: started.elapsed().as_millis() as u64,
            };
        };
        let params = PluginToolCallParams {
            tool: tool.tool,
            arguments: args.clone(),
            session_id: Some(session_id.to_string()),
            workspace: Some(cwd.to_path_buf()),
            cwd: Some(cwd.to_path_buf()),
        };
        let result = backend
            .request(
                "tools/call",
                serde_json::to_value(params).unwrap_or(Value::Null),
            )
            .await;
        let duration_ms = started.elapsed().as_millis() as u64;
        match result {
            Ok(value) => match serde_json::from_value::<PluginToolCallResult>(value) {
                Ok(result) => {
                    self.record_result(&tool.plugin, true, None).await;
                    ToolOutcome {
                        ok: result.ok && !result.is_error,
                        output: eix_core::truncate_ellipsis(
                            &result.to_text(),
                            max_output_bytes.min(MAX_PLUGIN_OUTPUT),
                        ),
                        duration_ms,
                    }
                }
                Err(err) => {
                    let message = format!(
                        "plugin {} returned an invalid tool result: {err}",
                        tool.plugin
                    );
                    self.record_result(&tool.plugin, false, Some(&message))
                        .await;
                    ToolOutcome {
                        ok: false,
                        output: message,
                        duration_ms,
                    }
                }
            },
            Err(err) => {
                let message = redact(&format!("plugin {} failed: {err:#}", tool.plugin));
                self.record_result(&tool.plugin, false, Some(&message))
                    .await;
                // A per-call timeout cancels the request but leaves the
                // plugin running; only a closed backend removes it.
                if let Some(reason) = backend.exit_reason().await {
                    self.drop_backend(&tool.plugin, &backend, Some(reason))
                        .await;
                }
                ToolOutcome {
                    ok: false,
                    output: message,
                    duration_ms,
                }
            }
        }
    }

    pub async fn restart(&self, name: &str, config: &Config) -> Result<()> {
        let flat = flatten_plugin_groups(&config.plugins).map_err(|err| anyhow::anyhow!(err))?;
        let Some(plugin) = flat.get(name) else {
            // Same wording as `start`: a group is configured but has nothing to
            // restart, and "unknown" would send the reader looking for a typo.
            if config.plugins.get(name).is_some_and(PluginConfig::is_group) {
                bail!("plugin {name:?} is a group; restart one of its children");
            }
            bail!("unknown plugin {name:?}");
        };
        // Whoever injects `name` cannot outlive it, so it goes down with it and
        // comes back with it: leaving dependents running against a provider
        // that is momentarily gone is exactly the state the ordering avoids.
        let dependents: Vec<String> = self
            .dependents_of(name)
            .await
            .into_iter()
            .filter(|dependent| flat.get(dependent).is_some_and(|plugin| plugin.enabled))
            .collect();
        self.withdraw(name, PluginState::Stopped).await;
        self.lifecycle.lock().await.remove(name);
        self.statuses.lock().await.remove(name);
        if !plugin.enabled {
            self.set_disabled(name, plugin).await;
            return Ok(());
        }
        let spec = match resolve_spec(name, plugin, &config.load_cwd, &self.data_dir) {
            Ok(spec) => spec,
            Err(err) => {
                self.mark_failed(name, plugin, &err).await;
                return Err(anyhow::anyhow!(redact(&format!("{err:#}"))));
            }
        };
        self.specs
            .lock()
            .await
            .insert(name.to_string(), spec.clone());
        self.entries.lock().await.insert(
            plugin.entry_id(name).to_string(),
            entry_record(name, plugin),
        );
        for conflict in self.rebind().await {
            self.logs.push("<plugins>", "error", &conflict);
        }
        let spec = self.specs.lock().await.get(name).cloned().unwrap_or(spec);
        if let Some(reason) = spec.unresolved.first() {
            bail!("plugin {name:?} {reason}");
        }
        self.lifecycle
            .lock()
            .await
            .insert(name.to_string(), Lifecycle::default());
        for dependency in &spec.inject {
            let running = {
                let backends = self.backends.lock().await;
                backends.contains_key(dependency)
                    || self
                        .statuses
                        .lock()
                        .await
                        .get(dependency)
                        .is_some_and(|status| status.state == PluginState::Ready)
            };
            if !running {
                bail!(
                    "plugin {name:?} needs {dependency:?}, which is not running; \
                     start it first or enable it in the config"
                );
            }
        }
        if let Err(err) = self.start_one(&spec).await {
            self.insert_unresolved_status(name, plugin).await;
            self.mark_failed(name, plugin, &err).await;
            return Err(anyhow::anyhow!(redact(&format!("{err:#}"))));
        }
        self.logs.push(name, "info", "restarted on request");
        if !dependents.is_empty() {
            // `name` itself is already back; only the dependents it took down
            // need a start, and they go through the same ordering so a chain
            // of them comes back provider-first.
            let restart: BTreeSet<String> = dependents.into_iter().collect();
            // `flat`, not `config.plugins`: the dependents may be inside a
            // group, and it is the group that decides whether they are enabled.
            self.start_in_dependency_order(&flat, restart).await;
        }
        Ok(())
    }

    /// Fire-and-forget event delivery. A slow or crashed plugin must never
    /// block the daemon's turn loop or event bus.
    pub fn publish(&self, method: &str, params: &Value) {
        if !self.has_event_subscribers.load(Ordering::Relaxed) {
            return;
        }
        let _ = self.event_tx.try_send(PluginEvent {
            method: method.to_string(),
            params: params.clone(),
        });
    }

    pub async fn shutdown(&self) {
        self.shutting_down.store(true, Ordering::Relaxed);
        self.has_event_subscribers.store(false, Ordering::Relaxed);
        self.has_hooks.store(false, Ordering::Relaxed);
        self.lifecycle.lock().await.clear();
        self.stop_all().await;
        self.subscriptions.lock().await.clear();
        self.tools.lock().await.clear();
        self.commands.lock().await.clear();
        self.hooks.lock().await.clear();
        self.ui.lock().await.clear();
        self.rpc_methods.lock().await.clear();
        let mut statuses = self.statuses.lock().await;
        for status in statuses.values_mut() {
            status.state = PluginState::Stopped;
            status.tools = 0;
            status.commands = 0;
            status.hooks = 0;
            status.ui = 0;
            status.rpc = 0;
            status.events.clear();
        }
    }
}

fn resolve_spec(
    name: &str,
    plugin: &PluginConfig,
    cwd: &Path,
    data_dir: &Path,
) -> Result<PluginSpec> {
    if !valid_plugin_name(name) {
        bail!("invalid plugin name {name:?}");
    }
    let cwd = if cwd.as_os_str().is_empty() {
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
    } else {
        cwd.to_path_buf()
    };
    let manifest = plugin
        .manifest
        .as_ref()
        .map(|path| {
            let path = if path.is_absolute() {
                path.clone()
            } else {
                cwd.join(path)
            };
            PluginManifest::load(&path).map(|manifest| (path, manifest))
        })
        .transpose()?;
    if let Some((path, manifest)) = &manifest {
        if manifest.name != name {
            bail!(
                "plugin {name} manifest {} declares name {:?}",
                path.display(),
                manifest.name
            );
        }
        // Packages that declare `[package]` are verified even without
        // `require_signature`; the option only changes whether an unsigned
        // package is accepted.
        if plugin.require_signature || manifest.package.is_some() {
            let trust_path = eix_core::config::config_dir().join("plugin-trust.toml");
            let trust = eix_core::PluginTrustStore::load(&trust_path)
                .with_context(|| format!("cannot read {}", trust_path.display()))?;
            let directory = path.parent().unwrap_or(&cwd);
            eix_core::verify_plugin(directory, manifest, &trust, !plugin.require_signature)
                .with_context(|| format!("plugin {name} failed signature verification"))?;
        }
        // `components.ui` is a packaging declaration. Text surfaces arrive
        // through `initialize.ui` and `host.ui.*`; the child process itself
        // still runs as a server component with the `ui` capability.
        if manifest.components.ui.is_some()
            && manifest.components.server.is_none()
            && manifest.components.dylib.is_none()
        {
            crate::log_info!(
                "eixd: plugin {name}: components.ui is declared but only server components start in this build"
            );
        }
    }
    let settings_schema = manifest
        .as_ref()
        .map(|(path, manifest)| load_settings_schema(path, manifest))
        .transpose()?
        .flatten();

    // A native library can come from the config key or the manifest. An
    // explicit `library` wins, but declaring both a dylib and a process is a
    // configuration error rather than a silent choice.
    let library = match &plugin.library {
        Some(path) => Some(if path.is_absolute() {
            path.clone()
        } else {
            cwd.join(path)
        }),
        None => manifest
            .as_ref()
            .and_then(|(path, manifest)| manifest.dylib_path(path.parent().unwrap_or(&cwd))),
    };
    let process_command = if !plugin.command.trim().is_empty() {
        Some((plugin.command.clone(), plugin.args.clone()))
    } else {
        manifest
            .as_ref()
            .and_then(|(path, manifest)| manifest.server_command(path.parent().unwrap_or(&cwd)))
    };
    if library.is_some() && process_command.is_some() {
        bail!("plugin {name} declares both a dylib library and a process command");
    }
    if library.is_none() && process_command.is_none() && manifest.is_none() {
        bail!("plugin {name} needs `command`, `library` or `manifest`");
    }
    let (command, args, has_server) = if let Some(library) = &library {
        (library.display().to_string(), Vec::new(), true)
    } else if let Some((command, args)) = process_command {
        let has_server = !command.trim().is_empty();
        (command, args, has_server)
    } else {
        (String::new(), Vec::new(), false)
    };

    let requested = manifest
        .as_ref()
        .map(|(_, manifest)| manifest.capabilities.clone())
        .unwrap_or_default();
    let mut capabilities = if plugin.capabilities.is_empty() {
        if requested.is_empty() {
            DEFAULT_CAPABILITIES.to_vec()
        } else {
            requested.clone()
        }
    } else {
        plugin.capabilities.clone()
    };
    if manifest.is_some() {
        let before = capabilities.len();
        capabilities.retain(|capability| requested.contains(capability));
        if capabilities.len() < before {
            crate::log_warn!(
                "eixd: plugin {name}: ignored capabilities not requested by the manifest"
            );
        }
    }
    capabilities.sort();
    capabilities.dedup();

    // The manifest is the only source: a dependency is a property of the
    // package, not of one machine's config. What it declares are *keys*; which
    // plugin owns one is decided later, per realm, by `bind_keys`.
    let inject_keys = manifest
        .as_ref()
        .map(|(_, manifest)| manifest.inject.clone())
        .unwrap_or_default();
    let provides = manifest
        .as_ref()
        .map(|(_, manifest)| manifest.provides.clone())
        .unwrap_or_default();
    // `isolate = true` tags the realm with the entry id, so the realm travels
    // with the entry when it is renamed.
    let realm = plugin.isolate.realm(plugin.entry_id(name));

    let declarative_commands = manifest
        .as_ref()
        .map(|(_, manifest)| manifest.contributes.commands.clone())
        .unwrap_or_default();
    let version = manifest
        .as_ref()
        .map(|(_, manifest)| manifest.version.clone())
        .unwrap_or_default();
    let description = manifest
        .as_ref()
        .map(|(_, manifest)| manifest.description.clone())
        .unwrap_or_default();

    let plugin_cwd = plugin
        .cwd
        .as_ref()
        .map(|path| {
            if path.is_absolute() {
                path.clone()
            } else {
                cwd.join(path)
            }
        })
        .unwrap_or_else(|| cwd.clone());

    Ok(PluginSpec {
        name: name.to_string(),
        version,
        description,
        command,
        args,
        library,
        env: plugin.env.clone(),
        cwd: plugin_cwd,
        data_dir: data_dir.join("plugins").join(name),
        timeout: Duration::from_secs(plugin.timeout_secs.max(1)),
        capabilities,
        allowed_tools: plugin.allowed_tools.clone(),
        denied_tools: plugin.denied_tools.clone(),
        settings: plugin.settings.clone(),
        settings_schema,
        sandbox: plugin.sandbox,
        network_allow: plugin.network_allow.clone(),
        secrets: plugin.secrets.clone(),
        // `rebind` adds the owner of each declared key once the realms are
        // known: allowing the key itself would allow nothing, and allowing a
        // name before resolution would pin the wrong provider.
        rpc_allow: plugin.rpc_allow.clone(),
        rpc_allow_declared: plugin.rpc_allow.clone(),
        // Owners are not known until the realms are: `rebind` fills this from
        // `inject_keys`, so nothing here may guess that a key equals a name.
        inject: Vec::new(),
        inject_keys,
        unresolved: Vec::new(),
        realm,
        provides,
        intercept: Arc::new(std::sync::RwLock::new(plugin.intercept.clone())),
        has_server,
        declarative_commands,
    })
}

/// Load and validate the JSON Schema referenced by the manifest. The file must
/// stay inside the package directory; a plugin cannot point at arbitrary host
/// files.
fn load_settings_schema(manifest_path: &Path, manifest: &PluginManifest) -> Result<Option<Value>> {
    let Some(relative) = &manifest.settings else {
        return Ok(None);
    };
    let base = manifest_path.parent().unwrap_or(Path::new("."));
    let base = base
        .canonicalize()
        .with_context(|| format!("cannot resolve {}", base.display()))?;
    let path = if relative.is_absolute() {
        relative.clone()
    } else {
        base.join(relative)
    };
    let path = path
        .canonicalize()
        .with_context(|| format!("cannot resolve settings schema {}", path.display()))?;
    if !path.starts_with(&base) {
        bail!(
            "settings schema {} is outside the plugin directory",
            path.display()
        );
    }
    let meta = std::fs::metadata(&path)
        .with_context(|| format!("cannot stat settings schema {}", path.display()))?;
    if meta.len() as usize > MAX_SETTINGS_SCHEMA {
        bail!("settings schema exceeds {MAX_SETTINGS_SCHEMA} bytes");
    }
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("cannot read settings schema {}", path.display()))?;
    let schema: Value = serde_json::from_str(&text)
        .with_context(|| format!("invalid settings schema {}", path.display()))?;
    if !schema.is_object() {
        bail!("settings schema {} must be a JSON object", path.display());
    }
    if schema.get("type").and_then(Value::as_str) != Some("object") {
        bail!(
            "settings schema {} must declare \"type\": \"object\"",
            path.display()
        );
    }
    Ok(Some(schema))
}

fn validate_tools(spec: &PluginSpec, tools: &[PluginTool]) -> Result<Vec<ToolRef>> {
    let mut out = Vec::new();
    for tool in tools {
        validate_tool(tool)?;
        if !spec.allows_tool(&tool.name) {
            continue;
        }
        out.push(ToolRef {
            exposed: format!("{PLUGIN_TOOL_PREFIX}{}__{}", spec.name, tool.name),
            plugin: spec.name.clone(),
            tool: tool.name.clone(),
            description: tool.description.clone(),
            schema: tool.input_schema.clone(),
        });
    }
    Ok(out)
}

fn validate_tool(tool: &PluginTool) -> Result<()> {
    if !valid_tool_name(&tool.name) {
        bail!(
            "invalid tool name {:?}: use letters, digits, '.', '_' or '-', without '__'",
            tool.name
        );
    }
    if tool.description.len() > MAX_TOOL_DESCRIPTION {
        bail!("tool {:?} description is too long", tool.name);
    }
    if !tool.input_schema.is_object() {
        bail!("tool {:?} input_schema must be a JSON object", tool.name);
    }
    Ok(())
}

fn validate_commands(spec: &PluginSpec, commands: &[PluginCommand]) -> Result<Vec<CommandRef>> {
    let mut out = Vec::new();
    for command in commands {
        validate_command_name(&command.name)?;
        let prompt = command
            .prompt
            .as_deref()
            .filter(|prompt| !prompt.trim().is_empty());
        let action = command
            .action
            .as_deref()
            .map(str::trim)
            .filter(|action| !action.is_empty());
        if prompt.is_some() == action.is_some() {
            bail!(
                "plugin {} command {:?} needs exactly one of `prompt` or `action`",
                spec.name,
                command.name
            );
        }
        if let Some(action) = action {
            validate_rpc_name(action)?;
            if !spec.has_server {
                bail!(
                    "plugin {} command {:?} uses an action but has no server",
                    spec.name,
                    command.name
                );
            }
        }
        let prompt = prompt.unwrap_or_default();
        if prompt.len() > MAX_COMMAND_PROMPT {
            bail!(
                "plugin {} command {:?} prompt is too long",
                spec.name,
                command.name
            );
        }
        out.push(CommandRef {
            plugin: spec.name.clone(),
            exposed: format!("{PLUGIN_COMMAND_PREFIX}{}/{}", spec.name, command.name),
            args: command.args.clone(),
            description: command.description.clone(),
            prompt: prompt.to_string(),
            action: action.map(str::to_string),
        });
    }
    Ok(out)
}

fn validate_command_name(name: &str) -> Result<()> {
    if !valid_tool_name(name) {
        bail!(
            "invalid command name {:?}: use letters, digits, '.', '_' or '-', without '__'",
            name
        );
    }
    Ok(())
}

fn validate_rpc_name(name: &str) -> Result<()> {
    if !valid_tool_name(name) {
        bail!(
            "invalid RPC method name {:?}: use letters, digits, '.', '_' or '-', without '__'",
            name
        );
    }
    Ok(())
}

fn validate_hooks(spec: &PluginSpec, hooks: &[PluginHook]) -> Result<Vec<HookRef>> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for hook in hooks {
        if !valid_hook_point(&hook.point) {
            bail!(
                "plugin {} hook {:?} is not a supported hook point",
                spec.name,
                hook.point
            );
        }
        if !seen.insert(hook.point.clone()) {
            bail!(
                "plugin {} registers hook {:?} more than once",
                spec.name,
                hook.point
            );
        }
        let on_error = hook.on_error.trim();
        let on_error = if on_error.is_empty() {
            "allow"
        } else {
            on_error
        };
        if !matches!(on_error, "allow" | "deny" | "ignore") {
            bail!(
                "plugin {} hook {:?} on_error must be allow, deny or ignore",
                spec.name,
                hook.point
            );
        }
        if hook.timeout_ms > 300_000 {
            bail!(
                "plugin {} hook {:?} timeout_ms must be <= 300000",
                spec.name,
                hook.point
            );
        }
        out.push(HookRef {
            plugin: spec.name.clone(),
            point: hook.point.clone(),
            priority: hook.priority,
            timeout: (hook.timeout_ms > 0).then(|| Duration::from_millis(hook.timeout_ms)),
            on_error: on_error.to_string(),
        });
    }
    Ok(out)
}

fn validate_ui(spec: &PluginSpec, ui: &[PluginUi]) -> Result<Vec<UiRef>> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for surface in ui {
        if !valid_ui_surface(&surface.surface) {
            bail!(
                "plugin {} UI surface {:?} is not supported",
                spec.name,
                surface.surface
            );
        }
        if surface.id.trim().is_empty() || surface.id.len() > 128 {
            bail!("plugin {} UI surface id must be 1..=128 bytes", spec.name);
        }
        if !seen.insert(surface.id.clone()) {
            bail!(
                "plugin {} declares UI surface {:?} more than once",
                spec.name,
                surface.id
            );
        }
        out.push(UiRef {
            plugin: spec.name.clone(),
            surface: surface.surface.clone(),
            id: surface.id.clone(),
            title: surface.title.clone(),
        });
    }
    Ok(out)
}

fn validate_rpc(spec: &PluginSpec, rpc: &[PluginRpc]) -> Result<BTreeSet<String>> {
    let mut out = BTreeSet::new();
    for method in rpc {
        validate_rpc_name(&method.name)?;
        if !out.insert(method.name.clone()) {
            bail!(
                "plugin {} declares RPC method {:?} more than once",
                spec.name,
                method.name
            );
        }
    }
    Ok(out)
}

fn validate_events(spec: &PluginSpec, events: &[String]) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for pattern in events {
        let pattern = pattern.trim();
        if pattern.is_empty() || pattern.len() > MAX_EVENT_PATTERN {
            bail!(
                "plugin {} event pattern must be 1..={} bytes",
                spec.name,
                MAX_EVENT_PATTERN
            );
        }
        if pattern.chars().any(char::is_whitespace) {
            bail!(
                "plugin {} event pattern {pattern:?} must not contain whitespace",
                spec.name
            );
        }
        if !pattern
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-' | '*' | '?' | '/'))
        {
            bail!(
                "plugin {} event pattern {pattern:?} contains unsupported characters",
                spec.name
            );
        }
        out.push(pattern.to_string());
    }
    out.sort();
    out.dedup();
    Ok(out)
}

/// The part of a successful hook result worth keeping in the transcript.
/// Empty/whitespace answers and empty objects/arrays are silent successes.
fn hook_result_output(value: &Value) -> Option<String> {
    let text = match value {
        Value::Null => return None,
        Value::String(text) => {
            let text = text.trim();
            if text.is_empty() {
                return None;
            }
            text.to_string()
        }
        Value::Array(items) if items.is_empty() => return None,
        Value::Object(map) if map.is_empty() => return None,
        other => serde_json::to_string(other).ok()?,
    };
    let text = text.trim();
    (!text.is_empty()).then(|| eix_core::truncate_ellipsis(text, MAX_HOOK_OUTPUT_CHARS))
}

/// Call one hook with its declared timeout. The plugin's own request timeout
/// still applies when the hook does not set one.
async fn call_hook(
    backend: &Arc<dyn ExtensionBackend>,
    hook: &HookRef,
    params: Value,
) -> Result<Value> {
    match hook.timeout {
        Some(timeout) => tokio::time::timeout(timeout, backend.request("hooks/run", params))
            .await
            .with_context(|| {
                format!(
                    "plugin {} hook {} timed out after {}ms",
                    hook.plugin,
                    hook.point,
                    timeout.as_millis()
                )
            })?,
        None => backend.request("hooks/run", params).await,
    }
}

fn backend_kind(spec: &PluginSpec) -> String {
    if spec.library.is_some() {
        "dylib".into()
    } else {
        "process".into()
    }
}

/// Topological order over the declared dependencies, providers first.
///
/// A cycle is a property of the declarations alone, which is what makes it
/// reportable at load time rather than as a refused `host.rpc.call` or a
/// stack-depth abort later. Ties break by name, so one config always starts in
/// one order.
///
/// An edge pointing outside `specs` counts as satisfied. Two callers rely on
/// that: the load path has already pulled aside anything whose dependency is
/// missing (and says so on its status row), and the teardown path orders a
/// subset of the graph, where edges leaving the subset are none of its
/// business.
fn dependency_order(specs: &BTreeMap<String, PluginSpec>) -> Result<Vec<String>, String> {
    let mut order: Vec<String> = Vec::with_capacity(specs.len());
    let mut done: BTreeSet<String> = BTreeSet::new();
    loop {
        let ready: Vec<String> = specs
            .iter()
            .filter(|(name, _)| !done.contains(*name))
            .filter(|(_, spec)| {
                spec.inject
                    .iter()
                    .all(|dep| !specs.contains_key(dep) || done.contains(dep))
            })
            .map(|(name, _)| name.clone())
            .collect();
        if ready.is_empty() {
            break;
        }
        for name in ready {
            done.insert(name.clone());
            order.push(name);
        }
    }
    if order.len() == specs.len() {
        return Ok(order);
    }
    let stuck: Vec<&str> = specs
        .keys()
        .filter(|name| !done.contains(*name))
        .map(String::as_str)
        .collect();
    Err(format!("plugin dependency cycle: {}", stuck.join(", ")))
}

/// Rewrite every spec's `inject` from declared *keys* to the plugin that owns
/// each key in the consumer's realm (§5.2.1).
///
/// A key resolves in the consumer's own realm first, then in the root realm.
/// Two plugins providing one key in one realm is ambiguous and rejected here:
/// the point of a realm is that a substitution stays decidable, and picking by
/// name would make which plugin runs depend on the alphabet.
///
/// The resolved owner is also appended to `rpc_allow`. A declared dependency
/// that cannot be called would order the start and still fail on the first
/// `host.rpc.call`, and with realms the owner is not knowable until now.
fn bind_keys(specs: &mut BTreeMap<String, PluginSpec>) -> Vec<String> {
    let mut owners: BTreeMap<String, BTreeMap<Option<String>, Vec<String>>> = BTreeMap::new();
    for spec in specs.values() {
        for key in spec.provided_keys() {
            owners
                .entry(key)
                .or_default()
                .entry(spec.realm.clone())
                .or_default()
                .push(spec.name.clone());
        }
    }

    let mut ambiguous: Vec<String> = Vec::new();
    for (key, by_realm) in &owners {
        for (realm, names) in by_realm {
            if names.len() < 2 {
                continue;
            }
            ambiguous.push(match realm {
                Some(realm) => format!("key {key:?} is provided by {names:?} in realm {realm:?}"),
                None => format!("key {key:?} is provided by {names:?}"),
            });
        }
    }

    for spec in specs.values_mut() {
        let realm = spec.realm.clone();
        let mut inject: Vec<String> = Vec::new();
        let mut unresolved: Vec<String> = Vec::new();
        let mut allow = spec.rpc_allow_declared.clone();
        for key in spec.inject_keys.clone() {
            let picked = owners.get(&key).and_then(|by_realm| match &realm {
                // In a realm: its own provider wins, root is the fallback.
                Some(realm) => by_realm
                    .get(&Some(realm.clone()))
                    .or_else(|| by_realm.get(&None)),
                // Root sees only root; a realm's provider is not a candidate.
                None => by_realm.get(&None),
            });
            let Some(found) = picked else {
                unresolved.push(format!("waiting on {key}: no plugin provides it"));
                continue;
            };
            // Ambiguity is not a binding choice to make here: picking one would
            // make which plugin runs depend on the alphabet.
            if found.len() > 1 {
                let mut names = found.clone();
                names.sort();
                unresolved.push(format!(
                    "waiting on {key}: provided by {} in one realm",
                    names.join(", ")
                ));
                continue;
            }
            for owner in found {
                // A plugin providing a key for itself needs neither an edge nor
                // an allowlist entry; injecting it would be a self-cycle.
                if owner == &spec.name {
                    continue;
                }
                if !inject.contains(owner) {
                    inject.push(owner.clone());
                }
                if !allow.contains(owner) {
                    allow.push(owner.clone());
                }
            }
        }
        spec.inject = inject;
        spec.unresolved = unresolved;
        spec.rpc_allow = allow;
    }
    ambiguous
}

/// Stable comparison key for "did this plugin's config change". Serializing
/// is cheap next to spawning a process and avoids deriving `PartialEq` on
/// every nested config type.
/// What one entry declared at the last load, keyed by its `id`.
#[derive(Clone, Debug)]
struct EntryRecord {
    /// Registry key the entry's rows live under. Differs from the id only while
    /// an entry is being renamed.
    name: String,
    /// Every field except `id`, `settings` and `intercept`. The first is the key
    /// itself; the other two have their own, less disruptive operation.
    material: String,
    settings: BTreeMap<String, Value>,
    /// Kept apart from `material` because §5.2.1 updates it in place: the
    /// metadata is read per call, so narrowing needs no new fiber.
    intercept: PluginIntercept,
}

/// Which operation the least disruptive reload can apply to one entry.
#[derive(Debug, PartialEq, Eq)]
enum EntryChange {
    /// Nothing the running fiber can observe.
    Nothing,
    /// Fields the running fiber can absorb without a restart.
    Reconfigure { settings: bool, intercept: bool },
    /// The entry point or an enforcement field changed: the fiber is rebuilt.
    Rebuild,
}

/// The reconciliation key is the entry's `id` (§5.2.1), so the record is filed
/// under the id and remembers the name its rows currently live under.
fn entry_record(name: &str, plugin: &PluginConfig) -> EntryRecord {
    let mut material = plugin.clone();
    // The id is the key, not a field of the thing it keys.
    material.id = None;
    material.settings.clear();
    material.intercept = PluginIntercept::default();
    EntryRecord {
        name: name.to_string(),
        material: serde_json::to_string(&material).unwrap_or_default(),
        settings: plugin.settings.clone(),
        intercept: plugin.intercept.clone(),
    }
}

fn entry_change(previous: &EntryRecord, next: &EntryRecord) -> EntryChange {
    if previous.material != next.material {
        return EntryChange::Rebuild;
    }
    let settings = previous.settings != next.settings;
    let intercept = previous.intercept != next.intercept;
    if settings || intercept {
        EntryChange::Reconfigure {
            settings,
            intercept,
        }
    } else {
        EntryChange::Nothing
    }
}

fn wildcard(pattern: &str, text: &str) -> bool {
    fn walk(pattern: &[u8], text: &[u8]) -> bool {
        match pattern.split_first() {
            None => text.is_empty(),
            Some((b'*', rest)) => {
                walk(rest, text) || (!text.is_empty() && walk(pattern, &text[1..]))
            }
            Some((b'?', rest)) => !text.is_empty() && walk(rest, &text[1..]),
            Some((byte, rest)) => text.first() == Some(byte) && walk(rest, &text[1..]),
        }
    }
    walk(pattern.as_bytes(), text.as_bytes())
}

/// Route one plugin-to-plugin call. The target must be running and must have
/// advertised the method; the caller's allowlist is checked by `HostContext`.
async fn route_rpc(
    request: &RpcCallRequest,
    backends: &Arc<Mutex<BTreeMap<String, Arc<dyn ExtensionBackend>>>>,
    methods: &Arc<Mutex<BTreeMap<String, BTreeSet<String>>>>,
) -> std::result::Result<Value, String> {
    let exported = methods
        .lock()
        .await
        .get(&request.target)
        .is_some_and(|methods| methods.contains(&request.method));
    if !exported {
        return Err(format!(
            "plugin {} does not export RPC method {:?}",
            request.target, request.method
        ));
    }
    let backend = backends
        .lock()
        .await
        .get(&request.target)
        .cloned()
        .ok_or_else(|| format!("plugin {} is not running", request.target))?;
    if backend.is_closed() {
        return Err(format!("plugin {} is not running", request.target));
    }
    backend
        .request(
            "rpc.call",
            serde_json::json!({
                "method": request.method,
                "arguments": request.params,
                "caller": request.from,
                "depth": request.depth,
            }),
        )
        .await
        .map_err(|err| redact(&format!("{err:#}")))
}

/// Parse a `turn.stop` hook response. A block may use `block`, `action` or
/// `decision` so plugins can share the `tool.before` vocabulary.
fn turn_stop_reason(value: &Value) -> Option<String> {
    let block = value.get("block").and_then(Value::as_bool) == Some(true)
        || value.get("action").and_then(Value::as_str) == Some("block")
        || value.get("decision").and_then(Value::as_str) == Some("block");
    block.then(|| {
        value
            .get("reason")
            .and_then(Value::as_str)
            .filter(|reason| !reason.trim().is_empty())
            .unwrap_or("a turn.stop hook blocked the turn")
            .to_string()
    })
}

/// Shared denial vocabulary for hooks that can veto an action. Accepts the
/// same keys `tool.before` uses so one plugin can gate tools and compaction.
fn hook_denial(value: &Value) -> Option<String> {
    let deny = value.get("action").and_then(Value::as_str) == Some("deny")
        || value.get("decision").and_then(Value::as_str) == Some("deny")
        || value.get("deny").and_then(Value::as_bool) == Some(true)
        || value.get("allow").and_then(Value::as_bool) == Some(false);
    deny.then(|| {
        value
            .get("reason")
            .and_then(Value::as_str)
            .filter(|reason| !reason.trim().is_empty())
            .unwrap_or("denied by plugin hook")
            .to_string()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn spec(name: &str) -> PluginSpec {
        PluginSpec {
            name: name.to_string(),
            version: "1.0.0".into(),
            description: String::new(),
            command: String::new(),
            args: Vec::new(),
            library: None,
            env: BTreeMap::new(),
            cwd: PathBuf::from("/tmp"),
            data_dir: PathBuf::from("/tmp/plugins").join(name),
            timeout: Duration::from_secs(1),
            capabilities: vec![
                PluginCapability::Tools,
                PluginCapability::Commands,
                PluginCapability::Events,
            ],
            allowed_tools: Vec::new(),
            denied_tools: Vec::new(),
            settings: BTreeMap::new(),
            settings_schema: None,
            sandbox: false,
            network_allow: Vec::new(),
            secrets: Vec::new(),
            rpc_allow: Vec::new(),
            inject: Vec::new(),
            inject_keys: Vec::new(),
            unresolved: Vec::new(),
            provides: Vec::new(),
            realm: None,
            rpc_allow_declared: Vec::new(),
            intercept: Arc::new(std::sync::RwLock::new(PluginIntercept::default())),
            has_server: false,
            declarative_commands: Vec::new(),
        }
    }

    #[test]
    fn turn_stop_blocks_on_any_decision_spelling() {
        assert_eq!(
            turn_stop_reason(&json!({"block": true, "reason": "tests failing"})),
            Some("tests failing".to_string())
        );
        assert_eq!(
            turn_stop_reason(&json!({"action": "block"})),
            Some("a turn.stop hook blocked the turn".to_string())
        );
        assert_eq!(
            turn_stop_reason(&json!({"decision": "block", "reason": " "})),
            Some("a turn.stop hook blocked the turn".to_string())
        );
        assert_eq!(turn_stop_reason(&json!({"block": false})), None);
        assert_eq!(turn_stop_reason(&json!({"action": "allow"})), None);
    }

    #[test]
    fn event_patterns_are_validated() {
        assert!(validate_events(&spec("a"), &["session.*".into()]).is_ok());
        assert!(validate_events(&spec("a"), &["".into()]).is_err());
        assert!(validate_events(&spec("a"), &["session event".into()]).is_err());
        assert!(validate_events(&spec("a"), &["session!".into()]).is_err());
    }

    fn with_inject(mut spec: PluginSpec, inject: &[&str]) -> PluginSpec {
        spec.inject = inject.iter().map(|name| name.to_string()).collect();
        spec
    }

    /// A spec that declares `inject` the way a manifest does: as keys, before
    /// any realm resolves them.
    fn declaring(name: &str, keys: &[&str]) -> PluginSpec {
        let mut spec = spec(name);
        spec.inject_keys = keys.iter().map(|key| key.to_string()).collect();
        spec
    }

    fn providing(mut spec: PluginSpec, keys: &[&str]) -> PluginSpec {
        spec.provides = keys.iter().map(|key| key.to_string()).collect();
        spec
    }

    fn in_realm(mut spec: PluginSpec, realm: &str) -> PluginSpec {
        spec.realm = Some(realm.to_string());
        spec
    }

    #[test]
    fn a_key_resolves_to_its_provider_by_name() {
        // The common case has to keep working unchanged: a key equal to a
        // plugin name binds to that plugin.
        let mut specs = graph(&[declaring("consumer", &["provider"]), spec("provider")]);
        assert!(bind_keys(&mut specs).is_empty());
        assert_eq!(specs["consumer"].inject, vec!["provider".to_string()]);
        assert!(specs["consumer"].unresolved.is_empty());
        // Ordering and the allowlist both follow the resolved owner.
        assert_eq!(
            dependency_order(&specs).unwrap(),
            vec!["provider".to_string(), "consumer".to_string()]
        );
        assert_eq!(
            specs["consumer"].rpc_allow,
            vec!["provider".to_string()],
            "the owner has to be callable, not the key"
        );
    }

    #[test]
    fn a_realm_substitutes_the_provider_of_a_key() {
        // Two plugins provide one key, in different realms. That is the whole
        // point: a test can put a fake linter in its own realm.
        let mut specs = graph(&[
            in_realm(declaring("consumer", &["linter"]), "test"),
            providing(spec("real-linter"), &["linter"]),
            in_realm(providing(spec("fake-linter"), &["linter"]), "test"),
        ]);
        assert!(
            bind_keys(&mut specs).is_empty(),
            "different realms, no clash"
        );
        assert_eq!(
            specs["consumer"].inject,
            vec!["fake-linter".to_string()],
            "a realm's own provider wins over root"
        );
        assert_eq!(specs["consumer"].rpc_allow, vec!["fake-linter".to_string()]);
    }

    #[test]
    fn a_realm_falls_back_to_the_root_provider() {
        let mut specs = graph(&[
            in_realm(declaring("consumer", &["linter"]), "test"),
            providing(spec("real-linter"), &["linter"]),
        ]);
        assert!(bind_keys(&mut specs).is_empty());
        assert_eq!(specs["consumer"].inject, vec!["real-linter".to_string()]);
    }

    #[test]
    fn the_root_realm_cannot_see_a_realm_provider() {
        // Otherwise a substitute would silently take over the real consumer.
        let mut specs = graph(&[
            declaring("consumer", &["linter"]),
            in_realm(providing(spec("fake-linter"), &["linter"]), "test"),
        ]);
        assert!(bind_keys(&mut specs).is_empty());
        assert!(specs["consumer"].inject.is_empty());
        assert_eq!(
            specs["consumer"].unresolved,
            vec!["waiting on linter: no plugin provides it".to_string()]
        );
    }

    #[test]
    fn two_providers_in_one_realm_are_reported_not_picked() {
        let mut specs = graph(&[
            declaring("consumer", &["linter"]),
            providing(spec("a-linter"), &["linter"]),
            providing(spec("b-linter"), &["linter"]),
        ]);
        let conflicts = bind_keys(&mut specs);
        assert_eq!(conflicts.len(), 1);
        assert!(conflicts[0].contains("linter"), "{conflicts:?}");
        // Neither is chosen, and the consumer says why rather than starting
        // against an arbitrary one.
        assert!(specs["consumer"].inject.is_empty());
        assert!(specs["consumer"].unresolved[0].contains("provided by a-linter, b-linter"));
    }

    #[test]
    fn injecting_your_own_key_is_not_a_self_cycle() {
        // A plugin that provides a key may also be its first consumer; binding
        // it to itself would make the graph report a cycle on a legal config.
        let mut specs = graph(&[providing(declaring("both", &["shared"]), &["shared"])]);
        assert!(bind_keys(&mut specs).is_empty());
        assert!(specs["both"].inject.is_empty());
        assert!(!specs["both"].rpc_allow.contains(&"both".to_string()));
    }

    #[test]
    fn rebinding_forgets_the_previous_owner() {
        // A consumer's allowlist is rebuilt from what the config declared, so a
        // provider that no longer exists does not stay allowed.
        let mut consumer = declaring("consumer", &["linter"]);
        consumer.rpc_allow_declared = vec!["explicit".into()];
        let mut specs = graph(&[consumer, providing(spec("real-linter"), &["linter"])]);
        bind_keys(&mut specs);
        assert_eq!(
            specs["consumer"].rpc_allow,
            vec!["explicit".to_string(), "real-linter".to_string()]
        );
        specs.remove("real-linter");
        bind_keys(&mut specs);
        assert_eq!(
            specs["consumer"].rpc_allow,
            vec!["explicit".to_string()],
            "a vanished owner must not stay in the allowlist"
        );
    }

    fn graph(specs: &[PluginSpec]) -> BTreeMap<String, PluginSpec> {
        specs
            .iter()
            .map(|spec| (spec.name.clone(), spec.clone()))
            .collect()
    }

    #[test]
    fn dependencies_start_before_their_dependents() {
        // Names are chosen so a naive alphabetical start would put the
        // consumer first: the order has to come from `inject`, not the map.
        let specs = graph(&[
            with_inject(spec("consumer"), &["provider"]),
            spec("provider"),
        ]);
        assert_eq!(
            dependency_order(&specs).unwrap(),
            vec!["provider".to_string(), "consumer".to_string()]
        );
    }

    #[test]
    fn a_declared_cycle_is_reported_with_its_members() {
        let specs = graph(&[
            with_inject(spec("a"), &["b"]),
            with_inject(spec("b"), &["a"]),
            spec("free"),
        ]);
        let error = dependency_order(&specs).unwrap_err();
        // Both members are named: a message that only says "a cycle exists"
        // leaves the author to find it.
        assert!(error.contains("a, b"), "{error}");
        assert!(
            !error.contains("free"),
            "an unrelated plugin is blamed: {error}"
        );
    }

    #[test]
    fn an_order_without_dependencies_is_stable() {
        let specs = graph(&[spec("a"), spec("b"), spec("c")]);
        assert_eq!(
            dependency_order(&specs).unwrap(),
            vec!["a".to_string(), "b".to_string(), "c".to_string()]
        );
    }

    #[test]
    fn ordering_a_subset_ignores_edges_that_leave_it() {
        // Teardown orders only the dependents, so an edge to the provider being
        // withdrawn points outside the set. Treating it as unsatisfied would
        // make every such set a reported cycle.
        let specs = graph(&[with_inject(spec("consumer"), &["provider"])]);
        assert_eq!(
            dependency_order(&specs).unwrap(),
            vec!["consumer".to_string()]
        );
    }

    /// Records `config.changed` so a settings edit can be told apart from a
    /// restart: a rebuilt fiber would have been shut down, not notified.
    #[derive(Default)]
    struct RecordingBackend {
        notified: std::sync::Mutex<Vec<(String, Value)>>,
    }

    impl ExtensionBackend for RecordingBackend {
        fn name(&self) -> &str {
            "acme"
        }

        fn initialize<'a>(
            &'a self,
            _spec: &'a PluginSpec,
        ) -> backend::BackendFuture<'a, Result<PluginInitializeResult>> {
            Box::pin(async { anyhow::bail!("not used in this test") })
        }

        fn request<'a>(
            &'a self,
            _method: &'a str,
            _params: Value,
        ) -> backend::BackendFuture<'a, Result<Value>> {
            Box::pin(async { Ok(Value::Null) })
        }

        fn notify<'a>(
            &'a self,
            method: &'a str,
            params: Value,
        ) -> backend::BackendFuture<'a, Result<()>> {
            Box::pin(async move {
                self.notified
                    .lock()
                    .unwrap()
                    .push((method.to_string(), params));
                Ok(())
            })
        }

        fn is_closed(&self) -> bool {
            false
        }

        fn exit_reason<'a>(&'a self) -> backend::BackendFuture<'a, Option<String>> {
            Box::pin(async { None })
        }

        fn shutdown<'a>(&'a self) -> backend::BackendFuture<'a, ()> {
            Box::pin(async {})
        }
    }

    fn entry_config() -> PluginConfig {
        PluginConfig {
            command: "python3".into(),
            ..PluginConfig::default()
        }
    }

    #[test]
    fn a_settings_edit_reconfigures_but_an_enforcement_change_rebuilds() {
        let base = entry_config();
        let record = entry_record("acme", &base);
        assert_eq!(
            entry_change(&record, &entry_record("acme", &base)),
            EntryChange::Nothing
        );

        // `config` is handed to the component: the plugin decides what it
        // means, and a manual edit is the same payload `set_settings` sends.
        let mut retuned = base.clone();
        retuned
            .settings
            .insert("repo".into(), serde_json::json!("zeta"));
        assert_eq!(
            entry_change(&record, &entry_record("acme", &retuned)),
            EntryChange::Reconfigure {
                settings: true,
                intercept: false,
            }
        );

        // Interception is consulted per call, so narrowing it needs no fiber.
        let mut narrowed = base.clone();
        narrowed.intercept.secrets = vec!["TOKEN".into()];
        assert_eq!(
            entry_change(&record, &entry_record("acme", &narrowed)),
            EntryChange::Reconfigure {
                settings: false,
                intercept: true,
            }
        );

        // An allowlist is read while the plugin runs, so it needs a new fiber.
        let mut narrower = base.clone();
        narrower.allowed_tools = vec!["read".into()];
        assert_eq!(
            entry_change(&record, &entry_record("acme", &narrower)),
            EntryChange::Rebuild
        );

        // The id is the reconciliation key, not a field of the entry.
        let mut rekeyed = base.clone();
        rekeyed.id = Some("acme-v2".into());
        assert_eq!(
            entry_change(&record, &entry_record("acme", &rekeyed)),
            EntryChange::Nothing
        );
        assert_eq!(rekeyed.entry_id("acme"), "acme-v2");
        assert_eq!(base.entry_id("acme"), "acme");
    }

    #[test]
    fn a_settings_edit_is_handed_to_the_running_plugin() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let manager = test_manager();
            manager
                .specs
                .lock()
                .await
                .insert("acme".into(), spec("acme"));
            let backend = Arc::new(RecordingBackend::default());
            manager.backends.lock().await.insert(
                "acme".into(),
                Arc::clone(&backend) as Arc<dyn ExtensionBackend>,
            );
            let settings = BTreeMap::from([("repo".to_string(), serde_json::json!("acme"))]);

            manager.apply_settings_in_place("acme", &settings).await;

            // Copy out before awaiting again: the guard is not `Send`.
            let notified = backend.notified.lock().unwrap().clone();
            assert_eq!(notified.len(), 1);
            assert_eq!(notified[0].0, "config.changed");
            assert_eq!(notified[0].1["settings"]["repo"], serde_json::json!("acme"));
            // The spec carries the new values for a plugin that is not running,
            // so the next `initialize` sees what the config says.
            assert_eq!(
                manager.specs.lock().await["acme"].settings["repo"],
                serde_json::json!("acme")
            );
        });
    }

    fn test_manager() -> Arc<PluginManager> {
        PluginManager::new(
            Arc::new(crate::store::Store::in_memory().unwrap()),
            PathBuf::from("/tmp"),
            tokio::sync::broadcast::channel(8).0,
        )
    }

    async fn mark_ready(manager: &PluginManager, name: &str) {
        manager.statuses.lock().await.insert(
            name.to_string(),
            PluginStatus {
                name: name.to_string(),
                version: "1.0.0".into(),
                description: String::new(),
                enabled: true,
                command: String::new(),
                state: PluginState::Ready,
                tools: 0,
                commands: 0,
                hooks: 0,
                ui: 0,
                rpc: 0,
                events: Vec::new(),
                capabilities: Vec::new(),
                backend: "declarative".into(),
                failures: 0,
                error: None,
                settings_schema: None,
            },
        );
    }

    #[test]
    fn hook_events_keep_output_and_failures_but_drop_silent_successes() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let store = Arc::new(crate::store::Store::in_memory().unwrap());
            store
                .create_session(&eix_core::Session::new("s1", "test", "/tmp"))
                .unwrap();
            let manager = Arc::new(PluginManager::new(
                Arc::clone(&store),
                PathBuf::from("/tmp"),
                tokio::sync::broadcast::channel(64).0,
            ));
            let hook = |point: &str, script: &str| eix_core::HookConfig {
                point: point.into(),
                command: "sh".into(),
                args: vec!["-c".into(), script.into()],
                priority: 10,
                timeout_ms: 5_000,
                on_error: "allow".into(),
            };

            // Empty object = silent success: live notifications only, no event.
            manager
                .sync_config_hooks(&[hook("turn.start", "cat >/dev/null; echo '{}'")])
                .await;
            manager
                .run_notice("turn.start", serde_json::json!({"session_id": "s1"}))
                .await;
            assert!(store.events("s1").unwrap().is_empty());

            // A non-empty answer becomes a persistent transcript event.
            manager
                .sync_config_hooks(&[hook(
                    "turn.start",
                    "cat >/dev/null; echo '{\"note\":\"looked at repo\"}'",
                )])
                .await;
            manager
                .run_notice("turn.start", serde_json::json!({"session_id": "s1"}))
                .await;
            let events = store.events("s1").unwrap();
            assert_eq!(events.len(), 1, "{events:?}");
            assert_eq!(events[0].kind, eix_core::EventKind::HookRun);
            let payload: eix_core::HookRunPayload =
                serde_json::from_value(events[0].payload.clone()).unwrap();
            assert!(payload.ok);
            assert!(payload
                .output
                .as_deref()
                .is_some_and(|output| output.contains("looked at repo")));

            // A failure is persisted with its error even without output.
            manager
                .sync_config_hooks(&[hook("turn.start", "cat >/dev/null; echo boom >&2; exit 1")])
                .await;
            manager
                .run_notice("turn.start", serde_json::json!({"session_id": "s1"}))
                .await;
            let events = store.events("s1").unwrap();
            assert_eq!(events.len(), 2, "{events:?}");
            let payload: eix_core::HookRunPayload =
                serde_json::from_value(events[1].payload.clone()).unwrap();
            assert!(!payload.ok);
            assert!(payload
                .error
                .as_deref()
                .is_some_and(|error| error.contains("boom")));
        });
    }

    #[test]
    fn config_hooks_run_commands_in_priority_order() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let manager = test_manager();
            let log = std::env::temp_dir().join(format!(
                "eix-hook-order-{}-{}.log",
                std::process::id(),
                eix_core::now_ms()
            ));
            let _ = std::fs::remove_file(&log);
            let hook = |priority: i32, tag: &str| eix_core::HookConfig {
                point: "turn.start".into(),
                command: "sh".into(),
                args: vec![
                    "-c".into(),
                    "cat >/dev/null; printf '%s\\n' \"$1\" >> \"$2\"; echo '{}'".into(),
                    "sh".into(),
                    tag.into(),
                    log.display().to_string(),
                ],
                priority,
                timeout_ms: 5_000,
                on_error: "allow".into(),
            };
            manager
                .sync_config_hooks(&[hook(20, "second"), hook(10, "first")])
                .await;
            assert!(manager.has_hooks.load(Ordering::Relaxed));

            manager
                .run_notice("turn.start", serde_json::json!({"session_id": "s1"}))
                .await;
            let text = std::fs::read_to_string(&log).expect("hooks wrote their order");
            assert_eq!(text, "first\nsecond\n");
            let _ = std::fs::remove_file(&log);

            // Reloading with an empty list withdraws both command hooks.
            manager.sync_config_hooks(&[]).await;
            assert!(!manager.has_hooks.load(Ordering::Relaxed));
            assert!(manager.backends.lock().await.is_empty());
        });
    }

    #[test]
    fn dependents_are_listed_furthest_first() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let manager = test_manager();
            {
                let mut specs = manager.specs.lock().await;
                for (name, deps) in [
                    // Deliberately opposite to the alphabet: a name-ordered
                    // list would also come out [zeta, alpha].
                    ("root", &[][..]),
                    ("zeta", &["root"][..]),
                    ("alpha", &["zeta"][..]),
                ] {
                    specs.insert(name.to_string(), with_inject(spec(name), deps));
                }
            }
            assert_eq!(
                manager.dependents_of("root").await,
                vec!["alpha".to_string(), "zeta".to_string()]
            );
        });
    }

    #[test]
    fn withdrawing_a_provider_runs_dependent_inverses_first() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let manager = test_manager();
            let order: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
            {
                let mut specs = manager.specs.lock().await;
                for (name, deps) in [
                    ("root", &[][..]),
                    ("zeta", &["root"][..]),
                    ("alpha", &["zeta"][..]),
                ] {
                    specs.insert(name.to_string(), with_inject(spec(name), deps));
                }
            }
            for name in ["root", "zeta", "alpha"] {
                mark_ready(&manager, name).await;
                // One inverse per plugin, recording the plugin's name. The
                // order they appear in is what the ordering claim is about.
                let disposal = Arc::new(Disposal::new());
                let order = Arc::clone(&order);
                let label = name.to_string();
                disposal.push(move || Box::pin(async move { order.lock().unwrap().push(label) }));
                manager
                    .disposals
                    .lock()
                    .await
                    .insert(name.to_string(), disposal);
            }

            manager.withdraw("root", PluginState::Stopped).await;

            assert_eq!(
                *order.lock().unwrap(),
                vec!["alpha".to_string(), "zeta".to_string(), "root".to_string()]
            );
            let statuses = manager.statuses.lock().await;
            for name in ["root", "zeta", "alpha"] {
                assert_eq!(statuses[name].state, PluginState::Stopped, "{name}");
            }
        });
    }

    /// A provider with a live backend, plus two declarative consumers that
    /// depend on it transitively.
    async fn crashed_chain(manager: &PluginManager) -> Arc<dyn ExtensionBackend> {
        {
            let mut specs = manager.specs.lock().await;
            for (name, deps) in [
                ("root", &[][..]),
                ("zeta", &["root"][..]),
                ("alpha", &["zeta"][..]),
            ] {
                specs.insert(name.to_string(), with_inject(spec(name), deps));
            }
        }
        for name in ["root", "zeta", "alpha"] {
            mark_ready(manager, name).await;
        }
        let backend = Arc::new(RecordingBackend::default());
        manager.backends.lock().await.insert(
            "root".into(),
            Arc::clone(&backend) as Arc<dyn ExtensionBackend>,
        );
        backend
    }

    #[test]
    fn a_crash_stops_consumers_and_remembers_them() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let manager = test_manager();
            let backend = crashed_chain(&manager).await;

            assert!(
                manager
                    .drop_backend("root", &backend, Some("boom".into()))
                    .await
            );

            // A consumer must not keep calling a backend that is gone, and its
            // row has to say why rather than looking like a deliberate stop.
            let statuses = manager.statuses.lock().await;
            assert_eq!(statuses["root"].state, PluginState::Failed);
            for name in ["alpha", "zeta"] {
                assert_eq!(statuses[name].state, PluginState::Stopped, "{name}");
                let error = statuses[name].error.as_deref().unwrap_or_default();
                assert!(error.contains("root"), "{name}: {error}");
                assert!(error.contains("crashed"), "{name}: {error}");
            }
            drop(statuses);
            // ...and the supervisor has to know to replay them later.
            let awaiting = manager.awaiting.lock().await;
            assert_eq!(
                awaiting["root"],
                ["alpha".to_string(), "zeta".to_string()]
                    .into_iter()
                    .collect()
            );
        });
    }

    #[test]
    fn a_deliberate_stop_cancels_the_crash_replay() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let manager = test_manager();
            let backend = crashed_chain(&manager).await;
            manager
                .drop_backend("root", &backend, Some("boom".into()))
                .await;
            assert!(!manager.awaiting.lock().await.is_empty());

            // The operator stopped it on purpose: bringing the consumers back
            // when nothing is meant to run again would resurrect the pair.
            manager.stop("root").await.unwrap();

            assert!(manager.awaiting.lock().await.is_empty());
        });
    }

    #[test]
    fn consumers_come_back_with_the_provider() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let manager = test_manager();
            let backend = crashed_chain(&manager).await;
            manager
                .drop_backend("root", &backend, Some("boom".into()))
                .await;

            // The provider is back (the supervisor started it before calling
            // this), so the replay must actually start the consumers instead of
            // leaving them waiting on a provider outside their own subset.
            mark_ready(&manager, "root").await;
            manager
                .backends
                .lock()
                .await
                .insert("root".into(), Arc::clone(&backend));
            manager.resume_dependents("root").await;

            let statuses = manager.statuses.lock().await;
            for name in ["alpha", "zeta"] {
                assert_eq!(statuses[name].state, PluginState::Ready, "{name}");
                assert!(statuses[name].error.is_none(), "{name}");
            }
            drop(statuses);
            assert!(manager.awaiting.lock().await.is_empty());
        });
    }

    #[test]
    fn event_patterns_match_only_subscribed_methods() {
        assert!(wildcard("session.*", "session.created"));
        assert!(wildcard("session.*", "session.updated"));
        assert!(!wildcard("session.*", "tool.completed"));
        assert!(wildcard("tool.?ompleted", "tool.completed"));
        assert!(!wildcard("tool.?ompleted", "tool.completed.extra"));
    }

    #[test]
    fn command_names_are_namespaced_and_validated() {
        assert!(validate_command_name("review").is_ok());
        assert!(validate_command_name("a__b").is_err());
        assert!(validate_command_name("../x").is_err());
    }

    #[test]
    fn duplicate_plugin_tools_are_rejected() {
        let tools = vec![
            PluginTool {
                name: "one".into(),
                description: String::new(),
                input_schema: json!({"type": "object"}),
                read_only: false,
            },
            PluginTool {
                name: "one".into(),
                description: String::new(),
                input_schema: json!({"type": "object"}),
                read_only: false,
            },
        ];
        let refs = validate_tools(&spec("acme"), &tools).unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let error = runtime.block_on(async {
            let manager = PluginManager::new(
                Arc::new(crate::store::Store::in_memory().unwrap()),
                PathBuf::from("/tmp"),
                tokio::sync::broadcast::channel(8).0,
            );
            manager.tools.lock().await.extend(refs.clone());
            manager.check_tool_conflicts(&refs).await
        });
        assert!(error.is_err());
    }

    #[test]
    fn hooks_are_validated_and_deduplicated() {
        let hook = PluginHook {
            point: "tool.before".into(),
            priority: 5,
            timeout_ms: 500,
            on_error: "deny".into(),
        };
        let hooks = validate_hooks(&spec("acme"), std::slice::from_ref(&hook)).unwrap();
        assert_eq!(hooks[0].priority, 5);
        assert_eq!(hooks[0].on_error, "deny");

        let mut invalid = hook.clone();
        invalid.point = "tool.unknown".into();
        assert!(validate_hooks(&spec("acme"), &[invalid]).is_err());

        let mut invalid = hook.clone();
        invalid.on_error = "explode".into();
        assert!(validate_hooks(&spec("acme"), &[invalid]).is_err());

        assert!(validate_hooks(&spec("acme"), &[hook.clone(), hook]).is_err());
    }

    #[test]
    fn rpc_methods_are_validated_and_deduplicated() {
        let rpc = PluginRpc {
            name: "issues.search".into(),
            description: String::new(),
        };
        let methods = validate_rpc(&spec("acme"), std::slice::from_ref(&rpc)).unwrap();
        assert!(methods.contains("issues.search"));
        assert!(validate_rpc(&spec("acme"), &[rpc.clone(), rpc]).is_err());
        assert!(validate_rpc(
            &spec("acme"),
            &[PluginRpc {
                name: "../escape".into(),
                description: String::new(),
            }]
        )
        .is_err());
    }

    #[test]
    fn action_commands_require_a_server() {
        let command = PluginCommand {
            name: "sync".into(),
            description: String::new(),
            args: String::new(),
            prompt: None,
            action: Some("sync".into()),
        };
        assert!(validate_commands(&spec("acme"), std::slice::from_ref(&command)).is_err());

        let mut server = spec("acme");
        server.has_server = true;
        let refs = validate_commands(&server, std::slice::from_ref(&command)).unwrap();
        assert_eq!(refs[0].action.as_deref(), Some("sync"));

        let both = PluginCommand {
            prompt: Some("prompt".into()),
            ..command.clone()
        };
        assert!(validate_commands(&server, &[both]).is_err());
    }

    #[test]
    fn declared_ui_surfaces_are_listed_with_their_kind() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let manager = PluginManager::new(
                Arc::new(crate::store::Store::in_memory().unwrap()),
                PathBuf::from("/tmp"),
                tokio::sync::broadcast::channel(8).0,
            );
            manager.ui.lock().await.push(UiRef {
                plugin: "acme".into(),
                surface: "picker".into(),
                id: "issues".into(),
                title: "Issues".into(),
            });
            let list = manager.ui_surfaces().await;
            assert_eq!(list.surfaces.len(), 1);
            assert_eq!(list.surfaces[0].plugin, "acme");
            assert_eq!(list.surfaces[0].surface, "picker");
            assert_eq!(list.surfaces[0].id, "issues");
            assert_eq!(list.surfaces[0].title, "Issues");
        });
    }

    #[test]
    fn repeated_failures_mark_a_plugin_degraded_and_recover() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let manager = PluginManager::new(
                Arc::new(crate::store::Store::in_memory().unwrap()),
                PathBuf::from("/tmp"),
                tokio::sync::broadcast::channel(8).0,
            );
            manager.statuses.lock().await.insert(
                "acme".to_string(),
                PluginStatus {
                    name: "acme".into(),
                    version: String::new(),
                    description: String::new(),
                    enabled: true,
                    command: String::new(),
                    state: PluginState::Ready,
                    tools: 0,
                    commands: 0,
                    hooks: 0,
                    ui: 0,
                    rpc: 0,
                    events: Vec::new(),
                    capabilities: Vec::new(),
                    backend: "process".into(),
                    failures: 0,
                    error: None,
                    settings_schema: None,
                },
            );

            manager.record_result("acme", false, Some("timeout")).await;
            manager.record_result("acme", false, Some("timeout")).await;
            let status = manager.statuses.lock().await["acme"].clone();
            assert_eq!(status.state, PluginState::Ready);
            assert_eq!(status.failures, 2);

            manager.record_result("acme", false, Some("timeout")).await;
            let status = manager.statuses.lock().await["acme"].clone();
            assert_eq!(status.state, PluginState::Degraded);
            assert_eq!(status.failures, 3);
            assert_eq!(status.error.as_deref(), Some("timeout"));
            assert_eq!(manager.list().await.plugins[0].failures, 3);

            manager.record_result("acme", true, None).await;
            let status = manager.statuses.lock().await["acme"].clone();
            assert_eq!(status.state, PluginState::Ready);
            assert_eq!(status.failures, 0);
            assert!(status.error.is_none());
        });
    }

    #[test]
    fn doctor_surfaces_recent_errors_and_log_tail() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let manager = PluginManager::new(
                Arc::new(crate::store::Store::in_memory().unwrap()),
                PathBuf::from("/tmp"),
                tokio::sync::broadcast::channel(8).0,
            );
            manager.statuses.lock().await.insert(
                "acme".to_string(),
                PluginStatus {
                    name: "acme".into(),
                    version: "1.0.0".into(),
                    description: String::new(),
                    enabled: true,
                    command: "python3".into(),
                    state: PluginState::Ready,
                    tools: 1,
                    commands: 0,
                    hooks: 0,
                    ui: 0,
                    rpc: 0,
                    events: Vec::new(),
                    capabilities: Vec::new(),
                    backend: "process".into(),
                    failures: 0,
                    error: None,
                    settings_schema: None,
                },
            );
            manager.logs.push("acme", "error", "boom");
            manager.logs.push("acme", "info", "still here");

            let doctor = manager.doctor().await;
            assert_eq!(doctor.plugins.len(), 1);
            let entry = &doctor.plugins[0];
            assert_eq!(entry.backend, "process");
            assert_eq!(entry.log_lines, 2);
            assert_eq!(entry.last_log.as_deref(), Some("still here"));
            let logs = entry
                .checks
                .iter()
                .find(|check| check.name == "logs")
                .unwrap();
            assert!(!logs.ok);
            assert!(logs.detail.contains("1 error"));

            let page = manager.logs(&eix_core::plugin::PluginLogsParams {
                name: Some("acme".into()),
                ..Default::default()
            });
            assert_eq!(page.entries.len(), 2);
            assert_eq!(page.entries[0].message, "boom");
        });
    }

    #[test]
    fn settings_updates_validate_and_persist() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let dir = std::env::temp_dir().join(format!(
                "eix-plugin-settings-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("config.toml");
            std::fs::write(
                &path,
                "[plugins.acme]\ncommand = \"python3\"\n\n[plugins.acme.settings]\nrepo = \"old\"\n",
            )
            .unwrap();
            let config = Config::load_for(Some(&path), &dir).unwrap();

            let manager = PluginManager::new(
                Arc::new(crate::store::Store::in_memory().unwrap()),
                dir.clone(),
                tokio::sync::broadcast::channel(8).0,
            );
            manager.statuses.lock().await.insert(
                "acme".to_string(),
                PluginStatus {
                    name: "acme".into(),
                    version: String::new(),
                    description: String::new(),
                    enabled: true,
                    command: String::new(),
                    state: PluginState::Ready,
                    tools: 0,
                    commands: 0,
                    hooks: 0,
                    ui: 0,
                    rpc: 0,
                    events: Vec::new(),
                    capabilities: Vec::new(),
                    backend: "process".into(),
                    failures: 0,
                    error: None,
                    settings_schema: Some(serde_json::json!({
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["repo"],
                        "properties": {
                            "repo": {"type": "string"},
                            "auto_sync": {"type": "boolean"}
                        }
                    })),
                },
            );

            let result = manager
                .set_settings(
                    "acme",
                    &serde_json::json!({"repo": "acme", "auto_sync": true}),
                    &config,
                )
                .await
                .expect("valid settings");
            assert_eq!(result.values["repo"], "acme");
            assert_eq!(result.values["auto_sync"], true);
            assert_eq!(result.schema.as_ref().unwrap()["type"], "object");

            // Rejected before touching the file.
            assert!(manager
                .set_settings("acme", &serde_json::json!({"auto_sync": "yes"}), &config)
                .await
                .is_err());
            let reloaded = Config::load_for(Some(&path), &dir).unwrap();
            assert_eq!(reloaded.plugins["acme"].settings["auto_sync"], true);

            // `null` removes a key and the table is rewritten in place. The
            // daemon mirrors the write in memory; reload to do the same here.
            let config = reloaded;
            manager
                .set_settings("acme", &serde_json::json!({"auto_sync": null}), &config)
                .await
                .expect("remove setting");
            let reloaded = Config::load_for(Some(&path), &dir).unwrap();
            assert_eq!(reloaded.plugins["acme"].settings["repo"], "acme");
            assert!(!reloaded.plugins["acme"].settings.contains_key("auto_sync"));
            let _ = std::fs::remove_dir_all(&dir);
        });
    }
}
