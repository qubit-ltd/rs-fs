// =============================================================================
//    Copyright (c) 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================
//! Recording-provider coverage for copy dispatch and fallback.

use std::error::Error as _;
use std::hint::black_box;
use std::io::Cursor;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize as StdAtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use qubit_fs::FileSystem;
use qubit_fs::FsError;
use qubit_fs::FsResult;
use qubit_fs::Path;
use qubit_fs::copy::CopyConflictPolicy;
use qubit_fs::copy::CopyExecutionRoute;
use qubit_fs::copy::CopyFailure;
use qubit_fs::copy::CopyFailureState;
use qubit_fs::copy::CopyMethod;
use qubit_fs::copy::CopyOptions;
use qubit_fs::copy::CopyOutcome;
use qubit_fs::copy::CopyStats;
use qubit_fs::copy::FallbackRejection;
use qubit_fs::copy::MetadataPreservePolicy;
use qubit_fs::copy::ServerSidePreference;
use qubit_fs::directory::CreateDirectoryOutcome;
use qubit_fs::directory::DeleteOutcome;
use qubit_fs::error::FsEffectState;
use qubit_fs::error::FsErrorKind;
use qubit_fs::error::FsOperation;
use qubit_fs::metadata::AchievedAtomicity;
use qubit_fs::metadata::AtomicityRequirement;
use qubit_fs::metadata::DurabilityRequirement;
use qubit_fs::metadata::FileKind;
use qubit_fs::metadata::FileMetadata;
use qubit_fs::metadata::FileSystemCapabilities;
use qubit_fs::metadata::FileSystemCapability;
use qubit_fs::metadata::FileSystemId;
use qubit_fs::metadata::FileSystemInfo;
use qubit_fs::metadata::FileSystemLimit;
use qubit_fs::metadata::FileSystemLimits;
use qubit_fs::metadata::OpenedFileInfo;
use qubit_fs::metadata::PublicationMethod;
use qubit_fs::metadata::ResourceVersion;
use qubit_fs::metadata::SymlinkPolicy;
use qubit_fs::metadata::WriteOutcome;
use qubit_fs::path::PathConstraints;
use qubit_fs::path::PathSemantics;
use qubit_fs::read::ReadOptions;
use qubit_fs::rename::RenameFailureState;
use qubit_fs::rename::RenameOutcome;
use qubit_fs::spi::CopyAttempt;
use qubit_fs::spi::CopyDeclineReason;
use qubit_fs::spi::CopyRequest;
use qubit_fs::spi::CreateDirectoryRequest;
use qubit_fs::spi::CreateTempDirectoryRequest;
use qubit_fs::spi::CreateTempFileRequest;
use qubit_fs::spi::DeleteDirectoryRequest;
use qubit_fs::spi::DeleteFileRequest;
use qubit_fs::spi::FileSystemSpi;
use qubit_fs::spi::FileWriterSpi;
use qubit_fs::spi::ListRequest;
use qubit_fs::spi::OpenReaderRequest;
use qubit_fs::spi::OpenWriterRequest;
use qubit_fs::spi::OpenedDirectoryStream;
use qubit_fs::spi::OpenedReader;
use qubit_fs::spi::OpenedTempDirectory;
use qubit_fs::spi::OpenedTempFile;
use qubit_fs::spi::OpenedWriter;
use qubit_fs::spi::ProviderOperation;
use qubit_fs::spi::ProviderOperations;
use qubit_fs::spi::ProviderProperties;
use qubit_fs::spi::RenameRequest;
use qubit_fs::spi::SpiCopyFailure;
use qubit_fs::spi::SpiRenameFailure;
use qubit_fs::spi::SpiWriteFailure;
use qubit_fs::spi::StatRequest;
use qubit_fs::spi::StatResponse;
use qubit_fs::write::WriteAbortOutcome;
use qubit_fs::write::WriteFailureState;
use qubit_fs::write::WriteOptions;
use qubit_fs::write::WriterRecovery;
use qubit_fs::write::WriterState;
use qubit_io::ByteInput;
use qubit_io::Input;
use qubit_io::Output;
use qubit_io::TransferError;
use qubit_io::TransferProgress;
use qubit_io::TransferResult as IoResult;

use crate::common::error_source::LoopSource;

/// Selects the provider's response to the copy fast path.
#[derive(Clone, Copy)]
enum CopyResponse {
    Completed,
    CompletedAtomicDowngrade,
    CompletedDurabilityDowngrade,
    CompletedServerSideRequiredButNative,
    CompletedServerSideWhenDisabled,
    CompletedMetadataDowngrade,
    CompletedInvalidSkippedStats,
    CompletedInvalidFailedStats,
    CompletedInvalidOverwrittenStats,
    CompletedInvalidFileStats,
    CompletedFileSkipped,
    CompletedFileSkippedAndCopied,
    CompletedFileSkippedNonAtomic,
    CompletedFileSkippedUnchanged,
    CompletedStreamedOutcome,
    Declined,
    DeclinedSkipAtomic,
    Failed,
    DeclinedFlushFailure,
    DeclinedWithoutRead,
    DeclinedWithoutWrite,
    DeclinedStatFailure,
    DeclinedUnsupportedSourceKind,
    DeclinedReaderFailure,
    DeclinedReadFailure,
    DeclinedReadInterruption(ReadInterruption),
    DeclinedWriterAlreadyExists,
    DeclinedWriterFailure,
    DeclinedWriterInvalidIdentity,
    DeclinedWriteFailure,
    DeclinedCommitFailure,
    DeclinedCommitRetryable,
    DeclinedCommitPublished,
    DeclinedCommitIndeterminate,
    DeclinedCommitAbortPublished,
    DeclinedCommitAbortIndeterminate,
    DeclinedCommitAbortNotPublished,
    DeclinedCommitAbortFailure,
    DeclinedCommitAbortIndeterminateFailure,
}

#[derive(Clone, Copy)]
enum ReadInterruption {
    Progress(TransferProgress),
    RecoveryRequired,
    NestedRecoveryRequired,
    Cyclic,
}
/// Records facade-to-provider calls and stream-fallback bytes.
struct RecordingSpi {
    response: CopyResponse,
    advertise_copy: bool,
    source_length: u64,
    source_kind: FileKind,
    maximum_read_range_bytes: Option<u64>,
    maximum_write_bytes: Option<u64>,
    calls: Arc<Mutex<Vec<&'static str>>>,
    bytes: Arc<Mutex<Vec<u8>>>,
    writer_options: Arc<Mutex<Vec<WriteOptions>>>,
    writer_durable: bool,
    source_cycle: Option<Arc<StdAtomicUsize>>,
    target_cycle: Option<Arc<StdAtomicUsize>>,
}

type RecordingHandles = (FileSystem, Arc<Mutex<Vec<&'static str>>>, Arc<Mutex<Vec<u8>>>);

/// Constructs a recording filesystem with a selected fast-path response.
fn recording_filesystem(response: CopyResponse) -> RecordingHandles {
    recording_filesystem_with_options(response, true, None)
}
/// Constructs a recording filesystem with no advertised copy capability.
fn recording_filesystem_without_copy(response: CopyResponse) -> RecordingHandles {
    recording_filesystem_with_options(response, false, None)
}
/// Constructs a recording filesystem with a finite write-session limit.
fn recording_filesystem_with_write_limit(response: CopyResponse, maximum_write_bytes: u64) -> RecordingHandles {
    recording_filesystem_with_options(response, true, Some(maximum_write_bytes))
}
/// Constructs a recording filesystem with a finite read-range limit.
fn recording_filesystem_with_range_limit(response: CopyResponse, maximum_read_range_bytes: u64) -> RecordingHandles {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let bytes = Arc::new(Mutex::new(Vec::new()));
    let filesystem = FileSystem::from_spi(RecordingSpi {
        response,
        advertise_copy: true,
        source_length: 5,
        source_kind: FileKind::File,
        maximum_read_range_bytes: Some(maximum_read_range_bytes),
        maximum_write_bytes: None,
        calls: Arc::clone(&calls),
        bytes: Arc::clone(&bytes),
        writer_options: Arc::new(Mutex::new(Vec::new())),
        writer_durable: false,
        source_cycle: None,
        target_cycle: None,
    })
    .expect("recording facade should construct");
    (filesystem, calls, bytes)
}

#[test]
fn test_recovery_accessors_are_executed_at_runtime() {
    let has_recovery: fn(&CopyFailure) -> bool = black_box(CopyFailure::has_recovery);
    let recovery: fn(&CopyFailure) -> Option<&WriterRecovery> = black_box(CopyFailure::recovery);
    let recovery_mut: for<'a> fn(&'a mut CopyFailure) -> Option<&'a mut WriterRecovery> =
        black_box(CopyFailure::recovery_mut);
    let take_recovery: fn(&mut CopyFailure) -> Option<WriterRecovery> = black_box(CopyFailure::take_recovery);
    let (filesystem, _, _) = recording_filesystem(CopyResponse::Failed);
    let mut failure = filesystem
        .copy(&path("/source"), &path("/target"), CopyOptions::default())
        .expect_err("the recording provider reports a failed copy");

    assert!(!has_recovery(&failure));
    assert!(recovery(&failure).is_none());
    assert!(recovery_mut(&mut failure).is_none());
    assert!(take_recovery(&mut failure).is_none());
}

/// Constructs a recording filesystem with explicit capability and limit flags.
fn recording_filesystem_with_options(
    response: CopyResponse,
    advertise_copy: bool,
    maximum_write_bytes: Option<u64>,
) -> RecordingHandles {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let bytes = Arc::new(Mutex::new(Vec::new()));
    let filesystem = FileSystem::from_spi(RecordingSpi {
        response,
        advertise_copy,
        source_length: 5,
        source_kind: FileKind::File,
        maximum_read_range_bytes: None,
        maximum_write_bytes,
        calls: Arc::clone(&calls),
        bytes: Arc::clone(&bytes),
        writer_options: Arc::new(Mutex::new(Vec::new())),
        writer_durable: false,
        source_cycle: None,
        target_cycle: None,
    })
    .expect("recording facade should construct");
    (filesystem, calls, bytes)
}
/// Constructs a recording filesystem whose metadata reports a selected source
/// length.
fn recording_filesystem_with_source_length(response: CopyResponse, source_length: u64) -> RecordingHandles {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let bytes = Arc::new(Mutex::new(Vec::new()));
    let filesystem = FileSystem::from_spi(RecordingSpi {
        response,
        advertise_copy: true,
        source_length,
        source_kind: FileKind::File,
        maximum_read_range_bytes: None,
        maximum_write_bytes: None,
        calls: Arc::clone(&calls),
        bytes: Arc::clone(&bytes),
        writer_options: Arc::new(Mutex::new(Vec::new())),
        writer_durable: false,
        source_cycle: None,
        target_cycle: None,
    })
    .expect("recording facade should construct");
    (filesystem, calls, bytes)
}
/// Constructs a recording filesystem whose source metadata has a selected kind.
fn recording_filesystem_with_source_kind(response: CopyResponse, source_kind: FileKind) -> RecordingHandles {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let bytes = Arc::new(Mutex::new(Vec::new()));
    let filesystem = FileSystem::from_spi(RecordingSpi {
        response,
        advertise_copy: true,
        source_length: 5,
        source_kind,
        maximum_read_range_bytes: None,
        maximum_write_bytes: None,
        calls: Arc::clone(&calls),
        bytes: Arc::clone(&bytes),
        writer_options: Arc::new(Mutex::new(Vec::new())),
        writer_durable: false,
        source_cycle: None,
        target_cycle: None,
    })
    .expect("recording facade should construct");
    (filesystem, calls, bytes)
}
/// Constructs a recording filesystem with observable fallback writer options
/// and a configurable durability result.
fn recording_filesystem_with_writer_durability(durable: bool) -> (FileSystem, Arc<Mutex<Vec<WriteOptions>>>) {
    let writer_options = Arc::new(Mutex::new(Vec::new()));
    let filesystem = FileSystem::from_spi(RecordingSpi {
        response: CopyResponse::Declined,
        advertise_copy: true,
        source_length: 5,
        source_kind: FileKind::File,
        maximum_read_range_bytes: None,
        maximum_write_bytes: None,
        calls: Arc::new(Mutex::new(Vec::new())),
        bytes: Arc::new(Mutex::new(Vec::new())),
        writer_options: Arc::clone(&writer_options),
        writer_durable: durable,
        source_cycle: None,
        target_cycle: None,
    })
    .expect("recording facade should construct");
    (filesystem, writer_options)
}

fn recording_filesystem_with_source_cycle(target_cycle: bool) -> (RecordingHandles, Arc<StdAtomicUsize>) {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let bytes = Arc::new(Mutex::new(Vec::new()));
    let source_calls = Arc::new(StdAtomicUsize::new(0));
    let response = if target_cycle {
        CopyResponse::Declined
    } else {
        CopyResponse::DeclinedReadInterruption(ReadInterruption::Cyclic)
    };
    let filesystem = FileSystem::from_spi(RecordingSpi {
        response,
        advertise_copy: true,
        source_length: 5,
        source_kind: FileKind::File,
        maximum_read_range_bytes: None,
        maximum_write_bytes: None,
        calls: Arc::clone(&calls),
        bytes: Arc::clone(&bytes),
        writer_options: Arc::new(Mutex::new(Vec::new())),
        writer_durable: false,
        source_cycle: (!target_cycle).then(|| Arc::clone(&source_calls)),
        target_cycle: target_cycle.then(|| Arc::clone(&source_calls)),
    })
    .expect("recording facade should construct");
    ((filesystem, calls, bytes), source_calls)
}
/// Builds properties sufficient for native copy, stream fallback, and rename
/// tests.
fn properties(
    response: &CopyResponse,
    advertise_copy: bool,
    maximum_read_range_bytes: Option<u64>,
    maximum_write_bytes: Option<u64>,
) -> ProviderProperties {
    let mut capabilities = FileSystemCapabilities::new()
        .with_guaranteed(FileSystemCapability::Rename)
        .with_guaranteed(FileSystemCapability::AtomicRename);
    if advertise_copy {
        capabilities = capabilities.with_guaranteed(FileSystemCapability::Copy);
    }
    if !matches!(response, CopyResponse::DeclinedWithoutRead) {
        capabilities = capabilities.with_guaranteed(FileSystemCapability::Read);
    }
    if !matches!(response, CopyResponse::DeclinedWithoutWrite) {
        capabilities = capabilities.with_guaranteed(FileSystemCapability::Write);
    }
    if matches!(
        response,
        CopyResponse::CompletedAtomicDowngrade
            | CopyResponse::CompletedFileSkippedNonAtomic
            | CopyResponse::DeclinedSkipAtomic
    ) {
        capabilities = capabilities.with_guaranteed(FileSystemCapability::AtomicFileCopy);
    }
    if matches!(response, CopyResponse::CompletedDurabilityDowngrade) {
        capabilities = capabilities.with_guaranteed(FileSystemCapability::DurableFileCopy);
    }
    if matches!(
        response,
        CopyResponse::CompletedServerSideRequiredButNative | CopyResponse::CompletedServerSideWhenDisabled
    ) {
        capabilities = capabilities.with_guaranteed(FileSystemCapability::ServerSideCopy);
    }
    let mut operations = ProviderOperations::new()
        .with(ProviderOperation::Stat)
        .with(ProviderOperation::OpenReader)
        .with(ProviderOperation::OpenWriter)
        .with(ProviderOperation::Rename);
    if advertise_copy {
        operations = operations.with(ProviderOperation::TryCopy);
    }
    ProviderProperties::new(
        FileSystemInfo::new(
            FileSystemId::new("recording").expect("id should be valid"),
            "recording",
            PathSemantics::Hierarchical,
        ),
        operations,
        capabilities,
        FileSystemLimits::unknown()
            .with_max_read_range_bytes(
                maximum_read_range_bytes.map_or(FileSystemLimit::Unknown, FileSystemLimit::Maximum),
            )
            .with_max_write_bytes(maximum_write_bytes.map_or(FileSystemLimit::Unknown, FileSystemLimit::Maximum)),
        PathConstraints::absolute(),
        SymlinkPolicy::Reject,
    )
    .expect("properties should be valid")
}
/// Returns a stable absolute test path.
fn path(value: &str) -> Path {
    Path::parse(value).expect("test path should parse")
}
/// Implements the provider contract while recording every potentially relevant
/// call.
impl FileSystemSpi for RecordingSpi {
    fn properties(&self) -> ProviderProperties {
        properties(
            &self.response,
            self.advertise_copy,
            self.maximum_read_range_bytes,
            self.maximum_write_bytes,
        )
    }
    fn stat(&self, request: StatRequest<'_>) -> FsResult<StatResponse> {
        self.calls.lock().expect("calls lock should succeed").push("stat");
        if matches!(self.response, CopyResponse::DeclinedStatFailure) {
            return Err(FsError::new(
                FsErrorKind::Io,
                FsOperation::Stat,
                "injected stat failure",
            ));
        }
        let mut metadata = FileMetadata::new(self.source_kind.clone());
        if matches!(self.response, CopyResponse::DeclinedUnsupportedSourceKind) {
            metadata = metadata.with_kind(FileKind::Directory);
        }
        metadata = metadata.with_len(Some(self.source_length));
        Ok(StatResponse::new(request.path().clone(), metadata))
    }
    fn list(&self, _: ListRequest<'_>) -> FsResult<OpenedDirectoryStream> {
        Err(unused())
    }
    fn open_reader(&self, request: OpenReaderRequest<'_>) -> FsResult<OpenedReader> {
        self.calls
            .lock()
            .expect("calls lock should succeed")
            .push("open_reader");
        if matches!(self.response, CopyResponse::DeclinedReaderFailure) {
            return Err(FsError::new(
                FsErrorKind::Io,
                FsOperation::OpenReader,
                "injected reader failure",
            ));
        }
        let reader: Box<dyn ByteInput + Send> = match self.response {
            CopyResponse::DeclinedReadFailure => Box::new(FailingReader),
            CopyResponse::DeclinedReadInterruption(interruption) => Box::new(InterruptedThenDataReader {
                calls: Arc::clone(&self.calls),
                interruption,
                interrupted: false,
                sent_data: false,
                source_cycle: self.source_cycle.as_ref().map(Arc::clone),
            }),
            _ => Box::new(Cursor::new(b"bytes".to_vec())),
        };
        Ok(OpenedReader::new(
            reader_info(request.path(), self.source_kind.clone()),
            reader,
        ))
    }
    fn open_writer(&self, request: OpenWriterRequest<'_>) -> FsResult<OpenedWriter> {
        self.calls
            .lock()
            .expect("calls lock should succeed")
            .push("open_writer");
        self.writer_options
            .lock()
            .expect("writer options lock should succeed")
            .push(request.options().options().clone());
        if matches!(self.response, CopyResponse::DeclinedWriterAlreadyExists) {
            return Err(FsError::new(
                FsErrorKind::AlreadyExists,
                FsOperation::OpenWriter,
                "injected existing target",
            )
            .with_effect_state(FsEffectState::Unchanged));
        }
        if matches!(self.response, CopyResponse::DeclinedWriterFailure) {
            return Err(
                FsError::new(FsErrorKind::Io, FsOperation::OpenWriter, "injected writer failure")
                    .with_effect_state(FsEffectState::Unchanged),
            );
        }
        let opened_path = if matches!(self.response, CopyResponse::DeclinedWriterInvalidIdentity) {
            path("/wrong")
        } else {
            request.path().clone()
        };
        Ok(OpenedWriter::new(
            info(&opened_path),
            Box::new(RecordingWriter {
                bytes: Arc::clone(&self.bytes),
                calls: Arc::clone(&self.calls),
                target_cycle: self.target_cycle.as_ref().map(Arc::clone),
                fail_flush: matches!(self.response, CopyResponse::DeclinedFlushFailure),
                fail_write: matches!(self.response, CopyResponse::DeclinedWriteFailure),
                commit_failure_state: match self.response {
                    CopyResponse::DeclinedCommitFailure => Some(WriteFailureState::NotPublished),
                    CopyResponse::DeclinedCommitRetryable => Some(WriteFailureState::RetryableNotPublished),
                    CopyResponse::DeclinedCommitPublished => Some(WriteFailureState::Published),
                    CopyResponse::DeclinedCommitIndeterminate => Some(WriteFailureState::Indeterminate),
                    CopyResponse::DeclinedCommitAbortPublished
                    | CopyResponse::DeclinedCommitAbortIndeterminate
                    | CopyResponse::DeclinedCommitAbortNotPublished => Some(WriteFailureState::RetryableNotPublished),
                    CopyResponse::DeclinedCommitAbortFailure
                    | CopyResponse::DeclinedCommitAbortIndeterminateFailure => Some(WriteFailureState::NotPublished),
                    _ => None,
                },
                commit_failure_error: if matches!(
                    self.response,
                    CopyResponse::DeclinedCommitAbortPublished
                        | CopyResponse::DeclinedCommitAbortIndeterminate
                        | CopyResponse::DeclinedCommitAbortNotPublished
                        | CopyResponse::DeclinedCommitAbortFailure
                        | CopyResponse::DeclinedCommitAbortIndeterminateFailure
                ) {
                    FsErrorKind::AlreadyExists
                } else {
                    FsErrorKind::Io
                },
                abort_outcome: match self.response {
                    CopyResponse::DeclinedCommitAbortPublished => WriteAbortOutcome::Published,
                    CopyResponse::DeclinedCommitAbortIndeterminate => WriteAbortOutcome::Indeterminate,
                    _ => WriteAbortOutcome::NotPublished,
                },
                abort_failure: matches!(
                    self.response,
                    CopyResponse::DeclinedCommitAbortFailure | CopyResponse::DeclinedCommitAbortIndeterminateFailure
                ),
                abort_effect_unknown: matches!(self.response, CopyResponse::DeclinedCommitAbortIndeterminateFailure),
                durable: self.writer_durable,
            }),
        ))
    }
    fn create_directory(&self, _: CreateDirectoryRequest<'_>) -> FsResult<CreateDirectoryOutcome> {
        Err(unused())
    }
    fn delete_file(&self, _: DeleteFileRequest<'_>) -> FsResult<DeleteOutcome> {
        Err(unused())
    }
    fn delete_directory(&self, _: DeleteDirectoryRequest<'_>) -> FsResult<DeleteOutcome> {
        Err(unused())
    }
    fn try_copy(&self, _: CopyRequest<'_>) -> Result<CopyAttempt, SpiCopyFailure> {
        self.calls.lock().expect("calls lock should succeed").push("try_copy");
        match self.response {
            CopyResponse::Completed => Ok(CopyAttempt::Completed(
                CopyOutcome::new(CopyStats::default(), CopyMethod::Native, AchievedAtomicity::Atomic)
                    .with_target_version(ResourceVersion::new("native-generation")),
            )),
            CopyResponse::CompletedAtomicDowngrade => Ok(CopyAttempt::Completed(CopyOutcome::new(
                CopyStats {
                    files: 1,
                    ..CopyStats::default()
                },
                CopyMethod::Native,
                AchievedAtomicity::NonAtomic,
            ))),
            CopyResponse::CompletedDurabilityDowngrade => Ok(CopyAttempt::Completed(CopyOutcome::new(
                CopyStats {
                    files: 1,
                    ..CopyStats::default()
                },
                CopyMethod::Native,
                AchievedAtomicity::Atomic,
            ))),
            CopyResponse::CompletedServerSideRequiredButNative | CopyResponse::CompletedMetadataDowngrade => {
                Ok(CopyAttempt::Completed(CopyOutcome::new(
                    CopyStats {
                        files: 1,
                        ..CopyStats::default()
                    },
                    CopyMethod::Native,
                    AchievedAtomicity::Atomic,
                )))
            }
            CopyResponse::CompletedServerSideWhenDisabled => Ok(CopyAttempt::Completed(CopyOutcome::new(
                CopyStats {
                    files: 1,
                    ..CopyStats::default()
                },
                CopyMethod::ServerSide,
                AchievedAtomicity::Atomic,
            ))),
            CopyResponse::CompletedInvalidSkippedStats => Ok(CopyAttempt::Completed(CopyOutcome::new(
                CopyStats {
                    skipped: 1,
                    bytes: 100,
                    ..CopyStats::default()
                },
                CopyMethod::Native,
                AchievedAtomicity::Atomic,
            ))),
            CopyResponse::CompletedInvalidFailedStats => Ok(CopyAttempt::Completed(CopyOutcome::new(
                CopyStats {
                    failed: 1,
                    ..CopyStats::default()
                },
                CopyMethod::Native,
                AchievedAtomicity::Atomic,
            ))),
            CopyResponse::CompletedInvalidOverwrittenStats => Ok(CopyAttempt::Completed(CopyOutcome::new(
                CopyStats {
                    overwritten: 1,
                    ..CopyStats::default()
                },
                CopyMethod::Native,
                AchievedAtomicity::Atomic,
            ))),
            CopyResponse::CompletedInvalidFileStats => Ok(CopyAttempt::Completed(CopyOutcome::new(
                CopyStats {
                    directories: 1,
                    ..CopyStats::default()
                },
                CopyMethod::Native,
                AchievedAtomicity::Atomic,
            ))),
            CopyResponse::CompletedFileSkipped => Ok(CopyAttempt::Completed(CopyOutcome::new(
                CopyStats {
                    skipped: 1,
                    ..CopyStats::default()
                },
                CopyMethod::Native,
                AchievedAtomicity::Atomic,
            ))),
            CopyResponse::CompletedFileSkippedAndCopied => Ok(CopyAttempt::Completed(CopyOutcome::new(
                CopyStats {
                    files: 1,
                    skipped: 1,
                    ..CopyStats::default()
                },
                CopyMethod::Native,
                AchievedAtomicity::Atomic,
            ))),
            CopyResponse::CompletedFileSkippedNonAtomic => Ok(CopyAttempt::Completed(CopyOutcome::new(
                CopyStats {
                    skipped: 1,
                    ..CopyStats::default()
                },
                CopyMethod::Native,
                AchievedAtomicity::NonAtomic,
            ))),
            CopyResponse::CompletedFileSkippedUnchanged => Ok(CopyAttempt::Completed(
                CopyOutcome::new(
                    CopyStats {
                        skipped: 1,
                        ..CopyStats::default()
                    },
                    CopyMethod::Native,
                    AchievedAtomicity::NonAtomic,
                )
                .with_unchanged(true),
            )),
            CopyResponse::CompletedStreamedOutcome => Ok(CopyAttempt::Completed(CopyOutcome::new(
                CopyStats::default(),
                CopyMethod::Streamed,
                AchievedAtomicity::Atomic,
            ))),
            CopyResponse::Declined
            | CopyResponse::DeclinedSkipAtomic
            | CopyResponse::DeclinedFlushFailure
            | CopyResponse::DeclinedWithoutRead
            | CopyResponse::DeclinedWithoutWrite
            | CopyResponse::DeclinedStatFailure
            | CopyResponse::DeclinedUnsupportedSourceKind
            | CopyResponse::DeclinedReaderFailure
            | CopyResponse::DeclinedReadFailure
            | CopyResponse::DeclinedReadInterruption(_)
            | CopyResponse::DeclinedWriterAlreadyExists
            | CopyResponse::DeclinedWriterFailure
            | CopyResponse::DeclinedWriterInvalidIdentity
            | CopyResponse::DeclinedWriteFailure
            | CopyResponse::DeclinedCommitFailure
            | CopyResponse::DeclinedCommitRetryable
            | CopyResponse::DeclinedCommitPublished
            | CopyResponse::DeclinedCommitIndeterminate
            | CopyResponse::DeclinedCommitAbortPublished
            | CopyResponse::DeclinedCommitAbortIndeterminate
            | CopyResponse::DeclinedCommitAbortNotPublished
            | CopyResponse::DeclinedCommitAbortFailure
            | CopyResponse::DeclinedCommitAbortIndeterminateFailure => {
                Ok(CopyAttempt::Declined(CopyDeclineReason::NotApplicable))
            }
            CopyResponse::Failed => Err(SpiCopyFailure::new(
                FsError::new(FsErrorKind::Io, FsOperation::BeginCopy, "injected"),
                CopyFailureState::Indeterminate,
                CopyStats::default(),
            )),
        }
    }
    fn rename(&self, _: RenameRequest<'_>) -> Result<RenameOutcome, SpiRenameFailure> {
        Err(SpiRenameFailure::new(unused(), RenameFailureState::Unchanged))
    }
    fn create_temp_file(&self, _: CreateTempFileRequest) -> FsResult<OpenedTempFile> {
        Err(unused())
    }
    fn create_temp_directory(&self, _: CreateTempDirectoryRequest) -> FsResult<OpenedTempDirectory> {
        Err(unused())
    }
}
/// Returns a provider identity bound to `path`.
fn info(path: &Path) -> OpenedFileInfo {
    OpenedFileInfo::new(
        FileSystemId::new("recording").expect("id should be valid"),
        path.clone(),
    )
    .with_metadata(FileMetadata::new(FileKind::File).with_len(Some(5)))
}
/// Returns opened source metadata with the selected resource kind.
fn reader_info(path: &Path, kind: FileKind) -> OpenedFileInfo {
    info(path).with_metadata(FileMetadata::new(kind).with_len(Some(5)))
}
/// Returns an unused-operation provider error.
fn unused() -> FsError {
    FsError::new(FsErrorKind::UnsupportedOperation, FsOperation::Other, "unused")
}
/// Captures fallback bytes through the writer SPI.
struct RecordingWriter {
    bytes: Arc<Mutex<Vec<u8>>>,
    calls: Arc<Mutex<Vec<&'static str>>>,
    target_cycle: Option<Arc<StdAtomicUsize>>,
    fail_flush: bool,
    fail_write: bool,
    commit_failure_state: Option<WriteFailureState>,
    commit_failure_error: FsErrorKind,
    abort_outcome: WriteAbortOutcome,
    abort_failure: bool,
    abort_effect_unknown: bool,
    durable: bool,
}

/// Reports a deterministic failure from the fallback reader after its writer
/// has been opened.
struct FailingReader;

/// Reports one unsafe interruption, then exposes two bytes if retried.
struct InterruptedThenDataReader {
    calls: Arc<Mutex<Vec<&'static str>>>,
    interruption: ReadInterruption,
    interrupted: bool,
    sent_data: bool,
    source_cycle: Option<Arc<StdAtomicUsize>>,
}

impl Input for FailingReader {
    type Item = u8;

    unsafe fn read_unchecked(&mut self, _: &mut [u8], _: usize, _: usize) -> IoResult<usize> {
        Err(TransferError::from_io(
            std::io::Error::other("injected read failure"),
            TransferProgress::Exact(0),
        ))
    }
}

impl Input for InterruptedThenDataReader {
    type Item = u8;

    unsafe fn read_unchecked(&mut self, output: &mut [u8], index: usize, count: usize) -> IoResult<usize> {
        self.calls.lock().expect("calls lock should succeed").push("read");
        if !self.interrupted {
            self.interrupted = true;
            let error = match self.interruption {
                ReadInterruption::Progress(progress) => {
                    return Err(TransferError::from_io(
                        std::io::Error::from(std::io::ErrorKind::Interrupted),
                        progress,
                    ));
                }
                ReadInterruption::Cyclic => TransferError::from_io(
                    std::io::Error::new(
                        std::io::ErrorKind::Interrupted,
                        LoopSource::new(
                            Arc::clone(self.source_cycle.as_ref().expect("cycle counter is configured")),
                            256,
                        ),
                    ),
                    TransferProgress::Exact(0),
                ),
                ReadInterruption::RecoveryRequired | ReadInterruption::NestedRecoveryRequired => {
                    let cause = TransferError::from_io(
                        std::io::Error::from(std::io::ErrorKind::Interrupted),
                        TransferProgress::Exact(0),
                    );
                    let recovery = TransferError::recovery_required(Arc::new(cause));
                    if matches!(self.interruption, ReadInterruption::NestedRecoveryRequired) {
                        TransferError::from_io(
                            std::io::Error::new(std::io::ErrorKind::Interrupted, recovery),
                            TransferProgress::Exact(0),
                        )
                    } else {
                        recovery
                    }
                }
            };
            return Err(error);
        }
        if self.sent_data {
            return Ok(0);
        }
        self.sent_data = true;
        let written = count.min(2);
        output[index..index + written].copy_from_slice(&b"ab"[..written]);
        Ok(written)
    }
}
/// Implements byte output for the recording writer.
impl Output for RecordingWriter {
    type Item = u8;
    unsafe fn write_unchecked(&mut self, buffer: &[u8], _: usize, count: usize) -> IoResult<usize> {
        if let Some(source_calls) = &self.target_cycle {
            self.calls.lock().expect("calls lock should succeed").push("write");
            return Err(TransferError::from_io(
                std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    LoopSource::new(Arc::clone(source_calls), 256),
                ),
                TransferProgress::Exact(0),
            ));
        }
        if self.fail_write {
            return Err(TransferError::from_io(
                std::io::Error::other("injected write failure"),
                TransferProgress::Exact(0),
            ));
        }
        self.bytes
            .lock()
            .expect("bytes lock should succeed")
            .extend_from_slice(&buffer[..count]);
        Ok(count)
    }
    fn flush(&mut self) -> IoResult<()> {
        if self.fail_flush {
            Err(TransferError::flush(
                std::io::Error::other("injected flush failure"),
                TransferProgress::Exact(0),
            ))
        } else {
            Ok(())
        }
    }
}
/// Publishes recording-writer data without additional effects.
impl FileWriterSpi for RecordingWriter {
    fn commit(&mut self) -> Result<WriteOutcome, SpiWriteFailure> {
        if self.target_cycle.is_some() {
            self.calls.lock().expect("calls lock should succeed").push("commit");
        }
        if let Some(state) = self.commit_failure_state {
            let error = if self.commit_failure_error == FsErrorKind::AlreadyExists {
                FsError::with_source(
                    self.commit_failure_error,
                    FsOperation::CommitWriter,
                    "injected commit failure",
                    std::io::Error::from(std::io::ErrorKind::AlreadyExists),
                )
            } else {
                FsError::new(
                    self.commit_failure_error,
                    FsOperation::CommitWriter,
                    "injected commit failure",
                )
            };
            return Err(SpiWriteFailure::new(error, state));
        }
        Ok(WriteOutcome::new(AchievedAtomicity::NonAtomic, PublicationMethod::StreamCopy).with_durable(self.durable))
    }
    fn abort(&mut self) -> FsResult<WriteAbortOutcome> {
        if self.abort_failure {
            let error = FsError::new(
                FsErrorKind::PermissionDenied,
                FsOperation::AbortWriter,
                "injected abort failure",
            );
            return Err(if self.abort_effect_unknown {
                error.with_effect_state(FsEffectState::Indeterminate)
            } else {
                error
            });
        }
        Ok(self.abort_outcome)
    }
}

#[test]
fn test_assess_copy_provider_then_stream_has_no_io() {
    let (filesystem, calls, _) = recording_filesystem(CopyResponse::Declined);
    let assessment = filesystem
        .assess_copy(&path("/source"), &path("/target"), &CopyOptions::default())
        .expect("copy assessment should succeed");
    assert_eq!(assessment.route(), CopyExecutionRoute::ProviderThenStream);
    assert_eq!(assessment.fallback_rejection(), None);
    assert!(calls.lock().expect("calls lock should succeed").is_empty());
}

#[test]
fn test_assess_copy_stream_only_has_no_io() {
    let (filesystem, calls, _) = recording_filesystem_without_copy(CopyResponse::Declined);
    let assessment = filesystem
        .assess_copy(&path("/source"), &path("/target"), &CopyOptions::default())
        .expect("copy assessment should succeed");
    assert_eq!(assessment.route(), CopyExecutionRoute::StreamOnly);
    assert_eq!(assessment.fallback_rejection(), None);
    assert!(calls.lock().expect("calls lock should succeed").is_empty());
}

#[test]
fn test_assess_copy_tree_is_provider_only() {
    let (filesystem, calls, _) = recording_filesystem(CopyResponse::Declined);
    let assessment = filesystem
        .assess_copy(&path("/source"), &path("/target"), &CopyOptions::tree())
        .expect("provider copy should satisfy tree mode");
    assert_eq!(assessment.route(), CopyExecutionRoute::ProviderOnly);
    assert_eq!(assessment.fallback_rejection(), Some(FallbackRejection::TreeMode));
    assert!(calls.lock().expect("calls lock should succeed").is_empty());
}

#[test]
fn test_assess_copy_rejects_same_path_without_io() {
    let (filesystem, calls, _) = recording_filesystem(CopyResponse::Declined);
    let error = filesystem
        .assess_copy(&path("/same"), &path("/same"), &CopyOptions::default())
        .expect_err("same source and target must be rejected");
    assert_eq!(error.kind(), FsErrorKind::InvalidOptions);
    assert!(calls.lock().expect("calls lock should succeed").is_empty());
}

#[test]
fn test_copy_stream_fallback_propagates_preferred_durability_and_reports_result() {
    for writer_durable in [true, false] {
        let (filesystem, writer_options) = recording_filesystem_with_writer_durability(writer_durable);
        let options = CopyOptions::default().with_durability(DurabilityRequirement::Preferred);
        let outcome = filesystem
            .copy(&path("/source"), &path("/target"), options)
            .expect("stream fallback should succeed");
        let options = writer_options.lock().expect("writer options lock should succeed");
        assert_eq!(DurabilityRequirement::Preferred, options[0].durability());
        assert_eq!(writer_durable, outcome.durable());
        assert!(outcome.used_fallback());
    }
}

/// Requires the facade-owned copy template method instead of a provider-only
/// primitive.
#[test]
fn test_copy_completed_does_not_open_fallback_handles() {
    let (filesystem, calls, _) = recording_filesystem(CopyResponse::Completed);
    let outcome = filesystem
        .copy(&path("/source"), &path("/target"), CopyOptions::default())
        .expect("native copy should succeed");
    assert_eq!(CopyMethod::Native, outcome.method());
    assert_eq!(
        Some(&ResourceVersion::new("native-generation")),
        outcome.target_version()
    );
    assert_eq!(
        ["try_copy"],
        calls.lock().expect("calls lock should succeed").as_slice()
    );
}

#[test]
fn test_copy_native_path_does_not_apply_fallback_mode_restrictions() {
    let (filesystem, calls, _) = recording_filesystem(CopyResponse::Completed);
    let outcome = filesystem
        .copy(&path("/source"), &path("/target"), CopyOptions::tree())
        .expect("native copy owns tree semantics");
    assert_eq!(CopyMethod::Native, outcome.method());
    assert_eq!(
        ["try_copy"],
        calls.lock().expect("calls lock should succeed").as_slice()
    );
}

#[test]
fn test_copy_declined_rejects_tree_and_symlink_overrides_before_stream_io() {
    for options in [
        CopyOptions::tree(),
        CopyOptions::default().with_symlink_policy(SymlinkPolicy::FollowWithinFileSystem),
    ] {
        let (filesystem, calls, _) = recording_filesystem(CopyResponse::Declined);
        let failure = filesystem
            .copy(&path("/source"), &path("/target"), options)
            .expect_err("declined copy must reject unsupported fallback semantics");
        assert_eq!(FsErrorKind::RequirementNotMet, failure.error().kind());
        assert_eq!(
            ["try_copy"],
            calls.lock().expect("calls lock should succeed").as_slice()
        );
    }
}
/// Verifies that a provider decline alone reaches the explicit stream fallback.
#[test]
fn test_copy_declined_uses_allowlisted_stream_fallback() {
    let (filesystem, calls, bytes) = recording_filesystem(CopyResponse::Declined);
    let outcome = filesystem
        .copy(&path("/source"), &path("/target"), CopyOptions::default())
        .expect("safe fallback should succeed");
    assert_eq!(CopyMethod::Streamed, outcome.method());
    assert!(outcome.used_fallback());
    assert_eq!(None, outcome.target_version());
    assert_eq!(b"bytes", bytes.lock().expect("bytes lock should succeed").as_slice());
    assert_eq!(
        ["try_copy", "stat", "open_reader", "open_writer"],
        calls.lock().expect("calls lock should succeed").as_slice()
    );
}

#[test]
fn test_copy_stream_fallback_enforces_byte_and_entry_budgets() {
    let (filesystem, _, bytes) = recording_filesystem(CopyResponse::Declined);
    let failure = filesystem
        .copy(
            &path("/source"),
            &path("/target"),
            CopyOptions::default().with_max_bytes(Some(4)),
        )
        .expect_err("five source bytes must exceed a four-byte budget");
    assert_eq!(FsErrorKind::ResourceLimitExceeded, failure.error().kind());
    assert_eq!(CopyFailureState::Unchanged, failure.state());
    assert!(bytes.lock().expect("bytes lock should succeed").is_empty());
    assert!(failure.error().to_string().contains("copy byte limit was exceeded"));
    assert_eq!(Some(&path("/source")), failure.error().path());

    let (filesystem, _, bytes) = recording_filesystem(CopyResponse::Declined);
    let outcome = filesystem
        .copy(
            &path("/source"),
            &path("/target"),
            CopyOptions::default().with_max_bytes(Some(5)),
        )
        .expect("a five-byte budget must accept the complete five-byte copy");
    assert_eq!(5, outcome.stats().bytes);
    assert_eq!(b"bytes", bytes.lock().expect("bytes lock should succeed").as_slice());

    let (filesystem, calls, _) = recording_filesystem(CopyResponse::Declined);
    let failure = filesystem
        .copy(
            &path("/source"),
            &path("/target"),
            CopyOptions::default().with_max_entries(Some(0)),
        )
        .expect_err("a file copy must consume one entry");
    assert_eq!(FsErrorKind::ResourceLimitExceeded, failure.error().kind());
    assert!(calls.lock().expect("calls lock should succeed").is_empty());

    let (filesystem, calls, _) = recording_filesystem(CopyResponse::Declined);
    let failure = filesystem
        .copy(
            &path("/source"),
            &path("/target"),
            CopyOptions::default().with_deadline(Some(Duration::ZERO)),
        )
        .expect_err("a zero deadline must expire before provider I/O");
    assert_eq!(FsErrorKind::ResourceLimitExceeded, failure.error().kind());
    assert!(calls.lock().expect("calls lock should succeed").is_empty());
}

/// Keeps a large metadata length in the u64 domain until provider validation.
#[test]
fn test_stream_fallback_does_not_narrow_metadata_length_to_usize() {
    let (filesystem, _, bytes) = recording_filesystem_with_source_length(CopyResponse::Declined, u64::MAX);
    let outcome = filesystem
        .copy(&path("/source"), &path("/target"), CopyOptions::default())
        .expect("an unbounded write limit must accept the u64 metadata length");

    assert_eq!(CopyMethod::Streamed, outcome.method());
    assert_eq!(5, outcome.stats().bytes);
    assert_eq!(b"bytes", bytes.lock().expect("bytes lock should succeed").as_slice());
}
#[test]
fn test_copy_stream_fallback_ignores_range_read_limit() {
    let (filesystem, calls, bytes) = recording_filesystem_with_range_limit(CopyResponse::Declined, 4);
    let outcome = filesystem
        .copy(&path("/source"), &path("/target"), CopyOptions::default())
        .expect("sequential fallback should not use the range-read limit");
    assert_eq!(CopyMethod::Streamed, outcome.method());
    assert_eq!(5, outcome.stats().bytes);
    assert_eq!(b"bytes", bytes.lock().expect("bytes lock should succeed").as_slice());
    assert_eq!(
        ["try_copy", "stat", "open_reader", "open_writer"],
        calls.lock().expect("calls lock should succeed").as_slice()
    );
}

/// Uses the facade stream fallback when the provider does not advertise copy.
#[test]
fn test_copy_fallback_does_not_require_copy_capability() {
    let (filesystem, calls, _) = recording_filesystem_without_copy(CopyResponse::Declined);
    let outcome = filesystem
        .copy(&path("/source"), &path("/target"), CopyOptions::default())
        .expect("read and write capabilities should enable fallback");

    assert!(outcome.used_fallback());
    assert_eq!(
        ["stat", "open_reader", "open_writer"],
        calls.lock().expect("calls lock should succeed").as_slice()
    );
}

#[test]
fn test_copy_stream_fallback_reports_source_resource_kind() {
    for (source_kind, expected_files, expected_objects) in [(FileKind::File, 1, 0), (FileKind::Object, 0, 1)] {
        let (filesystem, _, _) = recording_filesystem_with_source_kind(CopyResponse::Declined, source_kind);
        let outcome = filesystem
            .copy(&path("/source"), &path("/target"), CopyOptions::default())
            .expect("supported source kinds should complete the stream fallback");

        assert_eq!(expected_files, outcome.stats().files);
        assert_eq!(expected_objects, outcome.stats().objects);
        assert_eq!(5, outcome.stats().bytes);
    }
}

#[test]
fn test_sync_copy_commit_skip_preserves_abort_publication_state_without_deadline() {
    for (response, expected_state) in [
        (CopyResponse::DeclinedCommitAbortPublished, CopyFailureState::Published),
        (
            CopyResponse::DeclinedCommitAbortIndeterminate,
            CopyFailureState::Indeterminate,
        ),
    ] {
        let (filesystem, _, _) = recording_filesystem(response);
        let failure = filesystem
            .copy(
                &path("/source"),
                &path("/target"),
                CopyOptions::default().with_conflict(CopyConflictPolicy::Skip),
            )
            .expect_err("abort publication facts must not be reported as a successful skip");

        assert_eq!(FsErrorKind::AlreadyExists, failure.error().kind());
        assert_eq!(expected_state, failure.state());
        let source = failure.error().source().expect("commit source should be preserved");
        assert_eq!(
            std::io::ErrorKind::AlreadyExists,
            source
                .downcast_ref::<std::io::Error>()
                .expect("I/O commit source")
                .kind()
        );
        assert_eq!(
            CopyStats {
                bytes: 5,
                failed: 1,
                ..CopyStats::default()
            },
            *failure.partial_stats()
        );
        assert!(!failure.has_recovery());
    }
}

#[test]
fn test_sync_copy_abort_failure_keeps_commit_error_and_writer_recovery() {
    for (response, expected_state, expected_writer_state) in [
        (
            CopyResponse::DeclinedCommitAbortFailure,
            CopyFailureState::Unchanged,
            WriterState::NotPublished,
        ),
        (
            CopyResponse::DeclinedCommitAbortIndeterminateFailure,
            CopyFailureState::Indeterminate,
            WriterState::Indeterminate,
        ),
    ] {
        let (filesystem, _, _) = recording_filesystem(response);
        let failure = filesystem
            .copy(
                &path("/source"),
                &path("/target"),
                CopyOptions::default().with_conflict(CopyConflictPolicy::Skip),
            )
            .expect_err("abort failure must retain the original commit conflict");

        assert_eq!(FsErrorKind::AlreadyExists, failure.error().kind());
        assert_eq!(expected_state, failure.state());
        assert_eq!(0, failure.partial_stats().skipped);
        assert_eq!(1, failure.partial_stats().failed);
        let primary_source = failure.error().source().expect("commit source should be preserved");
        assert_eq!(
            std::io::ErrorKind::AlreadyExists,
            primary_source.downcast_ref::<std::io::Error>().unwrap().kind()
        );
        let cleanup_error = failure
            .error()
            .cleanup_error()
            .expect("abort failure should be accessible");
        assert_eq!(FsErrorKind::PermissionDenied, cleanup_error.kind());
        assert_eq!(FsOperation::AbortWriter, cleanup_error.operation());
        assert_eq!(Some(&path("/target")), cleanup_error.path());
        assert_eq!(Some("recording"), cleanup_error.provider());
        match failure.recovery().expect("failed abort retains the writer") {
            WriterRecovery::Opened(writer) => assert_eq!(expected_writer_state, writer.state()),
            WriterRecovery::Rejected(_) => panic!("writer was validated before commit"),
        }
        let (error, state, stats, writer) = failure.into_parts();
        assert_eq!(FsErrorKind::AlreadyExists, error.kind());
        assert_eq!(expected_state, state);
        assert_eq!(5, stats.bytes);
        assert!(writer.is_some(), "into_parts must preserve the recovery writer");
        assert!(
            error.source().is_some(),
            "into_parts must preserve the primary source chain"
        );
        assert!(
            error.cleanup_error().is_some(),
            "into_parts must preserve cleanup details"
        );
    }
}

/// Verifies a preferred server-side attempt may use the safe stream fallback.
#[test]
fn test_copy_declined_with_preferred_server_side_uses_stream_fallback() {
    let (filesystem, _, bytes) = recording_filesystem(CopyResponse::Declined);
    let outcome = filesystem
        .copy(
            &path("/source"),
            &path("/target"),
            CopyOptions::default().with_server_side(ServerSidePreference::Prefer),
        )
        .expect("preferred server-side copy may fall back");

    assert_eq!(CopyMethod::Streamed, outcome.method());
    assert!(outcome.used_fallback());
    assert_eq!(b"bytes", bytes.lock().expect("bytes lock should succeed").as_slice());
}

/// Rejects copy options the synchronous stream fallback cannot faithfully
/// implement, without opening source or destination handles.
#[test]
fn test_copy_declined_rejects_incompatible_fallback_options() {
    let options = [
        CopyOptions::default().with_continue_on_error(true),
        CopyOptions::default().with_preserve_metadata(MetadataPreservePolicy::Portable),
        CopyOptions::default().with_create_parent(true),
        CopyOptions::default().with_conflict(CopyConflictPolicy::Overwrite),
    ];
    for options in options {
        let (filesystem, calls, _) = recording_filesystem(CopyResponse::Declined);
        let failure = filesystem
            .copy(&path("/source"), &path("/target"), options)
            .expect_err("declined copy must reject an incompatible fallback option");
        assert_eq!(CopyFailureState::Unchanged, failure.state());
        assert_eq!(FsErrorKind::RequirementNotMet, failure.error().kind());
        assert_eq!(
            ["try_copy"],
            calls.lock().expect("calls lock should succeed").as_slice()
        );
    }
}

/// Covers fallback failures before either stream is opened, preserving their
/// unchanged recovery state and provider context.
#[test]
fn test_copy_declined_propagates_pre_stream_failures() {
    for response in [
        CopyResponse::DeclinedWithoutRead,
        CopyResponse::DeclinedWithoutWrite,
        CopyResponse::DeclinedStatFailure,
        CopyResponse::DeclinedUnsupportedSourceKind,
    ] {
        let (filesystem, _, _) = recording_filesystem(response);
        let failure = filesystem
            .copy(&path("/source"), &path("/target"), CopyOptions::default())
            .expect_err("pre-stream fallback failure should be reported");
        assert_eq!(CopyFailureState::Unchanged, failure.state());
        assert_eq!(Some("recording"), failure.error().provider());
    }
}

/// Covers reader and writer failures that occur while preparing or transferring
/// a declined copy fallback.
#[test]
fn test_copy_declined_preserves_stream_and_writer_recovery_states() {
    let (reader_filesystem, _, _) = recording_filesystem(CopyResponse::DeclinedReaderFailure);
    let reader = reader_filesystem
        .copy(&path("/source"), &path("/target"), CopyOptions::default())
        .expect_err("reader-open failure should stop before publication");
    assert_eq!(CopyFailureState::Unchanged, reader.state());

    let (filesystem, _, _) = recording_filesystem(CopyResponse::DeclinedWriterAlreadyExists);
    let skipped = filesystem
        .copy(
            &path("/source"),
            &path("/target"),
            CopyOptions::default().with_conflict(CopyConflictPolicy::Skip),
        )
        .expect("an existing target should be skipped when explicitly allowed");
    assert_eq!(
        CopyStats {
            skipped: 1,
            ..CopyStats::default()
        },
        *skipped.stats()
    );
    assert!(skipped.unchanged());
    assert_eq!(None, skipped.target_version());

    let (filesystem, _, _) = recording_filesystem(CopyResponse::DeclinedCommitAbortNotPublished);
    let skipped = filesystem
        .copy(
            &path("/source"),
            &path("/target"),
            CopyOptions::default().with_conflict(CopyConflictPolicy::Skip),
        )
        .expect("confirmed abort without publication should skip the target");
    assert_eq!(
        CopyStats {
            skipped: 1,
            ..CopyStats::default()
        },
        *skipped.stats()
    );
    assert!(skipped.unchanged());
    assert_eq!(None, skipped.target_version());

    for (response, expected, writer_state) in [
        (
            CopyResponse::DeclinedReadFailure,
            CopyFailureState::Indeterminate,
            WriterState::Open,
        ),
        (
            CopyResponse::DeclinedWriteFailure,
            CopyFailureState::Indeterminate,
            WriterState::Indeterminate,
        ),
        (
            CopyResponse::DeclinedFlushFailure,
            CopyFailureState::Indeterminate,
            WriterState::Indeterminate,
        ),
        (
            CopyResponse::DeclinedCommitFailure,
            CopyFailureState::Unchanged,
            WriterState::NotPublished,
        ),
        (
            CopyResponse::DeclinedCommitRetryable,
            CopyFailureState::Unchanged,
            WriterState::Open,
        ),
        (
            CopyResponse::DeclinedCommitPublished,
            CopyFailureState::Published,
            WriterState::Published,
        ),
        (
            CopyResponse::DeclinedCommitIndeterminate,
            CopyFailureState::Indeterminate,
            WriterState::Indeterminate,
        ),
    ] {
        let (filesystem, _, _) = recording_filesystem(response);
        let failure = filesystem
            .copy(&path("/source"), &path("/target"), CopyOptions::default())
            .expect_err("fallback writer failure should preserve recovery");
        assert_eq!(expected, failure.state());
        let (_, _, _, writer) = failure.into_parts();
        assert_eq!(
            writer_state,
            match writer.expect("post-open fallback failure retains its writer") {
                WriterRecovery::Opened(writer) => writer.state(),
                WriterRecovery::Rejected(_) => panic!("validated writer required"),
            }
        );
    }

    for (response, expected) in [
        (CopyResponse::DeclinedWriterFailure, CopyFailureState::Unchanged),
        (
            CopyResponse::DeclinedWriterInvalidIdentity,
            CopyFailureState::Indeterminate,
        ),
    ] {
        let (filesystem, _, _) = recording_filesystem(response);
        let failure = filesystem
            .copy(&path("/source"), &path("/target"), CopyOptions::default())
            .expect_err("fallback writer failure should preserve recovery");
        assert_eq!(expected, failure.state());
        if expected == CopyFailureState::Indeterminate {
            assert!(matches!(failure.recovery(), Some(WriterRecovery::Rejected(_))));
        } else {
            assert!(!failure.has_recovery());
        }
    }
}

#[test]
fn test_copy_does_not_replay_source_interruptions_with_progress_or_recovery() {
    for interruption in [
        ReadInterruption::Progress(TransferProgress::Exact(1)),
        ReadInterruption::Progress(TransferProgress::AtLeast(0)),
        ReadInterruption::RecoveryRequired,
        ReadInterruption::NestedRecoveryRequired,
    ] {
        let (filesystem, calls, bytes) = recording_filesystem(CopyResponse::DeclinedReadInterruption(interruption));
        let failure = filesystem
            .copy(&path("/source"), &path("/target"), CopyOptions::file())
            .expect_err("source interruption with progress or recovery must stop copy");
        assert_eq!(CopyFailureState::Indeterminate, failure.state());
        assert_eq!(FsErrorKind::Interrupted, failure.error().kind());
        assert_eq!(Some(&path("/source")), failure.error().path());
        assert_eq!(Some("recording"), failure.error().provider());
        assert_eq!(
            ["try_copy", "stat", "open_reader", "open_writer", "read"],
            calls.lock().expect("calls lock should succeed").as_slice()
        );
        assert!(bytes.lock().expect("bytes lock should succeed").is_empty());
        assert!(matches!(
            failure.recovery(),
            Some(WriterRecovery::Opened(writer)) if writer.state() == WriterState::Open
        ));
        let transfer = failure
            .error()
            .source()
            .and_then(|source| source.downcast_ref::<TransferError>())
            .expect("original transfer error must remain in the filesystem error chain");
        match interruption {
            ReadInterruption::Progress(progress) => assert_eq!(progress, transfer.progress()),
            ReadInterruption::RecoveryRequired => assert!(transfer.recovery_cause().is_some()),
            ReadInterruption::NestedRecoveryRequired => assert!(
                transfer
                    .raw_io_error()
                    .and_then(std::io::Error::get_ref)
                    .and_then(|source| source.downcast_ref::<TransferError>())
                    .is_some_and(|nested| matches!(nested, TransferError::RecoveryRequired { .. }))
            ),
            ReadInterruption::Cyclic => panic!("cyclic source fixture has a dedicated bounded-traversal test"),
        }
    }
}

#[test]
fn test_stream_copy_cycle_sources_stop_at_both_stream_boundaries() {
    let ((filesystem, calls, bytes), source_calls) = recording_filesystem_with_source_cycle(false);
    let failure = filesystem
        .copy(&path("/source"), &path("/target"), CopyOptions::file())
        .expect_err("a cyclic source error cannot prove replay safety");
    assert_eq!(CopyFailureState::Indeterminate, failure.state());
    assert_eq!(FsErrorKind::Interrupted, failure.error().kind());
    assert_eq!(
        1,
        calls
            .lock()
            .expect("calls lock should succeed")
            .iter()
            .filter(|&&call| call == "read")
            .count()
    );
    assert!(bytes.lock().expect("bytes lock should succeed").is_empty());
    assert!(
        failure
            .error()
            .source()
            .is_some_and(|source| source.is::<TransferError>())
    );
    let inspected = source_calls.load(Ordering::SeqCst);
    assert!(
        inspected > 0 && inspected <= 256,
        "source calls stay within fixture guardrail"
    );

    let ((filesystem, calls, bytes), target_calls) = recording_filesystem_with_source_cycle(true);
    let failure = filesystem
        .copy(&path("/source"), &path("/target"), CopyOptions::file())
        .expect_err("a cyclic target error cannot prove replay safety");
    assert_eq!(CopyFailureState::Indeterminate, failure.state());
    assert!(bytes.lock().expect("bytes lock should succeed").is_empty());
    let calls = calls.lock().expect("calls lock should succeed");
    assert_eq!(1, calls.iter().filter(|&&call| call == "write").count());
    assert!(!calls.contains(&"commit"));
    assert!(
        failure
            .error()
            .source()
            .is_some_and(|source| source.is::<TransferError>())
    );
    let inspected = target_calls.load(Ordering::SeqCst);
    assert!(
        inspected > 0 && inspected <= 256,
        "source calls stay within fixture guardrail"
    );
}

#[test]
fn test_copy_stream_fallback_reports_each_sync_io_stage_state() {
    for (response, expected, writer_state) in [
        (
            CopyResponse::DeclinedReadFailure,
            CopyFailureState::Indeterminate,
            WriterState::Open,
        ),
        (
            CopyResponse::DeclinedWriteFailure,
            CopyFailureState::Indeterminate,
            WriterState::Indeterminate,
        ),
        (
            CopyResponse::DeclinedFlushFailure,
            CopyFailureState::Indeterminate,
            WriterState::Indeterminate,
        ),
        (
            CopyResponse::DeclinedCommitFailure,
            CopyFailureState::Unchanged,
            WriterState::NotPublished,
        ),
    ] {
        let expect_failed_stat = matches!(
            response,
            CopyResponse::DeclinedReadFailure
                | CopyResponse::DeclinedWriteFailure
                | CopyResponse::DeclinedFlushFailure
                | CopyResponse::DeclinedCommitFailure
        );
        let (filesystem, _, _) = recording_filesystem(response);
        let failure = filesystem
            .copy(&path("/source"), &path("/target"), CopyOptions::default())
            .expect_err("injected fallback stage should fail");
        assert_eq!(expected, failure.state());
        if expect_failed_stat {
            assert_eq!(1, failure.partial_stats().failed);
        }
        assert_eq!(
            writer_state,
            failure
                .recovery()
                .map(|recovery| match recovery {
                    WriterRecovery::Opened(writer) => writer,
                    WriterRecovery::Rejected(_) => panic!("fixture must return a validated writer"),
                })
                .expect("opened writer is retained")
                .state()
        );
    }
}

/// Maps fallback reader I/O failures through the public whole-file convenience
/// operation without exposing the provider's raw error.
#[test]
fn test_read_all_contextualizes_reader_failure() {
    let (filesystem, _, _) = recording_filesystem(CopyResponse::DeclinedReadFailure);
    let source = path("/source");
    let error = filesystem
        .read_all(&source, ReadOptions::default(), 16)
        .expect_err("reader failure should be contextualized");
    assert_eq!(FsErrorKind::Io, error.kind());
    assert_eq!(FsOperation::Read, error.operation());
    assert_eq!(Some(&source), error.path());
}

/// Includes provider context when the synchronous read-all byte cap is hit.
#[test]
fn test_read_all_limit_error_includes_provider_context() {
    let (filesystem, _, _) = recording_filesystem(CopyResponse::Declined);
    let error = filesystem
        .read_all(&path("/source"), ReadOptions::default(), 2)
        .expect_err("read-all limit should reject oversized content");

    assert_eq!(FsErrorKind::ResourceLimitExceeded, error.kind());
    assert_eq!(Some("recording"), error.provider());
    assert!(std::error::Error::source(&error).is_some());
}

/// Retains the public write-all failure type when the writer cannot be opened.
#[test]
fn test_write_all_wraps_writer_open_failure() {
    let (filesystem, _, _) = recording_filesystem(CopyResponse::DeclinedWriterFailure);
    let target = path("/target");
    let failure = filesystem
        .write_all(&target, b"bytes", WriteOptions::default())
        .expect_err("writer-open failure should use the write-all failure type");
    assert_eq!(FsErrorKind::Io, failure.error().kind());
    assert!(
        failure
            .recovery()
            .map(|recovery| match recovery {
                WriterRecovery::Opened(writer) => writer,
                WriterRecovery::Rejected(_) => panic!("fixture must return a validated writer"),
            })
            .is_none()
    );
}

/// Includes provider context when the synchronous write-all limit is hit.
#[test]
fn test_write_all_limit_error_includes_provider_context() {
    let (filesystem, _, _) = recording_filesystem_with_write_limit(CopyResponse::Declined, 1);
    let failure = filesystem
        .write_all(&path("/target"), b"bytes", WriteOptions::default())
        .expect_err("write-all limit should reject oversized content");

    assert_eq!(FsErrorKind::ResourceLimitExceeded, failure.error().kind());
    assert_eq!(Some("recording"), failure.error().provider());
}
/// Verifies that a typed provider failure terminates without a fallback retry.
#[test]
fn test_copy_spi_failure_never_retries() {
    let (filesystem, calls, _) = recording_filesystem(CopyResponse::Failed);
    let failure = filesystem
        .copy(&path("/source"), &path("/target"), CopyOptions::default())
        .expect_err("native failure should terminate");
    assert_eq!(CopyFailureState::Indeterminate, failure.state());
    assert_eq!(Some(&path("/source")), failure.error().path());
    assert_eq!(Some(&path("/target")), failure.error().target());
    assert_eq!(Some("recording"), failure.error().provider());
    assert_eq!(
        ["try_copy"],
        calls.lock().expect("calls lock should succeed").as_slice()
    );
}

/// Verifies unmet required semantics fail before any provider operation.
#[test]
fn test_copy_required_atomicity_preflight_has_zero_spi_calls() {
    let (filesystem, calls, _) = recording_filesystem(CopyResponse::Completed);
    let failure = filesystem
        .copy(
            &path("/source"),
            &path("/target"),
            CopyOptions::default().with_atomicity(AtomicityRequirement::Required),
        )
        .expect_err("missing atomic guarantee must fail locally");
    assert_eq!(CopyFailureState::Unchanged, failure.state());
    assert_eq!(
        Some(FileSystemCapability::AtomicFileCopy),
        failure.error().required_capability()
    );
    assert!(calls.lock().expect("calls lock should succeed").is_empty());
}

/// Verifies required durability also rejects before any provider call.
#[test]
fn test_copy_required_durability_preflight_has_zero_spi_calls() {
    let (filesystem, calls, _) = recording_filesystem(CopyResponse::Completed);
    let failure = filesystem
        .copy(
            &path("/source"),
            &path("/target"),
            CopyOptions::default().with_durability(DurabilityRequirement::Required),
        )
        .expect_err("missing durability guarantee must fail locally");
    assert_eq!(CopyFailureState::Unchanged, failure.state());
    assert_eq!(
        Some(FileSystemCapability::DurableFileCopy),
        failure.error().required_capability()
    );
    assert!(calls.lock().expect("calls lock should succeed").is_empty());
}

/// Verifies a completed non-atomic result cannot satisfy an atomic requirement.
#[test]
fn test_copy_completed_atomicity_downgrade_is_contract_failure() {
    let (filesystem, calls, _) = recording_filesystem(CopyResponse::CompletedAtomicDowngrade);
    let failure = filesystem
        .copy(
            &path("/source"),
            &path("/target"),
            CopyOptions::default().with_atomicity(AtomicityRequirement::Required),
        )
        .expect_err("downgrade must fail");
    assert_eq!(CopyFailureState::Published, failure.state());
    assert_eq!(FsErrorKind::ProviderContractViolation, failure.error().kind());
    assert_eq!(
        ["try_copy"],
        calls.lock().expect("calls lock should succeed").as_slice()
    );
}

/// Verifies declared durability cannot mask a completed non-durable provider
/// outcome.
#[test]
fn test_copy_completed_durability_downgrade_is_contract_failure() {
    let (filesystem, calls, _) = recording_filesystem(CopyResponse::CompletedDurabilityDowngrade);
    let failure = filesystem
        .copy(
            &path("/source"),
            &path("/target"),
            CopyOptions::default().with_durability(DurabilityRequirement::Required),
        )
        .expect_err("durability downgrade must fail");
    assert_eq!(CopyFailureState::Published, failure.state());
    assert_eq!(FsErrorKind::ProviderContractViolation, failure.error().kind());
    assert_eq!(
        ["try_copy"],
        calls.lock().expect("calls lock should succeed").as_slice()
    );
}

/// Verifies a completed result cannot claim to satisfy required server-side
/// copy when its reported method is not server-side.
#[test]
fn test_copy_completed_non_server_side_method_violates_required_server_side() {
    let (filesystem, calls, _) = recording_filesystem(CopyResponse::CompletedServerSideRequiredButNative);
    let failure = filesystem
        .copy(
            &path("/source"),
            &path("/target"),
            CopyOptions::default().with_server_side(ServerSidePreference::Require),
        )
        .expect_err("native result cannot satisfy required server-side copy");
    assert_eq!(CopyFailureState::Published, failure.state());
    assert_eq!(FsErrorKind::ProviderContractViolation, failure.error().kind());
    assert_eq!(
        ["try_copy"],
        calls.lock().expect("calls lock should succeed").as_slice()
    );
}

/// Verifies a provider cannot ignore an explicit request to avoid server-side
/// copy while still reporting a server-side completed outcome.
#[test]
fn test_copy_completed_server_side_method_violates_disabled_preference() {
    let (filesystem, calls, _) = recording_filesystem(CopyResponse::CompletedServerSideWhenDisabled);
    let failure = filesystem
        .copy(
            &path("/source"),
            &path("/target"),
            CopyOptions::default().with_server_side(ServerSidePreference::Disable),
        )
        .expect_err("server-side outcome must honor the disabled preference");
    assert_eq!(CopyFailureState::Published, failure.state());
    assert_eq!(FsErrorKind::ProviderContractViolation, failure.error().kind());
    assert_eq!(
        ["try_copy"],
        calls.lock().expect("calls lock should succeed").as_slice()
    );
}

/// Verifies a provider-completed result reports the requested metadata
/// preservation fact rather than silently returning its default none value.
#[test]
fn test_copy_completed_missing_metadata_preservation_is_contract_failure() {
    let (filesystem, calls, _) = recording_filesystem(CopyResponse::CompletedMetadataDowngrade);
    let failure = filesystem
        .copy(
            &path("/source"),
            &path("/target"),
            CopyOptions::default().with_preserve_metadata(MetadataPreservePolicy::Portable),
        )
        .expect_err("missing metadata preservation must be rejected");
    assert_eq!(CopyFailureState::Published, failure.state());
    assert_eq!(FsErrorKind::ProviderContractViolation, failure.error().kind());
    assert_eq!(
        ["try_copy"],
        calls.lock().expect("calls lock should succeed").as_slice()
    );
}

/// Verifies a successful copy cannot report skipped entries under a
/// fail-on-conflict request.
#[test]
fn test_copy_completed_skipped_stats_violate_fail_conflict_policy() {
    let (filesystem, _, _) = recording_filesystem(CopyResponse::CompletedInvalidSkippedStats);
    let failure = filesystem
        .copy(&path("/source"), &path("/target"), CopyOptions::default())
        .expect_err("skipped stats must match the conflict policy");
    assert_eq!(CopyFailureState::Indeterminate, failure.state());
    assert_eq!(FsErrorKind::ProviderContractViolation, failure.error().kind());
}

/// Verifies a native provider result cannot report failed entries unless the
/// caller explicitly accepted continued errors.
#[test]
fn test_copy_completed_failed_stats_violate_stop_on_error_policy() {
    let (filesystem, _, _) = recording_filesystem(CopyResponse::CompletedInvalidFailedStats);
    let failure = filesystem
        .copy(&path("/source"), &path("/target"), CopyOptions::default())
        .expect_err("failed stats must match the continue-on-error policy");
    assert_eq!(CopyFailureState::Indeterminate, failure.state());
    assert_eq!(FsErrorKind::ProviderContractViolation, failure.error().kind());
}

/// Verifies a native provider result cannot report overwritten entries unless
/// the request selected overwrite conflict handling.
#[test]
fn test_copy_completed_overwritten_stats_violate_fail_conflict_policy() {
    let (filesystem, _, _) = recording_filesystem(CopyResponse::CompletedInvalidOverwrittenStats);
    let failure = filesystem
        .copy(&path("/source"), &path("/target"), CopyOptions::default())
        .expect_err("overwritten stats must match the conflict policy");
    assert_eq!(CopyFailureState::Indeterminate, failure.state());
    assert_eq!(FsErrorKind::ProviderContractViolation, failure.error().kind());
}

/// Verifies file-mode completion reports exactly one non-tree resource.
#[test]
fn test_copy_file_mode_rejects_tree_stats() {
    let (filesystem, _, _) = recording_filesystem(CopyResponse::CompletedInvalidFileStats);
    let failure = filesystem
        .copy(&path("/source"), &path("/target"), CopyOptions::file())
        .expect_err("file mode must reject tree-shaped completion stats");
    assert_eq!(CopyFailureState::Indeterminate, failure.state());
    assert_eq!(FsErrorKind::ProviderContractViolation, failure.error().kind());
}

/// Verifies file-mode completion may report a single skipped source.
#[test]
fn test_copy_file_mode_allows_one_skipped_entry() {
    let (filesystem, _, _) = recording_filesystem(CopyResponse::CompletedFileSkipped);
    let outcome = filesystem
        .copy(
            &path("/source"),
            &path("/target"),
            CopyOptions::file().with_conflict(CopyConflictPolicy::Skip),
        )
        .expect("file mode should allow a skipped source");
    assert_eq!(1, outcome.stats().skipped);
    assert_eq!(0, outcome.stats().files);
}

#[test]
fn test_copy_file_mode_skip_cannot_report_both_copy_and_skip() {
    let (filesystem, _, _) = recording_filesystem(CopyResponse::CompletedFileSkippedAndCopied);
    let failure = filesystem
        .copy(
            &path("/source"),
            &path("/target"),
            CopyOptions::file().with_conflict(CopyConflictPolicy::Skip),
        )
        .expect_err("a single source cannot be both copied and skipped");
    assert_eq!(CopyFailureState::Indeterminate, failure.state());
    assert_eq!(FsErrorKind::ProviderContractViolation, failure.error().kind());
}

#[test]
fn test_copy_file_atomicity_violation_preserves_completed_file_fact() {
    let (filesystem, _, _) = recording_filesystem(CopyResponse::CompletedAtomicDowngrade);
    let failure = filesystem
        .copy(
            &path("/source"),
            &path("/target"),
            CopyOptions::default().with_atomicity(AtomicityRequirement::Required),
        )
        .expect_err("non-atomic copy must violate the requested guarantee");
    assert_eq!(CopyFailureState::Published, failure.state());
    assert_eq!(FsErrorKind::ProviderContractViolation, failure.error().kind());
}

#[test]
fn test_copy_file_skip_without_unchanged_evidence_is_indeterminate() {
    let (filesystem, _, _) = recording_filesystem(CopyResponse::CompletedFileSkippedNonAtomic);
    let failure = filesystem
        .copy(
            &path("/source"),
            &path("/target"),
            CopyOptions::default()
                .with_conflict(CopyConflictPolicy::Skip)
                .with_atomicity(AtomicityRequirement::Required),
        )
        .expect_err("non-atomic skip must violate the requested guarantee");
    assert_eq!(CopyFailureState::Indeterminate, failure.state());
    assert_eq!(FsErrorKind::ProviderContractViolation, failure.error().kind());
}

#[test]
fn test_copy_file_confirmed_full_skip_satisfies_required_atomicity() {
    let (filesystem, _, _) = recording_filesystem(CopyResponse::CompletedFileSkippedUnchanged);
    let outcome = filesystem
        .copy(
            &path("/source"),
            &path("/target"),
            CopyOptions::file()
                .with_conflict(CopyConflictPolicy::Skip)
                .with_atomicity(AtomicityRequirement::Required)
                .with_durability(DurabilityRequirement::Required)
                .with_preserve_metadata(MetadataPreservePolicy::Portable),
        )
        .expect("confirmed unchanged skip requires no publication guarantee");
    assert_eq!(1, outcome.stats().skipped);
    assert!(outcome.unchanged());
    assert_eq!(AchievedAtomicity::NonAtomic, outcome.atomicity());
    assert!(!outcome.durable());
    assert_eq!(MetadataPreservePolicy::None, outcome.metadata());
}

/// Verifies only the facade may return a streamed fallback outcome; providers
/// must not present it as a native fast-path completion.
#[test]
fn test_copy_completed_streamed_outcome_violates_native_contract() {
    let (filesystem, _, _) = recording_filesystem(CopyResponse::CompletedStreamedOutcome);
    let failure = filesystem
        .copy(&path("/source"), &path("/target"), CopyOptions::default())
        .expect_err("providers must not return facade fallback outcomes");
    assert_eq!(CopyFailureState::Indeterminate, failure.state());
    assert_eq!(FsErrorKind::ProviderContractViolation, failure.error().kind());
}

/// Verifies a declined atomic skip request opens neither fallback stream
/// handle.
#[test]
fn test_copy_declined_skip_required_atomicity_rejects_without_opening_handles() {
    let (filesystem, calls, _) = recording_filesystem(CopyResponse::DeclinedSkipAtomic);
    let failure = filesystem
        .copy(
            &path("/source"),
            &path("/target"),
            CopyOptions::default()
                .with_conflict(CopyConflictPolicy::Skip)
                .with_atomicity(AtomicityRequirement::Required),
        )
        .expect_err("skip cannot satisfy atomic publication");
    assert_eq!(CopyFailureState::Unchanged, failure.state());
    assert_eq!(
        ["try_copy"],
        calls.lock().expect("calls lock should succeed").as_slice()
    );
}

/// Verifies post-writer fallback failure retains recovery and transfer facts.
#[test]
fn test_copy_fallback_flush_failure_is_indeterminate_with_stats_and_writer() {
    let (filesystem, _, _) = recording_filesystem(CopyResponse::DeclinedFlushFailure);
    let mut failure = filesystem
        .copy(&path("/source"), &path("/target"), CopyOptions::default())
        .expect_err("flush failure should be recoverable");
    assert_eq!(CopyFailureState::Indeterminate, failure.state());
    assert_eq!(5, failure.partial_stats().bytes);
    assert!(failure.has_recovery());
    assert!(!format!("{failure}").is_empty());
    assert!(format!("{failure:?}").contains("CopyFailure"));
    assert_eq!(
        format!("{}", failure.error()),
        format!(
            "{}",
            std::error::Error::source(&failure).expect("failure should expose its source")
        )
    );
    assert_eq!(
        WriterState::Indeterminate,
        failure
            .recovery()
            .map(|recovery| match recovery {
                WriterRecovery::Opened(writer) => writer,
                WriterRecovery::Rejected(_) => panic!("fixture must return a validated writer"),
            })
            .expect("post-open fallback failure retains its writer")
            .state()
    );
    assert_eq!(
        WriterState::Indeterminate,
        failure
            .recovery_mut()
            .map(|recovery| match recovery {
                WriterRecovery::Opened(writer) => writer,
                WriterRecovery::Rejected(_) => panic!("fixture must return a validated writer"),
            })
            .expect("fallback writer should still be recoverable")
            .state()
    );
    assert_eq!(
        WriterState::Indeterminate,
        failure
            .take_recovery()
            .map(|recovery| match recovery {
                WriterRecovery::Opened(writer) => writer,
                WriterRecovery::Rejected(_) => panic!("fixture must return a validated writer"),
            })
            .expect("take_writer should move the recovery writer")
            .state()
    );
    assert!(!failure.has_recovery());

    let (error, state, stats, writer) = failure.into_parts();
    assert_eq!(FsErrorKind::Io, error.kind());
    assert_eq!(CopyFailureState::Indeterminate, state);
    assert_eq!(5, stats.bytes);
    assert!(writer.is_none());
}
