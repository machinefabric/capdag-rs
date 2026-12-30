//! What a person is told of a failure a run's step ended with: one sentence
//! and the one thing to do next, chosen by the failure's code.
//!
//! A failure carries a code, a class and the message of the cartridge or the
//! engine part it came from. The codes the engine raises
//! ([`capdag::EngineCode`]) and those every model cartridge shares
//! ([`capdag::ModelCode`]) each have their own sentence and next step here. A
//! code of one cartridge's own is said by its class: the input is refused, a
//! resource ran out, something around the run failed, or the cartridge
//! failed. Only a failure that is ours (`internal`) asks to be reported.

use capdag::failure::AttributionClass;
use capdag::{EngineCode, ModelCode};

use super::error::then_report;

/// What is said of a failure: the problem, and the next step. Only a step the
/// person cancelled has none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Said {
    pub problem: String,
    pub hint: Option<String>,
}

fn said(problem: String, hint: impl Into<Option<String>>) -> Said {
    Said { problem, hint: hint.into() }
}

/// What a failure of `step` (its alias, or `None` for the run as a whole) is
/// said as, from the code and class its source declared.
pub fn said_of(code: Option<&str>, class: AttributionClass, step: Option<&str>) -> Said {
    if let Some(code) = code {
        if let Some(engine) = EngineCode::from_wire(code) {
            return engine_said(engine, class, step);
        }
        if let Some(model) = ModelCode::from_wire(code) {
            return model_said(model, step);
        }
    }
    class_said(class, step)
}

/// The step as the subject of a sentence: its alias, or the run.
fn who(step: Option<&str>) -> String {
    step.map(str::to_string).unwrap_or_else(|| "the run".to_string())
}

/// The step's cartridge as the subject of a sentence.
fn whose_cartridge(step: Option<&str>) -> String {
    match step {
        Some(step) => format!("{step}'s cartridge"),
        None => "a cartridge of the run".to_string(),
    }
}

/// Where to see what a step needs and who provides it.
fn info(step: Option<&str>) -> String {
    match step {
        Some(step) => format!("capdag info {step}"),
        None => "capdag cartridge list".to_string(),
    }
}

/// The next step for a failure that is ours.
fn report(step: Option<&str>) -> String {
    match step {
        Some(step) => then_report(&format!("run it again with -v to see what {step}'s cartridge said")),
        None => then_report("run it again with -v to see what each cartridge said"),
    }
}

fn engine_said(code: EngineCode, class: AttributionClass, step: Option<&str>) -> Said {
    let who = who(step);
    let cartridge = whose_cartridge(step);
    match code {
        EngineCode::HandlerError => said(format!("{who} failed"), report(step)),
        EngineCode::NoHandler => said(
            format!("{who} needs a capability no cartridge provides"),
            format!("see what {who} needs: {}", info(step)),
        ),
        EngineCode::CartridgeOffline => {
            said(format!("{who} needs a cartridge that cannot be run offline"), "connect, then run it again".to_string())
        }
        EngineCode::CartridgeNotFound => said(
            format!("{cartridge} is not on this machine"),
            format!("see which cartridge provides it, and whether it is installed: {}", info(step)),
        ),
        EngineCode::CartridgeRefused => said(
            format!("{who} needs an installed cartridge that cannot be used"),
            "see why, and the command that replaces it: capdag cartridge list".to_string(),
        ),
        EngineCode::CartridgeUnavailable => said(
            format!("{cartridge} could not be started"),
            format!("see which cartridge provides it, and whether it is installed: {}", info(step)),
        ),
        EngineCode::CartridgeDied => said(
            format!("{cartridge} stopped while it ran"),
            then_report("run it again with -v to see what the cartridge said before it stopped"),
        ),
        EngineCode::OomKilled => said(
            format!("{cartridge} was stopped for using too much memory"),
            "free memory, and run it again".to_string(),
        ),
        EngineCode::CartridgeUnhealthy => said(
            format!("{cartridge} stopped answering, and was stopped"),
            then_report("run it again, with -v to see what the cartridge said"),
        ),
        EngineCode::CartridgeRetired => {
            said(format!("{cartridge} was restarted while it ran"), "run it again".to_string())
        }
        EngineCode::CartridgeInstallFailed => said(
            format!("{who} needs a cartridge that could not be installed"),
            format!("check the connection, then see which cartridge it is and install it: {}", info(step)),
        ),
        EngineCode::CartridgeRegistryUnavailable => said(
            format!("{who} needs a cartridge, and the cartridge registry could not be read"),
            // The registry's state decides the next step, and a failure
            // raised for it carries that step; this is said only of one that
            // lost it on the way, whose registry was asked and answered
            // badly (one that cannot be reached is run without).
            "run it with --offline to use the installed cartridges".to_string(),
        ),
        EngineCode::PeerProviderFailed => said(format!("{who} needs a cartridge that could not be started"), report(step)),
        EngineCode::PeerHoldOverflow => said(
            format!("{who} sent more to a cartridge than is kept while that cartridge is installed"),
            format!("install the cartridge first, then run it again: {} names it", info(step)),
        ),
        EngineCode::PeerProviderTimeout => said(
            format!("{who} needs a cartridge that was not ready in time"),
            format!("install the cartridge first, then run it again: {} names it", info(step)),
        ),
        EngineCode::NetworkPolicy => said(
            format!("{who} was refused the network"),
            "the network setting does not allow it: allow it, and run it again".to_string(),
        ),
        EngineCode::NetworkPolicyUnset => said(format!("{who} reached for the network before it was allowed to"), report(step)),
        EngineCode::InvalidRequest => said(format!("{who} was sent a request it cannot take"), report(step)),
        EngineCode::ProtocolViolation | EngineCode::ProtocolError => said(
            format!("{cartridge} broke the protocol"),
            then_report("see whether it is built for this capdag: capdag cartridge list; if it is, run it again with -v"),
        ),
        EngineCode::UnknownPool => said(format!("{cartridge} was sent a request it has no room for"), report(step)),
        EngineCode::MasterDied => said(format!("the host serving {who} went away"), "run it again".to_string()),
        EngineCode::Cancelled => said(format!("{who} was cancelled"), None),
        EngineCode::Aborted => match class {
            AttributionClass::Resource => said(format!("{who} was stopped by the host"), "free memory, and run it again".to_string()),
            _ => said(format!("{who} was stopped by the host"), "run it again".to_string()),
        },
        EngineCode::AbortedCollateral => said(
            format!("{who} was stopped because another step failed"),
            "put right what the other step failed on, then run it again".to_string(),
        ),
        EngineCode::LiveDeviceUnavailable => said(
            format!("the device {who} listens to could not be opened"),
            "connect it, allow it in the system's privacy settings or free it from the app that holds it, and run it again"
                .to_string(),
        ),
    }
}

fn model_said(code: ModelCode, step: Option<&str>) -> Said {
    let who = who(step);
    match code {
        ModelCode::ModelDownloadFailed => said(
            format!("{who} could not download its model"),
            "check the connection, and run it again: the download goes on from what came".to_string(),
        ),
        ModelCode::ModelNotFound | ModelCode::ModelNotVisible => said(
            format!("{who} was given a model that could not be found"),
            "check the model spec; find one with: capdag model search <words>".to_string(),
        ),
        ModelCode::ModelNotDownloaded => said(
            format!("{who}'s model is not on this machine"),
            "download it, then run it again: capdag model pull <spec>".to_string(),
        ),
        ModelCode::ModelAuthRequired => said(
            format!("{who} was given a model that needs a Hugging Face token"),
            format!("give the step a token in its hf_token option: {}", info(step)),
        ),
        ModelCode::InvalidModelSpec => said(
            format!("{who} was given a model spec that names no model"),
            "a spec is hf:<owner>/<repo>, optionally ?include=<file>; find one with: capdag model search <words>"
                .to_string(),
        ),
        ModelCode::ModelFileCorrupt => said(
            format!("{who}'s model is damaged on this machine"),
            "remove the model and pull it again: capdag model list names it".to_string(),
        ),
        ModelCode::DiskFull => said(format!("{who} has no room on disk for its model"), "free disk space, and run it again".to_string()),
        ModelCode::InsufficientResources | ModelCode::GpuOutOfMemory => said(
            format!("{who} ran out of memory for its model"),
            "free GPU or host memory, or choose a smaller model, and run it again".to_string(),
        ),
        ModelCode::ContextOverflow => said(
            format!("{who} was given more than its model's context holds"),
            "give it less at once, or choose a model with a longer context".to_string(),
        ),
    }
}

fn class_said(class: AttributionClass, step: Option<&str>) -> Said {
    let who = who(step);
    match class {
        AttributionClass::Input => {
            said(
                format!("{who} refused its input"),
                match step {
                    Some(step) => format!("see what {step} takes: capdag info {step}"),
                    None => "see what each step takes: capdag info <step>".to_string(),
                },
            )
        }
        AttributionClass::User => said(format!("{who} was cancelled"), None),
        AttributionClass::Resource => {
            said(format!("{who} ran out of memory or disk"), "free memory or disk, and run it again".to_string())
        }
        AttributionClass::Environment => said(
            format!("{who} failed"),
            format!("check the connection and what {who} needs ({}), and run it again", info(step)),
        ),
        AttributionClass::Internal => said(format!("{who} failed"), report(step)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // TEST24004: every code the engine raises and every shared model code is
    // said with a problem that names the step and a next step of its own, and
    // only a failure that is ours asks to be reported.
    #[test]
    fn test24004_every_engine_and_model_code_has_a_sentence_and_a_next_step() {
        for code in EngineCode::ALL {
            let said = said_of(Some(code.as_str()), AttributionClass::Environment, Some("summarize-en"));
            assert!(said.problem.contains("summarize-en"), "{code}: {}", said.problem);
            let quiet = matches!(code, EngineCode::Cancelled);
            assert_eq!(said.hint.is_none(), quiet, "{code}: {:?}", said.hint);
        }
        for code in ModelCode::ALL {
            let said = said_of(Some(code.as_str()), AttributionClass::Environment, Some("summarize-en"));
            assert!(said.problem.contains("summarize-en"), "{code}: {}", said.problem);
            let hint = said.hint.expect("every model code has a next step");
            assert!(!hint.contains("report it"), "{code}: a model failure is not ours to report: {hint}");
        }
    }

    // TEST24005: a cartridge's own code is said by its class, and "report it"
    // is the next step of an internal failure alone.
    #[test]
    fn test24005_a_cartridges_own_code_is_said_by_its_class() {
        let input = said_of(Some("INPUT_REQUIRED"), AttributionClass::Input, Some("disbind-pdf"));
        assert_eq!(input.problem, "disbind-pdf refused its input");
        assert_eq!(input.hint.as_deref(), Some("see what disbind-pdf takes: capdag info disbind-pdf"));
        for class in [AttributionClass::Input, AttributionClass::Resource, AttributionClass::Environment] {
            let said = said_of(Some("SOMETHING_ITS_OWN"), class, Some("disbind-pdf"));
            assert!(!said.hint.unwrap_or_default().contains("report it"), "{class} is not ours to report");
        }
        let ours = said_of(Some("SOMETHING_ITS_OWN"), AttributionClass::Internal, Some("disbind-pdf"));
        assert!(ours.hint.unwrap().contains("report it"));
        assert_eq!(said_of(None, AttributionClass::User, Some("disbind-pdf")).hint, None);
    }

    // TEST20261: a model spec that names no model that is there is answered
    // with how to find one.
    #[test]
    fn test20261_a_model_that_is_not_found_says_how_to_find_one() {
        let said = said_of(Some(ModelCode::ModelNotFound.as_str()), AttributionClass::Input, Some("summarize-en"));
        assert_eq!(said.problem, "summarize-en was given a model that could not be found");
        assert_eq!(said.hint.as_deref(), Some("check the model spec; find one with: capdag model search <words>"));
    }
}
