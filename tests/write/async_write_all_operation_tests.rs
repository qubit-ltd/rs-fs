// =============================================================================
//    Copyright (c) 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================
//! Owning write publication facts observed through the public facade.

use std::error::Error;
use std::fmt;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::task::Context;
use std::task::Poll;

use qubit_fs::AsyncFileSystem;
use qubit_fs::FsError;
use qubit_fs::FsResult;
use qubit_fs::Path;
use qubit_fs::error::FsEffectState;
use qubit_fs::error::FsErrorKind;
use qubit_fs::error::FsOperation;
use qubit_fs::metadata::AchievedAtomicity;
use qubit_fs::metadata::FileSystemCapabilities;
use qubit_fs::metadata::FileSystemCapability;
use qubit_fs::metadata::FileSystemId;
use qubit_fs::metadata::FileSystemInfo;
use qubit_fs::metadata::FileSystemLimits;
use qubit_fs::metadata::OpenedFileInfo;
use qubit_fs::metadata::PublicationMethod;
use qubit_fs::metadata::SymlinkPolicy;
use qubit_fs::metadata::WriteOutcome;
use qubit_fs::path::PathConstraints;
use qubit_fs::path::PathSemantics;
use qubit_fs::spi::AsyncFileSystemSpi;
use qubit_fs::spi::AsyncFileWriteSession;
use qubit_fs::spi::OpenWriterRequest;
use qubit_fs::spi::OpenedAsyncWriter;
use qubit_fs::spi::ProviderOperation;
use qubit_fs::spi::ProviderOperations;
use qubit_fs::spi::ProviderProperties;
use qubit_fs::spi::SpiFuture;
use qubit_fs::spi::StatRequest;
use qubit_fs::spi::StatResponse;
use qubit_fs::write::AsyncWriteAllOperationState;
use qubit_fs::write::AsyncWriterRecovery;
use qubit_fs::write::WriteAbortOutcome;
use qubit_fs::write::WriteDisposition;
use qubit_fs::write::WriteFailure;
use qubit_fs::write::WriteFailureState;
use qubit_fs::write::WriteOptions;
use qubit_fs::write::WriterState;
use qubit_io::AsyncOutput;
use qubit_io::TransferError;
use qubit_io::TransferProgress;
use qubit_io::TransferResult;

use crate::async_recording_spi::AsyncCopyStage;
use crate::async_recording_spi::AsyncRecordingConfig;
use crate::async_recording_spi::async_recording_file_system;
use crate::poll_support::assert_pending;
use crate::poll_support::ready;

#[test]
fn test_open_failure_requires_explicit_unchanged_evidence() {
    for (kind, effect, expected) in [
        (
            FsErrorKind::Io,
            Some(FsEffectState::Unchanged),
            WriteFailureState::NotPublished,
        ),
        (FsErrorKind::Io, None, WriteFailureState::Indeterminate),
        (
            FsErrorKind::Io,
            Some(FsEffectState::Applied),
            WriteFailureState::Indeterminate,
        ),
        (
            FsErrorKind::Io,
            Some(FsEffectState::PartiallyApplied),
            WriteFailureState::Indeterminate,
        ),
        (
            FsErrorKind::Io,
            Some(FsEffectState::Indeterminate),
            WriteFailureState::Indeterminate,
        ),
        (
            FsErrorKind::Indeterminate,
            Some(FsEffectState::Unchanged),
            WriteFailureState::Indeterminate,
        ),
    ] {
        let (filesystem, probe) = async_recording_file_system(AsyncRecordingConfig {
            writer_open_error: Some(kind),
            writer_open_effect: effect,
            ..Default::default()
        });
        let mut operation = filesystem
            .begin_write_all(
                Path::parse("/target").expect("valid target"),
                b"bytes".to_vec(),
                WriteOptions::default(),
            )
            .expect("preflight succeeds");
        let failure = ready(operation.execute()).expect_err("provider open fails");
        assert_eq!(expected, failure.state(), "kind={kind:?}, effect={effect:?}");
        assert_eq!(effect, failure.error().effect_state());
        assert!(!operation.has_recovery());
        assert_eq!(vec!["open_writer"], probe.calls());
    }
}

#[test]
fn test_success_snapshots_bytes_and_releases_completed_writer() {
    let (filesystem, _) = async_recording_file_system(Default::default());
    let mut operation = filesystem
        .begin_write_all(
            Path::parse("/target").expect("valid target"),
            b"bytes".to_vec(),
            WriteOptions::default(),
        )
        .expect("preflight succeeds");
    ready(operation.execute()).expect("write succeeds");
    assert_eq!(5, operation.written_bytes(), "success retains confirmed byte count");
    assert!(operation.remaining_bytes().is_empty());
    assert!(
        !operation.has_recovery(),
        "committed writer has no recovery responsibility"
    );
}

#[test]
fn test_operation_owns_request_and_repeated_success_preserves_snapshot() {
    let (mut operation, probe) = {
        let (filesystem, probe) = async_recording_file_system(Default::default());
        let bytes = b"owned".to_vec();
        (
            filesystem
                .begin_write_all(Path::parse("/owned").unwrap(), bytes, WriteOptions::default())
                .unwrap(),
            probe,
        )
    };
    assert_eq!("/owned", operation.path().to_string());
    assert_eq!(
        "async-recording",
        operation.filesystem().properties().info().provider_id()
    );
    ready(operation.execute()).unwrap();
    let calls = probe.calls();
    let failure = ready(operation.execute()).unwrap_err();
    assert_eq!(FsErrorKind::InvalidState, failure.error().kind());
    assert_eq!(WriteFailureState::Published, failure.state());
    assert_eq!(5, failure.written_bytes());
    assert_eq!(AsyncWriteAllOperationState::Completed, operation.state());
    assert_eq!(calls, probe.calls());
    assert_eq!(0, probe.writer_cancellations());
}

#[test]
fn test_unpolled_execute_preserves_ready_request() {
    let (filesystem, probe) = async_recording_file_system(Default::default());
    let mut operation = filesystem
        .begin_write_all(Path::parse("/empty").unwrap(), Vec::new(), WriteOptions::default())
        .unwrap();
    drop(operation.execute());
    assert_eq!(AsyncWriteAllOperationState::Ready, operation.state());
    assert!(probe.calls().is_empty());
    ready(operation.execute()).unwrap();
    assert_eq!(0, operation.written_bytes());
    assert!(!operation.has_recovery());
}

#[test]
fn test_async_write_all_zero_progress_after_append_prefix_preserves_publication_facts() {
    let (filesystem, probe) = async_recording_file_system(AsyncRecordingConfig {
        writer_zero_progress_after: Some(2),
        writer_direct: true,
        ..Default::default()
    });
    let mut operation = filesystem
        .begin_write_all(
            Path::parse("/target").expect("valid target"),
            b"abcd".to_vec(),
            WriteOptions::default().with_disposition(WriteDisposition::Append),
        )
        .expect("preflight succeeds");
    let failure = ready(operation.execute()).expect_err("nonempty zero progress is WriteZero");

    assert_eq!(b"ab", probe.written_bytes().as_slice());
    assert_eq!(2, failure.written_bytes());
    assert_eq!(WriteFailureState::Indeterminate, failure.state());
    assert_eq!(
        AsyncWriteAllOperationState::Failed(WriteFailureState::Indeterminate),
        operation.state()
    );
    assert_eq!(0, probe.writer_commits());
    assert_eq!(0, probe.writer_aborts());
    assert!(operation.has_recovery());
    assert_eq!(
        WriterState::Indeterminate,
        match operation.recovery().unwrap() {
            AsyncWriterRecovery::Opened(writer) => writer.state(),
            AsyncWriterRecovery::Rejected(_) => panic!("fixture returns a validated writer"),
        }
    );

    let abort = operation
        .recovery()
        .map(|recovery| match recovery {
            AsyncWriterRecovery::Opened(writer) => ready(writer.abort_async()),
            AsyncWriterRecovery::Rejected(_) => panic!("fixture returns a validated writer"),
        })
        .expect("recovery writer retained")
        .expect("abort confirms direct append publication");
    assert_eq!(WriteAbortOutcome::Published, abort);
    assert_eq!(1, probe.writer_aborts());
    assert_eq!(b"ab", probe.written_bytes().as_slice());
    assert_eq!(2, operation.written_bytes());
    assert_eq!(
        AsyncWriteAllOperationState::Failed(WriteFailureState::Indeterminate),
        operation.state()
    );
}

#[test]
fn test_async_write_all_zero_progress_after_direct_create_new_prefix_is_indeterminate() {
    for disposition in [WriteDisposition::CreateNew, WriteDisposition::CreateOrReplace] {
        let (filesystem, probe) = async_recording_file_system(AsyncRecordingConfig {
            writer_zero_progress_after: Some(2),
            writer_direct: true,
            ..Default::default()
        });
        let mut operation = filesystem
            .begin_write_all(
                Path::parse("/target").expect("valid target"),
                b"abcd".to_vec(),
                WriteOptions::default().with_disposition(disposition),
            )
            .expect("preflight succeeds");
        let failure = ready(operation.execute()).expect_err("nonempty zero progress is WriteZero");
        assert_eq!(b"ab", probe.written_bytes().as_slice());
        assert_eq!(2, failure.written_bytes());
        assert_eq!(WriteFailureState::Indeterminate, failure.state());
        assert_eq!(
            std::io::ErrorKind::WriteZero,
            failure
                .error()
                .source()
                .and_then(|source| source.downcast_ref::<TransferError>())
                .and_then(TransferError::raw_io_error)
                .map(std::io::Error::kind)
                .unwrap(),
        );
        assert_eq!(0, probe.writer_commits());
        assert_eq!(0, probe.writer_aborts());
        assert!(operation.has_recovery());
        assert_eq!(
            WriterState::Indeterminate,
            match operation.recovery().unwrap() {
                AsyncWriterRecovery::Opened(writer) => writer.state(),
                AsyncWriterRecovery::Rejected(_) => panic!("fixture returns a validated writer"),
            }
        );
        assert_eq!(
            AsyncWriteAllOperationState::Failed(WriteFailureState::Indeterminate),
            operation.state()
        );
    }
}

#[test]
fn test_async_write_all_first_zero_progress_preserves_snapshot_on_retry() {
    let (filesystem, probe) = async_recording_file_system(AsyncRecordingConfig {
        writer_zero_progress_after: Some(0),
        writer_direct: true,
        ..Default::default()
    });
    let mut operation = filesystem
        .begin_write_all(
            Path::parse("/target").expect("valid target"),
            b"data".to_vec(),
            WriteOptions::default().with_disposition(WriteDisposition::CreateNew),
        )
        .expect("preflight succeeds");
    let failure = ready(operation.execute()).expect_err("first nonempty zero progress is WriteZero");

    assert_eq!(0, failure.written_bytes());
    assert_eq!(WriteFailureState::Indeterminate, failure.state());
    assert_eq!(
        std::io::ErrorKind::WriteZero,
        failure
            .error()
            .source()
            .and_then(|source| source.downcast_ref::<TransferError>())
            .and_then(TransferError::raw_io_error)
            .map(std::io::Error::kind)
            .unwrap(),
    );
    assert_eq!(
        AsyncWriteAllOperationState::Failed(WriteFailureState::Indeterminate),
        operation.state()
    );
    assert!(operation.has_recovery());
    assert_eq!(
        WriterState::Indeterminate,
        match operation.recovery().unwrap() {
            AsyncWriterRecovery::Opened(writer) => writer.state(),
            AsyncWriterRecovery::Rejected(_) => panic!("fixture returns a validated writer"),
        }
    );
    assert_eq!(0, probe.writer_commits());
    let calls = probe.calls();
    let retry = ready(operation.execute()).expect_err("repeated execution preserves failure snapshot");
    assert_eq!(FsErrorKind::InvalidState, retry.error().kind());
    assert_eq!(WriteFailureState::Indeterminate, retry.state());
    assert_eq!(0, retry.written_bytes());
    assert_eq!(calls, probe.calls());
    assert_eq!(0, probe.writer_commits());
}

#[test]
fn test_async_write_all_zero_progress_after_staged_prefix_preserves_failure_snapshot() {
    let (filesystem, probe) = async_recording_file_system(AsyncRecordingConfig {
        writer_zero_progress_after: Some(2),
        ..Default::default()
    });
    let mut operation = filesystem
        .begin_write_all(
            Path::parse("/target").expect("valid target"),
            b"abcd".to_vec(),
            WriteOptions::default().with_disposition(WriteDisposition::CreateNew),
        )
        .expect("preflight succeeds");
    let failure = ready(operation.execute()).expect_err("nonempty zero progress is WriteZero");
    assert_eq!(b"ab", probe.written_bytes().as_slice());
    assert_eq!(2, failure.written_bytes());
    assert_eq!(WriteFailureState::Indeterminate, failure.state());
    assert_eq!(0, probe.writer_commits());
    assert_eq!(0, probe.writer_aborts());
    assert_eq!(
        WriterState::Indeterminate,
        match operation.recovery().unwrap() {
            AsyncWriterRecovery::Opened(writer) => writer.state(),
            AsyncWriterRecovery::Rejected(_) => panic!("fixture returns a validated writer"),
        }
    );
    let abort = operation
        .recovery()
        .map(|recovery| match recovery {
            AsyncWriterRecovery::Opened(writer) => ready(writer.abort_async()),
            AsyncWriterRecovery::Rejected(_) => panic!("fixture returns a validated writer"),
        })
        .unwrap()
        .unwrap();
    assert_eq!(WriteAbortOutcome::NotPublished, abort);
    assert_eq!(1, probe.writer_aborts());
    assert_eq!(2, failure.written_bytes());
    assert_eq!(WriteFailureState::Indeterminate, failure.state());
    assert_eq!(
        AsyncWriteAllOperationState::Failed(WriteFailureState::Indeterminate),
        operation.state()
    );
}

#[test]
fn test_async_write_all_zero_progress_empty_payload_is_successful() {
    let (filesystem, probe) = async_recording_file_system(AsyncRecordingConfig {
        writer_zero_progress_after: Some(0),
        writer_direct: true,
        ..Default::default()
    });
    let mut operation = filesystem
        .begin_write_all(
            Path::parse("/empty").expect("valid target"),
            Vec::new(),
            WriteOptions::default().with_disposition(WriteDisposition::Append),
        )
        .expect("preflight succeeds");
    ready(operation.execute()).expect("empty payload succeeds");
    assert!(probe.written_bytes().is_empty());
    assert_eq!(0, operation.written_bytes());
    assert_eq!(1, probe.writer_commits());
    assert_eq!(0, probe.writer_aborts());
}

#[test]
fn test_cancellation_preserves_confirmed_progress_and_recovery_ownership() {
    for (stage, expected_bytes, has_writer) in [
        (AsyncCopyStage::OpenWriter, 0, false),
        (AsyncCopyStage::WriterWrite, 0, true),
        (AsyncCopyStage::WriterFlush, 5, true),
        (AsyncCopyStage::WriterCommit, 5, true),
    ] {
        let (filesystem, probe) = async_recording_file_system(AsyncRecordingConfig {
            pending_stage: Some(stage),
            ..Default::default()
        });
        let mut operation = filesystem
            .begin_write_all(
                Path::parse("/cancel").unwrap(),
                b"bytes".to_vec(),
                WriteOptions::default(),
            )
            .unwrap();
        {
            let mut execution = std::pin::pin!(operation.execute());
            assert_pending(execution.as_mut());
        }
        let state = AsyncWriteAllOperationState::Failed(WriteFailureState::Indeterminate);
        assert_eq!(state, operation.state(), "{stage:?}");
        assert_eq!(expected_bytes, operation.written_bytes(), "{stage:?}");
        assert_eq!(
            &b"bytes"[expected_bytes as usize..],
            operation.remaining_bytes(),
            "{stage:?}"
        );
        assert_eq!(has_writer, operation.has_recovery());
        let calls = probe.calls();
        let failure = ready(operation.execute()).unwrap_err();
        assert_eq!(FsErrorKind::InvalidState, failure.error().kind());
        assert_eq!(expected_bytes, failure.written_bytes());
        assert_eq!(calls, probe.calls());
        let writer = operation.take_recovery().map(|recovery| match recovery {
            AsyncWriterRecovery::Opened(writer) => writer,
            AsyncWriterRecovery::Rejected(_) => panic!("fixture must return a validated writer"),
        });
        assert_eq!(has_writer, writer.is_some());
        assert!(!operation.has_recovery());
        assert_eq!(state, operation.state());
        assert_eq!(expected_bytes, operation.written_bytes());
    }
}

#[test]
fn test_short_writes_count_all_confirmed_bytes() {
    for chunk in [1, 2, 4] {
        let (filesystem, _) = async_recording_file_system(AsyncRecordingConfig {
            writer_chunk: Some(chunk),
            ..Default::default()
        });
        let mut operation = filesystem
            .begin_write_all(
                Path::parse("/short").unwrap(),
                b"bytes".to_vec(),
                WriteOptions::default(),
            )
            .unwrap();
        ready(operation.execute()).unwrap();
        assert_eq!(5, operation.written_bytes());
        assert!(!operation.has_recovery());
    }
}

#[test]
fn test_partial_write_failure_and_cancellation_count_only_acknowledged_bytes() {
    for pending in [false, true] {
        let (filesystem, _) = async_recording_file_system(AsyncRecordingConfig {
            writer_chunk: Some(1),
            writer_progress_before_stop: 3,
            pending_stage: pending.then_some(AsyncCopyStage::WriterWrite),
            failing_stage: (!pending).then_some(AsyncCopyStage::WriterWrite),
            ..Default::default()
        });
        let mut operation = filesystem
            .begin_write_all(
                Path::parse("/partial").unwrap(),
                b"bytes".to_vec(),
                WriteOptions::default(),
            )
            .unwrap();
        if pending {
            let mut execution = std::pin::pin!(operation.execute());
            assert_pending(execution.as_mut());
        } else {
            let failure = ready(operation.execute()).unwrap_err();
            assert_eq!(3, failure.written_bytes());
            assert_eq!(WriteFailureState::Indeterminate, failure.state());
        }
        assert_eq!(3, operation.written_bytes());
        assert_eq!(b"es", operation.remaining_bytes());
        assert!(operation.has_recovery());
        let snapshot = operation.state();
        let mut writer = operation
            .take_recovery()
            .map(|recovery| match recovery {
                AsyncWriterRecovery::Opened(writer) => writer,
                AsyncWriterRecovery::Rejected(_) => {
                    panic!("fixture must return a validated writer")
                }
            })
            .unwrap();
        let _outcome = ready(writer.abort_async()).unwrap();
        assert_eq!(snapshot, operation.state());
        assert_eq!(3, operation.written_bytes());
    }
}

#[test]
fn test_flush_and_commit_failures_preserve_progress_and_abort_failure_retains_writer() {
    for state in [
        WriteFailureState::NotPublished,
        WriteFailureState::Published,
        WriteFailureState::Indeterminate,
    ] {
        let (filesystem, _) = async_recording_file_system(AsyncRecordingConfig {
            writer_commit_failure: Some(state),
            writer_abort_failure: Some(FsErrorKind::Io),
            ..Default::default()
        });
        let mut operation = filesystem
            .begin_write_all(
                Path::parse("/commit").unwrap(),
                b"bytes".to_vec(),
                WriteOptions::default(),
            )
            .unwrap();
        let failure = ready(operation.execute()).unwrap_err();
        assert_eq!(state, failure.state());
        assert_eq!(5, failure.written_bytes());
        let cleanup_error = ready(
            operation
                .recovery()
                .map(|recovery| match recovery {
                    AsyncWriterRecovery::Opened(writer) => writer,
                    AsyncWriterRecovery::Rejected(_) => {
                        panic!("fixture must return a validated writer")
                    }
                })
                .unwrap()
                .abort_async(),
        )
        .unwrap_err();
        assert_eq!(FsErrorKind::Io, cleanup_error.kind());
        assert!(operation.has_recovery());
        assert_eq!(state, failure.state());
        assert_eq!(5, operation.written_bytes());
    }
    let (filesystem, _) = async_recording_file_system(AsyncRecordingConfig {
        failing_stage: Some(AsyncCopyStage::WriterFlush),
        ..Default::default()
    });
    let mut operation = filesystem
        .begin_write_all(
            Path::parse("/flush").unwrap(),
            b"bytes".to_vec(),
            WriteOptions::default(),
        )
        .unwrap();
    let failure = ready(operation.execute()).unwrap_err();
    assert_eq!(5, failure.written_bytes());
    assert!(operation.has_recovery());
}

#[test]
fn test_debug_omits_payload_and_consumed_failure_does_not_release_recovery() {
    let (filesystem, probe) = async_recording_file_system(AsyncRecordingConfig {
        writer_commit_failure: Some(WriteFailureState::RetryableNotPublished),
        ..Default::default()
    });
    let mut operation = filesystem
        .begin_write_all(
            Path::parse("/safe-diagnostic").unwrap(),
            b"private-report-payload".to_vec(),
            WriteOptions::default(),
        )
        .unwrap();
    assert!(!format!("{operation:?}").contains("private-report-payload"));
    let error = ready(operation.execute()).unwrap_err().into_error();
    assert_eq!(FsErrorKind::Io, error.kind());
    assert!(operation.has_recovery());
    assert_eq!(
        AsyncWriteAllOperationState::Failed(WriteFailureState::RetryableNotPublished),
        operation.state()
    );
    assert_eq!(0, probe.writer_cancellations());
    assert!(!format!("{operation:?}").contains("private-report-payload"));
    let _outcome = ready(
        operation
            .recovery()
            .map(|recovery| match recovery {
                AsyncWriterRecovery::Opened(writer) => writer,
                AsyncWriterRecovery::Rejected(_) => {
                    panic!("fixture must return a validated writer")
                }
            })
            .unwrap()
            .abort_async(),
    )
    .unwrap();
}

#[derive(Clone, Copy)]
enum WriteErrorCase {
    TypedCorruption(TransferProgress),
    OrdinaryInvalidData,
}

struct WriteProbe {
    accepted: Vec<u8>,
    commits: usize,
}

struct TypedErrorProvider {
    error_case: WriteErrorCase,
    probe: Arc<Mutex<WriteProbe>>,
}

struct TypedErrorWriter {
    error_case: WriteErrorCase,
    probe: Arc<Mutex<WriteProbe>>,
    accepted_once: bool,
}

#[derive(Debug)]
struct ProviderMarker;

impl fmt::Display for ProviderMarker {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("typed write provider marker")
    }
}

impl Error for ProviderMarker {}

fn source_contains_provider_marker(error: &(dyn Error + 'static)) -> bool {
    let mut current = Some(error);
    while let Some(source) = current {
        if source.is::<ProviderMarker>() {
            return true;
        }
        current = source.source();
    }
    false
}

impl AsyncOutput for TypedErrorWriter {
    type Item = u8;

    unsafe fn poll_write_unchecked(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        bytes: &[u8],
        index: usize,
        count: usize,
    ) -> Poll<TransferResult<usize>> {
        let this = self.get_mut();
        if !this.accepted_once {
            this.accepted_once = true;
            this.probe
                .lock()
                .expect("write probe lock should succeed")
                .accepted
                .push(bytes[index]);
            return Poll::Ready(Ok(count.min(1)));
        }

        let (cause, progress) = match this.error_case {
            WriteErrorCase::TypedCorruption(progress) => (
                FsError::with_source(
                    FsErrorKind::DataCorruption,
                    FsOperation::Write,
                    "provider confirmed corrupt write data",
                    ProviderMarker,
                )
                .into_io_error(),
                progress,
            ),
            WriteErrorCase::OrdinaryInvalidData => (
                io::Error::new(io::ErrorKind::InvalidData, ProviderMarker),
                TransferProgress::Exact(0),
            ),
        };
        Poll::Ready(Err(qubit_io::TransferError::from_io(cause, progress)))
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<TransferResult<()>> {
        Poll::Ready(Ok(()))
    }
}

impl AsyncFileWriteSession for TypedErrorWriter {
    fn commit_async<'a>(self: Pin<&'a mut Self>) -> SpiFuture<'a, Result<WriteOutcome, WriteFailure>> {
        self.get_mut()
            .probe
            .lock()
            .expect("write probe lock should succeed")
            .commits += 1;
        Box::pin(async { Ok(WriteOutcome::new(AchievedAtomicity::Atomic, PublicationMethod::Direct)) })
    }

    fn abort_async<'a>(self: Pin<&'a mut Self>) -> SpiFuture<'a, FsResult<WriteAbortOutcome>> {
        Box::pin(async { Ok(WriteAbortOutcome::NotPublished) })
    }
}

impl AsyncFileSystemSpi for TypedErrorProvider {
    fn properties(&self) -> ProviderProperties {
        ProviderProperties::new(
            FileSystemInfo::new(
                FileSystemId::new("typed-error").expect("valid provider id"),
                "typed-error",
                PathSemantics::Hierarchical,
            ),
            ProviderOperations::new()
                .with(ProviderOperation::Stat)
                .with(ProviderOperation::OpenWriter),
            FileSystemCapabilities::new().with_conditional(FileSystemCapability::Write),
            FileSystemLimits::unknown(),
            PathConstraints::absolute(),
            SymlinkPolicy::Reject,
        )
        .expect("valid provider properties")
    }

    fn stat<'a>(&'a self, _: StatRequest<'a>) -> SpiFuture<'a, FsResult<StatResponse>> {
        Box::pin(async { unreachable!("write test does not stat") })
    }

    fn open_writer<'a>(&'a self, request: OpenWriterRequest<'a>) -> SpiFuture<'a, FsResult<OpenedAsyncWriter>> {
        let info = OpenedFileInfo::new(
            FileSystemId::new("typed-error").expect("valid provider id"),
            request.path().clone(),
        );
        let writer = TypedErrorWriter {
            error_case: self.error_case,
            probe: Arc::clone(&self.probe),
            accepted_once: false,
        };
        Box::pin(async move { Ok(OpenedAsyncWriter::new(info, Box::new(writer))) })
    }
}

fn typed_error_file_system(error_case: WriteErrorCase) -> (AsyncFileSystem, Arc<Mutex<WriteProbe>>) {
    let probe = Arc::new(Mutex::new(WriteProbe {
        accepted: Vec::new(),
        commits: 0,
    }));
    let filesystem = AsyncFileSystem::from_spi(TypedErrorProvider {
        error_case,
        probe: Arc::clone(&probe),
    })
    .expect("provider is valid");
    (filesystem, probe)
}

#[test]
fn test_async_write_all_classifies_direct_typed_corruption_after_confirmed_prefix() {
    for (error_case, expected_kind, expected_progress) in [
        (
            WriteErrorCase::TypedCorruption(TransferProgress::Exact(0)),
            FsErrorKind::DataCorruption,
            TransferProgress::Exact(1),
        ),
        (
            WriteErrorCase::OrdinaryInvalidData,
            FsErrorKind::Io,
            TransferProgress::Exact(1),
        ),
        (
            WriteErrorCase::TypedCorruption(TransferProgress::Exact(1)),
            FsErrorKind::Io,
            TransferProgress::AtLeast(1),
        ),
        (
            WriteErrorCase::TypedCorruption(TransferProgress::AtLeast(0)),
            FsErrorKind::Io,
            TransferProgress::AtLeast(1),
        ),
    ] {
        let (filesystem, probe) = typed_error_file_system(error_case);
        let path = Path::parse("/target").expect("valid target");
        let mut operation = filesystem
            .begin_write_all(
                path.clone(),
                b"data".to_vec(),
                WriteOptions::default(),
            )
            .expect("preflight succeeds");
        let failure = ready(operation.execute()).expect_err("second provider poll fails");

        assert_eq!(expected_kind, failure.error().kind());
        assert_eq!(FsOperation::Write, failure.error().operation());
        assert_eq!(Some(&path), failure.error().path());
        assert_eq!(Some("typed-error"), failure.error().provider());
        assert_eq!(1, failure.written_bytes());
        assert_eq!(1, operation.written_bytes());
        assert!(operation.has_recovery());
        assert_eq!(WriteFailureState::Indeterminate, failure.state());
        assert_eq!(
            WriterState::Indeterminate,
            match operation.recovery().expect("provider writer remains owned") {
                AsyncWriterRecovery::Opened(writer) => writer.state(),
                AsyncWriterRecovery::Rejected(_) => panic!("fixture returns a validated writer"),
            }
        );
        assert_eq!(
            AsyncWriteAllOperationState::Failed(failure.state()),
            operation.state()
        );
        assert_eq!(b"d", probe.lock().expect("probe lock should succeed").accepted.as_slice());
        assert_eq!(0, probe.lock().expect("probe lock should succeed").commits);
        let transfer = failure
            .error()
            .source()
            .and_then(|source| source.downcast_ref::<TransferError>())
            .expect("transfer error remains in the source chain");
        assert_eq!(expected_progress, transfer.progress());
        assert!(transfer
            .raw_io_error()
            .and_then(io::Error::get_ref)
            .is_some_and(|source| source_contains_provider_marker(source)));
    }
}
