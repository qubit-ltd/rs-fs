// =============================================================================
//    Copyright (c) 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================
//! Concrete synchronous file reader handle.

use std::fmt::Debug;
use std::fmt::Formatter;
use std::fmt::Result as FmtResult;
use std::io::Error as IoError;
use std::io::ErrorKind as IoErrorKind;

use qubit_io::ByteInput;
use qubit_io::Input;
use qubit_io::TransferError;

use crate::error::FsEffectState;
use crate::error::FsError;
use crate::error::FsErrorKind;
use crate::metadata::OpenedFileInfo;

/// Type-erased byte input explicitly associated with an opened file.
///
/// Aggregate reads retry ordinary interruptions and typed interruptions whose
/// effect is absent or [`FsEffectState::Unchanged`]. A typed interruption with
/// another effect, or with a conflicting error kind, is returned with outer
/// [`IoErrorKind::Other`]. The raw I/O error's direct payload is the original
/// failed-call [`TransferError`], whose raw I/O error contains the original
/// [`FsError`]. Inspect those layers in that order before reading the effect.
/// A failed aggregate read may already have written a prefix into its
/// destination buffer; its aggregate progress can include that prefix, and the
/// bytes are not rolled back.
///
/// # Examples
///
/// The example runs against an isolated in-memory fixture. Applications obtain
/// their configured facade from a provider or registry integration.
///
/// ```rust
/// # mod support { include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/common/rustdoc_support.rs")); }
/// # let filesystem = support::rustdoc_provider::filesystem();
/// use qubit_fs::read::FileReader;
/// use qubit_fs::Path;
/// use qubit_fs::read::ReadOptions;
/// use qubit_io::Input;
/// use qubit_io::TransferError;
/// use qubit_io::TransferProgress;
/// use qubit_fs::error::FsEffectState;
/// use qubit_fs::error::FsError;
/// use qubit_fs::error::FsErrorKind;
/// use qubit_fs::error::FsOperation;
/// use std::error::Error;
/// use std::io;
///
/// let mut reader: FileReader = filesystem.open_reader(&Path::parse("/report")?, ReadOptions::default())?;
/// let mut prefix = [0; 3];
/// assert_eq!(3, reader.read_fully(&mut prefix)?);
/// assert_eq!(*b"rep", prefix);
///
/// // Model the nested error returned for a provider interruption that may
/// // already have taken effect. Public callers inspect the outer layers first.
/// let typed = FsError::with_source(
///     FsErrorKind::Interrupted,
///     FsOperation::Read,
///     "provider read interrupted",
///     io::Error::other("provider detail"),
/// )
/// .with_path(Path::parse("/report")?)
/// .with_provider("example-provider")
/// .with_effect_state(FsEffectState::Applied);
/// let failed_call = TransferError::from_io(
///     typed.into_io_error(),
///     TransferProgress::Exact(0),
/// );
/// let failure = TransferError::from_io(
///     io::Error::other(failed_call),
///     TransferProgress::Exact(0),
/// );
/// let outer = failure.raw_io_error().expect("outer I/O error");
/// assert_eq!(io::ErrorKind::Other, outer.kind());
/// let failed_call = outer
///     .get_ref()
///     .and_then(|source| source.downcast_ref::<TransferError>())
///     .expect("direct payload is the failed-call transfer error");
/// assert_eq!(TransferProgress::Exact(0), failed_call.progress());
/// let typed = failed_call
///     .raw_io_error()
///     .and_then(io::Error::get_ref)
///     .and_then(|source| source.downcast_ref::<FsError>())
///     .expect("nested payload is the typed filesystem error");
/// assert_eq!(FsErrorKind::Interrupted, typed.kind());
/// assert_eq!(Some(FsEffectState::Applied), typed.effect_state());
/// assert_eq!(FsOperation::Read, typed.operation());
/// assert_eq!(Some("example-provider"), typed.provider());
/// assert!(Error::source(typed).is_some());
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub struct FileReader {
    /// Provider byte input.
    inner: Box<dyn ByteInput + Send>,
    /// Stable identity and metadata captured at open time.
    info: OpenedFileInfo,
}

impl FileReader {
    /// Wraps a provider byte input with its fixed file identity.
    ///
    /// Calling this constructor is the explicit provider adaptation step. An
    /// arbitrary [`Input`] does not automatically become a file reader.
    ///
    /// # Parameters
    /// - `info`: File identity and optional open-time metadata snapshot.
    /// - `inner`: Already-open byte input.
    ///
    /// # Returns
    /// A concrete file reader handle.
    #[inline]
    #[must_use]
    pub(crate) fn new(info: OpenedFileInfo, inner: Box<dyn ByteInput + Send>) -> Self {
        Self { inner, info }
    }

    /// Returns the fixed identity and open-time metadata snapshot.
    ///
    /// # Returns
    /// Information captured when the reader was opened.
    #[inline]
    #[must_use]
    pub fn info(&self) -> &OpenedFileInfo {
        &self.info
    }
}

impl Input for FileReader {
    /// Byte value yielded by this synchronous reader.
    type Item = u8;

    /// Reports whether the wrapped byte input can satisfy reads from its
    /// buffer.
    ///
    /// # Returns
    /// `true` when the input already buffers bytes for subsequent reads.
    #[inline]
    fn is_buffered(&self) -> bool {
        self.inner.is_buffered()
    }

    /// Reads the requested byte range under the caller's `Input` safety
    /// contract.
    ///
    /// # Parameters
    /// - `output`: Caller-owned destination buffer.
    /// - `index`: Start index of the requested output range.
    /// - `count`: Number of bytes requested from that range.
    ///
    /// # Returns
    /// The number of bytes read, which may be shorter than the requested count.
    ///
    /// # Errors
    /// Returns an error from the wrapped input. A typed interruption whose
    /// effect is not unchanged, or whose error kind conflicts with the outer
    /// interruption, is returned with outer [`IoErrorKind::Other`]. The outer
    /// error's direct payload is the original failed-call [`TransferError`];
    /// its raw I/O error contains the original [`FsError`] and its source and
    /// context. The returned transfer progress is the failed-call progress.
    ///
    /// # Safety
    /// `index..index + count` must be a valid range within `output`, and the
    /// addition must not overflow.
    #[inline]
    unsafe fn read_unchecked(&mut self, output: &mut [u8], index: usize, count: usize) -> Result<usize, TransferError> {
        // SAFETY: The caller guarantees the same range contract required by
        // the wrapped input.
        unsafe { self.inner.read_unchecked(output, index, count) }.map_err(|error| {
            if error.kind() != IoErrorKind::Interrupted {
                return error;
            }
            let unsafe_typed = error
                .raw_io_error()
                .and_then(IoError::get_ref)
                .and_then(|source| source.downcast_ref::<FsError>())
                .is_some_and(|typed| {
                    typed.kind() != FsErrorKind::Interrupted
                        || !matches!(typed.effect_state(), None | Some(FsEffectState::Unchanged))
                });
            if unsafe_typed {
                let progress = error.progress();
                TransferError::from_io(IoError::other(error), progress)
            } else {
                error
            }
        })
    }
}

impl Debug for FileReader {
    /// Formats the reader's stable file information without exposing its input.
    ///
    /// # Parameters
    /// - `formatter`: Destination for the debug representation.
    ///
    /// # Errors
    /// Returns a formatting error if writing the debug representation fails.
    #[inline]
    fn fmt(&self, formatter: &mut Formatter<'_>) -> FmtResult {
        formatter
            .debug_struct("FileReader")
            .field("info", &self.info)
            .finish_non_exhaustive()
    }
}
