// =============================================================================
//    Copyright (c) 2025 - 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================

mod common;
#[cfg(feature = "async")]
pub(crate) use common::internal::async_recording_spi;
#[cfg(feature = "async")]
pub(crate) use common::poll_support;
mod copy;
mod directory;
mod error;
mod handle_support;
mod internal;
mod metadata;
mod options;
mod path;
mod reader;
mod rename;
mod spi;
mod temp;
mod uri;
mod write;
mod writer;

#[test]
fn test_fs_error_cleanup_failure_stays_out_of_primary_source_chain() {
    use std::error::Error as _;

    use qubit_fs::error::FsError;
    use qubit_fs::error::FsErrorKind;
    use qubit_fs::error::FsOperation;

    let error = FsError::with_source(
        FsErrorKind::AlreadyExists,
        FsOperation::CommitWriter,
        "commit conflict",
        std::io::Error::from(std::io::ErrorKind::AlreadyExists),
    )
    .with_cleanup_error(FsError::new(
        FsErrorKind::PermissionDenied,
        FsOperation::AbortWriter,
        "abort denied",
    ));
    let source = error.source().expect("the primary commit cause is preserved");

    assert_eq!(
        std::io::ErrorKind::AlreadyExists,
        source.downcast_ref::<std::io::Error>().unwrap().kind()
    );
    assert_eq!(
        FsErrorKind::PermissionDenied,
        error.cleanup_error().expect("cleanup error is accessible").kind()
    );
}

#[test]
#[cfg(feature = "async")]
fn test_poll_support_completes_ready_future() {
    assert_eq!(42, poll_support::ready(async { 42 }));
}

#[cfg(feature = "async")]
#[test]
fn test_async_copy_skip_results_preserve_publication_snapshots() {
    use qubit_fs::Path;
    use qubit_fs::copy::AsyncCopyOperationState;
    use qubit_fs::copy::CopyConflictPolicy;
    use qubit_fs::copy::CopyFailureState;
    use qubit_fs::copy::CopyOptions;
    use qubit_fs::copy::CopyStats;
    use qubit_fs::error::FsErrorKind;
    use qubit_fs::metadata::AchievedAtomicity;
    use qubit_fs::write::WriteAbortOutcome;
    use qubit_fs::write::WriteFailureState;

    use crate::async_recording_spi::AsyncRecordingConfig;
    use crate::async_recording_spi::async_recording_file_system;

    let skipped_stats = CopyStats {
        skipped: 1,
        ..CopyStats::default()
    };
    let configs = [
        AsyncRecordingConfig {
            decline_copy: true,
            writer_open_error: Some(FsErrorKind::AlreadyExists),
            writer_open_effect: Some(qubit_fs::error::FsEffectState::Unchanged),
            ..AsyncRecordingConfig::default()
        },
        AsyncRecordingConfig {
            decline_copy: true,
            writer_commit_failure: Some(WriteFailureState::NotPublished),
            writer_commit_error: Some(FsErrorKind::AlreadyExists),
            writer_abort_outcome: Some(WriteAbortOutcome::NotPublished),
            ..AsyncRecordingConfig::default()
        },
    ];

    for config in configs {
        let (filesystem, probe) = async_recording_file_system(config);
        let mut operation = filesystem
            .begin_copy(
                Path::parse("/source").expect("source path should parse"),
                Path::parse("/target").expect("target path should parse"),
                CopyOptions::default().with_conflict(CopyConflictPolicy::Skip),
            )
            .expect("copy preflight should succeed");
        let outcome = poll_support::ready(operation.execute()).expect("confirmed conflict should skip");
        assert_eq!(skipped_stats, *outcome.stats());
        assert!(outcome.unchanged());
        assert_eq!(AsyncCopyOperationState::Completed, operation.state());

        let calls = probe.calls();
        let commits = probe.writer_commits();
        let aborts = probe.writer_aborts();
        let repeated = poll_support::ready(operation.execute()).expect_err("completed operation cannot execute again");
        assert_eq!(FsErrorKind::InvalidState, repeated.error().kind());
        assert_eq!(CopyFailureState::Unchanged, repeated.state());
        assert_eq!(skipped_stats, *repeated.partial_stats());
        assert_eq!(calls, probe.calls());
        assert_eq!(commits, probe.writer_commits());
        assert_eq!(aborts, probe.writer_aborts());
    }

    let (filesystem, probe) = async_recording_file_system(AsyncRecordingConfig {
        completed_copy: Some(AchievedAtomicity::Atomic),
        native_copy_stats: Some(skipped_stats),
        ..AsyncRecordingConfig::default()
    });
    let mut operation = filesystem
        .begin_copy(
            Path::parse("/source").expect("source path should parse"),
            Path::parse("/target").expect("target path should parse"),
            CopyOptions::default().with_conflict(CopyConflictPolicy::Skip),
        )
        .expect("copy preflight should succeed");
    let outcome = poll_support::ready(operation.execute()).expect("native skip should complete");
    assert_eq!(skipped_stats, *outcome.stats());
    assert!(!outcome.unchanged());
    let calls = probe.calls();
    let repeated = poll_support::ready(operation.execute()).expect_err("completed operation cannot execute again");
    assert_eq!(FsErrorKind::InvalidState, repeated.error().kind());
    assert_eq!(CopyFailureState::Indeterminate, repeated.state());
    assert_eq!(skipped_stats, *repeated.partial_stats());
    assert_eq!(calls, probe.calls());
}
