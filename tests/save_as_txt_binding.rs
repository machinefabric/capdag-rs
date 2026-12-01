//! Tests for the save-as-txt binding contract.
//!
//! `cap:save-as-txt` takes the content it writes: prose or pip requirements
//! that is no file yet, `media:enc=utf8;text=prose|pip-requirements;!ext`, and
//! gives the `.txt` detection reads back from the bytes. Every kind of prose
//! (a model's answer, OCR's digitized text, an image description, a document
//! page) is prose content, so the save takes it; a bare UTF-8 string, a JSON
//! record and a value that is already a file are not.
//!
//! These tests pin down the order-theoretic relations the contract depends
//! on. A regression that loosens the save's input, or that drops `text=prose`
//! from a kind of prose, flips one of the assertions.

use capdag::MediaUrn;

/// Wraps `MediaUrn::conforms_to` so a parse failure on either side
/// panics loudly. A test URN that fails to parse is a test bug we'd
/// rather see than have masked into `false`.
fn conforms(concrete: &str, pattern: &str) -> bool {
    let c = MediaUrn::from_string(concrete)
        .unwrap_or_else(|e| panic!("BUG: concrete URN {:?} unparseable: {}", concrete, e));
    let p = MediaUrn::from_string(pattern)
        .unwrap_or_else(|e| panic!("BUG: pattern URN {:?} unparseable: {}", pattern, e));
    c.conforms_to(&p)
}

/// Whether a value labelled `value`, read complete (what its label does not say,
/// it does not have), falls in `pattern`: how a node a step gave is fed to an
/// input. The save's input says `!ext`, which a label that names no file type
/// meets as content.
fn fits(value: &str, pattern: &str) -> bool {
    let v = MediaUrn::from_string(value)
        .unwrap_or_else(|e| panic!("BUG: value URN {:?} unparseable: {}", value, e));
    let p = MediaUrn::from_string(pattern)
        .unwrap_or_else(|e| panic!("BUG: pattern URN {:?} unparseable: {}", pattern, e));
    v.satisfies(&p)
}

const SAVE_INPUT: &str = "media:enc=utf8;text=prose|pip-requirements;!ext";
const PROSE: &str = "media:enc=utf8;text=prose";
const PROSE_TXT: &str = "media:enc=utf8;ext=txt;text=prose";
const PIP_REQUIREMENTS: &str = "media:enc=utf8;text=pip-requirements";
const DIGITIZED_TEXT: &str = "media:enc=utf8;text=prose;text-kind=digitized";
const IMAGE_DESCRIPTION: &str = "media:enc=utf8;text=prose;text-kind=image-description";
const DISBIND_PAGE: &str = "media:enc=utf8;page;text=prose";
const TRANSCRIPTION: &str = "media:enc=utf8;fmt=json;record;transcript";
const BARE_TEXTABLE: &str = "media:enc=utf8";

/// The save's input conforms to itself — basic reflexivity sanity. If this
/// fails the canonical parser is broken.
#[test]
fn test0054_save_input_conforms_to_itself() {
    assert!(conforms(SAVE_INPUT, SAVE_INPUT), "the save's input must trivially conform to itself");
}

/// Prose refines bare UTF-8 text. The relation is directional — refinement,
/// not equivalence — so a consumer taking `media:enc=utf8` accepts prose.
#[test]
fn test0055_prose_refines_bare_textable() {
    assert!(conforms(PROSE, BARE_TEXTABLE), "prose must refine UTF-8 text (it adds text=prose)");
}

/// The inverse: bare UTF-8 text is no text the save takes. A cap that emits
/// `media:enc=utf8` is not a feeder of save-as-txt — what it holds may be code
/// or data, and only prose or pip requirements is saved as a `.txt`.
#[test]
fn test0056_bare_textable_is_not_saved_as_txt() {
    assert!(
        !fits(BARE_TEXTABLE, SAVE_INPUT),
        "media:enc=utf8 must NOT satisfy save-as-txt's input — it does not say what the text is for"
    );
}

/// OCR's digitized text is prose content, so the save takes it.
#[test]
fn test0057_digitized_text_is_saved_as_txt() {
    assert!(conforms(DIGITIZED_TEXT, PROSE), "digitized text must be prose");
    assert!(fits(DIGITIZED_TEXT, SAVE_INPUT), "save-as-txt must take digitized text");
}

/// The other direction: prose is not necessarily digitized text. A consumer
/// that wants OCR output in particular does not receive arbitrary prose.
#[test]
fn test0058_prose_does_not_refine_digitized_text() {
    assert!(
        !conforms(PROSE, DIGITIZED_TEXT),
        "prose must NOT refine digitized text — prose need not have come from OCR"
    );
}

/// The save takes content, not a file: a `.txt` of prose is already what the
/// save would write, and a `.txt` that says no kind of text is no text at all.
#[test]
fn test0059_a_txt_file_is_not_saved_again() {
    assert!(!fits(PROSE_TXT, SAVE_INPUT), "a .txt file must NOT satisfy the save's !ext input");
    assert!(
        !fits("media:enc=utf8;ext=txt", SAVE_INPUT),
        "media:enc=utf8;ext=txt (no text=) must NOT satisfy the save's input"
    );
}

/// A vision model's description of an image is prose content, so the save
/// takes it.
#[test]
fn test0069_image_description_is_saved_as_txt() {
    assert!(conforms(IMAGE_DESCRIPTION, PROSE), "an image description must be prose");
    assert!(fits(IMAGE_DESCRIPTION, SAVE_INPUT), "save-as-txt must take an image description");
}

/// A document page is prose content, so each page can be saved as a `.txt`.
#[test]
fn test0070_disbind_page_is_saved_as_txt() {
    assert!(conforms(DISBIND_PAGE, PROSE), "a document page must be prose");
    assert!(fits(DISBIND_PAGE, SAVE_INPUT), "save-as-txt must take a document page");
}

/// A transcription is a JSON record (`{text, segments, …}`), not prose: it is
/// parsed, not read. Saving it as a `.txt` would dump JSON into a file the user
/// expects to be readable.
#[test]
fn test0079_transcription_is_not_saved_as_txt() {
    assert!(!conforms(TRANSCRIPTION, PROSE), "a transcription record must NOT be prose");
    assert!(!fits(TRANSCRIPTION, SAVE_INPUT), "save-as-txt must NOT take a transcription record");
}

/// Pip requirements content is the other text the save takes, and it is not
/// prose: the two are values of one key, so no text is both.
#[test]
fn test8480_pip_requirements_is_saved_and_is_not_prose() {
    assert!(fits(PIP_REQUIREMENTS, SAVE_INPUT), "save-as-txt must take pip requirements");
    assert!(!conforms(PIP_REQUIREMENTS, PROSE), "pip requirements must NOT be prose");
    assert!(!conforms(PROSE, PIP_REQUIREMENTS), "prose must NOT be pip requirements");
}
