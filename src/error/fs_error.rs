// =============================================================================
//    Copyright (c) 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================
//! Concrete filesystem error type.

use std::error::Error;
use std::fmt::Debug;
use std::fmt::Display;
use std::fmt::Formatter;
use std::fmt::Result as FmtResult;
use std::io;

use qubit_io::TransferError;

use crate::error::FsEffectState;
use crate::error::FsErrorKind;
use crate::error::FsOperation;
use crate::error::error_source::scan_primary_sources;
use crate::error::source_scan::SourceScan;
use crate::metadata::FileSystemCapability;
use crate::path::Path;

/// Provider-neutral filesystem error with operation and path context.
///
/// [`Debug`] and [`Display`] never expand the retained source error because a
/// lower-level SDK or transport diagnostic may contain credentials. `Debug`
/// reports only whether a source exists; explicit diagnostic code may inspect
/// it through [`Error::source`]. The message supplied by constructors must
/// already be scrubbed of secret material.
///
/// # Examples
///
/// ```
/// use qubit_fs::Path;
/// use qubit_fs::error::FsError;
/// use qubit_fs::error::FsErrorKind;
/// use qubit_fs::error::FsOperation;
///
/// let path = Path::parse("/reports/latest.csv")?;
/// let error = FsError::new(FsErrorKind::NotFound, FsOperation::Stat, "object missing")
///     .with_path(path.clone());
/// assert_eq!(FsErrorKind::NotFound, error.kind());
/// assert_eq!(Some(&path), error.path());
///
/// # Ok::<(), qubit_fs::FsError>(())
/// ```
#[must_use = "inspect the filesystem error instead of silently discarding it"]
pub struct FsError {
    /// Error category.
    kind: FsErrorKind,
    /// Operation that produced the error.
    operation: FsOperation,
    /// Concrete path where the operation failed.
    path: Option<Box<Path>>,
    /// Secondary path involved in the operation.
    target: Option<Box<Path>>,
    /// Concrete source entry where a structured operation failed.
    failure_path: Option<Box<Path>>,
    /// Concrete destination entry where a structured operation failed.
    failure_target: Option<Box<Path>>,
    /// Provider id or alias involved in the operation.
    provider: Option<Box<str>>,
    /// Capability needed to satisfy the request, when applicable.
    required_capability: Option<FileSystemCapability>,
    /// Strongest known external effect of the failed operation.
    effect_state: Option<FsEffectState>,
    /// Human-readable, non-sensitive error message.
    message: Box<str>,
    /// Lower-level source error, excluded from automatic formatting.
    source: Option<Box<dyn Error + Send + Sync + 'static>>,
    /// Cleanup failure retained separately from the primary source chain.
    cleanup_error: Option<Box<Self>>,
}

impl FsError {
    /// Creates a filesystem error without path or provider context.
    ///
    /// # Parameters
    /// - `kind`: Provider-neutral error category.
    /// - `operation`: Operation that produced the error.
    /// - `message`: Human-readable diagnostic message that must not contain
    ///   credentials or other secret material.
    ///
    /// # Returns
    /// New filesystem error.
    #[inline]
    pub fn new(kind: FsErrorKind, operation: FsOperation, message: &str) -> Self {
        Self {
            kind,
            operation,
            path: None,
            target: None,
            failure_path: None,
            failure_target: None,
            provider: None,
            required_capability: None,
            effect_state: None,
            message: message.into(),
            source: None,
            cleanup_error: None,
        }
    }

    /// Creates a filesystem error that wraps a lower-level source error.
    ///
    /// # Type Parameters
    ///
    /// - `E`: Concrete error type preserved as the underlying error source.
    ///
    /// # Parameters
    /// - `kind`: Provider-neutral error category.
    /// - `operation`: Operation that produced the error.
    /// - `message`: Human-readable diagnostic message that must not contain
    ///   credentials or other secret material.
    /// - `source`: Lower-level error to preserve. Its formatting may contain
    ///   secrets and is therefore never expanded by this type's `Debug` or
    ///   `Display` implementation.
    ///
    /// # Returns
    /// New filesystem error with source context.
    #[inline]
    pub fn with_source<E>(kind: FsErrorKind, operation: FsOperation, message: &str, source: E) -> Self
    where
        E: Error + Send + Sync + 'static,
    {
        Self {
            source: Some(Box::new(source)),
            ..Self::new(kind, operation, message)
        }
    }

    /// Creates an invalid-path error.
    ///
    /// # Parameters
    /// - `operation`: Operation that rejected the path.
    /// - `message`: Human-readable reason.
    ///
    /// # Returns
    /// Invalid-path filesystem error.
    #[inline]
    pub fn invalid_path(operation: FsOperation, message: &str) -> Self {
        Self::new(FsErrorKind::InvalidPath, operation, message)
    }

    /// Wraps a byte-stream error with filesystem operation context.
    ///
    /// # Parameters
    /// - `error`: Lower-level stream error.
    /// - `operation`: Filesystem operation in progress when it occurred.
    ///
    /// # Returns
    /// A filesystem error retaining `error` as its source.
    #[inline]
    pub fn from_io(error: io::Error, operation: FsOperation) -> Self {
        let kind = Self::kind_from_io(error.kind());
        Self::with_source(kind, operation, "stream I/O failed", error)
    }

    /// Wraps a byte-transfer error with filesystem operation context.
    ///
    /// # Parameters
    /// - `error`: Transfer failure, including its confirmed progress details.
    /// - `operation`: Filesystem operation in progress when it occurred.
    ///
    /// # Returns
    /// A filesystem error retaining the transfer failure as its source.
    #[inline]
    pub(crate) fn from_transfer(error: TransferError, operation: FsOperation) -> Self {
        let transfer_kind = Self::transfer_io_kind(&error);
        let source_error = Self::find_transfer_source(&error).map(|source| {
            (
                source.kind,
                source.path.clone(),
                source.target.clone(),
                source.failure_path.clone(),
                source.failure_target.clone(),
                source.provider.clone(),
                source.required_capability,
                source.effect_state,
            )
        });
        let kind = if transfer_kind == Some(io::ErrorKind::InvalidData) {
            // qubit-io uses InvalidData for stream contract violations such as
            // forbidden WouldBlock and Interrupted results.
            if Self::is_direct_data_corruption(&error) {
                FsErrorKind::DataCorruption
            } else {
                FsErrorKind::Io
            }
        } else if source_error.is_some() {
            source_error.as_ref().map_or(FsErrorKind::Io, |source| source.0)
        } else {
            transfer_kind.map_or(FsErrorKind::Io, Self::kind_from_io)
        };
        let mut result = Self::with_source(kind, operation, "stream transfer failed", error);
        if let Some(source) = source_error {
            result.path = source.1;
            result.target = source.2;
            result.failure_path = source.3;
            result.failure_target = source.4;
            result.provider = source.5;
            result.required_capability = source.6;
            result.effect_state = source.7;
        }
        result
    }

    /// Identifies a provider-confirmed corruption carried by a direct transfer
    /// error with exact progress.
    ///
    /// # Parameters
    /// - `error`: Transfer failure to inspect before applying the generic
    ///   `InvalidData` contract-error classification.
    ///
    /// # Returns
    /// `true` only when the direct I/O payload is a typed data-corruption error
    /// with exact confirmed progress.
    fn is_direct_data_corruption(error: &TransferError) -> bool {
        matches!(
            error,
            TransferError::Io {
                cause,
                progress: qubit_io::TransferProgress::Exact(_),
            } if cause.kind() == io::ErrorKind::InvalidData
                && cause
                    .get_ref()
                    .and_then(|source| source.downcast_ref::<Self>())
                    .is_some_and(|source| source.kind() == FsErrorKind::DataCorruption)
        )
    }

    /// Finds an embedded filesystem error through transfer and I/O wrappers.
    ///
    /// # Parameters
    /// - `error`: Transfer error whose cause chain is inspected.
    ///
    /// # Returns
    /// The first embedded filesystem error, if one is present.
    fn find_transfer_source(error: &TransferError) -> Option<&Self> {
        match scan_primary_sources(error, |cause| cause.downcast_ref::<Self>()) {
            SourceScan::Found(source) => Some(source),
            SourceScan::End | SourceScan::BudgetExhausted => None,
        }
    }

    /// Finds the first I/O kind using the same bounded cause ordering.
    ///
    /// # Parameters
    /// - `error`: Transfer error whose cause tree is inspected.
    ///
    /// # Returns
    /// The first I/O error kind, if one is found within the traversal budget.
    fn transfer_io_kind(error: &TransferError) -> Option<io::ErrorKind> {
        match scan_primary_sources(error, |cause| {
            cause.downcast_ref::<io::Error>().and_then(|io_error| {
                let transparent_mirror = io_error.kind() == io::ErrorKind::Other
                    && io_error
                        .get_ref()
                        .and_then(|payload| payload.downcast_ref::<TransferError>())
                        .is_some_and(|transfer| matches!(transfer, TransferError::Mirror { .. }));
                (!transparent_mirror).then(|| io_error.kind())
            })
        }) {
            SourceScan::Found(kind) => Some(kind),
            SourceScan::End | SourceScan::BudgetExhausted => None,
        }
    }

    /// Maps a standard I/O category to its filesystem category.
    ///
    /// # Parameters
    /// - `error_kind`: Standard I/O category to map.
    ///
    /// # Returns
    /// The corresponding filesystem error category.
    #[inline]
    fn kind_from_io(error_kind: io::ErrorKind) -> FsErrorKind {
        match error_kind {
            io::ErrorKind::NotFound => FsErrorKind::NotFound,
            io::ErrorKind::AlreadyExists => FsErrorKind::AlreadyExists,
            io::ErrorKind::DirectoryNotEmpty => FsErrorKind::Conflict,
            io::ErrorKind::NotADirectory => FsErrorKind::NotDirectory,
            io::ErrorKind::IsADirectory => FsErrorKind::IsDirectory,
            io::ErrorKind::PermissionDenied => FsErrorKind::PermissionDenied,
            io::ErrorKind::InvalidInput => FsErrorKind::InvalidOptions,
            io::ErrorKind::Unsupported => FsErrorKind::UnsupportedOperation,
            io::ErrorKind::TimedOut => FsErrorKind::Timeout,
            io::ErrorKind::Interrupted => FsErrorKind::Interrupted,
            io::ErrorKind::StorageFull => FsErrorKind::QuotaExceeded,
            io::ErrorKind::QuotaExceeded => FsErrorKind::QuotaExceeded,
            io::ErrorKind::OutOfMemory => FsErrorKind::ResourceLimitExceeded,
            io::ErrorKind::InvalidData => FsErrorKind::DataCorruption,
            _ => FsErrorKind::Io,
        }
    }

    /// Restores a filesystem error transported through an I/O boundary.
    ///
    /// Provider streams may embed an [`FsError`] inside [`io::Error`]. This
    /// helper recovers that typed error when present; ordinary I/O errors use
    /// [`Self::from_io`] classification instead. An untyped `InvalidData`
    /// remains generic I/O because stream adapters also use it for contract
    /// violations; providers report verified corruption with an embedded typed
    /// error.
    ///
    /// # Parameters
    ///
    /// * `error` - Stream error returned by a reader or writer.
    /// * `operation` - Public filesystem operation consuming the stream.
    /// * `path` - Resource path supplied to that public operation.
    ///
    /// # Returns
    ///
    /// A typed filesystem error with the public operation and path rebound.
    #[allow(dead_code)]
    #[inline]
    pub(crate) fn from_stream_io(error: io::Error, operation: FsOperation, path: &Path) -> Self {
        match error.downcast::<Self>() {
            Ok(error) => error.with_operation(operation).with_path(path.clone()),
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                Self::with_source(FsErrorKind::Io, operation, "stream I/O contract failed", error)
                    .with_path(path.clone())
            }
            Err(error) => Self::from_io(error, operation).with_path(path.clone()),
        }
    }

    /// Returns the provider-neutral error category.
    ///
    /// # Returns
    /// Error category.
    #[inline]
    #[must_use]
    pub fn kind(&self) -> FsErrorKind {
        self.kind
    }

    /// Returns the operation that produced this error.
    ///
    /// # Returns
    /// The provider-neutral operation identifier.
    #[inline]
    #[must_use]
    pub fn operation(&self) -> FsOperation {
        self.operation
    }

    /// Returns the primary path associated with this error.
    ///
    /// # Returns
    /// `Some` when a primary path was attached, or `None` otherwise.
    #[inline]
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Returns the secondary target path associated with this error.
    ///
    /// # Returns
    /// `Some` when a target path was attached, or `None` otherwise.
    #[inline]
    pub fn target(&self) -> Option<&Path> {
        self.target.as_deref()
    }

    /// Returns the concrete source entry where the operation failed.
    ///
    /// # Returns
    /// `Some` when a structured source path was attached for copy, rename, or
    /// similar multi-path operations, or `None` otherwise.
    #[inline]
    pub fn failure_path(&self) -> Option<&Path> {
        self.failure_path.as_deref()
    }

    /// Returns the concrete destination entry where the operation failed.
    ///
    /// # Returns
    /// `Some` when a structured destination path was attached for copy, rename,
    /// or similar multi-path operations, or `None` otherwise.
    #[inline]
    pub fn failure_target(&self) -> Option<&Path> {
        self.failure_target.as_deref()
    }

    /// Returns the provider associated with this error.
    ///
    /// # Returns
    /// `Some` when a canonical provider id was attached, or `None` otherwise.
    #[inline]
    pub fn provider(&self) -> Option<&str> {
        self.provider.as_deref()
    }

    /// Returns the required capability associated with this error.
    ///
    /// # Returns
    /// `Some` when the error describes unsupported functionality or an unmet
    /// semantic requirement, or `None` otherwise.
    #[inline]
    pub fn required_capability(&self) -> Option<FileSystemCapability> {
        self.required_capability
    }

    /// Returns the strongest known external effect of the failed operation.
    ///
    /// # Returns
    ///
    /// `Some` when a provider proved an effect state, or `None` when the error
    /// carries no effect-state claim.
    #[inline]
    pub fn effect_state(&self) -> Option<FsEffectState> {
        self.effect_state
    }

    /// Returns a secondary cleanup failure without changing the primary error
    /// or its source chain.
    ///
    /// # Returns
    /// The abort or cleanup error, when cleanup failed while handling this
    /// error.
    #[inline]
    #[must_use]
    pub fn cleanup_error(&self) -> Option<&Self> {
        self.cleanup_error.as_deref()
    }

    /// Attaches an error raised while cleaning up after this primary failure.
    ///
    /// The cleanup failure remains separately inspectable and does not replace
    /// the primary provider error returned by [`Error::source`].
    ///
    /// # Parameters
    /// - `cleanup_error`: Secondary failure raised during abort or cleanup.
    ///
    /// # Returns
    /// This error with the cleanup failure retained separately.
    #[inline]
    pub fn with_cleanup_error(mut self, cleanup_error: Self) -> Self {
        self.cleanup_error = Some(Box::new(cleanup_error));
        self
    }

    /// Returns whether the operation's external effect cannot be determined.
    #[inline]
    #[must_use]
    pub fn has_indeterminate_effect(&self) -> bool {
        self.kind == FsErrorKind::Indeterminate || self.effect_state == Some(FsEffectState::Indeterminate)
    }

    /// Adds primary path context.
    ///
    /// # Parameters
    /// - `path`: Concrete path where the operation failed. For a two-path
    ///   operation this may be either request path; use [`Self::target`] to
    ///   identify the destination.
    ///
    /// # Returns
    /// Updated filesystem error.
    #[inline]
    pub fn with_path(mut self, path: impl Into<Path>) -> Self {
        self.path = Some(Box::new(path.into()));
        self
    }

    /// Rebinds the error to the public operation that was requested.
    ///
    /// This is useful for convenience operations implemented through another
    /// primitive, such as `exists` implemented through `stat`, while retaining
    /// all path, provider, capability, and source context.
    ///
    /// # Parameters
    /// - `operation`: Public operation whose failure is being returned.
    ///
    /// # Returns
    /// Updated filesystem error.
    #[inline]
    pub fn with_operation(mut self, operation: FsOperation) -> Self {
        self.operation = operation;
        self
    }

    /// Adds secondary target path context.
    ///
    /// # Parameters
    /// - `target`: Destination path of a two-path operation.
    ///
    /// # Returns
    /// Updated filesystem error.
    #[inline]
    pub fn with_target(mut self, target: impl Into<Path>) -> Self {
        self.target = Some(Box::new(target.into()));
        self
    }

    /// Adds the concrete source entry where a structured operation failed.
    ///
    /// # Parameters
    /// - `path`: Concrete source entry where the operation failed.
    ///
    /// # Returns
    /// Updated error with the failure source path attached.
    #[inline]
    pub fn with_failure_path(mut self, path: impl Into<Path>) -> Self {
        self.failure_path = Some(Box::new(path.into()));
        self
    }

    /// Adds the concrete destination entry where a structured operation failed.
    ///
    /// # Parameters
    /// - `target`: Concrete destination entry where the operation failed.
    ///
    /// # Returns
    /// Updated error with the failure destination path attached.
    #[inline]
    pub fn with_failure_target(mut self, target: impl Into<Path>) -> Self {
        self.failure_target = Some(Box::new(target.into()));
        self
    }

    /// Adds provider context.
    ///
    /// # Parameters
    /// - `provider`: Canonical provider id involved in the operation.
    ///
    /// # Returns
    /// Updated filesystem error.
    #[inline]
    pub fn with_provider(mut self, provider: impl Display) -> Self {
        self.provider = Some(provider.to_string().into());
        self
    }

    /// Adds the capability required by an unsupported or unmet request.
    ///
    /// # Parameters
    /// - `capability`: Stable capability required by the request.
    ///
    /// # Returns
    /// Updated filesystem error.
    #[inline]
    pub fn with_required_capability(mut self, capability: FileSystemCapability) -> Self {
        self.required_capability = Some(capability);
        self
    }

    /// Adds the strongest known external effect of the failed operation.
    ///
    /// # Parameters
    ///
    /// * `effect_state` - Provider-neutral effect state proven by the provider.
    ///
    /// # Returns
    ///
    /// Updated filesystem error.
    #[inline]
    pub fn with_effect_state(mut self, effect_state: FsEffectState) -> Self {
        self.effect_state = Some(effect_state);
        self
    }

    /// Converts this filesystem error into a byte-stream error.
    ///
    /// The complete [`FsError`] is retained as the [`io::Error`] source so
    /// callers crossing the open/stream boundary do not lose provider,
    /// operation, or path context.
    ///
    /// # Returns
    /// An I/O error with a corresponding standard category.
    #[inline]
    #[must_use]
    pub fn into_io_error(self) -> io::Error {
        let kind = match self.kind {
            FsErrorKind::NotFound => io::ErrorKind::NotFound,
            FsErrorKind::AlreadyExists => io::ErrorKind::AlreadyExists,
            FsErrorKind::NotDirectory => io::ErrorKind::NotADirectory,
            FsErrorKind::IsDirectory => io::ErrorKind::IsADirectory,
            FsErrorKind::PermissionDenied | FsErrorKind::AuthenticationFailed => io::ErrorKind::PermissionDenied,
            FsErrorKind::InvalidPath
            | FsErrorKind::InvalidUri
            | FsErrorKind::InvalidOptions
            | FsErrorKind::InvalidState => io::ErrorKind::InvalidInput,
            FsErrorKind::UnsupportedOperation | FsErrorKind::UnsupportedCapability => io::ErrorKind::Unsupported,
            FsErrorKind::Timeout => io::ErrorKind::TimedOut,
            FsErrorKind::Interrupted => io::ErrorKind::Interrupted,
            FsErrorKind::Cancelled => io::ErrorKind::Other,
            FsErrorKind::QuotaExceeded => io::ErrorKind::StorageFull,
            FsErrorKind::DataCorruption => io::ErrorKind::InvalidData,
            _ => io::ErrorKind::Other,
        };
        io::Error::new(kind, self)
    }

    /// Replaces untrusted session locations with a known cleanup request.
    ///
    /// # Parameters
    ///
    /// - `operation`: Filesystem operation used for validation or error
    ///   context.
    /// - `path`: Logical path of the resource involved in this operation.
    /// - `provider`: Provider identifier attached to contextual errors.
    pub(crate) fn with_trusted_cleanup_context(
        mut self,
        operation: FsOperation,
        path: Option<&Path>,
        provider: &str,
    ) -> Self {
        self.operation = operation;
        self.path = path.cloned().map(Box::new);
        self.target = None;
        self.failure_path = None;
        self.failure_target = None;
        self.provider = Some(provider.into());
        self
    }

    /// Adds missing path, target, and provider context without overwriting
    /// provider-supplied details.
    ///
    /// Core resource wrappers use this when an error crosses an abstraction
    /// boundary. It preserves a provider's more specific context while making
    /// generic validation and stream failures actionable to callers.
    ///
    /// # Parameters
    /// - `path`: Fallback primary path for the requested operation.
    /// - `target`: Fallback secondary path, when the operation has one.
    /// - `provider`: Fallback canonical provider id.
    ///
    /// # Returns
    /// Updated error with every previously absent context field filled.
    #[inline]
    pub(crate) fn with_missing_context(mut self, path: &Path, target: Option<&Path>, provider: &str) -> Self {
        if self.path.is_none() {
            self.path = Some(Box::new(path.clone()));
        }
        if self.target.is_none() {
            self.target = target.cloned().map(Box::new);
        }
        if self.provider.is_none() {
            self.provider = Some(provider.into());
        }
        self
    }

    /// Adds provider context only when an error does not already carry it.
    ///
    /// This is used by operations that have no meaningful logical path, such
    /// as provider capability checks performed before temporary resource
    /// creation.
    ///
    /// # Parameters
    ///
    /// - `provider`: Provider identifier attached to contextual errors.
    #[inline]
    pub(crate) fn with_missing_provider(mut self, provider: &str) -> Self {
        if self.provider.is_none() {
            self.provider = Some(provider.into());
        }
        self
    }
}

impl Debug for FsError {
    /// Formats safe error facts without expanding the underlying source.
    ///
    /// # Parameters
    ///
    /// - `formatter`: Formatter receiving the safe error representation.
    #[inline]
    fn fmt(&self, formatter: &mut Formatter<'_>) -> FmtResult {
        formatter
            .debug_struct("FsError")
            .field("kind", &self.kind)
            .field("operation", &self.operation)
            .field("path", &self.path.as_deref())
            .field("target", &self.target.as_deref())
            .field("failure_path", &self.failure_path.as_deref())
            .field("failure_target", &self.failure_target.as_deref())
            .field("provider", &self.provider)
            .field("required_capability", &self.required_capability)
            .field("effect_state", &self.effect_state)
            .field("message", &self.message)
            .field("source_present", &self.source.is_some())
            .field("cleanup_error_present", &self.cleanup_error.is_some())
            .finish()
    }
}

impl Display for FsError {
    /// Formats the operation, category, and non-secret diagnostic message.
    ///
    /// # Parameters
    ///
    /// - `formatter`: Formatter receiving the non-secret error message.
    #[inline]
    fn fmt(&self, formatter: &mut Formatter<'_>) -> FmtResult {
        write!(
            formatter,
            "{:?} failed with {:?}: {}",
            self.operation, self.kind, self.message,
        )
    }
}

impl Error for FsError {
    /// Returns the preserved lower-level error, if one was attached.
    ///
    /// # Parameters
    ///
    /// - `self`: Filesystem error whose lower-level source is requested.
    #[inline]
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.source.as_deref().map(|source| source as &(dyn Error + 'static))
    }
}
