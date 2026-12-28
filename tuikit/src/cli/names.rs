//! What a person is shown for a cap, a media type or a machine: its alias.
//!
//! Every cap and media type the fabric names has an alias a person types —
//! `disbind-pdf`, `pdf`, `page-text` — and every place the command line shows
//! one, it shows that alias (the shortest, ties alphabetical, as the
//! serializer chooses). The URN is shown only on request: `-v`, `capdag info`,
//! and the `urn` field of every `--json` record. A machine is shown in alias
//! form, steps by their caps' aliases and nodes by their media's aliases:
//! `[(pdf) -> disbind -> (page-text)]`.
//!
//! A registry that cannot read what it holds (a lock of it is poisoned) is
//! the error of every name asked of it: a name is never guessed past it.

use capdag::fabric::registry::{FabricRegistry, FabricRegistryError};
use capdag::machine::{Machine, NotationFormat};
use capdag::orchestrator::machine_plan::ResolvedNotation;
use capdag::{Cap, MediaUrn};

use super::ctx::registry_failure;
use super::error::{CliError, CliResult};

/// A cap as a person names it: its display alias, else its title.
pub fn cap(registry: &FabricRegistry, cap: &Cap) -> CliResult<String> {
    Ok(registry
        .display_alias_for_urn(&cap.urn.to_string())
        .map_err(registry_failure)?
        .unwrap_or_else(|| {
            if cap.aliases.is_empty() {
                cap.title.clone()
            } else {
                cap.primary_alias().to_string()
            }
        }))
}

/// A cap URN as a person names it: the cap's display alias, else — for a cap
/// the fabric does not define, such as a dev cartridge's — the alias its own
/// definition gives it, else its title. A URN no definition is at hand for
/// stands for itself.
pub fn cap_urn(registry: &FabricRegistry, urn: &str) -> CliResult<String> {
    if let Some(alias) = registry.display_alias_for_urn(urn).map_err(registry_failure)? {
        return Ok(alias);
    }
    let own = registry
        .get_cached_cap_in_memory(urn)
        .map_err(registry_failure)?
        .map(|cap| if cap.aliases.is_empty() { cap.title.clone() } else { cap.primary_alias().to_string() });
    Ok(own.unwrap_or_else(|| urn.to_string()))
}

/// A URN of either kind as a person names it.
pub fn urn(registry: &FabricRegistry, urn: &str) -> CliResult<String> {
    match MediaUrn::from_string(urn) {
        Ok(parsed) => media(registry, &parsed),
        Err(_) => cap_urn(registry, urn),
    }
}

/// A media type as a person names it: its display alias, else its title,
/// else the URN.
pub fn media(registry: &FabricRegistry, media: &MediaUrn) -> CliResult<String> {
    let urn = media.to_string();
    if let Some(alias) = registry.display_alias_for_urn(&urn).map_err(registry_failure)? {
        return Ok(alias);
    }
    // A name is a label: with no title at hand, for any reason but a registry
    // that cannot read what it holds, the URN itself names the type.
    match registry.get_cached_media_title(&urn) {
        Ok(title) => Ok(title),
        Err(poisoned @ FabricRegistryError::LockPoisoned(_)) => Err(registry_failure(poisoned)),
        Err(_) => Ok(urn),
    }
}

/// A media URN string as a person names it.
pub fn media_urn(registry: &FabricRegistry, urn: &str) -> CliResult<String> {
    match MediaUrn::from_string(urn) {
        Ok(parsed) => media(registry, &parsed),
        Err(_) => Ok(urn.to_string()),
    }
}

/// The names asked for while something is drawn or rendered, through a
/// function that gives a name and cannot fail: the first that could not be
/// had is kept, and what was made is then not shown but refused with it
/// ([`Unnamed::check`]).
#[derive(Default)]
pub struct Unnamed(std::sync::OnceLock<CliError>);

impl Unnamed {
    /// The name, or — when it could not be had — the URN in its place, the
    /// failure kept.
    pub fn name(&self, name: CliResult<String>, urn: &str) -> String {
        name.unwrap_or_else(|e| {
            self.0.get_or_init(|| e);
            urn.to_string()
        })
    }

    /// The first name that could not be had, as the failure of what was made.
    pub fn check(self) -> CliResult<()> {
        match self.0.into_inner() {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// `error`, made with these names, saying also the first name that could
    /// not be had: an error being reported is not replaced by the failure of
    /// a name in it, and does not hide it.
    pub fn said_in(self, error: CliError) -> CliError {
        match self.0.into_inner() {
            Some(e) => {
                let said = error.with_context(format!("a name in this could not be had: {}", e.problem()));
                e.context().iter().fold(said, |said, line| said.with_context(line.clone()))
            }
            None => error,
        }
    }
}

/// A machine in alias form, one statement per line.
pub fn machine(registry: &FabricRegistry, machine: &Machine) -> Result<String, String> {
    machine
        .to_machine_notation_aliased(registry, NotationFormat::Bracketed)
        .map(|notation| one_statement_per_line(&notation))
        .map_err(|e| e.to_string())
}

/// A machine a line gave, in alias form, one statement per line, each value
/// under the name the person gave it.
pub fn resolved(resolution: &ResolvedNotation) -> Result<String, String> {
    resolution
        .notation(NotationFormat::Bracketed)
        .map(|notation| one_statement_per_line(&notation))
        .map_err(|e| e.to_string())
}

/// Machine notation, canonical or not, in alias form: parsed against the
/// fabric and written again.
pub async fn notation(registry: &FabricRegistry, notation: &str) -> Result<String, String> {
    let parsed = capdag::machine::parse_machine_async(notation, registry)
        .await
        .map_err(|e| e.to_string())?;
    machine(registry, &parsed)
}

/// The machine of one step of a cap, as a person writes it and runs it:
/// `[in -> disbind-pdf -> out]`.
pub fn one_step_machine(registry: &FabricRegistry, cap: &Cap) -> Result<String, String> {
    let name = self::cap(registry, cap).map_err(|e| e.to_string())?;
    capdag::orchestrator::one_step_machine(cap, &name)
}

/// `[a][b][c]` as one bracketed statement per line.
fn one_statement_per_line(notation: &str) -> String {
    let mut out = String::with_capacity(notation.len() + 8);
    let mut depth = 0usize;
    let mut in_quotes = false;
    for c in notation.chars() {
        match c {
            '"' => in_quotes = !in_quotes,
            '[' if !in_quotes => depth += 1,
            ']' if !in_quotes => depth = depth.saturating_sub(1),
            _ => {}
        }
        out.push(c);
        if c == ']' && !in_quotes && depth == 0 {
            out.push('\n');
        }
    }
    out.trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    // TEST20112: alias-form notation is shown one statement per line, quoted
    // brackets left alone.
    #[test]
    fn test20112_statements_are_shown_one_per_line() {
        assert_eq!(
            one_statement_per_line("[(pdf) -> disbind -> (page)][(page) -> save-as-txt -> (txt)]"),
            "[(pdf) -> disbind -> (page)]\n[(page) -> save-as-txt -> (txt)]"
        );
        assert_eq!(
            one_statement_per_line("[e cap:in=\"media:a;x=[1]\";out=\"media:b\"][(a) -> e -> (b)]"),
            "[e cap:in=\"media:a;x=[1]\";out=\"media:b\"]\n[(a) -> e -> (b)]"
        );
    }
}
