//! The cartridges that inspect a file's content, asked the way the desktop
//! clients ask theirs.
//!
//! A cartridge volunteers to inspect files through the `adapter_urns` of its
//! cap groups. Nothing is read or started until a command detects a file:
//! then the bundled cartridges' groups are read from the build's signed bundle
//! manifest, and each installed cartridge is started once for its manifest, as
//! `capdag cartridge list` starts it. A cartridge is started to inspect a file
//! only when one of the file's candidate media falls under its adapter, and it
//! is started on the run's own switch, so a run that needs it then finds it
//! there.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use tokio::sync::OnceCell;

use super::cartridge;
use super::ctx::{self, Ctx};
use super::error::{CliError, CliResult};
use super::host::{HostError, RunHost};
use capdag::cartridge_discovery::CartridgeSource;
use capdag::fabric::registry::FabricRegistry;
use capdag::input_resolver::{AdapterSource, CartridgeAdapterInvoker, InputResolverError, MediaAdapterRegistry};
use capdag::orchestrator::executor::HostableCartridge;
use capdag::MediaUrn;

/// The file inspection of one command: the cartridges that inspect files,
/// known on the first file the command detects, and the run host they are
/// started on.
pub struct Inspection<'a> {
    ctx: &'a Ctx,
    runs: Arc<dyn RunHost>,
    registry: Arc<FabricRegistry>,
    known: OnceCell<Inspectors>,
}

/// An adapter group that conflicts with one registered before it, and so is
/// not registered: what a file under it cannot be told without.
struct Refused {
    adapter: MediaUrn,
    cartridge_id: String,
    reason: String,
}

/// The inspecting cartridges, by the id the switch knows each by.
struct Inspectors {
    adapters: MediaAdapterRegistry,
    cartridges: HashMap<String, HostableCartridge>,
    refused: Vec<Refused>,
    runs: Arc<dyn RunHost>,
    /// The cartridges that were still starting when asking them gave up: the
    /// next step for a file they could not inspect is to ask again.
    still_starting: Mutex<HashSet<String>>,
}

impl<'a> Inspection<'a> {
    pub fn new(ctx: &'a Ctx, runs: Arc<dyn RunHost>, registry: Arc<FabricRegistry>) -> Self {
        Self { ctx, runs, registry, known: OnceCell::new() }
    }

    /// The media `file` is: [`capdag::detect_file_media`] with the inspecting
    /// cartridges as its adapters.
    pub async fn detect(&self, file: &Path) -> CliResult<capdag::FileMedia> {
        let inspectors = self.known.get_or_try_init(|| self.discover()).await?;
        inspectors.refuse_if_under_refused(self.ctx, file, &self.registry).await?;
        // What went wrong asking about an earlier file is not this one's.
        inspectors.still_starting.lock().expect("the still-starting lock is poisoned").clear();
        let found = capdag::detect_file_media(
            file,
            &self.registry,
            inspectors,
            inspectors,
            &capdag::ValueAdapterRegistry::new(),
        )
        .await;
        match found {
            Ok(found) => Ok(found),
            Err(error) => {
                let mut kinds = Vec::new();
                if let InputResolverError::TwoKinds { first, second, .. } = &error {
                    for kind in [first, second] {
                        let kind = MediaUrn::from_string(kind).map_err(|e| {
                            CliError::failed(format!("a kind of file '{}' could be is no media URN", file.display()))
                                .context(e.to_string())
                                .ours()
                        })?;
                        kinds.push(super::line::file_kind(&self.registry, &kind).await?);
                    }
                }
                Err(inspectors.explained(file, error, &kinds))
            }
        }
    }

    /// Every inspecting cartridge's adapter groups. A cartridge that is here
    /// several times inspects by one copy, the one that serves
    /// ([`cartridge::first_to_serve`]), so its adapters are registered once. The
    /// bundled cartridges' groups are registered first and then the installed
    /// ones' by id: of two cartridges whose adapters conflict, the second is
    /// refused, as the desktop clients refuse it.
    async fn discover(&self) -> CliResult<Inspectors> {
        // A cartridge discovery refuses is never run, so it inspects nothing;
        // `capdag cartridge list` says why it was refused.
        let copies = cartridge::copies(self.ctx).await?;
        let ids: BTreeSet<&str> = copies.iter().map(|copy| copy.id.as_str()).collect();
        let mut found: Vec<&cartridge::Copy> = ids
            .into_iter()
            .filter_map(|id| cartridge::first_to_serve(copies.iter().filter(|copy| copy.id == id)))
            .collect();
        found.sort_by_key(|copy| !matches!(copy.source, CartridgeSource::Bundle));

        let mut adapters = MediaAdapterRegistry::new(self.registry.clone());
        let mut cartridges = HashMap::new();
        let mut refused = Vec::new();
        for copy in found {
            let id = &copy.id;
            let mut inspects = false;
            for group in &copy.hostable.cap_groups {
                if group.adapter_urns.is_empty() {
                    continue;
                }
                match adapters.register_cap_group(&group.name, &group.adapter_urns, id) {
                    Ok(()) => inspects = true,
                    Err(error) => {
                        let adapter = MediaUrn::from_string(&error.new_adapter_urn).map_err(|e| {
                            CliError::failed(format!("the cartridge '{id}' declares an adapter that is no media URN"))
                                .context(e.to_string())
                                .hint(format!(
                                    "remove it, and install a later one: {}",
                                    super::offer(self.ctx, &["cartridge", "remove", id])
                                ))
                        })?;
                        refused.push(Refused { adapter, cartridge_id: id.clone(), reason: error.to_string() });
                    }
                }
            }
            if inspects {
                cartridges.insert(id.clone(), copy.hostable.clone());
            }
        }
        Ok(Inspectors { adapters, cartridges, refused, runs: self.runs.clone(), still_starting: Mutex::new(HashSet::new()) })
    }
}

impl Inspectors {
    /// A file whose candidates fall under a refused adapter group cannot be
    /// told as the cartridges would tell it: an error naming both cartridges.
    async fn refuse_if_under_refused(&self, ctx: &Ctx, file: &Path, registry: &FabricRegistry) -> CliResult<()> {
        if self.refused.is_empty() {
            return Ok(());
        }
        let Some(extension) = file.extension().and_then(|e| e.to_str()) else {
            return Ok(());
        };
        let candidates = registry.file_media_for_extension(extension).await.map_err(ctx::registry_failure)?;
        for refused in &self.refused {
            let under = candidates.iter().any(|def| {
                MediaUrn::from_string(&def.urn).is_ok_and(|urn| urn.conforms_to(&refused.adapter))
            });
            if under {
                return Err(CliError::failed(format!(
                    "two cartridges inspect files like '{}', and capdag cannot tell which to ask",
                    file.display()
                ))
                .context(refused.reason.clone())
                .hint(format!("remove one of them: {}", super::offer(ctx, &["cartridge", "remove", &refused.cartridge_id]))));
            }
        }
        Ok(())
    }

    /// A detection error as a person is told it. A file a cartridge could
    /// not inspect because it was still starting is asked about again.
    fn explained(&self, file: &Path, error: InputResolverError, kinds: &[super::line::FileKind]) -> CliError {
        let starting = matches!(&error, InputResolverError::NotInspected { failures, .. }
            if failures.iter().any(|failure| {
                self.still_starting.lock().expect("the still-starting lock is poisoned").contains(&failure.cartridge)
            }));
        super::inputs::detection_failure(file, error, starting, kinds)
    }
}

impl AdapterSource for Inspectors {
    fn adapters_for(&self, candidates: &[MediaUrn]) -> Vec<(String, MediaUrn)> {
        self.adapters.adapters_for_candidates(candidates)
    }
}

#[async_trait]
impl CartridgeAdapterInvoker for Inspectors {
    async fn invoke_adapter_selection(
        &self,
        cartridge_id: &str,
        file_path: &Path,
    ) -> Result<Option<Vec<String>>, InputResolverError> {
        let hostable = self
            .cartridges
            .get(cartridge_id)
            .cloned()
            .expect("every cartridge an adapter is registered for is known");
        self.runs.inspect(cartridge_id, hostable, file_path).await.map_err(|e| {
            // Said after the cartridge's name, so it is not named again.
            let reason = match e {
                HostError::NotReady(capdag::NotReady::CartridgeFailed { reason, .. }) => {
                    format!("it could not be started: {reason}")
                }
                HostError::NotReady(capdag::NotReady::StillStarting { waited }) => {
                    self.still_starting
                        .lock()
                        .expect("the still-starting lock is poisoned")
                        .insert(cartridge_id.to_string());
                    format!("it was still starting after {} s", waited.as_secs())
                }
                other => other.to_string(),
            };
            InputResolverError::InspectionFailed { path: file_path.to_path_buf(), reason }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::term::{ColorChoice, Term};
    use crate::scenario::host::ScenarioHost;
    use crate::scenario::world::Scenarios;
    use tracing_subscriber::layer::{Context, Layer, SubscriberExt};

    /// Every warning and error logged on the test's thread.
    struct Warnings(Arc<Mutex<Vec<String>>>);

    impl<S: tracing::Subscriber> Layer<S> for Warnings {
        fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
            struct Said(String);
            impl tracing::field::Visit for Said {
                fn record_debug(&mut self, _: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                    self.0.push_str(&format!("{value:?} "));
                }
            }
            if *event.metadata().level() <= tracing::Level::WARN {
                let mut said = Said(String::new());
                event.record(&mut said);
                self.0.lock().unwrap().push(said.0);
            }
        }
    }

    /// The version directory of the copy of `audiocartridge` that is asked what
    /// a file is, of `bundled` and `installed`, and what was warned of.
    async fn asked(bundled: serde_json::Value, installed: serde_json::Value) -> (Option<String>, Vec<String>) {
        let world = serde_json::from_value(serde_json::json!({
            "description": "audiocartridge, several times",
            "fabric": "capdag.json",
            "cartridge_registry": "https://cartridges.capdag.com",
            "bundled": bundled,
            "installed": installed,
        }))
        .expect("a world");
        let fabric = Scenarios::bundled().fabric("capdag.json").expect("the snapshot");
        let host = Arc::new(ScenarioHost::new("copies", world, fabric, Path::new("/world"), 1.0).expect("the world is served"));
        let registry = host.registry();
        let term = Term::decide(false, true, ColorChoice::Never, 0, false, false);
        let ctx = Ctx::new(term, false, host, Vec::new(), vec!["capdag".to_string()]);

        let warned = Arc::new(Mutex::new(Vec::new()));
        let guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(Warnings(warned.clone())));
        let runs = crate::cli::run::inspection_runtime(&ctx, &registry).await.expect("the world's runs");
        let inspection = Inspection::new(&ctx, runs, registry.clone());
        let inspectors = inspection.discover().await.expect("the world's cartridges are read");
        drop(guard);

        assert!(inspectors.refused.is_empty(), "a cartridge does not conflict with its own copy");
        let dir = inspectors
            .cartridges
            .get("audiocartridge")
            .map(|copy| copy.version_dir.as_ref().expect("a world's cartridge has one").display().to_string());
        let warned = warned.lock().unwrap().clone();
        (dir, warned)
    }

    fn audio(version: &str, extra: serde_json::Value) -> serde_json::Value {
        let mut cartridge = serde_json::json!({
            "id": "audiocartridge", "version": version, "caps": [], "adapters": ["media:ext=wav", "media:ext=mp3"],
        });
        cartridge.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        cartridge
    }

    // TEST8984: a cartridge installed in several registry folders is asked what
    // a file is by one copy, a dev one before the bundle's and that before this
    // capdag's registry's, whatever order they are found in and whichever is
    // newer, and nothing is warned of. A copy from another registry is never
    // asked, since no run uses it.
    #[tokio::test]
    async fn test8984_a_cartridge_installed_several_times_inspects_by_the_copy_that_serves() {
        use serde_json::json;
        let dev = audio("1.230.604", json!({ "dev": true }));
        let ours = audio("1.231.0", json!({}));
        let staged = audio("1.240.0", json!({ "registry": "https://cartridges-staging.capdag.com" }));
        let bundled = audio("1.229.0", json!({}));

        let at = |place: &str, version: &str| {
            format!("/world/{place}/v{}/release/audiocartridge/{version}", capdag::CARTRIDGE_REGISTRY_VERSION)
        };
        let none = json!([]);
        let cases = [
            (none.clone(), json!([ours, dev]), Some(at("dev", "1.230.604"))),
            (none.clone(), json!([dev, ours]), Some(at("dev", "1.230.604"))),
            (json!([bundled]), json!([ours, dev]), Some(at("dev", "1.230.604"))),
            (json!([bundled]), json!([ours]), Some(at("bundled-cartridges", "1.229.0"))),
            (none.clone(), json!([staged, ours]), Some(at("cartridges.capdag.com", "1.231.0"))),
            (none, json!([staged]), None),
        ];
        for (bundled, installed, serves) in cases {
            let (dir, warned) = asked(bundled.clone(), installed.clone()).await;
            assert_eq!(dir, serves, "bundled {bundled}, installed {installed}");
            assert_eq!(warned, Vec::<String>::new(), "bundled {bundled}, installed {installed}");
        }
    }
}
