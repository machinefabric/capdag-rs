//! What a file is: the one detection every host runs.
//!
//! A file's extension names the file media types the fabric declares for it
//! (its candidates: every definition in the pinned manifest that carries the
//! `ext=` file-type tag and lists the extension, in the structural order of
//! their URNs, [`FabricRegistry::file_media_for_extension`]). Each candidate
//! is the kind a file may be, read complete: a key it does not name the file
//! does not have. Its content decides between them, by the proved model
//! (`capdag/formal/CapDAG/Detect.lean`, generated into `crate::formal::detect`):
//!
//! - a candidate whose definition declares validation rules the content fails
//!   never stands;
//! - a candidate under a cartridge's content-inspection adapter stands only if
//!   a consulted cartridge claims the file as it, or as a kind inside it (the
//!   adapter speaks for its whole domain); a consulted cartridge that fails
//!   judged nothing, and leaves the file not inspected
//!   ([`InputResolverError::NotInspected`]);
//! - any other candidate stands if the content met rules it declares, or if
//!   it is a base of the extension that no proven candidate is disjoint from:
//!   the extension presumes it, and what the bytes prove (rules met, or a
//!   cartridge's claim) outweighs that presumption.
//!
//! A file two of whose standing candidates no file can be at once is refused,
//! naming both ([`InputResolverError::TwoKinds`]): either nothing in its bytes
//! proves either, or its bytes prove both. What stands is refined by the
//! value adapters; each line of refinement then keeps only its most specific
//! member. A `list` tag stays: it says what the content is (a CSV file is a
//! list of records), never how many values are in transit, which is the
//! planner's `is_sequence`. What is left is what the file is; more than one
//! is a genuine alternative a host may offer. [`primary_media`] picks the one
//! a host that cannot ask uses, of what detection settled.
//!
//! Without the bytes (a source named by its extension, a host with no file in
//! hand) a file is one of the kinds its extension names, and so the least
//! type that holds them all, their join ([`extension_type`]); an extension
//! whose join has a shape that is no file type names no source and is
//! refused, naming its kinds ([`InputResolverError::NamesNoSource`]).
//!
//! What this module does itself is the I/O the model is handed: reading the
//! content, evaluating each definition's rules against it, and asking the
//! cartridges.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::formal::detect as model;
use crate::input_resolver::adapter::{CartridgeAdapterInvoker, MAX_CONTENT_INSPECTION_BYTES};
use crate::input_resolver::adapters::MediaAdapterRegistry;
use crate::input_resolver::value_adapter_registry::ValueAdapterRegistry;
use crate::input_resolver::{InputResolverError, InspectionFailure};
use crate::media::registry::FabricRegistry;
use crate::media::spec::MediaValidation;
use crate::urn::media_urn::MediaUrn;

/// One file media type a file's extension names, with the validation rules
/// its definition declares.
#[derive(Debug, Clone)]
pub struct FileMediaCandidate {
    pub urn: MediaUrn,
    pub validation: Option<MediaValidation>,
}

/// The cartridges whose content-inspection adapters cover some of a file's
/// candidates, and what each of them claims the file is.
#[derive(Debug, Clone, Default)]
pub struct AdapterVerdict {
    /// The adapter URNs of every cartridge consulted.
    pub owners: Vec<MediaUrn>,
    /// Every media URN a consulted cartridge claimed the file as.
    pub claimed: Vec<MediaUrn>,
}

/// Where a host's content-inspection adapters come from: which cartridges
/// to consult for a file whose candidates these are, as
/// `(cartridge id, adapter URN)` pairs.
pub trait AdapterSource: Send + Sync {
    fn adapters_for(&self, candidates: &[MediaUrn]) -> Vec<(String, MediaUrn)>;
}

/// A host with no content-inspection adapters.
pub struct NoAdapters;

impl AdapterSource for NoAdapters {
    fn adapters_for(&self, _candidates: &[MediaUrn]) -> Vec<(String, MediaUrn)> {
        Vec::new()
    }
}

impl AdapterSource for MediaAdapterRegistry {
    fn adapters_for(&self, candidates: &[MediaUrn]) -> Vec<(String, MediaUrn)> {
        self.adapters_for_candidates(candidates)
    }
}

impl AdapterSource for std::sync::RwLock<MediaAdapterRegistry> {
    fn adapters_for(&self, candidates: &[MediaUrn]) -> Vec<(String, MediaUrn)> {
        self.read()
            .expect("the adapter registry's lock is poisoned")
            .adapters_for_candidates(candidates)
    }
}

/// A host that asks no cartridge: it has none to ask.
pub struct NoInvoker;

#[async_trait::async_trait]
impl CartridgeAdapterInvoker for NoInvoker {
    async fn invoke_adapter_selection(
        &self,
        cartridge_id: &str,
        _file_path: &Path,
    ) -> Result<Option<Vec<String>>, InputResolverError> {
        unreachable!("a host with no adapters was asked to consult cartridge '{cartridge_id}'")
    }
}

/// What a file is.
#[derive(Debug, Clone)]
pub struct FileMedia {
    pub path: PathBuf,
    pub size_bytes: u64,
    /// The file's extension, lowercased.
    pub extension: String,
    /// Every file media type the fabric declares for the extension.
    pub candidates: Vec<String>,
    /// What the file is: one entry, or several genuine alternatives, in the
    /// candidates' order.
    pub media: Vec<String>,
}

impl FileMedia {
    /// The one media a host that cannot ask labels the file with: the
    /// primary of what detection settled ([`primary_media`]).
    pub fn primary(&self) -> &str {
        primary_media(&self.media)
            .expect("every media of a FileMedia is a media URN it parsed")
            .expect("a FileMedia always holds at least one media")
    }
}

/// What detection reads of a file: its first bytes, at most
/// [`MAX_CONTENT_INSPECTION_BYTES`], and whether they are the whole file.
#[derive(Debug, Clone, Copy)]
pub struct Content<'a> {
    pub bytes: &'a [u8],
    /// Whether `bytes` are the whole file, rather than the window read of a
    /// longer one.
    pub whole: bool,
}

impl<'a> Content<'a> {
    /// Content that is the whole of what it was read from.
    pub fn whole(bytes: &'a [u8]) -> Self {
        Content { bytes, whole: true }
    }

    /// The bytes as UTF-8 text, decoded as a stream: a character the window
    /// of a longer file divides at its end is the window's, not the
    /// encoding's, and is left out. `None` when the bytes are no UTF-8.
    pub fn text(&self) -> Option<&'a str> {
        match std::str::from_utf8(self.bytes) {
            Ok(text) => Some(text),
            Err(e) if !self.whole && e.error_len().is_none() => {
                Some(std::str::from_utf8(&self.bytes[..e.valid_up_to()]).expect("the bytes before valid_up_to are UTF-8"))
            }
            Err(_) => None,
        }
    }
}

/// What a kind's content says of a file's content: whether its definition
/// declares no rules, or declares rules the content meets or fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContentVerdict {
    /// The definition declares no rules, and the kind's encoding does not
    /// refute the content: the kind stands only on its extension.
    Unruled,
    /// The content meets every rule the definition declares.
    Met,
    /// The content fails a rule, or is no UTF-8 where the kind says `enc=utf8`.
    Unmet,
}

/// What detection makes of `content` as the kind `urn`, whose definition
/// declares `validation`: a kind that says `enc=utf8` is refuted by bytes
/// that are no UTF-8, whatever its rules (a character the read window divides
/// at its end is the window's); otherwise its declared rules are met or
/// unmet, or it declares none. An invalid rule is the definition's error,
/// named.
pub fn content_verdict(
    content: Content<'_>,
    urn: &MediaUrn,
    validation: Option<&MediaValidation>,
) -> Result<ContentVerdict, String> {
    if urn.has_tag("enc", "utf8") && content.text().is_none() {
        return Ok(ContentVerdict::Unmet);
    }
    match validation.filter(|rules| rules.declares_rules()) {
        None => Ok(ContentVerdict::Unruled),
        Some(rules) => Ok(if rules.content_meets(content, &urn.to_string())? {
            ContentVerdict::Met
        } else {
            ContentVerdict::Unmet
        }),
    }
}

fn rules_verdict(content: Content<'_>, c: &FileMediaCandidate) -> Result<model::Rules, String> {
    Ok(match content_verdict(content, &c.urn, c.validation.as_ref())? {
        ContentVerdict::Unruled => model::Rules::Unruled,
        ContentVerdict::Met => model::Rules::Met,
        ContentVerdict::Unmet => model::Rules::Unmet,
    })
}

fn formal(urn: &MediaUrn) -> ::tagged_urn::FormalUrn {
    urn.inner().formal().clone()
}

/// Two standing candidates no file is both, for which detection refuses a
/// file: both unproven, or both proven by its bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TwoKinds {
    pub first: MediaUrn,
    pub second: MediaUrn,
    /// Whether the file's bytes prove both; otherwise nothing proves either.
    pub proven: bool,
}

/// What the candidates come to: those that stand, in the candidates' order,
/// or the two standing candidates no file is both.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Standing {
    Stand(Vec<MediaUrn>),
    Refused(TwoKinds),
}

/// The candidates that stand (the module's rule, decided by the model's
/// `stands`), in the candidates' order, unless two of them are disjoint (the
/// model's `refusal`). An invalid validation pattern is an error naming its
/// definition.
pub fn surviving_candidates(
    content: Content<'_>,
    candidates: &[FileMediaCandidate],
    verdict: &AdapterVerdict,
) -> Result<Standing, String> {
    let mut modelled: Vec<model::Candidate> = Vec::with_capacity(candidates.len());
    for c in candidates {
        modelled.push(model::Candidate { urn: formal(&c.urn), rules: rules_verdict(content, c)? });
    }
    let all: lungo::List<model::Candidate> = modelled.iter().cloned().collect();
    let owners: lungo::List<::tagged_urn::FormalUrn> = verdict.owners.iter().map(formal).collect();
    let claims: lungo::List<::tagged_urn::FormalUrn> = verdict.claimed.iter().map(formal).collect();
    if let Some((i, j)) = model::refusal(all.clone(), owners.clone(), claims.clone()) {
        let position = |n: lungo::Nat| n.to_u64().expect("a candidate's position fits in u64") as usize;
        let (i, j) = (position(i), position(j));
        return Ok(Standing::Refused(TwoKinds {
            first: candidates[i].urn.clone(),
            second: candidates[j].urn.clone(),
            proven: model::proven(owners, claims, modelled[i].clone()),
        }));
    }
    Ok(Standing::Stand(
        candidates
            .iter()
            .zip(modelled)
            .filter(|(_, m)| model::stands(all.clone(), owners.clone(), claims.clone(), m.clone()))
            .map(|(c, _)| c.urn.clone())
            .collect(),
    ))
}

/// Refine what stands through the value adapters and keep only the most
/// specific member of each line of refinement (the model's
/// `mostSpecific`), in order. Content that is not UTF-8 holds no text, so no
/// value adapter is asked of it.
pub fn settle(
    survivors: &[MediaUrn],
    value_adapters: &ValueAdapterRegistry,
    content: Content<'_>,
) -> Result<Vec<String>, String> {
    let text = content.text();
    let mut refined: Vec<MediaUrn> = Vec::new();
    for urn in survivors {
        let urn = match text {
            None => urn.clone(),
            Some(text) => value_adapters
                .refine_media_urn(urn, text)
                .map_err(|e| e.to_string())?,
        };
        if !refined.iter().any(|seen| seen.is_equivalent(&urn)) {
            refined.push(urn);
        }
    }
    let all: lungo::List<::tagged_urn::FormalUrn> = refined.iter().map(formal).collect();
    Ok(refined
        .iter()
        .filter(|u| model::most_specific(all.clone(), formal(u)))
        .map(|u| u.to_string())
        .collect())
}

/// The one media a host that cannot ask uses, of what detection settled
/// ([`FileMedia::media`]): the most specific, the first of them on a tie (the
/// model's `primary`). It is taken only of what detection settles, never of
/// the kinds an extension names ([`extension_media`]), which it would choose
/// among by their order: a file known by its name alone is their join
/// ([`extension_type`]). `None` only for an empty list; a member that is no
/// media URN is an error naming it.
pub fn primary_media(media: &[String]) -> Result<Option<&str>, String> {
    let mut all: Vec<::tagged_urn::FormalUrn> = Vec::with_capacity(media.len());
    for m in media {
        let urn = MediaUrn::from_string(m).map_err(|e| format!("'{m}' is no media URN: {e}"))?;
        all.push(formal(&urn));
    }
    Ok(model::primary(all.into_iter().collect()).map(|i| {
        let i = i.to_u64().expect("a position of the list fits in u64") as usize;
        media[i].as_str()
    }))
}

fn lowercase_extension(path: &Path) -> String {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_lowercase())
        .unwrap_or_default()
}

/// Why the fabric could not say what the file at `path` can be: its file
/// types are not all cached and none can be fetched, or the registry's own
/// failure.
fn fabric_unavailable(path: PathBuf, error: crate::fabric::registry::FabricRegistryError) -> InputResolverError {
    match error {
        crate::fabric::registry::FabricRegistryError::NotCached(reason) => {
            InputResolverError::FileTypesNotCached { path, reason }
        }
        error => InputResolverError::FabricUnavailable { path, reason: error.to_string() },
    }
}

/// The file media types a file with this extension can be, with their
/// validation rules: the fabric's answer, loaded when first asked.
async fn candidates_for(
    path: &Path,
    extension: &str,
    registry: &FabricRegistry,
) -> Result<Vec<FileMediaCandidate>, InputResolverError> {
    if extension.is_empty() {
        return Err(InputResolverError::NoExtension(path.to_path_buf()));
    }
    let defs = registry
        .file_media_for_extension(extension)
        .await
        .map_err(|e| fabric_unavailable(path.to_path_buf(), e))?;
    if defs.is_empty() {
        return Err(InputResolverError::UnknownExtension {
            path: path.to_path_buf(),
            extension: extension.to_string(),
        });
    }
    defs.into_iter()
        .map(|def| {
            let urn = MediaUrn::from_string(&def.urn).map_err(|e| InputResolverError::InspectionFailed {
                path: path.to_path_buf(),
                reason: format!("the fabric's media definition '{}' has no valid URN: {e}", def.urn),
            })?;
            Ok(FileMediaCandidate { urn, validation: def.validation })
        })
        .collect()
}

fn read_prefix(path: &Path) -> Result<(u64, Vec<u8>), InputResolverError> {
    use std::io::Read;
    let io_error = |e: std::io::Error| match e.kind() {
        std::io::ErrorKind::NotFound => InputResolverError::NotFound(path.to_path_buf()),
        std::io::ErrorKind::PermissionDenied => InputResolverError::PermissionDenied(path.to_path_buf()),
        _ => InputResolverError::IoError { path: path.to_path_buf(), error: e },
    };
    let size = std::fs::metadata(path).map_err(io_error)?.len();
    let mut buf = Vec::with_capacity((size as usize).min(MAX_CONTENT_INSPECTION_BYTES));
    std::fs::File::open(path)
        .map_err(io_error)?
        .take(MAX_CONTENT_INSPECTION_BYTES as u64)
        .read_to_end(&mut buf)
        .map_err(io_error)?;
    Ok((size, buf))
}

/// Ask every cartridge whose adapter covers a candidate what the file is.
/// A cartridge that has nothing to claim gives no answer, and claims nothing.
/// One that fails — its answer an error, or it could not be asked at all —
/// judged nothing, so the file is not inspected: once every owner has been
/// asked, the failures end detection as [`InputResolverError::NotInspected`],
/// in the order the cartridges were asked, and no candidate is decided.
async fn consult(
    path: &Path,
    candidates: &[FileMediaCandidate],
    adapters: &dyn AdapterSource,
    invoker: &dyn CartridgeAdapterInvoker,
) -> Result<AdapterVerdict, InputResolverError> {
    let urns: Vec<MediaUrn> = candidates.iter().map(|c| c.urn.clone()).collect();
    let pairs = adapters.adapters_for(&urns);
    let mut verdict = AdapterVerdict::default();
    let mut failures: Vec<InspectionFailure> = Vec::new();
    let mut asked: HashSet<String> = HashSet::new();
    for (cartridge_id, adapter_urn) in pairs {
        verdict.owners.push(adapter_urn.clone());
        if !asked.insert(cartridge_id.clone()) {
            continue;
        }
        match invoker.invoke_adapter_selection(&cartridge_id, path).await {
            Ok(Some(claims)) => {
                for claim in claims {
                    match MediaUrn::from_string(&claim) {
                        Ok(urn) => verdict.claimed.push(urn),
                        Err(e) => tracing::error!(
                            target: "capdag::input_resolver",
                            cartridge_id = %cartridge_id,
                            claim = %claim,
                            error = %e,
                            "a cartridge claimed a file as something that is no media URN"
                        ),
                    }
                }
            }
            Ok(None) => {}
            Err(e) => failures.push(InspectionFailure {
                cartridge: cartridge_id.clone(),
                reason: match e {
                    InputResolverError::InspectionFailed { reason, .. } => reason,
                    other => other.to_string(),
                },
            }),
        }
    }
    if failures.is_empty() {
        Ok(verdict)
    } else {
        Err(InputResolverError::NotInspected { path: path.to_path_buf(), failures })
    }
}

/// What a file is, by its extension and its content: the one detection
/// every host runs ([module docs](self)). A host with no cartridges passes
/// [`NoAdapters`] and [`NoInvoker`].
pub async fn detect_file_media(
    path: &Path,
    registry: &FabricRegistry,
    adapters: &dyn AdapterSource,
    invoker: &dyn CartridgeAdapterInvoker,
    value_adapters: &ValueAdapterRegistry,
) -> Result<FileMedia, InputResolverError> {
    let extension = lowercase_extension(path);
    let candidates = candidates_for(path, &extension, registry).await?;
    let (size_bytes, bytes) = read_prefix(path)?;
    let content = Content { bytes: &bytes, whole: bytes.len() as u64 == size_bytes };
    let verdict = consult(path, &candidates, adapters, invoker).await?;
    let failed = |reason: String| InputResolverError::InspectionFailed { path: path.to_path_buf(), reason };
    let survivors = match surviving_candidates(content, &candidates, &verdict).map_err(failed)? {
        Standing::Stand(survivors) => survivors,
        Standing::Refused(two) => {
            return Err(InputResolverError::TwoKinds {
                path: path.to_path_buf(),
                first: two.first.to_string(),
                second: two.second.to_string(),
                proven: two.proven,
            })
        }
    };
    if survivors.is_empty() {
        return Err(failed(format!(
            "its content is none of the {} media types the fabric declares for .{extension}",
            candidates.len()
        )));
    }
    let media = settle(&survivors, value_adapters, content).map_err(failed)?;
    Ok(FileMedia {
        path: path.to_path_buf(),
        size_bytes,
        extension,
        candidates: candidates.iter().map(|c| c.urn.to_string()).collect(),
        media,
    })
}

/// What a file with this extension may be before its content is read: the
/// kinds its extension names, in the candidates' order, each read complete.
/// With no rules read and no cartridge asked, the model's rule keeps every
/// base (`bases_stand`). A file of the extension is one of them, and their
/// join is what it is by its name alone ([`extension_type`]); none of them is
/// what it is by its name.
pub async fn extension_media(
    extension: &str,
    registry: &FabricRegistry,
) -> Result<Vec<String>, InputResolverError> {
    Ok(extension_kinds(extension, registry).await?.iter().map(MediaUrn::to_string).collect())
}

/// What a file is by its extension alone, for a host without its bytes: the
/// join of the kinds its extension names ([`extension_media`]), the least type
/// that holds every one of them (`.txt` is
/// `media:enc=utf8;ext=txt;text=prose|pip-requirements`). A plan begins on it
/// only when every shape it may have, read complete, is a file type of the
/// fabric, as the planner admits a source ([`MediaUrn::ends_on`] over
/// [`FabricRegistry::file_type_bookends`]); an extension whose join has a
/// shape that is no file type names no source, and is refused naming its
/// kinds ([`InputResolverError::NamesNoSource`]): `.ts`, TypeScript or a
/// transport stream, joins to a type one of whose shapes is UTF-8 text with
/// `ext=ts`. A host with the file in hand detects it
/// ([`detect_file_media`]) instead.
pub async fn extension_type(extension: &str, registry: &FabricRegistry) -> Result<MediaUrn, InputResolverError> {
    let extension = extension.to_lowercase();
    let kinds = extension_kinds(&extension, registry).await?;
    let join = MediaUrn::least_upper_bound(&kinds);
    let bookends = registry
        .file_type_bookends()
        .await
        .map_err(|e| fabric_unavailable(PathBuf::from(format!("*.{extension}")), e))?;
    match join.ends_on(&bookends) {
        Some(_) => Ok(join),
        None => Err(InputResolverError::NamesNoSource { extension, kinds, join }),
    }
}

/// The kinds an extension names that stand before its content is read
/// ([`extension_media`]).
async fn extension_kinds(extension: &str, registry: &FabricRegistry) -> Result<Vec<MediaUrn>, InputResolverError> {
    let path = PathBuf::from(format!("*.{extension}"));
    let candidates = candidates_for(&path, &extension.to_lowercase(), registry).await?;
    let modelled: Vec<model::Candidate> = candidates
        .iter()
        .map(|c| model::Candidate { urn: formal(&c.urn), rules: model::Rules::Unruled })
        .collect();
    let all: lungo::List<model::Candidate> = modelled.iter().cloned().collect();
    Ok(candidates
        .into_iter()
        .zip(modelled)
        .filter(|(_, m)| model::stands(all.clone(), lungo::List::from(Vec::new()), lungo::List::from(Vec::new()), m.clone()))
        .map(|(c, _)| c.urn)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input_resolver::value_adapter::{ValueAdapter, ValueAdapterResult};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    /// A value adapter that refines any text it is given, empty text included.
    struct RefinesAnyText;

    impl ValueAdapter for RefinesAnyText {
        fn name(&self) -> &'static str {
            "RefinesAnyText"
        }

        fn refine(&self, base_media_urn: &str, _value: &str) -> Option<ValueAdapterResult> {
            Some(ValueAdapterResult { media_urn: format!("{base_media_urn};refined") })
        }
    }

    // TEST1984: Content that is not UTF-8 holds no text, so settle asks no value
    // adapter of it and keeps the survivor as it stands; UTF-8 content is refined.
    #[test]
    fn test1984_settle_asks_no_value_adapter_of_binary_content() {
        let mut adapters = ValueAdapterRegistry::new();
        adapters.register("media:", Arc::new(RefinesAnyText));
        let survivor = MediaUrn::from_string("media:enc=utf8;fmt=json").unwrap();

        let binary = settle(std::slice::from_ref(&survivor), &adapters, Content::whole(&[0xff, 0xfe, 0x00])).unwrap();
        assert_eq!(binary, vec![survivor.to_string()]);

        let text = settle(std::slice::from_ref(&survivor), &adapters, Content::whole(b"x")).unwrap();
        let refined = MediaUrn::from_string("media:enc=utf8;fmt=json;refined").unwrap();
        assert_eq!(text, vec![refined.to_string()]);
    }

    /// A cartridge that claims every file as one media type, counting how
    /// often it is asked.
    struct ClaimsOne {
        claim: String,
        calls: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl CartridgeAdapterInvoker for ClaimsOne {
        async fn invoke_adapter_selection(
            &self,
            _cartridge_id: &str,
            _file_path: &Path,
        ) -> Result<Option<Vec<String>>, InputResolverError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(Some(vec![self.claim.clone()]))
        }
    }

    // TEST1318: A cartridge with two incomparable adapters owns the candidates
    // under both: asked once, it claims only the record type, so the list
    // candidate under its second adapter is owned, unclaimed, and does not
    // stand.
    #[tokio::test]
    async fn test1318_second_owning_adapter_keeps_unclaimed_candidate_out() {
        let record = "media:enc=utf8;ext=json;fmt=json;record";
        let list = "media:enc=utf8;ext=json;fmt=json;list";
        let mut adapters = MediaAdapterRegistry::new(Arc::new(FabricRegistry::new_for_test()));
        adapters
            .register_cap_group("g", &[record.to_string(), list.to_string()], "datacartridge")
            .expect("two incomparable adapters register");
        let candidates: Vec<FileMediaCandidate> = [record, list]
            .iter()
            .map(|u| FileMediaCandidate { urn: MediaUrn::from_string(u).unwrap(), validation: None })
            .collect();
        let invoker = ClaimsOne { claim: record.to_string(), calls: AtomicUsize::new(0) };

        let verdict = consult(Path::new("doc.json"), &candidates, &adapters, &invoker).await.expect("the cartridge answers");
        assert_eq!(invoker.calls.load(Ordering::SeqCst), 1, "the cartridge is asked once");
        assert_eq!(verdict.owners.len(), 2, "both adapters own candidates");

        assert_eq!(
            surviving_candidates(Content::whole(br#"{"a": 1}"#), &candidates, &verdict).unwrap(),
            Standing::Stand(vec![MediaUrn::from_string(record).unwrap()]),
            "the list candidate is owned and unclaimed, so only the claimed record stands"
        );
    }

    fn urn(text: &str) -> MediaUrn {
        MediaUrn::from_string(text).unwrap()
    }

    fn unruled(text: &str) -> FileMediaCandidate {
        FileMediaCandidate { urn: urn(text), validation: None }
    }

    fn patterned(text: &str, pattern: &str) -> FileMediaCandidate {
        FileMediaCandidate {
            urn: urn(text),
            validation: Some(MediaValidation { pattern: Some(pattern.to_string()), ..Default::default() }),
        }
    }

    fn verdict(owners: &[&str], claimed: &[&str]) -> AdapterVerdict {
        AdapterVerdict {
            owners: owners.iter().map(|u| urn(u)).collect(),
            claimed: claimed.iter().map(|u| urn(u)).collect(),
        }
    }

    const PROSE: &str = "media:enc=utf8;ext=txt;text=prose";
    const PIP: &str = "media:enc=utf8;ext=txt;text=pip-requirements";
    const PIP_PATTERN: &str = r"^(?:[A-Za-z0-9][A-Za-z0-9._-]*(?:[<>=!~]=?[^\s]+)?\s*(?:#.*)?\n?)+$";

    // TEST7332: a `.txt` is presumed prose by its extension, and what its
    // bytes prove outweighs that presumption: content pip requirements' pattern
    // matches is pip requirements alone, and any other `.txt` (prose, empty)
    // is prose alone. The two are values of one key, so no file is both.
    #[test]
    fn test7332_a_proven_kind_outweighs_the_presumption_it_is_disjoint_from() {
        let candidates = [unruled(PROSE), patterned(PIP, PIP_PATTERN)];
        let none = AdapterVerdict::default();
        assert_eq!(
            surviving_candidates(Content::whole(b"requests==2.31.0\nnumpy>=1.26\n"), &candidates, &none).unwrap(),
            Standing::Stand(vec![urn(PIP)]),
            "a requirements file is pip requirements alone"
        );
        for prose in [&b"Dear reader, this is a note.\n"[..], b""] {
            assert_eq!(
                surviving_candidates(Content::whole(prose), &candidates, &none).unwrap(),
                Standing::Stand(vec![urn(PROSE)]),
                "{:?} is prose alone",
                String::from_utf8_lossy(prose)
            );
        }
    }

    // TEST7333: an owned candidate a consulted cartridge claims is proven, so
    // the presumption disjoint from it falls; unclaimed, it does not stand and
    // the presumption does.
    #[test]
    fn test7333_a_claimed_candidate_makes_the_presumption_fall() {
        let candidates = [unruled(PROSE), unruled(PIP)];
        assert_eq!(
            surviving_candidates(Content::whole(b"requests\n"), &candidates, &verdict(&[PIP], &[PIP])).unwrap(),
            Standing::Stand(vec![urn(PIP)])
        );
        assert_eq!(
            surviving_candidates(Content::whole(b"requests\n"), &candidates, &verdict(&[PIP], &[])).unwrap(),
            Standing::Stand(vec![urn(PROSE)])
        );
    }

    const TYPESCRIPT: &str = "media:enc=utf8;ext=typescript";
    const TRANSPORT_STREAM: &str = "media:ext=ts;video";

    fn cached(registry: &FabricRegistry, urn: &str, extension: &str) {
        cached_with(registry, urn, extension, None);
    }

    /// `cached`, with the validation rules its definition declares.
    fn cached_with(registry: &FabricRegistry, urn: &str, extension: &str, validation: Option<MediaValidation>) {
        let def = crate::StoredMediaDef {
            dims: Vec::new(),
            urn: urn.to_string(),
            version: 0,
            media_type: "application/octet-stream".to_string(),
            title: urn.to_string(),
            profile_uri: None,
            schema: None,
            description: None,
            documentation: None,
            validation,
            metadata: None,
            extensions: vec![extension.to_string()],
        };
        registry.insert_cached_media_def_for_test(def).expect("the registry cache holds the test media def");
    }

    // TEST7334: two candidates of one extension that no file is at once,
    // neither ruled nor owned, both stand on the extension alone: detection
    // refuses the file, naming both, rather than calling it two things.
    #[tokio::test]
    async fn test7334_two_unproven_disjoint_candidates_refuse_the_file() {
        let registry = FabricRegistry::new_for_test();
        cached(&registry, TYPESCRIPT, "ts");
        cached(&registry, TRANSPORT_STREAM, "ts");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("main.ts");
        std::fs::write(&path, "export const x = 1;\n").unwrap();
        let err = detect_file_media(&path, &registry, &NoAdapters, &NoInvoker, &ValueAdapterRegistry::new())
            .await
            .expect_err("a file two disjoint kinds stand for is refused");
        let InputResolverError::TwoKinds { first, second, proven, .. } = &err else {
            panic!("refused as two kinds, got {err}");
        };
        assert_eq!((first.as_str(), second.as_str(), *proven), (TYPESCRIPT, TRANSPORT_STREAM, false));
        assert_eq!(
            err.to_string(),
            format!(
                "{} could be '{TYPESCRIPT}' or '{TRANSPORT_STREAM}': nothing in its bytes proves either, and no file is both",
                path.display()
            )
        );
    }

    // TEST7335: of two disjoint candidates of one extension, the one a
    // consulted cartridge owns and claims stands alone.
    #[test]
    fn test7335_a_claim_settles_two_disjoint_candidates() {
        let candidates = [unruled(TYPESCRIPT), unruled(TRANSPORT_STREAM)];
        assert_eq!(
            surviving_candidates(Content::whole(&[0x47]), &candidates, &verdict(&[TRANSPORT_STREAM], &[TRANSPORT_STREAM])).unwrap(),
            Standing::Stand(vec![urn(TRANSPORT_STREAM)])
        );
    }

    // TEST7336: two disjoint candidates whose content rules the file both
    // meets: its evidence contradicts itself, and the file is refused, naming
    // both as proven.
    #[test]
    fn test7336_two_proven_disjoint_candidates_refuse_the_file() {
        let candidates = [patterned(PROSE, "."), patterned(PIP, PIP_PATTERN)];
        assert_eq!(
            surviving_candidates(Content::whole(b"requests\n"), &candidates, &AdapterVerdict::default()).unwrap(),
            Standing::Refused(TwoKinds { first: urn(PROSE), second: urn(PIP), proven: true })
        );
    }

    // TEST7337: a cartridge that owns two disjoint candidates and claims both
    // proves two things no file is: the file is refused, naming both as proven.
    #[test]
    fn test7337_a_cartridge_claiming_two_disjoint_kinds_refuses_the_file() {
        let record = "media:enc=utf8;ext=json;fmt=json;record";
        let list = "media:enc=utf8;ext=json;fmt=json;list";
        let candidates = [unruled(list), unruled(record)];
        assert_eq!(
            surviving_candidates(Content::whole(b"{}"), &candidates, &verdict(&["media:enc=utf8;ext=json;fmt=json"], &[record, list]))
                .unwrap(),
            Standing::Refused(TwoKinds { first: urn(list), second: urn(record), proven: true })
        );
    }

    const JSON: &str = "media:enc=utf8;ext=json;fmt=json";
    const JSON_RECORD: &str = "media:enc=utf8;ext=json;fmt=json;record";
    const JSON_LIST: &str = "media:enc=utf8;ext=json;fmt=json;list";
    const JSON_RECORDS: &str = "media:enc=utf8;ext=json;fmt=json;list;record";

    // TEST7338: candidates and claims are complete kinds. With the four JSON
    // file types owned by an adapter of `media:enc=utf8;ext=json;fmt=json`,
    // the claim of a record proves the record alone: read complete, the bare
    // JSON file type is JSON that is neither a list nor a record, which a
    // record is not, so it does not stand.
    #[test]
    fn test7338_a_claim_proves_only_the_kind_it_names() {
        let candidates = [unruled(JSON), unruled(JSON_LIST), unruled(JSON_RECORDS), unruled(JSON_RECORD)];
        assert_eq!(
            surviving_candidates(Content::whole(br#"{"a": 1}"#), &candidates, &verdict(&[JSON], &[JSON_RECORD])).unwrap(),
            Standing::Stand(vec![urn(JSON_RECORD)])
        );
    }

    // TEST7339: before its content is read, a file of an extension may be any
    // of the extension's kinds: each, read complete, is a base, and every one
    // is listed, in the candidates' order.
    #[tokio::test]
    async fn test7339_extension_media_lists_every_kind_of_the_extension() {
        let registry = FabricRegistry::new_for_test();
        for kind in [JSON, JSON_RECORD, JSON_LIST, JSON_RECORDS] {
            cached(&registry, kind, "json");
        }
        let kinds = extension_media("json", &registry).await.unwrap();
        let mut expected = vec![urn(JSON), urn(JSON_LIST), urn(JSON_RECORDS), urn(JSON_RECORD)];
        expected.sort_by(|a, b| a.structural_cmp(b));
        assert_eq!(kinds, expected.iter().map(|u| u.to_string()).collect::<Vec<_>>());
    }

    const TS_CODE: &str = "media:code;enc=utf8;ext=typescript;typescript";
    const TS_VIDEO: &str = "media:ext=ts;video";

    // TEST7411: a file known by its name alone is the join of its extension's
    // kinds, never one of them: a `.txt` that may be prose, which nothing
    // rules, or pip requirements, which a pattern proves, is either, and so
    // `text=prose|pip-requirements`, whose every shape is a file type. Of the
    // two equally specific kinds no order picks one. A single kind is itself.
    #[tokio::test]
    async fn test7411_a_file_by_its_extension_alone_is_the_join_of_its_kinds() {
        let registry = FabricRegistry::new_for_test();
        cached(&registry, PROSE, "txt");
        let pip = MediaValidation { pattern: Some(PIP_PATTERN.to_string()), ..Default::default() };
        cached_with(&registry, PIP, "txt", Some(pip));
        cached(&registry, JSON, "json");

        let txt = extension_type("TXT", &registry).await.unwrap();
        assert!(txt.is_equivalent(&urn("media:enc=utf8;ext=txt;text=prose|pip-requirements")), "{txt}");
        assert!(!txt.is_equivalent(&urn(PROSE)) && !txt.is_equivalent(&urn(PIP)), "neither kind is what it is: {txt}");
        let json = extension_type("json", &registry).await.unwrap();
        assert!(json.is_equivalent(&urn(JSON)), "{json}");
        assert!(matches!(
            extension_type("zzzz", &registry).await,
            Err(InputResolverError::UnknownExtension { extension, .. }) if extension == "zzzz"
        ));
    }

    // TEST7412: an extension whose kinds join to a type with a shape that is
    // no file type names no source, and is refused naming its kinds: a `.ts`
    // is TypeScript or an MPEG transport stream, and their join is open at
    // every key where the two differ, so one of its shapes is UTF-8 text with
    // `ext=ts`, which no file type is.
    #[tokio::test]
    async fn test7412_an_extension_whose_join_is_no_file_type_names_no_source() {
        let registry = FabricRegistry::new_for_test();
        cached(&registry, TS_CODE, "ts");
        cached(&registry, TS_VIDEO, "ts");

        let refused = extension_type("ts", &registry).await.unwrap_err();
        let InputResolverError::NamesNoSource { extension, kinds, join } = &refused else {
            panic!("a .ts file is refused as naming no source: {refused}");
        };
        assert_eq!(extension, "ts");
        assert_eq!(kinds, &vec![urn(TS_CODE), urn(TS_VIDEO)]);
        assert!(join.is_equivalent(&MediaUrn::least_upper_bound(&[urn(TS_CODE), urn(TS_VIDEO)])), "{join}");
        assert_eq!(
            refused.to_string(),
            format!(
                "a .ts file names no source: by its extension alone it is one of '{TS_CODE}' and '{TS_VIDEO}', \
                 whose join '{join}' has a shape that is no file type"
            )
        );
    }

    const DAT_TEXT: &str = "media:enc=utf8;ext=dat";
    const DAT_BINARY: &str = "media:ext=dat;packed";

    // TEST7340: what a kind says of its encoding, its bytes show. A kind that
    // says enc=utf8 is refuted by bytes that are no UTF-8, whatever rules it
    // declares, so the other kind of its extension stands alone; UTF-8 bytes
    // prove nothing, and the two kinds, unproven, refuse the file. A character
    // the read window of a longer file divides at its end is the window's, not
    // the encoding's; the same cut ending a whole file is no UTF-8.
    #[test]
    fn test7340_a_kind_saying_utf8_is_refuted_by_bytes_that_are_no_utf8() {
        let candidates = [unruled(DAT_TEXT), unruled(DAT_BINARY)];
        let none = AdapterVerdict::default();
        assert_eq!(
            surviving_candidates(Content::whole(&[0xff, 0xfe, 0x00]), &candidates, &none).unwrap(),
            Standing::Stand(vec![urn(DAT_BINARY)])
        );
        assert_eq!(
            surviving_candidates(Content::whole(b"plain words"), &candidates, &none).unwrap(),
            Standing::Refused(TwoKinds { first: urn(DAT_TEXT), second: urn(DAT_BINARY), proven: false }),
            "UTF-8 bytes refute nothing and prove nothing"
        );
        let ruled = [patterned(DAT_TEXT, ".*"), unruled(DAT_BINARY)];
        assert_eq!(
            surviving_candidates(Content::whole(&[0xff, 0xfe, 0x00]), &ruled, &none).unwrap(),
            Standing::Stand(vec![urn(DAT_BINARY)]),
            "a pattern the kind declares does not save it from bytes that are no UTF-8"
        );
        let cut = [b'c', b'a', b'f', 0xc3];
        let text_alone = [unruled(DAT_TEXT)];
        assert_eq!(
            surviving_candidates(Content { bytes: &cut, whole: false }, &text_alone, &none).unwrap(),
            Standing::Stand(vec![urn(DAT_TEXT)]),
            "the window of a longer file divides a character at its end"
        );
        assert_eq!(
            surviving_candidates(Content::whole(&cut), &text_alone, &none).unwrap(),
            Standing::Stand(vec![]),
            "a whole file ending in half a character is no UTF-8"
        );
    }

    // TEST7341: through detection of real files: a UTF-8 file longer than the
    // read window, whose window ends inside a character, is detected as its
    // UTF-8 kind; the same window's bytes as a whole file end in half a
    // character, are no UTF-8, and are none of the extension's kinds.
    #[tokio::test]
    async fn test7341_a_character_the_window_divides_is_the_windows() {
        let registry = FabricRegistry::new_for_test();
        cached(&registry, DAT_TEXT, "dat");
        let mut longer = vec![b'a'; MAX_CONTENT_INSPECTION_BYTES - 1];
        longer.extend_from_slice("éb".as_bytes());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("long.dat");
        std::fs::write(&path, &longer).unwrap();
        let found = detect_file_media(&path, &registry, &NoAdapters, &NoInvoker, &ValueAdapterRegistry::new())
            .await
            .expect("a character the window divides is the window's");
        assert_eq!(found.media, vec![urn(DAT_TEXT).to_string()]);

        let cut = dir.path().join("cut.dat");
        std::fs::write(&cut, &longer[..MAX_CONTENT_INSPECTION_BYTES]).unwrap();
        let err = detect_file_media(&cut, &registry, &NoAdapters, &NoInvoker, &ValueAdapterRegistry::new())
            .await
            .expect_err("a whole file ending in half a character is no UTF-8");
        assert!(matches!(err, InputResolverError::InspectionFailed { .. }), "{err}");
    }

    // TEST7343: only a valid sequence the window cuts short is the window's:
    // a lead byte that begins a sequence, followed by fewer bytes than it
    // needs, each in its lead's range. A window ending in a byte that begins
    // no sequence (FF, F5, C0) or in a lead followed by a byte outside its
    // range (E0 80, ED A0, F0 80, F4 90) is no UTF-8, and a kind saying
    // enc=utf8 does not stand on it.
    #[test]
    fn test7343_only_a_valid_sequence_the_window_cuts_is_the_windows() {
        let text_alone = [unruled(DAT_TEXT)];
        let none = AdapterVerdict::default();
        let window = |tail: &[u8]| [b"caf".as_slice(), tail].concat();
        for tail in [&[0xc3u8][..], &[0xe0, 0xa0], &[0xed, 0x9f], &[0xf0, 0x90, 0x80], &[0xf4, 0x8f, 0xbf]] {
            assert_eq!(
                surviving_candidates(Content { bytes: &window(tail), whole: false }, &text_alone, &none).unwrap(),
                Standing::Stand(vec![urn(DAT_TEXT)]),
                "{tail:02x?} begins a character the window divides"
            );
        }
        for tail in [&[0xffu8][..], &[0xf5], &[0xc0], &[0xe0, 0x80], &[0xed, 0xa0], &[0xf0, 0x80], &[0xf4, 0x90]] {
            assert_eq!(
                surviving_candidates(Content { bytes: &window(tail), whole: false }, &text_alone, &none).unwrap(),
                Standing::Stand(vec![]),
                "{tail:02x?} begins no character, so the window is no UTF-8"
            );
        }
    }

    // TEST7344: a byte signature is read as a definition declares it: a
    // stride of null is no stride, so the signature stands once, at its
    // offset, and a value breaking it is told so without a stride; a field a
    // signature does not have, and a signature without its hex or offset, are
    // refused, naming the field.
    #[test]
    fn test7344_a_byte_signature_is_read_strictly() {
        use serde_json::json;
        let read = |signature: serde_json::Value| {
            serde_json::from_value::<MediaValidation>(json!({ "signature": signature })).map_err(|e| e.to_string())
        };
        let once = read(json!({ "hex": "47", "offset": 0, "stride": null })).expect("a stride of null is no stride");
        let stream = FileMediaCandidate { urn: urn(TS_STREAM), validation: Some(once.clone()) };
        assert_eq!(
            surviving_candidates(Content::whole(&[0x47, 0xff, 0xff]), &[stream], &AdapterVerdict::default()).unwrap(),
            Standing::Stand(vec![urn(TS_STREAM)]),
            "the signature stands once, at its offset"
        );
        assert_eq!(once.violation(&json!("G")).unwrap(), None);
        assert_eq!(once.violation(&json!("x")).unwrap(), Some("signature '47' at 0".to_string()));
        for (signature, field) in [
            (json!({ "hex": "47", "offset": 0, "strides": 188 }), "strides"),
            (json!({ "hex": "47" }), "offset"),
            (json!({ "offset": 0 }), "hex"),
        ] {
            let err = read(signature).expect_err(field);
            assert!(err.contains(field), "{err}");
        }
    }

    const TS_SOURCE: &str = "media:code;enc=utf8;ext=typescript;typescript";
    const TS_STREAM: &str = "media:ext=ts;video";

    fn signed(text: &str, hex: &str, offset: usize, stride: Option<usize>) -> FileMediaCandidate {
        FileMediaCandidate {
            urn: urn(text),
            validation: Some(MediaValidation {
                signature: Some(crate::ByteSignature { hex: hex.to_string(), offset, stride }),
                ..Default::default()
            }),
        }
    }

    /// `packets` 188-byte packets, each opening with the sync byte 0x47 and
    /// filled with bytes that are no UTF-8.
    fn transport_stream(packets: usize) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(packets * 188);
        for _ in 0..packets {
            bytes.push(0x47);
            bytes.extend(std::iter::repeat(0xff).take(187));
        }
        bytes
    }

    // TEST7342: a byte signature is judged on a file's raw bytes: met when its
    // bytes stand at its offset and at every stride after it whose whole
    // signature the bytes read hold, unmet when one is missing or the bytes
    // are shorter than offset and signature. So of `.ts`'s two kinds, an MPEG
    // transport stream is the stream alone, a UTF-8 file is TypeScript, the
    // presumption, alone, and bytes that are neither are no kind of `.ts`. A
    // malformed signature is an error naming its definition and the field; a
    // value is held to a signature by its UTF-8 bytes.
    #[test]
    fn test7342_a_byte_signature_tells_a_transport_stream_from_typescript() {
        let candidates = [unruled(TS_SOURCE), signed(TS_STREAM, "47", 0, Some(188))];
        let none = AdapterVerdict::default();
        let stream = transport_stream(4);
        assert_eq!(
            surviving_candidates(Content::whole(&stream), &candidates, &none).unwrap(),
            Standing::Stand(vec![urn(TS_STREAM)])
        );
        let mut broken = stream.clone();
        broken[188 * 2] = 0x00;
        assert_eq!(
            surviving_candidates(Content::whole(&broken), &candidates, &none).unwrap(),
            Standing::Stand(vec![]),
            "a packet without its sync byte: neither a stream nor UTF-8"
        );
        let partial = &transport_stream(3)[..188 * 2 + 40];
        assert_eq!(
            surviving_candidates(Content::whole(partial), &candidates, &none).unwrap(),
            Standing::Stand(vec![urn(TS_STREAM)]),
            "a stream cut inside a packet is judged by what the bytes hold"
        );
        assert_eq!(
            surviving_candidates(Content::whole(b"export const x = 1;\n"), &candidates, &none).unwrap(),
            Standing::Stand(vec![urn(TS_SOURCE)])
        );
        assert_eq!(
            surviving_candidates(Content::whole(b""), &[signed(TS_STREAM, "47", 0, Some(188))], &none).unwrap(),
            Standing::Stand(vec![]),
            "bytes shorter than offset and signature do not hold it"
        );
        let magic = [signed(TS_STREAM, "89504e47", 0, None)];
        assert_eq!(
            surviving_candidates(Content::whole(&[0x89, 0x50, 0x4e, 0x47, 0x0d]), &magic, &none).unwrap(),
            Standing::Stand(vec![urn(TS_STREAM)]),
            "without a stride the signature stands once, at its offset"
        );
        for (hex, stride, field) in [("4g", None, "signature.hex '4g'"), ("4", None, "signature.hex '4'"), ("4A", None, "signature.hex '4A'"), ("47", Some(0), "signature.stride '0'")] {
            let err = surviving_candidates(Content::whole(&stream), &[signed(TS_STREAM, hex, 0, stride)], &none).unwrap_err();
            assert!(err.contains(TS_STREAM) && err.contains(field), "{err}");
        }
        let held = MediaValidation { signature: Some(crate::ByteSignature { hex: "4d5a".into(), offset: 0, stride: None }), ..Default::default() };
        assert_eq!(held.violation(&serde_json::json!("MZ90")).unwrap(), None, "a string is held to it by its UTF-8 bytes");
        assert_eq!(held.violation(&serde_json::json!("ZM")).unwrap(), Some("signature '4d5a' at 0".to_string()));
        assert_eq!(held.violation(&serde_json::json!(3)).unwrap(), Some("signature '4d5a' at 0".to_string()), "no other value bears one");
    }
}
