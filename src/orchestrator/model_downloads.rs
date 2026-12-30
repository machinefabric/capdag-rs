//! The models a run's steps have downloaded, told as they come.
//!
//! A step that runs a model does not download it: its cartridge asks the one
//! that keeps the models (`download-model`), often through the cartridge that
//! runs the model, and all the step says meanwhile is that it has not got far.
//! What that call is asked and answered is seen as the run's switch routes it
//! ([`PeerWatcher`]), and told as the run's other downloads are
//! ([`Downloads`]).
//!
//! A model that is here already is not downloaded, and nothing is told: the
//! call's first word is that it looks whether it is here, and one that then has
//! more to say before it is done is downloading it. Steps that run at once ask
//! for one model each: it is told once, by whichever call is furthest, and has
//! ended when the last of them has.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::bifaci::frame::{Frame, FrameType, LogRecord};
use crate::bifaci::peer_watch::PeerWatcher;
use crate::bifaci::request_state::RequestKey;
use crate::orchestrator::executor::{DownloadNews, Downloads, ModelDownload, ModelDownloadState};
use crate::standard::caps::model_download_urn;
use crate::urn::media_urn::MEDIA_MODEL_SPEC;
use crate::{CapUrn, MediaUrn};

pub(super) struct ModelDownloads {
    downloads: Arc<Downloads>,
    download_model: CapUrn,
    calls: Mutex<HashMap<RequestKey, Call>>,
}

/// One call to download a model, not answered yet.
#[derive(Default)]
struct Call {
    /// The stream its model spec comes on, once it has begun.
    spec_stream: Option<String>,
    spec: Vec<u8>,
    /// Whether it said that it looks whether the model is here.
    looked: bool,
    /// How far it is, once it is downloading.
    at: Option<f32>,
    /// The progress it last said, which is said again while nothing comes.
    said: Option<f32>,
}

impl Call {
    fn model(&self) -> String {
        String::from_utf8_lossy(&self.spec).into_owned()
    }
}

impl ModelDownloads {
    pub(super) fn told_to(downloads: Arc<Downloads>) -> Self {
        Self { downloads, download_model: model_download_urn(), calls: Mutex::default() }
    }

    fn calls(&self) -> std::sync::MutexGuard<'_, HashMap<RequestKey, Call>> {
        self.calls.lock().expect("the calls for models")
    }

    fn tell(&self, model: String, state: ModelDownloadState, progress: f32, said: &str) {
        self.downloads.say(DownloadNews::Model(ModelDownload { model, state, progress, said: said.to_string() }));
    }
}

impl PeerWatcher for ModelDownloads {
    fn asked(&self, key: &RequestKey, frame: &Frame) {
        if frame.frame_type == FrameType::Req {
            let cap = frame.cap.as_deref().and_then(|cap| CapUrn::from_string(cap).ok());
            if cap.is_some_and(|cap| self.download_model.is_dispatchable(&cap)) {
                self.calls().insert(key.clone(), Call::default());
            }
            return;
        }
        let mut calls = self.calls();
        let Some(call) = calls.get_mut(key) else { return };
        match frame.frame_type {
            FrameType::StreamStart => {
                let spec = MediaUrn::from_string(MEDIA_MODEL_SPEC).expect("MEDIA_MODEL_SPEC is a media URN");
                let media = frame.media_urn.as_deref().and_then(|media| MediaUrn::from_string(media).ok());
                if media.is_some_and(|media| media.is_equivalent(&spec)) {
                    call.spec_stream = frame.stream_id.clone();
                }
            }
            FrameType::Chunk if frame.stream_id.is_some() && frame.stream_id == call.spec_stream => {
                let sent = frame.payload.as_deref().and_then(crate::bifaci::decode_chunk_payload);
                call.spec.extend(sent.unwrap_or_default());
            }
            _ => {}
        }
    }

    fn answered(&self, key: &RequestKey, frame: &Frame) {
        let mut calls = self.calls();
        match frame.frame_type {
            FrameType::Log => {
                let Some(call) = calls.get_mut(key) else { return };
                let Ok(LogRecord::Progress { progress, message }) = frame.log_record() else { return };
                if !std::mem::replace(&mut call.looked, true) || (call.at.is_none() && progress >= 1.0) {
                    return;
                }
                call.at = Some(call.at.unwrap_or(0.0).max(progress));
                let model = call.model();
                if call.said.replace(progress) != Some(progress) {
                    self.downloads.moved(&model);
                }
                let furthest = calls.values().filter(|call| call.model() == model).filter_map(|call| call.at).fold(0.0, f32::max);
                if progress >= furthest {
                    self.tell(model, ModelDownloadState::Coming, progress, message);
                }
            }
            FrameType::End | FrameType::Err => {
                let Some(call) = calls.remove(key) else { return };
                let Some(at) = call.at else { return };
                let model = call.model();
                if calls.values().any(|other| other.at.is_some() && other.model() == model) {
                    return;
                }
                // A download that failed is answered too, and never said that
                // it is all there.
                let whole = frame.frame_type == FrameType::End && at >= 1.0;
                let state = if whole { ModelDownloadState::Downloaded } else { ModelDownloadState::Dropped };
                self.tell(model, state, at, "");
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bifaci::frame::MessageId;

    const SPEC: &str = "hf:acme/chat-GGUF?include=chat-Q4_K_M.gguf";
    const ASK: &str =
        r#"cap:in="media:enc=utf8;model-spec";download-model;out="media:download-result;enc=utf8;fmt=json;record""#;

    fn key(n: u64) -> RequestKey {
        (MessageId::Uint(n), MessageId::Uint(n + 100))
    }

    fn heard() -> (ModelDownloads, Arc<Mutex<Vec<ModelDownload>>>) {
        let downloads: Arc<Downloads> = Arc::default();
        let told: Arc<Mutex<Vec<ModelDownload>>> = Arc::default();
        let hears = told.clone();
        downloads.tell(move |news| match news {
            DownloadNews::Model(at) => hears.lock().unwrap().push(at),
            other => panic!("only models are downloaded here: {other:?}"),
        });
        (ModelDownloads::told_to(downloads), told)
    }

    /// Call `n` asks for the model at [`SPEC`], beside the pattern it is held to.
    fn ask(watch: &ModelDownloads, n: u64, cap: &str) {
        let frames = crate::CapArgumentValue::build_request_frames(
            &key(n).1,
            cap,
            &[
                crate::CapArgumentValue::from_str(crate::MEDIA_MEDIA_URN, "media:enc=utf8;gguf;llm;model-spec"),
                crate::CapArgumentValue::from_str(MEDIA_MODEL_SPEC, SPEC),
            ],
            16,
        );
        frames.iter().for_each(|frame| watch.asked(&key(n), frame));
    }

    fn says(watch: &ModelDownloads, n: u64, progress: f32, message: &str) {
        watch.answered(&key(n), &Frame::progress(key(n).1, progress, message));
    }

    fn end(watch: &ModelDownloads, n: u64) {
        watch.answered(&key(n), &Frame::end(key(n).1, None));
    }

    // TEST20318: a model's download is told by its spec from its size on, with
    // what the cartridge says of it, until it is all there; one that ends short
    // of that is told dropped, answered or not.
    #[test]
    fn test20318_a_models_download_is_told_to_its_end() {
        let (watch, told) = heard();
        ask(&watch, 1, ASK);
        for (progress, message) in [
            (0.0, "Checking availability"),
            (0.0, "2.5 GB"),
            (0.5, "chat-Q4_K_M.gguf: 1.2 GB of 2.5 GB, 48 MB/s"),
            (1.0, "Model ready: /models/chat"),
        ] {
            says(&watch, 1, progress, message);
        }
        end(&watch, 1);
        let at = |state, progress, said: &str| ModelDownload { model: SPEC.into(), state, progress, said: said.into() };
        use ModelDownloadState::*;
        assert_eq!(
            std::mem::take(&mut *told.lock().unwrap()),
            [
                at(Coming, 0.0, "2.5 GB"),
                at(Coming, 0.5, "chat-Q4_K_M.gguf: 1.2 GB of 2.5 GB, 48 MB/s"),
                at(Coming, 1.0, "Model ready: /models/chat"),
                at(Downloaded, 1.0, ""),
            ]
        );
        ask(&watch, 2, ASK);
        says(&watch, 2, 0.0, "Checking availability");
        says(&watch, 2, 0.25, "chat-Q4_K_M.gguf: 624 MB of 2.5 GB, 48 MB/s");
        end(&watch, 2);
        assert_eq!(told.lock().unwrap().last(), Some(&at(Dropped, 0.25, "")));
    }

    // TEST25084: a model's download moved when more of it came, whichever call
    // it came for, and not when its cartridge says again where it is: it then
    // stands still, until it ends.
    #[test]
    fn test25084_a_model_said_again_where_it_was_stands_still() {
        const STILL: std::time::Duration = std::time::Duration::from_millis(300);
        let (watch, told) = heard();
        let start = std::time::Instant::now();
        let after = || {
            std::thread::sleep(STILL + STILL / 3);
        };
        let still = || watch.downloads.standing_still(start, STILL);
        ask(&watch, 1, ASK);
        ask(&watch, 2, ASK);
        for n in [1, 2] {
            says(&watch, n, 0.0, "Checking availability");
        }
        says(&watch, 1, 0.5, "chat-Q4_K_M.gguf: 1.2 GB of 2.5 GB, 48 MB/s");
        after();
        says(&watch, 1, 0.5, "chat-Q4_K_M.gguf: 1.2 GB of 2.5 GB, 31 MB/s");
        assert_eq!(told.lock().unwrap().len(), 2, "it is told as its cartridge says it");
        assert_eq!(still(), Some(vec![SPEC.to_string()]), "and nothing more of it came");
        // The other call is behind it, and so is not told: it moves all the same.
        says(&watch, 2, 0.25, "chat-Q4_K_M.gguf: 624 MB of 2.5 GB, 48 MB/s");
        assert_eq!(told.lock().unwrap().len(), 2);
        assert_eq!(still(), None);
        end(&watch, 1);
        end(&watch, 2);
        assert_eq!(still(), None, "that it ended is news too");
        after();
        assert_eq!(still(), Some(Vec::new()), "nothing is being downloaded any more");
    }

    // TEST20319: a model that is here is not told of, nor is any other call;
    // and one that several steps wait for is told once, never going back.
    #[test]
    fn test20319_a_model_that_is_here_is_not_told_and_one_asked_twice_is_told_once() {
        let (watch, told) = heard();
        ask(&watch, 1, ASK);
        says(&watch, 1, 0.0, "Checking availability");
        says(&watch, 1, 1.0, "Model cached locally: /models/chat");
        end(&watch, 1);
        ask(&watch, 2, crate::llm::protocol::CAP_LLM_INFERENCE_GGUF);
        says(&watch, 2, 0.0, "Loading");
        says(&watch, 2, 0.5, "Generating");
        end(&watch, 2);
        assert!(told.lock().unwrap().is_empty(), "{told:?}");

        for call in [3, 4] {
            ask(&watch, call, ASK);
            says(&watch, call, 0.0, "Checking availability");
        }
        says(&watch, 3, 0.5, "half");
        says(&watch, 4, 0.25, "a quarter");
        says(&watch, 3, 1.0, "ready");
        end(&watch, 3);
        says(&watch, 4, 1.0, "ready");
        end(&watch, 4);
        let told: Vec<(ModelDownloadState, f32)> = told.lock().unwrap().iter().map(|at| (at.state, at.progress)).collect();
        use ModelDownloadState::*;
        assert_eq!(told, [(Coming, 0.5), (Coming, 1.0), (Coming, 1.0), (Downloaded, 1.0)]);
    }
}
