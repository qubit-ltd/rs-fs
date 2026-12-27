// =============================================================================
//    Copyright (c) 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================
//! Concrete asynchronous file writer handle.

use std::fmt::Debug;
use std::fmt::Formatter;
use std::fmt::Result as FmtResult;
use std::io::Error as IoError;
use std::io::ErrorKind as IoErrorKind;
use std::io::Result as IoResult;
use std::pin::Pin;
use std::task::Context;
use std::task::Poll;

use qubit_io::AsyncOutput;
use qubit_io::TransferError;
use qubit_io::TransferProgress;

use crate::error::FsEffectState;
use crate::error::FsError;
use crate::error::FsErrorKind;
use crate::error::FsOperation;
use crate::error::RecoveryCleanupState;
use crate::facade::facade_core::FacadeCore;
use crate::facade::internal::ByteBudget;
use crate::facade::internal::FileSystemResource;
use crate::facade::internal::RecoveryCleanupGuard;
use crate::metadata::AchievedAtomicity;
use crate::metadata::AtomicityRequirement;
use crate::metadata::DurabilityRequirement;
use crate::metadata::OpenedFileInfo;
use crate::metadata::WriteOutcome;
use crate::spi::AsyncFileWriteSession;
use crate::spi::SpiFuture;
use crate::write::WriteAbortOutcome;
use crate::write::WriteFailure;
use crate::write::WriteFailureState;
use crate::write::WriterState;

/// Type-erased asynchronous provider write session associated with a file.
///
/// # Examples
///
/// This example uses an isolated in-memory provider fixture.
///
/// ```rust
/// # mod support { include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/common/rustdoc_support.rs")); }
/// # use support::*;
/// # let (filesystem, _) = async_recording_spi::async_recording_file_system(Default::default());
/// # poll_support::ready(async {
/// use qubit_fs::Path;
/// use qubit_fs::write::WriteOptions;
/// use qubit_fs::write::WriterState;
/// use qubit_io::AsyncOutput;
///
/// let mut writer = filesystem.open_writer(&Path::parse("/report")?, WriteOptions::default()).await?;
/// writer.write_fully_async(b"bytes").await?;
/// writer.commit_async().await?;
/// assert_eq!(WriterState::Committed, writer.state());
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// # }).unwrap();
/// ```
pub struct AsyncFileWriter {
    /// Pinned provider write session.
    session: Pin<Box<dyn AsyncFileWriteSession>>,
    /// Stable identity and metadata captured at open time.
    info: OpenedFileInfo,
    /// Current publication lifecycle state.
    state: WriterState,
    /// Whether this session has ever had confirmed publication evidence.
    confirmed_publication: bool,
    /// Current state of explicit provider cleanup.
    cleanup_state: RecoveryCleanupState,
    /// Atomicity required by the caller.
    atomicity: AtomicityRequirement,
    /// Durability required by the caller.
    durability: DurabilityRequirement,
    /// Provider identifier attached to facade-generated errors.
    provider: Box<str>,
    /// Optional inclusive byte limit for this write session.
    write_budget: Option<ByteBudget>,
    /// Bytes accepted by the provider session so far.
    written_bytes: u64,
}

impl AsyncFileWriter {
    /// Wraps an already-open asynchronous provider write session.
    ///
    /// # Parameters
    /// - `session`: Runtime-neutral asynchronous write session.
    /// - `info`: File identity and optional open-time metadata snapshot.
    /// - `atomicity`: Required publication atomicity for the write.
    /// - `durability`: Required durability level for successful publication.
    /// - `provider`: Provider identifier attached to facade-generated errors.
    /// - `max_write_bytes`: Optional inclusive byte limit for this session.
    ///
    /// # Returns
    /// A concrete writer in [`WriterState::Open`].
    #[inline]
    #[must_use]
    pub(crate) fn new(
        info: OpenedFileInfo,
        session: Box<dyn AsyncFileWriteSession>,
        atomicity: AtomicityRequirement,
        durability: DurabilityRequirement,
        provider: &str,
        max_write_bytes: Option<u64>,
    ) -> Self {
        Self {
            session: Box::into_pin(session),
            info,
            state: WriterState::Open,
            confirmed_publication: false,
            cleanup_state: RecoveryCleanupState::Pending,
            atomicity,
            durability,
            provider: provider.into(),
            write_budget: max_write_bytes
                .map(|maximum| FacadeCore::byte_budget(FileSystemResource::WriteBytes, maximum)),
            written_bytes: 0,
        }
    }

    /// Returns the fixed identity and open-time metadata snapshot.
    ///
    /// # Returns
    /// Information captured when the writer was opened.
    #[inline]
    #[must_use]
    pub fn info(&self) -> &OpenedFileInfo {
        &self.info
    }

    /// Returns the current lifecycle state.
    ///
    /// # Returns
    /// Current writer state.
    #[inline]
    #[must_use]
    pub const fn state(&self) -> WriterState {
        self.state
    }

    /// Returns whether this writer session has confirmed publication at any
    /// time.
    ///
    /// # Returns
    /// `true` when a commit or abort outcome confirmed publication. `false`
    /// does not prove that publication did not occur.
    #[inline]
    #[must_use]
    pub const fn has_confirmed_publication(&self) -> bool {
        self.confirmed_publication
    }

    /// Returns the state of explicit provider cleanup for this session.
    ///
    /// # Returns
    /// The latest cleanup state, independently of publication history.
    #[inline]
    #[must_use]
    pub const fn cleanup_state(&self) -> RecoveryCleanupState {
        self.cleanup_state
    }

    /// Asynchronously publishes bytes accepted by this session.
    ///
    /// A definite failure retains the open session for retry or abort. An
    /// indeterminate failure retains the session and changes its observable
    /// state to [`WriterState::Indeterminate`]. Once the returned future has
    /// been polled, dropping it before completion also makes the writer
    /// indeterminate because publication may already have started. Dropping an
    /// unpolled future leaves the writer open. Only a failure in
    /// [`WriteFailureState::RetryableNotPublished`] leaves the writer open for
    /// another explicit commit attempt. [`WriteFailureState::NotPublished`]
    /// allows only a valid abort; it does not make commit retryable.
    ///
    /// # Returns
    /// A future resolving to the actual publication outcome.
    ///
    /// # Errors
    /// The future returns [`WriteFailure`] when the provider fails publication
    /// or violates the requested atomicity, durability, or byte-count
    /// contract. The failure state records what is known about publication.
    pub fn commit_async(&mut self) -> SpiFuture<'_, Result<WriteOutcome, WriteFailure>> {
        if self.state != WriterState::Open {
            let publication_state = if self.confirmed_publication {
                WriteFailureState::Published
            } else {
                self.state.publication_failure_state()
            };
            let error = self.invalid_state(
                FsOperation::CommitWriter,
                "writer cannot be committed in its current state",
            );
            return Box::pin(async move { Err(WriteFailure::new(error, publication_state)) });
        }
        Box::pin(async move {
            self.state = WriterState::Indeterminate;
            let result = self.session.as_mut().commit_async().await;
            match result {
                Ok(outcome) => {
                    self.confirmed_publication = true;
                    self.state = WriterState::Committed;
                    if self.atomicity == AtomicityRequirement::Required
                        && outcome.atomicity() != AchievedAtomicity::Atomic
                    {
                        self.state = WriterState::Published;
                        return Err(WriteFailure::new(
                            FsError::new(
                                FsErrorKind::ProviderContractViolation,
                                FsOperation::CommitWriter,
                                "provider reported non-atomic success for an atomic-required write",
                            )
                            .with_path(self.info.path().clone())
                            .with_provider(&self.provider)
                            .with_effect_state(FsEffectState::Applied),
                            WriteFailureState::Published,
                        ));
                    }
                    if self.durability == DurabilityRequirement::Required && !outcome.durable() {
                        self.state = WriterState::Published;
                        return Err(WriteFailure::new(
                            FsError::new(
                                FsErrorKind::ProviderContractViolation,
                                FsOperation::CommitWriter,
                                "provider reported non-durable success for a durability-required write",
                            )
                            .with_path(self.info.path().clone())
                            .with_provider(&self.provider)
                            .with_effect_state(FsEffectState::Applied),
                            WriteFailureState::Published,
                        ));
                    }
                    if let Some(bytes_written) = outcome.bytes_written()
                        && bytes_written != self.written_bytes
                    {
                        self.state = WriterState::Published;
                        return Err(WriteFailure::new(
                            FsError::new(
                                FsErrorKind::ProviderContractViolation,
                                FsOperation::CommitWriter,
                                "provider reported a byte count different from the bytes accepted by the writer",
                            )
                            .with_path(self.info.path().clone())
                            .with_provider(&self.provider)
                            .with_effect_state(FsEffectState::Applied),
                            WriteFailureState::Published,
                        ));
                    }
                    Ok(outcome)
                }
                Err(failure) => {
                    if failure.state() == WriteFailureState::Published {
                        self.confirmed_publication = true;
                    }
                    self.state = match failure.state() {
                        WriteFailureState::RetryableNotPublished => WriterState::Open,
                        WriteFailureState::NotPublished => WriterState::NotPublished,
                        WriteFailureState::Published => WriterState::Published,
                        WriteFailureState::Indeterminate => WriterState::Indeterminate,
                    };
                    let (error, state) = failure.into_parts();
                    Err(WriteFailure::new(
                        self.contextual_error(error, FsOperation::CommitWriter),
                        state,
                    ))
                }
            }
        })
    }

    /// Asynchronously aborts this session and its provider staging resources.
    ///
    /// Once polled, cancellation before completion leaves the writer
    /// indeterminate. A definite provider failure restores the state from
    /// which abort was started; an indeterminate provider failure does not.
    /// Automatic drop cancellation is disabled for an indeterminate writer.
    ///
    /// # Returns
    /// A future resolving to the provider-confirmed destination publication
    /// state after cleanup. Every `Ok` confirms cleanup;
    /// `Indeterminate` means only that destination publication is unknown.
    ///
    /// # Errors
    /// The future returns an [`FsError`] when provider cleanup fails. The error
    /// includes the operation context available from the facade.
    pub fn abort_async(&mut self) -> SpiFuture<'_, crate::error::FsResult<WriteAbortOutcome>> {
        if self.cleanup_state == RecoveryCleanupState::Completed
            || !matches!(
                self.state,
                WriterState::Open | WriterState::NotPublished | WriterState::Published | WriterState::Indeterminate
            )
        {
            let error = self.invalid_state(
                FsOperation::AbortWriter,
                "writer cannot be aborted in its current state",
            );
            return Box::pin(async move { Err(error) });
        }
        Box::pin(async move {
            let previous_state = self.state;
            self.state = WriterState::Indeterminate;
            let mut cleanup = RecoveryCleanupGuard::start(&mut self.cleanup_state);
            let result = self.session.as_mut().abort_async().await;
            cleanup.finish(result.is_ok());
            drop(cleanup);
            match result {
                Ok(outcome) => {
                    if outcome == WriteAbortOutcome::Published {
                        self.confirmed_publication = true;
                    }
                    self.state = match outcome {
                        WriteAbortOutcome::NotPublished => WriterState::Aborted,
                        WriteAbortOutcome::Published => WriterState::Published,
                        WriteAbortOutcome::Indeterminate => WriterState::Indeterminate,
                    };
                    Ok(outcome)
                }
                Err(error) => {
                    if !error.has_indeterminate_effect() {
                        self.state = previous_state;
                    }
                    Err(self.contextual_error(error, FsOperation::AbortWriter))
                }
            }
        })
    }

    /// Returns the bytes accepted by the underlying write session.
    ///
    /// # Returns
    /// Total bytes accepted by the provider so far.
    #[inline]
    #[must_use]
    pub(crate) const fn written_bytes(&self) -> u64 {
        self.written_bytes
    }

    /// Records that cancellation interrupted an operation using this writer.
    #[inline]
    pub(crate) fn mark_indeterminate(&mut self) {
        self.state = WriterState::Indeterminate;
    }

    /// Builds a stable invalid-state error.
    ///
    /// # Parameters
    /// - `operation`: Filesystem operation associated with the error.
    /// - `message`: Stable description included in the invalid-state error.
    ///
    /// # Returns
    /// An error carrying the writer path and provider context.
    fn invalid_state(&self, operation: FsOperation, message: &str) -> FsError {
        FsError::new(FsErrorKind::InvalidState, operation, message)
            .with_path(self.info.path().clone())
            .with_provider(&self.provider)
    }

    /// Builds a byte-transfer error after lifecycle completion.
    ///
    /// # Returns
    /// A broken-pipe error with the writer's invalid-state context.
    fn closed_io_error(&self) -> IoError {
        IoError::new(
            IoErrorKind::BrokenPipe,
            self.invalid_state(FsOperation::Write, "writer no longer accepts bytes"),
        )
    }

    /// Checks whether a provider write can fit in the session budget.
    ///
    /// # Parameters
    /// - `count`: Byte count checked against or added to the session budget.
    ///
    /// # Returns
    /// The byte count converted to the filesystem's `u64` accounting domain.
    ///
    /// # Errors
    /// Returns an I/O error if conversion fails or the configured byte budget
    /// would be exceeded.
    fn check_write_limit(&self, count: usize) -> IoResult<u64> {
        let count = FacadeCore::quantity_from_usize(count, FsOperation::Write, self.info.path(), &self.provider)
            .map_err(FsError::into_io_error)?;
        if let Some(budget) = &self.write_budget
            && let Err(error) = budget.check_available(count)
        {
            return Err(FacadeCore::budget_error(
                error,
                FsOperation::Write,
                self.info.path(),
                &self.provider,
                "write session exceeds the provider byte limit",
            )
            .into_io_error());
        }
        Ok(count)
    }

    /// Records bytes accepted by the provider in the public `u64` accounting
    /// domain.
    ///
    /// # Parameters
    /// - `count`: Byte count checked against or added to the session budget.
    ///
    /// # Returns
    /// `Ok(())` after the accepted byte count has been recorded.
    ///
    /// # Errors
    /// Returns an I/O error if conversion fails, the configured budget is
    /// exceeded, or the cumulative count overflows.
    fn record_written_bytes(&mut self, count: usize) -> IoResult<()> {
        let count = FacadeCore::quantity_from_usize(count, FsOperation::Write, self.info.path(), &self.provider)
            .map_err(FsError::into_io_error)?;
        if let Some(error) = self
            .write_budget
            .as_mut()
            .and_then(|budget| budget.try_consume(count).err())
        {
            return Err(FacadeCore::budget_error(
                error,
                FsOperation::Write,
                self.info.path(),
                &self.provider,
                "write session exceeds the provider byte limit",
            )
            .into_io_error());
        }
        self.written_bytes = self
            .written_bytes
            .checked_add(count)
            .ok_or_else(|| self.byte_count_error())?;
        Ok(())
    }

    /// Builds the error used when native byte accounting exceeds the public
    /// filesystem API's `u64` reporting range.
    ///
    /// # Returns
    /// A resource-limit error with the writer's path and provider context.
    fn byte_count_error(&self) -> IoError {
        FsError::new(
            FsErrorKind::ResourceLimitExceeded,
            FsOperation::Write,
            "write byte count exceeds the filesystem API reporting range",
        )
        .with_path(self.info.path().clone())
        .with_provider(&self.provider)
        .into_io_error()
    }

    /// Adds only missing facade context to a provider lifecycle error.
    ///
    /// # Parameters
    /// - `error`: Failure whose trusted filesystem context is being restored.
    /// - `operation`: Filesystem operation associated with the error.
    ///
    /// # Returns
    /// The error with the operation and any missing path/provider context.
    fn contextual_error(&self, error: FsError, operation: FsOperation) -> FsError {
        error
            .with_operation(operation)
            .with_missing_context(self.info.path(), None, &self.provider)
    }
}

impl AsyncOutput for AsyncFileWriter {
    /// The byte unit accepted by this writer.
    type Item = u8;

    /// Reports whether the provider session buffers output before flushing.
    ///
    /// # Returns
    /// `true` if the provider buffers output, otherwise `false`.
    #[inline]
    fn is_buffered(&self) -> bool {
        self.session.is_buffered()
    }

    /// Polls a provider write while tracking accepted bytes and uncertainty.
    ///
    /// # Parameters
    /// - `cx`: Task context used to poll the provider session.
    /// - `input`: Input bytes containing the requested range.
    /// - `index`: Starting offset of the requested input range.
    /// - `count`: Maximum number of bytes requested from the provider.
    ///
    /// # Returns
    /// A poll result containing the number of bytes accepted or an I/O error.
    ///
    /// # Errors
    /// Returns provider write failures, invalid-state errors, or errors from
    /// enforcing the configured byte limit.
    ///
    /// # Safety
    /// `index` and `count` must identify a valid range within `input`.
    unsafe fn poll_write_unchecked(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        input: &[u8],
        index: usize,
        count: usize,
    ) -> Poll<Result<usize, TransferError>> {
        let this = self.get_mut();
        if count == 0 {
            return Poll::Ready(Ok(0));
        }
        if this.state != WriterState::Open {
            return Poll::Ready(Err(TransferError::from_io(
                this.closed_io_error(),
                TransferProgress::Exact(0),
            )));
        }
        if let Err(error) = this.check_write_limit(count) {
            return Poll::Ready(Err(TransferError::from_io(error, TransferProgress::Exact(0))));
        }
        // SAFETY: The caller guarantees the same range contract required by
        // the wrapped asynchronous output session.
        match unsafe { this.session.as_mut().poll_write_unchecked(cx, input, index, count) } {
            Poll::Ready(Ok(written)) => {
                if written > count {
                    this.state = WriterState::Indeterminate;
                    return Poll::Ready(Err(TransferError::from_io(
                        FsError::new(
                            FsErrorKind::ProviderContractViolation,
                            FsOperation::Write,
                            "provider reported accepting more bytes than requested",
                        )
                        .with_effect_state(FsEffectState::Indeterminate)
                        .with_path(this.info.path().clone())
                        .with_provider(&this.provider)
                        .into_io_error(),
                        TransferProgress::Exact(0),
                    )));
                }
                if let Err(error) = this.record_written_bytes(written) {
                    this.state = WriterState::Indeterminate;
                    return Poll::Ready(Err(TransferError::from_io(error, TransferProgress::Exact(0))));
                }
                if count > 0 && written == 0 && this.written_bytes > 0 {
                    this.state = WriterState::Indeterminate;
                }
                Poll::Ready(Ok(written))
            }
            Poll::Ready(Err(error)) => {
                this.state = WriterState::Indeterminate;
                Poll::Ready(Err(error))
            }
            Poll::Pending => Poll::Pending,
        }
    }

    /// Polls the provider flush and marks the writer indeterminate on failure.
    ///
    /// # Parameters
    /// - `cx`: Task context used to poll the provider session.
    ///
    /// # Returns
    /// A poll result containing success or an I/O error.
    ///
    /// # Errors
    /// Returns an I/O error from the provider or an invalid-state error when
    /// the writer is not open.
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), TransferError>> {
        let this = self.get_mut();
        if this.state != WriterState::Open {
            return Poll::Ready(Err(TransferError::from_io(
                this.closed_io_error(),
                TransferProgress::Exact(0),
            )));
        }
        match this.session.as_mut().poll_flush(cx) {
            Poll::Ready(Ok(())) => Poll::Ready(Ok(())),
            Poll::Ready(Err(error)) => {
                this.state = WriterState::Indeterminate;
                Poll::Ready(Err(error))
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl Debug for AsyncFileWriter {
    /// Formats lifecycle facts without exposing the provider session.
    /// # Parameters
    /// - `formatter`: Formatter receiving the diagnostic representation.
    ///
    /// # Returns
    /// The formatter's result after writing the diagnostic representation.
    #[inline]
    fn fmt(&self, formatter: &mut Formatter<'_>) -> FmtResult {
        formatter
            .debug_struct("AsyncFileWriter")
            .field("info", &self.info)
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

impl Drop for AsyncFileWriter {
    /// Requests provider cancellation when this writer still owns live work.
    fn drop(&mut self) {
        if self.cleanup_state != RecoveryCleanupState::Completed
            && matches!(
                self.state,
                WriterState::Open | WriterState::NotPublished | WriterState::Published
            )
        {
            self.session.as_mut().cancel_on_drop();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::pin::Pin;
    use std::task::Context;
    use std::task::Poll;
    use std::task::Waker;

    use qubit_io::AsyncOutput;
    use qubit_io::TransferError;

    use super::AsyncFileWriter;
    use crate::error::FsResult;
    use crate::metadata::AchievedAtomicity;
    use crate::metadata::AtomicityRequirement;
    use crate::metadata::DurabilityRequirement;
    use crate::metadata::FileSystemId;
    use crate::metadata::OpenedFileInfo;
    use crate::metadata::PublicationMethod;
    use crate::metadata::WriteOutcome;
    use crate::path::Path;
    use crate::spi::AsyncFileWriteSession;
    use crate::spi::SpiFuture;
    use crate::write::WriteAbortOutcome;
    use crate::write::WriteFailure;
    use crate::write::WriterState;

    struct Session;

    impl AsyncOutput for Session {
        type Item = u8;

        fn is_buffered(&self) -> bool {
            false
        }

        unsafe fn poll_write_unchecked(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            _: &[u8],
            _: usize,
            count: usize,
        ) -> Poll<Result<usize, TransferError>> {
            Poll::Ready(Ok(count))
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), TransferError>> {
            Poll::Ready(Ok(()))
        }
    }

    impl AsyncFileWriteSession for Session {
        fn commit_async<'a>(self: Pin<&'a mut Self>) -> SpiFuture<'a, Result<WriteOutcome, WriteFailure>> {
            Box::pin(async {
                Ok(WriteOutcome::new(
                    AchievedAtomicity::Atomic,
                    PublicationMethod::AtomicRename,
                ))
            })
        }

        fn abort_async<'a>(self: Pin<&'a mut Self>) -> SpiFuture<'a, FsResult<WriteAbortOutcome>> {
            Box::pin(async { Ok(WriteAbortOutcome::NotPublished) })
        }
    }

    #[test]
    fn test_zero_length_write_preserves_bytes_after_nonempty_write() {
        let info = OpenedFileInfo::new(
            FileSystemId::new("async-writer-test").unwrap(),
            Path::parse("/zero-write").unwrap(),
        );
        let mut writer = AsyncFileWriter::new(
            info,
            Box::new(Session),
            AtomicityRequirement::default(),
            DurabilityRequirement::default(),
            "async-writer-test",
            None,
        );
        let mut cx = Context::from_waker(Waker::noop());
        assert!(matches!(
            unsafe { Pin::new(&mut writer).poll_write_unchecked(&mut cx, b"x", 0, 1) },
            Poll::Ready(Ok(1))
        ));
        assert_eq!(1, writer.written_bytes());

        let written_bytes = writer.written_bytes();
        assert!(matches!(
            unsafe { Pin::new(&mut writer).poll_write_unchecked(&mut cx, b"", 0, 0) },
            Poll::Ready(Ok(0))
        ));
        assert_eq!(written_bytes, writer.written_bytes());
    }

    #[test]
    fn test_write_flush_commit_and_abort_lifecycle() {
        let info = OpenedFileInfo::new(
            FileSystemId::new("async-writer-test").unwrap(),
            Path::parse("/lifecycle").unwrap(),
        );
        let mut writer = AsyncFileWriter::new(
            info,
            Box::new(Session),
            AtomicityRequirement::default(),
            DurabilityRequirement::default(),
            "async-writer-test",
            None,
        );
        let mut cx = Context::from_waker(Waker::noop());

        assert_eq!(WriterState::Open, writer.state());
        assert!(!writer.is_buffered());
        assert!(matches!(
            unsafe { Pin::new(&mut writer).poll_write_unchecked(&mut cx, b"payload", 0, 7) },
            Poll::Ready(Ok(7))
        ));
        assert!(matches!(Pin::new(&mut writer).poll_flush(&mut cx), Poll::Ready(Ok(()))));
        let mut commit = writer.commit_async();
        assert!(matches!(commit.as_mut().poll(&mut cx), Poll::Ready(Ok(_))));
        drop(commit);
        assert_eq!(WriterState::Committed, writer.state());
        assert!(writer.has_confirmed_publication());

        let info = OpenedFileInfo::new(
            FileSystemId::new("async-writer-test").unwrap(),
            Path::parse("/abort").unwrap(),
        );
        let mut writer = AsyncFileWriter::new(
            info,
            Box::new(Session),
            AtomicityRequirement::default(),
            DurabilityRequirement::default(),
            "async-writer-test",
            None,
        );
        let mut abort = writer.abort_async();
        assert!(matches!(
            abort.as_mut().poll(&mut cx),
            Poll::Ready(Ok(WriteAbortOutcome::NotPublished))
        ));
        drop(abort);
        assert_eq!(WriterState::Aborted, writer.state());
    }
}
