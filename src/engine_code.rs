//! The codes the engine itself raises.
//!
//! A failure carries a machine-readable code beside its class and message
//! (`docs/17.2-error-handling.md`). A cartridge declares its own codes, an
//! open set each cartridge documents. The codes below are the ones the engine
//! raises — its runtime, host, relay switch and command-line host — when a
//! request fails for a reason of the engine's own: no cartridge provides a cap,
//! a cartridge died, a handler failed without declaring what, a call broke the
//! protocol. Every raise site names its code here, so this list is every code
//! the engine raises, and something reading a failure (the `capdag` command
//! choosing what to tell a person) can say something for each one.

/// A code the engine raises.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EngineCode {
    /// A handler failed without declaring a code: a defect in the cartridge,
    /// or a failure its author did not classify.
    HandlerError,
    /// No cartridge provides the cap a request names.
    NoHandler,
    /// No cartridge on this machine provides the cap a peer call names, and
    /// the run is offline, so the registry was not asked for one.
    CartridgeOffline,
    /// The cartridge a request was routed to is not on the host.
    CartridgeNotFound,
    /// The installed cartridge that provides the cap is one the host does not
    /// use: built for another fabric, or failing its verification.
    CartridgeRefused,
    /// The cartridge providing the cap left the host's inventory and did not
    /// come back in time, or could not be started.
    CartridgeUnavailable,
    /// The cartridge's process ended while it held the request.
    CartridgeDied,
    /// The host killed the cartridge's process for using too much memory.
    OomKilled,
    /// The cartridge stopped answering its heartbeat and was retired.
    CartridgeUnhealthy,
    /// The request was held for a cartridge generation the host retired.
    CartridgeRetired,
    /// The cartridge a peer call needs is not installed, and installing it
    /// failed.
    CartridgeInstallFailed,
    /// A cartridge a run or a peer call needs is found in the cartridge
    /// registry, and the registry could not be read, or its answer was
    /// refused.
    CartridgeRegistryUnavailable,
    /// Bringing the cartridge a peer call needs failed for a reason of the
    /// engine's own.
    PeerProviderFailed,
    /// More peer calls were held for a cartridge being brought than the host
    /// holds.
    PeerHoldOverflow,
    /// The cartridge a held peer call needs was not ready in time.
    PeerProviderTimeout,
    /// The host's network policy refused a call the cartridge made.
    NetworkPolicy,
    /// The cartridge made a network call before its host set a network policy.
    NetworkPolicyUnset,
    /// A request named a cap or argument the receiver cannot take.
    InvalidRequest,
    /// A frame broke the protocol's rules.
    ProtocolViolation,
    /// A frame could not be read or written as the protocol says.
    ProtocolError,
    /// A request named a pool the cartridge does not declare.
    UnknownPool,
    /// The relay master that held the request went away.
    MasterDied,
    /// A person cancelled the request.
    Cancelled,
    /// The host aborted the request.
    Aborted,
    /// The request was stopped because another step of its run failed.
    AbortedCollateral,
    /// The device a live input names cannot be used until a person acts: it
    /// is not there, the system does not allow it, or another app holds it.
    LiveDeviceUnavailable,
}

impl EngineCode {
    /// Every code the engine raises.
    pub const ALL: &'static [EngineCode] = &[
        EngineCode::HandlerError,
        EngineCode::NoHandler,
        EngineCode::CartridgeOffline,
        EngineCode::CartridgeNotFound,
        EngineCode::CartridgeRefused,
        EngineCode::CartridgeUnavailable,
        EngineCode::CartridgeDied,
        EngineCode::OomKilled,
        EngineCode::CartridgeUnhealthy,
        EngineCode::CartridgeRetired,
        EngineCode::CartridgeInstallFailed,
        EngineCode::CartridgeRegistryUnavailable,
        EngineCode::PeerProviderFailed,
        EngineCode::PeerHoldOverflow,
        EngineCode::PeerProviderTimeout,
        EngineCode::NetworkPolicy,
        EngineCode::NetworkPolicyUnset,
        EngineCode::InvalidRequest,
        EngineCode::ProtocolViolation,
        EngineCode::ProtocolError,
        EngineCode::UnknownPool,
        EngineCode::MasterDied,
        EngineCode::Cancelled,
        EngineCode::Aborted,
        EngineCode::AbortedCollateral,
        EngineCode::LiveDeviceUnavailable,
    ];

    /// The code as frames carry it.
    pub const fn as_str(self) -> &'static str {
        match self {
            EngineCode::HandlerError => "HANDLER_ERROR",
            EngineCode::NoHandler => "NO_HANDLER",
            EngineCode::CartridgeOffline => "CARTRIDGE_OFFLINE",
            EngineCode::CartridgeNotFound => "CARTRIDGE_NOT_FOUND",
            EngineCode::CartridgeRefused => "CARTRIDGE_REFUSED",
            EngineCode::CartridgeUnavailable => "CARTRIDGE_UNAVAILABLE",
            EngineCode::CartridgeDied => "CARTRIDGE_DIED",
            EngineCode::OomKilled => "OOM_KILLED",
            EngineCode::CartridgeUnhealthy => "CARTRIDGE_UNHEALTHY",
            EngineCode::CartridgeRetired => "CARTRIDGE_RETIRED",
            EngineCode::CartridgeInstallFailed => "CARTRIDGE_INSTALL_FAILED",
            EngineCode::CartridgeRegistryUnavailable => "CARTRIDGE_REGISTRY_UNAVAILABLE",
            EngineCode::PeerProviderFailed => "PEER_PROVIDER_FAILED",
            EngineCode::PeerHoldOverflow => "PEER_HOLD_OVERFLOW",
            EngineCode::PeerProviderTimeout => "PEER_PROVIDER_TIMEOUT",
            EngineCode::NetworkPolicy => "NETWORK_POLICY",
            EngineCode::NetworkPolicyUnset => "NETWORK_POLICY_UNSET",
            EngineCode::InvalidRequest => "INVALID_REQUEST",
            EngineCode::ProtocolViolation => "PROTOCOL_VIOLATION",
            EngineCode::ProtocolError => "PROTOCOL_ERROR",
            EngineCode::UnknownPool => "UNKNOWN_POOL",
            EngineCode::MasterDied => "MASTER_DIED",
            EngineCode::Cancelled => "CANCELLED",
            EngineCode::Aborted => "ABORTED",
            EngineCode::AbortedCollateral => "ABORTED_COLLATERAL",
            EngineCode::LiveDeviceUnavailable => "LIVE_DEVICE_UNAVAILABLE",
        }
    }

    /// The engine's code a frame carries, or `None` for a code the engine
    /// does not raise: a cartridge's own.
    pub fn from_wire(code: &str) -> Option<EngineCode> {
        EngineCode::ALL.iter().copied().find(|known| known.as_str() == code)
    }
}

impl std::fmt::Display for EngineCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // TEST24000: every code the engine raises reads back as itself, and no two
    // share a wire token.
    #[test]
    fn test24000_engine_codes_round_trip_and_are_distinct() {
        let mut seen = std::collections::HashSet::new();
        for code in EngineCode::ALL {
            assert_eq!(EngineCode::from_wire(code.as_str()), Some(*code));
            assert!(seen.insert(code.as_str()), "{code} is listed twice");
        }
        assert_eq!(EngineCode::from_wire("MODEL_DOWNLOAD_FAILED"), None, "a cartridge's own code");
    }
}
