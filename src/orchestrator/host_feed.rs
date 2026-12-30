//! Live feeds the host opens (13.2 §Live feeds).
//!
//! **Device feeds.** Every device feed of a run (`crate::capture`'s
//! families) is opened by the host that runs the plan, when the run starts,
//! never by a cartridge ([`HostFeed`]). The host streams the feed's items to
//! the cap that consumes them as that cap's ordinary input stream
//! ([`FeedInput`]), labelled with what the items are: live, item by item, to
//! a main input that streams; whole, as one bounded sequence once the feed
//! ends, to one that does not. The host holds the tap: a stop closes it, the
//! feed ends, and the host ends the stream.
//!
//! **A cartridge's own family feeding a map.** A live source feeding a map
//! directly is opened by the HOST: the host iterates the items, so it holds
//! the feed. A family a cartridge resolves, the host cannot open: it asks the
//! cartridge. The family's fabric definition names the cap that opens it
//! (`metadata.opened_by`); the host runs that cap as a one-step segment fed
//! the live reference, and takes each item of its output as an item of the
//! feed while the map runs. The request is an ordinary one, fed a live
//! reference, so the executor records it as feed-bearing through the
//! runtime's flow observer: a stop is a CloseStream to it, the cartridge's
//! feed ends, the cap's output ends, and the host's feed drains — exactly the
//! stop of a cartridge-resolved feed anywhere else in a machine. The host
//! side is bridged like a device ([`bridge_feed`]), so the selector's ring,
//! overrun policy and stop conditions hold on this side too.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use crate::bifaci::cartridge_runtime::{try_decode_sequence_item, StreamMeta};
use crate::bifaci::live_feed::{bridge_feed, LiveFeedItem, LiveFeedSelector, LiveFeedSink, OpenedFeed};
use crate::machine::StepPolicy;
use crate::orchestrator::execute_plan::{EngineRuntime, WriterResult};
use crate::orchestrator::executor::{run_dag_on_context, ExecutionContext, RunCancel};
use crate::orchestrator::stream_io::{ActivityBound, IncrementalWriter, StreamIoError};
use crate::orchestrator::types::{ResolvedGraph, ResolvedStep, StepInput, StepSource};
use crate::planner::StepToken;
use crate::{Cap, ExecutionError};

/// The node the live reference is given at.
const SOURCE: &str = "live_source";
/// The node the opening cap's output — the feed's items — is taken at.
const FEED: &str = "live_feed";

/// Open a live reference of a cartridge's family by asking the cartridge:
/// run `opener` (the family's `metadata.opened_by` cap) fed the reference, and
/// deliver its output items as the feed. `cancel` is the run's: a failed run
/// cancels the request with it.
pub(crate) fn open_through_cartridge(
    runtime: Arc<dyn EngineRuntime>,
    reference_urn: &str,
    selector_bytes: Vec<u8>,
    opener: Cap,
    cancel: RunCancel,
) -> Result<OpenedFeed, ExecutionError> {
    let selector = LiveFeedSelector::parse(&selector_bytes).map_err(|e| {
        ExecutionError::HostError(format!("live source '{reference_urn}': {e}"))
    })?;
    let reference_urn = reference_urn.to_string();
    bridge_feed(selector, Arc::new(std::sync::atomic::AtomicU64::new(0)), move |_selector, sink| {
        let graph = opening_graph(&reference_urn, &opener);
        tokio::spawn(async move {
            let failure = sink.clone();
            if let Err(e) = run_opening(runtime, graph, reference_urn.clone(), selector_bytes, sink, cancel).await {
                // The cartridge's own error stays what it declared.
                use crate::bifaci::cartridge_runtime::RuntimeError;
                failure.fail_with(match e.failure_code() {
                    Some(code) => RuntimeError::Classified {
                        code: code.to_string(),
                        class: e.attribution_class(),
                        message: e.failure_reason(),
                        arg_urn: None,
                        hint: e.failure_hint().map(str::to_string),
                    },
                    None => RuntimeError::Handler(format!(
                        "the cartridge that opens '{reference_urn}' failed while feeding the map: {e}"
                    )),
                });
            }
        });
        Ok(None)
    })
    .map_err(|e| ExecutionError::HostError(e.to_string()))
}

/// The one-step graph: the live reference into the opening cap's main input,
/// its main output taken as the feed.
fn opening_graph(reference_urn: &str, opener: &Cap) -> ResolvedGraph {
    let out_media = opener.urn.out_spec().to_string();
    ResolvedGraph {
        nodes: HashMap::from([
            (SOURCE.to_string(), reference_urn.to_string()),
            (FEED.to_string(), out_media.clone()),
        ]),
        steps: vec![ResolvedStep {
            token_id: StepToken::mint(),
            node: FEED.to_string(),
            cap_urn: opener.urn.to_string(),
            cap: opener.clone(),
            inputs: vec![StepInput {
                stream_urn: opener.urn.in_spec().to_string(),
                source: StepSource::Node(SOURCE.to_string()),
            }],
            outputs: Vec::new(),
            out_media,
            policy: StepPolicy::default(),
        }],
        graph_name: Some(format!("open {reference_urn}")),
    }
}

async fn run_opening(
    runtime: Arc<dyn EngineRuntime>,
    graph: ResolvedGraph,
    reference_urn: String,
    selector_bytes: Vec<u8>,
    sink: LiveFeedSink,
    cancel: RunCancel,
) -> Result<(), ExecutionError> {
    let activity = ActivityBound {
        timeout_secs: runtime.activity_timeout_secs(&graph).await?,
        downloads: runtime.run_downloads(),
    };
    let switch = runtime.segment_switch(&graph).await?;
    let mut ctx = ExecutionContext::from_switch(switch).await?;
    // What the opening cap is sent is the live reference itself.
    let reference = crate::MediaUrn::from_string(&reference_urn).map_err(|e| {
        ExecutionError::HostError(format!("live source '{reference_urn}' is no media URN: {e}"))
    })?;
    ctx.set_node_is_sequence(SOURCE.to_string(), false);
    ctx.set_node_label(SOURCE.to_string(), reference);
    ctx.set_node_live_reference(SOURCE.to_string(), reference_urn);
    ctx.set_node_data(SOURCE.to_string(), selector_bytes);

    let cap_urn = graph.steps[0].cap_urn.clone();
    let slot = Arc::new(Mutex::new(Some(sink)));
    let factory = move |_node: &str, _body: Option<crate::orchestrator::execute_plan::ForEachBodyCoordinate>| {
        let sink = slot
            .lock()
            .expect("the feed's sink slot")
            .take()
            .expect("the opening segment persists one sink, so one writer is made");
        Box::new(FeedWriter::new(sink, cap_urn.clone())) as Box<dyn IncrementalWriter>
    };
    run_dag_on_context(
        &mut ctx,
        &graph,
        &HashMap::new(),
        None,
        None,
        None,
        None,
        None,
        Some(&factory),
        None,
        &HashSet::from([FEED.to_string()]),
        &activity,
        runtime.flow_observer(),
        None,
        None,
        Some(&cancel),
    )
    .await
    .map(|_| ())
}

/// Takes the opening cap's output and pushes each item into the host's feed.
/// An item is raw bytes, as a device's items are, carrying the feed's own
/// `pts_us` and `capture_ts_us` on its first fragment: an opening cap passes
/// its feed's items on as they came.
struct FeedWriter {
    sink: LiveFeedSink,
    cap_urn: String,
    buf: Vec<u8>,
    item_meta: Option<StreamMeta>,
}

impl FeedWriter {
    fn new(sink: LiveFeedSink, cap_urn: String) -> Self {
        Self { sink, cap_urn, buf: Vec::new(), item_meta: None }
    }

    fn contract(&self, what: String) -> StreamIoError {
        StreamIoError::Protocol(format!("cap '{}' opening a live feed {what}", self.cap_urn))
    }

    fn timestamp(&self, meta: &StreamMeta, key: &str) -> Result<u64, StreamIoError> {
        match meta.get(key) {
            Some(ciborium::Value::Integer(value)) => u64::try_from(*value)
                .map_err(|_| self.contract(format!("gave an item whose '{key}' is negative"))),
            _ => Err(self.contract(format!("gave an item without its feed's '{key}'"))),
        }
    }
}

#[async_trait]
impl IncrementalWriter for FeedWriter {
    async fn on_stream_start(
        &mut self,
        is_sequence: Option<bool>,
        _media_urn: &str,
        _meta: Option<StreamMeta>,
        _stream_id: Option<String>,
    ) -> Result<(), StreamIoError> {
        if is_sequence != Some(true) {
            return Err(self.contract("gives no sequence: a feed is a sequence of items".to_string()));
        }
        Ok(())
    }

    async fn on_chunk_payload(&mut self, payload: &[u8], meta: Option<StreamMeta>) -> Result<(), StreamIoError> {
        if meta.is_some() {
            self.item_meta = meta;
        }
        self.buf.extend_from_slice(payload);
        while let Some((value, consumed)) =
            try_decode_sequence_item(&self.buf).map_err(|e| self.contract(format!("gave bytes that are no CBOR item: {e}")))?
        {
            self.buf.drain(..consumed);
            let meta = self
                .item_meta
                .take()
                .ok_or_else(|| self.contract("gave an item without its feed's metadata".to_string()))?;
            let (pts_us, capture_ts_us) = (self.timestamp(&meta, "pts_us")?, self.timestamp(&meta, "capture_ts_us")?);
            let ciborium::Value::Bytes(payload) = value else {
                return Err(self.contract(format!("gave a non-bytes item ({value:?}): a feed's items are raw bytes")));
            };
            // A closed feed (stopped, or its stop condition reached) takes no
            // more: the rest of the output drains as the request ends.
            self.sink.push(LiveFeedItem { payload, pts_us, capture_ts_us });
        }
        Ok(())
    }

    async fn on_stream_end(&mut self) -> Result<(), StreamIoError> {
        if !self.buf.is_empty() {
            return Err(self.contract(format!("ended inside an item ({} bytes of it)", self.buf.len())));
        }
        self.sink.finish();
        Ok(())
    }

    fn finish(self: Box<Self>) -> WriterResult {
        WriterResult {
            is_sequence: true,
            media_urn: String::new(),
            saved_paths: Vec::new(),
            total_bytes: 0,
            stream_meta: None,
            item_metas: Vec::new(),
            body_coordinate: None,
        }
    }

    fn abort(self: Box<Self>) {
        self.sink.fail(format!("cap '{}' opening a live feed did not end in success", self.cap_urn));
    }
}

/// The code, class and words of a feed that failed while the host read it: the
/// failure's own when its capture declared one, else the host's, naming the
/// feed.
pub(crate) fn feed_failure(
    reference_urn: &str,
    error: crate::bifaci::cartridge_runtime::StreamError,
) -> (Option<String>, crate::failure::AttributionClass, String) {
    match error {
        crate::bifaci::cartridge_runtime::StreamError::RemoteError { code, class, message, .. } => {
            (Some(code), class, message)
        }
        other => (
            None,
            crate::failure::AttributionClass::Internal,
            format!("live source '{reference_urn}' failed while it was read: {other}"),
        ),
    }
}

// ---------------------------------------------------------------------------
// Device feeds the host opens for a run (13.2 §Live feeds)
// ---------------------------------------------------------------------------

/// What a run's live input reports when its feed ends: the feed's tally.
pub(crate) type FeedEndFn = Box<dyn FnOnce(crate::bifaci::live_feed::LiveFeedTally) + Send>;

/// Says how a host-opened feed ended, once: when its reader lets it go — the
/// feed ended, or its reader stopped reading it — or, when it was never read,
/// when the run lets it go.
#[derive(Clone)]
pub(crate) struct FeedEnd {
    handle: crate::bifaci::live_feed::LiveFeedHandle,
    report: Arc<Mutex<Option<FeedEndFn>>>,
    /// Stopped before any reader took it: nothing it captured reached one.
    unread: Arc<std::sync::atomic::AtomicBool>,
}

impl FeedEnd {
    fn end(&self) {
        let report = self.report.lock().expect("a feed's end report").take();
        if let Some(report) = report {
            let mut tally = self
                .handle
                .tally()
                .expect("a host-opened feed's handle is bound to its source when it is opened");
            if self.unread.load(std::sync::atomic::Ordering::SeqCst) {
                tally.items = 0;
                tally.bytes = 0;
            }
            report(tally);
        }
    }
}

/// A device feed the host opened for an input of a run (13.2 §Live feeds):
/// opened once, when the run starts, and read by one reader — a step's
/// request it is streamed to, or a map that iterates it. Cloning it shares
/// the one feed.
#[derive(Clone)]
pub struct HostFeed {
    inner: Arc<HostFeedInner>,
}

struct HostFeedInner {
    reference_urn: String,
    content_urn: crate::MediaUrn,
    feed: Mutex<Option<OpenedFeed>>,
    end: FeedEnd,
}

impl Drop for HostFeedInner {
    /// The run let the feed go: its device is released, and a feed no reader
    /// took says how it ended.
    fn drop(&mut self) {
        self.end.handle.discard();
        self.end.end();
    }
}

impl std::fmt::Debug for HostFeed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostFeed")
            .field("reference_urn", &self.inner.reference_urn)
            .field("content_urn", &self.inner.content_urn.to_string())
            .finish_non_exhaustive()
    }
}

/// Says how a taken feed ended, when its reader lets it go: the feed ended,
/// or the reader stopped reading it — which also releases the device.
pub struct FeedEndGuard(FeedEnd);

impl Drop for FeedEndGuard {
    fn drop(&mut self) {
        self.0.handle.discard();
        self.0.end();
    }
}

/// A host-opened feed, taken by its one reader: the feed, and the guard that
/// says how it ended when the reader lets it go. Dropping the reader drops
/// both, the feed first.
pub struct HostFeedReader {
    pub feed: OpenedFeed,
    pub end: FeedEndGuard,
}

impl HostFeedReader {
    /// The feed's items, in order; `None` once the feed has ended.
    pub async fn recv(
        &mut self,
    ) -> Option<Result<(ciborium::Value, Option<StreamMeta>), crate::bifaci::cartridge_runtime::StreamError>> {
        self.feed.rx.recv().await
    }
}

impl HostFeed {
    /// Open the device feed `reference_urn` names, with `selector_bytes`. The
    /// feed's handle is bound to its source (the reference and the device its
    /// stream meta names), and `ended` is told the feed's tally once, when the
    /// feed ends. Opening fails hard, naming the reference and the device.
    pub(crate) fn open(
        reference_urn: &str,
        selector_bytes: &[u8],
        ended: FeedEndFn,
    ) -> Result<Self, ExecutionError> {
        let reference = crate::MediaUrn::from_string(reference_urn).map_err(|e| {
            ExecutionError::HostError(format!("live source '{reference_urn}' is no media URN: {e}"))
        })?;
        let content = crate::capture::content_urn_for(&reference).ok_or_else(|| {
            ExecutionError::HostError(format!("live source '{reference_urn}' is no device family"))
        })?;
        let content_urn = crate::MediaUrn::from_string(content)
            .expect("BUG: a device family's content constant is an invalid media URN");
        let selector = LiveFeedSelector::parse(selector_bytes).map_err(|e| {
            ExecutionError::HostError(format!("live source '{reference_urn}': {e}"))
        })?;
        let device = selector.device.clone();
        let mut opened = crate::capture::open(reference_urn, selector, Arc::new(std::sync::atomic::AtomicU64::new(0)))
            .map_err(|e| {
                use crate::bifaci::cartridge_runtime::RuntimeError;
                let (code, class, reason) = match e {
                    RuntimeError::Classified { code, class, message, .. } => (Some(code), class, message),
                    other => (None, crate::failure::AttributionClass::Internal, other.to_string()),
                };
                ExecutionError::LiveInputFailed {
                    code,
                    class,
                    details: format!(
                        "the host could not open live source '{reference_urn}'{}: {reason}",
                        match &device {
                            Some(device) => format!(" on device '{device}'"),
                            None => " on its default device".to_string(),
                        }
                    ),
                }
            })?;
        opened.handle = opened.handle.clone().of_source(reference_urn, opened.stream_meta.as_ref());
        opened.handle.read_by_steps();
        let end = FeedEnd {
            handle: opened.handle.clone(),
            report: Arc::new(Mutex::new(Some(ended))),
            unread: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        };
        Ok(Self {
            inner: Arc::new(HostFeedInner {
                reference_urn: reference_urn.to_string(),
                content_urn,
                feed: Mutex::new(Some(opened)),
                end,
            }),
        })
    }

    /// The reference the feed was opened for.
    pub fn reference_urn(&self) -> &str {
        &self.inner.reference_urn
    }

    /// What the feed's items are: its device family's content.
    pub fn content_urn(&self) -> &crate::MediaUrn {
        &self.inner.content_urn
    }

    /// The feed's tap: closing it ends the feed at once.
    pub fn handle(&self) -> &crate::bifaci::live_feed::LiveFeedHandle {
        &self.inner.end.handle
    }

    /// Stop the feed before any reader takes it — a stop that came while the
    /// run was starting: its tap closes, and what it captured meanwhile is
    /// let go, so its reader is given an ended feed with no item. A feed a
    /// reader already took is stopped by closing its tap, as any stop does.
    pub(crate) fn stop_unread(&self) {
        self.inner.end.handle.discard();
        let mut slot = self.inner.feed.lock().expect("a host feed's slot");
        if let Some(feed) = slot.as_mut() {
            let (_, ended) = tokio::sync::mpsc::channel(1);
            feed.rx = ended;
            self.inner.end.unread.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// Take the feed for its one reader, `reader` naming it. A feed already
    /// taken is an error naming both: its items were given to the other.
    pub fn take(&self, reader: &str) -> Result<HostFeedReader, ExecutionError> {
        let feed = self.inner.feed.lock().expect("a host feed's slot").take().ok_or_else(|| {
            ExecutionError::HostError(format!(
                "live source '{}' is read by {reader}, and its feed was already read: a device \
                 feed is opened once, and its items are given once",
                self.inner.reference_urn
            ))
        })?;
        Ok(HostFeedReader { feed, end: FeedEndGuard(self.inner.end.clone()) })
    }
}

/// How a cap is given a host-opened feed (13.2 §Live feeds): the stream it is
/// sent, labelled with what its items are, and whether it reads them as they
/// come.
#[derive(Debug, Clone)]
pub struct FeedInput {
    pub feed: HostFeed,
    /// The label of the stream: the stdin content of the cap's arg declaring
    /// the reference, else the feed's content, which the cap's main input
    /// takes.
    pub stream_urn: String,
    /// The arg declares `streaming`: it is fed the items live, as one
    /// unbounded stream. Otherwise it is given them whole, as one bounded
    /// sequence, once the feed ends.
    pub live: bool,
    /// Where the items are kept as they are sent, for the run's other readers
    /// of the same feed.
    pub keep: Option<std::path::PathBuf>,
}

impl FeedInput {
    /// How `cap` takes the feed `feed`, by the rules a cartridge resolved a
    /// live reference by: an arg whose URN is equivalent to the reference,
    /// piped from stdin, is given the feed labelled with that stdin content;
    /// else the cap's main input, which the feed's content must satisfy. The
    /// arg is a sequence (a feed is a sequence of items). Each refusal names
    /// the cap, the reference and the rule.
    pub fn for_cap(cap: &Cap, feed: &HostFeed) -> Result<Self, ExecutionError> {
        let reference_urn = feed.reference_urn();
        let reference = crate::MediaUrn::from_string(reference_urn).map_err(|e| {
            ExecutionError::HostError(format!("live source '{reference_urn}' is no media URN: {e}"))
        })?;
        let (stream_urn, arg) = feed_arg(cap, &reference, feed.content_urn())?;
        Ok(Self { feed: feed.clone(), stream_urn, live: arg.streaming, keep: None })
    }
}

/// The arg of `cap` a feed of `reference` delivering `content` is given at,
/// and the label of what it is given (see [`FeedInput::for_cap`]).
pub(crate) fn feed_arg<'a>(
    cap: &'a Cap,
    reference: &crate::MediaUrn,
    content: &crate::MediaUrn,
) -> Result<(String, &'a crate::cap::definition::CapArg), ExecutionError> {
    use crate::cap::definition::ArgSource;
    let refused = |rule: String| ExecutionError::HostError(format!("cap '{}': {rule}", cap.urn));
    let explicit = cap.args.iter().find(|arg| {
        crate::MediaUrn::from_string(&arg.media_urn)
            .map(|urn| urn.is_equivalent(reference))
            .unwrap_or(false)
    });
    let (stream_urn, arg) = match explicit {
        Some(arg) => {
            let stdin = arg
                .sources
                .iter()
                .find_map(|source| match source {
                    ArgSource::Stdin { stdin } => Some(stdin.clone()),
                    _ => None,
                })
                .ok_or_else(|| {
                    refused(format!(
                        "its live-feed arg '{}' declares no stdin source — a live reference must \
                         resolve to piped content (13.2 §Reference Media)",
                        arg.media_urn
                    ))
                })?;
            (stdin, arg)
        }
        None => {
            let in_spec = cap.urn.in_media_urn().map_err(|e| {
                refused(format!("its in= is not a media URN: {e}"))
            })?;
            let main = cap.args.iter().find(|arg| arg.is_main_input(&in_spec)).ok_or_else(|| {
                refused(format!(
                    "it declares no arg matching live source '{reference}' and no stdin-sourced main \
                     input to give it to"
                ))
            })?;
            let main_urn = crate::MediaUrn::from_string(&main.media_urn).map_err(|e| {
                refused(format!("its main input '{}' is not a media URN: {e}", main.media_urn))
            })?;
            // What a feed delivers is what its items are: a complete thing,
            // read with `satisfies`.
            if !content.satisfies(&main_urn) {
                return Err(refused(format!(
                    "live source '{reference}' delivers '{content}', which does not fit its main \
                     input '{}' — this machine cannot consume that device",
                    main.media_urn
                )));
            }
            (content.to_string(), main)
        }
    };
    if !arg.is_sequence {
        return Err(refused(format!(
            "its live-feed arg '{}' must declare is_sequence=true — a live feed is an unbounded \
             SEQUENCE of items",
            arg.media_urn
        )));
    }
    Ok((stream_urn, arg))
}

#[cfg(test)]
mod tests {
    use super::*;

    // TEST7477: a feed that fails while it is read ends the run with the
    // failure its capture declared — a device taken away is the input's, with
    // its own code and words — and never as the host's own error. One that
    // declares nothing is the host's, naming the feed.
    #[tokio::test]
    async fn test7477_a_feed_that_fails_keeps_what_its_capture_declared() {
        use crate::bifaci::cartridge_runtime::RuntimeError;
        use crate::failure::AttributionClass;
        let failing = |error: fn(&LiveFeedSink)| {
            bridge_feed(LiveFeedSelector::default(), Arc::default(), move |_, sink| {
                error(&sink);
                Ok(None)
            })
            .expect("the feed opens")
        };
        let mut gone = failing(|sink| {
            sink.fail_with(RuntimeError::Classified {
                code: "LIVE_DEVICE_UNAVAILABLE".to_string(),
                class: AttributionClass::Input,
                message: "the microphone stopped giving anything".to_string(),
                arg_urn: None,
                hint: None,
            })
        });
        let error = gone.rx.recv().await.expect("the failure is delivered").unwrap_err();
        assert_eq!(
            feed_failure("media:live;x", error),
            (
                Some("LIVE_DEVICE_UNAVAILABLE".to_string()),
                AttributionClass::Input,
                "the microphone stopped giving anything".to_string()
            )
        );

        let mut broke = failing(|sink| sink.fail("the resampler broke".to_string()));
        let error = broke.rx.recv().await.expect("the failure is delivered").unwrap_err();
        let (code, class, said) = feed_failure("media:live;x", error);
        assert_eq!((code, class), (None, AttributionClass::Internal));
        assert!(said.contains("media:live;x") && said.contains("the resampler broke"), "{said}");
    }

    // TEST24722: a device the host cannot open for a run is the input's
    // failure, with its own code: only a person can put it right, so nothing
    // that reads the class tries it again. The error names the reference, the
    // device and the system's reason.
    #[cfg(all(feature = "capture", any(target_os = "linux", target_os = "macos")))]
    #[test]
    fn test24722_a_device_that_cannot_be_opened_is_the_inputs_failure() {
        let error = HostFeed::open(
            crate::capture::MICROPHONE_REFERENCE,
            br#"{"device":"no-such-microphone"}"#,
            Box::new(|_| panic!("a feed that never opened has no end")),
        )
        .expect_err("a microphone no device has must not open");
        assert_eq!(error.attribution_class(), crate::failure::AttributionClass::Input, "{error}");
        assert_eq!(error.failure_code(), Some(crate::EngineCode::LiveDeviceUnavailable.as_str()));
        let said = error.failure_reason();
        assert!(said.contains(crate::capture::MICROPHONE_REFERENCE) && said.contains("no-such-microphone"), "{said}");
    }
}
