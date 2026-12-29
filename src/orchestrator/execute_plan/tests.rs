//! Tests of the plan executor against a runtime that runs no cartridge.
//!
//! Plans are built from machine notation by the real resolver and plan
//! builder, so what is tested is the path a machine takes: notation → plan →
//! `execute_plan`. Only the last hop — running one pipelined chain of steps on
//! cartridges — is scripted ([`Scripted`]): each cap is a closure from what a
//! step was sent to what it emits, how long it takes, and whether it fails.

use super::*;
use crate::orchestrator::run_control::{RunAct, RunAsk, RunOutcome};
use crate::cap::definition::{ArgSource, Cap, CapArg, CapOutput};
use crate::machine::{parse_machine_with_node_names_async, NodeId};
use crate::planner::{InputCardinality, MachinePlanBuilder};
use crate::urn::cap_urn::CapUrn;

// ---------------------------------------------------------------------------
// Caps
// ---------------------------------------------------------------------------

const TEXT: &str = "media:enc=utf8";
const OTHER: &str = "media:enc=utf8;other";
const HINT: &str = "media:enc=utf8;hint";
const SAID: &str = "media:enc=utf8;said";
const REST: &str = "media:enc=utf8;rest";
const REJECTED: &str = "media:enc=utf8;rejected";

/// The URN of the test cap `op`: text in, text out (its own flavour of it).
fn urn(op: &str) -> String {
    format!(r#"cap:in="{TEXT}";{op};out="{TEXT};{op}-out""#)
}

fn text_cap(op: &str) -> Cap {
    let cap_urn = CapUrn::from_string(&urn(op)).unwrap();
    let out = cap_urn.out_spec().to_string();
    let mut cap = Cap::new(cap_urn, op.to_string(), vec![op.to_string()]);
    cap.args.push(CapArg::new(
        TEXT.to_string(),
        "input",
        true,
        vec![ArgSource::Stdin {
            stdin: TEXT.to_string(),
        }],
    ));
    cap.outputs = vec![CapOutput::new(out, "output", "out".to_string())];
    cap
}

/// One more arg on `cap`: `media_urn` is its identity, and it takes any text.
fn with_arg(mut cap: Cap, name: &str, media_urn: &str, required: bool) -> Cap {
    let mut arg = CapArg::new(
        media_urn.to_string(),
        name,
        required,
        vec![ArgSource::CliFlag {
            cli_flag: format!("--{name}"),
        }],
    );
    arg.accepts = Some(TEXT.to_string());
    cap.args.push(arg);
    cap
}

fn with_output(mut cap: Cap, name: &str, media_urn: &str, optional: bool) -> Cap {
    let mut output = CapOutput::new(media_urn.to_string(), name, name.to_string());
    output.optional = optional;
    cap.outputs.push(output);
    cap
}

/// The arg of `among` that takes every item.
const ALL: &str = "media:all-of;enc=utf8";
const NOW: &str = r#"cap:in="media:void";now;out="media:enc=utf8;now-out""#;
const SAY: &str = r#"cap:in="media:void";say;out="media:enc=utf8;say-out""#;
const SINK: &str = r#"cap:in="media:enc=utf8";sink;out="media:void""#;
/// A cap that keeps what it is sent and marks it `tagged` (`effect=patch`).
const TAG: &str = r#"cap:effect=patch;in="media:enc=utf8";tag;out="media:enc=utf8;tagged""#;
/// An abstract cap over any text, and its specializations: Markdown, CSV and
/// prose text.
const DISBIND: &str = r#"cap:disbind;in="media:enc=utf8";out="media:enc=utf8;disbind-out""#;
const DISBIND_MD: &str = r#"cap:disbind;in="media:enc=utf8;ext=md";out="media:enc=utf8;disbind-out""#;
const DISBIND_CSV: &str = r#"cap:disbind;in="media:enc=utf8;ext=csv";out="media:enc=utf8;disbind-out""#;
const DISBIND_PROSE: &str = r#"cap:disbind;in="media:enc=utf8;text=prose";out="media:enc=utf8;disbind-out""#;
/// A live output that takes text, and the cap that opens it: its main input
/// streams, and its other argument is the output's reference.
const SOCKET: &str = "media:live;socket";
const SEND: &str = r#"cap:in="media:enc=utf8";send-to-socket;out="media:void""#;

/// What the synthetic device feed delivers, and caps that take it: `listen`
/// streams it, `record` reads it whole, `single` takes one value of it.
const FRAMES: &str = "media:feed-frames";
const LISTEN: &str = r#"cap:in="media:feed-frames";listen;out="media:enc=utf8;listen-out""#;
/// Streams the feed's frames on, frame by frame.
const RELAY: &str = r#"cap:in="media:feed-frames";relay;out="media:feed-frames;relayed""#;
const RECORD: &str = r#"cap:in="media:feed-frames";record;out="media:enc=utf8;record-out""#;
const SINGLE: &str = r#"cap:in="media:feed-frames";single;out="media:enc=utf8;single-out""#;

/// A cap of `urn` named `op` that takes the feed's frames at its main input:
/// a sequence when `sequence`, streamed when `streaming`.
fn frames_cap(urn: &str, op: &str, sequence: bool, streaming: bool) -> Cap {
    let mut cap = stdin_cap(urn, op);
    cap.args[0].is_sequence = sequence;
    cap.args[0].streaming = streaming;
    cap
}

/// A cap of `urn` named `op`, taking its input on stdin.
fn stdin_cap(urn: &str, op: &str) -> Cap {
    let cap_urn = CapUrn::from_string(urn).unwrap();
    let (input, out) = (cap_urn.in_spec().to_string(), cap_urn.out_spec().to_string());
    let mut cap = Cap::new(cap_urn, op.to_string(), vec![op.to_string()]);
    cap.args.push(CapArg::new(input.clone(), "input", true, vec![ArgSource::Stdin { stdin: input }]));
    cap.outputs = vec![CapOutput::new(out, "output", "out".to_string())];
    cap
}

fn registry() -> Arc<FabricRegistry> {
    let mut split = text_cap("split");
    split.outputs[0].is_sequence = true;
    let mut join = text_cap("join");
    join.args[0].is_sequence = true;
    let mut route = with_output(text_cap("route"), "rejected", REJECTED, true);
    route.outputs[0].optional = true;

    let void_cap = |urn: &str, op: &str| {
        let cap_urn = CapUrn::from_string(urn).unwrap();
        let out = cap_urn.out_spec().to_string();
        let mut cap = Cap::new(cap_urn, op.to_string(), vec![op.to_string()]);
        cap.outputs = vec![CapOutput::new(out, "output", "out".to_string())];
        cap
    };
    let mut say = void_cap(SAY, "say");
    say.args.push(CapArg::new(
        SAID.to_string(),
        "text",
        true,
        vec![ArgSource::CliFlag {
            cli_flag: "--text".to_string(),
        }],
    ));
    let mut sink = Cap::new(
        CapUrn::from_string(SINK).unwrap(),
        "sink".to_string(),
        vec!["sink".to_string()],
    );
    sink.args.push(CapArg::new(
        TEXT.to_string(),
        "input",
        true,
        vec![ArgSource::Stdin {
            stdin: TEXT.to_string(),
        }],
    ));

    let mut send = Cap::new(
        CapUrn::from_string(SEND).unwrap(),
        "send".to_string(),
        vec!["send-to-socket".to_string()],
    );
    send.args.push(
        CapArg::new(TEXT.to_string(), "input", true, vec![ArgSource::Stdin { stdin: TEXT.to_string() }])
            .streaming(true),
    );
    send.args.push(CapArg::new(
        SOCKET.to_string(),
        "socket",
        true,
        vec![ArgSource::CliFlag {
            cli_flag: "--socket".to_string(),
        }],
    ));
    send.args[0].is_sequence = true;

    let registry = FabricRegistry::new_for_test();
    registry.add_caps_to_cache(vec![
        send,
        text_cap("upper"),
        text_cap("exclaim"),
        text_cap("slow"),
        text_cap("slower"),
        text_cap("boom"),
        text_cap("flaky"),
        split,
        join,
        route,
        with_arg(text_cap("pair"), "other", OTHER, true),
        {
            let mut among = with_arg(text_cap("among"), "all", ALL, true);
            among.args[1].is_sequence = true;
            among
        },
        with_arg(text_cap("label"), "hint", HINT, false),
        with_output(text_cap("headrest"), "rest", REST, false),
        void_cap(NOW, "now"),
        say,
        sink,
        {
            let mut disbind = stdin_cap(DISBIND, "disbind");
            disbind.set_abstract(true);
            disbind
        },
        stdin_cap(DISBIND_MD, "disbind-md"),
        stdin_cap(DISBIND_CSV, "disbind-csv"),
        stdin_cap(DISBIND_PROSE, "disbind-prose"),
        stdin_cap(TAG, "tag"),
        frames_cap(LISTEN, "listen", true, true),
        frames_cap(RECORD, "record", true, false),
        frames_cap(SINGLE, "single", false, false),
    ]).expect("the registry cache holds the test caps");
    // A constant is held to its arg's media definition.
    registry.insert_cached_media_def_for_test(crate::fabric::registry::StoredMediaDef {
        dims: Vec::new(),
        version: 0,
        urn: SAID.to_string(),
        media_type: "text/plain".to_string(),
        title: "said".to_string(),
        profile_uri: None,
        schema: None,
        description: None,
        documentation: None,
        validation: None,
        metadata: None,
        extensions: Vec::new(),
    }).expect("the registry cache holds the test media def");
    registry.insert_cached_media_def_for_test(crate::fabric::registry::StoredMediaDef {
        urn: SOCKET.to_string(),
        version: 1,
        media_type: "application/x-live-feed-reference".to_string(),
        title: "Socket".to_string(),
        metadata: Some(serde_json::json!({ "direction": "out", "content": TEXT, "opened_by": SEND })),
        ..Default::default()
    }).expect("the registry cache holds the live output");
    Arc::new(registry)
}

/// The headers that give every test cap its op as an alias.
fn headers() -> String {
    let mut headers = String::new();
    for op in [
        "upper", "exclaim", "slow", "slower", "boom", "flaky", "split", "join", "route", "pair",
        "among", "label", "headrest",
    ] {
        headers.push_str(&format!("[{op} {}]", urn(op)));
    }
    headers.push_str(&format!("[now {NOW}][say {SAY}][sink {SINK}][disbind {DISBIND}][tag {TAG}]"));
    headers.push_str(&format!("[listen {LISTEN}][record {RECORD}][single {SINGLE}]"));
    headers
}

// ---------------------------------------------------------------------------
// The scripted runtime
// ---------------------------------------------------------------------------

/// One run of one step, as the script sees it.
#[derive(Debug, Clone)]
struct Call {
    op: String,
    /// Per input stream, in the order sent: its URN, its items, whether it
    /// was sent as a sequence.
    inputs: Vec<(String, Vec<Vec<u8>>, bool)>,
    /// The argument values the step was dispatched with.
    args: Vec<(String, Vec<u8>)>,
    body: Option<ForEachBodyCoordinate>,
    /// How many times this step has run before, in this run of its body.
    attempt: usize,
}

impl Call {
    /// The main input's one value, as text.
    fn main(&self) -> String {
        let (_, items, _) = self
            .inputs
            .iter()
            .find(|(stream, _, _)| same_media(stream, TEXT))
            .unwrap_or_else(|| panic!("step '{}' was sent no main input: {:?}", self.op, self.inputs));
        assert_eq!(items.len(), 1, "step '{}' main input: {items:?}", self.op);
        String::from_utf8(items[0].clone()).unwrap()
    }

    /// The items of the stream delivered under `urn`, as text; `None` when
    /// no such stream was sent.
    fn stream(&self, urn: &str) -> Option<Vec<String>> {
        self.inputs
            .iter()
            .find(|(stream, _, _)| same_media(stream, urn))
            .map(|(_, items, _)| items.iter().map(|i| String::from_utf8(i.clone()).unwrap()).collect())
    }
}

fn same_media(a: &str, b: &str) -> bool {
    crate::MediaUrn::from_string(a)
        .unwrap()
        .is_equivalent(&crate::MediaUrn::from_string(b).unwrap())
}

enum Emit {
    Value(String),
    Sequence(Vec<String>),
    /// An optional output that does not fire.
    Absent,
    /// An unbounded stream that ended: its items are in a spool file.
    Spooled(std::path::PathBuf),
}

/// What a scripted step does: after `after`, emit on each named output (`""`
/// is the main one), or fail.
struct Reply {
    after: Duration,
    result: Result<Vec<(&'static str, Emit)>, ExecutionError>,
}

fn value(text: impl Into<String>) -> Reply {
    Reply {
        after: Duration::ZERO,
        result: Ok(vec![("", Emit::Value(text.into()))]),
    }
}

fn after(after: Duration, mut reply: Reply) -> Reply {
    reply.after = after;
    reply
}

fn failure(class: AttributionClass, code: &str, message: &str) -> Reply {
    Reply {
        after: Duration::ZERO,
        result: Err(ExecutionError::CartridgeExecutionFailed {
            cap_urn: "cap:scripted".to_string(),
            code: Some(code.to_string()),
            class,
            details: message.to_string(),
            arg_urn: None,
            hint: None,
        }),
    }
}

type Behaviour = Arc<dyn Fn(&Call) -> Reply + Send + Sync>;

struct Scripted {
    registry: Arc<FabricRegistry>,
    behaviours: Mutex<HashMap<String, Behaviour>>,
    policy: MapFailurePolicy,
    /// Whether terminals are "persisted": returned as writer results.
    persist: bool,
    transient_root: Option<std::path::PathBuf>,
    /// Every run of every step, in the order they began.
    calls: Mutex<Vec<Call>>,
    /// The steps of each segment handed over, in order.
    segments: Mutex<Vec<Vec<String>>>,
    /// What each segment's head was given: `(node, kind)`.
    given: Mutex<Vec<(String, String)>>,
    /// The labels each segment was given, with the run of its map.
    labels: Mutex<Vec<(Option<usize>, HashMap<String, crate::MediaUrn>)>>,
    /// The ops whose run was cut short by the run's failure signal.
    cancelled: Mutex<Vec<String>>,
    /// How many times each step has run, per run of its body.
    attempts: Mutex<HashMap<(String, Option<Vec<MapRun>>), usize>>,
    taps: std::sync::atomic::AtomicUsize,
    /// Each host feed a segment was streamed: `(node, stream label, live)`.
    feeds: Mutex<Vec<(String, String, bool)>>,
}

impl Scripted {
    fn new() -> Arc<Self> {
        Self::with(MapFailurePolicy::Fail, false, None)
    }

    fn with(
        policy: MapFailurePolicy,
        persist: bool,
        transient_root: Option<std::path::PathBuf>,
    ) -> Arc<Self> {
        let runtime = Arc::new(Self {
            registry: registry(),
            behaviours: Mutex::new(HashMap::new()),
            policy,
            persist,
            transient_root,
            calls: Mutex::new(Vec::new()),
            segments: Mutex::new(Vec::new()),
            given: Mutex::new(Vec::new()),
            labels: Mutex::new(Vec::new()),
            cancelled: Mutex::new(Vec::new()),
            attempts: Mutex::new(HashMap::new()),
            taps: std::sync::atomic::AtomicUsize::new(0),
            feeds: Mutex::new(Vec::new()),
        });
        // The feed caps say what they were given: each item as `<first byte>x<length>`.
        let frames = |call: &Call| {
            let (_, items, _) = &call.inputs[0];
            value(items.iter().map(|item| format!("{}x{}", item[0], item.len())).collect::<Vec<_>>().join("+"))
        };
        runtime.on("listen", frames);
        runtime.on("record", frames);
        runtime.on("single", frames);
        runtime.on("upper", |call| value(call.main().to_uppercase()));
        runtime.on("exclaim", |call| value(format!("{}!", call.main())));
        runtime.on("slow", |call| after(Duration::from_secs(10), value(format!("{}~", call.main()))));
        runtime.on("slower", |call| after(Duration::from_secs(100), value(format!("{}~~", call.main()))));
        runtime.on("boom", |_| after(Duration::from_secs(1), failure(AttributionClass::Input, "E_BOOM", "boom")));
        runtime.on("flaky", |call| value(call.main()));
        runtime.on("split", |call| Reply {
            after: Duration::ZERO,
            result: Ok(vec![(
                "",
                Emit::Sequence(call.main().split(' ').filter(|w| !w.is_empty()).map(str::to_string).collect()),
            )]),
        });
        runtime.on("join", |call| value(call.stream(TEXT).expect("join is sent its sequence").join("+")));
        runtime.on("pair", |call| {
            let other = call.stream(OTHER).expect("pair is sent `other`");
            assert_eq!(other.len(), 1, "`other` takes one value");
            value(format!("{}|{}", call.main(), other[0]))
        });
        runtime.on("among", |call| {
            let all = call.stream(ALL).expect("among is sent `all`");
            value(format!("{} of {}", call.main(), all.join("+")))
        });
        runtime.on("label", |call| {
            let hint = call.stream(HINT).map(|h| h.join(","));
            value(format!("{}#{}", call.main(), hint.unwrap_or_else(|| "none".to_string())))
        });
        runtime.on("route", |call| {
            let text = call.main();
            let rejected = text.starts_with('x');
            Reply {
                after: Duration::ZERO,
                result: Ok(if rejected {
                    vec![("", Emit::Absent), ("rejected", Emit::Value(text))]
                } else {
                    vec![("", Emit::Value(text)), ("rejected", Emit::Absent)]
                }),
            }
        });
        runtime.on("headrest", |call| {
            let text = call.main();
            let (head, rest) = text.split_once(' ').unwrap_or((text.as_str(), ""));
            Reply {
                after: Duration::ZERO,
                result: Ok(vec![
                    ("", Emit::Value(head.to_string())),
                    ("rest", Emit::Value(rest.to_string())),
                ]),
            }
        });
        runtime.on("now", |_| value("T"));
        runtime.on("tag", |call| value(format!("#{}", call.main())));
        runtime.on("say", |call| {
            let said = call
                .args
                .iter()
                .find(|(urn, _)| same_media(urn, SAID))
                .map(|(_, bytes)| String::from_utf8(bytes.clone()).unwrap());
            value(said.unwrap_or_else(|| "(nothing)".to_string()))
        });
        runtime.on("sink", |_| Reply {
            after: Duration::ZERO,
            result: Ok(Vec::new()),
        });
        runtime
    }

    fn on(&self, op: &str, behaviour: impl Fn(&Call) -> Reply + Send + Sync + 'static) {
        self.behaviours
            .lock()
            .unwrap()
            .insert(op.to_string(), Arc::new(behaviour));
    }

    /// Every run of `op`, in the order they began.
    fn runs_of(&self, op: &str) -> Vec<Call> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|call| call.op == op)
            .cloned()
            .collect()
    }

    /// The segment each step of `ops` was handed over in, as ops.
    fn segment_ops(&self) -> Vec<Vec<String>> {
        self.segments.lock().unwrap().clone()
    }
}

/// The op of a test cap: its title.
fn op_of(step: &ResolvedStep) -> String {
    step.cap.title.clone()
}

#[async_trait]
impl EngineRuntime for Scripted {
    async fn segment_switch(
        &self,
        _graph: &ResolvedGraph,
    ) -> Result<Arc<crate::bifaci::relay_switch::RelaySwitch>, ExecutionError> {
        panic!("the scripted runtime overrides run_segment")
    }

    async fn activity_timeout_secs(&self, _graph: &ResolvedGraph) -> Result<u64, ExecutionError> {
        panic!("the scripted runtime overrides run_segment")
    }

    fn fabric_registry(&self) -> Arc<FabricRegistry> {
        self.registry.clone()
    }

    async fn map_failure_policy(&self) -> Result<MapFailurePolicy, ExecutionError> {
        Ok(self.policy)
    }

    fn transient_artifact_root(&self) -> Option<std::path::PathBuf> {
        self.transient_root.clone()
    }

    fn on_host_feed_open(&self, _handle: &crate::bifaci::live_feed::LiveFeedHandle) {
        self.taps.fetch_add(1, Ordering::SeqCst);
    }

    async fn run_segment(
        &self,
        graph: &ResolvedGraph,
        initial_inputs: HashMap<String, PlanInput>,
        initial_is_sequence: HashMap<String, bool>,
        initial_labels: HashMap<String, crate::MediaUrn>,
        cap_arguments: &HashMap<String, Vec<(String, Vec<u8>)>>,
        progress_fn: Option<&CapProgressFn>,
        _step_progress_fn: Option<&CapStepProgressFn>,
        _log_fn: Option<&PipelineLogFn>,
        _note_fn: Option<&crate::orchestrator::RunNoteFn>,
        body_coordinate: Option<ForEachBodyCoordinate>,
        _stall_tracker: Option<Arc<PipelineProgressTracker>>,
        persist_sinks: &HashSet<String>,
        cancel: &RunCancel,
    ) -> Result<SegmentOutput, ExecutionError> {
        assert_eq!(
            initial_labels.keys().collect::<HashSet<_>>(),
            initial_inputs.keys().collect::<HashSet<_>>(),
            "every input of a segment is given with its label"
        );
        self.segments
            .lock()
            .unwrap()
            .push(graph.steps.iter().map(op_of).collect());
        self.labels
            .lock()
            .unwrap()
            .push((body_coordinate.as_ref().map(|c| c.body_index), initial_labels.clone()));

        // What the segment was given, decoded to items.
        enum Value {
            Items(Vec<Vec<u8>>, bool),
            Absent,
            Spooled(std::path::PathBuf),
        }
        let mut held: HashMap<String, Value> = HashMap::new();
        // What each value is: a step's main output is what the plan types its
        // node as, except a patch's, which is what the cap gives for what it
        // was sent, as the real executor labels it.
        let mut labels: HashMap<String, crate::MediaUrn> = initial_labels.clone();
        let mut nodes: Vec<&String> = initial_inputs.keys().collect();
        nodes.sort();
        for node in nodes {
            let is_sequence = initial_is_sequence[node];
            let (kind, items) = match &initial_inputs[node] {
                PlanInput::Bytes(bytes) if is_sequence => (
                    "sequence",
                    crate::orchestrator::stream_io::decode_terminal_output(bytes, Some(true)).unwrap(),
                ),
                PlanInput::Bytes(bytes) => ("value", vec![bytes.clone()]),
                PlanInput::Items { items, .. } => ("items", items.clone()),
                PlanInput::Spool { path } => (
                    "spool",
                    crate::orchestrator::stream_io::decode_terminal_output(
                        &std::fs::read(path).expect("the spool is there to read"),
                        Some(true),
                    )
                    .unwrap(),
                ),
                PlanInput::LiveReference { reference_urn, selector } => (
                    "live",
                    vec![format!("{reference_urn} {}", String::from_utf8_lossy(selector)).into_bytes()],
                ),
                // A host feed is read as the real sender reads it: to its end,
                // kept where it is to be kept.
                PlanInput::Feed(input) => {
                    let mut reader = input.feed.take("the scripted segment")?;
                    let mut items = Vec::new();
                    while let Some(item) = reader.recv().await {
                        match item.expect("the feed delivers cleanly").0 {
                            ciborium::Value::Bytes(bytes) => items.push(bytes),
                            other => panic!("a feed's items are bytes, got {other:?}"),
                        }
                    }
                    drop(reader);
                    if let Some(path) = &input.keep {
                        std::fs::write(
                            path,
                            crate::orchestrator::cbor_util::wrap_raw_items_as_cbor_sequence(&items).unwrap(),
                        )
                        .unwrap();
                    }
                    self.feeds.lock().unwrap().push((node.clone(), input.stream_urn.clone(), input.live));
                    (if input.live { "feed-live" } else { "feed-whole" }, items)
                }
            };
            self.given.lock().unwrap().push((node.clone(), kind.to_string()));
            held.insert(node.clone(), Value::Items(items, is_sequence));
        }

        let body_path = body_coordinate.as_ref().map(|c| {
            let mut path = c.enclosing.clone();
            path.push(MapRun {
                foreach_token_id: c.foreach_token_id.clone(),
                body_index: c.body_index,
            });
            path
        });
        let total = graph.steps.len();
        for (index, step) in graph.steps.iter().enumerate() {
            let mut inputs = Vec::new();
            for input in &step.inputs {
                let read = |node: &String| match held.get(node) {
                    Some(Value::Items(items, is_sequence)) => (items.clone(), *is_sequence),
                    Some(Value::Spooled(path)) => (
                        crate::orchestrator::stream_io::decode_terminal_output(
                            &std::fs::read(path).unwrap(),
                            Some(true),
                        )
                        .unwrap(),
                        true,
                    ),
                    Some(Value::Absent) => panic!("'{}' was sent absent node '{node}'", op_of(step)),
                    None => panic!("'{}' reads '{node}', which the segment was not given", op_of(step)),
                };
                inputs.push(match &input.source {
                    StepSource::Node(node) => {
                        let (items, is_sequence) = read(node);
                        (input.stream_urn.clone(), items, is_sequence)
                    }
                    StepSource::Gather(nodes) => (
                        input.stream_urn.clone(),
                        nodes.iter().flat_map(|node| read(node).0).collect(),
                        true,
                    ),
                });
            }
            let attempt = {
                let mut attempts = self.attempts.lock().unwrap();
                let count = attempts.entry((step.node.clone(), body_path.clone())).or_insert(0);
                *count += 1;
                *count - 1
            };
            let call = Call {
                op: op_of(step),
                inputs,
                args: cap_arguments.get(&step.node).cloned().unwrap_or_default(),
                body: body_coordinate.clone(),
                attempt,
            };
            self.calls.lock().unwrap().push(call.clone());
            let behaviour = self
                .behaviours
                .lock()
                .unwrap()
                .get(&call.op)
                .cloned()
                .unwrap_or_else(|| panic!("no behaviour for '{}'", call.op));
            let reply = behaviour(&call);
            tokio::select! {
                _ = tokio::time::sleep(reply.after) => {}
                cause = cancel.raised() => {
                    self.cancelled.lock().unwrap().push(call.op.clone());
                    return Err(ExecutionError::Collateral { class: cause.class, detail: cause.detail });
                }
            }
            let emits = reply.result.map_err(|error| error.at_step(&step.token_id))?;
            if step.cap.urn.effect() == crate::urn::cap_urn::CapEffect::Patch {
                let sent = match step.inputs.as_slice() {
                    [crate::orchestrator::types::StepInput { source: StepSource::Node(node), .. }] => &labels[node],
                    other => panic!("'{}' is a patch sent one input: {other:?}", op_of(step)),
                };
                let given = step.cap.urn.apply_to_runtime_input_media(sent).expect("a patch gives for what it takes");
                labels.insert(step.node.clone(), given);
            }
            for (name, emit) in emits {
                // The main output is stored at the step's node; another at
                // the node of that output — when something takes it.
                let node = if name.is_empty() {
                    Some(step.node.clone())
                } else {
                    let declared = step
                        .cap
                        .outputs
                        .iter()
                        .find(|output| output.name == name)
                        .unwrap_or_else(|| panic!("'{}' declares no output '{name}'", call.op));
                    step.outputs
                        .iter()
                        .find(|taken| same_media(&taken.output_media_urn, &declared.media_urn))
                        .map(|taken| taken.node.clone())
                };
                let Some(node) = node else { continue };
                held.insert(
                    node,
                    match emit {
                        Emit::Value(text) => Value::Items(vec![text.into_bytes()], false),
                        Emit::Sequence(items) => {
                            Value::Items(items.into_iter().map(String::into_bytes).collect(), true)
                        }
                        Emit::Absent => Value::Absent,
                        Emit::Spooled(path) => Value::Spooled(path),
                    },
                );
            }
            if let Some(progress) = progress_fn {
                progress((index + 1) as f32 / total as f32, &step.cap_urn, "step done");
            }
        }

        // Only what the LAST step produced is materialised, as in the real
        // segment executor.
        let mut out = SegmentOutput {
            node_data: HashMap::new(),
            node_is_sequence: HashMap::new(),
            writer_results: HashMap::new(),
            terminal_meta: HashMap::new(),
            node_spool: HashMap::new(),
            node_label: HashMap::new(),
            absent: HashSet::new(),
        };
        let last = graph.steps.last().expect("a segment has a step");
        for node in last.produced_nodes() {
            let label = || match labels.get(node) {
                Some(label) => label.clone(),
                None => crate::MediaUrn::from_string(&graph.nodes[node]).expect("a node's type is a media URN"),
            };
            match held.remove(node) {
                None => {}
                Some(Value::Absent) => {
                    out.absent.insert(node.clone());
                }
                Some(Value::Spooled(path)) => {
                    out.node_label.insert(node.clone(), label());
                    out.node_is_sequence.insert(node.clone(), true);
                    out.node_spool.insert(node.clone(), path);
                }
                Some(Value::Items(items, is_sequence)) => {
                    out.node_label.insert(node.clone(), label());
                    out.node_is_sequence.insert(node.clone(), is_sequence);
                    if self.persist && persist_sinks.contains(node) {
                        out.writer_results.insert(
                            node.clone(),
                            vec![WriterResult {
                                is_sequence,
                                media_urn: String::new(),
                                saved_paths: items
                                    .iter()
                                    .map(|item| format!("saved:{}", String::from_utf8_lossy(item)))
                                    .collect(),
                                total_bytes: items.iter().map(Vec::len).sum(),
                                stream_meta: None,
                                item_metas: Vec::new(),
                                body_coordinate: None,
                            }],
                        );
                        out.node_data.insert(node.clone(), Vec::new());
                    } else {
                        out.node_data.insert(node.clone(), items);
                    }
                }
            }
        }
        Ok(out)
    }
}

// ---------------------------------------------------------------------------
// Building and running
// ---------------------------------------------------------------------------

/// A plan built from notation, with the node names the notation wrote.
struct Built {
    plan: MachinePlan,
    names: HashMap<String, NodeId>,
}

impl Built {
    /// The plan's input slot for the machine input named `name`.
    fn slot(&self, name: &str) -> String {
        format!("input_slot_{}", self.names[name])
    }

    /// The plan `Output` node for the machine output named `name`.
    fn output(&self, name: &str) -> String {
        format!("output_{}", self.names[name])
    }

    /// The token of the step that runs the test cap `op`.
    fn token(&self, op: &str) -> String {
        match &self.plan.nodes[&self.step(op)].node_type {
            ExecutionNodeType::Cap { token_id, .. } => token_id.to_string(),
            other => panic!("the step of '{op}' is no cap: {other:?}"),
        }
    }

    /// The step that runs the test cap `op`.
    fn step(&self, op: &str) -> String {
        let found: Vec<&String> = self
            .plan
            .nodes
            .iter()
            .filter(|(_, node)| {
                node.cap_urn().is_some_and(|urn| {
                    let wanted = match op {
                        "now" => NOW.to_string(),
                        "say" => SAY.to_string(),
                        "sink" => SINK.to_string(),
                        op => self::urn(op),
                    };
                    CapUrn::from_string(urn)
                        .unwrap()
                        .is_equivalent(&CapUrn::from_string(&wanted).unwrap())
                })
            })
            .map(|(id, _)| id)
            .collect();
        match found.as_slice() {
            [one] => (*one).clone(),
            other => panic!("expected one step running '{op}', found {other:?}"),
        }
    }
}

/// Build the plan of `wirings` (one strand). `sequences` names the machine
/// inputs this run binds to a sequence.
async fn build(wirings: &str, sequences: &[&str]) -> Built {
    let registry = registry();
    let notation = format!("{}{wirings}", headers());
    let (machine, names) = parse_machine_with_node_names_async(&notation, &registry)
        .await
        .unwrap_or_else(|e| panic!("{wirings}: {e}"));
    assert_eq!(machine.strands().len(), 1, "{wirings}: one strand");
    let strand = &machine.strands()[0];
    let names: HashMap<String, NodeId> = names[0].clone();
    let inputs: HashMap<NodeId, crate::planner::AnchorInput> = strand
        .input_anchor_ids()
        .iter()
        .map(|anchor| {
            let name = names
                .iter()
                .find(|(_, id)| *id == anchor)
                .map(|(name, _)| name.as_str())
                .expect("every input has the name the notation wrote");
            (
                *anchor,
                crate::planner::AnchorInput {
                    cardinality: if sequences.contains(&name) {
                        InputCardinality::Sequence
                    } else {
                        InputCardinality::Single
                    },
                    media: strand.node_urn(*anchor).clone(),
                },
            )
        })
        .collect();
    let plan = MachinePlanBuilder::new(registry)
        .build_plan_from_machine_strand_for_run("test", strand, &inputs)
        .await
        .unwrap_or_else(|e| panic!("{wirings}: {e}"));
    plan.validate().expect("the builder makes a valid plan");
    Built { plan, names }
}

/// What a machine input is given.
enum Given<'a> {
    One(&'a str),
    Many(&'a [&'a str]),
    /// A sequence whose items each carry their own label: `(item, label)`.
    Labelled(&'a [(&'a str, &'a str)]),
}

async fn run_with(
    built: &Built,
    runtime: &Arc<Scripted>,
    inputs: &[(&str, Given<'_>)],
    callbacks: RunCallbacks,
) -> Result<PipelineResult, ExecutionError> {
    let mut initial_inputs = HashMap::new();
    let mut flags = HashMap::new();
    for (name, given) in inputs {
        let slot = built.slot(name);
        match given {
            Given::One(text) => {
                initial_inputs.insert(slot.clone(), PlanInput::Bytes(text.as_bytes().to_vec()));
                flags.insert(slot, false);
            }
            Given::Many(items) => {
                let items: Vec<Vec<u8>> = items.iter().map(|i| i.as_bytes().to_vec()).collect();
                initial_inputs.insert(
                    slot.clone(),
                    PlanInput::Bytes(
                        crate::orchestrator::cbor_util::wrap_raw_items_as_cbor_sequence(&items).unwrap(),
                    ),
                );
                flags.insert(slot, true);
            }
            Given::Labelled(items) => {
                initial_inputs.insert(
                    slot.clone(),
                    PlanInput::Items {
                        items: items.iter().map(|(item, _)| item.as_bytes().to_vec()).collect(),
                        labels: items
                            .iter()
                            .map(|(_, label)| crate::MediaUrn::from_string(label).unwrap())
                            .collect(),
                    },
                );
                flags.insert(slot, true);
            }
        }
    }
    let ledger = Arc::new(RunArgumentLedger::new(&built.plan, HashMap::new()).expect("ledger"));
    execute_plan(
        &built.plan,
        runtime.clone() as Arc<dyn EngineRuntime>,
        initial_inputs,
        flags,
        ledger,
        callbacks,
        Arc::new(RunControl::new()),
    )
    .await
}

async fn run(
    built: &Built,
    runtime: &Arc<Scripted>,
    inputs: &[(&str, Given<'_>)],
) -> Result<PipelineResult, ExecutionError> {
    run_with(built, runtime, inputs, RunCallbacks::hearing_maps(MapReports::Unheard)).await
}

/// The items produced at the machine output `name`, as text, with whether it
/// is a sequence.
fn produced(result: &PipelineResult, built: &Built, name: &str) -> (Vec<String>, bool) {
    let terminal = result
        .terminal(&built.output(name))
        .unwrap_or_else(|| panic!("no terminal for '{name}'"));
    let produced = terminal
        .produced()
        .unwrap_or_else(|| panic!("'{name}' was not produced"));
    (
        produced
            .items
            .iter()
            .map(|item| String::from_utf8(item.data.clone()).unwrap())
            .collect(),
        produced.is_sequence,
    )
}

fn texts(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

// ---------------------------------------------------------------------------
// Chains, outputs, sources and sinks
// ---------------------------------------------------------------------------

// TEST12770: a linear machine is one pipelined chain, handed over whole; its
// result is the last step's, a single value; the run completes with nothing
// to report, and — having no map — has one body outcome for the whole run.
#[tokio::test]
async fn test12770_a_linear_machine_is_one_chain() {
    let built = build("[doc -> upper -> u][u -> exclaim -> out]", &[]).await;
    let runtime = Scripted::new();
    let result = run(&built, &runtime, &[("doc", Given::One("hello"))]).await.unwrap();
    assert_eq!(produced(&result, &built, "out"), (texts(&["HELLO!"]), false));
    assert_eq!(runtime.segment_ops(), vec![texts(&["upper", "exclaim"])]);
    assert_eq!(result.verdict, RunVerdict::Completed);
    assert!(result.steps.is_empty());
    assert_eq!(result.body_outcomes.len(), 1);
    let whole = &result.body_outcomes[0];
    assert!(whole.success && whole.foreach_token_id.is_none() && whole.body_index == 0);
    assert_eq!(whole.cap_urns.len(), 2);
    // The terminal's media is what the run held there: the declared output.
    assert!(same_media(
        result.terminal(&built.output("out")).unwrap().media_urn(),
        "media:enc=utf8;exclaim-out"
    ));
}

// TEST12771: a step's outputs go where they were taken: its main output to
// the step wired from it, another output to the step wired from that. Each
// consumer is handed what its producer emitted on that output and nothing
// else, and a step with a second taken output runs as a chain of its own.
#[tokio::test]
async fn test12771_each_output_reaches_the_step_that_takes_it() {
    let built = build(
        "[doc -> headrest -> (h, rest=r)][h -> upper -> a][r -> exclaim -> b]",
        &[],
    )
    .await;
    let runtime = Scripted::new();
    let result = run(&built, &runtime, &[("doc", Given::One("alpha beta gamma"))]).await.unwrap();
    assert_eq!(produced(&result, &built, "a"), (texts(&["ALPHA"]), false));
    assert_eq!(produced(&result, &built, "b"), (texts(&["beta gamma!"]), false));
    let mut segments = runtime.segment_ops();
    segments.sort();
    assert_eq!(
        segments,
        vec![texts(&["exclaim"]), texts(&["headrest"]), texts(&["upper"])],
        "the two-output step is not pipelined into either consumer"
    );

    // An output of the machine that is not a step's main one is produced at
    // its own terminal, beside the main one.
    let built = build("[doc -> headrest -> (h, rest=r)]", &[]).await;
    let result = run(&built, &Scripted::new(), &[("doc", Given::One("alpha beta"))]).await.unwrap();
    assert_eq!(produced(&result, &built, "h"), (texts(&["alpha"]), false));
    assert_eq!(produced(&result, &built, "r"), (texts(&["beta"]), false));
    assert!(same_media(result.terminal(&built.output("r")).unwrap().media_urn(), REST));
}

// TEST12772: a machine may start from a step nothing is wired into and end
// in a step nothing reads: it is given no input, the source is sent no
// stream, and the run has no terminal. A constant the machine writes reaches
// its step as that arg's value.
#[tokio::test]
async fn test12772_a_machine_with_no_input_and_no_output_runs() {
    let built = build("[() -> now -> t][t -> sink -> ()]", &[]).await;
    let runtime = Scripted::new();
    let result = run(&built, &runtime, &[]).await.unwrap();
    assert!(result.terminals.is_empty());
    assert_eq!(result.verdict, RunVerdict::Completed);
    let now = runtime.runs_of("now");
    assert_eq!(now.len(), 1);
    assert!(now[0].inputs.is_empty(), "a source is sent no stream");
    assert_eq!(runtime.runs_of("sink")[0].stream(TEXT), Some(texts(&["T"])));

    let built = build("[(text=\"good morning\") -> say -> out]", &[]).await;
    let runtime = Scripted::new();
    let result = run(&built, &runtime, &[]).await.unwrap();
    assert_eq!(produced(&result, &built, "out"), (texts(&["good morning"]), false));
    let say = &runtime.runs_of("say")[0];
    assert!(say.inputs.is_empty(), "a constant is a value, not a stream wired in");
    assert_eq!(say.args.len(), 1);
}

// TEST12773: every input of the plan is given exactly one value, with its
// cardinality: a missing one, a missing flag, and a value for something the
// plan has no input for are each refused, naming it.
#[tokio::test]
async fn test12773_a_plan_is_given_exactly_its_inputs() {
    let built = build("[doc -> upper -> out]", &[]).await;
    let slot = built.slot("doc");
    let attempt = |inputs: Vec<(&str, PlanInput)>, flags: Vec<(&str, bool)>| {
        let plan = built.plan.clone();
        let inputs: HashMap<String, PlanInput> =
            inputs.into_iter().map(|(k, v)| (k.to_string(), v)).collect();
        let flags: HashMap<String, bool> =
            flags.into_iter().map(|(k, v)| (k.to_string(), v)).collect();
        async move {
            let ledger = Arc::new(RunArgumentLedger::new(&plan, HashMap::new()).unwrap());
            execute_plan(
                &plan,
                Scripted::new() as Arc<dyn EngineRuntime>,
                inputs,
                flags,
                ledger,
                RunCallbacks::hearing_maps(MapReports::Unheard),
                Arc::new(RunControl::new()),
            )
            .await
            .map(|_| ())
            .unwrap_err()
            .to_string()
        }
    };
    let bytes = || PlanInput::Bytes(b"x".to_vec());
    assert!(attempt(vec![], vec![]).await.contains(&format!("input '{slot}' of the plan was given no value")));
    assert!(attempt(vec![(&slot, bytes())], vec![]).await.contains("has no sequence flag"));
    let stray = attempt(vec![(&slot, bytes()), ("elsewhere", bytes())], vec![(&slot, false)]).await;
    assert!(stray.contains("\"elsewhere\"") && stray.contains("no input for"), "{stray}");
    let stray_flag = attempt(vec![(&slot, bytes())], vec![(&slot, false), ("elsewhere", true)]).await;
    assert!(stray_flag.contains("\"elsewhere\""), "{stray_flag}");
}

// ---------------------------------------------------------------------------
// Maps
// ---------------------------------------------------------------------------

// TEST12774: a map runs its body once per item and collects in ITEM order,
// whichever run finished first; a step that takes the sequence is given all
// of it; each run has a body outcome under the map's token, and each item
// was announced before its run, in order.
#[tokio::test(start_paused = true)]
async fn test12774_a_map_collects_in_item_order_whatever_finishes_first() {
    let built = build(
        "[doc -> split -> words][words -> upper -> w][w -> join -> out][w -> exclaim -> each]",
        &[],
    )
    .await;
    let runtime = Scripted::new();
    // The first item takes longest: completion order is the reverse of item order.
    runtime.on("upper", |call| {
        let text = call.main();
        let delay = match text.as_str() {
            "one" => 30,
            "two" => 20,
            _ => 10,
        };
        after(Duration::from_secs(delay), value(text.to_uppercase()))
    });
    let announced: Arc<Mutex<Vec<(usize, Option<String>)>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = announced.clone();
    let callbacks = RunCallbacks {
        foreach_items: Some(Arc::new(move |_token, items| {
            sink.lock().unwrap().extend(
                items.iter().map(|item| (item.body_index, item.item_preview_text.clone())),
            );
            Ok(())
        })),
        ..RunCallbacks::hearing_maps(MapReports::Unheard)
    };
    let result = run_with(&built, &runtime, &[("doc", Given::One("one two three"))], callbacks)
        .await
        .unwrap();
    assert_eq!(produced(&result, &built, "out"), (texts(&["ONE+TWO+THREE"]), false));
    // A machine output inside the map is the sequence of it over the runs.
    assert_eq!(produced(&result, &built, "each"), (texts(&["ONE!", "TWO!", "THREE!"]), true));
    assert_eq!(runtime.runs_of("join").len(), 1, "the fold runs once, on the collected sequence");

    assert_eq!(
        *announced.lock().unwrap(),
        vec![
            (0, Some("one".to_string())),
            (1, Some("two".to_string())),
            (2, Some("three".to_string()))
        ]
    );
    let mut outcomes: Vec<(usize, bool)> = result
        .body_outcomes
        .iter()
        .map(|outcome| {
            assert!(outcome.foreach_token_id.is_some() && outcome.enclosing.is_empty());
            (outcome.body_index, outcome.success)
        })
        .collect();
    outcomes.sort();
    assert_eq!(outcomes, vec![(0, true), (1, true), (2, true)]);
    // Each run was a segment of its own, inside the map.
    assert!(runtime.runs_of("upper").iter().all(|call| call.body.is_some()));
    assert!(runtime.runs_of("join")[0].body.is_none());
}

/// The one value of a call's one input, as text.
fn only_input(call: &Call) -> String {
    let [(_, items, _)] = call.inputs.as_slice() else {
        panic!("'{}' is sent one input: {:?}", call.op, call.inputs);
    };
    assert_eq!(items.len(), 1, "'{}' is sent one value: {items:?}", call.op);
    String::from_utf8(items[0].clone()).unwrap()
}

/// A scripted runtime whose specializations of `disbind` each mark what they
/// were sent, with the notes of the run it is given to.
fn disbinding() -> (Arc<Scripted>, Arc<Mutex<Vec<RunNote>>>, RunCallbacks) {
    let runtime = Scripted::new();
    for (op, mark) in [("disbind-md", "md"), ("disbind-csv", "csv"), ("disbind-prose", "prose")] {
        runtime.on(op, move |call| {
            let (stream, _, _) = &call.inputs[0];
            assert!(!same_media(stream, TEXT), "'{op}' is sent under its own input, not the abstract cap's");
            value(format!("{mark}:{}", only_input(call)))
        });
    }
    let notes: Arc<Mutex<Vec<RunNote>>> = Arc::default();
    let sink = notes.clone();
    let callbacks = RunCallbacks {
        note: Some(Arc::new(move |note| sink.lock().unwrap().push(note))),
        ..RunCallbacks::hearing_maps(MapReports::Unheard)
    };
    (runtime, notes, callbacks)
}

// TEST8519: a step naming an abstract cap runs, in each run of a map, the one
// concrete cap that specializes it for that run's item, as the item is
// labelled: a Markdown file runs the Markdown specialization and a CSV the
// CSV one, in one run of the machine, each said as "disbind → <cap>" under
// the step's token and the run of the map. The abstract cap itself is never
// dispatched.
#[tokio::test]
async fn test8519_an_abstract_step_runs_each_items_own_specialization() {
    let built = build("[doc -> disbind -> d][d -> join -> out]", &["doc"]).await;
    let (runtime, notes, callbacks) = disbinding();
    const MD: &str = "media:enc=utf8;ext=md";
    const CSV: &str = "media:enc=utf8;ext=csv";
    let result = run_with(
        &built,
        &runtime,
        &[("doc", Given::Labelled(&[("a", MD), ("b", CSV), ("c", MD)]))],
        callbacks,
    )
    .await
    .unwrap();
    assert_eq!(produced(&result, &built, "out"), (texts(&["md:a+csv:b+md:c"]), false));
    assert!(runtime.runs_of("disbind").is_empty(), "the abstract cap is never dispatched");

    let mut said: Vec<(Option<usize>, String, String)> = notes
        .lock()
        .unwrap()
        .iter()
        .map(|note| match note {
            RunNote::Narrowed { alias, cap, cap_urn, body_index, .. } => {
                let ran = CapUrn::from_string(cap_urn).unwrap();
                let expected = if cap == "disbind-md" { DISBIND_MD } else { DISBIND_CSV };
                assert!(ran.is_equivalent(&CapUrn::from_string(expected).unwrap()), "{cap}: {cap_urn}");
                (*body_index, alias.clone(), cap.clone())
            }
            other => panic!("only narrowing is said: {other:?}"),
        })
        .collect();
    said.sort();
    assert_eq!(
        said,
        vec![
            (Some(0), "disbind".to_string(), "disbind-md".to_string()),
            (Some(1), "disbind".to_string(), "disbind-csv".to_string()),
            (Some(2), "disbind".to_string(), "disbind-md".to_string()),
        ]
    );
}

// TEST8520: a call no specialization takes, and one two take, fail the step,
// class input, naming the abstract cap and what it was sent, or the caps that
// match; nothing is asked, and no cap runs on that item.
#[tokio::test]
async fn test8520_an_abstract_step_that_does_not_narrow_fails_naming_why() {
    let built = build("[doc -> disbind -> d][d -> join -> out]", &["doc"]).await;
    const TXT: &str = "media:enc=utf8;ext=txt";
    let (runtime, _, callbacks) = disbinding();
    let none = run_with(&built, &runtime, &[("doc", Given::Labelled(&[("a", TXT)]))], callbacks)
        .await
        .expect_err("no specialization takes plain text");
    assert_eq!(none.attribution_class(), AttributionClass::Input);
    let txt = crate::MediaUrn::from_string(TXT).unwrap();
    assert!(
        none.to_string().contains(&format!("no concrete cap specializes 'disbind' for input '{txt}'")),
        "{none}"
    );
    assert!(runtime.calls.lock().unwrap().is_empty(), "no cap runs on it");

    const PROSE_MD: &str = "media:enc=utf8;ext=md;text=prose";
    let (runtime, _, callbacks) = disbinding();
    let several = run_with(&built, &runtime, &[("doc", Given::Labelled(&[("a", PROSE_MD)]))], callbacks)
        .await
        .expect_err("the Markdown and the prose specializations both take Markdown prose");
    assert_eq!(several.attribution_class(), AttributionClass::Input);
    assert!(
        several.to_string().contains(
            "'disbind' is ambiguous for this input: 2 concrete caps match: disbind-md, disbind-prose. \
             Name the concrete cap in the machine."
        ),
        "{several}"
    );
    assert!(runtime.calls.lock().unwrap().is_empty(), "no cap runs on it");
}

// TEST8521: a sequence given item by item, each with its own label, is held
// as the join of them; each run of a map over it is given its own item's
// label, so a step in the run reads the item as what it is, and what the map
// collects keeps what each run gave, out to the run's result, each item its
// own label under the join.
#[tokio::test]
async fn test8521_each_item_keeps_its_own_label_into_a_map_and_out_of_it() {
    let built = build("[doc -> tag -> t]", &["doc"]).await;
    let runtime = Scripted::new();
    const MD: &str = "media:enc=utf8;ext=md";
    const CSV: &str = "media:enc=utf8;ext=csv";
    let result = run(
        &built,
        &runtime,
        &[("doc", Given::Labelled(&[("one", MD), ("two", CSV), ("three", MD)]))],
    )
    .await
    .unwrap();
    assert_eq!(produced(&result, &built, "t"), (texts(&["#one", "#two", "#three"]), true));

    let media = |text: &str| crate::MediaUrn::from_string(text).unwrap();
    let mut runs: Vec<(usize, String)> = runtime
        .labels
        .lock()
        .unwrap()
        .iter()
        .filter_map(|(run, labels)| {
            run.map(|run| {
                assert_eq!(labels.len(), 1, "a run of the map is given its item: {labels:?}");
                (run, labels.values().next().unwrap().to_string())
            })
        })
        .collect();
    runs.sort();
    assert_eq!(
        runs,
        vec![(0, media(MD).to_string()), (1, media(CSV).to_string()), (2, media(MD).to_string())],
        "each run reads its item as what it is, not as the join"
    );

    let terminal = result.terminal(&built.output("t")).unwrap().produced().unwrap();
    let tagged = |text: &str| media(&format!("{text};tagged"));
    let items: Vec<crate::MediaUrn> = terminal.items.iter().map(|item| media(&item.media_urn)).collect();
    assert!(
        items[0].is_equivalent(&tagged(MD)) && items[1].is_equivalent(&tagged(CSV)) && items[2].is_equivalent(&tagged(MD)),
        "each collected item keeps what its run gave: {items:?}"
    );
    let join = crate::MediaUrn::least_upper_bound(&[tagged(MD), tagged(CSV)]);
    assert!(media(&terminal.media_urn).is_equivalent(&join), "the sequence is their join: {}", terminal.media_urn);
}

// TEST8522: items given one by one are refused when they do not match their
// labels one to one, or an item is no instance of the slot's type, naming the
// input.
#[tokio::test]
async fn test8522_items_and_labels_are_held_to_each_other_and_to_the_slot() {
    let built = build("[doc -> upper -> u][u -> join -> out]", &["doc"]).await;
    let slot = built.slot("doc");
    let runtime = Scripted::new();
    let given = |input: PlanInput| {
        let built = &built;
        let runtime = runtime.clone();
        let slot = slot.clone();
        async move {
            let ledger = Arc::new(RunArgumentLedger::new(&built.plan, HashMap::new()).expect("ledger"));
            execute_plan(
                &built.plan,
                runtime as Arc<dyn EngineRuntime>,
                HashMap::from([(slot.clone(), input)]),
                HashMap::from([(slot, true)]),
                ledger,
                RunCallbacks::hearing_maps(MapReports::Unheard),
                Arc::new(RunControl::new()),
            )
            .await
        }
    };
    let text = |s: &str| crate::MediaUrn::from_string(s).unwrap();
    let uneven = given(PlanInput::Items {
        items: vec![b"one".to_vec(), b"two".to_vec()],
        labels: vec![text(TEXT)],
    })
    .await
    .expect_err("two items with one label");
    assert!(uneven.to_string().contains("is given 2 items with 1 labels: each item has one"), "{uneven}");

    let stray = given(PlanInput::Items {
        items: vec![b"one".to_vec()],
        labels: vec![text("media:image;ext=png")],
    })
    .await
    .expect_err("a PNG is no text");
    assert!(stray.to_string().contains("is given an item labelled 'media:"), "{stray}");
    assert!(runtime.calls.lock().unwrap().is_empty(), "nothing runs on a refused input");
}

// TEST12775: sequences on two args that each take one value are zipped: run
// i is given item i of each. Sequences of different lengths are refused
// before anything is run on them, naming each source and what it gave.
#[tokio::test]
async fn test12775_two_sequences_are_zipped_and_unequal_lengths_refused() {
    let wirings = "[a -> split -> xs][b -> split -> ys][(xs, other=ys) -> pair -> p]";
    let built = build(wirings, &[]).await;
    let runtime = Scripted::new();
    let result = run(
        &built,
        &runtime,
        &[("a", Given::One("1 2 3")), ("b", Given::One("x y z"))],
    )
    .await
    .unwrap();
    assert_eq!(produced(&result, &built, "p"), (texts(&["1|x", "2|y", "3|z"]), true));

    let runtime = Scripted::new();
    let error = run(
        &built,
        &runtime,
        &[("a", Given::One("1 2 3")), ("b", Given::One("x y"))],
    )
    .await
    .unwrap_err();
    assert!(runtime.runs_of("pair").is_empty(), "nothing is run on sequences that cannot be zipped");
    assert_eq!(error.attribution_class(), AttributionClass::Input);
    match &error {
        ExecutionError::StepFailed { source, .. } => match source.as_ref() {
            ExecutionError::ZipLengthMismatch { sources, .. } => {
                let mut lengths: Vec<usize> = sources.iter().map(|(_, n)| *n).collect();
                lengths.sort();
                assert_eq!(lengths, vec![2, 3]);
                // Each source is named by the node that holds it: the two splits.
                assert_eq!(sources.len(), 2);
                assert!(sources.iter().all(|(node, _)| built.plan.nodes[node].is_cap()));
                assert_ne!(sources[0].0, sources[1].0);
            }
            other => panic!("expected ZipLengthMismatch, got {other}"),
        },
        other => panic!("expected the map's step to be named, got {other}"),
    }
    let message = error.to_string();
    assert!(message.contains("gave 3") && message.contains("gave 2"), "{message}");
}

// TEST12776: a sequence produced inside a map and bound to an arg that takes
// one value is mapped inside it. A step that takes a sequence folds what the
// inner map produced once per OUTER item; from the machine, what the inner
// map produced is one flat sequence in order; and a run of the inner map is
// addressed by its own index under the outer run it is in.
#[tokio::test]
async fn test12776_a_map_inside_a_map_flattens_and_a_fold_closes_one_level() {
    let built = build(
        "[docs -> split -> words][words -> upper -> w][w -> join -> line][w -> exclaim -> e]",
        &["docs"],
    )
    .await;
    let runtime = Scripted::new();
    let result = run(&built, &runtime, &[("docs", Given::Many(&["a b", "c", "d e f"]))])
        .await
        .unwrap();
    assert_eq!(produced(&result, &built, "line"), (texts(&["A+B", "C", "D+E+F"]), true));
    assert_eq!(
        produced(&result, &built, "e"),
        (texts(&["A!", "B!", "C!", "D!", "E!", "F!"]), true)
    );
    assert_eq!(runtime.runs_of("split").len(), 3);
    assert_eq!(runtime.runs_of("join").len(), 3);

    // A step of the inner map that is also given the sequence the OUTER map
    // iterates is given the outer run's item: each word beside the document
    // it came from.
    let paired = build("[docs -> split -> words][(words, other=docs) -> pair -> p]", &["docs"]).await;
    let paired_result = run(&paired, &Scripted::new(), &[("docs", Given::Many(&["a b", "c"]))])
        .await
        .unwrap();
    assert_eq!(
        produced(&paired_result, &paired, "p"),
        (texts(&["a|a b", "b|a b", "c|c"]), true)
    );

    // The run "E" was upper-cased in: outer run 2, inner run 1.
    let e = runtime
        .runs_of("upper")
        .into_iter()
        .find(|call| call.main() == "e")
        .unwrap();
    let body = e.body.expect("inside the maps");
    assert_eq!(body.body_index, 1);
    assert_eq!(body.enclosing.len(), 1);
    assert_eq!(body.enclosing[0].body_index, 2);
    assert_ne!(body.enclosing[0].foreach_token_id, body.foreach_token_id);
    // Body outcomes: three outer runs, six inner ones under them.
    let inner: Vec<_> = result.body_outcomes.iter().filter(|o| !o.enclosing.is_empty()).collect();
    assert_eq!(inner.len(), 6);
    assert_eq!(result.body_outcomes.len(), 9);
}

// TEST12814: a step run once per item of a sequence, that also takes the
// whole sequence on an arg of its own, is given both in every run: the item
// and every item. What makes the sequence runs once.
#[tokio::test]
async fn test12814_a_run_of_a_map_is_given_the_item_and_the_whole_sequence() {
    let built = build("[doc -> split -> words][(words, all=words) -> among -> out]", &[]).await;
    let runtime = Scripted::new();
    let result = run(&built, &runtime, &[("doc", Given::One("a b c"))]).await.unwrap();
    assert_eq!(
        produced(&result, &built, "out"),
        (texts(&["a of a+b+c", "b of a+b+c", "c of a+b+c"]), true)
    );
    assert_eq!(runtime.runs_of("split").len(), 1);
    assert_eq!(runtime.runs_of("among").len(), 3);
}

// TEST12828: sequences whose lengths are known and differ are refused when
// the map is set up, before an item of either is read: nothing can have been
// run on them. Equal known lengths are taken.
#[tokio::test]
async fn test12828_known_unequal_lengths_are_refused_before_an_item_is_read() {
    let source = |known: usize| {
        // Nothing is ever sent: a zip that waited for an item would wait for ever.
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        (
            tx,
            RegionItemSource {
                rx,
                known_total: Some(known),
                feed_handle: None,
            },
        )
    };
    let token: StepToken = "zip-known".parse().unwrap();
    let nodes = || vec!["a".to_string(), "b".to_string()];
    let ((_keep_a, a), (_keep_b, b)) = (source(3), source(2));
    match ZippedSources::new(token.clone(), nodes(), vec![a, b]) {
        Err(ExecutionError::ZipLengthMismatch { sources, foreach_token_id }) => {
            assert_eq!(sources, vec![("a".to_string(), 3), ("b".to_string(), 2)]);
            assert_eq!(foreach_token_id, token);
        }
        Err(other) => panic!("expected ZipLengthMismatch, got {other}"),
        Ok(_) => panic!("sequences of 3 and 2 items cannot be zipped"),
    }
    let ((_keep_a, a), (_keep_b, b)) = (source(2), source(2));
    let zipped = ZippedSources::new(token, nodes(), vec![a, b]).expect("equal lengths zip");
    assert_eq!(zipped.known_total(), Some(2));
}

// TEST12829: sequences read as they arrive, with no length known ahead, are
// zipped item by item. When one ends while another still gives an item, that
// is a length mismatch, reported with what each gave; when they end together
// the zip ends.
#[tokio::test]
async fn test12829_a_sequence_that_ends_early_is_a_mismatch_found_while_reading() {
    async fn arriving(items: &[&str]) -> RegionItemSource {
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        for item in items {
            tx.send(Ok(RegionItemDelivery {
                bytes: item.as_bytes().to_vec(),
                preview: None,
                byte_count: item.len() as u64,
            }))
            .await
            .unwrap();
        }
        RegionItemSource {
            rx,
            known_total: None,
            feed_handle: None,
        }
    }
    let token: StepToken = "zip-arriving".parse().unwrap();
    let nodes = || vec!["a".to_string(), "b".to_string()];
    let bytes = |items: Vec<RegionItemDelivery>| -> Vec<Vec<u8>> { items.into_iter().map(|d| d.bytes).collect() };

    let mut zipped =
        ZippedSources::new(token.clone(), nodes(), vec![arriving(&["a0", "a1"]).await, arriving(&["b0"]).await])
            .expect("nothing is known ahead");
    assert_eq!(zipped.known_total(), None);
    let first = zipped.next().await.unwrap().expect("item 0 of each");
    assert_eq!(bytes(first), vec![b"a0".to_vec(), b"b0".to_vec()]);
    match zipped.next().await {
        Err(ExecutionError::ZipLengthMismatch { sources, .. }) => {
            assert_eq!(sources, vec![("a".to_string(), 2), ("b".to_string(), 1)]);
        }
        Err(other) => panic!("expected ZipLengthMismatch, got {other}"),
        Ok(_) => panic!("`b` ended while `a` still gave an item"),
    }

    let mut even =
        ZippedSources::new(token, nodes(), vec![arriving(&["a0"]).await, arriving(&["b0"]).await]).unwrap();
    assert!(even.next().await.unwrap().is_some());
    assert!(even.next().await.unwrap().is_none(), "both ended together");
}

// TEST12830: a map over a sequence that is absent runs nothing, and what it
// would have produced is absent — not an empty sequence. The machine's output
// behind it is reported not produced. When the sequence is there, the same
// machine maps it.
#[tokio::test]
async fn test12830_a_map_over_an_absent_sequence_produces_nothing_at_all() {
    let built = build(
        "[doc -> route -> (kept, rejected=no)][no -> split -> words][words -> upper -> out]",
        &[],
    )
    .await;
    // `route` rejects what starts with an 'x': this is kept, so `no` is absent.
    let runtime = Scripted::new();
    let result = run(&built, &runtime, &[("doc", Given::One("plain words"))]).await.unwrap();
    assert!(runtime.runs_of("split").is_empty());
    assert!(runtime.runs_of("upper").is_empty());
    assert!(
        matches!(result.terminal(&built.output("out")).unwrap(), PlanTerminal::NotProduced { .. }),
        "an absent sequence is not an empty one"
    );
    assert_eq!(produced(&result, &built, "kept"), (texts(&["plain words"]), false));

    let runtime = Scripted::new();
    let result = run(&built, &runtime, &[("doc", Given::One("x a b"))]).await.unwrap();
    assert_eq!(produced(&result, &built, "out"), (texts(&["X", "A", "B"]), true));
}

// TEST12777: steps that map over the same sequence run in one map, so a
// step given what each produced is given both FOR THE SAME ITEM — and stays
// so when a run is filtered out: an item whose value is absent runs nothing
// further and contributes nothing, and the others keep their own partners.
#[tokio::test]
async fn test12777_values_of_one_map_stay_paired_when_an_item_is_filtered() {
    let built = build(
        "[doc -> split -> ws][ws -> route -> kept][kept -> upper -> u][(u, other=ws) -> pair -> p]",
        &[],
    )
    .await;
    let runtime = Scripted::new();
    let result = run(&built, &runtime, &[("doc", Given::One("ant xray bee"))]).await.unwrap();
    // "xray" is rejected: its `kept` is absent, so it is not upper-cased and
    // not paired. The others are paired with their OWN word.
    assert_eq!(produced(&result, &built, "p"), (texts(&["ANT|ant", "BEE|bee"]), true));
    assert_eq!(runtime.runs_of("upper").len(), 2);
    assert_eq!(runtime.runs_of("pair").len(), 2);
    // The skipped steps are reported, for the run they were skipped in.
    let skipped: Vec<(&str, usize)> = result
        .steps
        .iter()
        .filter(|report| matches!(report.outcome, StepOutcome::Skipped { .. }))
        .map(|report| {
            let op = if report.cap_urn.contains("upper") { "upper" } else { "pair" };
            (op, report.body.as_ref().expect("in the map").body_index)
        })
        .collect();
    assert_eq!(skipped.len(), 2);
    assert!(skipped.contains(&("upper", 1)) && skipped.contains(&("pair", 1)));
    assert_eq!(result.verdict, RunVerdict::Completed, "a filtered item is not a failure");
}

// ---------------------------------------------------------------------------
// Absent values
// ---------------------------------------------------------------------------

// TEST12778: an output that may not fire and does not leaves its node absent.
// A step with a required arg wired to it is skipped — reported so, naming
// the absent node — and everything it would have produced is absent, down to
// the machine output, which is NOT PRODUCED: not an empty value, not an
// error. The output that did fire runs its own consumers.
#[tokio::test]
async fn test12778_an_output_that_does_not_fire_skips_what_needs_it() {
    let built = build(
        "[doc -> route -> (kept, rejected=no)][kept -> upper -> a][a -> exclaim -> a2][no -> exclaim -> b]",
        &[],
    )
    .await;
    let runtime = Scripted::new();
    let result = run(&built, &runtime, &[("doc", Given::One("xenon"))]).await.unwrap();

    assert!(runtime.runs_of("upper").is_empty());
    assert_eq!(produced(&result, &built, "b"), (texts(&["xenon!"]), false));
    match result.terminal(&built.output("a2")).unwrap() {
        PlanTerminal::NotProduced { media_urn, .. } => {
            assert!(same_media(media_urn, "media:enc=utf8;exclaim-out"));
        }
        other => panic!("expected NotProduced, got {other:?}"),
    }
    let route = built.step("route");
    let skipped: Vec<&StepReport> = result.steps.iter().collect();
    assert_eq!(skipped.len(), 2, "upper, and the exclaim after it: {skipped:?}");
    assert!(skipped.iter().any(|report| {
        report.cap_urn.contains("upper")
            && report.outcome == StepOutcome::Skipped { absent: vec![route.clone()] }
            && report.body.is_none()
    }));
    assert_eq!(result.verdict, RunVerdict::Completed);

    // The other way: `kept` fires, `rejected` does not.
    let runtime = Scripted::new();
    let result = run(&built, &runtime, &[("doc", Given::One("argon"))]).await.unwrap();
    assert_eq!(produced(&result, &built, "a2"), (texts(&["ARGON!"]), false));
    assert!(result.terminal(&built.output("b")).unwrap().produced().is_none());
}

// TEST12779: a gather sends the members that are present, in order, and an
// empty sequence when none is; an arg that is not required and is wired to an
// absent node is not sent at all. Neither skips the step.
#[tokio::test]
async fn test12779_a_gather_drops_absent_members_and_an_optional_arg_is_not_sent() {
    let built = build(
        "[doc -> route -> (kept, rejected=no)][(kept, no) -> join -> j][(doc, hint=kept) -> label -> l]",
        &[],
    )
    .await;
    let runtime = Scripted::new();
    let result = run(&built, &runtime, &[("doc", Given::One("xenon"))]).await.unwrap();
    // `kept` is absent: the gather holds `no` alone; `label` runs without its hint.
    assert_eq!(produced(&result, &built, "j"), (texts(&["xenon"]), false));
    assert_eq!(produced(&result, &built, "l"), (texts(&["xenon#none"]), false));
    assert!(result.steps.is_empty(), "nothing was skipped");

    let runtime = Scripted::new();
    let result = run(&built, &runtime, &[("doc", Given::One("argon"))]).await.unwrap();
    assert_eq!(produced(&result, &built, "l"), (texts(&["argon#argon"]), false));

    // Every member absent: the step is sent an EMPTY sequence, and runs.
    let built = build("[doc -> route -> (kept, rejected=no)][no -> upper -> u][(kept, u) -> join -> j]", &[]).await;
    let runtime = Scripted::new();
    // A route that fires neither output.
    runtime.on("route", |_| Reply {
        after: Duration::ZERO,
        result: Ok(vec![("", Emit::Absent), ("rejected", Emit::Absent)]),
    });
    let result = run(&built, &runtime, &[("doc", Given::One("argon"))]).await.unwrap();
    let join = runtime.runs_of("join");
    assert_eq!(join.len(), 1, "a gather of nothing still runs its step");
    assert_eq!(join[0].stream(TEXT), Some(Vec::new()));
    assert_eq!(produced(&result, &built, "j"), (texts(&[""]), false));
}

// ---------------------------------------------------------------------------
// Scheduling
// ---------------------------------------------------------------------------

// TEST12780: steps with no path between them run at the same time: two
// ten-second steps and the step that needs both take ten seconds, not twenty.
#[tokio::test(start_paused = true)]
async fn test12780_independent_steps_run_at_the_same_time() {
    let built = build("[a -> slow -> x][b -> slow -> y][(x, other=y) -> pair -> p]", &[]).await;
    // `slow` is one cap used twice: tell the two steps apart by what they are given.
    let runtime = Scripted::new();
    let started = tokio::time::Instant::now();
    let result = run(&built, &runtime, &[("a", Given::One("a")), ("b", Given::One("b"))])
        .await
        .unwrap();
    let elapsed = started.elapsed();
    assert_eq!(produced(&result, &built, "p"), (texts(&["a~|b~"]), false));
    assert!(
        elapsed >= Duration::from_secs(10) && elapsed < Duration::from_secs(11),
        "two ten-second steps side by side take ten seconds, took {elapsed:?}"
    );
}

// TEST12781: the first step to fail for good ends the run: every other live
// request is stopped as its collateral, nothing more is started, and the run
// returns THAT failure — its step, its class, its code — not the stop it
// caused elsewhere.
#[tokio::test(start_paused = true)]
async fn test12781_a_failure_ends_its_siblings_and_is_what_the_run_returns() {
    let built = build("[a -> boom -> x][b -> slower -> y][(x, other=y) -> pair -> p]", &[]).await;
    let runtime = Scripted::new();
    let started = tokio::time::Instant::now();
    let error = run(&built, &runtime, &[("a", Given::One("a")), ("b", Given::One("b"))])
        .await
        .unwrap_err();
    assert!(started.elapsed() < Duration::from_secs(2), "the run did not wait out the slow step");
    assert!(!error.is_collateral());
    assert_eq!(error.attribution_class(), AttributionClass::Input);
    assert_eq!(error.failure_code(), Some("E_BOOM"));
    let boom_token = match &built.plan.nodes[&built.step("boom")].node_type {
        ExecutionNodeType::Cap { token_id, .. } => token_id.clone(),
        _ => unreachable!(),
    };
    assert_eq!(error.step_token_id(), Some(&boom_token));
    assert_eq!(*runtime.cancelled.lock().unwrap(), texts(&["slower"]));
    assert!(runtime.runs_of("pair").is_empty());
}

// ---------------------------------------------------------------------------
// Step policy
// ---------------------------------------------------------------------------

/// `flaky` fails `failures` times with `class`, then returns its input.
fn flaky(runtime: &Scripted, failures: usize, class: AttributionClass) {
    runtime.on("flaky", move |call| {
        if call.attempt < failures {
            failure(class, "E_FLAKY", &format!("failed attempt {}", call.attempt + 1))
        } else {
            value(format!("{}:ok", call.main()))
        }
    });
}

// TEST12782: `retry=N` attempts a step again after a failure whose class is
// retryable, up to N further times. Every attempt is sent what the first was;
// a step that then succeeds completes, with its failed attempts on record. A
// step that is out of attempts fails the run with its last failure, and a
// failure that is the input's fault is not attempted again at all.
#[tokio::test(start_paused = true)]
async fn test12782_retry_attempts_a_retryable_failure_again() {
    let built = build("[doc -> flaky{retry=3} -> out]", &[]).await;
    let runtime = Scripted::new();
    flaky(&runtime, 2, AttributionClass::Resource);
    let result = run(&built, &runtime, &[("doc", Given::One("d"))]).await.unwrap();
    assert_eq!(produced(&result, &built, "out"), (texts(&["d:ok"]), false));
    let runs = runtime.runs_of("flaky");
    assert_eq!(runs.len(), 3);
    assert!(runs.iter().all(|call| call.main() == "d"), "every attempt is sent the same input");
    assert_eq!(result.verdict, RunVerdict::Completed, "a step that succeeded did not fail");
    assert_eq!(result.steps.len(), 1);
    match &result.steps[0].outcome {
        StepOutcome::Completed { failed_attempts } => {
            assert_eq!(
                failed_attempts,
                &vec![
                    StepFailure {
                        class: AttributionClass::Resource,
                        code: Some("E_FLAKY".to_string()),
                        message: "failed attempt 1".to_string(),
                        arg_urn: None,
                    },
                    StepFailure {
                        class: AttributionClass::Resource,
                        code: Some("E_FLAKY".to_string()),
                        message: "failed attempt 2".to_string(),
                        arg_urn: None,
                    },
                ]
            );
        }
        other => panic!("expected Completed with its attempts, got {other:?}"),
    }

    // One retry is not enough for two failures: the second failure stands.
    let built = build("[doc -> flaky{retry=1} -> out]", &[]).await;
    let runtime = Scripted::new();
    flaky(&runtime, 2, AttributionClass::Environment);
    let error = run(&built, &runtime, &[("doc", Given::One("d"))]).await.unwrap_err();
    assert_eq!(runtime.runs_of("flaky").len(), 2);
    assert_eq!(error.failure_reason(), "failed attempt 2");

    // No retry asked: one attempt.
    let built = build("[doc -> flaky -> out]", &[]).await;
    let runtime = Scripted::new();
    flaky(&runtime, 1, AttributionClass::Resource);
    assert!(run(&built, &runtime, &[("doc", Given::One("d"))]).await.is_err());
    assert_eq!(runtime.runs_of("flaky").len(), 1);

    // The input's fault, and a cancel: never attempted again, whatever was asked.
    for class in [AttributionClass::Input, AttributionClass::User] {
        let built = build("[doc -> flaky{retry=3} -> out]", &[]).await;
        let runtime = Scripted::new();
        flaky(&runtime, 1, class);
        let error = run(&built, &runtime, &[("doc", Given::One("d"))]).await.unwrap_err();
        assert_eq!(runtime.runs_of("flaky").len(), 1, "{class:?} is not retryable");
        assert_eq!(error.attribution_class(), class);
    }
}

// TEST24721: a step fed a live source is attempted once, whatever `retry=N`
// asks and whatever its failure's class: what the source gave cannot be had
// again, and it is not opened again without someone asking. That holds for a
// device feed the host opened and for a cartridge's own live source alike.
#[tokio::test]
async fn test24721_a_step_fed_a_live_source_is_attempted_once() {
    for reference_urn in ["media:live;synthetic", "media:live;probe"] {
        let built = build("[feed -> listen{retry=3} -> out]", &["feed"]).await;
        let runtime = Scripted::new();
        runtime.on("listen", |_| failure(AttributionClass::Environment, "E_FLAKY", "the reader broke"));
        let slot = built.slot("feed");
        let error = execute_plan(
            &built.plan,
            runtime.clone() as Arc<dyn EngineRuntime>,
            HashMap::from([(
                slot.clone(),
                PlanInput::LiveReference {
                    reference_urn: reference_urn.to_string(),
                    selector: br#"{"params":{"items":1,"interval_ms":0,"item_bytes":8}}"#.to_vec(),
                },
            )]),
            HashMap::from([(slot, true)]),
            Arc::new(RunArgumentLedger::new(&built.plan, HashMap::new()).unwrap()),
            RunCallbacks::hearing_maps(MapReports::Unheard),
            Arc::new(RunControl::new()),
        )
        .await
        .expect_err("the step fails on its first attempt");
        assert_eq!(error.failure_code(), Some("E_FLAKY"), "{reference_urn}: {error}");
        assert_eq!(runtime.runs_of("listen").len(), 1, "{reference_urn} is fed once");
    }
}

// TEST12783: `on_error=absent` tolerates a step that has failed for good: its
// outputs are absent, what needs them is skipped, the run goes on and ends
// COMPLETED WITH TOLERATED FAILURES — never plain completed — with the
// failure on record. It tolerates after the retries it was given, and it
// never tolerates a cancel.
#[tokio::test(start_paused = true)]
async fn test12783_on_error_absent_tolerates_a_failure_and_says_so() {
    let wirings = |policy: &str| {
        format!("[doc -> flaky{policy} -> f][f -> upper -> out][doc -> exclaim -> other]")
    };
    let built = build(&wirings("{on_error=absent}"), &[]).await;
    let runtime = Scripted::new();
    flaky(&runtime, 9, AttributionClass::Input);
    let result = run(&built, &runtime, &[("doc", Given::One("d"))]).await.unwrap();
    assert_eq!(result.verdict, RunVerdict::CompletedWithToleratedFailures);
    assert!(result.terminal(&built.output("out")).unwrap().produced().is_none());
    assert_eq!(produced(&result, &built, "other"), (texts(&["d!"]), false), "the rest of the run went on");
    assert_eq!(runtime.runs_of("flaky").len(), 1);
    assert!(runtime.runs_of("upper").is_empty());
    let tolerated: Vec<&StepReport> = result
        .steps
        .iter()
        .filter(|report| matches!(report.outcome, StepOutcome::FailedTolerated { .. }))
        .collect();
    assert_eq!(tolerated.len(), 1);
    match &tolerated[0].outcome {
        StepOutcome::FailedTolerated { failure, failed_attempts } => {
            assert_eq!(failure.class, AttributionClass::Input);
            assert_eq!(failure.code.as_deref(), Some("E_FLAKY"));
            assert!(failed_attempts.is_empty());
        }
        _ => unreachable!(),
    }
    assert!(result
        .steps
        .iter()
        .any(|report| matches!(report.outcome, StepOutcome::Skipped { .. })));

    // With retries: attempted again first, then tolerated, with every attempt on record.
    let built = build(&wirings("{retry=2, on_error=absent}"), &[]).await;
    let runtime = Scripted::new();
    flaky(&runtime, 9, AttributionClass::Resource);
    let result = run(&built, &runtime, &[("doc", Given::One("d"))]).await.unwrap();
    assert_eq!(runtime.runs_of("flaky").len(), 3);
    match &result.steps.iter().find(|r| matches!(r.outcome, StepOutcome::FailedTolerated { .. })).unwrap().outcome {
        StepOutcome::FailedTolerated { failure, failed_attempts } => {
            assert_eq!(failed_attempts.len(), 2);
            assert_eq!(failure.message, "failed attempt 3");
        }
        _ => unreachable!(),
    }

    // A cancel is never tolerated.
    let built = build(&wirings("{on_error=absent}"), &[]).await;
    let runtime = Scripted::new();
    flaky(&runtime, 9, AttributionClass::User);
    let error = run(&built, &runtime, &[("doc", Given::One("d"))]).await.unwrap_err();
    assert_eq!(error.attribution_class(), AttributionClass::User);

    // A step that succeeds under the policy is a plain completion.
    let built = build(&wirings("{on_error=absent}"), &[]).await;
    let runtime = Scripted::new();
    flaky(&runtime, 0, AttributionClass::Input);
    let result = run(&built, &runtime, &[("doc", Given::One("d"))]).await.unwrap();
    assert_eq!(result.verdict, RunVerdict::Completed);
    assert_eq!(produced(&result, &built, "out"), (texts(&["D:OK"]), false));
}

// TEST12784: a run of a map's body that fails. Under a host that fails the
// run, it does — with that failure, the other runs stopped. Under a host that
// drops the item, the item contributes nothing, its failure is on its body
// outcome, and the run ends completed with tolerated failures — unless every
// run failed, which fails the run. A step that tolerates its own failure
// drops the item under either host.
#[tokio::test(start_paused = true)]
async fn test12784_a_failed_run_of_a_map_follows_the_hosts_policy() {
    let wirings = "[doc -> split -> ws][ws -> flaky -> f][f -> upper -> out]";
    let fail_on = |runtime: &Scripted, bad: &'static [&'static str]| {
        runtime.on("flaky", move |call| {
            let text = call.main();
            if bad.contains(&text.as_str()) {
                failure(AttributionClass::Input, "E_BAD", &format!("bad item {text}"))
            } else {
                after(Duration::from_secs(5), value(text))
            }
        });
    };

    let built = build(wirings, &[]).await;
    let runtime = Scripted::with(MapFailurePolicy::Fail, false, None);
    fail_on(&runtime, &["two"]);
    let error = run(&built, &runtime, &[("doc", Given::One("one two three"))]).await.unwrap_err();
    assert_eq!(error.failure_reason(), "bad item two");
    assert_eq!(error.failure_code(), Some("E_BAD"));
    let mut cancelled = runtime.cancelled.lock().unwrap().clone();
    cancelled.sort();
    assert_eq!(cancelled, texts(&["flaky", "flaky"]), "the two good runs were stopped");
    assert!(runtime.runs_of("upper").is_empty());

    let runtime = Scripted::with(MapFailurePolicy::DropItem, false, None);
    fail_on(&runtime, &["two"]);
    let result = run(&built, &runtime, &[("doc", Given::One("one two three"))]).await.unwrap();
    assert_eq!(produced(&result, &built, "out"), (texts(&["ONE", "THREE"]), true));
    assert_eq!(result.verdict, RunVerdict::CompletedWithToleratedFailures);
    let failed: Vec<_> = result.body_outcomes.iter().filter(|o| !o.success).collect();
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].body_index, 1);
    assert!(failed[0].error.as_deref().unwrap().contains("bad item two"));
    assert!(failed[0].failed_token_id.is_some());
    assert!(runtime.cancelled.lock().unwrap().is_empty(), "nothing was stopped");

    let runtime = Scripted::with(MapFailurePolicy::DropItem, false, None);
    fail_on(&runtime, &["one", "two", "three"]);
    let error = run(&built, &runtime, &[("doc", Given::One("one two three"))]).await.unwrap_err();
    assert!(error.to_string().contains("every run of the map failed (3 of 3)"), "{error}");

    // The step tolerates its own failure: the item is dropped even under a
    // host that fails the run, and no body outcome is a failure.
    let built = build("[doc -> split -> ws][ws -> flaky{on_error=absent} -> f][f -> upper -> out]", &[]).await;
    let runtime = Scripted::with(MapFailurePolicy::Fail, false, None);
    fail_on(&runtime, &["two"]);
    let result = run(&built, &runtime, &[("doc", Given::One("one two three"))]).await.unwrap();
    assert_eq!(produced(&result, &built, "out"), (texts(&["ONE", "THREE"]), true));
    assert_eq!(result.verdict, RunVerdict::CompletedWithToleratedFailures);
    assert!(result.body_outcomes.iter().all(|outcome| outcome.success));
}

// ---------------------------------------------------------------------------
// Progress and arguments
// ---------------------------------------------------------------------------

// TEST12785: progress is the sum of what each part has contributed: parts
// move independently and in any order, a part never takes back what it gave,
// and the total never goes down.
#[test]
fn test12785_progress_is_a_sum_of_shares() {
    let seen: Arc<Mutex<Vec<f32>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = seen.clone();
    let progress = SharedProgress::new(
        &[1, 1, 2],
        Arc::new(move |p: f32, _: &str, _: &str| sink.lock().unwrap().push(p)),
    );
    let third = progress.part(2);
    progress.set(0, 1.0, "", "");
    third(0.5, "", "");
    progress.set(1, 0.4, "", "");
    progress.set(1, 0.2, "", ""); // a part does not go back
    progress.set(0, 7.0, "", ""); // nor past its share
    third(1.0, "", "");
    progress.set(1, 1.0, "", "");
    let seen = seen.lock().unwrap().clone();
    let expected = [0.25, 0.5, 0.6, 0.6, 0.6, 0.85, 1.0];
    assert_eq!(seen.len(), expected.len());
    for (got, want) in seen.iter().zip(expected) {
        assert!((got - want).abs() < 1e-6, "{seen:?}");
    }
}

// TEST12786: a run's progress never goes down, ends at one, and counts a
// step that is running beside another: with two of four steps half done the
// run is a quarter done, whichever reported first.
#[tokio::test(start_paused = true)]
async fn test12786_a_runs_progress_never_goes_down_and_ends_at_one() {
    let built = build(
        "[a -> slow -> x][b -> slow -> y][(x, other=y) -> pair -> p][p -> upper -> out]",
        &[],
    )
    .await;
    let runtime = Scripted::new();
    let seen: Arc<Mutex<Vec<f32>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = seen.clone();
    let callbacks = RunCallbacks {
        progress: Some(Arc::new(move |p: f32, _: &str, _: &str| sink.lock().unwrap().push(p))),
        ..RunCallbacks::hearing_maps(MapReports::Unheard)
    };
    run_with(&built, &runtime, &[("a", Given::One("a")), ("b", Given::One("b"))], callbacks)
        .await
        .unwrap();
    let seen = seen.lock().unwrap().clone();
    assert!(seen.windows(2).all(|pair| pair[0] <= pair[1]), "{seen:?}");
    assert_eq!(*seen.last().unwrap(), 1.0);
    // Four steps: each of the two slow ones is a quarter of the run.
    assert!(seen.iter().any(|p| (p - 0.25).abs() < 1e-6), "{seen:?}");
    assert!(seen.iter().any(|p| (p - 0.5).abs() < 1e-6), "{seen:?}");
}

// TEST7119: a map's progress is reported under the MAP's own token — the
// identity a client renders it by — as the aggregate over its runs: it never
// goes down and ends at one. A host that follows single steps is told this
// whether or not it also follows the run's overall progress.
#[tokio::test(start_paused = true)]
async fn test7119_a_maps_progress_is_reported_under_its_own_token() {
    let built = build("[doc -> split -> ws][ws -> slow -> out]", &[]).await;
    let map_token = built
        .plan
        .nodes
        .values()
        .find_map(|node| match &node.node_type {
            ExecutionNodeType::ForEach { token_id, .. } => Some(token_id.to_string()),
            _ => None,
        })
        .expect("the plan has a map");
    for with_overall in [false, true] {
        let seen: Arc<Mutex<Vec<(f32, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        let callbacks = RunCallbacks {
            step_progress: Some(Arc::new(move |p: f32, _cap: &str, token: &str| {
                sink.lock().unwrap().push((p, token.to_string()));
            })),
            progress: with_overall.then(|| Arc::new(|_: f32, _: &str, _: &str| {}) as CapProgressFn),
            ..RunCallbacks::hearing_maps(MapReports::Unheard)
        };
        run_with(&built, &Scripted::new(), &[("doc", Given::One("a b c d"))], callbacks)
            .await
            .unwrap();
        let seen = seen.lock().unwrap().clone();
        // The step before the map says only that it started.
        let split = built.token("split");
        let (map, other): (Vec<_>, Vec<_>) = seen.into_iter().partition(|(_, token)| *token == map_token);
        assert_eq!(other, vec![(0.0, split)], "only the map reports beside the steps' starts");
        assert!(!map.is_empty(), "the map reported (overall followed: {with_overall})");
        let values: Vec<f32> = map.iter().map(|(p, _)| *p).collect();
        assert!(values.windows(2).all(|pair| pair[0] <= pair[1]), "{values:?}");
        assert_eq!(*values.last().unwrap(), 1.0);
        // Four runs: the aggregate passes through a quarter, a half, three quarters.
        for step in [0.25, 0.5, 0.75] {
            assert!(values.iter().any(|p| (p - step).abs() < 1e-6), "{values:?}");
        }
    }
}

// TEST24887: a map is said to have reached the whole once, after every item it
// ran is said to have ended: whoever counts its items never has a map that is
// done with items still out. So for a sequence known from the start, and for a
// live feed, whose items so far are all there are to count by.
#[tokio::test]
async fn test24887_a_map_is_whole_only_once_every_item_has_ended() {
    let built = build("[feed -> upper -> out]", &["feed"]).await;
    let slot = built.slot("feed");
    let sequence = PlanInput::Items {
        items: vec![b"a".to_vec(), b"b".to_vec(), b"c".to_vec()],
        labels: vec![crate::MediaUrn::from_string(TEXT).unwrap(); 3],
    };
    let live = PlanInput::LiveReference {
        reference_urn: "media:live;synthetic".to_string(),
        selector: br#"{"params":{"items":3,"interval_ms":0,"item_bytes":8}}"#.to_vec(),
    };
    for (given, input) in [("a sequence", sequence), ("a live feed", live)] {
        let runtime = Scripted::new();
        runtime.on("upper", |_| value("mapped"));
        // What is said, in order: the map's progress, or how many items ended.
        let said: Arc<Mutex<Vec<Result<f32, usize>>>> = Arc::default();
        let (progress, ended) = (said.clone(), said.clone());
        execute_plan(
            &built.plan,
            runtime.clone() as Arc<dyn EngineRuntime>,
            HashMap::from([(slot.clone(), input)]),
            HashMap::from([(slot.clone(), true)]),
            Arc::new(RunArgumentLedger::new(&built.plan, HashMap::new()).unwrap()),
            RunCallbacks {
                step_progress: Some(Arc::new(move |p: f32, _: &str, _: &str| progress.lock().unwrap().push(Ok(p)))),
                body_outcome: Some(Arc::new(move |outcomes: &[BodyOutcome]| {
                    ended.lock().unwrap().push(Err(outcomes.len()));
                    Ok(())
                })),
                ..RunCallbacks::hearing_maps(MapReports::Unheard)
            },
            Arc::new(RunControl::new()),
        )
        .await
        .unwrap_or_else(|e| panic!("{given} drives the map: {e}"));
        let said = said.lock().unwrap().clone();
        assert_eq!(said.iter().filter(|said| **said == Ok(1.0)).count(), 1, "{given}: {said:?}");
        assert_eq!(said.last(), Some(&Ok(1.0)), "{given}: the whole is said last: {said:?}");
        assert!(said.contains(&Err(3)), "{given}: three items ended: {said:?}");
    }
}

// TEST20262: a map over a sequence says how many items it has before it runs
// the first, and never another number; over a live feed, whose length nothing
// knows, it says none. Each step of its body starts and ends once an item.
#[tokio::test(start_paused = true)]
async fn test20262_a_map_says_its_total_first_and_each_step_of_each_item() {
    let built = build("[feed -> upper -> loud][loud -> exclaim -> out]", &["feed"]).await;
    let slot = built.slot("feed");
    let sequence = PlanInput::Items {
        items: (0..40).map(|n| format!("item {n}").into_bytes()).collect(),
        labels: vec![crate::MediaUrn::from_string(TEXT).unwrap(); 40],
    };
    let live = PlanInput::LiveReference {
        reference_urn: "media:live;synthetic".to_string(),
        selector: br#"{"params":{"items":3,"interval_ms":0,"item_bytes":8}}"#.to_vec(),
    };
    for (input, total, items) in [(sequence, Some(40), 40), (live, None, 3)] {
        let runtime = Scripted::new();
        runtime.on("upper", |_| value("loud"));
        runtime.on("exclaim", |_| value("loud!"));
        let said: Arc<Mutex<Vec<MapReport>>> = Arc::default();
        let sink = said.clone();
        execute_plan(
            &built.plan,
            runtime.clone() as Arc<dyn EngineRuntime>,
            HashMap::from([(slot.clone(), input)]),
            HashMap::from([(slot.clone(), true)]),
            Arc::new(RunArgumentLedger::new(&built.plan, HashMap::new()).unwrap()),
            RunCallbacks {
                ..RunCallbacks::hearing_maps(MapReports::To(Arc::new(move |report: &MapReport| {
                    sink.lock().unwrap().push(report.clone())
                })))
            },
            Arc::new(RunControl::new()),
        )
        .await
        .expect("the map runs");
        let said = said.lock().unwrap().clone();
        assert!(matches!(&said[0], MapReport::Opened { total: first, .. } if *first == total), "{:?}", said[0]);
        assert_eq!(said.iter().filter(|report| matches!(report, MapReport::Opened { .. })).count(), 1);
        let mut started: HashMap<(String, usize), usize> = HashMap::new();
        let mut ended: HashMap<(String, usize), usize> = HashMap::new();
        for report in &said[1..] {
            match report {
                MapReport::StepStarted { step_token_id, body } => {
                    *started.entry((step_token_id.to_string(), body.body_index)).or_default() += 1;
                }
                MapReport::StepEnded { step_token_id, body, end } => {
                    assert_eq!(*end, BodyStepEnd::Completed);
                    *ended.entry((step_token_id.to_string(), body.body_index)).or_default() += 1;
                }
                other => panic!("said once: {other:?}"),
            }
        }
        assert_eq!(started.len(), 2 * items, "two steps for each item");
        assert!(started.values().chain(ended.values()).all(|times| *times == 1), "each once");
        assert_eq!(started, ended);
    }
}

// TEST12787: an argument update lands before or after a step's dispatch,
// never during it, and says which. A step that has run reports it was
// already dispatched and keeps what it read; a step of the same run that has
// not started yet reads the new value; inside a map the update says how many
// runs took the old one.
#[tokio::test(start_paused = true)]
async fn test12787_an_argument_update_lands_between_dispatches() {
    use crate::orchestrator::run_arguments::{ArgumentUpdate, ArgumentUpdateDisposition};
    // Three runs of `slow` in a map, and beside them `slower` then `pair` —
    // which has a second input, so it is dispatched only when `slower` ends.
    let built = build(
        "[doc -> split -> ws][ws -> slow -> s][doc -> slower -> t][(t, other=doc) -> pair -> out]",
        &[],
    )
    .await;
    let runtime = Scripted::new();
    let label = built.step("pair");
    let slow = built.step("slow");
    let ledger = Arc::new(
        RunArgumentLedger::new(
            &built.plan,
            HashMap::from([
                (label.clone(), vec![(HINT.to_string(), b"old".to_vec())]),
                (slow.clone(), vec![(HINT.to_string(), b"old".to_vec())]),
            ]),
        )
        .unwrap(),
    );
    let slot = built.slot("doc");
    let plan = built.plan.clone();
    let running = {
        let ledger = ledger.clone();
        let runtime = runtime.clone();
        tokio::spawn(async move {
            execute_plan(
                &plan,
                runtime as Arc<dyn EngineRuntime>,
                HashMap::from([(slot.clone(), PlanInput::Bytes(b"a b c".to_vec()))]),
                HashMap::from([(slot, false)]),
                ledger,
                RunCallbacks::hearing_maps(MapReports::Unheard),
                Arc::new(RunControl::new()),
            )
            .await
        })
    };
    // Five seconds in: the three runs of `slow` are under way; `slower` has
    // ninety-five to go, so `pair` has not been dispatched.
    tokio::time::sleep(Duration::from_secs(5)).await;
    let update = |token: &str| ArgumentUpdate {
        token_id: token.to_string(),
        media_urn: HINT.to_string(),
        value: b"new".to_vec(),
    };
    let applied = ledger.apply(&[update(&label), update(&slow)]).unwrap();
    assert_eq!(applied.outcomes[0].disposition, ArgumentUpdateDisposition::Applied);
    assert_eq!(
        applied.outcomes[1].disposition,
        ArgumentUpdateDisposition::AppliedToRemainingBodies { bodies_dispatched: 3 }
    );
    running.await.unwrap().unwrap();

    let hint_of = |call: &Call| {
        call.args
            .iter()
            .find(|(urn, _)| same_media(urn, HINT))
            .map(|(_, bytes)| String::from_utf8(bytes.clone()).unwrap())
    };
    assert!(runtime.runs_of("slow").iter().all(|call| hint_of(call).as_deref() == Some("old")));
    assert_eq!(hint_of(&runtime.runs_of("pair")[0]).as_deref(), Some("new"));
    // The run is over: every step has been dispatched for the last time.
    let late = ledger.apply(&[update(&label), update(&slow)]).unwrap();
    assert!(late
        .outcomes
        .iter()
        .all(|outcome| outcome.disposition == ArgumentUpdateDisposition::AlreadyDispatched));
}

// ---------------------------------------------------------------------------
// What a segment is given, and what it gives back
// ---------------------------------------------------------------------------

/// Run `built` given the synthetic device feed at `feed`, with `selector`,
/// collecting the run's notes.
async fn run_feed(
    built: &Built,
    runtime: &Arc<Scripted>,
    feed: &str,
    selector: &[u8],
    control: Arc<RunControl>,
) -> (Result<PipelineResult, ExecutionError>, Vec<RunNote>) {
    let notes: Arc<Mutex<Vec<RunNote>>> = Arc::default();
    let said = notes.clone();
    let slot = built.slot(feed);
    let ledger = Arc::new(RunArgumentLedger::new(&built.plan, HashMap::new()).unwrap());
    let result = execute_plan(
        &built.plan,
        runtime.clone() as Arc<dyn EngineRuntime>,
        HashMap::from([(
            slot.clone(),
            PlanInput::LiveReference {
                reference_urn: "media:live;synthetic".to_string(),
                selector: selector.to_vec(),
            },
        )]),
        HashMap::from([(slot, true)]),
        ledger,
        RunCallbacks {
            note: Some(Arc::new(move |note| said.lock().unwrap().push(note))),
            ..RunCallbacks::hearing_maps(MapReports::Unheard)
        },
        control,
    )
    .await;
    let notes = notes.lock().unwrap().clone();
    (result, notes)
}

/// The tallies the run noted, by the input each feed was given at.
fn feed_ends(notes: &[RunNote]) -> Vec<(String, crate::bifaci::live_feed::LiveFeedTally)> {
    notes
        .iter()
        .filter_map(|note| match note {
            RunNote::LiveFeedEnded { input, tally } => Some((input.clone(), tally.clone())),
            _ => None,
        })
        .collect()
}

// TEST1449: a device feed heading a chain is opened by the HOST when the run
// starts (13.2 §Live feeds), once, its tap registered so a stop closes it,
// and the cap that reads it is streamed its items live as an ordinary input
// stream labelled with what they are — never sent the reference to open
// itself. When the feed ends the run notes how, on the input it was given at.
#[tokio::test]
async fn test1449_a_device_feed_heading_a_chain_is_opened_by_the_host_and_streamed_live() {
    let built = build("[feed -> listen -> out]", &["feed"]).await;
    let runtime = Scripted::new();
    let (result, notes) = run_feed(
        &built,
        &runtime,
        "feed",
        br#"{"params":{"items":3,"interval_ms":0,"item_bytes":8}}"#,
        Arc::new(RunControl::new()),
    )
    .await;
    let result = result.expect("the host feeds the chain head");
    let slot = built.slot("feed");
    assert_eq!(*runtime.given.lock().unwrap(), vec![(slot.clone(), "feed-live".to_string())]);
    assert_eq!(
        *runtime.feeds.lock().unwrap(),
        vec![(slot.clone(), FRAMES.to_string(), true)],
        "streamed live, labelled with the feed's content"
    );
    assert_eq!(produced(&result, &built, "out").0, texts(&["0x8+1x8+2x8"]), "every item, in order");
    assert_eq!(runtime.taps.load(Ordering::SeqCst), 1, "the host opened the feed, once, and a stop can close it");
    let ends = feed_ends(&notes);
    assert_eq!(ends.len(), 1, "how the feed ended is said once: {notes:?}");
    assert_eq!(ends[0].0, slot, "on the input it was given at");
    assert_eq!(ends[0].1.reference_urn, "media:live;synthetic");
    assert_eq!((ends[0].1.items, ends[0].1.bytes, ends[0].1.overruns), (3, 24, 0));
}

// TEST7464: a cap that takes the feed as a sequence without streaming is given
// it whole: the host reads the feed as it runs, and the cap is given every
// item once the feed has ended, as one bounded sequence.
#[tokio::test]
async fn test7464_a_sequence_that_does_not_stream_is_given_the_host_feed_whole() {
    let built = build("[feed -> record -> out]", &["feed"]).await;
    let runtime = Scripted::new();
    let (result, notes) = run_feed(
        &built,
        &runtime,
        "feed",
        br#"{"params":{"items":4,"interval_ms":0,"item_bytes":2}}"#,
        Arc::new(RunControl::new()),
    )
    .await;
    let result = result.expect("the host gives the feed whole");
    let slot = built.slot("feed");
    assert_eq!(*runtime.feeds.lock().unwrap(), vec![(slot.clone(), FRAMES.to_string(), false)], "read whole");
    assert_eq!(produced(&result, &built, "out").0, texts(&["0x2+1x2+2x2+3x2"]));
    assert_eq!(runtime.taps.load(Ordering::SeqCst), 1);
    assert_eq!(feed_ends(&notes).len(), 1);
}

// TEST7465: a cap whose input is not a sequence cannot take a device feed,
// and a cap whose input the feed's content does not fit cannot either: the
// run is refused before it starts, naming the input, the step and the rule,
// and no device is opened.
#[tokio::test]
async fn test7465_a_cap_that_cannot_take_a_device_feed_is_refused_before_any_device_opens() {
    for (wiring, rule) in [
        ("[feed -> single -> out]", "must declare is_sequence=true"),
        ("[feed -> upper -> out]", "does not fit its main input"),
    ] {
        let built = build(wiring, &[]).await;
        let runtime = Scripted::new();
        let slot = built.slot("feed");
        let ledger = Arc::new(RunArgumentLedger::new(&built.plan, HashMap::new()).unwrap());
        let refused = execute_plan(
            &built.plan,
            runtime.clone() as Arc<dyn EngineRuntime>,
            HashMap::from([(
                slot.clone(),
                PlanInput::LiveReference {
                    reference_urn: "media:live;synthetic".to_string(),
                    selector: Vec::new(),
                },
            )]),
            HashMap::from([(slot.clone(), false)]),
            ledger,
            RunCallbacks::hearing_maps(MapReports::Unheard),
            Arc::new(RunControl::new()),
        )
        .await
        .expect_err("the cap cannot take the feed");
        let said = refused.to_string();
        assert!(said.contains(&format!("input '{slot}'")) && said.contains(rule), "{wiring}: {said}");
        assert_eq!(runtime.taps.load(Ordering::SeqCst), 0, "{wiring}: no device was opened");
        assert!(runtime.calls.lock().unwrap().is_empty(), "{wiring}: no step ran");
    }
}

// TEST7466: a stop that comes while the run is still starting closes each
// device feed the moment it is opened: the feed delivers nothing, the cap that
// reads it is given an empty stream and ends, and the run ends stopped, with
// the feed's end said.
#[tokio::test]
async fn test7466_a_stop_while_the_run_starts_closes_the_feed_as_it_opens() {
    let built = build("[feed -> listen -> out]", &["feed"]).await;
    let runtime = Scripted::new();
    let control = Arc::new(RunControl::new());
    assert_eq!(control.ask(RunAsk::Stop), RunAct::Stop);
    let (result, notes) = run_feed(
        &built,
        &runtime,
        "feed",
        br#"{"params":{"interval_ms":5,"item_bytes":8}}"#,
        control.clone(),
    )
    .await;
    let result = result.expect("a stopped run completes with what it has");
    assert_eq!(produced(&result, &built, "out").0, texts(&[""]), "the feed delivered nothing");
    assert_eq!(runtime.taps.load(Ordering::SeqCst), 1);
    let ends = feed_ends(&notes);
    assert_eq!(ends.len(), 1);
    assert_eq!(ends[0].1.items, 0);
    assert_eq!(control.outcome(false, false), RunOutcome::Stopped);
}

// TEST7467: a device feed two chains read is opened once: the first chain is
// streamed it and keeps its items as they are sent, and the other, waiting on
// it, is given them whole — the same items, in the same order.
#[tokio::test]
async fn test7467_a_device_feed_two_chains_read_is_one_feed() {
    let built = build("[feed -> listen -> heard][feed -> record -> kept]", &["feed"]).await;
    let runtime = Scripted::new();
    let (result, notes) = run_feed(
        &built,
        &runtime,
        "feed",
        br#"{"params":{"items":3,"interval_ms":0,"item_bytes":4}}"#,
        Arc::new(RunControl::new()),
    )
    .await;
    let result = result.expect("one feed reaches both readers");
    assert_eq!(produced(&result, &built, "heard").0, texts(&["0x4+1x4+2x4"]));
    assert_eq!(produced(&result, &built, "kept").0, texts(&["0x4+1x4+2x4"]), "the same items, in order");
    assert_eq!(runtime.taps.load(Ordering::SeqCst), 1, "opened once");
    let slot = built.slot("feed");
    assert_eq!(runtime.feeds.lock().unwrap().len(), 1, "streamed to one reader");
    let given = runtime.given.lock().unwrap().clone();
    assert!(given.contains(&(slot.clone(), "spool".to_string())), "the other is given it kept: {given:?}");
    assert_eq!(feed_ends(&notes).len(), 1);
}

// TEST1454: a live source mapped DIRECTLY is resolved BY THE HOST (13.2
// §Reference Media, host resolution): the executor opens the feed through
// the built-in capture dispatch — here the real `media:live;synthetic`
// backend — and dispatches one run per delivered item while the feed runs.
// The tap is registered with the runtime so a run stop can close it.
#[tokio::test]
async fn test1454_live_source_drives_a_map_host_side() {
    let built = build("[frames -> upper -> out]", &["frames"]).await;
    let runtime = Scripted::new();
    runtime.on("upper", |call| {
        let (_, items, _) = &call.inputs[0];
        value(format!("{}x{}", items[0][0], items[0].len()))
    });
    let announced: Arc<Mutex<Vec<(usize, u64)>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = announced.clone();
    let slot = built.slot("frames");
    let ledger = Arc::new(RunArgumentLedger::new(&built.plan, HashMap::new()).unwrap());
    let result = execute_plan(
        &built.plan,
        runtime.clone() as Arc<dyn EngineRuntime>,
        HashMap::from([(
            slot.clone(),
            PlanInput::LiveReference {
                reference_urn: "media:live;synthetic".to_string(),
                selector: br#"{"params":{"items":3,"interval_ms":0,"item_bytes":8}}"#.to_vec(),
            },
        )]),
        HashMap::from([(slot, true)]),
        ledger,
        RunCallbacks {
            foreach_items: Some(Arc::new(move |_token, items| {
                sink.lock().unwrap().extend(items.iter().map(|i| (i.body_index, i.item_byte_count)));
                Ok(())
            })),
            ..RunCallbacks::hearing_maps(MapReports::Unheard)
        },
        Arc::new(RunControl::new()),
    )
    .await
    .expect("a live source drives the map host-side");
    // One run per delivered item, with the feed's actual payload bytes (the
    // synthetic backend emits [i % 256; item_bytes]), collected in order.
    assert_eq!(produced(&result, &built, "out"), (texts(&["0x8", "1x8", "2x8"]), true));
    assert_eq!(*announced.lock().unwrap(), vec![(0, 8), (1, 8), (2, 8)]);
    assert_eq!(
        runtime.taps.load(Ordering::SeqCst),
        1,
        "the host must be able to close the feed on a run stop"
    );
}

// TEST24740: a run made with a camera, started again by this release, which has
// none, fails in the one text that says so, as its input's, with no step run
// and no feed opened — also when another input is a feed that would open.
#[tokio::test]
async fn test24740_a_run_given_a_camera_is_refused_before_anything_opens() {
    let built = build("[cam -> slow -> x][feed -> slow -> y][(x, other=y) -> pair -> p]", &["cam", "feed"]).await;
    let runtime = Scripted::new();
    let given = |reference_urn: &str| PlanInput::LiveReference {
        reference_urn: reference_urn.to_string(),
        selector: br#"{"params":{"items":3,"interval_ms":0,"item_bytes":8}}"#.to_vec(),
    };
    let (camera, other) = (built.slot("cam"), built.slot("feed"));
    let error = execute_plan(
        &built.plan,
        runtime.clone() as Arc<dyn EngineRuntime>,
        HashMap::from([
            (camera.clone(), given(crate::capture::WEBCAM_REFERENCE)),
            (other.clone(), given("media:live;synthetic")),
        ]),
        HashMap::from([(camera, true), (other, true)]),
        Arc::new(RunArgumentLedger::new(&built.plan, HashMap::new()).unwrap()),
        RunCallbacks::hearing_maps(MapReports::Unheard),
        Arc::new(RunControl::new()),
    )
    .await
    .err()
    .expect("a run on a camera is refused");
    assert_eq!(error.to_string(), crate::capture::NO_CAMERA);
    assert_eq!(error.attribution_class(), crate::failure::AttributionClass::Input);
    assert_eq!(runtime.taps.load(Ordering::SeqCst), 0, "no device is opened");
    assert!(runtime.segment_ops().is_empty(), "no step runs");
}

// TEST8976: a live input is said once, as what reads it starts: the run's note
// names the input it was given at and the live source, and the step it is
// sent to — a device's feed the host opened and a cartridge's own source
// alike — or the map whose items it is. How a device's feed ended is said
// after it.
#[tokio::test]
async fn test8976_a_live_input_is_said_once_as_it_is_read() {
    let cases = [
        ("[feed -> listen -> out]", false, "media:live;synthetic"),
        ("[feed -> listen -> out]", false, "media:live;probe"),
        ("[feed -> upper -> out]", true, "media:live;synthetic"),
    ];
    for (notation, by_map, reference_urn) in cases {
        let built = build(notation, &["feed"]).await;
        let runtime = Scripted::new();
        for op in ["listen", "upper"] {
            runtime.on(op, |_| value("read".to_string()));
        }
        let reader = built
            .plan
            .nodes
            .values()
            .find_map(|node| match &node.node_type {
                ExecutionNodeType::ForEach { token_id, .. } if by_map => Some(token_id.clone()),
                ExecutionNodeType::Cap { token_id, .. } if !by_map => Some(token_id.clone()),
                _ => None,
            })
            .expect("the plan has what reads the feed");
        let slot = built.slot("feed");
        let noted: Arc<Mutex<Vec<RunNote>>> = Arc::default();
        let sink = noted.clone();
        execute_plan(
            &built.plan,
            runtime.clone() as Arc<dyn EngineRuntime>,
            HashMap::from([(
                slot.clone(),
                PlanInput::LiveReference {
                    reference_urn: reference_urn.to_string(),
                    selector: br#"{"params":{"items":2,"interval_ms":0,"item_bytes":4}}"#.to_vec(),
                },
            )]),
            HashMap::from([(slot.clone(), true)]),
            Arc::new(RunArgumentLedger::new(&built.plan, HashMap::new()).unwrap()),
            RunCallbacks {
                note: Some(Arc::new(move |note| sink.lock().unwrap().push(note))),
                ..RunCallbacks::hearing_maps(MapReports::Unheard)
            },
            Arc::new(RunControl::new()),
        )
        .await
        .unwrap_or_else(|e| panic!("{notation} runs on {reference_urn}: {e}"));
        let noted = noted.lock().unwrap().clone();
        let live = RunNote::LiveInput { step_token_id: reader, input: slot, reference_urn: reference_urn.to_string() };
        assert_eq!(noted.first(), Some(&live), "{notation} on {reference_urn}: {noted:?}");
        let said = noted.iter().filter(|note| matches!(note, RunNote::LiveInput { .. })).count();
        assert_eq!(said, 1, "{notation} on {reference_urn} says it once: {noted:?}");
    }
}

// TEST8978: every step is reported started, as its progress 0, when it is
// sent its request, before anything it says of itself: a step whose
// cartridge reports no progress, as a live encoder does, is still shown
// running while it runs. A step in a map's body is its map's to report.
#[tokio::test(start_paused = true)]
async fn test8978_every_step_is_reported_started_when_it_is_sent() {
    let built = build("[doc -> split -> ws][ws -> slow -> out][doc -> upper -> u]", &[]).await;
    let seen: Arc<Mutex<Vec<(f32, String)>>> = Arc::default();
    let sink = seen.clone();
    let callbacks = RunCallbacks {
        step_progress: Some(Arc::new(move |p: f32, _cap: &str, token: &str| {
            sink.lock().unwrap().push((p, token.to_string()));
        })),
        ..RunCallbacks::hearing_maps(MapReports::Unheard)
    };
    run_with(&built, &Scripted::new(), &[("doc", Given::One("a b"))], callbacks).await.unwrap();
    let seen = seen.lock().unwrap().clone();
    for step in ["split", "upper"] {
        let token = built.token(step);
        let of_step: Vec<f32> = seen.iter().filter(|(_, t)| *t == token).map(|(p, _)| *p).collect();
        assert_eq!(of_step, vec![0.0], "{step} is reported started, once, and says nothing else: {seen:?}");
    }
    let slow = built.token("slow");
    assert!(seen.iter().all(|(_, t)| *t != slow), "a step in a map's body is not reported on its own: {seen:?}");
}

// TEST7440: a run's output given a live output is written to it: the output
// becomes a call of the live output's opener, fed what the output was of as
// one stream of its items and given the selector record under the output's
// reference, and the run keeps nothing for it; a binding the fabric's live
// output cannot take is refused before anything runs, naming the output; a
// failed output fails the run.
#[tokio::test]
async fn test7440_a_runs_output_given_a_live_output_is_written_to_it() {
    let built = build("[doc -> split -> words]", &[]).await;
    let runtime = Scripted::new();
    let written: Arc<Mutex<Vec<(Vec<String>, bool, Vec<(String, Vec<u8>)>)>>> = Arc::default();
    let sent = written.clone();
    runtime.on("send", move |call| {
        let (_, items, is_sequence) = &call.inputs[0];
        sent.lock().unwrap().push((
            items.iter().map(|item| String::from_utf8(item.clone()).unwrap()).collect(),
            *is_sequence,
            call.args.clone(),
        ));
        Reply {
            after: Duration::ZERO,
            result: Ok(Vec::new()),
        }
    });
    let socket = |selector: &[u8]| {
        HashMap::from([(
            built.output("words"),
            crate::orchestrator::LiveOutputBinding {
                reference_urn: SOCKET.to_string(),
                selector: selector.to_vec(),
            },
        )])
    };
    let registry = runtime.fabric_registry();
    let plan = crate::orchestrator::bind_live_outputs(&built.plan, &registry, &socket(br#"{"device":"port-9"}"#))
        .await
        .expect("the words are text, which the socket takes");
    let bound = Built {
        plan,
        names: built.names.clone(),
    };
    let result = run(&bound, &runtime, &[("doc", Given::One("one two three"))]).await.unwrap();
    assert_eq!(runtime.segment_ops(), vec![vec!["split".to_string(), "send".to_string()]], "pipelined from the route");
    let written = written.lock().unwrap().clone();
    assert_eq!(written.len(), 1, "one call writes the whole stream");
    assert_eq!(written[0].0, texts(&["one", "two", "three"]), "each item, in order");
    assert!(written[0].1, "as one stream of items");
    assert_eq!(written[0].2.len(), 1, "{:?}", written[0].2);
    assert!(same_media(&written[0].2[0].0, SOCKET), "the selector is given under the reference");
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&written[0].2[0].1).unwrap(),
        serde_json::json!({ "device": "port-9" })
    );
    assert!(result.terminal(&built.output("words")).is_none(), "the run keeps nothing for it");

    let unknown = crate::orchestrator::bind_live_outputs(
        &built.plan,
        &registry,
        &HashMap::from([(
            built.output("words"),
            crate::orchestrator::LiveOutputBinding {
                reference_urn: "media:live;speaker".to_string(),
                selector: Vec::new(),
            },
        )]),
    )
    .await
    .expect_err("no such live output");
    assert!(
        unknown.to_string().contains(&format!(
            "output '{}' cannot be written to live output 'media:live;speaker'",
            built.output("words")
        )) && unknown.to_string().contains("the fabric defines no live output of that reference"),
        "{unknown}"
    );
    let unread = crate::orchestrator::bind_live_outputs(&built.plan, &registry, &socket(b"port-9"))
        .await
        .expect_err("a selector is a selector record");
    assert!(unread.to_string().contains("live output 'media:live;socket'"), "{unread}");

    let failing = Scripted::new();
    failing.on("send", |_| failure(AttributionClass::Environment, "E_SOCKET", "live output 'media:live;socket': refused"));
    let plan = crate::orchestrator::bind_live_outputs(&built.plan, &registry, &socket(b"")).await.unwrap();
    let bound = Built {
        plan,
        names: built.names.clone(),
    };
    let failed = run(&bound, &failing, &[("doc", Given::One("one two"))])
        .await
        .expect_err("a failed output fails the run");
    assert!(failed.to_string().contains("live output 'media:live;socket': refused"), "{failed}");
}

// TEST7441: a live input the host opens for a map, and that a step reading
// a sequence whole also reads, is one feed: the map takes each item as it
// comes, the feed's items are kept as it runs, and the whole-reader, waiting
// on the map, is given that spool whole, the same items in the same order.
// The host opens the feed once, and no cartridge opens it again.
#[tokio::test]
async fn test7441_a_feed_a_map_and_a_whole_reader_share_is_one_feed() {
    let built = build("[frames -> upper -> out][frames -> join -> all]", &["frames"]).await;
    let runtime = Scripted::new();
    runtime.on("upper", |call| {
        let (_, items, _) = &call.inputs[0];
        value(format!("{}x{}", items[0][0], items[0].len()))
    });
    runtime.on("join", |call| {
        let (_, items, is_sequence) = &call.inputs[0];
        assert!(*is_sequence, "the whole-reader is given one sequence");
        value(items.iter().map(|item| format!("{}x{}", item[0], item.len())).collect::<Vec<_>>().join("+"))
    });
    let slot = built.slot("frames");
    let ledger = Arc::new(RunArgumentLedger::new(&built.plan, HashMap::new()).unwrap());
    let result = execute_plan(
        &built.plan,
        runtime.clone() as Arc<dyn EngineRuntime>,
        HashMap::from([(
            slot.clone(),
            PlanInput::LiveReference {
                reference_urn: "media:live;synthetic".to_string(),
                selector: br#"{"params":{"items":3,"interval_ms":0,"item_bytes":8}}"#.to_vec(),
            },
        )]),
        HashMap::from([(slot.clone(), true)]),
        ledger,
        RunCallbacks::hearing_maps(MapReports::Unheard),
        Arc::new(RunControl::new()),
    )
    .await
    .expect("one feed drives the map and is given whole to the whole-reader");
    assert_eq!(produced(&result, &built, "out"), (texts(&["0x8", "1x8", "2x8"]), true));
    assert_eq!(produced(&result, &built, "all").0, texts(&["0x8+1x8+2x8"]), "the same items, in order");
    assert_eq!(runtime.taps.load(Ordering::SeqCst), 1, "the host opened the feed once");
    let given = runtime.given.lock().unwrap().clone();
    assert!(
        given.iter().all(|(node, kind)| node != &slot || kind == "spool"),
        "no segment was handed the live reference to open again: {given:?}"
    );
}

/// A spool file of three CBOR byte-string items.
fn write_spool(path: &std::path::Path) {
    let mut bytes = Vec::new();
    for i in 0..3u8 {
        ciborium::ser::into_writer(
            &ciborium::Value::Bytes(format!("frame-{i}").into_bytes()),
            &mut bytes,
        )
        .unwrap();
    }
    std::fs::write(path, bytes).unwrap();
}

// TEST1456: an UNBOUNDED stream that ended (a live capture's content) is
// held on disk, never in memory. A map over it runs once per spooled item,
// with the item's real bytes; a step that runs once and reads it is handed
// the file, not its contents; and the run removes the spool when it ends.
#[tokio::test]
async fn test1456_a_spooled_value_drives_a_map_and_is_removed_at_the_end() {
    let dir = tempfile::tempdir().unwrap();
    let spool = dir.path().join("frames.spool");
    write_spool(&spool);
    let built = build("[doc -> split -> frames][frames -> upper -> out][frames -> join -> all]", &[]).await;
    let runtime = Scripted::new();
    let path = spool.clone();
    runtime.on("split", move |_| Reply {
        after: Duration::ZERO,
        result: Ok(vec![("", Emit::Spooled(path.clone()))]),
    });
    let announced: Arc<Mutex<Vec<u64>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = announced.clone();
    let result = run_with(
        &built,
        &runtime,
        &[("doc", Given::One("doc"))],
        RunCallbacks {
            foreach_items: Some(Arc::new(move |_token, items| {
                sink.lock().unwrap().extend(items.iter().map(|i| i.item_byte_count));
                Ok(())
            })),
            ..RunCallbacks::hearing_maps(MapReports::Unheard)
        },
    )
    .await
    .expect("a spooled value drives the map");
    assert_eq!(
        produced(&result, &built, "out"),
        (texts(&["FRAME-0", "FRAME-1", "FRAME-2"]), true)
    );
    assert_eq!(*announced.lock().unwrap(), vec![7, 7, 7]);
    assert_eq!(produced(&result, &built, "all").0, texts(&["frame-0+frame-1+frame-2"]));
    // `join` was handed the spool itself.
    let split = built.step("split");
    assert!(runtime
        .given
        .lock()
        .unwrap()
        .contains(&(split, "spool".to_string())));
    assert!(!spool.exists(), "spool files are removed when the run ends");
}

// TEST1459: with transient capture ON, a spooled value belongs to the
// runtime's transient store — its lifetime is the store's, and the run does
// NOT remove it.
#[tokio::test]
async fn test1459_transient_capture_owns_spooled_values() {
    let dir = tempfile::tempdir().unwrap();
    let spool = dir.path().join("frames.spool");
    write_spool(&spool);
    let built = build("[doc -> split -> frames][frames -> upper -> out]", &[]).await;
    let runtime = Scripted::with(MapFailurePolicy::Fail, false, Some(dir.path().to_path_buf()));
    let path = spool.clone();
    runtime.on("split", move |_| Reply {
        after: Duration::ZERO,
        result: Ok(vec![("", Emit::Spooled(path.clone()))]),
    });
    let result = run(&built, &runtime, &[("doc", Given::One("doc"))]).await.unwrap();
    assert_eq!(produced(&result, &built, "out").0.len(), 3);
    assert!(spool.exists(), "the transient store owns the file");
}

// TEST1460: a segment that records the SAME node both on disk and in memory
// is refused: one node, one truth. (This is the breach that once ran a whole
// capture as zero bodies — the empty in-memory entry was read, the spool
// ignored.)
#[tokio::test]
async fn test1460_a_node_recorded_on_disk_and_in_memory_is_refused() {
    /// The scripted runtime, lying about one segment.
    struct Duplicating(Arc<Scripted>);
    #[async_trait]
    impl EngineRuntime for Duplicating {
        async fn segment_switch(
            &self,
            graph: &ResolvedGraph,
        ) -> Result<Arc<crate::bifaci::relay_switch::RelaySwitch>, ExecutionError> {
            self.0.segment_switch(graph).await
        }
        async fn activity_timeout_secs(&self, graph: &ResolvedGraph) -> Result<u64, ExecutionError> {
            self.0.activity_timeout_secs(graph).await
        }
        fn fabric_registry(&self) -> Arc<FabricRegistry> {
            self.0.fabric_registry()
        }
        async fn map_failure_policy(&self) -> Result<MapFailurePolicy, ExecutionError> {
            self.0.map_failure_policy().await
        }
        async fn run_segment(
            &self,
            graph: &ResolvedGraph,
            initial_inputs: HashMap<String, PlanInput>,
            initial_is_sequence: HashMap<String, bool>,
            initial_labels: HashMap<String, crate::MediaUrn>,
            cap_arguments: &HashMap<String, Vec<(String, Vec<u8>)>>,
            progress_fn: Option<&CapProgressFn>,
            step_progress_fn: Option<&CapStepProgressFn>,
            log_fn: Option<&PipelineLogFn>,
            note_fn: Option<&crate::orchestrator::RunNoteFn>,
            body_coordinate: Option<ForEachBodyCoordinate>,
            stall_tracker: Option<Arc<PipelineProgressTracker>>,
            persist_sinks: &HashSet<String>,
            cancel: &RunCancel,
        ) -> Result<SegmentOutput, ExecutionError> {
            let mut out = self
                .0
                .run_segment(
                    graph,
                    initial_inputs,
                    initial_is_sequence,
                    initial_labels,
                    cap_arguments,
                    progress_fn,
                    step_progress_fn,
                    log_fn,
                    note_fn,
                    body_coordinate,
                    stall_tracker,
                    persist_sinks,
                    cancel,
                )
                .await?;
            for node in out.node_spool.keys() {
                out.node_data.insert(node.clone(), Vec::new());
            }
            Ok(out)
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let spool = dir.path().join("frames.spool");
    write_spool(&spool);
    let built = build("[doc -> split -> frames][frames -> upper -> out]", &[]).await;
    let scripted = Scripted::new();
    let path = spool.clone();
    scripted.on("split", move |_| Reply {
        after: Duration::ZERO,
        result: Ok(vec![("", Emit::Spooled(path.clone()))]),
    });
    let slot = built.slot("doc");
    let ledger = Arc::new(RunArgumentLedger::new(&built.plan, HashMap::new()).unwrap());
    let error = execute_plan(
        &built.plan,
        Arc::new(Duplicating(scripted.clone())) as Arc<dyn EngineRuntime>,
        HashMap::from([(slot.clone(), PlanInput::Bytes(b"doc".to_vec()))]),
        HashMap::from([(slot, false)]),
        ledger,
        RunCallbacks::hearing_maps(MapReports::Unheard),
        Arc::new(RunControl::new()),
    )
    .await
    .unwrap_err();
    let message = error.to_string();
    assert!(
        message.contains("is recorded both on disk and in memory"),
        "the breach is named: {message}"
    );
    assert!(scripted.runs_of("upper").is_empty(), "nothing ran on either reading");
}

// TEST12788: a runtime that persists terminals is given exactly the plan's
// terminals to persist — a step that is not a machine output is not — and
// what it wrote is what the terminal holds: paths, no items. Inside a map
// every run's files are the terminal's, in item order.
#[tokio::test]
async fn test12788_terminals_are_persisted_and_nothing_else_is() {
    let built = build("[doc -> split -> ws][ws -> upper -> out][doc -> exclaim -> e]", &[]).await;
    let runtime = Scripted::with(MapFailurePolicy::Fail, true, None);
    let result = run(&built, &runtime, &[("doc", Given::One("a b"))]).await.unwrap();
    let saved = |name: &str| {
        let produced = result.terminal(&built.output(name)).unwrap().produced().unwrap();
        assert!(produced.items.is_empty(), "the data is where the writer put it");
        produced
            .writer_results
            .iter()
            .flat_map(|writer| writer.saved_paths.clone())
            .collect::<Vec<String>>()
    };
    assert_eq!(saved("out"), texts(&["saved:A", "saved:B"]));
    assert_eq!(saved("e"), texts(&["saved:a b!"]));
    assert!(result.terminal(&built.output("out")).unwrap().produced().unwrap().is_sequence);
    // The words themselves were read by the map from memory: not a terminal.
    assert_eq!(runtime.runs_of("upper").len(), 2);
    // Each run's saved files are on its body outcome.
    let mut per_run: Vec<(usize, Vec<String>)> = result
        .body_outcomes
        .iter()
        .map(|outcome| (outcome.body_index, outcome.saved_paths.clone()))
        .collect();
    per_run.sort();
    assert_eq!(per_run, vec![(0, texts(&["saved:A"])), (1, texts(&["saved:B"]))]);
}

// TEST12874: a map's persisted files are the terminal's in ITEM order when its
// runs finish in the reverse order. A host lists, titles and numbers a run's
// outputs in the order the terminal gives them ("long · 1", "long · 2", …), so
// a completion-ordered terminal listed page 2 before page 1.
#[tokio::test(start_paused = true)]
async fn test12874_persisted_map_files_are_in_item_order_whatever_finishes_first() {
    let built = build("[doc -> split -> ws][ws -> upper -> out]", &[]).await;
    let runtime = Scripted::with(MapFailurePolicy::Fail, true, None);
    runtime.on("upper", |call| {
        let text = call.main();
        let delay = match text.as_str() {
            "one" => 30,
            "two" => 20,
            _ => 10,
        };
        after(Duration::from_secs(delay), value(text.to_uppercase()))
    });
    let result = run(&built, &runtime, &[("doc", Given::One("one two three"))]).await.unwrap();
    let produced = result.terminal(&built.output("out")).unwrap().produced().unwrap();
    let saved: Vec<String> = produced
        .writer_results
        .iter()
        .flat_map(|writer| writer.saved_paths.clone())
        .collect();
    assert_eq!(saved, texts(&["saved:ONE", "saved:TWO", "saved:THREE"]));
}

// ---------------------------------------------------------------------------
// Labels: a run on in-process handlers
// ---------------------------------------------------------------------------

/// JSON of any shape: a declared output that says neither list nor record.
const ANY_JSON: &str = "media:enc=utf8;fmt=json;?list;?record";
/// Gives JSON of a shape it says when it knows it.
const SHAPE: &str = r#"cap:in="media:enc=utf8;fmt=json";shape;out="media:enc=utf8;fmt=json;?list;?record""#;
/// Passes on what it is given.
const PASS: &str = r#"cap:effect=none;in="media:enc=utf8;fmt=json;?list;?record";pass;out="media:enc=utf8;fmt=json;?list;?record""#;

/// A cap of the label tests, with its main input read from stdin.
fn json_cap(urn: &str, op: &str) -> Cap {
    let cap_urn = CapUrn::from_string(urn).unwrap();
    let (input, out) = (cap_urn.in_spec().to_string(), cap_urn.out_spec().to_string());
    let mut cap = Cap::new(cap_urn, op.to_string(), vec![op.to_string()]);
    cap.args.push(CapArg::new(input.clone(), "input", true, vec![ArgSource::Stdin { stdin: input }]));
    cap.outputs = vec![CapOutput::new(out, "output", "out".to_string())];
    cap
}

/// Answers `[{"a":1}]` on the shape cap. It states `label`, or — given `lie` —
/// opens its stream with `lie` whatever its cap declares, as a cartridge that
/// does not hold its labels to its cap would.
#[derive(Debug)]
struct Shape {
    label: Option<crate::MediaUrn>,
    lie: Option<&'static str>,
}

#[async_trait]
impl crate::bifaci::in_process_host::FrameHandler for Shape {
    async fn handle_request(
        &self,
        _cap_urn: &str,
        mut input: tokio::sync::mpsc::UnboundedReceiver<crate::Frame>,
        output: crate::bifaci::in_process_host::ResponseWriter,
        _peer: Arc<dyn crate::PeerInvoker>,
        _network: crate::bifaci::policy::NetworkAccess,
    ) {
        use crate::bifaci::frame::{Frame, MessageId};
        if let Err(e) = crate::bifaci::in_process_host::accumulate_input(&mut input).await {
            return output.emit_error("ACCUMULATE_ERROR", &e);
        }
        let data = br#"[{"a":1}]"#;
        match self.lie {
            None => output.emit_response(self.label.as_ref(), data),
            Some(lie) => {
                let mut payload = Vec::new();
                ciborium::into_writer(&ciborium::Value::Bytes(data.to_vec()), &mut payload).unwrap();
                let checksum = Frame::compute_checksum(&payload);
                output.send(Frame::stream_start(MessageId::Uint(0), "result".to_string(), lie.to_string(), Some(false)));
                output.send(Frame::chunk(MessageId::Uint(0), "result".to_string(), 0, payload, 0, checksum));
                output.send(Frame::stream_end(MessageId::Uint(0), "result".to_string(), 1));
                output.send(Frame::end_ok(MessageId::Uint(0), None));
            }
        }
    }
}

/// Passes on what it is given, stating no label.
#[derive(Debug)]
struct Pass;

#[async_trait]
impl crate::bifaci::in_process_host::FrameHandler for Pass {
    async fn handle_request(
        &self,
        _cap_urn: &str,
        mut input: tokio::sync::mpsc::UnboundedReceiver<crate::Frame>,
        output: crate::bifaci::in_process_host::ResponseWriter,
        _peer: Arc<dyn crate::PeerInvoker>,
        _network: crate::bifaci::policy::NetworkAccess,
    ) {
        match crate::bifaci::in_process_host::accumulate_input(&mut input).await {
            Ok((args, meta)) => {
                let data: Vec<u8> = args.iter().flat_map(|a| a.value.clone()).collect();
                output.emit_response_with_meta(None, &data, meta);
            }
            Err(e) => output.emit_error("ACCUMULATE_ERROR", &e),
        }
    }
}

/// A runtime whose one switch hosts the shape and pass handlers in process.
struct InProcess {
    registry: Arc<FabricRegistry>,
    switch: Arc<crate::bifaci::relay_switch::RelaySwitch>,
}

impl InProcess {
    async fn new(shape: Shape) -> Arc<Self> {
        use crate::bifaci::io::{FrameReader, FrameWriter};
        use crate::bifaci::local_socket::UnixStream;
        use tokio::io::{BufReader, BufWriter};
        let registry = FabricRegistry::new_for_test();
        registry.add_caps_to_cache(vec![json_cap(SHAPE, "shape"), json_cap(PASS, "pass")]).expect("the registry cache holds the test caps");
        let registry = Arc::new(registry);
        let host = crate::bifaci::in_process_host::InProcessCartridgeHost::new(
            crate::bifaci::in_process_host::InProcessHostIdentity::for_test("labels"),
            vec![
                ("shape".to_string(), vec![json_cap(SHAPE, "shape")], Arc::new(shape) as _),
                ("pass".to_string(), vec![json_cap(PASS, "pass")], Arc::new(Pass) as _),
            ],
        );
        let (host_sock, slave_local_sock) = UnixStream::pair().unwrap();
        let (slave_sock, switch_sock) = UnixStream::pair().unwrap();
        let (host_read, host_write) = host_sock.into_split();
        tokio::spawn(async move { host.run(host_read, host_write).await });
        let (slave_local_read, slave_local_write) = slave_local_sock.into_split();
        let slave = crate::bifaci::relay::RelaySlave::new(slave_local_read, slave_local_write);
        let (slave_read, slave_write) = slave_sock.into_split();
        tokio::spawn(async move {
            let reader = FrameReader::new(BufReader::new(slave_read));
            let writer = FrameWriter::new(BufWriter::new(slave_write));
            slave.run(reader, writer, None).await
        });
        let switch = Arc::new(
            crate::bifaci::relay_switch::RelaySwitch::new(
                vec![("labels".to_string(), switch_sock)],
                registry.clone(),
                crate::bifaci::policy::HostPolicy::new(crate::bifaci::policy::NetworkPolicy::Full),
            )
            .await
            .unwrap(),
        );
        switch.start_background_pump();
        Arc::new(Self { registry, switch })
    }
}

#[async_trait]
impl EngineRuntime for InProcess {
    async fn segment_switch(
        &self,
        _graph: &ResolvedGraph,
    ) -> Result<Arc<crate::bifaci::relay_switch::RelaySwitch>, ExecutionError> {
        Ok(self.switch.clone())
    }

    async fn activity_timeout_secs(&self, _graph: &ResolvedGraph) -> Result<u64, ExecutionError> {
        Ok(30)
    }

    fn fabric_registry(&self) -> Arc<FabricRegistry> {
        self.registry.clone()
    }

    async fn map_failure_policy(&self) -> Result<MapFailurePolicy, ExecutionError> {
        Ok(MapFailurePolicy::Fail)
    }
}

/// Run `[doc -> shape -> s][s -> pass -> out]` on `runtime`, given a JSON list
/// of records it is told only is JSON.
async fn run_shape_then_pass(runtime: Arc<InProcess>) -> (Result<PipelineResult, ExecutionError>, String) {
    let notation = format!("[shape {SHAPE}][pass {PASS}][doc -> shape -> s][s -> pass -> out]");
    let (machine, names) = parse_machine_with_node_names_async(&notation, &runtime.registry).await.unwrap();
    let strand = &machine.strands()[0];
    let names: HashMap<String, NodeId> = names[0].clone();
    let doc = names["doc"];
    let inputs: HashMap<NodeId, crate::planner::AnchorInput> = [(
        doc,
        crate::planner::AnchorInput {
            cardinality: InputCardinality::Single,
            media: strand.node_urn(doc).clone(),
        },
    )]
    .into();
    let plan = MachinePlanBuilder::new(runtime.registry.clone())
        .build_plan_from_machine_strand_for_run("labels", strand, &inputs)
        .await
        .unwrap();
    let ledger = Arc::new(RunArgumentLedger::new(&plan, HashMap::new()).expect("ledger"));
    let result = execute_plan(
        &plan,
        runtime as Arc<dyn EngineRuntime>,
        [(format!("input_slot_{doc}"), PlanInput::Bytes(br#"[{"a":1}]"#.to_vec()))].into(),
        [(format!("input_slot_{doc}"), false)].into(),
        ledger,
        RunCallbacks::hearing_maps(MapReports::Unheard),
        Arc::new(RunControl::new()),
    )
    .await;
    (result, format!("output_{}", names["out"]))
}

// TEST8434: what a step states it gave is carried on as the value's type, to
// the next step and to the run's result. A declared step whose output is JSON
// of any shape states it gave a JSON list of records; the effect=none step
// after it passes that on, so the run's terminal holds a JSON list of records
// — where the plan, from the declarations alone, can say only "JSON of any
// shape". A step that opens its stream with a label outside its declared
// output fails the run as an effect-contract violation.
#[tokio::test]
async fn test8434_a_stated_label_is_carried_to_the_runs_result() {
    let list_of_records = crate::MediaUrn::from_string("media:enc=utf8;fmt=json;list;record").unwrap();
    let runtime = InProcess::new(Shape { label: Some(list_of_records.clone()), lie: None }).await;
    let (result, out) = run_shape_then_pass(runtime).await;
    let result = result.expect("the run completes");
    let terminal = result.terminal(&out).and_then(|t| t.produced()).expect("the output is produced");
    let held = crate::MediaUrn::from_string(&terminal.media_urn).unwrap();
    assert!(held.is_equivalent(&list_of_records), "the terminal holds {held}");
    assert_eq!(terminal.items[0].data, br#"[{"a":1}]"#);
    let plan_type = crate::MediaUrn::from_string(ANY_JSON).unwrap();
    assert!(!plan_type.is_equivalent(&held), "the plan alone says less: {plan_type}");

    // Stating nothing, the step gives what it declares, and so does the run.
    let runtime = InProcess::new(Shape { label: None, lie: None }).await;
    let (result, out) = run_shape_then_pass(runtime).await;
    let result = result.expect("the run completes");
    let terminal = result.terminal(&out).and_then(|t| t.produced()).unwrap();
    assert!(crate::MediaUrn::from_string(&terminal.media_urn).unwrap().is_equivalent(&plan_type));

    // A label outside the declared output is a lie the run does not carry.
    let runtime = InProcess::new(Shape { label: None, lie: Some("media:enc=utf8;fmt=yaml") }).await;
    match run_shape_then_pass(runtime).await.0 {
        Err(ExecutionError::StepFailed { source, .. }) => match *source {
            ExecutionError::EffectContractViolation { actual, .. } => {
                assert_eq!(actual, "media:enc=utf8;fmt=yaml")
            }
            other => panic!("expected an effect-contract violation, got {other:?}"),
        },
        other => panic!("expected the run to fail, got {other:?}"),
    }
}

// TEST8088: a live feed's gap is said where it opened: what the feed of each
// input dropped at its capture edge since last asked, once; a source that is
// no live feed, or dropped nothing more, says nothing.
#[test]
fn test8088_a_feed_gap_is_said_once_where_it_opened() {
    let nodes = vec!["camera".to_string(), "pages".to_string(), "mic".to_string()];
    let mut said = vec![0u64; 3];
    assert_eq!(
        feed_gaps_since(&nodes, &mut said, &[Some(2), None, Some(0)]),
        vec![("camera".to_string(), 2)],
        "two dropped before the item about to run"
    );
    assert_eq!(feed_gaps_since(&nodes, &mut said, &[Some(2), None, Some(0)]), vec![], "said once");
    assert_eq!(
        feed_gaps_since(&nodes, &mut said, &[Some(3), None, Some(4)]),
        vec![("camera".to_string(), 1), ("mic".to_string(), 4)],
        "each input's new gap, by its own count"
    );
}

// ---------------------------------------------------------------------------
// Device feeds on the wire: a run on an in-process handler
// ---------------------------------------------------------------------------

/// What a handler of a feed cap was sent, frame by frame.
#[derive(Debug, Default, Clone)]
struct Heard {
    /// The stream's label, whether it was unbounded, and its STREAM_START meta.
    start: Option<(String, bool, Option<crate::StreamMeta>)>,
    /// Each CHUNK's meta, in order.
    chunks: Vec<Option<crate::StreamMeta>>,
    /// Whether the stream ended, and the request.
    stream_ended: bool,
    ended: bool,
}

/// Answers how many items it was sent, once its input ends.
#[derive(Debug)]
struct Counting(Arc<Mutex<Heard>>);

#[async_trait]
impl crate::bifaci::in_process_host::FrameHandler for Counting {
    async fn handle_request(
        &self,
        _cap_urn: &str,
        mut input: tokio::sync::mpsc::UnboundedReceiver<crate::Frame>,
        output: crate::bifaci::in_process_host::ResponseWriter,
        _peer: Arc<dyn crate::PeerInvoker>,
        _network: crate::bifaci::policy::NetworkAccess,
    ) {
        use crate::bifaci::frame::FrameType;
        while let Some(frame) = input.recv().await {
            let mut heard = self.0.lock().unwrap();
            match frame.frame_type {
                FrameType::StreamStart => {
                    heard.start = Some((frame.media_urn.clone().unwrap_or_default(), frame.is_unbounded(), frame.meta.clone()))
                }
                FrameType::Chunk => heard.chunks.push(frame.meta.clone()),
                FrameType::StreamEnd => heard.stream_ended = true,
                FrameType::End => {
                    heard.ended = true;
                    break;
                }
                _ => {}
            }
        }
        let count = self.0.lock().unwrap().chunks.len();
        output.emit_response(None, format!("{count} items").as_bytes());
    }
}

/// Grants the sender of `chunk` one credit for having consumed it.
fn consumed(chunk: &crate::Frame, output: &crate::bifaci::in_process_host::ResponseWriter) {
    output.send(crate::Frame::credit(
        chunk.id.clone(),
        chunk.stream_id.clone(),
        1,
        crate::bifaci::frame::CreditDirection::Request,
    ));
}

/// What [`Counting`] does, starting only after `delay`, as a cartridge that is
/// not running yet does, and granting credit for each chunk it consumes.
#[derive(Debug)]
struct Late {
    heard: Arc<Mutex<Heard>>,
    delay: Duration,
    window: Arc<tokio::sync::Semaphore>,
}

#[async_trait]
impl crate::bifaci::in_process_host::FrameHandler for Late {
    async fn handle_request(
        &self,
        _cap_urn: &str,
        mut input: tokio::sync::mpsc::UnboundedReceiver<crate::Frame>,
        output: crate::bifaci::in_process_host::ResponseWriter,
        _peer: Arc<dyn crate::PeerInvoker>,
        _network: crate::bifaci::policy::NetworkAccess,
    ) {
        use crate::bifaci::frame::FrameType;
        tokio::time::sleep(self.delay).await;
        while let Some(frame) = input.recv().await {
            match frame.frame_type {
                FrameType::Chunk => {
                    self.heard.lock().unwrap().chunks.push(frame.meta.clone());
                    self.window.add_permits(1);
                    consumed(&frame, &output);
                }
                FrameType::End => break,
                _ => {}
            }
        }
        output.emit_response(None, b"heard");
    }
}

/// Sends each chunk of its input on, waiting for `window` as a cartridge waits
/// for credit, and consumes the next only once it has.
#[derive(Debug)]
struct Relaying {
    window: Arc<tokio::sync::Semaphore>,
}

#[async_trait]
impl crate::bifaci::in_process_host::FrameHandler for Relaying {
    async fn handle_request(
        &self,
        _cap_urn: &str,
        mut input: tokio::sync::mpsc::UnboundedReceiver<crate::Frame>,
        output: crate::bifaci::in_process_host::ResponseWriter,
        _peer: Arc<dyn crate::PeerInvoker>,
        _network: crate::bifaci::policy::NetworkAccess,
    ) {
        use crate::bifaci::frame::FrameType;
        let id = || crate::MessageId::Uint(0);
        let mut chunks = 0;
        while let Some(mut frame) = input.recv().await {
            match frame.frame_type {
                FrameType::StreamStart => output.send(crate::Frame::stream_start_unbounded(
                    id(),
                    "relayed".to_string(),
                    "media:feed-frames;relayed".to_string(),
                    Some(true),
                )),
                FrameType::Chunk => {
                    self.window.acquire().await.unwrap().forget();
                    consumed(&frame, &output);
                    frame.stream_id = Some("relayed".to_string());
                    output.send(frame);
                    chunks += 1;
                }
                FrameType::End => break,
                _ => {}
            }
        }
        output.send(crate::Frame::stream_end(id(), "relayed".to_string(), chunks));
        output.send(crate::Frame::end_ok(id(), None));
    }
}

/// Fails its request at once, reading nothing of its input.
#[derive(Debug)]
struct Refusing;

#[async_trait]
impl crate::bifaci::in_process_host::FrameHandler for Refusing {
    async fn handle_request(
        &self,
        _cap_urn: &str,
        _input: tokio::sync::mpsc::UnboundedReceiver<crate::Frame>,
        output: crate::bifaci::in_process_host::ResponseWriter,
        _peer: Arc<dyn crate::PeerInvoker>,
        _network: crate::bifaci::policy::NetworkAccess,
    ) {
        output.emit_error("REFUSED", "this cap takes nothing today");
    }
}

/// A runtime whose one switch hosts `listen` and `record` in process, keeping
/// the taps the host opens and the requests live inputs reach.
struct Fed {
    registry: Arc<FabricRegistry>,
    switch: Arc<crate::bifaci::relay_switch::RelaySwitch>,
    flows: Arc<crate::orchestrator::run_flow::RunFlowRegistry>,
    recorder: crate::orchestrator::run_flow::FlowRecorder,
    taps: Mutex<Vec<crate::bifaci::live_feed::LiveFeedHandle>>,
}

impl Fed {
    async fn new(heard: Arc<Mutex<Heard>>) -> Arc<Self> {
        Self::with_record(heard.clone(), Arc::new(Counting(heard))).await
    }

    /// One whose `listen` starts after `delay`, fed by a `relay` that sends it
    /// no more than one credit window ahead of what it consumed.
    async fn with_late_listen(heard: Arc<Mutex<Heard>>, delay: Duration) -> Arc<Self> {
        let window = Arc::new(tokio::sync::Semaphore::new(crate::bifaci::frame::DEFAULT_INITIAL_CREDIT as usize));
        let listen = Late { heard: heard.clone(), delay, window: window.clone() };
        Self::with(Arc::new(listen), Arc::new(Counting(heard)), Arc::new(Relaying { window })).await
    }

    /// One whose `record` is `record`.
    async fn with_record(
        heard: Arc<Mutex<Heard>>,
        record: Arc<dyn crate::bifaci::in_process_host::FrameHandler>,
    ) -> Arc<Self> {
        let window = Arc::new(tokio::sync::Semaphore::new(crate::bifaci::frame::DEFAULT_INITIAL_CREDIT as usize));
        Self::with(Arc::new(Counting(heard)), record, Arc::new(Relaying { window })).await
    }

    async fn with(
        listen: Arc<dyn crate::bifaci::in_process_host::FrameHandler>,
        record: Arc<dyn crate::bifaci::in_process_host::FrameHandler>,
        relay: Arc<dyn crate::bifaci::in_process_host::FrameHandler>,
    ) -> Arc<Self> {
        use crate::bifaci::io::{FrameReader, FrameWriter};
        use crate::bifaci::local_socket::UnixStream;
        use tokio::io::{BufReader, BufWriter};
        let mut relay_cap = frames_cap(RELAY, "relay", true, true);
        relay_cap.outputs[0].is_sequence = true;
        relay_cap.outputs[0].streaming = true;
        let caps = vec![frames_cap(LISTEN, "listen", true, true), frames_cap(RECORD, "record", true, false), relay_cap];
        let registry = FabricRegistry::new_for_test();
        registry.add_caps_to_cache(caps.clone()).expect("the registry cache holds the feed caps");
        let registry = Arc::new(registry);
        let host = crate::bifaci::in_process_host::InProcessCartridgeHost::new(
            crate::bifaci::in_process_host::InProcessHostIdentity::for_test("feeds"),
            vec![
                ("listen".to_string(), vec![caps[0].clone()], listen),
                ("record".to_string(), vec![caps[1].clone()], record),
                ("relay".to_string(), vec![caps[2].clone()], relay),
            ],
        );
        let (host_sock, slave_local_sock) = UnixStream::pair().unwrap();
        let (slave_sock, switch_sock) = UnixStream::pair().unwrap();
        let (host_read, host_write) = host_sock.into_split();
        tokio::spawn(async move { host.run(host_read, host_write).await });
        let (slave_local_read, slave_local_write) = slave_local_sock.into_split();
        let slave = crate::bifaci::relay::RelaySlave::new(slave_local_read, slave_local_write);
        let (slave_read, slave_write) = slave_sock.into_split();
        tokio::spawn(async move {
            let reader = FrameReader::new(BufReader::new(slave_read));
            let writer = FrameWriter::new(BufWriter::new(slave_write));
            slave.run(reader, writer, None).await
        });
        let switch = Arc::new(
            crate::bifaci::relay_switch::RelaySwitch::new(
                vec![("feeds".to_string(), switch_sock)],
                registry.clone(),
                crate::bifaci::policy::HostPolicy::new(crate::bifaci::policy::NetworkPolicy::Full),
            )
            .await
            .unwrap(),
        );
        switch.start_background_pump();
        let flows = Arc::new(crate::orchestrator::run_flow::RunFlowRegistry::new());
        let recorder = crate::orchestrator::run_flow::FlowRecorder::new("feeds".to_string(), flows.clone());
        Arc::new(Self { registry, switch, flows, recorder, taps: Mutex::new(Vec::new()) })
    }

    /// A stop, as a host makes one: close every tap it opened, then await
    /// the requests the run's live inputs reach.
    async fn stop(&self) -> Result<crate::bifaci::live_feed::StopInputsOutcome, crate::bifaci::live_feed::StopInputsError> {
        let closed = {
            let mut taps = self.taps.lock().unwrap();
            taps.iter().for_each(|tap| tap.close());
            let closed = taps.len() as u64;
            taps.clear();
            closed
        };
        let requests = self.flows.take_live_inputs();
        crate::bifaci::live_feed::stop_feed_requests(&self.switch, &requests, closed, Duration::from_secs(10)).await
    }
}

#[async_trait]
impl EngineRuntime for Fed {
    async fn segment_switch(
        &self,
        _graph: &ResolvedGraph,
    ) -> Result<Arc<crate::bifaci::relay_switch::RelaySwitch>, ExecutionError> {
        Ok(self.switch.clone())
    }

    async fn activity_timeout_secs(&self, _graph: &ResolvedGraph) -> Result<u64, ExecutionError> {
        Ok(30)
    }

    fn flow_observer(&self) -> Option<&dyn crate::orchestrator::stream_io::FlowObserver> {
        Some(&self.recorder)
    }

    fn on_host_feed_open(&self, handle: &crate::bifaci::live_feed::LiveFeedHandle) {
        self.taps.lock().unwrap().push(handle.clone());
    }

    fn fabric_registry(&self) -> Arc<FabricRegistry> {
        self.registry.clone()
    }

    async fn map_failure_policy(&self) -> Result<MapFailurePolicy, ExecutionError> {
        Ok(MapFailurePolicy::Fail)
    }
}

/// Run `[feed -> <op> -> out]` on `runtime`, given the synthetic device feed
/// with `selector`: the run's result and the node its output is at.
async fn run_fed(runtime: Arc<Fed>, op: &str, selector: &str) -> (Result<PipelineResult, ExecutionError>, String) {
    let notation = format!("[listen {LISTEN}][record {RECORD}][relay {RELAY}][feed -> {op} -> out]");
    let (machine, names) = parse_machine_with_node_names_async(&notation, &runtime.registry).await.unwrap();
    let strand = &machine.strands()[0];
    let names: HashMap<String, NodeId> = names[0].clone();
    let feed = names["feed"];
    let inputs: HashMap<NodeId, crate::planner::AnchorInput> = [(
        feed,
        crate::planner::AnchorInput { cardinality: InputCardinality::Sequence, media: strand.node_urn(feed).clone() },
    )]
    .into();
    let plan = MachinePlanBuilder::new(runtime.registry.clone())
        .build_plan_from_machine_strand_for_run("feeds", strand, &inputs)
        .await
        .unwrap();
    let ledger = Arc::new(RunArgumentLedger::new(&plan, HashMap::new()).expect("ledger"));
    let slot = format!("input_slot_{feed}");
    let result = execute_plan(
        &plan,
        runtime as Arc<dyn EngineRuntime>,
        [(
            slot.clone(),
            PlanInput::LiveReference { reference_urn: "media:live;synthetic".to_string(), selector: selector.as_bytes().to_vec() },
        )]
        .into(),
        [(slot, true)].into(),
        ledger,
        RunCallbacks::hearing_maps(MapReports::Unheard),
        Arc::new(RunControl::new()),
    )
    .await;
    (result, format!("output_{}", names["out"]))
}

fn meta_count(meta: &crate::StreamMeta, key: &str) -> Option<u64> {
    match meta.get(key) {
        Some(ciborium::Value::Integer(n)) => u64::try_from(*n).ok(),
        _ => None,
    }
}

// TEST7454: on the wire, a cap that streams its main input is sent a host
// feed as one UNBOUNDED stream labelled with the feed's content, the device's
// stream meta on STREAM_START and each item's own meta (seq, pts_us,
// capture_ts_us) on its chunk; the stream ends when the feed does, and the
// request is recorded as host-fed, never as feed-bearing. One that does not
// stream is sent the same items as one bounded sequence.
#[tokio::test]
async fn test7454_a_host_feed_is_an_ordinary_input_stream_on_the_wire() {
    for (op, unbounded) in [("listen", true), ("record", false)] {
        let heard = Arc::new(Mutex::new(Heard::default()));
        let runtime = Fed::new(heard.clone()).await;
        let (result, out) =
            run_fed(runtime.clone(), op, r#"{"params":{"items":3,"interval_ms":1,"item_bytes":8}}"#).await;
        let result = result.unwrap_or_else(|e| panic!("{op}: {e}"));
        let terminal = result.terminal(&out).and_then(|t| t.produced()).expect("the output is produced");
        assert_eq!(terminal.items[0].data, b"3 items", "{op}");
        let heard = heard.lock().unwrap().clone();
        let (label, was_unbounded, meta) = heard.start.clone().expect("the stream started");
        assert!(same_media(&label, FRAMES), "{op}: labelled with the feed's content, got {label}");
        assert_eq!(was_unbounded, unbounded, "{op}");
        assert_eq!(
            meta.as_ref().and_then(|m| m.get("feed")).and_then(|v| v.as_text()),
            Some("synthetic"),
            "{op}: the device's stream meta rides STREAM_START"
        );
        let seqs: Vec<u64> = heard
            .chunks
            .iter()
            .map(|meta| {
                let meta = meta.as_ref().expect("every item carries its meta");
                assert!(meta_count(meta, "pts_us").is_some() && meta_count(meta, "capture_ts_us").is_some());
                meta_count(meta, "seq").expect("every item carries its seq")
            })
            .collect();
        assert_eq!(seqs, vec![0, 1, 2], "{op}");
        assert!(heard.stream_ended && heard.ended, "{op}");
        let requests = runtime.flows.take_live_inputs();
        assert_eq!((requests.host_fed.len(), requests.feed_bearing.len()), (1, 0), "{op}");
        assert_eq!(runtime.taps.lock().unwrap().len(), 1, "{op}: the host opened the feed and registered its tap");
    }
}

// TEST24723: Stop input on a host-opened feed: the host closes its tap, the
// feed ends at once, the host ends the stream, and the request that read it
// ends with END and its complete output — the verdict counts the tap and the
// request, awaited as the evidence.
#[tokio::test]
async fn test24723_stop_input_ends_a_host_fed_request_with_end() {
    let heard = Arc::new(Mutex::new(Heard::default()));
    let runtime = Fed::new(heard.clone()).await;
    let running = tokio::spawn(run_fed(runtime.clone(), "listen", r#"{"params":{"items":1000000,"interval_ms":5,"item_bytes":8}}"#));
    let deadline = Instant::now() + Duration::from_secs(10);
    while heard.lock().unwrap().chunks.len() < 3 {
        assert!(Instant::now() < deadline, "the feed reaches the cap");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let verdict = runtime.stop().await.expect("the stop ends the input cleanly");
    assert_eq!(
        (verdict.host_taps_closed, verdict.feed_requests_stopped, verdict.feeds_ended),
        (1, 1, 1),
        "{verdict:?}"
    );
    let (result, out) = running.await.unwrap();
    let result = result.expect("the run completes with what was captured");
    let heard = heard.lock().unwrap().clone();
    assert!(heard.stream_ended && heard.ended, "the host ended the stream and the request");
    let terminal = result.terminal(&out).and_then(|t| t.produced()).expect("the output is produced");
    assert_eq!(terminal.items[0].data, format!("{} items", heard.chunks.len()).into_bytes(), "complete output");
}

// TEST7455: a step that fails while the host streams it a device feed ends
// the run with its failure: the chain closes the feed it was streamed, so the
// host's sender ends even when it reads the feed whole and the device would
// go on — the run never waits on a feed nobody reads.
#[tokio::test]
async fn test7455_a_failed_step_closes_the_device_feed_it_was_streamed() {
    let heard = Arc::new(Mutex::new(Heard::default()));
    let runtime = Fed::with_record(heard, Arc::new(Refusing)).await;
    let (result, _) = tokio::time::timeout(
        Duration::from_secs(20),
        run_fed(runtime.clone(), "record", r#"{"params":{"items":1000000,"interval_ms":5,"item_bytes":8}}"#),
    )
    .await
    .expect("the run ends with its failure, not when the device stops");
    let failed = result.expect_err("the step failed");
    assert!(failed.to_string().contains("this cap takes nothing today"), "{failed}");
    let taps = runtime.taps.lock().unwrap().clone();
    assert_eq!(taps.len(), 1);
    assert!(taps[0].is_closed(), "the device feed was closed with the chain");
}

// TEST24726: a device feed loses nothing while the steps it reaches start: in
// a machine of two steps whose second starts two seconds late, longer than the
// ring and the credit windows between them hold, every item captured from the
// first on reaches the second, in order and with no gap.
#[tokio::test]
async fn test24726_a_feed_loses_nothing_while_a_later_step_starts() {
    const CAPTURED: u64 = 400;
    let heard = Arc::new(Mutex::new(Heard::default()));
    let runtime = Fed::with_late_listen(heard.clone(), Duration::from_secs(2)).await;
    let selector = format!(r#"{{"params":{{"items":{CAPTURED},"interval_ms":4,"item_bytes":8}}}}"#);
    let (result, _) = tokio::time::timeout(Duration::from_secs(30), run_fed(runtime.clone(), "relay -> frames][frames -> listen", &selector))
        .await
        .expect("the run ends");
    result.expect("the run completes");
    let seqs: Vec<u64> = heard
        .lock()
        .unwrap()
        .chunks
        .iter()
        .map(|meta| {
            let meta = meta.as_ref().expect("every item carries its meta");
            assert!(!meta.contains_key("gap"), "nothing is lost before an item: {meta:?}");
            meta_count(meta, "seq").expect("every item carries its seq")
        })
        .collect();
    assert_eq!(seqs, (0..CAPTURED).collect::<Vec<_>>());
    assert_eq!(runtime.taps.lock().unwrap()[0].overruns(), 0);
}

// TEST24727: a device feed a map iterates loses nothing while the map's body
// starts: every item captured before the first run of the body answered is run
// on, beyond what the runs in flight, the ring and the channels between hold.
#[tokio::test]
async fn test24727_a_feed_loses_nothing_while_a_maps_body_starts() {
    const CAPTURED: usize = 400;
    let built = build("[frames -> upper -> out]", &["frames"]).await;
    let runtime = Scripted::new();
    runtime.on("upper", |call| {
        let first = call.body.as_ref().is_some_and(|body| body.body_index < REGION_BODY_MAX_IN_FLIGHT);
        let mut reply = value("done".to_string());
        reply.after = if first { Duration::from_millis(1500) } else { Duration::ZERO };
        reply
    });
    let selector = format!(r#"{{"params":{{"items":{CAPTURED},"interval_ms":2,"item_bytes":8}}}}"#);
    let (result, notes) =
        run_feed(&built, &runtime, "frames", selector.as_bytes(), Arc::new(RunControl::new())).await;
    let result = result.expect("the map runs over the feed");
    assert_eq!(produced(&result, &built, "out").0.len(), CAPTURED);
    let ends = feed_ends(&notes);
    assert_eq!((ends[0].1.items, ends[0].1.overruns), (CAPTURED as u64, 0));
}

// TEST20244: a stop while one step's cartridge is being downloaded does not
// fail the run or end the other step, which had started: that one finishes and
// its result is there; the step whose download was dropped did not run, and
// what it would have given is absent. The run ends stopped.
#[tokio::test]
async fn test20244_a_dropped_download_leaves_the_rest_of_the_run_to_finish() {
    let built = build("[doc -> upper -> big][doc -> exclaim -> out]", &[]).await;
    let runtime = Scripted::new();
    let control = Arc::new(RunControl::new());
    let stopping = control.clone();
    runtime.on("exclaim", move |_| {
        assert_eq!(stopping.ask(RunAsk::Stop), RunAct::Stop);
        Reply { after: Duration::ZERO, result: Err(ExecutionError::NotFetched { what: "exclaimcartridge".to_string() }) }
    });
    runtime.on("upper", |_| Reply { after: Duration::from_millis(200), result: Ok(vec![("", Emit::Value("DOC".to_string()))]) });
    let reports: Arc<Mutex<Vec<StepReport>>> = Arc::default();
    let heard = reports.clone();
    let callbacks = RunCallbacks {
        step_report: Some(Arc::new(move |report: &StepReport| heard.lock().unwrap().push(report.clone()))),
        ..RunCallbacks::hearing_maps(MapReports::Unheard)
    };
    let slot = built.slot("doc");
    let result = execute_plan(
        &built.plan,
        runtime.clone() as Arc<dyn EngineRuntime>,
        HashMap::from([(slot.clone(), PlanInput::Bytes(b"doc".to_vec()))]),
        HashMap::from([(slot, false)]),
        Arc::new(RunArgumentLedger::new(&built.plan, HashMap::new()).unwrap()),
        callbacks,
        control.clone(),
    )
    .await
    .expect("a stopped run completes with what it has");
    assert_eq!(produced(&result, &built, "big").0, texts(&["DOC"]), "what started finished");
    assert!(result.terminal(&built.output("out")).unwrap().produced().is_none(), "the other gave nothing");
    let reports = reports.lock().unwrap();
    assert!(
        reports.iter().any(|report| report.outcome == StepOutcome::Skipped { absent: Vec::new() }),
        "the step whose download was dropped did not run: {reports:?}"
    );
    assert_eq!(control.outcome(false, false), RunOutcome::Stopped);
}

// TEST20263: a stop that arrives while the cartridge of a map's step is still
// being downloaded leaves the items waiting on it unfinished: none ends as a
// success, in what is told while the run goes on or in its result, and what
// reads the map after it is given the items that finished and no other.
#[tokio::test]
async fn test20263_an_item_a_stop_dropped_has_not_succeeded() {
    let built = build("[docs -> upper -> big][big -> slow -> each][each -> join -> out]", &["docs"]).await;
    let runtime = Scripted::new();
    let control = Arc::new(RunControl::new());
    let stopping = control.clone();
    runtime.on("upper", |call| value(call.main().to_uppercase()));
    // The first item is through before the stop; the second and third are
    // still waiting for the cartridge when it comes.
    runtime.on("slow", move |call| {
        let item = call.body.as_ref().expect("it runs in the map").body_index;
        if item == 0 {
            return value(format!("{}.", call.main()));
        }
        stopping.ask(RunAsk::Stop);
        Reply {
            after: Duration::from_millis(50),
            result: Err(ExecutionError::NotFetched { what: "slowcartridge".to_string() }),
        }
    });
    let told: Arc<Mutex<Vec<BodyOutcome>>> = Arc::default();
    let ends: Arc<Mutex<Vec<(usize, BodyStepEnd)>>> = Arc::default();
    let (hears, sees) = (told.clone(), ends.clone());
    let callbacks = RunCallbacks {
        body_outcome: Some(Arc::new(move |outcomes: &[BodyOutcome]| {
            *hears.lock().unwrap() = outcomes.to_vec();
            Ok(())
        })),
        ..RunCallbacks::hearing_maps(MapReports::To(Arc::new(move |report: &MapReport| {
            if let MapReport::StepEnded { body, end, .. } = report {
                sees.lock().unwrap().push((body.body_index, *end));
            }
        })))
    };
    let slot = built.slot("docs");
    let docs = PlanInput::Items {
        items: ["a", "b", "c"].iter().map(|text| text.as_bytes().to_vec()).collect(),
        labels: vec![crate::MediaUrn::from_string(TEXT).unwrap(); 3],
    };
    let result = execute_plan(
        &built.plan,
        runtime.clone() as Arc<dyn EngineRuntime>,
        HashMap::from([(slot.clone(), docs)]),
        HashMap::from([(slot, true)]),
        Arc::new(RunArgumentLedger::new(&built.plan, HashMap::new()).unwrap()),
        callbacks,
        control.clone(),
    )
    .await
    .expect("a stopped run completes with what it has");
    for outcomes in [told.lock().unwrap().clone(), result.body_outcomes.clone()] {
        let mut ended: Vec<(usize, bool, bool)> =
            outcomes.iter().map(|o| (o.body_index, o.success, o.error.is_some())).collect();
        ended.sort();
        assert_eq!(ended[0], (0, true, false), "the first item finished");
        assert!(ended.len() > 1, "an item was waiting for the cartridge when the stop came");
        assert!(ended[1..].iter().all(|(_, success, why)| !success && *why), "none dropped succeeded: {ended:?}");
    }
    let ends = ends.lock().unwrap();
    assert!(ends.iter().any(|(item, end)| *item > 0 && *end == BodyStepEnd::Stopped), "{ends:?}");
    assert_eq!(produced(&result, &built, "out").0, texts(&["A."]), "the fold is given what finished");
    assert_eq!(control.outcome(false, result.verdict != RunVerdict::Completed), RunOutcome::Stopped);
}

// TEST20313: an item whose first step gives a sequence is done when the map
// over that sequence has run on all of it. A stop that comes with parts of it
// not taken yet leaves the item unfinished, though its first step completed and
// every part taken was written; the map around it, and the map over the parts,
// each say that they were cut short. An item whose parts all ran is done.
#[tokio::test]
async fn test20313_an_item_is_done_when_all_it_leads_to_is() {
    let built = build("[docs -> split -> ws][ws -> slow -> out]", &["docs"]).await;
    let runtime = Scripted::new();
    let control = Arc::new(RunControl::new());
    let stopping = control.clone();
    // The first item has one part. The second has more than run at once: the
    // stop comes while the first of them run, and the rest are never taken.
    let parts = REGION_BODY_MAX_IN_FLIGHT + 5;
    runtime.on("slow", move |call| {
        let word = call.main().to_string();
        if word == "b0" {
            stopping.ask(RunAsk::Stop);
        }
        Reply { after: Duration::from_millis(if word == "a" { 0 } else { 100 }), result: Ok(vec![("", Emit::Value(word))]) }
    });
    let said: Arc<Mutex<Vec<MapReport>>> = Arc::default();
    let hears = said.clone();
    let callbacks = RunCallbacks::hearing_maps(MapReports::To(Arc::new(move |report: &MapReport| {
        hears.lock().unwrap().push(report.clone())
    })));
    let many: Vec<String> = (0..parts).map(|n| format!("b{n}")).collect();
    let slot = built.slot("docs");
    let docs = PlanInput::Items {
        items: vec![b"a".to_vec(), many.join(" ").into_bytes()],
        labels: vec![crate::MediaUrn::from_string(TEXT).unwrap(); 2],
    };
    let result = execute_plan(
        &built.plan,
        runtime.clone() as Arc<dyn EngineRuntime>,
        HashMap::from([(slot.clone(), docs)]),
        HashMap::from([(slot, true)]),
        Arc::new(RunArgumentLedger::new(&built.plan, HashMap::new()).unwrap()),
        callbacks,
        control.clone(),
    )
    .await
    .expect("a stopped run completes with what it has");
    let ended = |item: usize| {
        result.body_outcomes.iter().find(|o| o.enclosing.is_empty() && o.body_index == item).expect("the item ended")
    };
    assert!(ended(0).success, "every part of the first ran");
    assert!(!ended(1).success, "parts of the second were never taken");
    assert_eq!(ended(1).failed_token_id.as_ref().map(|t| t.to_string()), Some(built.token("slow").to_string()));
    let cut: Vec<usize> = said
        .lock()
        .unwrap()
        .iter()
        .filter_map(|report| match report {
            MapReport::CutShort { enclosing, .. } => Some(enclosing.first().expect("only the inner map was cut").body_index),
            _ => None,
        })
        .collect();
    assert_eq!(cut, vec![1], "the map over the second item's parts says so, once");
    assert_eq!(control.outcome(false, result.verdict != RunVerdict::Completed), RunOutcome::Stopped);
}
