//! The codes the model cartridges share.
//!
//! Every cartridge that downloads or runs a model fails, for the same reason,
//! with the same code, whichever backend it is: a download that could not be
//! made is `MODEL_DOWNLOAD_FAILED` from the downloader and from every
//! cartridge that asked it for the model. A cartridge's other codes are its
//! own. Something reading a failure (the `capdag` command choosing what to
//! tell a person) can say the same thing for each of these whichever
//! cartridge raised it.

/// A code every model cartridge raises for the same reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ModelCode {
    /// The model's files could not be downloaded: the connection failed or
    /// was cut off, or the repository answered with an error.
    ModelDownloadFailed,
    /// The model spec names no model its repository has.
    ModelNotFound,
    /// The model is not on this machine, and what was asked of it needs it
    /// there: it was never downloaded, or it was removed.
    ModelNotDownloaded,
    /// The repository answers the same way for a model that does not exist
    /// and for one that is private or gated, and no token was given: which
    /// one it is cannot be told.
    ModelNotVisible,
    /// The repository refused the model for want of a token, or the token
    /// given has no access to it.
    ModelAuthRequired,
    /// The model spec is not one a model can be found by.
    InvalidModelSpec,
    /// The model's files on this machine are no usable model: damaged, cut
    /// short, or failing their check.
    ModelFileCorrupt,
    /// The disk has no room for the model's files.
    DiskFull,
    /// The model does not fit in the memory there is to load it.
    InsufficientResources,
    /// Memory ran out while the model ran.
    GpuOutOfMemory,
    /// The input is longer than the model's context holds.
    ContextOverflow,
}

impl ModelCode {
    /// Every code the model cartridges share.
    pub const ALL: &'static [ModelCode] = &[
        ModelCode::ModelDownloadFailed,
        ModelCode::ModelNotFound,
        ModelCode::ModelNotDownloaded,
        ModelCode::ModelNotVisible,
        ModelCode::ModelAuthRequired,
        ModelCode::InvalidModelSpec,
        ModelCode::ModelFileCorrupt,
        ModelCode::DiskFull,
        ModelCode::InsufficientResources,
        ModelCode::GpuOutOfMemory,
        ModelCode::ContextOverflow,
    ];

    /// The code as frames carry it.
    pub const fn as_str(self) -> &'static str {
        match self {
            ModelCode::ModelDownloadFailed => "MODEL_DOWNLOAD_FAILED",
            ModelCode::ModelNotFound => "MODEL_NOT_FOUND",
            ModelCode::ModelNotDownloaded => "MODEL_NOT_DOWNLOADED",
            ModelCode::ModelNotVisible => "MODEL_NOT_VISIBLE",
            ModelCode::ModelAuthRequired => "MODEL_AUTH_REQUIRED",
            ModelCode::InvalidModelSpec => "INVALID_MODEL_SPEC",
            ModelCode::ModelFileCorrupt => "MODEL_FILE_CORRUPT",
            ModelCode::DiskFull => "DISK_FULL",
            ModelCode::InsufficientResources => "INSUFFICIENT_RESOURCES",
            ModelCode::GpuOutOfMemory => "GPU_OUT_OF_MEMORY",
            ModelCode::ContextOverflow => "CONTEXT_OVERFLOW",
        }
    }

    /// The shared model code a frame carries, or `None` for any other code.
    pub fn from_wire(code: &str) -> Option<ModelCode> {
        ModelCode::ALL.iter().copied().find(|known| known.as_str() == code)
    }
}

impl std::fmt::Display for ModelCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // TEST24001: every shared model code reads back as itself, none shares a
    // wire token with another, and none is a code the engine raises.
    #[test]
    fn test24001_model_codes_round_trip_and_are_not_the_engines() {
        let mut seen = std::collections::HashSet::new();
        for code in ModelCode::ALL {
            assert_eq!(ModelCode::from_wire(code.as_str()), Some(*code));
            assert!(seen.insert(code.as_str()), "{code} is listed twice");
            assert_eq!(crate::EngineCode::from_wire(code.as_str()), None, "{code} is also the engine's");
        }
    }
}
