//! [`CliRuntime`] — the capdag CLI's implementation of [`EngineRuntime`].
//!
//! It hosts cartridges in-process (via [`CartridgeHostRuntime`]) and, exactly like the
//! engine's daemon-hosted runtime, reuses ONE long-lived [`RelaySwitch`] across every
//! segment — including every ForEach body. A cap's cartridge process is therefore
//! spawned once and each body multiplexes onto it, so the cartridge's own declared
//! concurrency pools (e.g. a capacity-1 "gpu" pool) serialize model loads instead of
//! N bodies each loading a fresh copy of the model into GPU memory.
//!
//! Where the cartridges come from — dev binaries, installed cartridges, or bundled
//! cartridges — is orthogonal to how they are hosted and called; this runtime resolves
//! them lazily on first need and hosts each exactly once (deduped by binary path).
//!
//! Reference-regime specifics vs the engine: terminal sinks are persisted through
//! [`CliDiskWriter`] part-files in the emit target directory (so UNBOUNDED terminals
//! stream to disk per L16, and `emit_terminals` renames the parts to their contract
//! names), and a run of a map's body that fails fails the whole plan unless the
//! machine itself says otherwise (failures are exposed; the CLI adds no
//! tolerance of its own). Everything else — the segment orchestration — is the
//! shared `EngineRuntime::run_segment` default.
//!
//! Every invocation's request id is correlated to its step in one
//! [`RunFlowRegistry`] the switch's terminations fold into, exactly as in the
//! engine: a run started through [`CliRuntime::scope`] is recorded under its
//! own scope, so its protocol flow can be read step by step while it runs and
//! summarised after. The same registry holds the FEED-BEARING requests the
//! stop-input control closes.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::Mutex;

use crate::bifaci::cartridge_repo::CartridgeChannel;
use crate::orchestrator::model_downloads::ModelDownloads;
use crate::bifaci::peer_hold::{PeerProvider, PeerProvision, PeerRefusal};
use crate::bifaci::protocol_trace::ProtocolTraceSink;
use crate::bifaci::relay_switch::{NotReady, RelaySwitch};
use crate::cap::registry::FabricRegistry;
use crate::cartridge_discovery::{serving_order, CartridgeSource};
use crate::orchestrator::execute_plan::{EngineRuntime, MapFailurePolicy};
use crate::orchestrator::executor::{
    discover_bundled_cartridges, segment_activity_timeout, CartridgeDownload, CartridgeManager, DownloadState, Downloads, CartridgeRef, ExecutionContext,
    HostableCartridge, PeerSource, CAP_DISPATCH_READY_TIMEOUT,
};
use crate::orchestrator::observe::RunKey;
use crate::orchestrator::run_flow::{FlowRecorder, FlowScopeGuard, RunFlowRegistry};
use crate::orchestrator::transient::TransientArtifact;
use crate::orchestrator::types::ResolvedGraph;
use crate::ExecutionError;

/// The flow scope a [`CliRuntime`] used directly — not through
/// [`CliRuntime::scope`] — records its invocations under.
pub const CLI_UNSCOPED_FLOW: &str = "cli";

/// The capdag CLI's cartridge-hosting runtime. Build with [`CliRuntime::new`]; the
/// shared cartridge host is constructed lazily on first segment and torn down when the
/// runtime is dropped.
pub struct CliRuntime {
    /// Where its cartridges come from.
    sources: Arc<CartridgeSources>,
    /// Optional per-segment protocol trace. When set, the shared `run_segment` samples
    /// the switch's L8 snapshot live (250ms) and once at teardown, appending one JSONL
    /// line per sample — the CLI's `--trace` and the scenario harness's
    /// `CAPDAG_SCENARIO_TRACE` wire this. `None` disables tracing.
    trace_sink: Option<Arc<ProtocolTraceSink>>,
    /// Where terminal-sink part-files are streamed — the resolved emit directory
    /// (`--output`, or the current directory), so the final rename to contract
    /// names never crosses a filesystem.
    persist_dir: PathBuf,
    /// Uniquifies part-file names across sinks, runs, and ForEach bodies.
    writer_seq: Arc<std::sync::atomic::AtomicU64>,
    /// Every part-file this runtime's writers created (see
    /// [`CliRuntime::discard_parts`]).
    parts: crate::orchestrator::cli_writer::PartFiles,
    /// The long-lived in-process cartridge host, built on demand. Behind a mutex for
    /// interior mutability under the `&self` trait hooks; the lock is held only while
    /// registering newly-needed cartridges, never across segment execution. Shared
    /// with the switch's [`CliPeerProvider`], which hosts the cartridges peer calls
    /// need, by a weak reference: the runtime owns it.
    host: Arc<Mutex<CliHost>>,
    /// Taps of HOST-opened live feeds, for the stop-input control (15.2 §Runs
    /// Stop). The rids of the requests live inputs reach (FEED-BEARING ones,
    /// whose taps are their cartridges', and HOST-FED ones) are in
    /// `run_flows`. First Ctrl-C in `capdag run` closes the taps and the
    /// machine drains to complete outputs; a second Ctrl-C aborts.
    host_taps: std::sync::Mutex<Vec<crate::bifaci::live_feed::LiveFeedHandle>>,
    /// rid → step correlation of every invocation, by run scope; fed by the
    /// switch's terminations once the switch exists.
    run_flows: Arc<RunFlowRegistry>,
    /// The scope this runtime's own invocations are recorded under when it is
    /// used directly rather than through [`CliRuntime::scope`]. Held for the
    /// runtime's lifetime.
    _unscoped_flow: FlowScopeGuard,
    unscoped_recorder: FlowRecorder,
    /// Where a scoped run captures its intermediate values, when it does
    /// ([`CliRuntime::with_transient_root`]).
    transient_root: Option<PathBuf>,
    /// What a run of a map's body that fails does to the run: `Fail` unless
    /// the command says otherwise ([`CliRuntime::with_map_failure_policy`]).
    map_failure_policy: MapFailurePolicy,
}

/// Whether a run can reach a cartridge registry for a cartridge that is not
/// on this machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegistryReach {
    /// The registry at this address: a cartridge a run needs that is not here
    /// is found and installed from it.
    Registry(String),
    /// The run is offline: it uses the cartridges on this machine, and asks the
    /// registry at this address nothing. The cartridges installed from it run
    /// as its manifest kept on this machine lists them.
    Offline(String),
    /// This build names no registry: it uses the cartridges on this machine.
    NoRegistry,
}

impl RegistryReach {
    /// The registry's address, when the build names one, reached or not.
    pub fn url(&self) -> Option<&str> {
        match self {
            RegistryReach::Registry(url) | RegistryReach::Offline(url) => Some(url),
            RegistryReach::NoRegistry => None,
        }
    }
}

/// Where a [`CliRuntime`]'s cartridges come from: dev binaries, its registry
/// (installed, or installed when a run needs them), and the bundle beside the
/// binary.
struct CartridgeSources {
    cartridge_dir: PathBuf,
    registry: RegistryReach,
    channel: CartridgeChannel,
    fabric_manifest_version: u32,
    dev_binaries: Vec<PathBuf>,
    bundled_cartridges_dir: Option<PathBuf>,
    fabric_registry: Arc<FabricRegistry>,
    /// What the runs download, ended when they are stopped.
    downloads: Arc<Downloads>,
}

/// How long and how much a peer request is held while the cartridge serving its
/// cap is installed and hosted (14.2 §Peer requests no master serves): for as
/// long as its download moves, however slow the line, and no longer than the
/// deadline once nothing of it comes. A held call keeps what its caller can
/// send before the first credit grant — at the default limits, 32 chunks of
/// 256 KiB per argument stream — with room to spare.
pub const CLI_PEER_HOLD: crate::bifaci::peer_hold::PeerHoldBound = crate::bifaci::peer_hold::PeerHoldBound {
    frames: 4096,
    bytes: 64 * 1024 * 1024,
    deadline: std::time::Duration::from_secs(100),
};

/// Lazily-initialised shared host state. `ctx` owns the switch, the host tasks, and
/// their cleanup handles for the runtime's whole lifetime; per-segment execution builds
/// cheap `ExecutionContext::from_switch` clones that share this switch and are dropped
/// (without tearing the host down) at the end of each segment.
struct CliHost {
    ctx: Option<ExecutionContext>,
    /// The cartridge manager, once a run needs it; it has learned what the dev
    /// cartridges provide.
    manager: Option<CartridgeManager>,
    /// Whether the manager's registry is synced and verified.
    registry_synced: bool,
    /// Cap URNs already hosted — the fast path for repeated ForEach bodies of the same
    /// cap, which must NOT re-resolve or re-host anything.
    registered_caps: HashSet<String>,
    /// Cartridge binaries already hosted — a binary serving several caps is hosted once.
    registered_paths: HashSet<PathBuf>,
    /// The dev cartridges and the bundled ones are learned and hosted exactly
    /// once, on the first segment.
    local_registered: bool,
    /// Every cap the dev cartridges and the bundled ones declare, once they are
    /// known.
    local_caps: Vec<crate::urn::cap_urn::CapUrn>,
}

impl CliRuntime {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        cartridge_dir: PathBuf,
        registry: RegistryReach,
        channel: CartridgeChannel,
        fabric_manifest_version: u32,
        dev_binaries: Vec<PathBuf>,
        bundled_cartridges_dir: Option<PathBuf>,
        fabric_registry: Arc<FabricRegistry>,
        trace_sink: Option<Arc<ProtocolTraceSink>>,
        persist_dir: PathBuf,
    ) -> Self {
        let run_flows = Arc::new(RunFlowRegistry::new());
        let unscoped_flow = FlowScopeGuard::new(CLI_UNSCOPED_FLOW.to_string(), run_flows.clone());
        let unscoped_recorder = unscoped_flow.recorder();
        Self {
            sources: Arc::new(CartridgeSources {
                cartridge_dir,
                registry,
                channel,
                fabric_manifest_version,
                dev_binaries,
                bundled_cartridges_dir,
                fabric_registry,
                downloads: Arc::default(),
            }),
            trace_sink,
            persist_dir,
            writer_seq: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            parts: Default::default(),
            host: Arc::new(Mutex::new(CliHost {
                ctx: None,
                manager: None,
                registered_caps: HashSet::new(),
                registered_paths: HashSet::new(),
                registry_synced: false,
                local_registered: false,
                local_caps: Vec::new(),
            })),
            host_taps: std::sync::Mutex::new(Vec::new()),
            run_flows,
            _unscoped_flow: unscoped_flow,
            unscoped_recorder,
            transient_root: None,
            map_failure_policy: MapFailurePolicy::Fail,
        }
    }

    /// Run maps under `policy`: with `DropItem`, an item whose run fails is
    /// dropped, the others are kept, and the run ends completed with tolerated
    /// failures. Without it, an item that fails fails the map and the run.
    pub fn with_map_failure_policy(mut self, policy: MapFailurePolicy) -> Self {
        self.map_failure_policy = policy;
        self
    }

    /// Capture every intermediate value of a scoped run under `root` — one
    /// directory per run scope — so it can be inspected while the run goes
    /// on, as the engine captures a machine run's. The caller owns `root`
    /// and removes it when what it holds is no longer wanted.
    pub fn with_transient_root(mut self, root: PathBuf) -> Self {
        self.transient_root = Some(root);
        self
    }

    /// What this runtime's runs download: to be told of it. A stop of the
    /// runs ends it ([`Self::stop_live_inputs`]).
    pub fn downloads(&self) -> &Arc<Downloads> {
        &self.sources.downloads
    }

    /// The run-flow registry every invocation of this runtime is correlated
    /// in. Read a scope's live flow with
    /// [`join_flow_states`](crate::orchestrator::join_flow_states) against
    /// [`protocol_stats`](RelaySwitch::protocol_stats), and its summary with
    /// [`RunFlowRegistry::take_flow_summary`].
    pub fn run_flows(&self) -> &Arc<RunFlowRegistry> {
        &self.run_flows
    }

    /// The shared relay switch, once the first segment has built it. `None`
    /// before anything has run.
    pub async fn switch(&self) -> Option<Arc<RelaySwitch>> {
        let host = self.host.lock().await;
        host.ctx.as_ref().map(|ctx| ctx.switch().clone())
    }

    /// A view of this runtime that records the invocations of run `key`
    /// under its own flow scope ([`RunKey::flow_scope`]) and, when a
    /// transient root is set, captures its intermediates in a directory of
    /// their own. `on_transient` hears of every capture. Everything else —
    /// the shared switch, the hosted cartridges, the writers — is this
    /// runtime's.
    pub fn scope(
        self: &Arc<Self>,
        key: RunKey,
        on_transient: Option<TransientSink>,
    ) -> CliRunScope {
        let scope = key.flow_scope();
        let guard = FlowScopeGuard::new(scope.clone(), self.run_flows.clone());
        let recorder = guard.recorder();
        CliRunScope {
            runtime: self.clone(),
            transient_root: self.transient_root.as_ref().map(|root| root.join(&scope)),
            on_transient,
            recorder,
            _guard: guard,
        }
    }

    /// Forget the part-files at `paths`: an emission that could not write
    /// them handed them back, and its caller gives them on and removes them,
    /// so [`discard_parts`](Self::discard_parts) leaves them be.
    pub fn keep_parts<'a>(&self, paths: impl IntoIterator<Item = &'a std::path::Path>) {
        self.parts.release(paths);
    }

    /// Remove every part-file that was created for a sink of `plan` and was
    /// not given its name: what a run that has ended left behind.
    ///
    /// A run's parts become outputs when it ends and they are named
    /// ([`emit_terminals`](super::cli_output::emit_terminals)). After that —
    /// or after a run that failed, which names nothing — whatever of its
    /// parts is still where it was created belongs to no output, and a
    /// directory of the user's is no place to leave it. Call it once a
    /// plan's run is over, however it ended. Returns how many were removed.
    pub fn discard_parts(&self, plan: &crate::planner::MachinePlan) -> usize {
        self.parts.discard(|sink| plan.nodes.contains_key(sink))
    }

    /// STOP INPUT (15.2 §Runs Stop): close every open live tap — host-opened
    /// feeds directly, cartridge-resolved feeds via a CloseStream frame to
    /// their feed-bearing requests — then AWAIT the evidence that each
    /// request a live input reaches drained and ENDED (the host ends the
    /// stream of each request a closed host feed fed), and return the
    /// verdict. The machine drains: in-flight items flow through, terminals
    /// end, writers finalize, and the run completes with its outputs. This is
    /// the tap-off control, distinct from aborting the machine. The caller
    /// asks the run's control to stop first, so a feed opened while the run
    /// is still starting is closed the moment it is opened. Nothing open to
    /// stop is an error, never a silent success.
    ///
    /// A cartridge being downloaded is not awaited: the download is dropped
    /// first, and the step that needed it does not run.
    pub async fn stop_live_inputs(
        &self,
    ) -> Result<
        crate::bifaci::live_feed::StopInputsOutcome,
        crate::bifaci::live_feed::StopInputsError,
    > {
        self.sources.downloads.stop();
        let host_taps_closed = {
            let mut taps = self
                .host_taps
                .lock()
                .expect("CLI host tap registry mutex poisoned");
            for tap in taps.iter() {
                tap.close();
            }
            let n = taps.len() as u64;
            taps.clear();
            n
        };
        let requests = self.run_flows.take_live_inputs();
        if requests.is_empty() && host_taps_closed == 0 {
            return Err(crate::bifaci::live_feed::StopInputsError::NothingToStop);
        }
        let switch = {
            let host = self.host.lock().await;
            host.ctx.as_ref().map(|ctx| ctx.switch().clone())
        };
        let Some(switch) = switch else {
            if requests.is_empty() {
                return Ok(crate::bifaci::live_feed::StopInputsOutcome {
                    host_taps_closed,
                    feed_requests_stopped: 0,
                    feeds_ended: 0,
                });
            }
            return Err(crate::bifaci::live_feed::StopInputsError::NoHost);
        };
        crate::bifaci::live_feed::stop_feed_requests(
            &switch,
            &requests,
            host_taps_closed,
            crate::bifaci::live_feed::STOP_INPUT_DRAIN_TIMEOUT,
        )
        .await
    }
}

impl CliRuntime {
    fn register_host_tap(&self, handle: &crate::bifaci::live_feed::LiveFeedHandle) {
        let mut taps = self
            .host_taps
            .lock()
            .expect("CLI host tap registry mutex poisoned");
        taps.retain(|t| !t.is_closed());
        taps.push(handle.clone());
    }
}

/// Hears of each intermediate value a scoped run captures. A failure is a
/// hard execution error: a run whose inspection surface diverges from what
/// it captured is in an illegal state.
pub type TransientSink = Arc<dyn Fn(&TransientArtifact) -> Result<(), ExecutionError> + Send + Sync>;

/// One run's view of a [`CliRuntime`] ([`CliRuntime::scope`]): the shared
/// switch and cartridges, with the run's own flow scope and transient
/// directory. Hold it for as long as the run executes; dropping it ends the
/// scope (its flow summary stays readable from the registry).
pub struct CliRunScope {
    runtime: Arc<CliRuntime>,
    transient_root: Option<PathBuf>,
    on_transient: Option<TransientSink>,
    recorder: FlowRecorder,
    _guard: FlowScopeGuard,
}

#[async_trait]
impl EngineRuntime for CliRunScope {
    async fn segment_switch(
        &self,
        graph: &ResolvedGraph,
    ) -> Result<Arc<RelaySwitch>, ExecutionError> {
        self.runtime.segment_switch(graph).await
    }

    async fn activity_timeout_secs(&self, graph: &ResolvedGraph) -> Result<u64, ExecutionError> {
        self.runtime.activity_timeout_secs(graph).await
    }

    fn run_downloads(&self) -> Arc<Downloads> {
        self.runtime.run_downloads()
    }

    fn trace_sink(&self) -> Option<Arc<ProtocolTraceSink>> {
        self.runtime.trace_sink()
    }

    fn flow_observer(&self) -> Option<&dyn crate::orchestrator::stream_io::FlowObserver> {
        Some(&self.recorder)
    }

    fn on_host_feed_open(&self, handle: &crate::bifaci::live_feed::LiveFeedHandle) {
        self.runtime.register_host_tap(handle);
    }

    fn writer_factory(
        &self,
    ) -> Option<Box<crate::orchestrator::stream_io::SegmentWriterFactory>> {
        self.runtime.writer_factory()
    }

    fn transient_artifact_root(&self) -> Option<PathBuf> {
        self.transient_root.clone()
    }

    fn on_transient_artifact(&self, artifact: &TransientArtifact) -> Result<(), ExecutionError> {
        match &self.on_transient {
            Some(sink) => sink(artifact),
            None => Ok(()),
        }
    }

    fn fabric_registry(&self) -> Arc<FabricRegistry> {
        self.runtime.fabric_registry()
    }

    async fn map_failure_policy(&self) -> Result<MapFailurePolicy, ExecutionError> {
        self.runtime.map_failure_policy().await
    }
}

impl CliHost {
    /// The cartridge manager, its registry synced and verified the first time a
    /// cap is neither a dev cartridge's nor the bundle's. A run of the caps
    /// those provide asks no registry anything, so it runs where none can be
    /// reached.
    async fn manager(&mut self, sources: &CartridgeSources) -> Result<&CartridgeManager, ExecutionError> {
        self.local_manager(sources).await?;
        let manager = self.manager.as_mut().expect("made immediately above");
        if !self.registry_synced {
            sources.downloads.listing(manager.sync_registry()).await?;
            self.registry_synced = true;
        }
        Ok(manager)
    }

    /// The cartridge manager, which has learned what the dev cartridges
    /// provide and has asked no registry anything yet.
    async fn local_manager(&mut self, sources: &CartridgeSources) -> Result<&CartridgeManager, ExecutionError> {
        if self.manager.is_none() {
            let mut manager = CartridgeManager::new(
                sources.cartridge_dir.clone(),
                sources.registry.url().map(str::to_string),
                sources.channel,
                sources.fabric_manifest_version,
                sources.dev_binaries.clone(),
                crate::bifaci::trust::content_trust(),
                sources.fabric_registry.config().anchor.clone(),
                crate::bifaci::trust::charter_trust(),
            )
            .with_downloads(sources.downloads.clone());
            if let RegistryReach::Offline(_) = sources.registry {
                manager = manager.offline();
            }
            manager.learn_dev_cartridges().await?;
            self.manager = Some(manager);
        }
        Ok(self.manager.as_ref().expect("made immediately above"))
    }

    /// Host the cartridge that provides a peer call's cap: install it first
    /// when it comes from the registry and is not installed, as a run installs
    /// its own cap's cartridge. A cartridge already hosted is not hosted again.
    async fn host_peer_provider(
        &mut self,
        sources: &CartridgeSources,
        source: &PeerSource,
        cap_urn: &str,
    ) -> Result<(), PeerRefusal> {
        let provider = match source {
            PeerSource::Dev(path) => CartridgeRef::Dev(path.clone()),
            PeerSource::Registry(id) => {
                let manager = self.manager(sources).await.map_err(|e| registry_unreadable(cap_urn, &e))?;
                CartridgeRef::Installed(
                    manager
                        .installed_cartridge(id)
                        .await
                        .map_err(|e| install_failed(id, cap_urn, &e))?,
                )
            }
        };
        let path = provider.entry_point().to_path_buf();
        if self.registered_paths.contains(&path) {
            return Ok(());
        }
        let manager = self.manager(sources).await.map_err(|e| registry_unreadable(cap_urn, &e))?;
        let cartridge = manager
            .hostable(provider)
            .await
            .map_err(|e| start_failed(source, cap_urn, &e))?;
        let ctx = self
            .ctx
            .as_mut()
            .expect("a peer call reaches the provider only through this host's switch");
        ctx.add_cartridge_host(vec![cartridge])
            .await
            .map_err(|e| start_failed(source, cap_urn, &e))?;
        self.registered_paths.insert(path);
        Ok(())
    }

    /// Whether a dev cartridge or a bundled one declares `cap_urn` itself. A cap
    /// URN that does not parse is neither's; the registry resolution names it.
    fn provided_locally(&self, cap_urn: &str) -> bool {
        crate::urn::cap_urn::CapUrn::from_string(cap_urn)
            .map(|cap| self.local_caps.iter().any(|declared| declared.is_equivalent(&cap)))
            .unwrap_or(false)
    }

    /// Ensure every cartridge this segment's caps need is hosted on the shared switch,
    /// building the switch on first use. Idempotent per binary: a cartridge already
    /// hosted (by an earlier segment or another cap of the same binary) is not hosted
    /// again. Fails hard if a cap cannot be resolved to a cartridge — a missing plugin
    /// is exposed, never silently skipped.
    async fn ensure_hosted(
        &mut self,
        graph: &ResolvedGraph,
        rt: &CliRuntime,
    ) -> Result<(), ExecutionError> {
        let sources = &rt.sources;
        let cap_urns: Vec<&str> = graph.steps.iter().map(|step| step.cap_urn.as_str()).collect();

        // Fast path: every cap this segment needs is already hosted. This is the hot
        // path for a ForEach — bodies 2..N of the same cap must not re-resolve or
        // re-host; they just reuse the already-spawned cartridge process.
        if self.ctx.is_some() && cap_urns.iter().all(|c| self.registered_caps.contains(*c)) {
            return Ok(());
        }

        // The dev cartridges and the bundled ones are learned once, on the first
        // segment, and hosted beside the registry cartridges this segment
        // resolves, in the order they serve in.
        let mut resolved = Vec::new();
        if !self.local_registered {
            let dev = if sources.dev_binaries.is_empty() {
                Vec::new()
            } else {
                self.local_manager(sources).await?.hostable_dev_cartridges().await?
            };
            let bundled = match &sources.bundled_cartridges_dir {
                Some(dir) => discover_bundled_cartridges(
                    dir,
                    sources.channel,
                    sources.registry.url(),
                    sources.fabric_manifest_version,
                )
                .await?,
                None => Vec::new(),
            };
            resolved = in_serving_order(dev, bundled);
            for cartridge in &resolved {
                self.local_caps
                    .extend(cartridge.cap_groups.iter().flat_map(|g| g.caps.iter().map(|c| c.urn.clone())));
            }
            self.local_registered = true;
        }

        // A cap a dev cartridge or the bundle provides is theirs: it is never
        // looked up in a registry. A bundled cartridge is never published to one, and the same
        // identity fetched from a registry would be a second artifact of it, which
        // the host rightly refuses as ambiguous. Resolution's relation, as for dev
        // and registry cartridges: the cap itself (`is_equivalent`), not anything
        // that could serve it.
        let elsewhere: Vec<&str> = cap_urns
            .iter()
            .copied()
            .filter(|cap| !self.provided_locally(cap))
            .collect();
        // The registry is synced, and must verify, only when a cap is neither a
        // dev cartridge's nor the bundle's. A segment of the caps those provide
        // asks no registry anything, so it runs where none can be reached.
        if !elsewhere.is_empty() {
            // Before anything of the runs has started, a stop ends the wait for
            // the registry's list too. After that, what started may need a
            // cartridge that is installed already, which the list vouches for.
            let started = self.ctx.is_some();
            let listing = self.manager(sources);
            let manager = if started {
                listing.await?
            } else {
                sources.downloads.unless_stopped("the list of cartridges", listing).await?
            };
            resolved.extend(manager.resolve_cartridges(&elsewhere).await?);
        }

        self.host(rt, resolved).await?;

        // Every cap this segment needs is now hosted — record them so the next body of
        // this cap takes the fast path above.
        for c in &cap_urns {
            self.registered_caps.insert((*c).to_string());
        }
        Ok(())
    }

    /// Host `cartridges` on the shared switch, building the switch on first use. A
    /// cartridge already hosted (dedup by binary path) is not hosted again, and one
    /// given twice is hosted once ([`keep_new`]).
    async fn host(
        &mut self,
        rt: &CliRuntime,
        mut cartridges: Vec<HostableCartridge>,
    ) -> Result<(), ExecutionError> {
        keep_new(&mut cartridges, &self.registered_paths);

        // Build the bootstrap context on first use. `ExecutionContext::new` creates the
        // switch and starts its background frame pump, so RelayNotify capability updates
        // keep flowing between segments — the reuse invariant depends on it.
        if self.ctx.is_none() {
            // The command line is the operator's own tool: the person running it
            // decides for themselves, so its cartridges are under `full`.
            let ctx = ExecutionContext::new(
                rt.sources.fabric_registry.clone(),
                crate::bifaci::policy::HostPolicy::new(crate::bifaci::policy::NetworkPolicy::Full),
            )
            .await?;
            // Every termination folds into its run's flow summary the moment
            // it happens (the switch's terminated ring is bounded — reading it
            // later would miss some). The fold is one map update, no I/O: it
            // runs under the request-table guard.
            let flows = rt.run_flows.clone();
            ctx.switch()
                .set_terminate_observer(Box::new(move |summary| {
                    flows.accumulate_termination(summary)
                }))
                .await;
            // A cartridge's peer call to a cap no hosted cartridge serves brings
            // the cartridge that does, by the rule this run follows for its own.
            ctx.switch()
                .set_peer_provider(
                    Arc::new(CliPeerProvider {
                        host: Arc::downgrade(&rt.host),
                        sources: rt.sources.clone(),
                    }),
                    CLI_PEER_HOLD,
                )
                .map_err(|e| ExecutionError::HostError(format!("the run's switch: {e}")))?;
            // A model is downloaded for a step by a cartridge the step's own
            // asks: it is told as a cartridge's download is.
            ctx.switch()
                .set_peer_watcher(Arc::new(ModelDownloads::told_to(rt.sources.downloads.clone())))
                .map_err(|e| ExecutionError::HostError(format!("the run's switch: {e}")))?;
            self.ctx = Some(ctx);
        }

        if !cartridges.is_empty() {
            let paths: Vec<PathBuf> = cartridges.iter().map(|c| c.entry_point.clone()).collect();
            self.ctx
                .as_mut()
                .expect("bootstrap context ensured above")
                .add_cartridge_host(cartridges)
                .await?;
            self.registered_paths.extend(paths);
        }
        Ok(())
    }
}

/// Keep of `cartridges` those not `hosted` yet, each once, at its first place.
/// A run gives a dev cartridge twice when its first segment takes a registry
/// cartridge too: in its serving order, and beside what the registry resolves. A
/// host given one cartridge twice cannot tell the two apart, and offers neither.
fn keep_new(cartridges: &mut Vec<HostableCartridge>, hosted: &HashSet<PathBuf>) {
    let mut seen: HashSet<PathBuf> = HashSet::new();
    cartridges.retain(|cartridge| !hosted.contains(&cartridge.entry_point) && seen.insert(cartridge.entry_point.clone()));
}

/// A run's dev cartridges and bundled ones in the order they are attached: the
/// router sends a call to the first attached of the cartridges that provide its
/// cap equally, so the first to serve is attached first.
fn in_serving_order(dev: Vec<HostableCartridge>, bundled: Vec<HostableCartridge>) -> Vec<HostableCartridge> {
    let mut copies: Vec<(CartridgeSource, Option<HostableCartridge>)> = bundled
        .into_iter()
        .map(|cartridge| (CartridgeSource::Bundle, Some(cartridge)))
        .chain(dev.into_iter().map(|cartridge| (CartridgeSource::Dev, Some(cartridge))))
        .collect();
    let sources: Vec<CartridgeSource> = copies.iter().map(|(source, _)| source.clone()).collect();
    serving_order(&sources)
        .into_iter()
        .map(|at| copies[at].1.take().expect("each copy has one place in the order"))
        .collect()
}

impl CliRuntime {
    /// Host the cartridge `id` to inspect a file's content, and return the switch
    /// once the switch knows the cartridge by that id, so an adapter-selection
    /// request can be addressed to it. The switch, and the cartridge on it, are
    /// the ones a run of this runtime uses: a cartridge started to inspect an
    /// input is the one that later runs on it. A cartridge already hosted is not
    /// hosted again.
    ///
    /// The cartridge is waited for while it is being started; one that could
    /// not be started, or whose host failed, is an error naming it and why
    /// (`NotReady`), said as soon as it is known.
    pub async fn host_inspector(
        &self,
        id: &str,
        cartridge: HostableCartridge,
    ) -> Result<Arc<RelaySwitch>, NotReady> {
        let switch = {
            let mut host = self.host.lock().await;
            host.host(self, vec![cartridge]).await.map_err(|e| NotReady::HostFailed {
                host: format!("the host of '{id}'"),
                reason: e.to_string(),
            })?;
            host.ctx
                .as_ref()
                .expect("hosting builds the bootstrap context")
                .switch()
                .clone()
        };
        switch.wait_for_cartridge(id, CAP_DISPATCH_READY_TIMEOUT).await?;
        Ok(switch)
    }
}

#[async_trait]
impl EngineRuntime for CliRuntime {
    async fn segment_switch(
        &self,
        graph: &ResolvedGraph,
    ) -> Result<Arc<RelaySwitch>, ExecutionError> {
        let mut host = self.host.lock().await;
        host.ensure_hosted(graph, self).await?;
        Ok(host
            .ctx
            .as_ref()
            .expect("ensure_hosted guarantees a bootstrap context")
            .switch()
            .clone())
    }

    async fn activity_timeout_secs(&self, graph: &ResolvedGraph) -> Result<u64, ExecutionError> {
        segment_activity_timeout(graph)
    }

    fn run_downloads(&self) -> Arc<Downloads> {
        self.sources.downloads.clone()
    }

    fn trace_sink(&self) -> Option<Arc<ProtocolTraceSink>> {
        self.trace_sink.clone()
    }

    fn flow_observer(&self) -> Option<&dyn crate::orchestrator::stream_io::FlowObserver> {
        Some(&self.unscoped_recorder)
    }

    fn on_host_feed_open(&self, handle: &crate::bifaci::live_feed::LiveFeedHandle) {
        self.register_host_tap(handle);
    }

    /// Persist every terminal sink through a [`CliDiskWriter`] part-file in the
    /// emit directory. This is what lets an UNBOUNDED terminal (a live capture)
    /// stream to disk instead of hitting the L16 buffering refusal; bounded
    /// terminals take the identical path — one code path, no special cases.
    fn writer_factory(
        &self,
    ) -> Option<Box<crate::orchestrator::stream_io::SegmentWriterFactory>> {
        let dir = self.persist_dir.clone();
        let seq = self.writer_seq.clone();
        let parts = self.parts.clone();
        Some(Box::new(move |sink: &str, coordinate| {
            let n = seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            // `n` alone makes the name unique; the run it belongs to makes it
            // readable — every enclosing run's index, outermost first.
            let tag = match &coordinate {
                Some(c) => {
                    let run: Vec<String> = c
                        .enclosing
                        .iter()
                        .map(|outer| outer.body_index)
                        .chain(std::iter::once(c.body_index))
                        .map(|index| index.to_string())
                        .collect();
                    format!("{n}.{sink}.b{}", run.join("-"))
                }
                None => format!("{n}.{sink}"),
            };
            Box::new(crate::orchestrator::cli_writer::CliDiskWriter::new(
                dir.clone(),
                sink,
                tag,
                parts.clone(),
                coordinate,
            ))
        }))
    }

    fn fabric_registry(&self) -> Arc<FabricRegistry> {
        self.sources.fabric_registry.clone()
    }

    async fn map_failure_policy(&self) -> Result<MapFailurePolicy, ExecutionError> {
        Ok(self.map_failure_policy)
    }
}

/// What brings the cartridge a peer call needs, for the run's switch: the rule
/// a run follows for its own cap's cartridge — a dev cartridge it was given,
/// else the registry's, installed when it is not installed — applied to the
/// cap the peer call named.
struct CliPeerProvider {
    host: std::sync::Weak<Mutex<CliHost>>,
    sources: Arc<CartridgeSources>,
}

#[async_trait]
impl PeerProvider for CliPeerProvider {
    async fn provision(&self, cap_urn: &str) -> Result<PeerProvision, PeerRefusal> {
        // A refusal crosses to the calling cartridge as text, and comes back
        // as its step's failure: the capability is called by its short name
        // here, where the fabric is at hand.
        let called = capability_called(&self.sources.fabric_registry, cap_urn).await;
        let by_name = |refusal: PeerRefusal| naming(refusal, cap_urn, &called);
        let PeerProvision { ready, on_expiry } = self.provide(cap_urn).await.map_err(by_name)?;
        let cap_urn = cap_urn.to_string();
        let (expired_urn, expired_called) = (cap_urn.clone(), called.clone());
        Ok(PeerProvision {
            ready: Box::pin(async move { ready.await.map_err(|refusal| naming(refusal, &cap_urn, &called)) }),
            on_expiry: Box::new(move || naming(on_expiry(), &expired_urn, &expired_called)),
        })
    }

    fn last_moved(&self) -> Option<std::time::Instant> {
        self.sources.downloads.last_moved()
    }
}

impl CliPeerProvider {
    /// [`PeerProvider::provision`], its refusals naming the cap by its URN.
    async fn provide(&self, cap_urn: &str) -> Result<PeerProvision, PeerRefusal> {
        let host = self.host.upgrade().ok_or_else(|| run_over(cap_urn))?;
        let source = {
            let mut host = host.lock().await;
            let manager = host
                .manager(&self.sources)
                .await
                .map_err(|e| registry_unreadable(cap_urn, &e))?;
            manager
                .peer_provider_of(cap_urn)
                .await
                .map_err(|e| not_provided(&self.sources.registry, cap_urn, &e))?
        };
        let (late, downloads, late_urn) = (source.clone(), self.sources.downloads.clone(), cap_urn.to_string());
        let on_expiry = Box::new(move || {
            let at = match &late {
                PeerSource::Registry(id) => downloads.at(id),
                PeerSource::Dev(_) => None,
            };
            not_ready_in_time(&late, &late_urn, at, CLI_PEER_HOLD.deadline)
        });
        let weak = self.host.clone();
        let sources = self.sources.clone();
        let cap_urn = cap_urn.to_string();
        Ok(PeerProvision {
            ready: Box::pin(async move {
                let host = weak.upgrade().ok_or_else(|| run_over(&cap_urn))?;
                let mut host = host.lock().await;
                host.host_peer_provider(&sources, &source, &cap_urn).await
            }),
            on_expiry,
        })
    }
}

/// What a capability a cartridge asks for is called: its short name, or its
/// title where it has none. A call may ask for less than a definition says,
/// and is then called by the capabilities that would serve it, `a or b`. The
/// URN itself, for one this fabric has nothing for.
async fn capability_called(registry: &FabricRegistry, cap_urn: &str) -> String {
    if let Ok(Some(alias)) = registry.display_alias_for_urn(cap_urn) {
        return alias;
    }
    // A name is a label: where the definitions cannot be read, the refusal it
    // is for is still said, with the URN.
    let (Ok(asked), Ok(caps)) = (crate::CapUrn::from_string(cap_urn), registry.get_cached_caps().await) else {
        return cap_urn.to_string();
    };
    let mut serving: Vec<String> = caps
        .iter()
        .filter(|cap| !cap.is_abstract && cap.urn.is_dispatchable(&asked))
        .map(|cap| if cap.aliases.is_empty() { cap.title.clone() } else { cap.primary_alias().to_string() })
        .collect();
    serving.sort();
    serving.dedup();
    match serving.len() {
        0 => cap_urn.to_string(),
        1..=3 => serving.join(" or "),
        more => format!("{} or {} others", serving[0], more - 1),
    }
}

/// `refusal` with the capability called `called` where its text has the URN.
fn naming(refusal: PeerRefusal, cap_urn: &str, called: &str) -> PeerRefusal {
    PeerRefusal { message: refusal.message.replace(cap_urn, called), ..refusal }
}

/// The refusals a held peer call ends with. Each names what is missing, and
/// its hint is the command that brings it outside a run when there is one: a
/// calling cartridge that forwards the peer's error makes this refusal its
/// step's failure, hint and all.
fn refusal(code: &str, class: crate::failure::AttributionClass, message: String) -> PeerRefusal {
    PeerRefusal { code: code.to_string(), class, message, hint: None }
}

fn hinted(refusal: PeerRefusal, hint: String) -> PeerRefusal {
    PeerRefusal { hint: Some(hint), ..refusal }
}

fn run_over(cap_urn: &str) -> PeerRefusal {
    refusal(
        crate::EngineCode::PeerProviderFailed.as_str(),
        crate::failure::AttributionClass::Internal,
        format!("the run ended before a cartridge providing {cap_urn} was started"),
    )
}

/// The registry could not be read to find what provides a peer call's cap.
/// The next step is the one the registry's state warrants, as every command
/// that reads the registry gives it; a failure that is not the registry's
/// answer is the host's own.
fn registry_unreadable(cap_urn: &str, error: &ExecutionError) -> PeerRefusal {
    let said = refusal(
        crate::EngineCode::CartridgeRegistryUnavailable.as_str(),
        error.attribution_class(),
        format!(
            "no cartridge this run hosts provides {cap_urn}, and the cartridge registry \
             could not be read to find one: {error}"
        ),
    );
    match error.failure_hint() {
        Some(hint) => hinted(said, hint.to_string()),
        None => hinted(said, "run it again; if it keeps failing, report it".to_string()),
    }
}

fn not_provided(registry: &RegistryReach, cap_urn: &str, error: &ExecutionError) -> PeerRefusal {
    match (error, registry) {
        (ExecutionError::CartridgeNotFound { .. }, RegistryReach::Registry(_)) => refusal(
            crate::EngineCode::NoHandler.as_str(),
            crate::failure::AttributionClass::Environment,
            format!("no cartridge — bundled, installed or in the registry — provides {cap_urn}"),
        ),
        (ExecutionError::CartridgeNotFound { .. }, RegistryReach::Offline(registry)) => refusal(
            crate::EngineCode::NoHandler.as_str(),
            crate::failure::AttributionClass::Environment,
            format!(
                "no cartridge — bundled, installed or listed by the manifest {registry} last gave — provides {cap_urn}"
            ),
        ),
        (ExecutionError::CartridgeOffline { reason, hint }, _) => hinted(
            refusal(
                crate::EngineCode::CartridgeOffline.as_str(),
                crate::failure::AttributionClass::Environment,
                reason.clone(),
            ),
            hint.clone(),
        ),
        (ExecutionError::CartridgeNotFound { .. }, RegistryReach::NoRegistry) => refusal(
            crate::EngineCode::NoHandler.as_str(),
            crate::failure::AttributionClass::Environment,
            format!("no cartridge on this machine provides {cap_urn}, and this build names no cartridge registry"),
        ),
        (other, _) => refusal(
            crate::EngineCode::PeerProviderFailed.as_str(),
            crate::failure::AttributionClass::Internal,
            format!("finding the cartridge that provides {cap_urn} failed: {other}"),
        ),
    }
}

fn install_failed(id: &str, cap_urn: &str, error: &ExecutionError) -> PeerRefusal {
    if let ExecutionError::NotFetched { .. } = error {
        return refusal(
            crate::EngineCode::Cancelled.as_str(),
            crate::failure::AttributionClass::User,
            format!("{error}, which provides {cap_urn}"),
        );
    }
    if let ExecutionError::CartridgeOffline { reason, hint } = error {
        return hinted(
            refusal(
                crate::EngineCode::CartridgeOffline.as_str(),
                crate::failure::AttributionClass::Environment,
                format!("{id} provides {cap_urn}, and {reason}"),
            ),
            hint.clone(),
        );
    }
    if let ExecutionError::CartridgeNotUpdated { reason, hint } = error {
        return hinted(
            refusal(
                crate::EngineCode::CartridgeRefused.as_str(),
                crate::failure::AttributionClass::Environment,
                format!("{id} provides {cap_urn}, and {reason}"),
            ),
            hint.clone(),
        );
    }
    if let Some((refused, dir)) = error.refused_cartridge() {
        return hinted(
            refusal(
                crate::EngineCode::CartridgeRefused.as_str(),
                crate::failure::AttributionClass::Environment,
                format!(
                    "the installed {refused} in {}, which provides {cap_urn}, cannot be used: {}",
                    dir.display(),
                    error.failure_reason()
                ),
            ),
            crate::orchestrator::executor::replace_refused_cartridge(refused, dir),
        );
    }
    hinted(
        refusal(
            crate::EngineCode::CartridgeInstallFailed.as_str(),
            crate::failure::AttributionClass::Environment,
            format!("{id} provides {cap_urn} and is not installed, and installing it failed: {error}"),
        ),
        format!("capdag cartridge install {id}"),
    )
}

fn start_failed(source: &PeerSource, cap_urn: &str, error: &ExecutionError) -> PeerRefusal {
    refusal(
        crate::EngineCode::CartridgeUnavailable.as_str(),
        error.attribution_class(),
        format!("{}, which provides {cap_urn}, could not be started: {error}", provider_name(source)),
    )
}

fn not_ready_in_time(
    source: &PeerSource,
    cap_urn: &str,
    at: Option<CartridgeDownload>,
    deadline: std::time::Duration,
) -> PeerRefusal {
    let still = deadline.as_secs();
    let mb = |bytes: u64| format!("{} MB", (bytes + 500_000) / 1_000_000);
    let (message, hint) = match source {
        PeerSource::Registry(id) => match at {
            Some(at) if at.state == DownloadState::Installed => (
                format!("{id}, which provides {cap_urn}, was installed and did not start within {still} s: it is kept"),
                Some("run the command again: it is not downloaded a second time".to_string()),
            ),
            Some(at) => (
                format!(
                    "the download of {id}, which provides {cap_urn}, stopped: nothing came for {still} s, after {}{}. \
                     Nothing of it is kept",
                    mb(at.bytes),
                    at.of.map(|of| format!(" of {}", mb(of))).unwrap_or_default()
                ),
                Some(format!("check the connection, then: capdag cartridge install {id}; and run the command again")),
            ),
            None => (
                format!("nothing of {id}, which provides {cap_urn}, came for {still} s"),
                Some(format!("check the connection, then: capdag cartridge install {id}; and run the command again")),
            ),
        },
        PeerSource::Dev(path) => (
            format!(
                "the dev cartridge {}, which provides {cap_urn}, was not started within {} s",
                path.display(),
                deadline.as_secs()
            ),
            None,
        ),
    };
    PeerRefusal {
        hint,
        ..refusal(
            crate::EngineCode::PeerProviderTimeout.as_str(),
            crate::failure::AttributionClass::Environment,
            message,
        )
    }
}

fn provider_name(source: &PeerSource) -> String {
    match source {
        PeerSource::Registry(id) => id.clone(),
        PeerSource::Dev(path) => format!("the dev cartridge {}", path.display()),
    }
}

impl Drop for CliHost {
    /// Tear down the long-lived in-process cartridge host. `ExecutionContext` has no
    /// `Drop`, so aborting its host tasks — which kills the cartridge child processes —
    /// must be explicit here, or every `CliRuntime` (one per CLI run / per scenario
    /// test) would leak its cartridge processes. It runs when the last holder lets
    /// go: the runtime, or a peer provider still hosting a cartridge when the
    /// runtime went. `shutdown()` is synchronous (it only aborts task handles), so it
    /// is safe to call from `drop`.
    fn drop(&mut self) {
        if let Some(ctx) = self.ctx.take() {
            let _ = ctx.shutdown();
        }
    }
}

#[cfg(test)]
mod registry_refusal_tests {
    use super::*;

    // TEST20333: a download a peer call waited for, that stopped, is said with
    // how far it came, that nothing of it is kept, and what to do; one that came
    // and did not start is said to be kept.
    #[test]
    fn test20333_a_download_that_stopped_is_said_with_how_far_it_came() {
        let downloads = Downloads::default();
        assert_eq!(downloads.last_moved(), None);
        let at = |state, bytes| CartridgeDownload {
            cartridge: "ggufcartridge".to_string(),
            version: "2.7.1".to_string(),
            state,
            bytes,
            of: Some(962_000_000),
            updates: None,
            removed: Vec::new(),
        };
        let said = |downloads: &Downloads| {
            let source = PeerSource::Registry("ggufcartridge".to_string());
            not_ready_in_time(&source, "llm-inference", downloads.at("ggufcartridge"), std::time::Duration::from_secs(100))
        };
        assert!(said(&downloads).message.starts_with("nothing of ggufcartridge"));
        downloads.say(crate::orchestrator::executor::DownloadNews::Cartridge(at(DownloadState::Coming, 235_000_000)));
        assert!(downloads.last_moved().is_some_and(|moved| moved.elapsed().as_secs() < 60));
        let stopped = said(&downloads);
        assert_eq!(
            stopped.message,
            "the download of ggufcartridge, which provides llm-inference, stopped: nothing came for 100 s, \
             after 235 MB of 962 MB. Nothing of it is kept"
        );
        assert!(stopped.hint.unwrap().starts_with("check the connection, then: capdag cartridge install ggufcartridge"));
        downloads.say(crate::orchestrator::executor::DownloadNews::Cartridge(at(DownloadState::Installed, 962_000_000)));
        assert!(said(&downloads).message.ends_with("did not start within 100 s: it is kept"));
        assert_eq!(downloads.at("imagecartridge"), None);
    }

    // TEST25085: a peer call whose hold expires is told of the download of the
    // cartridge it waited for: the one the registry provides its cap with, how
    // much there is of it, and the command that installs it. What the runtime
    // downloads is what its runs hold a step's silence against.
    #[tokio::test]
    async fn test25085_an_expired_hold_asks_for_the_cartridge_it_waited_for() {
        use crate::orchestrator::executor::offline_cartridges_tests::{Published, ID};
        let cap = crate::bifaci::cartridge_repo::tests::build_cap(CAP, "Extract text", "extract-text");
        let published = Published::never_coming(vec![cap], 3_000_000).await;
        let dir = tempfile::tempdir().unwrap();
        let runtime = Arc::new(CliRuntime::new(
            dir.path().to_path_buf(),
            RegistryReach::NoRegistry,
            CartridgeChannel::Release,
            crate::FABRIC_MANIFEST_VERSION,
            Vec::new(),
            None,
            Arc::new(FabricRegistry::new_for_test()),
            None,
            dir.path().to_path_buf(),
        ));
        // The test's registry is signed by a line of its own, which no build
        // trusts: its manager is given to the host as made.
        let mut manager = published.manager(dir.path()).with_downloads(runtime.downloads().clone());
        manager.init().await.expect("the signed registry syncs");
        {
            let mut host = runtime.host.lock().await;
            host.manager = Some(manager);
            host.registry_synced = true;
        }
        let provider = CliPeerProvider { host: Arc::downgrade(&runtime.host), sources: runtime.sources.clone() };
        let PeerProvision { ready, on_expiry } = provider.provision(CAP).await.expect("the registry provides it");
        let bringing = tokio::spawn(ready);
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            while runtime.downloads().at(ID).is_none() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("its download begins");

        let expired = on_expiry();
        bringing.abort();
        assert_eq!(expired.code, crate::EngineCode::PeerProviderTimeout.as_str());
        assert!(expired.message.starts_with(&format!("the download of {ID}, which provides ")), "{}", expired.message);
        assert!(expired.message.contains(" of 3 MB. "), "{}", expired.message);
        let hint = expired.hint.expect("what to do");
        assert!(hint.contains(&format!("capdag cartridge install {ID};")), "{hint}");

        let scope = runtime.scope(RunKey { run: 0, strand: 0 }, None);
        assert!(Arc::ptr_eq(&scope.run_downloads(), runtime.downloads()));
    }

    use crate::bifaci::registry_verdict::RegistryVerdictState;

    const CAP: &str = "cap:in=\"media:pdf\";extract-text;out=\"media:enc=utf8\"";

    fn not_verified(state: RegistryVerdictState, detail: &str) -> ExecutionError {
        ExecutionError::RegistryNotVerified {
            registry_url: "https://cartridges.example".to_string(),
            state,
            detail: detail.to_string(),
        }
    }

    // TEST20279: a refused peer call calls the capability by its short name,
    // by those that would serve it where the call asks for less than one
    // definition, and by its URN only where the fabric has nothing for it.
    #[tokio::test]
    async fn test20279_a_refused_peer_call_names_the_capability() {
        use crate::machine::test_fixtures::{build_cap, registry_with};
        let mut gguf = build_cap(r#"cap:gguf;in="media:enc=utf8";infer;out="media:enc=utf8;tokens""#, "Infer (GGUF)", &["media:enc=utf8"], "media:enc=utf8;tokens");
        gguf.aliases = vec!["infer-gguf".to_string()];
        let mut mlx = build_cap(r#"cap:in="media:enc=utf8";infer;mlx;out="media:enc=utf8;tokens""#, "Infer (MLX)", &["media:enc=utf8"], "media:enc=utf8;tokens");
        mlx.aliases = vec!["infer-mlx".to_string()];
        let exact = gguf.urn.to_string();
        let registry = registry_with(vec![gguf, mlx]);

        assert_eq!(capability_called(&registry, &exact).await, "infer-gguf");
        let either = r#"cap:in="media:enc=utf8";infer;out="media:enc=utf8;tokens""#;
        assert_eq!(capability_called(&registry, either).await, "infer-gguf or infer-mlx");
        let nobodys = r#"cap:in="media:enc=utf8";juggle;out="media:enc=utf8;balls""#;
        assert_eq!(capability_called(&registry, nobodys).await, nobodys);

        let refused = install_failed("ggufcartridge", &exact, &ExecutionError::CartridgeDownloadFailed("no room".to_string()));
        assert!(refused.message.contains("cap:"), "{}", refused.message);
        let said = naming(refused.clone(), &exact, "infer-gguf");
        assert!(said.message.starts_with("ggufcartridge provides infer-gguf and is not installed"), "{}", said.message);
        assert_eq!((said.code, said.class, said.hint), (refused.code, refused.class, refused.hint));
    }

    // TEST24403: a peer call whose cartridge registry answered badly is
    // refused with the next step the registry's state warrants: an HTTP 404
    // is to be tried later or run offline, an unsigned manifest is run
    // offline on what was installed before, a signature this build cannot
    // read is an update of capdag; none of them is to check the connection.
    #[test]
    fn test24403_a_peer_calls_registry_refusal_takes_the_states_hint() {
        for (state, detail, hint) in [
            (
                RegistryVerdictState::HttpError,
                "https://cartridges.example/v6/manifest answered HTTP 404",
                "run it again later, or with --offline to use the installed cartridges",
            ),
            (
                RegistryVerdictState::Unsigned,
                "https://cartridges.example/v6/manifest.sig answered HTTP 404",
                "run it with --offline to use only the cartridges installed before",
            ),
            (
                RegistryVerdictState::Unverifiable,
                "the envelope's format is one this build does not read",
                "update capdag, then run it again: capdag self update",
            ),
        ] {
            let refused = registry_unreadable(CAP, &not_verified(state, detail));
            assert_eq!(refused.code, crate::EngineCode::CartridgeRegistryUnavailable.as_str());
            assert_eq!(refused.class, crate::failure::AttributionClass::Environment);
            let cause = state.cause("https://cartridges.example", detail);
            assert!(refused.message.ends_with(&format!("could not be read to find one: {cause}")), "{state:?}: {}", refused.message);
            assert_eq!(refused.hint.as_deref(), Some(hint), "{state:?}");
            assert!(!hint.contains("connect"), "{state:?}: {hint}");
        }
    }
}

#[cfg(test)]
mod serving_tests {
    use super::*;
    use crate::bifaci::cartridge_repo::tests::{build_cap, build_cap_group};
    use crate::CapUrn;

    const STAMP: &str = "cap:in=\"media:void\";stamp;out=\"media:void\"";
    const PRESS: &str = "cap:in=\"media:void\";press;out=\"media:void\"";

    fn copy(from: &str, version: &str, caps: &[&str]) -> HostableCartridge {
        let caps = caps.iter().map(|urn| build_cap(urn, urn, "cap")).collect();
        HostableCartridge {
            entry_point: PathBuf::from(from).join("stamper"),
            version_dir: None,
            identity: Some(("stamper".to_string(), version.to_string(), CartridgeChannel::Release)),
            cap_groups: vec![build_cap_group("stamp", caps, vec![])],
            bundle_sha256: None,
        }
    }

    // TEST20312: a cartridge is hosted once, at its first place, however often a
    // run gives it: a dev cartridge comes in the run's serving order and again
    // beside a registry cartridge the same segment takes, and a host given one
    // twice offers nothing of it. One that is hosted already is not given again.
    #[test]
    fn test20312_a_cartridge_given_twice_is_hosted_once() {
        let mut given = vec![
            copy("dev", "0.2.0", &[STAMP]),
            copy("bundle", "0.1.0", &[PRESS]),
            copy("dev", "0.2.0", &[STAMP]),
            copy("registry", "1.0.0", &[PRESS]),
        ];
        let hosted: HashSet<PathBuf> = [PathBuf::from("bundle/stamper")].into();
        keep_new(&mut given, &hosted);
        let kept: Vec<&PathBuf> = given.iter().map(|cartridge| &cartridge.entry_point).collect();
        assert_eq!(kept, [&PathBuf::from("dev/stamper"), &PathBuf::from("registry/stamper")]);
    }

    // TEST8983: a cap both a bundled cartridge and a dev install of it provide
    // runs on the dev one, and a cap only the bundled one provides runs on the
    // bundled one: the dev cartridge is attached first, and the router takes
    // the first attached of the cartridges that provide a cap.
    #[test]
    fn test8983_a_cap_both_bundled_and_dev_installed_runs_on_the_dev_cartridge() {
        let attached = in_serving_order(
            vec![copy("dev", "0.2.0", &[STAMP])],
            vec![copy("bundle", "0.1.0", &[STAMP, PRESS])],
        );
        let (owners, caps): (Vec<&PathBuf>, Vec<CapUrn>) = attached
            .iter()
            .flat_map(|cartridge| {
                cartridge.cap_groups[0].caps.iter().map(|cap| (&cartridge.entry_point, cap.urn.clone()))
            })
            .unzip();
        let runs_on = |cap: &str| {
            let request = CapUrn::from_string(cap).unwrap();
            owners[CapUrn::select_route(&caps, &request, None).expect("a cartridge provides it")].clone()
        };
        assert_eq!(runs_on(STAMP), PathBuf::from("dev/stamper"));
        assert_eq!(runs_on(PRESS), PathBuf::from("bundle/stamper"));
    }
}
