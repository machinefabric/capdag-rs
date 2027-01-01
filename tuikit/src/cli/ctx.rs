//! What every command works with: the host it runs on, the fabric it resolves
//! against, and what is attached.

use std::sync::Arc;

use tokio::sync::OnceCell;

use super::error::{read_hint, then_report, write_hint, CliError, CliResult};
use super::formal::{self as f, nat};
use super::host::{Host, HostError};
use super::term::Term;
use capdag::fabric::registry::{FabricRegistry, FabricRegistryError, FetchCause};
use capdag::orchestrator::executor::WAIT_SAID_AFTER;
use capdag::self_update::UpdateError;

/// This release's version (capdag/version.txt), baked by build.rs: what the OS
/// packages and Homebrew's test assert, not the crate's version.
pub const VERSION: &str = env!("CAPDAG_VERSION");

/// Everything a command needs, made once.
pub struct Ctx {
    pub term: Term,
    /// `--offline`: nothing is fetched; what is not cached or bundled is an
    /// error naming it.
    pub offline: bool,
    /// The engine the command runs on.
    pub host: Arc<dyn Host>,
    /// `--fabric`, as given: each time it was given.
    pub fabrics: Vec<String>,
    /// The command line as it was typed, the program's name first: what a hint
    /// that writes it again starts from.
    pub argv: Vec<String>,
    /// Whether the command answers a question: under `--json` stdout then holds
    /// the answer alone, and what is said meanwhile is a record on stderr.
    pub answers: bool,
    /// What answers a Ctrl-C until the command's runs do: of `capdag run`.
    pub preparing: Option<super::run::Preparing>,
    registry: OnceCell<Arc<FabricRegistry>>,
    /// What the command's look at the installed cartridges found: it looks once, and
    /// again only when it has changed what is installed.
    pub(super) installed: tokio::sync::Mutex<Option<Arc<Vec<capdag::DiscoveredCartridge>>>>,
    /// Whether the fabric is cached on this machine: known once the command
    /// passed its preflight ([`Ctx::preflight`]).
    fabric_cached: std::sync::OnceLock<bool>,
}

impl Ctx {
    pub fn new(term: Term, offline: bool, host: Arc<dyn Host>, fabrics: Vec<String>, argv: Vec<String>) -> Self {
        Self {
            term,
            offline,
            host,
            fabrics,
            argv,
            answers: false,
            preparing: None,
            registry: OnceCell::new(),
            installed: tokio::sync::Mutex::default(),
            fabric_cached: std::sync::OnceLock::new(),
        }
    }

    /// The flags every command takes, as the model knows them: the fabrics
    /// `--fabric` names, each by the first time it was given, and `--offline`.
    pub fn globals(&self) -> f::Globals {
        let fabrics = self
            .fabrics
            .iter()
            .map(|given| nat(self.fabrics.iter().position(|first| first == given).expect("it is among them")))
            .collect();
        f::Globals { fabrics, offline: self.offline }
    }

    /// What the command is decided on beside its own facts. `screen`: stdout
    /// is a terminal a full-screen view can be drawn on.
    pub fn cli_world(&self, screen: bool) -> f::CliWorld {
        f::CliWorld {
            terminal: self.term.model(),
            screen,
            fabric_cached: *self.fabric_cached.get().expect("every command passes its preflight before it is decided"),
        }
    }

    /// Whether the command is refused for the flags every command takes,
    /// before anything of its own is looked at (`globalRefusal`): `c` is the
    /// command, whose own facts play no part. Learns whether the fabric is
    /// cached, which `--offline` decides by.
    pub async fn preflight(&self, c: f::Command) -> CliResult<()> {
        let fetches = f::command::fetches(c.clone());
        let reads = f::command::reads_fabric(c);
        let cached = self.host.fabric_cached().map_err(|e| {
            CliError::failed(format!("whether the fabric of {} is cached could not be read", self.host.fabric_anchor()))
                .context(e.to_string())
                .hint(NO_HOME_HINT)
        })?;
        let _ = self.fabric_cached.set(cached);
        match f::global_refusal(self.cli_world(false), self.globals(), fetches, reads) {
            Some(refusal) => {
                let verdict = f::CliVerdict::Refused { r: refusal.clone() };
                let error = match refusal {
                    f::CliRefusal::TwoFabrics => CliError::usage(f::says(&refusal))
                        .context(format!("--fabric was given as {}", self.fabrics.join(" and ")))
                        .hint("give --fabric once"),
                    _ => super::say::cli_refusal(&self.argv, &refusal),
                };
                Err(super::say::with_exit(error, &verdict))
            }
            None => Ok(()),
        }
    }

    /// Ask the model what a command comes to, with its facts.
    pub fn decide(&self, c: f::Command, screen: bool) -> f::CliVerdict {
        f::cli(self.cli_world(screen), f::Invocation::Command { g: self.globals(), c })
    }

    /// The flags every command takes that a line to run again keeps: the
    /// fabric it resolved against, and `--offline`.
    pub fn global_words(&self) -> Vec<String> {
        let mut words = Vec::new();
        if let Some(fabric) = self.fabrics.first() {
            words.push("--fabric".to_string());
            words.push(fabric.clone());
        }
        if self.offline {
            words.push("--offline".to_string());
        }
        words
    }

    /// `fetch`, a wait for the network, said once it has gone on for a second:
    /// what is fetched, by its name for a person, on stderr, or as a
    /// `fetching` record under `--json`, on stderr too where the command
    /// [answers](Self::answers) a question. `-q` says nothing, and `--offline`
    /// fetches nothing.
    pub async fn fetching<T>(&self, what: &str, fetch: impl std::future::Future<Output = T>) -> T {
        said_after(WAIT_SAID_AFTER, fetch, || {
            match (self.offline, self.term.json) {
                (true, _) => {}
                (false, true) if self.answers => eprintln!("{}", fetching_record(what)),
                (false, true) => super::term::emit_record(&fetching_record(what)),
                (false, false) if self.term.verbosity >= 0 => eprintln!("{}", fetching_line(what)),
                (false, false) => {}
            }
        })
        .await
    }

    /// Wait for `found`, the cartridges on this machine, which starts those that
    /// were never used, to see what they can do: said when it takes a while.
    pub async fn starting<T>(&self, found: impl std::future::Future<Output = T>) -> T {
        const WHAT: &str = "the cartridges that were never used, to see what they can do";
        said_after(WAIT_SAID_AFTER, found, || {
            let record = serde_json::json!({ "type": "starting", "what": WHAT });
            match self.term.json {
                true if self.answers => eprintln!("{record}"),
                true => super::term::emit_record(&record),
                false if self.term.verbosity >= 0 => eprintln!("Starting {WHAT}…"),
                false => {}
            }
        })
        .await
    }

    /// The fabric registry, opened on first use.
    pub async fn registry(&self) -> CliResult<Arc<FabricRegistry>> {
        self.registry
            .get_or_try_init(|| async { self.open_registry(false).await })
            .await
            .cloned()
    }

    /// A registry that fetches everything afresh, for `capdag cache refresh`
    /// and `capdag info --no-cache`.
    pub async fn fresh_registry(&self) -> CliResult<Arc<FabricRegistry>> {
        self.open_registry(true).await
    }

    async fn open_registry(&self, afresh: bool) -> CliResult<Arc<FabricRegistry>> {
        let registry = self
            .fetching("the list of capabilities", self.host.open_fabric(self.offline, afresh))
            .await
            .map_err(|e| fabric_unreachable(&self.host.fabric_anchor(), &e, self.offline))?;
        // A lost network is said once, here: the command goes on with what is
        // cached, and nothing after this fetches or says it again.
        if registry.unreachable().is_some() && self.term.verbosity >= 0 {
            eprintln!(
                "{} {} cannot be reached; using the cached fabric (manifest {})",
                self.term.style.warning("warning:"),
                registry.host(),
                registry.manifest_version()
            );
        }
        Ok(registry)
    }

    /// Every cap of the fabric (`FabricRegistry::manifest_caps`): those not
    /// cached are fetched; one that cannot be had is an error naming it.
    pub async fn fabric_caps(&self, registry: &FabricRegistry) -> CliResult<Vec<capdag::Cap>> {
        self.fetching("the capabilities", registry.manifest_caps()).await.map_err(|e| self.caps_unreadable(e))
    }

    /// The fabric's caps could not all be read: what went wrong, and what to do.
    pub fn caps_unreadable(&self, error: FabricRegistryError) -> CliError {
        match error {
            FabricRegistryError::NotCached(_) => registry_failure(error),
            error => CliError::failed("the fabric's capabilities could not be read")
                .context(error.to_string())
                .hint(then_report("check the connection, then run the command again")),
        }
    }
}

/// A registry lookup, by a name the user gave, that did not give its
/// definition: `Ok` when the registry has nothing of that name and kind (it
/// does not hold it, or the name is not one such a definition can have) — the
/// caller says what that means where it asked — and the registry's own
/// failure, as itself, when it could not be asked: a refused fetch, one that
/// got no answer, a lookup made offline.
pub fn nothing_by_that_name(error: FabricRegistryError) -> CliResult<()> {
    match error {
        FabricRegistryError::NotFound(_)
        | FabricRegistryError::ValidationError(_)
        | FabricRegistryError::ParseError(_) => Ok(()),
        error => Err(registry_failure(error)),
    }
}

/// The registry could not give a definition: said as itself — for a failed
/// fetch, what was fetched, the URL, the status or what happened, and the
/// fabric manifest version.
pub fn registry_failure(error: FabricRegistryError) -> CliError {
    let hint = match &error {
        FabricRegistryError::FetchFailed(failure) => match failure.cause {
            FetchCause::Status(_) => then_report("the registry refused the request: run the command again"),
            FetchCause::TimedOut | FetchCause::DeadlineElapsed(_) | FetchCause::Transport(_) => {
                "check the connection, then run the command again".to_string()
            }
        },
        FabricRegistryError::NetworkBlocked(_) => "it is not cached: run the command without --offline once".to_string(),
        FabricRegistryError::Unreachable(_) => "it is not cached: connect, then run the command again".to_string(),
        FabricRegistryError::NotCached(_) => "connect, then run `capdag cache refresh`".to_string(),
        _ => then_report("run `capdag cache clear`, then the command again"),
    };
    CliError::failed(error.to_string()).hint(hint)
}

/// The fabric's host, for saying where it is.
fn host_of(anchor: &str) -> &str {
    anchor
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_end_matches('/')
}

/// The fabric could not be opened.
fn fabric_unreachable(anchor: &str, error: &FabricRegistryError, offline: bool) -> CliError {
    let host = host_of(anchor);
    match error {
        // The registry refused the manifest, or did not answer: say so as it
        // is, with the URL, the status and the manifest version.
        FabricRegistryError::FetchFailed(failure) => match &failure.cause {
            FetchCause::Status(_) => CliError::failed(failure.to_string())
                .context(format!("capdag reads its capabilities from {anchor}"))
                .hint(then_report("the registry refused the request: run the command again")),
            FetchCause::TimedOut | FetchCause::DeadlineElapsed(_) | FetchCause::Transport(_) => {
                CliError::failed(failure.to_string())
                    .context(format!("cannot reach {host}, and the fabric is not cached yet"))
                    .hint(if offline {
                        "connect once so capdag can cache the fabric; after that, --offline runs what is cached and bundled"
                            .to_string()
                    } else {
                        "check the connection; once the fabric is cached, `capdag --offline` works without one"
                            .to_string()
                    })
            }
        },
        FabricRegistryError::Charter(detail)
            if detail.contains("cannot reach") || detail.contains("error sending request") =>
        {
            CliError::failed(format!("cannot reach {host}, and the fabric is not cached yet"))
                .context(format!("capdag reads its capabilities from {anchor}"))
                .hint(if offline {
                    "connect once so capdag can cache the fabric; after that, --offline runs what is cached and bundled"
                        .to_string()
                } else {
                    "check the connection; once the fabric is cached, `capdag --offline` works without one"
                        .to_string()
                })
        }
        // Only a fetch afresh is refused for a host found unreachable: any
        // other command goes on with what is cached.
        FabricRegistryError::Unreachable(detail) => CliError::failed(format!("cannot reach {host}"))
            .context(detail.clone())
            .hint("check the connection, then run the command again"),
        FabricRegistryError::Incomplete(detail) => {
            CliError::failed(format!("the fabric at {host} could not be cached"))
                .context(detail.clone())
                .hint(then_report("run the command again"))
        }
        FabricRegistryError::Charter(detail) => {
            CliError::failed(format!("the fabric at {host} could not be trusted"))
                .context(detail.clone())
                .hint(then_report("run the command again, on a network that does not change what it fetches"))
        }
        other => CliError::failed(format!("the fabric at {host} could not be opened"))
            .context(other.to_string())
            .hint("try `capdag cache clear`, then run the command again"),
    }
}

/// `wait`, and `say` once it has gone on for `after`: a wait that ends sooner
/// is not said.
async fn said_after<T>(after: std::time::Duration, wait: impl std::future::Future<Output = T>, say: impl FnOnce()) -> T {
    tokio::pin!(wait);
    tokio::select! {
        biased;
        done = &mut wait => return done,
        () = tokio::time::sleep(after) => {}
    }
    say();
    wait.await
}

/// What is said of a wait for the network: what is fetched, by its name.
pub fn fetching_line(what: &str) -> String {
    format!("Fetching {what}…")
}

/// The same as a `--json` record.
pub fn fetching_record(what: &str) -> serde_json::Value {
    serde_json::json!({ "type": "fetching", "what": what })
}

/// What to do where there is no home folder, nor the cache folder under it.
const NO_HOME_HINT: &str = "set HOME to your home folder, then run the command again";

/// What the host could not do, said as what the command was doing (`what`)
/// and why, and what to do: as the failure itself says, else `next`.
pub fn host_failure(what: impl Into<String>, error: HostError, next: impl Into<String>) -> CliError {
    match error {
        HostError::NoHome => CliError::failed(error.to_string()).hint(NO_HOME_HINT),
        HostError::File { path, done, error } => {
            let hint = if done == "read" { read_hint(&path, &error) } else { write_hint(&path, &error) };
            CliError::failed(format!("{} could not be {done}", path.display())).context(error.to_string()).hint(hint)
        }
        HostError::Engine(detail) => CliError::failed(what).context(detail).hint(next),
        HostError::Dev(error) => super::dev::dev_failure(what, error),
        HostError::Update(error) => {
            let said = CliError::failed(what).context(error.to_string());
            said.hint(match error {
                UpdateError::Packaged { upgrade, .. } => upgrade,
                UpdateError::Unreachable(_) => "check the connection, then run the command again".to_string(),
                UpdateError::Untrusted(_) => {
                    then_report("this capdag is as it was, and nothing of that release was installed: run the command again later")
                }
                UpdateError::Io { source, .. } => match source.kind() {
                    std::io::ErrorKind::PermissionDenied => {
                        "run it as the user capdag was installed by, who may write its folder".to_string()
                    }
                    std::io::ErrorKind::StorageFull => {
                        "the disk is full: free some room, then run the command again".to_string()
                    }
                    _ => then_report("run the command again"),
                },
                UpdateError::Unavailable(_) => next.into(),
            })
        }
        HostError::Execution(error) => {
            let said = CliError::failed(what).context(error.to_string());
            // Under --json the record carries the failure as the engine
            // declared it, a registry's state by its wire name.
            let mut failure = serde_json::json!({
                "class": error.attribution_class().to_string(),
                "code": error.failure_code(),
                "message": error.failure_reason(),
                "hint": error.failure_hint(),
            });
            if let Some(registry) = registry_record(&error) {
                failure["registry"] = registry;
            }
            let said = said.failure(failure);
            match error.failure_hint() {
                Some(hint) => said.hint(hint),
                None => said.hint(next),
            }
        }
        HostError::NotReady(not_ready) => {
            let said = CliError::failed(what).context(not_ready.to_string());
            match not_ready {
                capdag::NotReady::StillStarting { .. } => said.hint("the machine may be busy: run the command again"),
                capdag::NotReady::CartridgeFailed { cartridge, .. } => {
                    said.hint(format!("see whether {cartridge} is built for this capdag: capdag cartridge list"))
                }
                capdag::NotReady::HostFailed { .. } => said.hint(then_report("run the command again")),
                capdag::NotReady::NotProvided => said.ours(),
            }
        }
    }
}

/// The cartridge registry a failure is about, for a `--json` record: its
/// URL, its state by its wire name, and what was wrong with its answer.
/// `None` for a failure that is not about a registry's answer.
pub fn registry_record(error: &capdag::ExecutionError) -> Option<serde_json::Value> {
    error
        .failure_registry()
        .map(|(url, state, detail)| serde_json::json!({ "url": url, "state": state.wire_name(), "detail": detail }))
}

/// Point this process at a fabric: `--fabric` first, then the environment,
/// then the one the host is bound to. A fabric is an origin.
pub fn bind_fabric(host: &dyn Host, flag: Option<&str>) -> CliResult<()> {
    if let Some(url) = flag {
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return Err(CliError::usage(format!("--fabric '{url}' is not an http(s) URL"))
                .context("a fabric is an origin")
                .hint("for example: --fabric https://fabric-staging.capdag.com"));
        }
    }
    host.bind_fabric(flag);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    // TEST20247: a wait is said once it goes on, before it ends, and gives
    // what it gives all the same; one that ends sooner is not said. What is
    // fetched is said by its name, with no address.
    #[tokio::test]
    async fn test20247_a_wait_is_said_once_it_goes_on() {
        let said = std::cell::Cell::new(0);
        let count = || said.set(said.get() + 1);
        assert_eq!(said_after(Duration::from_secs(60), async { 7 }, count).await, 7);
        assert_eq!(said.get(), 0, "it ended at once");
        let slow = async {
            while said.get() == 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            8
        };
        assert_eq!(said_after(Duration::from_millis(5), slow, count).await, 8);
        assert_eq!(said.get(), 1, "it was said while it went on, once");
        assert_eq!(fetching_line("the list of cartridges"), "Fetching the list of cartridges…");
        assert_eq!(fetching_record("the list of cartridges")["what"], "the list of cartridges");
    }

    // TEST20259: the first command on a machine with no connection says that
    // the fabric cannot be reached, and what a connection made once gives.
    #[test]
    fn test20259_the_first_command_without_a_connection_says_what_to_do() {
        let error = FabricRegistryError::Charter("cannot reach https://fabric.capdag.com/charter.json".to_string());
        assert_eq!(
            fabric_unreachable("https://fabric.capdag.com", &error, false).render(&super::super::term::Style::plain()),
            "error: cannot reach fabric.capdag.com, and the fabric is not cached yet\n  \
             capdag reads its capabilities from https://fabric.capdag.com\n\
             hint: check the connection; once the fabric is cached, `capdag --offline` works without one\n"
        );
    }

    // TEST20260: a capdag a package manager installed is updated by it: the
    // command to type is the hint, not a part of the reason.
    #[test]
    fn test20260_an_update_a_package_manager_makes_gives_its_command() {
        let error = UpdateError::Packaged {
            manager: "Homebrew".to_string(),
            upgrade: "brew upgrade machinefabric/tap/capdag".to_string(),
        };
        assert_eq!(
            host_failure("capdag was not updated", HostError::Update(error), super::super::INSTALL_ANEW)
                .render(&super::super::term::Style::plain()),
            "error: capdag was not updated\n  \
             this capdag was installed by Homebrew, which is what updates it\n\
             hint: brew upgrade machinefabric/tap/capdag\n"
        );
    }
}
