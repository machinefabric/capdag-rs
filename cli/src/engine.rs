//! The capdag binary's host: the engine itself, bound to what this build was
//! built for — its channel, cartridge registry and fabric.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;

use capdag_tuikit::cli::host::{CartridgeStore, Host, HostError, RunHost, RunSetup, Update};
use capdag::bifaci::cartridge_repo::CartridgeChannel;
use capdag::bifaci::live_feed::{StopInputsError, StopInputsOutcome};
use capdag::cartridge_discovery::{
    discover_cartridges, DiscoveredCartridge, DiscoveryIdentity, OpenPolicy,
};
use capdag::fabric::registry::{FabricRegistry, FabricRegistryError, RegistryConfig};
use capdag::input_resolver::{CartridgeAdapterInvoker, RelaySwitchAdapterInvoker};
use capdag::orchestrator::cli_runtime::{CliRuntime, RegistryReach};
use capdag::orchestrator::cli_session::{finish_strand, spawn_strand, EmitTarget, PlannedStrand, StrandHandle, StrandReport};
use capdag::orchestrator::executor::{BundledProvider, CartridgeAdapterGroups, CartridgeManager, HostableCartridge};
use capdag::orchestrator::machine_plan::StrandPlan;
use capdag::orchestrator::observe::{RunKey, RunObserver};
use capdag::orchestrator::run_control::RunControl;
use capdag::{Cap, CapGroup, CapManifest, CapUrn, ExecutionError, PipelineResult};

/// Distribution channel of this build. `MFR_CARTRIDGE_CHANNEL` is set by the
/// workspace build for every cargo invocation: a release build orchestrates
/// release cartridges only, a nightly build nightly ones — channels never
/// cross.
pub const BUILD_CHANNEL: CartridgeChannel = CartridgeChannel::from_build_env(env!("MFR_CARTRIDGE_CHANNEL"));

/// The cartridge registry this build is bound to, baked as the engine's is:
/// `None` for a dev build (dev and bundled cartridges only).
pub const BAKED_REGISTRY_URL: Option<&str> =
    capdag::registry_url_from_build_env(option_env!("MFR_CARTRIDGE_REGISTRY_URL"));

/// The anchor of the fabric this build resolves caps, media and aliases
/// against, baked from the selected environment. The cartridge and fabric
/// registries move together (build.rs refuses a product build that bakes one
/// without the other).
pub const BAKED_FABRIC_REGISTRY_URL: Option<&str> = option_env!("CDG_FABRIC_REGISTRY_URL");

/// The engine, as this build is bound to it.
pub struct EngineHost {
    /// A registry opened already, which every command resolves against in
    /// place of the fabric: what a test of the commands gives them.
    registry: Option<Arc<FabricRegistry>>,
    /// The cartridge registry the engine is bound to: this build's
    /// ([`BAKED_REGISTRY_URL`]), or none for a build bound to none.
    cartridge_registry: Option<String>,
}

impl EngineHost {
    pub fn new() -> Self {
        Self { registry: None, cartridge_registry: BAKED_REGISTRY_URL.map(str::to_string) }
    }

    /// An engine whose commands resolve against `registry`, opened already,
    /// bound to this build's cartridge registry.
    pub fn on_registry(registry: Arc<FabricRegistry>) -> Self {
        Self { registry: Some(registry), ..Self::new() }
    }

    /// This engine, bound to the cartridge registry at `url` in place of this
    /// build's: what a test of a run that would reach for one gives it.
    pub fn bound_to(self, url: impl Into<String>) -> Self {
        Self { cartridge_registry: Some(url.into()), ..self }
    }

    fn user_cartridge_dir(&self) -> Result<PathBuf, HostError> {
        user_cartridge_dir().ok_or(HostError::NoHome)
    }
}

impl Default for EngineHost {
    fn default() -> Self {
        Self::new()
    }
}

/// The per-user cartridge install root, `~/.capdag/cartridges`, in the
/// `{registry_slug}/{channel}/{name}/{version}/` tree every host uses.
pub fn user_cartridge_dir() -> Option<PathBuf> {
    dirs::home_dir().map(|home| home.join(".capdag").join("cartridges"))
}

/// The settings set on this machine (`capdag setting`),
/// `~/.capdag/settings.json`, beside the cartridges.
pub fn user_settings_file() -> Option<PathBuf> {
    dirs::home_dir().map(|home| home.join(".capdag").join("settings.json"))
}

/// The cartridges that keep a cache of their own and are told by their host
/// where it is: each cartridge's id and the variable it reads. A host keeps
/// this contract for every cartridge it starts, as the engines do: without
/// it, fetchcartridge answers no lookup and marketcartridge refuses what needs
/// its cache.
pub const CARTRIDGE_CACHE_ROOTS: [(&str, &str); 2] = [
    ("fetchcartridge", "FETCHCARTRIDGE_CACHE_DIR"),
    ("marketcartridge", "MARKETCARTRIDGE_CACHE_DIR"),
];

/// The folder under which the command keeps its cartridges' caches,
/// `<os cache>/capdag/cartridges`: beside the fabric's cache, in a folder no
/// registry's slug can name, so clearing the fabric's cache leaves it.
pub fn cartridge_cache_dir() -> Option<PathBuf> {
    dirs::cache_dir().map(|cache| cache.join("capdag").join("cartridges"))
}

/// Give every cartridge this process starts the cache folders of
/// [`CARTRIDGE_CACHE_ROOTS`]: each variable the environment does not name
/// already is set to the cartridge's own folder under
/// [`cartridge_cache_dir`], made if it is missing. Cartridges inherit this
/// process's environment, so this runs once, before any thread is started.
///
/// With no per-user cache folder on this machine nothing is set, and a
/// cartridge that needs its folder refuses the request, naming the variable.
pub fn bind_cartridge_caches() -> Result<(), HostError> {
    let Some(root) = cartridge_cache_dir() else {
        return Ok(());
    };
    for (id, variable) in CARTRIDGE_CACHE_ROOTS {
        if std::env::var_os(variable).is_some() {
            continue;
        }
        let dir = root.join(id);
        std::fs::create_dir_all(&dir).map_err(|e| HostError::File {
            path: dir.clone(),
            done: "made",
            error: e,
        })?;
        std::env::set_var(variable, &dir);
    }
    Ok(())
}

/// The cartridges shipped beside this binary, in a packaged build; `None` for a
/// bare `cargo run`. The executable is canonicalized so a launcher symlink on
/// PATH (`/usr/bin/capdag`, Homebrew's `bin/capdag`) finds the tree beside the
/// real binary.
pub fn bundled_cartridges_dir() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|exe| bundled_cartridges_dir_for_exe(&exe))
}

/// The `bundled-cartridges/` tree beside a launcher path, following symlinks.
pub fn bundled_cartridges_dir_for_exe(exe: &Path) -> Option<PathBuf> {
    std::fs::canonicalize(exe)
        .ok()
        .and_then(|real| real.parent().map(|dir| dir.join("bundled-cartridges")))
        .filter(|dir| dir.is_dir())
}

/// The directories of cartridge `id` under a cartridge root:
/// `{slug}/v{n}/{channel}/{id}/`.
fn cartridge_dirs(root: &Path, id: &str) -> Result<Vec<PathBuf>, HostError> {
    let mut found = Vec::new();
    for slug in subdirs(root)? {
        for version_level in subdirs(&slug)? {
            for channel in subdirs(&version_level)? {
                let dir = channel.join(id);
                if dir.is_dir() {
                    found.push(dir);
                }
            }
        }
    }
    Ok(found)
}

/// The name of the folder `up` levels above `dir`: the registry folder, or
/// `dev`, of a directory under a cartridge root.
fn folder_at(dir: &Path, up: usize) -> String {
    dir.ancestors()
        .nth(up)
        .and_then(Path::file_name)
        .unwrap_or_else(|| panic!("{} is not in a cartridge folder", dir.display()))
        .to_string_lossy()
        .into_owned()
}

fn subdirs(dir: &Path) -> Result<Vec<PathBuf>, HostError> {
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let entries = std::fs::read_dir(dir).map_err(|e| HostError::File {
        path: dir.to_path_buf(),
        done: "read",
        error: e,
    })?;
    Ok(entries.filter_map(Result::ok).map(|e| e.path()).filter(|p| p.is_dir()).collect())
}

#[async_trait]
impl Host for EngineHost {
    fn bind_fabric(&self, flag: Option<&str>) {
        // The registry reads one value from one place, the environment, so the
        // choice is written there before any registry is made.
        if let Some(url) = flag {
            std::env::set_var("CDG_FABRIC_REGISTRY_URL", url);
        } else if std::env::var_os("CDG_FABRIC_REGISTRY_URL").is_none() {
            if let Some(url) = BAKED_FABRIC_REGISTRY_URL {
                std::env::set_var("CDG_FABRIC_REGISTRY_URL", url);
            }
        }
    }

    fn fabric_anchor(&self) -> String {
        RegistryConfig::default().anchor
    }

    async fn open_fabric(&self, offline: bool, afresh: bool) -> Result<Arc<FabricRegistry>, FabricRegistryError> {
        if let Some(registry) = &self.registry {
            registry.set_offline(offline);
            return Ok(registry.clone());
        }
        let config = RegistryConfig::default().with_bypass_cache(afresh);
        let registry = FabricRegistry::with_config(config).await?;
        registry.set_offline(offline);
        // Online, what a command asks of the fabric as a whole (its caps,
        // file types, live feeds, aliases and dims) is cached at once, so a
        // later command answers it offline, and machine notation finds every
        // alias in memory. A no-op once it is cached. A host that cannot be
        // reached leaves the registry marked unreachable: the command goes on
        // with what is cached, as `--offline` would, and says so once
        // (`FabricRegistry::unreachable`). A fetch afresh is to have the
        // fabric from the registry, and is refused without it.
        if !offline {
            match registry.cache_for_offline().await {
                Ok(_) => {}
                Err(FabricRegistryError::Unreachable(_)) if !afresh => {}
                Err(error) => return Err(error),
            }
        }
        Ok(Arc::new(registry))
    }

    fn fabric_cached(&self) -> Result<bool, FabricRegistryError> {
        // A test's registry is opened already: it is the fabric.
        if self.registry.is_some() {
            return Ok(true);
        }
        FabricRegistry::is_cached(&RegistryConfig::default(), capdag::FABRIC_MANIFEST_VERSION)
    }

    async fn clear_fabric_cache(&self) -> Result<PathBuf, FabricRegistryError> {
        // Cleared without opening a registry on it: a cache holding a corrupt
        // entry is one a registry refuses to open, and clearing is what that
        // refusal says to do. The folder is the one every other command reads:
        // the fabric this process is bound to, at the manifest version it is
        // built for.
        FabricRegistry::clear_cache_of(&RegistryConfig::default(), capdag::FABRIC_MANIFEST_VERSION).await
    }

    async fn refresh_fabric_cache(&self) -> Result<(PathBuf, u32), FabricRegistryError> {
        // The folder every other command reads, as `clear_fabric_cache`
        // clears it, renewed whole or not at all.
        let dir =
            FabricRegistry::refresh_cache_of(&RegistryConfig::default(), capdag::FABRIC_MANIFEST_VERSION).await?;
        Ok((dir, capdag::FABRIC_MANIFEST_VERSION))
    }

    fn settings_file(&self) -> Result<PathBuf, HostError> {
        user_settings_file().ok_or(HostError::NoHome)
    }

    fn cartridge_registry(&self) -> Option<String> {
        self.cartridge_registry.clone()
    }

    fn has_bundle(&self) -> bool {
        bundled_cartridges_dir().is_some()
    }

    async fn bundled_cartridges(&self) -> Result<Vec<HostableCartridge>, ExecutionError> {
        let Some(dir) = bundled_cartridges_dir() else {
            return Ok(Vec::new());
        };
        capdag::orchestrator::executor::discover_bundled_cartridges(
            &dir,
            BUILD_CHANNEL,
            self.cartridge_registry.as_deref(),
            capdag::FABRIC_MANIFEST_VERSION,
        )
        .await
    }

    async fn bundled_providers(&self, cap: &CapUrn) -> Result<Vec<BundledProvider>, ExecutionError> {
        let Some(dir) = bundled_cartridges_dir() else {
            return Ok(Vec::new());
        };
        capdag::orchestrator::executor::bundled_providers_of(
            &dir,
            BUILD_CHANNEL,
            self.cartridge_registry.as_deref(),
            capdag::FABRIC_MANIFEST_VERSION,
            cap,
        )
        .await
    }

    async fn bundled_adapter_groups(
        &self,
        registry: Arc<FabricRegistry>,
    ) -> Result<Vec<CartridgeAdapterGroups>, ExecutionError> {
        let Some(dir) = bundled_cartridges_dir() else {
            return Ok(Vec::new());
        };
        capdag::orchestrator::executor::bundled_cartridge_adapter_groups(
            &dir,
            BUILD_CHANNEL,
            self.cartridge_registry.as_deref(),
            capdag::FABRIC_MANIFEST_VERSION,
            registry,
        )
        .await
    }

    async fn installed_cartridges(&self, try_again: bool) -> Result<Vec<DiscoveredCartridge>, HostError> {
        let identity = DiscoveryIdentity {
            channel: BUILD_CHANNEL,
            registry_url: self.cartridge_registry.clone(),
            fabric_manifest_version: capdag::FABRIC_MANIFEST_VERSION,
            cartridge_registry_version: capdag::CARTRIDGE_REGISTRY_VERSION,
            signing_environment: capdag::SIGNING_ENVIRONMENT.map(str::to_string),
            charter_trust: capdag::bifaci::trust::charter_trust(),
            now_unix: mg_srel::unix_now(),
            // Nothing in the user's cartridge directory was put there by a build,
            // so a cartridge there that says it was bundled is refused for that.
            bundle: capdag::bifaci::bundle_manifest::BundleProof::none(
                "the installed-cartridges directory is not a build's bundle, so nothing here \
                 can vouch for a cartridge that says it was bundled",
            ),
        };
        let root = self.user_cartridge_dir()?;
        let kept = root.parent().expect("the cartridges are in a folder of capdag's").to_path_buf();
        let greetings = capdag::Greetings::kept_in(&kept);
        if try_again {
            greetings.forget_failures();
        }
        discover_cartridges(&root, &identity, &OpenPolicy, &greetings).await.map_err(HostError::engine)
    }

    async fn cartridge_store(&self) -> Result<Box<dyn CartridgeStore>, HostError> {
        let mut manager = CartridgeManager::new(
            self.user_cartridge_dir()?,
            self.cartridge_registry.clone(),
            BUILD_CHANNEL,
            capdag::FABRIC_MANIFEST_VERSION,
            Vec::new(),
            capdag::bifaci::trust::content_trust(),
            RegistryConfig::default().anchor,
            capdag::bifaci::trust::charter_trust(),
        );
        manager.init().await.map_err(HostError::Execution)?;
        Ok(Box::new(EngineStore { manager }))
    }

    fn cartridge_folder(&self, version_dir: &Path) -> String {
        // `{slug}/v{n}/{channel}/{name}/{version}`.
        folder_at(version_dir, 4)
    }

    fn folders_of(&self, id: &str) -> Result<Vec<String>, HostError> {
        // `{slug}/v{n}/{channel}/{name}`.
        let dirs = cartridge_dirs(&self.user_cartridge_dir()?, id)?;
        let folders: std::collections::BTreeSet<String> = dirs.iter().map(|dir| folder_at(dir, 3)).collect();
        Ok(folders.into_iter().collect())
    }

    fn remove_cartridge(&self, id: &str, folders: &[String]) -> Result<Vec<PathBuf>, HostError> {
        let mut removed = cartridge_dirs(&self.user_cartridge_dir()?, id)?;
        removed.retain(|dir| folders.contains(&folder_at(dir, 3)));
        for dir in &removed {
            std::fs::remove_dir_all(dir).map_err(|e| HostError::File {
                path: dir.clone(),
                done: "removed",
                error: e,
            })?;
        }
        Ok(removed)
    }

    fn find_dev_cap(&self, alias: &str) -> Result<Option<(Cap, PathBuf)>, HostError> {
        capdag::dev::find_dev_cap_by_alias(&self.user_cartridge_dir()?, alias).map_err(HostError::engine)
    }

    fn dev_project_entry(&self, project: &Path) -> Result<PathBuf, HostError> {
        capdag::dev::project_entry(project).map_err(HostError::Dev)
    }

    fn dev_project_interpreter(&self, project: &Path, entry: &Path) -> Result<Option<PathBuf>, HostError> {
        capdag::dev::project_interpreter(project, entry).map_err(HostError::Dev)
    }

    fn dev_entry_manifest(&self, entry: &Path, interpreter: Option<&Path>) -> Result<CapManifest, HostError> {
        capdag::dev::read_entry_manifest(entry, interpreter).map_err(HostError::Dev)
    }

    fn install_dev_cartridge(&self, project: &Path, manifest: &CapManifest) -> Result<PathBuf, HostError> {
        capdag::dev::stage_dev_cartridge(project, manifest, &self.user_cartridge_dir()?, capdag::FABRIC_MANIFEST_VERSION)
            .map_err(HostError::engine)
    }

    async fn probe_cap_groups(&self, entry: &Path, interpreter: Option<&Path>) -> Result<Vec<CapGroup>, HostError> {
        capdag::probe_cartridge_cap_groups(entry, interpreter).await.map_err(HostError::engine)
    }

    async fn self_update(&self, current: &str) -> Result<Update, HostError> {
        let updated = capdag::self_update::update(current).await.map_err(HostError::Update)?;
        Ok(Update { from: updated.from, to: updated.to })
    }

    fn runtime(&self, setup: RunSetup) -> Result<Arc<dyn RunHost>, HostError> {
        let runtime = CliRuntime::new(
            self.user_cartridge_dir()?,
            // Offline matters only to a build that has a registry to reach:
            // one bound to none has nowhere else to look either way.
            match (&self.cartridge_registry, setup.offline) {
                (Some(url), true) => RegistryReach::Offline(url.clone()),
                (Some(url), false) => RegistryReach::Registry(url.clone()),
                (None, _) => RegistryReach::NoRegistry,
            },
            BUILD_CHANNEL,
            capdag::FABRIC_MANIFEST_VERSION,
            setup.dev_binaries,
            bundled_cartridges_dir(),
            setup.registry,
            setup.trace,
            setup.persist_dir,
        )
        .with_map_failure_policy(setup.map_policy);
        Ok(Arc::new(EngineRuns { runtime: Arc::new(runtime) }))
    }
}

/// The cartridge registry, through a cartridge manager bound to this build.
struct EngineStore {
    manager: CartridgeManager,
}

#[async_trait]
impl CartridgeStore for EngineStore {
    async fn has(&self, id: &str) -> bool {
        self.manager.registry_cartridge(id).await.is_some()
    }

    async fn ids(&self) -> Vec<String> {
        self.manager.registry_cartridge_ids().await
    }

    async fn providers_of(&self, cap_urn: &str) -> Vec<String> {
        self.manager
            .suggestions_for_cap(cap_urn)
            .await
            .into_iter()
            .map(|suggestion| suggestion.cartridge_id)
            .collect()
    }

    fn downloads(&self) -> Arc<capdag::orchestrator::executor::Downloads> {
        self.manager.downloads().clone()
    }

    async fn download_of(&self, id: &str) -> Result<u64, String> {
        let Some(cartridge) = self.manager.registry_cartridge(id).await else {
            return Err(format!("the cartridge registry lists no {id}"));
        };
        let resolved = cartridge.resolve_for_host(
            &capdag::bifaci::cartridge_repo::host_platform(),
            capdag::FABRIC_MANIFEST_VERSION,
            capdag::InstallFrom::Binary,
        );
        match resolved.resolved_build {
            Some(build) => Ok(build.binary.as_ref().map_or(0, |binary| binary.size)
                + build.libraries.iter().map(|library| library.size).sum::<u64>()),
            None => Err(resolved.reason.unwrap_or_else(|| format!("{id} has no build for this machine"))),
        }
    }

    async fn install(&self, id: &str) -> Result<PathBuf, ExecutionError> {
        self.manager.get_cartridge_path(id).await
    }
}

/// One command's runs, hosted by the engine's CLI runtime.
struct EngineRuns {
    runtime: Arc<CliRuntime>,
}

#[async_trait]
impl RunHost for EngineRuns {
    fn downloads(&self) -> Arc<capdag::orchestrator::executor::Downloads> {
        self.runtime.downloads().clone()
    }

    fn spawn(
        &self,
        observer: &RunObserver,
        key: RunKey,
        planned: PlannedStrand,
        control: Arc<RunControl>,
    ) -> Result<StrandHandle, (StrandPlan, ExecutionError)> {
        spawn_strand(&self.runtime, observer, key, planned, None, control)
    }

    fn finish(
        &self,
        strand: &StrandPlan,
        result: Result<PipelineResult, ExecutionError>,
        target: &EmitTarget,
        stdout: &mut dyn std::io::Write,
    ) -> StrandReport {
        finish_strand(strand, result, target, stdout, &self.runtime)
    }

    async fn stop_live_inputs(&self) -> Result<StopInputsOutcome, StopInputsError> {
        self.runtime.stop_live_inputs().await
    }

    async fn inspect(&self, id: &str, cartridge: HostableCartridge, file: &Path) -> Result<Option<Vec<String>>, HostError> {
        let switch = self.runtime.host_inspector(id, cartridge).await.map_err(HostError::NotReady)?;
        RelaySwitchAdapterInvoker::new(switch)
            .invoke_adapter_selection(id, file)
            .await
            .map_err(HostError::engine)
    }
}

#[cfg(test)]
mod packaging_tests {
    //! What the OS packages (deb, rpm, Homebrew) depend on.
    use super::bundled_cartridges_dir_for_exe;
    use std::fs;

    /// TEST1902: a launcher symlink — `/usr/bin/capdag` → `/opt/capdag/capdag`,
    /// Homebrew's `bin/capdag` → `libexec/capdag` — finds the real bundle's
    /// `bundled-cartridges/`, not one beside the symlink.
    #[cfg(unix)]
    #[test]
    fn test1902_cartridges_resolve_through_launcher_symlink() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("opt/capdag");
        fs::create_dir_all(real.join("bundled-cartridges")).unwrap();
        fs::write(real.join("capdag"), b"binary").unwrap();
        let bindir = tmp.path().join("usr/bin");
        fs::create_dir_all(&bindir).unwrap();
        let link = bindir.join("capdag");
        symlink(real.join("capdag"), &link).unwrap();

        let got = bundled_cartridges_dir_for_exe(&link)
            .expect("bundled-cartridges/ must resolve through the launcher symlink");
        assert_eq!(
            fs::canonicalize(&got).unwrap(),
            fs::canonicalize(real.join("bundled-cartridges")).unwrap(),
        );
    }

    /// TEST1903: no `bundled-cartridges/` beside the binary is `None`: a bare
    /// cargo build, whose discovery skips the bundle.
    #[test]
    fn test1903_no_bundled_cartridges_dir_when_absent() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("capdag"), b"binary").unwrap();
        assert!(bundled_cartridges_dir_for_exe(&tmp.path().join("capdag")).is_none());
    }
}
