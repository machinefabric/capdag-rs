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

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use tokio::sync::OnceCell;

use super::cartridge;
use super::ctx::{self, Ctx};
use super::error::{CliError, CliResult};
use super::host::{HostError, RunHost};
use capdag::cartridge_discovery::DiscoveredCartridge;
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
        capdag::detect_file_media(
            file,
            &self.registry,
            inspectors,
            inspectors,
            &capdag::ValueAdapterRegistry::new(),
        )
        .await
        .map_err(|e| inspectors.explained(file, e))
    }

    /// Every bundled and installed cartridge's adapter groups, registered in
    /// that order: of two that conflict, the second is refused, as the desktop
    /// clients refuse it.
    async fn discover(&self) -> CliResult<Inspectors> {
        let mut found: Vec<(String, HostableCartridge)> = Vec::new();
        for hostable in cartridge::bundled(self.ctx).await? {
            let (id, _, _) = hostable
                .identity
                .clone()
                .expect("bundled discovery names every cartridge it returns");
            found.push((id, hostable));
        }
        for discovered in cartridge::installed(self.ctx).await? {
            // A cartridge discovery refuses is never run, so it inspects nothing;
            // `capdag cartridge list` says why it was refused.
            if let DiscoveredCartridge::Directory { entry_point, version_dir, id, cap_groups, .. } = discovered {
                found.push((
                    id,
                    HostableCartridge {
                        entry_point,
                        version_dir: Some(version_dir),
                        identity: None,
                        cap_groups,
                        bundle_sha256: None,
                    },
                ));
            }
        }

        let mut adapters = MediaAdapterRegistry::new(self.registry.clone());
        let mut cartridges = HashMap::new();
        let mut refused = Vec::new();
        for (id, hostable) in found {
            let mut inspects = false;
            for group in &hostable.cap_groups {
                if group.adapter_urns.is_empty() {
                    continue;
                }
                match adapters.register_cap_group(&group.name, &group.adapter_urns, &id) {
                    Ok(()) => inspects = true,
                    Err(error) => {
                        let adapter = MediaUrn::from_string(&error.new_adapter_urn).map_err(|e| {
                            CliError::failed(format!("the cartridge '{id}' declares an adapter that is no media URN"))
                                .context(e.to_string())
                        })?;
                        refused.push(Refused { adapter, cartridge_id: id.clone(), reason: error.to_string() });
                    }
                }
            }
            // The first of a cartridge's copies is the one asked (a cartridge
            // both bundled and installed is the bundle's, as a run takes it).
            if inspects && !cartridges.contains_key(&id) {
                cartridges.insert(id, hostable);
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
    fn explained(&self, file: &Path, error: InputResolverError) -> CliError {
        let starting = matches!(&error, InputResolverError::NotInspected { failures, .. }
            if failures.iter().any(|failure| {
                self.still_starting.lock().expect("the still-starting lock is poisoned").contains(&failure.cartridge)
            }));
        let failure = super::inputs::detection_failure(file, error);
        if starting {
            failure.hint("the machine may be busy: run the command again")
        } else {
            failure
        }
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
