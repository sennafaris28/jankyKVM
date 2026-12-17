//! Display enumeration (and, from build step 3, switching).
//!
//! [`DisplayBackend`] is the seam. The backend is picked at **runtime** by
//! [`detect`], because the same Linux binary may run under GNOME, KDE, wlroots or
//! plain X11.

use std::fmt;

use jankykvm_core::display::Display;
use jankykvm_core::profile::Target;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(any(target_os = "macos", test))]
pub mod macplan;
pub mod mock;
#[cfg(windows)]
mod windows;
#[cfg(any(windows, target_os = "macos", test))]
#[cfg_attr(target_os = "macos", allow(dead_code))] // macOS reuses only `layout`
mod winplan;

/// Error from a display backend.
#[derive(Debug)]
pub struct DisplayError(pub String);

impl fmt::Display for DisplayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for DisplayError {}

impl DisplayError {
    #[cfg(target_os = "linux")]
    pub(crate) fn ctx(what: &str, e: impl fmt::Display) -> Self {
        DisplayError(format!("{what}: {e}"))
    }
}

/// A native display-configuration backend.
pub trait DisplayBackend {
    /// Human label, e.g. `"GNOME / Mutter D-Bus"`.
    fn name(&self) -> &'static str;

    /// All connected displays (enabled or not), with stable keys assigned.
    fn list(&self) -> Result<Vec<Display>, DisplayError>;

    /// Bring the displays to `target`. Reads the current state first and does
    /// nothing if it already matches (idempotent).
    ///
    /// `Real`: after sending, re-reads the displays until they match `target`
    /// (bounded wait). If they don't, it restores the pre-apply layout itself
    /// and returns an error describing both the failure and the rollback.
    fn apply(&self, target: &Target, mode: ApplyMode) -> Result<ApplyReport, DisplayError>;

    /// Capture the current layout so it can be put back later (keep-or-revert).
    fn snapshot(&self) -> Result<Snapshot, DisplayError>;

    /// Put a snapshot's layout back. No-op if it's already in place.
    fn restore(&self, snap: &Snapshot) -> Result<RestoreReport, DisplayError>;
}

/// Opaque, backend-specific layout capture. `displays` is the portable view.
pub struct Snapshot {
    pub displays: Vec<Display>,
    inner: Box<dyn std::any::Any + Send>,
}

impl Snapshot {
    pub(crate) fn new(displays: Vec<Display>, inner: impl std::any::Any + Send) -> Self {
        Self {
            displays,
            inner: Box::new(inner),
        }
    }

    pub(crate) fn inner<T: 'static>(&self) -> Option<&T> {
        self.inner.downcast_ref()
    }
}

/// What `restore` did.
#[derive(Debug, Clone)]
pub struct RestoreReport {
    /// Layout already matched the snapshot; nothing was sent.
    pub noop: bool,
    pub notes: Vec<String>,
}

/// How far `apply` may go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplyMode {
    /// Build and describe the native call. Nothing is sent to the OS.
    DryRun,
    /// Like `DryRun`, plus ask the backend to validate the call without applying
    /// it, where the backend has such a mode (Mutter: method 0 = verify).
    Verify,
    /// Really change the displays, then confirm (and roll back on mismatch).
    Real,
}

/// What `apply` did or would do.
#[derive(Debug, Clone)]
pub struct ApplyReport {
    /// Already in the target state; nothing would be called.
    pub noop: bool,
    /// The exact native call, rendered for humans.
    pub call: Option<String>,
    /// Fallbacks taken while resolving/planning.
    pub notes: Vec<String>,
    /// The backend validated the call (`ApplyMode::Verify`).
    pub verified_by_backend: bool,
    /// `ApplyMode::Real`: the change was sent and confirmed by re-reading.
    pub applied: bool,
    /// `ApplyMode::Real`: (ms after send, layout summary) for each distinct
    /// state seen while confirming. Shows how long a waking monitor took.
    pub confirm_timeline: Vec<(u128, String)>,
}

/// Pick the backend for the current session.
pub fn detect() -> Result<Box<dyn DisplayBackend>, DisplayError> {
    #[cfg(target_os = "linux")]
    {
        linux::detect()
    }
    #[cfg(windows)]
    {
        windows::detect()
    }
    #[cfg(target_os = "macos")]
    {
        macos::detect()
    }
    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    {
        Err(DisplayError("no display backend for this OS".into()))
    }
}
