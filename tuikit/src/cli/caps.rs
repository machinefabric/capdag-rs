//! `capdag caps [query] [--in <type>] [--out <type>] [--pick]`: the
//! capabilities there are, found by what they are called and what they take
//! and give.

use super::ask::{self, Answered, Choice, Question};
use super::ctx::Ctx;
use super::error::{CliError, CliResult, Exit};
use super::formal as f;
use super::line;
use super::names;
use super::search::{self, Described, Query};
use super::term::{emit_record, outln};
use capdag::Cap;

#[derive(Debug, clap::Args)]
pub struct Args {
    /// What it does, in words: its name, its title, its description, the types it takes and gives. "pdf to text" is from pdf to text
    #[arg(value_name = "QUERY")]
    pub query: Vec<String>,
    /// Only capabilities that take this type: a media alias, an extension or a URN
    #[arg(long = "in", value_name = "TYPE")]
    pub input: Option<String>,
    /// Only capabilities that give this type
    #[arg(long = "out", value_name = "TYPE")]
    pub output: Option<String>,
    /// Choose one; the machine of its one step is printed, for `capdag run "$(…)"`
    #[arg(long)]
    pub pick: bool,
}

/// One capability, as it is listed.
pub struct Listed {
    pub alias: String,
    pub title: String,
    pub takes: String,
    pub gives: String,
    pub urn: String,
}

pub async fn caps(ctx: &Ctx, args: Args) -> CliResult<Exit> {
    let registry = ctx.registry().await?;
    let all = search::searchable(ctx.fabric_caps(&registry).await?);
    let query = Query::read(&args.query.join(" "));
    let takes = match &args.input {
        Some(t) => Some(line::media_type(&registry, t).await?),
        None => None,
    };
    let gives = match &args.output {
        Some(t) => Some(line::media_type(&registry, t).await?),
        None => None,
    };
    let types_known = !matches!(takes, Some(None)) && !matches!(gives, Some(None));
    let unknown = if matches!(takes, Some(None)) {
        args.input.clone().map(|token| ("--in", token))
    } else if matches!(gives, Some(None)) {
        args.output.clone().map(|token| ("--out", token))
    } else {
        None
    };
    let clues = match &unknown {
        Some((flag, token)) => line::type_clues(&registry, flag, token).await?,
        None => line::TypeClues::default(),
    };
    let mut listed: Vec<(Listed, &Cap)> = Vec::new();
    if types_known {
        let (takes, gives) = (takes.flatten(), gives.flatten());
        for cap in &all {
            let input = cap.urn.in_media_urn().ok();
            let output = cap.urn.out_media_urn().ok();
            if let (Some(wanted), Some(input)) = (&takes, &input) {
                if !wanted.conforms_to(input) {
                    continue;
                }
            }
            if let Some(wanted) = &gives {
                if !gives_only(&cap.urn, wanted).map_err(|e| {
                    CliError::failed(format!("what {} gives could not be read", cap.primary_alias())).context(e.to_string()).ours()
                })? {
                    continue;
                }
            }
            let entry = listed_cap(&registry, cap, input.as_ref(), output.as_ref())?;
            listed.push((entry, cap));
        }
    }
    listed.sort_by(|a, b| a.0.alias.cmp(&b.0.alias));
    let mut spelt: Vec<Vec<String>> = Vec::new();
    if !query.is_empty() {
        // Best first: the order is the model's.
        let things = listed.iter().map(|(_, cap)| Described::cap(&registry, cap)).collect::<CliResult<Vec<_>>>()?;
        if search::find(&query, &things).is_empty() {
            spelt = meant_by(&args.query, &things);
        }
        let mut held: Vec<Option<(Listed, &Cap)>> = listed.into_iter().map(Some).collect();
        listed = search::find(&query, &things)
            .into_iter()
            .map(|at| held[at].take().expect("the model lists nothing twice"))
            .collect();
    }
    let found = match listed.len() {
        0 => f::Choices::None,
        1 => f::Choices::One,
        _ => f::Choices::Many,
    };
    // Each capability as the machine of its one step: what --pick prints.
    let mut choices: Vec<Choice> = Vec::with_capacity(listed.len());
    for (l, cap) in &listed {
        choices.push(Choice {
            label: l.alias.clone(),
            detail: format!("{} · {} → {}", l.title, l.takes, l.gives),
            urn: Some(l.urn.clone()),
            value: names::one_step_machine(&registry, cap)
                .map_err(|e| CliError::failed(format!("the machine of {}'s one step could not be written", l.alias)).context(e).ours())?,
        });
    }
    let question = Question::choose("a capability".into(), String::new());
    let verdict = ctx.decide(f::Command::Caps { pick: args.pick, types_known, type_cues: f::list(clues.cues()), found }, false);
    let picked = match &verdict {
        f::CliVerdict::Is { v: f::Verdict::Answers } if args.pick => Some(0),
        f::CliVerdict::Is { v: f::Verdict::Answers } => None,
        f::CliVerdict::Is { v: f::Verdict::Asks { s: f::Stage::Capability } } => match ask::pick(ctx, &question, &choices).await? {
            Answered::Given(at) => Some(at),
            Answered::Declined => return Err(ask::declined()),
        },
        f::CliVerdict::Is { v: f::Verdict::Names { .. } } => {
            return Err(super::say::with_exit(
                ask::named_with(ctx, &question, &choices, "add words to the query until one matches, or leave out --pick to list them"),
                &verdict,
            ))
        }
        f::CliVerdict::Is { v: f::Verdict::Nothing { .. } } => {
            let words = args.query.join(" ");
            let filtered = args.input.is_some() || args.output.is_some();
            let mut error = match (query.is_empty(), filtered) {
                (true, _) => CliError::failed("no capability takes and gives these types"),
                (false, true) => CliError::failed(format!("no capability of these types does this: {words}")),
                (false, false) => CliError::failed(format!("no capability does this: {words}")),
            };
            if !spelt.is_empty() {
                let fixes: Vec<String> = spelt
                    .iter()
                    .map(|words| {
                        let line = args
                            .query
                            .iter()
                            .zip(words)
                            .fold(super::Retyped::of(&ctx.argv), |line, (typed, meant)| line.replacing(typed, meant));
                        format!("did you mean {}: {}", words.join(" "), line.line())
                    })
                    .collect();
                return Err(super::say::with_exit(error.hint(fixes.join("; or ")), &verdict));
            }
            if query.is_directed() {
                error = error.context(format!(
                    "none does it in one step; what several steps make of a file is listed by {}",
                    super::offer(ctx, &["run", "<file>", "--dry-run"]).replace("'<file>'", "<file>")
                ));
            }
            error = error.context(super::propose());
            return Err(super::say::with_exit(error.hint(super::every_capability(ctx)), &verdict));
        }
        f::CliVerdict::Refused { r: r @ f::CliRefusal::NoSuchType { cues } } => {
            return Err(super::say::with_exit(super::say::type_refusal(ctx, &clues, &cues.0, &f::says(r)), &verdict));
        }
        other => return Err(super::ends(ctx, other).expect("a verdict other than answers ends the command")),
    };
    if let Some(at) = picked {
        let (entry, cap) = &listed[at];
        let machine = names::one_step_machine(&registry, cap)
            .map_err(|e| CliError::failed(format!("the machine of {}'s one step could not be written", entry.alias)).context(e).ours())?;
        if ctx.term.json {
            let mut record = record(entry);
            record["machine"] = serde_json::Value::String(machine);
            emit_record(&record);
        } else {
            outln!("{machine}");
        }
        return Ok(Exit::Ok);
    }
    if ctx.term.json {
        for (l, _) in &listed {
            emit_record(&record(l));
        }
        return Ok(Exit::Ok);
    }
    let width = listed.iter().map(|(l, _)| l.alias.chars().count()).max().unwrap_or(0).min(34);
    for (l, _) in &listed {
        let urn = if ctx.term.verbosity >= 1 { format!("\n{:width$}  {}", "", ctx.term.style.dim(&l.urn)) } else { String::new() };
        outln!(
            "{}  {} {}{urn}",
            ctx.term.style.name(&format!("{:<width$}", l.alias)),
            l.title,
            ctx.term.style.dim(&format!("({} → {})", l.takes, l.gives)),
        );
    }
    eprintln!("\n{} capabilit{}. More about one: capdag info <alias>", listed.len(), if listed.len() == 1 { "y" } else { "ies" });
    Ok(Exit::Ok)
}

/// The query `typed` as it was most likely meant, where it finds nothing among
/// `things`: each word that is a typo written as what it is a typo of. Only
/// what finds something is given.
fn meant_by(typed: &[String], things: &[Described]) -> Vec<Vec<String>> {
    let spelt = search::spelt(typed, things);
    let Some((_, last)) = spelt.last() else { return Vec::new() };
    (0..last.len())
        .map(|k| {
            typed
                .iter()
                .map(|text| {
                    spelt.iter().enumerate().fold(text.to_lowercase(), |text, (at, (word, near))| {
                        // The words before the last are written the first way.
                        text.replace(word.as_str(), &near[if at + 1 == spelt.len() { k } else { 0 }])
                    })
                })
                .collect::<Vec<String>>()
        })
        .filter(|words| !search::find(&Query::read(&words.join(" ")), things).is_empty())
        .collect()
}

/// Whether everything `cap` gives, whatever it takes, is of the type `wanted`,
/// read open: a declared output read complete, as a value the cap gives is;
/// what an `effect=none` or `effect=patch` cap gives is what its effect makes
/// of its input, a type as open as that input.
fn gives_only(cap: &capdag::CapUrn, wanted: &capdag::MediaUrn) -> Result<bool, capdag::MediaUrnError> {
    let given = cap.gives(&cap.in_media_urn()?);
    Ok(match cap.effect() {
        capdag::CapEffect::Declared | capdag::CapEffect::Any => given.satisfies(wanted),
        capdag::CapEffect::None | capdag::CapEffect::Patch => given.conforms_to(wanted),
    })
}

fn listed_cap(
    registry: &capdag::FabricRegistry,
    cap: &Cap,
    input: Option<&capdag::MediaUrn>,
    output: Option<&capdag::MediaUrn>,
) -> CliResult<Listed> {
    let kind = |media: Option<&capdag::MediaUrn>| match media {
        Some(media) => names::media(registry, media),
        None => Ok("nothing".to_string()),
    };
    Ok(Listed {
        alias: names::cap(registry, cap)?,
        title: cap.title.clone(),
        takes: kind(input)?,
        gives: kind(output)?,
        urn: cap.urn.to_string(),
    })
}

fn record(l: &Listed) -> serde_json::Value {
    serde_json::json!({
        "type": "cap",
        "alias": l.alias,
        "title": l.title,
        "takes": l.takes,
        "gives": l.gives,
        "urn": l.urn,
    })
}

#[cfg(test)]
mod tests {
    use super::gives_only;
    use capdag::{CapUrn, MediaUrn};

    fn keeps(cap: &str, out: &str) -> bool {
        gives_only(&CapUrn::from_string(cap).unwrap(), &MediaUrn::from_string(out).unwrap()).unwrap()
    }

    // TEST23436: `caps --out <t>` keeps a cap whose every output is of `t`,
    // `t` read open: a declared output is read complete, as what the cap
    // gives is, so the save of a JSON record, which gives no list, is kept
    // for JSON that is no list, and the save of JSON of any shape, which may
    // give a list, is not; a pdf and a pdf document are pdfs and `media:` is
    // not one; an `effect=none` cap gives what it takes, and a patch what its
    // patch makes of what it takes.
    #[test]
    fn test23436_out_keeps_a_cap_whose_every_output_is_of_the_type() {
        let no_list = "media:enc=utf8;fmt=json;!list";
        let record_save = r#"cap:in="media:enc=utf8;!ext;fmt=json;!list;record";out="media:enc=utf8;ext=json;fmt=json;record";save-as-json"#;
        let any_save = r#"cap:in="media:enc=utf8;!ext;fmt=json";out="media:enc=utf8;ext=json;fmt=json;?list;?record";save-as-json"#;
        assert!(keeps(record_save, no_list), "a record is no list");
        assert!(!keeps(any_save, no_list), "JSON of any shape may be a list");

        let pdf = "media:ext=pdf";
        assert!(keeps(r#"cap:op=a;out="media:ext=pdf""#, pdf));
        assert!(keeps(r#"cap:op=a;out="media:document;ext=pdf""#, pdf));
        assert!(!keeps("cap:op=a", pdf), "media: is no pdf");

        assert!(keeps(r#"cap:effect=none;in="media:document;ext=pdf";op=a"#, pdf), "it gives the pdf it takes");
        assert!(!keeps("cap:effect=none;op=a", pdf), "it gives whatever it takes");
        let json_to_yaml = r#"cap:effect=patch;in="media:enc=utf8;fmt=json";op=a;out="media:enc=utf8;!ext;fmt=yaml""#;
        assert!(keeps(json_to_yaml, "media:enc=utf8;fmt=yaml"), "it gives YAML");
        assert!(!keeps(json_to_yaml, "media:enc=utf8;fmt=yaml;!list"), "it gives a list when it is sent one");
        assert!(!keeps(json_to_yaml, "media:enc=utf8;fmt=json"), "it gives no JSON");
    }
}
