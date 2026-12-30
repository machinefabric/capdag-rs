//! `capdag model list | search | pull | remove`: the models capabilities run.
//!
//! Each is done by the model cartridge bundled with capdag, through its own
//! caps (`list-models`, `search-models`, `model-download`, `model-delete`), so
//! the command line and every cap that downloads a model do it one way.

use super::ask::{self, Answered, Choice, Question};
use super::ctx::Ctx;
use super::error::{then_report, CliError, CliResult, Exit};
use super::formal as f;
use super::live::ProgressChoice;
use super::cartridge::dev_binaries;
use super::run::cap_value;
use super::term::{emit_record, outln};

#[derive(Debug, clap::Subcommand)]
pub enum Command {
    /// The models on this machine
    #[command(after_help = "Examples:\n  capdag model list\n  capdag model list --json")]
    List,
    /// Find models to download
    #[command(after_help = "Examples:\n  \
        capdag model search qwen gguf\n  \
        capdag model search qwen --limit 5\n  \
        capdag model search llava --pick          choose one; its spec is printed")]
    Search {
        /// Words to search for
        #[arg(value_name = "QUERY", required = true)]
        query: Vec<String>,
        /// How many results are listed at most; --pick chooses among all that are found
        #[arg(long, default_value_t = 20)]
        limit: u32,
        /// Choose one; its spec is printed
        #[arg(long)]
        pick: bool,
    },
    /// Download a model, with its progress
    #[command(after_help = "Examples:\n  \
        capdag model pull 'hf:bartowski/Llama-3.2-1B-Instruct-GGUF?include=*Q4_K_M*.gguf'")]
    Pull {
        /// The model's spec: hf:<owner>/<repo>[?include=<file>]
        #[arg(value_name = "SPEC")]
        spec: String,
    },
    /// Remove a downloaded model
    #[command(after_help = "Examples:\n  capdag model remove 'hf:bartowski/Llama-3.2-1B-Instruct-GGUF'")]
    Remove {
        /// The model's spec, as `capdag model list` shows it
        #[arg(value_name = "SPEC")]
        spec: String,
    },
}

/// The command as the model knows it, before its own facts are known.
pub fn placeholder(command: &Command) -> f::Command {
    match command {
        Command::List => f::Command::ModelList,
        Command::Search { pick, .. } => f::Command::ModelSearch { pick: *pick, found: f::Choices::None },
        Command::Pull { .. } => f::Command::ModelPull { spec_valid: true, meant: false },
        Command::Remove { .. } => f::Command::ModelRemove { spec_valid: true, meant: false, on_machine: true, near: false },
    }
}

pub async fn model(ctx: &Ctx, command: Command) -> CliResult<Exit> {
    match command {
        Command::List => list(ctx).await,
        Command::Search { query, limit, pick } => search(ctx, query.join(" "), limit, pick).await,
        Command::Pull { spec } => pull(ctx, &spec).await,
        Command::Remove { spec } => remove(ctx, &spec).await,
    }
}

fn json(alias: &str, bytes: &[u8]) -> CliResult<serde_json::Value> {
    serde_json::from_slice(bytes).map_err(|e| {
        CliError::failed(format!("{alias} gave something other than JSON")).context(e.to_string()).ours()
    })
}

/// Whether a spec is one the model cartridge can read: `hf:<owner>/<repo>[?…]`.
fn is_spec(spec: &str) -> bool {
    spec.strip_prefix("hf:")
        .map(|rest| rest.split('?').next().unwrap_or("").split('/').filter(|p| !p.is_empty()).count() == 2)
        .unwrap_or(false)
}

/// The spec a name that is none was most likely meant to be: `<owner>/<repo>`
/// written without `hf:`, or a model's HuggingFace page.
fn spec_meant(spec: &str) -> Option<String> {
    let path = spec
        .strip_prefix("https://huggingface.co/")
        .or_else(|| spec.strip_prefix("http://huggingface.co/"))
        .or_else(|| spec.strip_prefix("huggingface.co/"))
        .unwrap_or(spec);
    let parts: Vec<&str> = path.trim_end_matches('/').split('/').filter(|p| !p.is_empty()).collect();
    let meant = match parts.as_slice() {
        [owner, repo] => format!("hf:{owner}/{repo}"),
        // A page of a file in it: …/<owner>/<repo>/blob/<branch>/<file>.
        [owner, repo, "blob" | "resolve", _, file @ ..] if !file.is_empty() => {
            format!("hf:{owner}/{repo}?include={}", file.join("/"))
        }
        _ => return None,
    };
    is_spec(&meant).then_some(meant)
}

/// A spec the model refused as no spec, said with it: with the line naming
/// the spec it reads as, when the model says it reads as one.
fn not_a_spec(ctx: &Ctx, spec: &str, verdict: &f::CliVerdict) -> CliError {
    let refusal = match verdict {
        f::CliVerdict::Refused { r } => r.clone(),
        _ => f::CliRefusal::NotAModelSpec { meant: false },
    };
    let error = CliError::usage(format!("'{spec}': {}", f::says(&refusal)));
    let error = match (&refusal, spec_meant(spec)) {
        (f::CliRefusal::NotAModelSpec { meant: true }, Some(meant)) => error.hint(format!(
            "the spec it reads as: {}",
            super::Retyped::of(&ctx.argv).replacing(spec, &meant).line()
        )),
        _ => error.hint("find one with: capdag model search <words>"),
    };
    super::say::with_exit(error, verdict)
}

/// The models the model cartridge knows on this machine, as `list-models`
/// lists them: HuggingFace's, the one kind of model repository.
async fn downloaded(ctx: &Ctx) -> CliResult<Vec<serde_json::Value>> {
    let request = serde_json::json!({ "kind": "huggingface" });
    let bytes = cap_value(ctx, "list-models", Some(request.to_string().into_bytes()), Vec::new(), &dev_binaries(ctx, &[]).await?, None, None).await?;
    let response = json("list-models", &bytes)?;
    response["models"]
        .as_array()
        .cloned()
        .ok_or_else(|| CliError::failed("list-models gave no list of models").context(response.to_string()).ours())
}

/// What a run that uses the model at `spec` finds of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Held {
    /// It is on this machine.
    Here,
    /// It is downloaded: this many bytes, where that could be told.
    Away(Option<u64>),
}

/// Whether the model at `spec` is on this machine, and how much it is where it
/// is not, as the cartridge that keeps the models says. `here` is every cap a
/// cartridge on this machine provides, and `dev_binaries` the dev cartridges the
/// run is given: none is fetched to ask it. Offline only this machine is asked.
/// What cannot be told stops nobody: the model is then one to be downloaded, of
/// a size that is not known.
pub async fn held(ctx: &Ctx, here: &[capdag::CapUrn], dev_binaries: &[std::path::PathBuf], spec: &str) -> Held {
    use capdag::standard::caps::{model_availability_urn, model_path_urn};
    let cap = if ctx.offline { model_path_urn() } else { model_availability_urn() };
    if !here.iter().any(|provided| provided.is_dispatchable(&cap)) {
        return Held::Away(None);
    }
    let asked = |cap: String| async move {
        let answer = cap_value(ctx, &cap, Some(spec.as_bytes().to_vec()), Vec::new(), dev_binaries, None, None).await.ok()?;
        serde_json::from_slice::<serde_json::Value>(&answer).ok()
    };
    let Some(answer) = asked(cap.to_string()).await else { return Held::Away(None) };
    if ctx.offline || answer["local_available"].as_bool() == Some(true) {
        return Held::Here;
    }
    // How much a download takes is the files it takes, which the spec picks out
    // of the repository's.
    let files = asked("resolve-model-filters".to_string()).await;
    Held::Away(files.and_then(|files| files["applied"]["effective_bytes"].as_u64()))
}

/// A model as a person is told of it: `<owner>/<repo>` of its spec.
pub fn short(spec: &str) -> &str {
    spec.strip_prefix("hf:").unwrap_or(spec).split('?').next().unwrap_or(spec)
}

/// The size `capdag model list` gives a model; of one whose download was
/// stopped, how much is here for the next to go on from.
fn size_listed(model: &serde_json::Value) -> Option<String> {
    let gb = |bytes: u64| bytes as f64 / 1e9;
    let size = model["size_bytes"].as_u64().or_else(|| model["total_bytes"].as_u64());
    let here = model["downloaded_bytes"].as_u64().filter(|_| model["resume_available"].as_bool() == Some(true));
    match (here, size) {
        // Tenths of a GB say nothing of the first of what came.
        (Some(here), Some(size)) if here < 1_000_000_000 => Some(format!("{} MB of {:.1} GB here", here / 1_000_000, gb(size))),
        (Some(here), Some(size)) => Some(format!("{:.1} of {:.1} GB here", gb(here), gb(size))),
        (Some(here), None) if here < 1_000_000_000 => Some(format!("{} MB here", here / 1_000_000)),
        (Some(here), None) => Some(format!("{:.1} GB here", gb(here))),
        (None, size) => size.map(|size| format!("{:.1} GB", gb(size))),
    }
}

async fn list(ctx: &Ctx) -> CliResult<Exit> {
    if let Some(error) = super::ends(ctx, &ctx.decide(f::Command::ModelList, false)) {
        return Err(error);
    }
    let models = downloaded(ctx).await?;
    if ctx.term.json {
        for model in &models {
            emit_record(&serde_json::json!({ "type": "model", "model": model }));
        }
        return Ok(Exit::Ok);
    }
    if models.is_empty() {
        outln!("No models are downloaded. Find one with: capdag model search <words>");
        return Ok(Exit::Ok);
    }
    // A damaged model whose files fail their check is put right by
    // downloading it again; one whose files establish no model cannot be
    // downloaded again (its error is not retryable), only removed.
    let (mut repairable, mut no_model) = (false, false);
    for model in &models {
        let state = model["state"].as_str().map(str::to_string).unwrap_or_else(|| model["state"].to_string());
        // A model that is damaged, or whose download failed, says why on its
        // own line: which files fail their check, or what stopped the download.
        let troubled = state == "Damaged" || state == "Failed";
        if state == "Damaged" {
            if model["retryable_error"].as_bool() == Some(false) {
                no_model = true;
            } else {
                repairable = true;
            }
        }
        let reason = model["error_message"].as_str().filter(|_| troubled);
        outln!(
            "{}  {}{}{}",
            ctx.term.style.name(model["model_spec"].as_str().unwrap_or("?")),
            if troubled { ctx.term.style.bad(&state) } else { state },
            size_listed(model).map(|size| format!("  {size}")).unwrap_or_default(),
            reason.map(|r| format!("  {}", ctx.term.style.dim(r))).unwrap_or_default(),
        );
    }
    if repairable || no_model {
        eprintln!();
    }
    if repairable {
        eprintln!("A damaged model's files are kept as they are. Download it again: capdag model pull <spec>; or remove it: capdag model remove <spec>");
    }
    if no_model {
        eprintln!("A model whose files establish no model cannot be downloaded again; its files are kept until you remove it: capdag model remove <spec>");
    }
    Ok(Exit::Ok)
}

async fn search(ctx: &Ctx, query: String, limit: u32, pick: bool) -> CliResult<Exit> {
    // What --pick chooses among is everything the search finds: --limit
    // limits only what is listed.
    let request = if pick {
        serde_json::json!({ "query": query })
    } else {
        serde_json::json!({ "query": query, "limit": limit })
    };
    let bytes = cap_value(ctx, "search-models", Some(request.to_string().into_bytes()), Vec::new(), &dev_binaries(ctx, &[]).await?, None, None).await?;
    let response = json("search-models", &bytes)?;
    let mut models = response["models"]
        .as_array()
        .cloned()
        .ok_or_else(|| CliError::failed("search-models gave no list of models").context(response.to_string()).ours())?;
    // A repository can give several models (a GGUF repository one per
    // quantisation), each its own spec; what is listed is at most --limit of
    // them.
    if !pick {
        models.truncate(limit as usize);
    }
    for model in &models {
        if model["refined"]["canonical_spec"].as_str().is_none() {
            return Err(CliError::failed("search-models gave a model with no spec").context(model.to_string()).ours());
        }
    }
    let spec_of = |m: &serde_json::Value| m["refined"]["canonical_spec"].as_str().expect("checked above").to_string();
    let found = match models.len() {
        0 => f::Choices::None,
        1 => f::Choices::One,
        _ => f::Choices::Many,
    };
    let choices: Vec<Choice> = models
        .iter()
        .map(|m| Choice {
            label: spec_of(m),
            detail: format!(
                "{} downloads · {} likes",
                m["downloads"].as_u64().unwrap_or(0),
                m["likes"].as_u64().unwrap_or(0)
            ),
            urn: None,
            value: spec_of(m),
        })
        .collect();
    let question = Question::choose("a model".into(), "capdag model pull ".into());
    let verdict = ctx.decide(f::Command::ModelSearch { pick, found }, false);
    let picked = match &verdict {
        f::CliVerdict::Is { v: f::Verdict::Answers } if pick => Some(0),
        f::CliVerdict::Is { v: f::Verdict::Answers } => None,
        f::CliVerdict::Is { v: f::Verdict::Asks { s: f::Stage::Model } } => match ask::pick(ctx, &question, &choices).await? {
            Answered::Given(at) => Some(at),
            Answered::Declined => return Err(ask::declined()),
        },
        f::CliVerdict::Is { v: f::Verdict::Names { .. } } => {
            return Err(super::say::with_exit(
                ask::named_with(ctx, &question, &choices, "add words until one model matches, or leave out --pick to list them"),
                &verdict,
            ))
        }
        f::CliVerdict::Is { v: f::Verdict::Nothing { .. } } => {
            return Err(super::say::with_exit(
                CliError::failed(format!("no model matches '{query}'")).hint("try fewer or other words"),
                &verdict,
            ))
        }
        other => return Err(super::ends(ctx, other).expect("a verdict other than answers ends the command")),
    };
    if let Some(at) = picked {
        if ctx.term.json {
            emit_record(&serde_json::json!({ "type": "model", "spec": spec_of(&models[at]), "model": models[at] }));
        } else {
            outln!("{}", spec_of(&models[at]));
        }
        return Ok(Exit::Ok);
    }
    if ctx.term.json {
        for model in &models {
            emit_record(&serde_json::json!({ "type": "model", "spec": spec_of(model), "model": model }));
        }
        return Ok(Exit::Ok);
    }
    for choice in &choices {
        outln!("{}  {}", ctx.term.style.name(&choice.label), ctx.term.style.dim(&choice.detail));
    }
    eprintln!("\nDownload one: capdag model pull <spec>");
    Ok(Exit::Ok)
}

async fn pull(ctx: &Ctx, spec: &str) -> CliResult<Exit> {
    let verdict = ctx.decide(f::Command::ModelPull { spec_valid: is_spec(spec), meant: spec_meant(spec).is_some() }, false);
    if let f::CliVerdict::Refused { r: f::CliRefusal::NotAModelSpec { .. } } = verdict {
        return Err(not_a_spec(ctx, spec, &verdict));
    }
    if let Some(error) = super::ends(ctx, &verdict) {
        return Err(error);
    }
    // The model a capability downloads is held to the pattern of model it
    // takes; one pulled for no capability is held to none beyond being a
    // model spec.
    let pattern = (capdag::MEDIA_MEDIA_URN.to_string(), capdag::urn::media_urn::MEDIA_MODEL_SPEC.as_bytes().to_vec());
    let bytes =
        cap_value(ctx, "model-download", Some(spec.as_bytes().to_vec()), vec![pattern], &dev_binaries(ctx, &[]).await?, Some(ProgressChoice::Auto), Some(spec)).await?;
    let response = json("model-download", &bytes)?;
    if response["success"].as_bool() != Some(true) {
        // download-model ends a download that failed with a record saying
        // why, in its words, and no code: the spec and the connection are
        // what a person can check, and a download run again resumes.
        return Err(CliError::failed(format!("'{spec}' was not downloaded"))
            .context(response["error"].as_str().unwrap_or("model-download gave no reason").to_string())
            .hint("check the model spec and the connection, and run it again: the download goes on from what came"));
    }
    if ctx.term.json {
        emit_record(&serde_json::json!({ "type": "model_downloaded", "spec": spec, "result": response }));
    } else {
        eprintln!("Downloaded {spec}");
    }
    Ok(Exit::Ok)
}

/// Whether `have`, a spec `capdag model list` lists, is one that `spec` names:
/// a spec naming no files names every model of its repository, and one naming
/// files names exactly itself.
fn names(spec: &str, have: &str) -> bool {
    if spec.contains('?') {
        have == spec
    } else {
        have.split('?').next() == Some(spec)
    }
}

/// The models of `listed` that `spec` is a typo of, each as `spec` names one:
/// by its repository when `spec` names no files, by its whole spec otherwise.
fn near_specs(spec: &str, listed: &[&str]) -> Vec<String> {
    let by_repository = !spec.contains('?');
    super::line::typos_of(
        spec,
        listed.iter().map(|have| if by_repository { have.split('?').next().unwrap_or(have) } else { have }),
    )
}

async fn remove(ctx: &Ctx, spec: &str) -> CliResult<Exit> {
    let spec_valid = is_spec(spec);
    // Whatever `capdag model list` lists can be removed: a model downloaded,
    // one being downloaded, and a download that stopped.
    let models = if spec_valid { downloaded(ctx).await? } else { Vec::new() };
    let listed: Vec<&str> = models.iter().filter_map(|model| model["model_spec"].as_str()).collect();
    let on_machine = listed.iter().any(|have| names(spec, have));
    let near = near_specs(spec, &listed);
    let verdict = ctx.decide(
        f::Command::ModelRemove { spec_valid, meant: spec_meant(spec).is_some(), on_machine, near: !near.is_empty() },
        false,
    );
    match &verdict {
        f::CliVerdict::Refused { r: f::CliRefusal::NotAModelSpec { .. } } => return Err(not_a_spec(ctx, spec, &verdict)),
        f::CliVerdict::Refused { r: r @ f::CliRefusal::NotOnMachine { near: typo } } => {
            let error = CliError::usage(format!("'{spec}': {}", f::says(r))).hint(match *typo {
                true => super::did_you_mean(ctx, spec, &near),
                false => super::say::next_step(&ctx.argv, r),
            });
            return Err(super::say::with_exit(error, &verdict));
        }
        other => {
            if let Some(error) = super::ends(ctx, other) {
                return Err(error);
            }
        }
    }
    let bytes = cap_value(ctx, "model-delete", Some(spec.as_bytes().to_vec()), Vec::new(), &dev_binaries(ctx, &[]).await?, None, None).await?;
    let response = json("model-delete", &bytes)?;
    if response["success"].as_bool() != Some(true) {
        return Err(CliError::failed(format!("'{spec}' was not removed"))
            .context(response["error"].as_str().unwrap_or("model-delete gave no reason").to_string())
            .hint(then_report("stop every run that uses the model, then run the command again")));
    }
    if ctx.term.json {
        emit_record(&serde_json::json!({ "type": "model_removed", "spec": spec, "result": response }));
    } else {
        eprintln!("Removed {spec}");
    }
    Ok(Exit::Ok)
}

#[cfg(test)]
mod tests {
    use super::*;

    // TEST24988: a model whose download was stopped is listed with how much of
    // it is here; any other with its size
    #[test]
    fn test24988_a_stopped_download_is_listed_with_what_is_here() {
        let listed = |model: serde_json::Value| size_listed(&model);
        let stopped = serde_json::json!({ "size_bytes": null, "total_bytes": 2_500_000_000u64,
            "downloaded_bytes": 1_200_000_000u64, "resume_available": true });
        assert_eq!(listed(stopped).as_deref(), Some("1.2 of 2.5 GB here"));
        let begun = serde_json::json!({ "total_bytes": 386_404_960u64, "downloaded_bytes": 25_165_824u64, "resume_available": true });
        assert_eq!(listed(begun).as_deref(), Some("25 MB of 0.4 GB here"));
        let ready = serde_json::json!({ "size_bytes": 2_500_000_000u64, "downloaded_bytes": 2_500_000_000u64, "resume_available": false });
        assert_eq!(listed(ready).as_deref(), Some("2.5 GB"));
        assert_eq!(listed(serde_json::json!({ "downloaded_bytes": 0 })), None);
    }

    // TEST20121: a spec is hf:<owner>/<repo>, optionally ?include=<file>; the
    // model refuses anything else before anything runs.
    #[test]
    fn test20121_a_model_spec_is_hf_owner_repo() {
        assert!(is_spec("hf:unsloth/Qwen3-4B-Instruct-2507-GGUF?include=x.gguf"));
        assert!(!is_spec("garbage"));
        assert!(!is_spec("hf:only-owner"));
    }

    // TEST20229: `capdag model remove` names a listed model by its repository,
    // or by exactly its spec.
    #[test]
    fn test20229_a_repository_spec_names_its_models_and_a_file_spec_only_its_own() {
        let listed = "hf:acme/chat-GGUF?include=chat-Q4_K_M.gguf";
        assert!(names("hf:acme/chat-GGUF", listed));
        assert!(names(listed, listed));
        assert!(!names("hf:acme/chat-GGUF?include=chat-Q8_0.gguf", listed));
        assert!(!names("hf:acme/chat", listed));
        assert!(names("hf:test/model", "hf:test/model"));
    }
}
