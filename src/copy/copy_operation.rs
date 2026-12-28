// =============================================================================
//    Copyright (c) 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================
//! Synchronous copy operation implementation.

use std::io::Error as IoError;
use std::io::ErrorKind as IoErrorKind;

use qubit_io::Output;
use qubit_io::TransferError;
use qubit_io::TransferProgress;

use super::CopyConflictPolicy;
use super::CopyFailure;
use super::CopyFailureState;
use super::CopyOptions;
use super::CopyOutcome;
use super::CopyStats;
use super::fallback_failure_stats;
use super::from_write_failure_state;
use super::from_writer_state;
use super::internal::CopyDeadline;
use super::internal::StreamCopyPlan;
use super::internal::from_completed_stats;
use crate::FileSystem;
use crate::error::FsError;
use crate::error::FsErrorKind;
use crate::error::FsOperation;
use crate::error::FsResult;
use crate::error::OpenFailureStage;
use crate::error::error_source::scan_sources;
use crate::error::source_scan::SourceScan;
use crate::metadata::AchievedAtomicity;
use crate::metadata::FileKind;
use crate::path::Path;
use crate::read::FileReader;
use crate::read::ReadOptions;
use crate::spi::CopyAttempt;
use crate::spi::CopyRequest;
use crate::spi::ProviderOperation;
use crate::spi::ResolvedCopyOptions;
use crate::write::FileWriter;
use crate::write::WriterRecovery;
use crate::write::internal::is_unchanged_open_failure;
use crate::write::internal::open_failure_state;

/// Returns whether a direct writer interruption can be replayed in place.
///
/// # Parameters
/// - `error`: Provider transfer error from one write attempt.
///
/// # Returns
/// `true` only for direct, zero-progress interruptions with no recovery
/// requirement and either no typed filesystem error or an explicit unchanged
/// effect.
fn retryable_write_interruption(error: &TransferError) -> bool {
    let TransferError::Io {
        cause,
        progress: TransferProgress::Exact(0),
    } = error
    else {
        return false;
    };
    if cause.kind() != IoErrorKind::Interrupted {
        return false;
    }
    let mut recovery_required = false;
    let mut typed_error = None;
    let scan = scan_sources(error, |source| {
        if source
            .downcast_ref::<TransferError>()
            .is_some_and(|transfer| matches!(transfer, TransferError::RecoveryRequired { .. }))
        {
            recovery_required = true;
        }
        if typed_error.is_none() {
            typed_error = source
                .downcast_ref::<FsError>()
                .map(|fs_error| (fs_error.kind(), fs_error.effect_state()));
        }
        None::<()>
    });
    if !matches!(scan, SourceScan::End) || recovery_required {
        return false;
    }
    match typed_error {
        None => true,
        Some((kind, effect)) => {
            kind == FsErrorKind::Interrupted && effect == Some(crate::error::FsEffectState::Unchanged)
        }
    }
}

/// Executes one synchronous copy request and retains recovery state on failure.
pub(crate) struct CopyOperation<'a> {
    /// Facade that validates paths and dispatches provider calls.
    filesystem: &'a FileSystem,
    /// Validated source path.
    source: &'a Path,
    /// Validated target path.
    target: &'a Path,
    /// Requested copy policy.
    options: CopyOptions,
    /// Monotonic start used to enforce caller elapsed-time budgets.
    deadline: CopyDeadline,
}

impl<'a> CopyOperation<'a> {
    /// Creates a pending synchronous copy operation.
    ///
    /// # Parameters
    ///
    /// - `filesystem`: Filesystem facade supplying the cached provider policy.
    /// - `source`: Logical path of the source resource.
    /// - `target`: Destination logical path affected by the operation.
    /// - `options`: Copy route, conflict, consistency, and metadata guarantees
    ///   requested by the caller.
    ///
    /// # Returns
    /// A pending operation bound to the validated inputs and elapsed-time
    /// budget.
    #[inline]
    pub(crate) fn new(filesystem: &'a FileSystem, source: &'a Path, target: &'a Path, options: CopyOptions) -> Self {
        let deadline = CopyDeadline::new(options.deadline(), std::time::Instant::now);
        Self {
            filesystem,
            source,
            target,
            options,
            deadline,
        }
    }

    /// Executes the provider attempt or the allowlisted stream fallback.
    ///
    /// # Returns
    /// The provider-confirmed or streamed copy outcome.
    ///
    /// # Errors
    /// Returns a copy failure when preflight, provider execution, fallback, or
    /// outcome validation fails.
    #[allow(clippy::result_large_err)]
    pub(crate) fn execute(self) -> Result<CopyOutcome, CopyFailure> {
        if let Err(error) = self.copy_preflight() {
            return Err(self.contextualize_failure(self.failure(
                error,
                CopyFailureState::Unchanged,
                CopyStats::default(),
                None,
            )));
        }
        if let Some(error) = self.deadline_error() {
            return Err(self.contextualize_failure(self.failure(
                error,
                CopyFailureState::Unchanged,
                CopyStats::default(),
                None,
            )));
        }
        if self.options.max_entries() == Some(0) {
            return Err(self.contextualize_failure(self.failure(
                self.filesystem.core().copy_entry_limit_error(self.source, self.target),
                CopyFailureState::Unchanged,
                CopyStats::default(),
                None,
            )));
        }
        if self.filesystem.core().provider_supports(ProviderOperation::TryCopy) {
            self.execute_provider_attempt()
        } else {
            self.execute_stream_fallback()
                .map_err(|failure| self.contextualize_failure(failure))
        }
    }

    /// Dispatches the provider fast path and falls back only on a decline.
    ///
    /// # Returns
    /// The completed copy outcome from the provider or stream fallback.
    ///
    /// # Errors
    /// Returns a contextual copy failure when provider execution or fallback
    /// fails.
    #[allow(clippy::result_large_err)]
    fn execute_provider_attempt(&self) -> Result<CopyOutcome, CopyFailure> {
        match self.filesystem.spi().try_copy(CopyRequest::new(
            self.source,
            self.target,
            ResolvedCopyOptions::new(
                self.options.clone(),
                self.options
                    .symlink_policy_override()
                    .unwrap_or(self.filesystem.properties().symlink_policy()),
            ),
        )) {
            Ok(CopyAttempt::Completed(outcome)) => {
                let outcome = self.verify_completed_copy(outcome)?;
                if let Some(error) = self.deadline_error() {
                    return Err(self.contextualize_failure(self.failure(
                        error,
                        from_completed_stats(outcome.stats(), outcome.unchanged()),
                        *outcome.stats(),
                        None,
                    )));
                }
                Ok(outcome)
            }
            Err(failure) => {
                let (error, state, stats) = failure.into_parts();
                Err(self.contextualize_failure(self.failure(error, state, stats, None)))
            }
            Ok(CopyAttempt::Declined(_)) => self
                .execute_stream_fallback()
                .map_err(|failure| self.contextualize_failure(failure)),
        }
    }

    /// Verifies that provider success honors requested guarantees.
    ///
    /// # Parameters
    ///
    /// - `outcome`: Provider-reported copy outcome to validate against the
    ///   request.
    ///
    /// # Returns
    /// The provider outcome when it satisfies the requested guarantees.
    ///
    /// # Errors
    /// Returns a copy failure when provider-reported facts violate the request.
    #[allow(clippy::result_large_err)]
    fn verify_completed_copy(&self, outcome: CopyOutcome) -> Result<CopyOutcome, CopyFailure> {
        if let Some(message) = outcome.contract_violation(&self.options) {
            return Err(self.contextualize_failure(self.failure(
                FsError::new(FsErrorKind::ProviderContractViolation, FsOperation::Copy, message),
                outcome.violation_failure_state(&self.options),
                *outcome.stats(),
                None,
            )));
        }
        Ok(outcome)
    }

    /// Performs no-I/O validation before selecting a copy implementation.
    ///
    /// # Errors
    /// Returns a path, options, or capability validation error.
    fn copy_preflight(&self) -> FsResult<()> {
        self.filesystem
            .core()
            .validate_copy_request(self.source, self.target, &self.options)
    }

    /// Streams a copy through facade-owned handles when the provider declines.
    ///
    /// # Returns
    /// The completed streamed copy outcome.
    ///
    /// # Errors
    /// Returns a copy failure when planning, provider I/O, publication, or
    /// cleanup fails.
    #[allow(clippy::result_large_err)]
    fn execute_stream_fallback(&self) -> Result<CopyOutcome, CopyFailure> {
        let plan = StreamCopyPlan::new(
            &self.options,
            self.filesystem.properties().limits(),
            self.source,
            self.target,
        );
        plan.validate_options(self.filesystem.properties().symlink_policy())
            .map_err(|error| self.failure(error, CopyFailureState::Unchanged, CopyStats::default(), None))?;
        if let Some(error) = self.deadline_error() {
            return Err(self.failure(error, CopyFailureState::Unchanged, CopyStats::default(), None));
        }
        self.filesystem
            .core()
            .require_stream_copy_primitives(self.source, self.target)
            .map_err(|error| self.failure(error, CopyFailureState::Unchanged, CopyStats::default(), None))?;
        let metadata = self
            .filesystem
            .stat(self.source)
            .map_err(|error| self.failure(error, CopyFailureState::Unchanged, CopyStats::default(), None))?;
        if let Some(error) = self.deadline_error() {
            return Err(self.failure(error, CopyFailureState::Unchanged, CopyStats::default(), None));
        }
        plan.validate_metadata(&metadata)
            .map_err(|error| self.failure(error, CopyFailureState::Unchanged, CopyStats::default(), None))?;
        let mut reader = self
            .filesystem
            .open_reader(self.source, ReadOptions::default())
            .map_err(|error| self.failure(error, CopyFailureState::Unchanged, CopyStats::default(), None))?;
        if let Some(error) = self.deadline_error() {
            return Err(self.failure(error, CopyFailureState::Unchanged, CopyStats::default(), None));
        }
        let metadata = reader.info().metadata().unwrap_or(&metadata);
        plan.validate_metadata(metadata)
            .map_err(|error| self.failure(error, CopyFailureState::Unchanged, CopyStats::default(), None))?;
        let kind = metadata.kind().clone();
        let writer_options = plan.writer_options();
        let mut writer = match self.filesystem.open_writer(self.target, writer_options) {
            Ok(writer) => writer,
            Err(error)
                if error.stage() == OpenFailureStage::ProviderOpen
                    && error.recovery().is_none()
                    && error.error().kind() == FsErrorKind::AlreadyExists
                    && is_unchanged_open_failure(error.error())
                    && self.options.conflict() == CopyConflictPolicy::Skip =>
            {
                let stats = CopyStats {
                    skipped: 1,
                    ..CopyStats::default()
                };
                if let Some(error) = self.deadline_error() {
                    return Err(self.failure(error, CopyFailureState::Unchanged, stats, None));
                }
                return Ok(
                    CopyOutcome::streamed_fallback(stats, AchievedAtomicity::NonAtomic, false).with_unchanged(true),
                );
            }
            Err(error) => {
                let (error, stage, recovery) = error.into_parts();
                let state = match stage {
                    OpenFailureStage::Preflight => CopyFailureState::Unchanged,
                    OpenFailureStage::ProviderOpen => from_write_failure_state(open_failure_state(&error)),
                    OpenFailureStage::OutcomeValidation => CopyFailureState::Indeterminate,
                };
                return Err(CopyFailure::new(
                    error.with_operation(FsOperation::Copy),
                    state,
                    CopyStats::default(),
                    recovery.map(WriterRecovery::Rejected),
                ));
            }
        };
        if let Some(error) = self.deadline_error() {
            return Err(self.opened_writer_failure(error, writer));
        }
        let bytes = match self.transfer_stream(&mut reader, &mut writer, &plan) {
            Ok(bytes) => bytes,
            Err(error) => return Err(self.opened_writer_failure(error, writer)),
        };
        self.finish_stream_copy(writer, &plan, &kind, bytes)
    }

    /// Copies source bytes into an already-open destination writer.
    ///
    /// # Parameters
    /// - `reader`: Open source reader.
    /// - `writer`: Open destination writer; ownership remains with the caller.
    /// - `plan`: Validated plan used to account for the copied bytes.
    ///
    /// # Returns
    /// The number of source bytes accepted by the writer.
    ///
    /// # Errors
    /// Returns the first read, accounting, write, or deadline error. The caller
    /// retains the writer and is responsible for recording its recovery state.
    fn transfer_stream(
        &self,
        reader: &mut FileReader,
        writer: &mut FileWriter,
        plan: &StreamCopyPlan,
    ) -> FsResult<u64> {
        let mut bytes = 0_u64;
        let mut buffer = [0_u8; 8192];
        loop {
            if let Some(error) = self.deadline_error() {
                return Err(error);
            }
            let read = match crate::read::read_retry_interrupted(reader, &mut buffer, || match self.deadline_error() {
                Some(error) => Err(error.into_io_error()),
                None => Ok(()),
            }) {
                Ok(read) => read,
                Err(error) => {
                    return Err(self.io_error(self.source, FsOperation::Read, error));
                }
            };
            if let Some(error) = self.deadline_error() {
                return Err(error);
            }
            if read == 0 {
                break;
            }
            let next_bytes = match plan.next_bytes(bytes, read) {
                Ok(next_bytes) => next_bytes,
                Err(error) => {
                    return Err(error);
                }
            };
            self.write_chunk(writer, &buffer[..read])?;
            if let Some(error) = self.deadline_error() {
                return Err(error);
            }
            bytes = next_bytes;
        }
        Ok(bytes)
    }

    /// Flushes and commits the streamed copy, preserving conflict cleanup and
    /// publication accounting semantics.
    ///
    /// # Parameters
    /// - `writer`: Open destination writer to flush and commit.
    /// - `plan`: Validated plan used for conflict handling and statistics.
    /// - `kind`: Source resource kind used in completed statistics.
    /// - `bytes`: Number of source bytes accepted by the writer.
    ///
    /// # Returns
    /// The completed or skipped copy outcome.
    ///
    /// # Errors
    /// Returns a copy failure with the observed writer recovery state if
    /// flushing, committing, aborting a conflict, or checking the deadline
    /// fails. Provider commit failures retain their typed write state.
    fn finish_stream_copy(
        &self,
        mut writer: FileWriter,
        plan: &StreamCopyPlan,
        kind: &FileKind,
        bytes: u64,
    ) -> Result<CopyOutcome, CopyFailure> {
        if let Some(error) = self.deadline_error() {
            return Err(self.opened_writer_failure(error, writer));
        }
        if let Err(error) = Output::flush(&mut writer) {
            return Err(self.opened_writer_failure(self.io_error(self.target, FsOperation::Write, error), writer));
        }
        if let Some(error) = self.deadline_error() {
            return Err(self.opened_writer_failure(error, writer));
        }
        let write_outcome = match writer.commit() {
            Ok(outcome) => outcome,
            Err(failure) => {
                let (error, state) = failure.into_parts();
                let state = from_write_failure_state(state);
                if error.kind() == FsErrorKind::AlreadyExists && plan.may_skip_conflict(state) {
                    if let Err(cleanup_error) = writer.abort() {
                        let cleanup_error = cleanup_error.with_missing_context(
                            self.target,
                            Some(self.target),
                            self.filesystem.properties().info().provider_id(),
                        );
                        return Err(self.opened_writer_failure(error.with_cleanup_error(cleanup_error), writer));
                    }
                    let skipped_stats = CopyStats {
                        skipped: 1,
                        ..CopyStats::default()
                    };
                    let abort_state = from_writer_state(writer.state());
                    if abort_state != CopyFailureState::Unchanged {
                        return Err(self.failure(
                            error,
                            abort_state,
                            fallback_failure_stats(writer.written_bytes()),
                            None,
                        ));
                    }
                    if let Some(error) = self.deadline_error() {
                        return Err(self.failure(error, abort_state, skipped_stats, None));
                    }
                    return Ok(
                        CopyOutcome::streamed_fallback(skipped_stats, AchievedAtomicity::NonAtomic, false)
                            .with_unchanged(true),
                    );
                }
                return Err(self.failure(
                    error,
                    state,
                    fallback_failure_stats(writer.written_bytes()),
                    Some(writer),
                ));
            }
        };
        if let Some(error) = self.deadline_error() {
            return Err(self.failure(
                error,
                CopyFailureState::Published,
                StreamCopyPlan::completed_stats(kind, bytes),
                None,
            ));
        }
        let mut outcome = CopyOutcome::streamed_fallback(
            StreamCopyPlan::completed_stats(kind, bytes),
            write_outcome.atomicity(),
            write_outcome.durable(),
        );
        if let Some(version) = write_outcome.version() {
            outcome = outcome.with_target_version(version.clone());
        }
        Ok(outcome)
    }

    /// Captures the observed state and accepted bytes of an opened writer.
    ///
    /// The writer is moved into recovery after its state and byte count are
    /// read, so ordinary fallback failures retain the same recovery ownership.
    ///
    /// # Parameters
    /// - `error`: Primary read, write, or deadline error.
    /// - `writer`: Open writer whose recovery state and accepted bytes are
    ///   captured before ownership is transferred into the failure.
    ///
    /// # Returns
    /// A copy failure containing the error, writer state, byte statistics, and
    /// recovery writer.
    fn opened_writer_failure(&self, error: FsError, writer: FileWriter) -> CopyFailure {
        let state = from_writer_state(writer.state());
        let stats = fallback_failure_stats(writer.written_bytes());
        self.failure(error, state, stats, Some(writer))
    }

    /// Writes one source chunk while checking the operation deadline around
    /// every provider write attempt.
    ///
    /// # Parameters
    /// - `writer`: Destination writer that retains accepted bytes for recovery.
    /// - `bytes`: Source chunk to write completely.
    ///
    /// # Returns
    /// `Ok(())` after the complete chunk has been accepted.
    ///
    /// # Errors
    /// Returns a deadline error, a write-zero error, or the provider write
    /// error with destination context.
    fn write_chunk(&self, writer: &mut FileWriter, bytes: &[u8]) -> FsResult<()> {
        let mut written = 0;
        while written < bytes.len() {
            if let Some(error) = self.deadline_error() {
                return Err(error);
            }
            match Output::write(writer, &bytes[written..]) {
                Ok(0) => {
                    return Err(self.io_error(
                        self.target,
                        FsOperation::Write,
                        TransferError::from_io(
                            IoError::new(IoErrorKind::WriteZero, "failed to write copy chunk"),
                            TransferProgress::Exact(0),
                        ),
                    ));
                }
                Ok(count) => written += count,
                Err(error) if retryable_write_interruption(&error) => {}
                Err(error) => return Err(self.io_error(self.target, FsOperation::Write, error)),
            }
            if let Some(error) = self.deadline_error() {
                return Err(error);
            }
        }
        Ok(())
    }

    /// Builds a typed copy failure with operation context.
    ///
    /// # Parameters
    ///
    /// - `error`: Filesystem error whose kind, source, and established facts
    ///   are retained.
    /// - `state`: Operation state used to classify confirmed side effects.
    /// - `stats`: Copy progress statistics reported by the operation.
    /// - `writer`: Writer recovery state retained by the failed copy.
    ///
    /// # Returns
    /// A failure containing the supplied error, state, progress, and recovery
    /// writer.
    fn failure(
        &self,
        error: FsError,
        state: CopyFailureState,
        stats: CopyStats,
        writer: Option<FileWriter>,
    ) -> CopyFailure {
        CopyFailure::new(
            error.with_operation(FsOperation::Copy),
            state,
            stats,
            writer.map(|writer| WriterRecovery::Opened(Box::new(writer))),
        )
    }

    /// Adds source, target, and provider facts to a copy failure.
    ///
    /// # Parameters
    ///
    /// - `failure`: Copy failure whose missing context is to be completed.
    ///
    /// # Returns
    /// The failure with source, target, and provider context added.
    fn contextualize_failure(&self, failure: CopyFailure) -> CopyFailure {
        let (error, state, stats, writer) = failure.into_parts();
        CopyFailure::new(
            error.with_missing_context(
                self.source,
                Some(self.target),
                self.filesystem.properties().info().provider_id(),
            ),
            state,
            stats,
            writer,
        )
    }

    /// Creates a contextual stream I/O error.
    ///
    /// # Parameters
    ///
    /// - `path`: Logical path of the resource involved in this operation.
    /// - `operation`: Filesystem operation used for validation or error
    ///   context.
    /// - `error`: Stream I/O error converted through `FsError::from_stream_io`
    ///   before attaching provider context.
    ///
    /// # Returns
    /// A filesystem error with operation, path, and provider context.
    fn io_error(&self, path: &Path, operation: FsOperation, error: TransferError) -> FsError {
        FsError::from_transfer(error, operation)
            .with_path(path.clone())
            .with_missing_provider(self.filesystem.properties().info().provider_id())
    }

    /// Returns a caller-budget error when the elapsed-time limit expired.
    ///
    /// # Returns
    /// `Some` with a budget error carrying copy context when the deadline has
    /// expired, or `None` when the elapsed-time limit has not expired.
    fn deadline_error(&self) -> Option<FsError> {
        if self.deadline.expired() {
            return Some(self.budget_error("copy deadline was exceeded"));
        }
        None
    }

    /// Builds a caller-budget error with stable copy context.
    ///
    /// # Parameters
    ///
    /// - `message`: Diagnostic message for the constructed filesystem error.
    ///
    /// # Returns
    /// A resource-limit error containing source, target, and provider context.
    fn budget_error(&self, message: &str) -> FsError {
        FsError::new(FsErrorKind::ResourceLimitExceeded, FsOperation::Copy, message)
            .with_path(self.source.clone())
            .with_target(self.target.clone())
            .with_provider(self.filesystem.properties().info().provider_id())
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::io::Cursor;
    use std::io::Error as IoError;
    use std::io::ErrorKind;
    use std::time::Duration;
    use std::time::Instant;

    use qubit_io::Output;
    use qubit_io::TransferError;
    use qubit_io::TransferProgress;
    use qubit_io::TransferResult as IoResult;

    use super::CopyOperation;
    use crate::copy::CopyFailureState;
    use crate::copy::CopyOptions;
    use crate::copy::CopyStats;
    use crate::error::FsError;
    use crate::error::FsErrorKind;
    use crate::error::FsOperation;
    use crate::error::FsResult;
    use crate::metadata::AchievedAtomicity;
    use crate::metadata::FileKind;
    use crate::metadata::FileMetadata;
    use crate::metadata::FileSystemCapabilities;
    use crate::metadata::FileSystemCapability;
    use crate::metadata::FileSystemId;
    use crate::metadata::FileSystemInfo;
    use crate::metadata::FileSystemLimits;
    use crate::metadata::OpenedFileInfo;
    use crate::metadata::PublicationMethod;
    use crate::metadata::SymlinkPolicy;
    use crate::metadata::WriteOutcome;
    use crate::path::Path;
    use crate::path::PathConstraints;
    use crate::path::PathSemantics;
    use crate::spi::FileSystemSpi;
    use crate::spi::FileWriterSpi;
    use crate::spi::OpenReaderRequest;
    use crate::spi::OpenWriterRequest;
    use crate::spi::OpenedReader;
    use crate::spi::OpenedWriter;
    use crate::spi::ProviderOperation;
    use crate::spi::ProviderOperations;
    use crate::spi::ProviderProperties;
    use crate::spi::SpiWriteFailure;
    use crate::spi::StatRequest;
    use crate::spi::StatResponse;
    use crate::write::WriteAbortOutcome;
    use crate::write::WriteFailureState;

    const SKIP_AFTER_OPEN: u8 = 1;
    const SKIP_AFTER_COMMIT_NOT_PUBLISHED: u8 = 2;
    const SKIP_AFTER_COMMIT_PUBLISHED: u8 = 3;
    const SKIP_AFTER_COMMIT_INDETERMINATE: u8 = 4;

    thread_local! {
        static NOW: Cell<Option<Instant>> = const { Cell::new(None) };
        static ADVANCE_ON_FLUSH: Cell<bool> = const { Cell::new(false) };
        static ADVANCE_ON_COMMIT: Cell<bool> = const { Cell::new(false) };
        static ADVANCE_ON_ABORT: Cell<bool> = const { Cell::new(false) };
        static WRITE_MODE: Cell<u8> = const { Cell::new(0) };
        static WRITE_CALLS: Cell<usize> = const { Cell::new(0) };
        static FLUSH_CALLS: Cell<usize> = const { Cell::new(0) };
        static COMMIT_CALLS: Cell<usize> = const { Cell::new(0) };
        static OPEN_WRITER_CALLS: Cell<usize> = const { Cell::new(0) };
        static ABORT_CALLS: Cell<usize> = const { Cell::new(0) };
        static SKIP_STAGE: Cell<u8> = const { Cell::new(0) };
        static WRITTEN: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    /// Returns the current instant from the thread-local deadline test clock.
    fn test_now() -> Instant {
        NOW.with(|now| now.get().expect("test clock should be initialized"))
    }

    /// Advances the thread-local test clock by one second.
    fn advance_clock() {
        NOW.with(|now| {
            now.set(Some(
                now.get().expect("test clock should be initialized") + Duration::from_secs(1),
            ))
        });
    }

    /// Scripted filesystem provider for deterministic copy deadline and
    /// conflict tests.
    struct StageSpi {
        late_commit_error: bool,
    }
    impl FileSystemSpi for StageSpi {
        fn properties(&self) -> ProviderProperties {
            ProviderProperties::new(
                FileSystemInfo::new(
                    FileSystemId::new("deadline-test").expect("valid id"),
                    "deadline-test",
                    PathSemantics::Hierarchical,
                ),
                ProviderOperations::new()
                    .with(ProviderOperation::Stat)
                    .with(ProviderOperation::OpenReader)
                    .with(ProviderOperation::OpenWriter),
                FileSystemCapabilities::new()
                    .with_guaranteed(FileSystemCapability::Read)
                    .with_guaranteed(FileSystemCapability::Write),
                FileSystemLimits::unknown(),
                PathConstraints::absolute(),
                SymlinkPolicy::Reject,
            )
            .expect("valid provider properties")
        }

        fn stat(&self, request: StatRequest<'_>) -> FsResult<StatResponse> {
            Ok(StatResponse::new(
                request.path().clone(),
                FileMetadata::new(FileKind::File).with_len(Some(match WRITE_MODE.with(Cell::get) {
                    2 => 2,
                    8 => 4,
                    _ => 1,
                })),
            ))
        }

        fn open_reader(&self, request: OpenReaderRequest<'_>) -> FsResult<OpenedReader> {
            let info = OpenedFileInfo::new(
                FileSystemId::new("deadline-test").expect("valid id"),
                request.path().clone(),
            )
            .with_metadata(FileMetadata::new(FileKind::File).with_len(Some(1)));
            let bytes = match WRITE_MODE.with(Cell::get) {
                2 => vec![b'x', b'y'],
                8 => vec![b'w', b'x', b'y', b'z'],
                _ => vec![b'x'],
            };
            Ok(OpenedReader::new(info, Box::new(Cursor::new(bytes))))
        }

        fn open_writer(&self, request: OpenWriterRequest<'_>) -> FsResult<OpenedWriter> {
            OPEN_WRITER_CALLS.with(|calls| calls.set(calls.get() + 1));
            if SKIP_STAGE.with(Cell::get) == SKIP_AFTER_OPEN {
                advance_clock();
                return Err(FsError::new(
                    FsErrorKind::AlreadyExists,
                    FsOperation::OpenWriter,
                    "injected existing target",
                )
                .with_effect_state(crate::error::FsEffectState::Unchanged));
            }
            let info = OpenedFileInfo::new(
                FileSystemId::new("deadline-test").expect("valid id"),
                request.path().clone(),
            )
            .with_metadata(FileMetadata::new(FileKind::File));
            Ok(OpenedWriter::new(
                info,
                Box::new(StageWriter {
                    late_commit_error: self.late_commit_error,
                }),
            ))
        }
    }

    /// Scripted writer for partial writes, interruptions, commit failures, and
    /// abort outcomes.
    struct StageWriter {
        late_commit_error: bool,
    }
    fn transfer_error(error: IoError) -> TransferError {
        TransferError::from_io(error, TransferProgress::Exact(0))
    }
    impl Output for StageWriter {
        type Item = u8;
        unsafe fn write_unchecked(&mut self, input: &[u8], index: usize, count: usize) -> IoResult<usize> {
            let call = WRITE_CALLS.with(|calls| {
                let call = calls.get();
                calls.set(call + 1);
                call
            });
            match (WRITE_MODE.with(Cell::get), call) {
                (1, 0) => {
                    advance_clock();
                    Err(transfer_error(IoError::new(
                        ErrorKind::Interrupted,
                        "injected interruption",
                    )))
                }
                (2, 0) => {
                    advance_clock();
                    Ok(1)
                }
                (3, _) => Ok(0),
                (4, _) => Err(transfer_error(IoError::other("injected write error"))),
                (5, 0) => {
                    WRITTEN.with(|bytes| bytes.borrow_mut().push(input[index]));
                    Ok(1)
                }
                (5, _) => {
                    WRITTEN.with(|bytes| bytes.borrow_mut().extend_from_slice(&input[index..index + count]));
                    Ok(count)
                }
                (6, 0) => {
                    advance_clock();
                    Err(transfer_error(IoError::other("real error at deadline")))
                }
                (7, 0) => Err(transfer_error(IoError::new(
                    ErrorKind::Interrupted,
                    "retryable interruption",
                ))),
                (7, _) => {
                    WRITTEN.with(|bytes| bytes.borrow_mut().extend_from_slice(&input[index..index + count]));
                    Ok(count)
                }
                (8, _) => {
                    WRITTEN.with(|bytes| bytes.borrow_mut().push(input[index]));
                    Ok(1)
                }
                (9, 0) => Err(transfer_error(IoError::new(
                    ErrorKind::Interrupted,
                    FsError::new(
                        FsErrorKind::Indeterminate,
                        FsOperation::Write,
                        "uncertain interrupted write",
                    )
                    .with_effect_state(crate::error::FsEffectState::Indeterminate),
                ))),
                (0, _) => Ok(count),
                _ => panic!("unexpected scripted write call"),
            }
        }
        fn flush(&mut self) -> IoResult<()> {
            FLUSH_CALLS.with(|calls| calls.set(calls.get() + 1));
            if ADVANCE_ON_FLUSH.with(Cell::get) {
                advance_clock();
            }
            Ok(())
        }
    }
    impl FileWriterSpi for StageWriter {
        fn commit(&mut self) -> Result<WriteOutcome, SpiWriteFailure> {
            COMMIT_CALLS.with(|calls| calls.set(calls.get() + 1));
            if (SKIP_AFTER_COMMIT_NOT_PUBLISHED..=SKIP_AFTER_COMMIT_INDETERMINATE).contains(&SKIP_STAGE.with(Cell::get))
            {
                return Err(SpiWriteFailure::new(
                    FsError::with_source(
                        FsErrorKind::AlreadyExists,
                        FsOperation::CommitWriter,
                        "injected conflict",
                        IoError::other("identifiable commit source"),
                    ),
                    WriteFailureState::RetryableNotPublished,
                ));
            }
            if ADVANCE_ON_COMMIT.with(Cell::get) {
                advance_clock();
            }
            if self.late_commit_error {
                return Err(SpiWriteFailure::new(
                    FsError::new(FsErrorKind::Io, FsOperation::CommitWriter, "late commit failure"),
                    WriteFailureState::RetryableNotPublished,
                ));
            }
            Ok(
                WriteOutcome::new(AchievedAtomicity::NonAtomic, PublicationMethod::Direct)
                    .with_version(crate::metadata::ResourceVersion::new("generation-7")),
            )
        }
        fn abort(&mut self) -> FsResult<WriteAbortOutcome> {
            ABORT_CALLS.with(|calls| calls.set(calls.get() + 1));
            let mode = SKIP_STAGE.with(Cell::get);
            if ADVANCE_ON_ABORT.with(Cell::get) {
                advance_clock();
            }
            Ok(match mode {
                SKIP_AFTER_COMMIT_PUBLISHED => WriteAbortOutcome::Published,
                SKIP_AFTER_COMMIT_INDETERMINATE => WriteAbortOutcome::Indeterminate,
                _ => WriteAbortOutcome::NotPublished,
            })
        }
    }

    /// Builds a baseline copy operation with a one-second deterministic
    /// deadline.
    fn operation(late_commit_error: bool) -> CopyOperation<'static> {
        operation_with_mode(late_commit_error, 0)
    }

    /// Builds a copy operation whose writer behavior is selected by `mode`.
    ///
    /// Modes 1–9 cover deadline interruption, short write, write-zero, provider
    /// error, confirmed partial writes, late error, retryable interruption,
    /// short-write completion, and an uncertain interrupted write,
    /// respectively.
    fn operation_with_mode(late_commit_error: bool, mode: u8) -> CopyOperation<'static> {
        let filesystem = Box::leak(Box::new(
            crate::FileSystem::from_spi(StageSpi { late_commit_error }).expect("valid test filesystem"),
        ));
        let source = Box::leak(Box::new(Path::parse("/source").expect("valid source path")));
        let target = Box::leak(Box::new(Path::parse("/target").expect("valid target path")));
        let start = Instant::now();
        NOW.with(|now| now.set(Some(start)));
        WRITE_MODE.with(|value| value.set(mode));
        WRITE_CALLS.with(|value| value.set(0));
        WRITTEN.with(|bytes| bytes.borrow_mut().clear());
        FLUSH_CALLS.with(|value| value.set(0));
        COMMIT_CALLS.with(|value| value.set(0));
        OPEN_WRITER_CALLS.with(|value| value.set(0));
        ABORT_CALLS.with(|value| value.set(0));
        SKIP_STAGE.with(|value| value.set(0));
        let mut operation = CopyOperation::new(
            filesystem,
            source,
            target,
            CopyOptions::file().with_deadline(Some(Duration::from_secs(1))),
        );
        operation.deadline = super::CopyDeadline::new(Some(Duration::from_secs(1)), test_now);
        operation
    }

    /// Builds a conflict-skip copy operation and injects the requested conflict
    /// stage.
    ///
    /// `stage` is one of the `SKIP_AFTER_*` constants above.
    fn skip_operation(stage: u8) -> CopyOperation<'static> {
        let mut operation = operation(false);
        SKIP_STAGE.with(|value| value.set(stage));
        operation.options = CopyOptions::file()
            .with_conflict(crate::copy::CopyConflictPolicy::Skip)
            .with_deadline(Some(Duration::from_secs(1)));
        operation.deadline = super::CopyDeadline::new(Some(Duration::from_secs(1)), test_now);
        operation
    }

    #[test]
    fn test_copy_deadline_interrupt_stops_before_next_write() {
        let failure = operation_with_mode(false, 1)
            .execute()
            .expect_err("deadline after interruption must fail");
        assert_eq!(FsErrorKind::ResourceLimitExceeded, failure.error().kind());
        assert_eq!(FsOperation::Copy, failure.error().operation());
        assert_eq!(Some(&Path::parse("/source").expect("path")), failure.error().path());
        assert_eq!(Some(&Path::parse("/target").expect("path")), failure.error().target());
        assert_eq!(Some("deadline-test"), failure.error().provider());
        assert!(failure.has_recovery());
        assert_eq!(0, failure.partial_stats().bytes);
        assert_eq!(1, WRITE_CALLS.with(Cell::get));
        assert_eq!(0, FLUSH_CALLS.with(Cell::get));
        assert_eq!(0, COMMIT_CALLS.with(Cell::get));
    }

    #[test]
    fn test_copy_deadline_short_write_preserves_confirmed_prefix() {
        let failure = operation_with_mode(false, 2)
            .execute()
            .expect_err("deadline after short write must fail");
        assert_eq!(FsErrorKind::ResourceLimitExceeded, failure.error().kind());
        assert_eq!(FsOperation::Copy, failure.error().operation());
        assert!(failure.error().path().is_some());
        assert!(failure.error().target().is_some());
        assert_eq!(Some("deadline-test"), failure.error().provider());
        assert!(failure.has_recovery());
        assert_eq!(1, failure.partial_stats().bytes);
        assert_eq!(1, WRITE_CALLS.with(Cell::get));
        assert_eq!(0, FLUSH_CALLS.with(Cell::get));
        assert_eq!(0, COMMIT_CALLS.with(Cell::get));
    }

    #[test]
    fn test_copy_write_chunk_retries_interruption_and_short_writes_exact_payload() {
        let interrupted = operation_with_mode(false, 7)
            .execute()
            .expect("interrupted write should retry");
        assert_eq!(vec![b'x'], WRITTEN.with(|bytes| bytes.borrow().clone()));
        assert_eq!(2, WRITE_CALLS.with(Cell::get));
        assert_eq!(
            Some(&crate::metadata::ResourceVersion::new("generation-7")),
            interrupted.target_version()
        );
        let short = operation_with_mode(false, 8)
            .execute()
            .expect("short writes should complete");
        assert_eq!(b"wxyz", WRITTEN.with(|bytes| bytes.borrow().clone()).as_slice());
        assert_eq!(4, WRITE_CALLS.with(Cell::get));
        assert_eq!(
            Some(&crate::metadata::ResourceVersion::new("generation-7")),
            short.target_version()
        );
    }

    #[test]
    fn test_copy_write_chunk_returns_write_zero_and_preserves_uncertain_error() {
        let zero = operation_with_mode(false, 3)
            .execute()
            .expect_err("zero write must fail");
        assert_eq!(FsErrorKind::Io, zero.error().kind());
        assert!(zero.has_recovery());
        assert_eq!(1, WRITE_CALLS.with(Cell::get));
        let error = operation_with_mode(false, 6)
            .execute()
            .expect_err("provider error wins over deadline");
        assert_eq!(FsErrorKind::Io, error.error().kind());
        assert_eq!(FsOperation::Copy, error.error().operation());
        assert_eq!(1, WRITE_CALLS.with(Cell::get));
        assert_eq!(0, FLUSH_CALLS.with(Cell::get));
        assert_eq!(0, COMMIT_CALLS.with(Cell::get));
        let typed_interrupted = operation_with_mode(false, 9)
            .execute()
            .expect_err("uncertain typed interruption must not retry");
        assert_eq!(1, WRITE_CALLS.with(Cell::get));
        assert!(typed_interrupted.has_recovery());
    }

    #[test]
    fn test_copy_deadline_after_flush_retains_indeterminate_writer_and_bytes() {
        ADVANCE_ON_FLUSH.with(|advance| advance.set(true));
        let failure = operation(false).execute().expect_err("deadline after flush must fail");
        ADVANCE_ON_FLUSH.with(|advance| advance.set(false));
        assert_eq!(CopyFailureState::Indeterminate, failure.state());
        assert_eq!(1, failure.partial_stats().bytes);
        assert!(failure.has_recovery());
    }

    #[test]
    fn test_copy_deadline_after_commit_reports_published_without_recovery() {
        ADVANCE_ON_COMMIT.with(|advance| advance.set(true));
        let failure = operation(false).execute().expect_err("deadline after commit must fail");
        ADVANCE_ON_COMMIT.with(|advance| advance.set(false));
        assert_eq!(CopyFailureState::Published, failure.state());
        assert_eq!(1, failure.partial_stats().bytes);
        assert!(!failure.has_recovery());
    }

    #[test]
    fn test_copy_deadline_preserves_late_provider_commit_error() {
        ADVANCE_ON_COMMIT.with(|advance| advance.set(true));
        let failure = operation(true)
            .execute()
            .expect_err("provider commit error must remain primary");
        ADVANCE_ON_COMMIT.with(|advance| advance.set(false));
        assert_eq!(FsErrorKind::Io, failure.error().kind());
        assert_eq!(CopyFailureState::Unchanged, failure.state());
    }

    #[test]
    fn test_copy_skip_deadline_after_open_with_controlled_clock() {
        let failure = skip_operation(SKIP_AFTER_OPEN)
            .execute()
            .expect_err("deadline after open conflict must fail");

        assert_eq!(FsErrorKind::ResourceLimitExceeded, failure.error().kind());
        assert_eq!(CopyFailureState::Unchanged, failure.state());
        assert_eq!(1, failure.partial_stats().skipped);
        assert_eq!(1, OPEN_WRITER_CALLS.with(Cell::get));
        assert_eq!(0, COMMIT_CALLS.with(Cell::get));
        assert_eq!(0, ABORT_CALLS.with(Cell::get));
        assert!(!failure.has_recovery());
    }

    #[test]
    fn test_copy_skip_deadline_after_commit_abort_with_controlled_clock() {
        for (stage, expected_state) in [
            (SKIP_AFTER_COMMIT_PUBLISHED, CopyFailureState::Published),
            (SKIP_AFTER_COMMIT_INDETERMINATE, CopyFailureState::Indeterminate),
        ] {
            ADVANCE_ON_ABORT.with(|advance| advance.set(true));
            let failure = skip_operation(stage)
                .execute()
                .expect_err("commit conflict must survive an expired successful abort");
            ADVANCE_ON_ABORT.with(|advance| advance.set(false));

            assert_eq!(FsErrorKind::AlreadyExists, failure.error().kind());
            assert!(failure.error().to_string().contains("injected conflict"));
            assert_eq!(
                Some("identifiable commit source"),
                std::error::Error::source(failure.error())
                    .map(ToString::to_string)
                    .as_deref(),
            );
            assert_eq!(expected_state, failure.state());
            assert_eq!(
                CopyStats {
                    bytes: 1,
                    failed: 1,
                    ..CopyStats::default()
                },
                *failure.partial_stats()
            );
            assert_eq!(1, OPEN_WRITER_CALLS.with(Cell::get));
            assert_eq!(1, COMMIT_CALLS.with(Cell::get));
            assert_eq!(1, ABORT_CALLS.with(Cell::get));
            assert!(!failure.has_recovery());
        }

        ADVANCE_ON_ABORT.with(|advance| advance.set(true));
        let expired = skip_operation(SKIP_AFTER_COMMIT_NOT_PUBLISHED)
            .execute()
            .expect_err("expired unchanged abort must fail");
        ADVANCE_ON_ABORT.with(|advance| advance.set(false));
        assert_eq!(FsErrorKind::ResourceLimitExceeded, expired.error().kind());
        assert_eq!(CopyFailureState::Unchanged, expired.state());
        assert_eq!(
            CopyStats {
                skipped: 1,
                ..CopyStats::default()
            },
            *expired.partial_stats()
        );
        assert_eq!(1, ABORT_CALLS.with(Cell::get));
        assert!(!expired.has_recovery());

        let skipped = skip_operation(SKIP_AFTER_COMMIT_NOT_PUBLISHED)
            .execute()
            .expect("non-expired unchanged abort should skip");
        assert_eq!(
            CopyStats {
                skipped: 1,
                ..CopyStats::default()
            },
            *skipped.stats()
        );
        assert_eq!(1, OPEN_WRITER_CALLS.with(Cell::get));
        assert_eq!(1, COMMIT_CALLS.with(Cell::get));
        assert_eq!(1, ABORT_CALLS.with(Cell::get));
    }
}
