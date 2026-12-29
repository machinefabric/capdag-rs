//! Watching the calls cartridges make of one another (docs 14.2).
//!
//! What a cartridge asks another through the switch, and what it is answered,
//! never reaches the host: the step the host runs is the one that asked. A host
//! that has something to say of such a call — the command line, of a model a
//! step's cartridge has downloaded — is shown its frames as the switch routes
//! them. It changes nothing of them, and holds none up.

use crate::bifaci::frame::Frame;
use crate::bifaci::request_state::RequestKey;

/// What sees the peer calls a switch routes. Each call is known by its key,
/// from its REQ, which names the cap, to the END or ERR that answers it.
pub trait PeerWatcher: Send + Sync {
    /// The caller sent `frame` of call `key`: its REQ first, then its
    /// arguments' streams.
    fn asked(&self, key: &RequestKey, frame: &Frame);

    /// `frame` answers call `key`.
    fn answered(&self, key: &RequestKey, frame: &Frame);
}
