// =============================================================================
//    Copyright (c) 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================
//! External fallback failures and cancellation behavior for asynchronous copy.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Context;
use std::task::Poll;
use std::task::Wake;
use std::task::Waker;
use std::time::Duration;

use qubit_atomic::atomic::primitive::AtomicUsize;
use qubit_fs::AsyncFileSystem;
use qubit_fs::FsResult;
use qubit_fs::Path;
use qubit_fs::copy::AsyncCopyOperationState;
use qubit_fs::copy::CopyConflictPolicy;
use qubit_fs::copy::CopyFailureState;
use qubit_fs::copy::CopyOptions;
use qubit_fs::copy::CopyStats;
use qubit_fs::copy::MetadataPreservePolicy;
use qubit_fs::copy::ServerSidePreference;
use qubit_fs::error::FsEffectState;
use qubit_fs::error::FsErrorKind;
use qubit_fs::metadata::AchievedAtomicity;
use qubit_fs::metadata::AtomicityRequirement;
use qubit_fs::metadata::DurabilityRequirement;
use qubit_fs::metadata::FileKind;
use qubit_fs::metadata::FileMetadata;
use qubit_fs::metadata::FileSystemCapabilities;
use qubit_fs::metadata::FileSystemCapability;
use qubit_fs::metadata::FileSystemId;
use qubit_fs::metadata::FileSystemInfo;
use qubit_fs::metadata::FileSystemLimits;
use qubit_fs::metadata::OpenedFileInfo;
use qubit_fs::metadata::PublicationMethod;
use qubit_fs::metadata::ResourceVersion;
use qubit_fs::metadata::SymlinkPolicy;
use qubit_fs::metadata::WriteOutcome;
use qubit_fs::path::PathConstraints;
use qubit_fs::path::PathSemantics;
use qubit_fs::spi::AsyncFileSystemSpi;
use qubit_fs::spi::AsyncFileWriteSession;
use qubit_fs::spi::OpenReaderRequest;
use qubit_fs::spi::OpenWriterRequest;
use qubit_fs::spi::OpenedAsyncReader;
use qubit_fs::spi::OpenedAsyncWriter;
use qubit_fs::spi::ProviderOperation;
use qubit_fs::spi::ProviderOperations;
use qubit_fs::spi::ProviderProperties;
use qubit_fs::spi::SpiFuture;
use qubit_fs::spi::StatRequest;
use qubit_fs::spi::StatResponse;
use qubit_fs::write::AsyncWriterRecovery;
use qubit_fs::write::WriteAbortOutcome;
use qubit_fs::write::WriteFailure;
use qubit_fs::write::WriteFailureState;
use qubit_fs::write::WriterState;
use qubit_io::AsyncInput;
use qubit_io::AsyncOutput;
use qubit_io::TransferResult;

use crate::async_recording_spi::AsyncCopyStage;
use crate::async_recording_spi::AsyncRecordingConfig;
use crate::async_recording_spi::async_recording_file_system;
use crate::poll_support::assert_pending;
use crate::poll_support::ready;

/// Returns a stable absolute path for copy scenarios.
fn path(value: &str) -> Path {
    Path::parse(value).expect("test path should parse")
}

struct FairnessWake(AtomicUsize);

impl Wake for FairnessWake {
    fn wake(self: Arc<Self>) {
        self.0.seq_cst().fetch_add(1);
    }
}

#[test]
fn test_async_copy_fairness_complete_and_short_reads() {
    for (reader_chunk, length) in [(None, 8192 * 65), (Some(1), 65)] {
        let input = vec![7_u8; length];
        let (filesystem, probe) = async_recording_file_system(AsyncRecordingConfig {
            decline_copy: true,
            reader_bytes: Some(input.clone()),
            reader_chunk,
            ..AsyncRecordingConfig::default()
        });
        let mut operation = filesystem
            .begin_copy(path("/source"), path("/target"), CopyOptions::default())
            .expect("copy preflight");
        let wake = Arc::new(FairnessWake(AtomicUsize::new(0)));
        let waker = Waker::from(wake.clone());
        let mut context = Context::from_waker(&waker);
        let mut future = Box::pin(operation.execute());
        assert!(future.as_mut().poll(&mut context).is_pending());
        let progress = probe.written_bytes().len();
        assert!(progress > 0 && progress < input.len());
        assert_eq!(0, probe.writer_commits());
        assert!(wake.0.load_seq_cst() > 0);
        let outcome = ready_repoll(future).expect("copy completes after repoll");
        assert_eq!(input.len() as u64, outcome.stats().bytes);
        assert_eq!(input, probe.written_bytes());
        assert_eq!(1, probe.writer_commits());
    }
}

#[test]
fn test_async_copy_fairness_cancel_preserves_progress() {
    let input = vec![7_u8; 65];
    let (filesystem, probe) = async_recording_file_system(AsyncRecordingConfig {
        decline_copy: true,
        reader_bytes: Some(input),
        reader_chunk: Some(1),
        ..AsyncRecordingConfig::default()
    });
    let mut operation = filesystem
        .begin_copy(path("/source"), path("/target"), CopyOptions::default())
        .expect("copy preflight");
    let mut future = Box::pin(operation.execute());
    let mut context = Context::from_waker(Waker::noop());
    assert!(future.as_mut().poll(&mut context).is_pending());
    let progress = probe.written_bytes().len() as u64;
    assert!(progress > 0);
    drop(future);
    assert_eq!(
        AsyncCopyOperationState::Failed(CopyFailureState::Indeterminate),
        operation.state()
    );
    assert!(operation.has_recovery());
    match operation.recovery().expect("writer retained") {
        AsyncWriterRecovery::Opened(writer) => {
            assert_eq!(WriterState::Indeterminate, writer.state())
        }
        AsyncWriterRecovery::Rejected(_) => panic!("validated writer expected"),
    }
    assert_eq!(0, probe.writer_commits());
    assert_eq!(0, probe.writer_aborts());
    let failure = ready(operation.execute()).expect_err("execute is single-use");
    assert_eq!(FsErrorKind::InvalidState, failure.error().kind());
    assert_eq!(progress, failure.partial_stats().bytes);
}

/// Repolls a deterministic test future when its provider intentionally yields.
fn ready_repoll<F: Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    let mut context = Context::from_waker(Waker::noop());
    for _ in 0..100_000 {
        if let Poll::Ready(output) = future.as_mut().poll(&mut context) {
            return output;
        }
    }
    panic!("deterministic test future did not become ready");
}

struct VersionProbe;
struct EmptyInput;
struct VersionedWriter;

impl AsyncFileSystemSpi for VersionProbe {
    fn properties(&self) -> ProviderProperties {
        ProviderProperties::new(
            FileSystemInfo::new(
                FileSystemId::new("async-version-probe").expect("valid id"),
                "async-version-probe",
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

    fn stat<'a>(&'a self, request: StatRequest<'a>) -> SpiFuture<'a, FsResult<StatResponse>> {
        let path = request.path().clone();
        Box::pin(async move {
            Ok(StatResponse::new(
                path,
                FileMetadata::new(FileKind::File).with_len(Some(0)),
            ))
        })
    }

    fn open_reader<'a>(&'a self, request: OpenReaderRequest<'a>) -> SpiFuture<'a, FsResult<OpenedAsyncReader>> {
        let info = OpenedFileInfo::new(
            FileSystemId::new("async-version-probe").expect("valid id"),
            request.path().clone(),
        );
        Box::pin(async move { Ok(OpenedAsyncReader::new(info, Box::new(EmptyInput))) })
    }

    fn open_writer<'a>(&'a self, request: OpenWriterRequest<'a>) -> SpiFuture<'a, FsResult<OpenedAsyncWriter>> {
        let info = OpenedFileInfo::new(
            FileSystemId::new("async-version-probe").expect("valid id"),
            request.path().clone(),
        );
        Box::pin(async move { Ok(OpenedAsyncWriter::new(info, Box::new(VersionedWriter))) })
    }
}

impl AsyncInput for EmptyInput {
    type Item = u8;
    unsafe fn poll_read_unchecked(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        _: &mut [u8],
        _: usize,
        _: usize,
    ) -> Poll<TransferResult<usize>> {
        Poll::Ready(Ok(0))
    }
}

impl AsyncOutput for VersionedWriter {
    type Item = u8;
    unsafe fn poll_write_unchecked(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        _: &[u8],
        _: usize,
        count: usize,
    ) -> Poll<TransferResult<usize>> {
        Poll::Ready(Ok(count))
    }
    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<TransferResult<()>> {
        Poll::Ready(Ok(()))
    }
}

impl AsyncFileWriteSession for VersionedWriter {
    fn commit_async<'a>(self: Pin<&'a mut Self>) -> SpiFuture<'a, Result<WriteOutcome, WriteFailure>> {
        Box::pin(async {
            Ok(
                WriteOutcome::new(AchievedAtomicity::NonAtomic, PublicationMethod::Direct)
                    .with_version(ResourceVersion::new("generation-7")),
            )
        })
    }
    fn abort_async<'a>(self: Pin<&'a mut Self>) -> SpiFuture<'a, FsResult<WriteAbortOutcome>> {
        Box::pin(async { Ok(WriteAbortOutcome::NotPublished) })
    }
}

#[test]
fn test_async_stream_fallback_preserves_commit_target_version() {
    let file_system = AsyncFileSystem::from_spi(VersionProbe).expect("provider should construct");
    let mut operation = file_system
        .begin_copy(path("/source"), path("/target"), CopyOptions::default())
        .expect("copy preflight should succeed");
    let outcome = ready_repoll(operation.execute()).expect("empty fallback should commit");
    assert_eq!(Some(&ResourceVersion::new("generation-7")), outcome.target_version());
}

#[test]
fn test_async_stream_fallback_skip_has_no_target_version() {
    let (file_system, _) = async_recording_file_system(AsyncRecordingConfig {
        decline_copy: true,
        writer_open_error: Some(FsErrorKind::AlreadyExists),
        writer_open_effect: Some(FsEffectState::Unchanged),
        ..AsyncRecordingConfig::default()
    });
    let mut operation = file_system
        .begin_copy(
            path("/source"),
            path("/target"),
            CopyOptions::default().with_conflict(CopyConflictPolicy::Skip),
        )
        .expect("copy preflight should succeed");
    let outcome = ready_repoll(operation.execute()).expect("existing target should be skipped");
    assert_eq!(1, outcome.stats().skipped);
    assert_eq!(None, outcome.target_version());
}

#[test]
fn test_async_copy_commit_skip_preserves_abort_publication_state_without_deadline() {
    for abort_outcome in [WriteAbortOutcome::Published, WriteAbortOutcome::Indeterminate] {
        let (file_system, _) = async_recording_file_system(AsyncRecordingConfig {
            decline_copy: true,
            writer_commit_failure: Some(WriteFailureState::RetryableNotPublished),
            writer_commit_error: Some(FsErrorKind::AlreadyExists),
            writer_abort_outcome: Some(abort_outcome),
            ..AsyncRecordingConfig::default()
        });
        let mut operation = file_system
            .begin_copy(
                path("/source"),
                path("/target"),
                CopyOptions::default().with_conflict(CopyConflictPolicy::Skip),
            )
            .expect("copy preflight");
        let failure =
            ready(operation.execute()).expect_err("abort publication facts must not be reported as a successful skip");

        assert_eq!(FsErrorKind::AlreadyExists, failure.error().kind());
        assert_eq!(
            if abort_outcome == WriteAbortOutcome::Published {
                CopyFailureState::Published
            } else {
                CopyFailureState::Indeterminate
            },
            failure.state()
        );
        assert_eq!(
            CopyStats {
                bytes: 5,
                failed: 1,
                ..CopyStats::default()
            },
            *failure.partial_stats()
        );
        assert!(!operation.has_recovery());
    }
}

#[test]
fn test_async_copy_abort_failure_keeps_commit_error_and_recovery_slot() {
    let (file_system, probe) = async_recording_file_system(AsyncRecordingConfig {
        decline_copy: true,
        writer_commit_failure: Some(WriteFailureState::NotPublished),
        writer_commit_error: Some(FsErrorKind::AlreadyExists),
        writer_abort_failure: Some(FsErrorKind::PermissionDenied),
        ..AsyncRecordingConfig::default()
    });
    let mut operation = file_system
        .begin_copy(
            path("/source"),
            path("/target"),
            CopyOptions::default().with_conflict(CopyConflictPolicy::Skip),
        )
        .expect("copy preflight should succeed");
    let failure = ready(operation.execute()).expect_err("abort failure must preserve commit conflict");

    assert_eq!(FsErrorKind::AlreadyExists, failure.error().kind());
    assert_eq!(CopyFailureState::Unchanged, failure.state());
    assert_eq!(
        FsErrorKind::PermissionDenied,
        failure.error().cleanup_error().expect("abort error").kind()
    );
    assert_eq!(1, probe.writer_commits());
    assert_eq!(1, probe.writer_aborts());
    match operation
        .recovery()
        .expect("failed abort retains operation writer slot")
    {
        AsyncWriterRecovery::Opened(writer) => assert_eq!(WriterState::NotPublished, writer.state()),
        AsyncWriterRecovery::Rejected(_) => panic!("writer was validated before commit"),
    }

    let (error, state, stats) = failure.into_parts();
    assert_eq!(FsErrorKind::AlreadyExists, error.kind());
    assert_eq!(
        FsErrorKind::PermissionDenied,
        error.cleanup_error().expect("cleanup survives into_parts").kind()
    );
    assert_eq!(CopyFailureState::Unchanged, state);
    assert_eq!(0, stats.skipped);
}

#[test]
fn test_async_copy_repeated_completed_snapshot_uses_validated_statistics() {
    for (stats, options, expected_state) in [
        (
            CopyStats {
                skipped: 1,
                ..CopyStats::default()
            },
            CopyOptions::default().with_conflict(CopyConflictPolicy::Skip),
            CopyFailureState::Indeterminate,
        ),
        (
            CopyStats {
                files: 1,
                failed: 1,
                ..CopyStats::default()
            },
            CopyOptions::default().with_continue_on_error(true),
            CopyFailureState::PartiallyPublished,
        ),
    ] {
        let (file_system, probe) = async_recording_file_system(AsyncRecordingConfig {
            completed_copy: Some(AchievedAtomicity::Atomic),
            native_copy_stats: Some(stats),
            ..AsyncRecordingConfig::default()
        });
        let mut operation = file_system
            .begin_copy(path("/source"), path("/target"), options)
            .expect("preflight should succeed");
        let outcome = ready(operation.execute()).expect("configured copy should complete");
        let repeated = ready(operation.execute()).expect_err("completed operation cannot execute again");

        assert_eq!(FsErrorKind::InvalidState, repeated.error().kind());
        assert_eq!(expected_state, repeated.state());
        assert_eq!(stats, *repeated.partial_stats());
        assert_eq!(stats, *outcome.stats());
        assert_eq!(AsyncCopyOperationState::Completed, operation.state());
        assert_eq!(vec!["try_copy"], probe.calls());
    }
}

#[test]
fn test_async_stream_fallback_counts_file_and_object_sources() {
    let bytes = (0..20_000).map(|index| (index % 251) as u8).collect::<Vec<_>>();
    for (kind, expected_files, expected_objects) in [(FileKind::File, 1, 0), (FileKind::Object, 0, 1)] {
        let (file_system, probe) = async_recording_file_system(AsyncRecordingConfig {
            decline_copy: true,
            stat_kind: Some(kind),
            reader_bytes: Some(bytes.clone()),
            writer_chunk: Some(2),
            ..AsyncRecordingConfig::default()
        });
        let mut operation = file_system
            .begin_copy(path("/source"), path("/target"), CopyOptions::default())
            .expect("preflight should succeed");
        let outcome = ready_repoll(operation.execute()).expect("stream fallback should complete");

        assert_eq!(expected_files, outcome.stats().files);
        assert_eq!(expected_objects, outcome.stats().objects);
        assert_eq!(bytes.len() as u64, outcome.stats().bytes);
        assert_eq!(bytes, probe.written_bytes());
    }
}

/// Covers every failed streamed I/O stage while retaining the recovery writer.
#[test]
fn test_async_stream_fallback_failures_retain_recovery_writer() {
    for (stage, expected, writer_state) in [
        (
            AsyncCopyStage::ReaderRead,
            CopyFailureState::Indeterminate,
            WriterState::Open,
        ),
        (
            AsyncCopyStage::WriterWrite,
            CopyFailureState::Indeterminate,
            WriterState::Indeterminate,
        ),
        (
            AsyncCopyStage::WriterFlush,
            CopyFailureState::Indeterminate,
            WriterState::Indeterminate,
        ),
        (
            AsyncCopyStage::WriterCommit,
            CopyFailureState::Unchanged,
            WriterState::NotPublished,
        ),
    ] {
        let (file_system, _) = async_recording_file_system(AsyncRecordingConfig {
            failing_stage: Some(stage),
            ..AsyncRecordingConfig::default()
        });
        let mut operation = file_system
            .begin_copy(path("/source"), path("/target"), CopyOptions::default())
            .expect("preflight should succeed");
        let failure = ready(operation.execute()).expect_err("injected stage should fail");
        assert_eq!(expected, failure.state());
        assert_eq!(FsErrorKind::Io, failure.error().kind());
        if matches!(
            stage,
            AsyncCopyStage::ReaderRead
                | AsyncCopyStage::WriterWrite
                | AsyncCopyStage::WriterFlush
                | AsyncCopyStage::WriterCommit
        ) {
            assert_eq!(1, failure.partial_stats().failed);
        }
        assert!(operation.has_recovery(), "{stage:?} should retain writer");
        assert_eq!(AsyncCopyOperationState::Failed(expected), operation.state());
        assert_eq!(
            writer_state,
            operation
                .recovery()
                .map(|recovery| match recovery {
                    AsyncWriterRecovery::Opened(writer) => writer,
                    AsyncWriterRecovery::Rejected(_) => panic!("fixture must return a validated writer"),
                })
                .expect("failed fallback retains its writer")
                .state()
        );
    }
}

/// Maps provider-confirmed writer publication certainty into the copy recovery
/// state when the declined native copy reaches commit.
#[test]
fn test_async_stream_fallback_commit_failure_preserves_certainty() {
    for (writer_failure, expected, writer_state) in [
        (
            WriteFailureState::RetryableNotPublished,
            CopyFailureState::Unchanged,
            WriterState::Open,
        ),
        (
            WriteFailureState::NotPublished,
            CopyFailureState::Unchanged,
            WriterState::NotPublished,
        ),
        (
            WriteFailureState::Published,
            CopyFailureState::Published,
            WriterState::Published,
        ),
        (
            WriteFailureState::Indeterminate,
            CopyFailureState::Indeterminate,
            WriterState::Indeterminate,
        ),
    ] {
        let (file_system, _) = async_recording_file_system(AsyncRecordingConfig {
            writer_commit_failure: Some(writer_failure),
            ..AsyncRecordingConfig::default()
        });
        let mut operation = file_system
            .begin_copy(path("/source"), path("/target"), CopyOptions::default())
            .expect("copy preflight should succeed");
        let failure = ready(operation.execute()).expect_err("writer commit failure should propagate");
        assert_eq!(expected, failure.state());
        assert_eq!(
            writer_state,
            operation
                .recovery()
                .map(|recovery| match recovery {
                    AsyncWriterRecovery::Opened(writer) => writer,
                    AsyncWriterRecovery::Rejected(_) => panic!("fixture must return a validated writer"),
                })
                .expect("failed commit retains its writer")
                .state()
        );
    }
}

/// Rejects every fallback-incompatible option after the provider explicitly
/// declines native copy, before opening either stream handle.
#[test]
fn test_async_declined_copy_rejects_incompatible_fallback_options() {
    let options = [
        CopyOptions::default().with_continue_on_error(true),
        CopyOptions::default().with_preserve_metadata(MetadataPreservePolicy::Portable),
        CopyOptions::default().with_create_parent(true),
        CopyOptions::default().with_conflict(CopyConflictPolicy::Overwrite),
    ];
    for options in options {
        let (file_system, probe) = async_recording_file_system(AsyncRecordingConfig::default());
        let mut operation = file_system
            .begin_copy(path("/source"), path("/target"), options)
            .expect("these options pass copy preflight");
        let failure = ready(operation.execute()).expect_err("declined native copy must reject this fallback option");
        assert_eq!(CopyFailureState::Unchanged, failure.state());
        assert_eq!(FsErrorKind::RequirementNotMet, failure.error().kind());
        assert_eq!(vec!["try_copy"], probe.calls());
    }
}

/// Rejects a known source length over the write-session limit before opening
/// fallback handles or exposing a recovery writer.
#[test]
fn test_async_stream_fallback_rejects_known_length_over_limits_before_opening_handles() {
    let configs = [AsyncRecordingConfig {
        maximum_write_bytes: Some(4),
        ..AsyncRecordingConfig::default()
    }];
    for config in configs {
        let (file_system, probe) = async_recording_file_system(config);
        let mut operation = file_system
            .begin_copy(path("/source"), path("/target"), CopyOptions::default())
            .expect("copy preflight should succeed before source stat");
        let failure = ready(operation.execute()).expect_err("known source length over a stream limit must fail");
        assert_eq!(FsErrorKind::ResourceLimitExceeded, failure.error().kind());
        assert_eq!(CopyFailureState::Unchanged, failure.state());
        assert!(!operation.has_recovery());
        assert_eq!(vec!["try_copy", "stat"], probe.calls());
    }
}

#[test]
fn test_async_stream_fallback_enforces_caller_budgets_before_opening_handles() {
    for (options, must_precede_provider) in [
        (CopyOptions::default().with_max_bytes(Some(4)), false),
        (CopyOptions::default().with_max_entries(Some(0)), true),
        (CopyOptions::default().with_deadline(Some(Duration::ZERO)), true),
    ] {
        let (file_system, probe) = async_recording_file_system(AsyncRecordingConfig::default());
        let mut operation = file_system
            .begin_copy(path("/source"), path("/target"), options)
            .expect("copy preflight should succeed");
        let failure = ready(operation.execute()).expect_err("caller budget must reject the fallback");
        assert_eq!(FsErrorKind::ResourceLimitExceeded, failure.error().kind());
        assert_eq!(CopyFailureState::Unchanged, failure.state());
        assert!(!operation.has_recovery());
        if must_precede_provider {
            assert!(
                probe.calls().is_empty(),
                "zero work budgets should fail before provider I/O"
            );
        } else {
            assert!(
                probe.calls() == ["try_copy"] || probe.calls() == ["try_copy", "stat"],
                "byte budget should fail before stream handles open",
            );
        }
    }
}
#[test]
fn test_async_stream_fallback_ignores_range_read_limit() {
    let (file_system, probe) = async_recording_file_system(AsyncRecordingConfig {
        maximum_read_range_bytes: Some(4),
        ..AsyncRecordingConfig::default()
    });
    let mut operation = file_system
        .begin_copy(path("/source"), path("/target"), CopyOptions::default())
        .expect("copy preflight should succeed before source stat");
    let outcome = ready(operation.execute()).expect("sequential fallback should not use the range-read limit");
    assert_eq!(5, outcome.stats().bytes);
    assert_eq!(vec!["try_copy", "stat", "open_reader", "open_writer"], probe.calls());
}

/// Uses the asynchronous stream fallback when copy is not advertised.
#[test]
fn test_async_copy_fallback_does_not_require_copy_capability() {
    let (file_system, probe) = async_recording_file_system(AsyncRecordingConfig {
        omitted_capability: Some(FileSystemCapability::Copy),
        decline_copy: true,
        ..AsyncRecordingConfig::default()
    });
    let mut operation = file_system
        .begin_copy(path("/source"), path("/target"), CopyOptions::default())
        .expect("read and write capabilities should enable fallback");
    let outcome = ready(operation.execute()).expect("asynchronous stream fallback should complete");

    assert!(outcome.used_fallback());
    assert_eq!(vec!["stat", "open_reader", "open_writer"], probe.calls());
}

#[test]
fn test_async_stream_fallback_propagates_preferred_durability_and_reports_result() {
    for writer_durable in [true, false] {
        let (file_system, probe) = async_recording_file_system(AsyncRecordingConfig {
            decline_copy: true,
            writer_durable,
            ..AsyncRecordingConfig::default()
        });
        let mut operation = file_system
            .begin_copy(
                path("/source"),
                path("/target"),
                CopyOptions::default().with_durability(DurabilityRequirement::Preferred),
            )
            .expect("copy preflight should succeed");
        let outcome = ready(operation.execute()).expect("stream fallback should succeed");
        assert_eq!(DurabilityRequirement::Preferred, probe.writer_options()[0].durability());
        assert_eq!(writer_durable, outcome.durable());
        assert!(outcome.used_fallback());
    }
}

#[test]
fn test_async_native_path_does_not_apply_fallback_mode_restrictions() {
    let (file_system, probe) = async_recording_file_system(AsyncRecordingConfig {
        completed_copy: Some(AchievedAtomicity::Atomic),
        ..AsyncRecordingConfig::default()
    });
    let mut operation = file_system
        .begin_copy(path("/source"), path("/target"), CopyOptions::tree())
        .expect("native copy owns tree semantics");
    let outcome = ready(operation.execute()).expect("native copy should succeed");
    assert!(!outcome.used_fallback());
    assert_eq!(None, outcome.target_version());
    assert_eq!(vec!["try_copy"], probe.calls());
}

#[test]
fn test_async_declined_rejects_tree_and_symlink_overrides_before_stream_io() {
    for options in [
        CopyOptions::tree(),
        CopyOptions::default().with_symlink_policy(SymlinkPolicy::FollowWithinFileSystem),
    ] {
        let (file_system, probe) = async_recording_file_system(AsyncRecordingConfig {
            decline_copy: true,
            ..AsyncRecordingConfig::default()
        });
        let mut operation = file_system
            .begin_copy(path("/source"), path("/target"), options)
            .expect("copy preflight should succeed");
        let failure = ready(operation.execute()).expect_err("unsupported fallback semantics must fail");
        assert_eq!(FsErrorKind::RequirementNotMet, failure.error().kind());
        assert_eq!(vec!["try_copy"], probe.calls());
    }
}

/// Applies the same no-fallback rule to requirements that pass normal copy
/// preflight because the provider advertises the corresponding capability.
#[test]
fn test_async_declined_copy_rejects_required_fallback_guarantees() {
    let cases = [
        (
            AsyncRecordingConfig {
                completed_copy: Some(AchievedAtomicity::Atomic),
                decline_copy: true,
                ..AsyncRecordingConfig::default()
            },
            CopyOptions::default()
                .with_atomicity(AtomicityRequirement::Required)
                .with_conflict(CopyConflictPolicy::Skip),
        ),
        (
            AsyncRecordingConfig {
                completed_copy: Some(AchievedAtomicity::Atomic),
                decline_copy: true,
                ..AsyncRecordingConfig::default()
            },
            CopyOptions::default().with_durability(DurabilityRequirement::Required),
        ),
        (
            AsyncRecordingConfig {
                server_side_copy: true,
                decline_copy: true,
                ..AsyncRecordingConfig::default()
            },
            CopyOptions::default().with_server_side(ServerSidePreference::Require),
        ),
    ];
    for (config, options) in cases {
        let (file_system, probe) = async_recording_file_system(config);
        let mut operation = file_system
            .begin_copy(path("/source"), path("/target"), options)
            .expect("capability should make preflight succeed");
        let failure = ready(operation.execute()).expect_err("declined native copy must reject the required guarantee");
        assert_eq!(FsErrorKind::RequirementNotMet, failure.error().kind());
        assert_eq!(CopyFailureState::Unchanged, failure.state());
        assert_eq!(vec!["try_copy"], probe.calls());
    }
}

/// Covers cancellation during transfer, flush, and commit while preserving
/// recovery.
#[test]
fn test_async_stream_fallback_cancellation_is_indeterminate_with_recovery() {
    for stage in [
        AsyncCopyStage::ReaderRead,
        AsyncCopyStage::WriterWrite,
        AsyncCopyStage::WriterFlush,
        AsyncCopyStage::WriterCommit,
    ] {
        let (file_system, probe) = async_recording_file_system(AsyncRecordingConfig {
            pending_stage: Some(stage),
            ..AsyncRecordingConfig::default()
        });
        let mut operation = file_system
            .begin_copy(path("/source"), path("/target"), CopyOptions::default())
            .expect("preflight should succeed");
        let mut future = Box::pin(operation.execute());
        assert_pending(future.as_mut());
        let calls_before_drop = probe.calls();
        drop(future);
        assert_eq!(
            AsyncCopyOperationState::Failed(CopyFailureState::Indeterminate),
            operation.state()
        );
        assert!(operation.has_recovery(), "{stage:?} should retain writer");
        assert_eq!(
            WriterState::Indeterminate,
            operation
                .recovery()
                .map(|recovery| match recovery {
                    AsyncWriterRecovery::Opened(writer) => writer,
                    AsyncWriterRecovery::Rejected(_) => panic!("fixture must return a validated writer"),
                })
                .expect("cancelled fallback should retain its writer")
                .state(),
            "{stage:?} may have started writer I/O"
        );
        drop(operation);
        assert_eq!(calls_before_drop, probe.calls(), "drop must not call the SPI");
    }
}

#[test]
fn test_async_copy_cancel_during_skip_abort_retains_recovery() {
    let (file_system, probe) = async_recording_file_system(AsyncRecordingConfig {
        decline_copy: true,
        writer_commit_failure: Some(WriteFailureState::RetryableNotPublished),
        writer_commit_error: Some(FsErrorKind::AlreadyExists),
        pending_stage: Some(AsyncCopyStage::WriterAbort),
        ..AsyncRecordingConfig::default()
    });
    let mut operation = file_system
        .begin_copy(
            path("/source"),
            path("/target"),
            CopyOptions::default().with_conflict(CopyConflictPolicy::Skip),
        )
        .expect("copy preflight");
    let mut future = Box::pin(operation.execute());
    assert_pending(future.as_mut());
    assert_eq!(1, probe.writer_commits());
    assert_eq!(1, probe.writer_aborts());
    let calls = probe.calls();
    let confirmed = probe.written_bytes().len() as u64;
    assert!(confirmed > 0, "fixture must reach abort after transfer");
    let cancellations = probe.writer_cancellations();
    drop(future);
    assert_eq!(
        AsyncCopyOperationState::Failed(CopyFailureState::Indeterminate),
        operation.state()
    );
    match operation.recovery().expect("writer retained") {
        AsyncWriterRecovery::Opened(writer) => {
            assert_eq!(WriterState::Indeterminate, writer.state());
        }
        AsyncWriterRecovery::Rejected(_) => panic!("validated writer expected"),
    }
    for _ in 0..2 {
        let failure = ready(operation.execute()).expect_err("execute is single-use");
        assert_eq!(FsErrorKind::InvalidState, failure.error().kind());
        assert_eq!(CopyFailureState::Indeterminate, failure.state());
        assert_eq!(confirmed, failure.partial_stats().bytes);
        assert!(operation.has_recovery());
    }
    drop(operation);
    assert_eq!(calls, probe.calls());
    assert_eq!(1, probe.writer_commits());
    assert_eq!(1, probe.writer_aborts());
    assert_eq!(cancellations, probe.writer_cancellations());
}

/// Covers cancellation before fallback has allocated a writer.
#[test]
fn test_async_native_copy_cancellation_is_indeterminate_without_recovery_writer() {
    let (file_system, probe) = async_recording_file_system(AsyncRecordingConfig {
        pending_stage: Some(AsyncCopyStage::TryCopy),
        ..AsyncRecordingConfig::default()
    });
    let mut operation = file_system
        .begin_copy(path("/source"), path("/target"), CopyOptions::default())
        .expect("preflight should succeed");
    let mut future = Box::pin(operation.execute());
    assert_pending(future.as_mut());
    let calls_before_drop = probe.calls();
    drop(future);
    assert_eq!(
        AsyncCopyOperationState::Failed(CopyFailureState::Indeterminate),
        operation.state()
    );
    assert!(!operation.has_recovery());
    drop(operation);
    assert_eq!(calls_before_drop, probe.calls());
}

/// Verifies an unpolled execute future has no state or provider-I/O effect.
#[test]
fn test_dropping_unpolled_execute_future_keeps_operation_ready() {
    let (file_system, probe) = async_recording_file_system(AsyncRecordingConfig::default());
    let mut operation = file_system
        .begin_copy(path("/source"), path("/target"), CopyOptions::default())
        .expect("preflight should succeed");
    let future = operation.execute();
    drop(future);
    assert_eq!(AsyncCopyOperationState::Ready, operation.state());
    assert!(probe.calls().is_empty());
}

/// Rechecks a completed native outcome after provider I/O.
#[test]
fn test_async_completed_copy_rechecks_required_atomicity() {
    let (file_system, _) = async_recording_file_system(AsyncRecordingConfig {
        completed_copy: Some(AchievedAtomicity::NonAtomic),
        native_copy_stats: Some(CopyStats {
            files: 1,
            ..CopyStats::default()
        }),
        ..AsyncRecordingConfig::default()
    });
    let mut operation = file_system
        .begin_copy(
            path("/source"),
            path("/target"),
            CopyOptions::default().with_atomicity(AtomicityRequirement::Required),
        )
        .expect("preflight should succeed");
    let failure = ready(operation.execute()).expect_err("downgraded completed copy must fail");
    assert_eq!(FsErrorKind::ProviderContractViolation, failure.error().kind());
    assert_eq!(CopyFailureState::Published, failure.state());
}

/// Verifies an asynchronous native completion cannot satisfy a required
/// server-side request merely because the provider advertises the capability.
#[test]
fn test_async_completed_native_copy_violates_required_server_side() {
    let (file_system, _) = async_recording_file_system(AsyncRecordingConfig {
        completed_copy: Some(AchievedAtomicity::Atomic),
        server_side_copy: true,
        native_copy_stats: Some(CopyStats {
            files: 1,
            ..CopyStats::default()
        }),
        ..AsyncRecordingConfig::default()
    });
    let mut operation = file_system
        .begin_copy(
            path("/source"),
            path("/target"),
            CopyOptions::default().with_server_side(ServerSidePreference::Require),
        )
        .expect("server-side capability should pass preflight");
    let failure = ready(operation.execute()).expect_err("native completion cannot satisfy server-side requirement");
    assert_eq!(CopyFailureState::Published, failure.state());
    assert_eq!(FsErrorKind::ProviderContractViolation, failure.error().kind());
}

/// Verifies asynchronous successful completion cannot omit a requested
/// metadata preservation fact.
#[test]
fn test_async_completed_copy_missing_metadata_is_contract_failure() {
    let (file_system, _) = async_recording_file_system(AsyncRecordingConfig {
        completed_copy: Some(AchievedAtomicity::Atomic),
        native_copy_stats: Some(CopyStats {
            files: 1,
            ..CopyStats::default()
        }),
        ..AsyncRecordingConfig::default()
    });
    let mut operation = file_system
        .begin_copy(
            path("/source"),
            path("/target"),
            CopyOptions::default().with_preserve_metadata(MetadataPreservePolicy::Portable),
        )
        .expect("metadata policy needs no capability preflight");
    let failure = ready(operation.execute()).expect_err("missing metadata preservation must be rejected");
    assert_eq!(CopyFailureState::Published, failure.state());
    assert_eq!(FsErrorKind::ProviderContractViolation, failure.error().kind());
}

#[test]
fn test_async_copy_violation_uses_skip_publication_facts() {
    let (file_system, _) = async_recording_file_system(AsyncRecordingConfig {
        completed_copy: Some(AchievedAtomicity::NonAtomic),
        native_copy_stats: Some(CopyStats {
            skipped: 1,
            ..CopyStats::default()
        }),
        ..AsyncRecordingConfig::default()
    });
    let mut operation = file_system
        .begin_copy(
            path("/source"),
            path("/target"),
            CopyOptions::file()
                .with_conflict(CopyConflictPolicy::Skip)
                .with_atomicity(AtomicityRequirement::Required),
        )
        .expect("preflight should succeed");
    let failure = ready(operation.execute()).expect_err("non-atomic result must fail the request");
    assert_eq!(CopyFailureState::Indeterminate, failure.state());
    assert_eq!(FsErrorKind::ProviderContractViolation, failure.error().kind());
}

#[test]
fn test_async_copy_accepts_confirmed_full_skip_for_required_atomicity() {
    let (file_system, _) = async_recording_file_system(AsyncRecordingConfig {
        completed_copy: Some(AchievedAtomicity::NonAtomic),
        copy_unchanged: true,
        native_copy_stats: Some(CopyStats {
            skipped: 1,
            ..CopyStats::default()
        }),
        ..AsyncRecordingConfig::default()
    });
    let mut operation = file_system
        .begin_copy(
            path("/source"),
            path("/target"),
            CopyOptions::file()
                .with_conflict(CopyConflictPolicy::Skip)
                .with_atomicity(AtomicityRequirement::Required)
                .with_durability(DurabilityRequirement::Required)
                .with_preserve_metadata(MetadataPreservePolicy::Portable),
        )
        .expect("preflight should succeed");
    let outcome = ready(operation.execute()).expect("confirmed skip is unchanged");
    assert!(outcome.unchanged());
    assert_eq!(1, outcome.stats().skipped);
    assert_eq!(AchievedAtomicity::NonAtomic, outcome.atomicity());
    assert!(!outcome.durable());
    assert_eq!(MetadataPreservePolicy::None, outcome.metadata());
}

#[test]
fn test_async_copy_violation_rejects_inconsistent_skip_stats() {
    let (file_system, _) = async_recording_file_system(AsyncRecordingConfig {
        completed_copy: Some(AchievedAtomicity::NonAtomic),
        native_copy_stats: Some(CopyStats {
            skipped: 1,
            bytes: 100,
            ..CopyStats::default()
        }),
        ..AsyncRecordingConfig::default()
    });
    let mut operation = file_system
        .begin_copy(
            path("/source"),
            path("/target"),
            CopyOptions::file()
                .with_conflict(CopyConflictPolicy::Skip)
                .with_atomicity(AtomicityRequirement::Required),
        )
        .expect("preflight should succeed");
    let failure = ready(operation.execute()).expect_err("inconsistent completion stats must fail");
    assert_eq!(CopyFailureState::Indeterminate, failure.state());
    assert_eq!(FsErrorKind::ProviderContractViolation, failure.error().kind());
}

#[test]
fn test_async_tree_copy_violation_preserves_partial_publication_facts() {
    let (file_system, _) = async_recording_file_system(AsyncRecordingConfig {
        completed_copy: Some(AchievedAtomicity::NonAtomic),
        native_copy_stats: Some(CopyStats {
            files: 1,
            directories: 1,
            failed: 1,
            ..CopyStats::default()
        }),
        ..AsyncRecordingConfig::default()
    });
    let mut operation = file_system
        .begin_copy(
            path("/source"),
            path("/target"),
            CopyOptions::tree().with_max_entries(Some(1)),
        )
        .expect("preflight should succeed");
    let failure = ready(operation.execute()).expect_err("partial completed tree must violate atomicity");

    assert_eq!(FsErrorKind::ProviderContractViolation, failure.error().kind());
    assert_eq!(CopyFailureState::PartiallyPublished, failure.state());
    assert_eq!(1, failure.partial_stats().files);
    assert_eq!(1, failure.partial_stats().directories);
    assert_eq!(1, failure.partial_stats().failed);
}

/// Verifies an asynchronous provider failure retains the requested source and
/// target instead of the facade root placeholder.
#[test]
fn test_async_native_copy_failure_has_source_and_target_context() {
    let (file_system, _) = async_recording_file_system(AsyncRecordingConfig {
        copy_failure: true,
        ..AsyncRecordingConfig::default()
    });
    let source = path("/source");
    let target = path("/target");
    let mut operation = file_system
        .begin_copy(source.clone(), target.clone(), CopyOptions::default())
        .expect("preflight should succeed");
    let failure = ready(operation.execute()).expect_err("provider failure should propagate");
    assert_eq!(Some(&source), failure.error().path());
    assert_eq!(Some(&target), failure.error().target());
    assert_eq!(Some("async-recording"), failure.error().provider());
}

/// Verifies asynchronous copy failures are safely formattable and can be
/// consumed into the owned recovery facts required by a caller.
#[test]
fn test_async_copy_failure_exposes_owned_error_state_and_stats() {
    let (file_system, _) = async_recording_file_system(AsyncRecordingConfig {
        copy_failure: true,
        ..AsyncRecordingConfig::default()
    });
    let mut operation = file_system
        .begin_copy(path("/source"), path("/target"), CopyOptions::default())
        .expect("preflight should succeed");
    let failure = ready(operation.execute()).expect_err("provider failure should propagate");
    assert!(format!("{failure}").contains("injected"));
    assert!(format!("{failure:?}").contains("AsyncCopyFailure"));
    assert_eq!(0, failure.partial_stats().bytes);
    let as_error: &dyn std::error::Error = &failure;
    let source = as_error.source().expect("Display/Error source should be available");
    assert!(
        source.to_string().contains("injected"),
        "source error should be preserved"
    );

    let (error, state, stats) = failure.into_parts();
    assert_eq!(FsErrorKind::Io, error.kind());
    assert_eq!(CopyFailureState::Indeterminate, state);
    assert_eq!(0, stats.bytes);
}

#[test]
fn test_async_repeated_native_failure_replays_snapshot_without_provider_retry() {
    let (file_system, probe) = async_recording_file_system(AsyncRecordingConfig {
        copy_failure: true,
        ..AsyncRecordingConfig::default()
    });
    let mut operation = file_system
        .begin_copy(path("/source"), path("/target"), CopyOptions::default())
        .expect("preflight should succeed");

    let first = ready(operation.execute()).expect_err("injected copy failure should propagate");
    let first_state = first.state();
    let first_stats = *first.partial_stats();
    let repeated = ready(operation.execute()).expect_err("a failed operation cannot execute again");

    assert_eq!(FsErrorKind::InvalidState, repeated.error().kind());
    assert_eq!(first_state, repeated.state());
    assert_eq!(first_stats, *repeated.partial_stats());
    assert_eq!(
        AsyncCopyOperationState::Failed(CopyFailureState::Indeterminate),
        operation.state()
    );
    assert_eq!(vec!["try_copy"], probe.calls());
}

#[test]
fn test_async_repeated_completed_copy_replays_indeterminate_snapshot_without_provider_retry() {
    let (file_system, probe) = async_recording_file_system(AsyncRecordingConfig {
        completed_copy: Some(AchievedAtomicity::Atomic),
        ..AsyncRecordingConfig::default()
    });
    let mut operation = file_system
        .begin_copy(path("/source"), path("/target"), CopyOptions::default())
        .expect("preflight should succeed");

    let outcome = ready(operation.execute()).expect("configured copy should complete");
    let stats = *outcome.stats();
    let repeated = ready(operation.execute()).expect_err("a completed operation cannot execute again");

    assert_eq!(FsErrorKind::InvalidState, repeated.error().kind());
    assert_eq!(CopyFailureState::Indeterminate, repeated.state());
    assert_eq!(stats, *repeated.partial_stats());
    assert_eq!(AsyncCopyOperationState::Completed, operation.state());
    assert_eq!(vec!["try_copy"], probe.calls());
}

/// Taking and dropping an indeterminate recovery writer does not request
/// unconfirmed provider cancellation.
#[test]
fn test_async_indeterminate_recovery_writer_drop_skips_cancellation() {
    let (file_system, probe) = async_recording_file_system(AsyncRecordingConfig {
        failing_stage: Some(AsyncCopyStage::WriterFlush),
        ..AsyncRecordingConfig::default()
    });
    let mut operation = file_system
        .begin_copy(path("/source"), path("/target"), CopyOptions::default())
        .expect("preflight should succeed");
    let _ = ready(operation.execute()).expect_err("flush should fail");
    let writer = operation
        .take_recovery()
        .map(|recovery| match recovery {
            AsyncWriterRecovery::Opened(writer) => writer,
            AsyncWriterRecovery::Rejected(_) => panic!("fixture must return a validated writer"),
        })
        .expect("writer should be retained");
    drop(writer);
    assert_eq!(0, probe.writer_cancellations());
}
