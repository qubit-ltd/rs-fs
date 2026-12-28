// =============================================================================
//    Copyright (c) 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================
//! Regression coverage for write interruption retry boundaries.

use std::error::Error;
use std::io;
use std::io::Cursor;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize as StdAtomicUsize;
use std::sync::atomic::Ordering;

use qubit_atomic::atomic::primitive::AtomicUsize;
use qubit_fs::FileSystem;
use qubit_fs::FsError;
use qubit_fs::FsResult;
use qubit_fs::Path;
use qubit_fs::copy::CopyFailureState;
use qubit_fs::copy::CopyOptions;
use qubit_fs::error::FsEffectState;
use qubit_fs::error::FsErrorKind;
use qubit_fs::error::FsOperation;
use qubit_fs::metadata::AchievedAtomicity;
use qubit_fs::metadata::FileKind;
use qubit_fs::metadata::FileMetadata;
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
use qubit_fs::spi::FileSystemSpi;
use qubit_fs::spi::FileWriterSpi;
use qubit_fs::spi::OpenReaderRequest;
use qubit_fs::spi::OpenWriterRequest;
use qubit_fs::spi::OpenedReader;
use qubit_fs::spi::OpenedWriter;
use qubit_fs::spi::ProviderOperation;
use qubit_fs::spi::ProviderOperations;
use qubit_fs::spi::ProviderProperties;
use qubit_fs::spi::SpiWriteFailure;
use qubit_fs::spi::StatRequest;
use qubit_fs::spi::StatResponse;
use qubit_fs::write::WriteAbortOutcome;
use qubit_fs::write::WriteFailureState;
use qubit_fs::write::WriteOptions;
use qubit_fs::write::WriterRecovery;
use qubit_fs::write::WriterState;
use qubit_io::Output;
use qubit_io::TransferError;
use qubit_io::TransferProgress;
use qubit_io::TransferResult;

mod common;
use common::error_source::LoopSource;

const ID: &str = "writer-interruption";

struct Provider(
    Arc<AtomicUsize>,
    Arc<AtomicUsize>,
    FsErrorKind,
    FsEffectState,
    bool,
    bool,
    TransferProgress,
    bool,
    Option<Arc<StdAtomicUsize>>,
    Option<Arc<AccountingFixture>>,
);
struct Writer(
    Arc<AtomicUsize>,
    Arc<AtomicUsize>,
    FsErrorKind,
    FsEffectState,
    bool,
    bool,
    TransferProgress,
    bool,
    Option<Arc<StdAtomicUsize>>,
    Option<Arc<AccountingFixture>>,
);

struct AccountingFixture {
    calls: StdAtomicUsize,
    accepted: Mutex<Vec<u8>>,
    progress: TransferProgress,
    mirrored_progress: Option<TransferProgress>,
    primary_kind: io::ErrorKind,
    mirrored_kind: io::ErrorKind,
    outer_kind: Option<io::ErrorKind>,
    short_before_failure: bool,
    accepted_on_failure: usize,
    flushes: StdAtomicUsize,
}

fn properties() -> ProviderProperties {
    ProviderProperties::new(
        FileSystemInfo::new(
            FileSystemId::new(ID).unwrap(),
            "writer interruption",
            PathSemantics::Hierarchical,
        ),
        ProviderOperations::new()
            .with(ProviderOperation::Stat)
            .with(ProviderOperation::OpenWriter)
            .with(ProviderOperation::OpenReader),
        FileSystemCapabilities::new()
            .with_guaranteed(FileSystemCapability::Write)
            .with_guaranteed(FileSystemCapability::Read),
        FileSystemLimits::unknown(),
        PathConstraints::absolute(),
        SymlinkPolicy::Reject,
    )
    .unwrap()
}

impl FileSystemSpi for Provider {
    fn properties(&self) -> ProviderProperties {
        properties()
    }
    fn stat(&self, request: StatRequest<'_>) -> FsResult<StatResponse> {
        if request.path().as_str() == "/target" {
            return Err(FsError::new(FsErrorKind::NotFound, FsOperation::Stat, "missing target")
                .with_effect_state(FsEffectState::Unchanged));
        }
        let length = if request.path().as_str() == "/source" { 2 } else { 7 };
        Ok(StatResponse::new(
            request.path().clone(),
            FileMetadata::new(FileKind::File).with_len(Some(length)),
        ))
    }
    fn open_reader(&self, request: OpenReaderRequest<'_>) -> FsResult<OpenedReader> {
        let contents = if request.path().as_str() == "/source" {
            b"xy".to_vec()
        } else {
            b"payload".to_vec()
        };
        let info = OpenedFileInfo::new(FileSystemId::new(ID)?, request.path().clone())
            .with_metadata(FileMetadata::new(FileKind::File).with_len(Some(contents.len() as u64)));
        Ok(OpenedReader::new(info, Box::new(Cursor::new(contents))))
    }
    fn open_writer(&self, request: OpenWriterRequest<'_>) -> FsResult<OpenedWriter> {
        let info = OpenedFileInfo::new(FileSystemId::new(ID)?, request.path().clone());
        Ok(OpenedWriter::new(
            info,
            Box::new(Writer(
                Arc::clone(&self.0),
                Arc::clone(&self.1),
                self.2,
                self.3,
                self.4,
                self.5,
                self.6,
                self.7,
                self.8.as_ref().map(Arc::clone),
                self.9.as_ref().map(Arc::clone),
            )),
        ))
    }
}

impl Output for Writer {
    type Item = u8;
    unsafe fn write_unchecked(&mut self, input: &[u8], index: usize, count: usize) -> TransferResult<usize> {
        if let Some(fixture) = &self.9 {
            let call = fixture.calls.fetch_add(1, Ordering::SeqCst);
            let accepted = if fixture.short_before_failure && call > 0 {
                fixture.accepted_on_failure.min(count)
            } else if fixture.short_before_failure {
                1.min(count)
            } else {
                fixture.accepted_on_failure.min(count)
            };
            fixture
                .accepted
                .lock()
                .unwrap()
                .extend_from_slice(&input[index..index + accepted]);
            if fixture.short_before_failure && call == 0 {
                return Ok(accepted);
            }
            let cause = io::Error::from(fixture.primary_kind);
            let error = TransferError::from_io(cause, fixture.progress);
            let error = if let Some(mirrored) = fixture.mirrored_progress {
                let branch = TransferError::from_io(io::Error::from(fixture.mirrored_kind), mirrored);
                TransferError::mirror(Some(error), Some(branch), fixture.progress, mirrored).unwrap()
            } else {
                error
            };
            return Err(match fixture.outer_kind {
                Some(kind) => TransferError::from_io(io::Error::new(kind, error), fixture.progress),
                None => error,
            });
        }
        if self.0.seq_cst().fetch_add(1) == 0 {
            if let Some(source_calls) = &self.8 {
                let cause = FsError::with_source(
                    FsErrorKind::Interrupted,
                    FsOperation::Write,
                    "cyclic interruption fixture",
                    LoopSource::new(Arc::clone(source_calls), 256),
                )
                .with_effect_state(FsEffectState::Unchanged)
                .into_io_error();
                return Err(TransferError::from_io(cause, TransferProgress::Exact(0)));
            }
            if self.7 {
                let cause =
                    TransferError::from_io(io::Error::from(io::ErrorKind::Interrupted), TransferProgress::Exact(0));
                let recovery = TransferError::recovery_required(Arc::new(cause));
                return Err(TransferError::from_io(
                    io::Error::new(io::ErrorKind::Interrupted, recovery),
                    self.6,
                ));
            }
            if self.4 {
                return Err(TransferError::from_io(
                    io::Error::from(io::ErrorKind::Interrupted),
                    self.6,
                ));
            }
            let mut inner = FsError::new(self.2, FsOperation::Write, "conflicting interruption");
            if !self.5 {
                inner = inner.with_effect_state(self.3);
            }
            let inner = inner
                .with_path(Path::parse("/target").unwrap())
                .with_provider("scripted provider");
            Err(TransferError::from_io(
                io::Error::new(io::ErrorKind::Interrupted, inner),
                self.6,
            ))
        } else {
            let _ = &input[index..index + count];
            Ok(count)
        }
    }
    fn flush(&mut self) -> TransferResult<()> {
        if let Some(fixture) = &self.9 {
            fixture.flushes.fetch_add(1, Ordering::SeqCst);
        }
        Ok(())
    }
}
impl FileWriterSpi for Writer {
    fn commit(&mut self) -> Result<WriteOutcome, SpiWriteFailure> {
        self.1.seq_cst().fetch_add(1);
        Ok(WriteOutcome::new(
            AchievedAtomicity::Atomic,
            PublicationMethod::AtomicRename,
        ))
    }
    fn abort(&mut self) -> FsResult<WriteAbortOutcome> {
        Ok(WriteAbortOutcome::Indeterminate)
    }
}

fn filesystem(kind: FsErrorKind, effect: FsEffectState) -> (FileSystem, Arc<AtomicUsize>, Arc<AtomicUsize>) {
    filesystem_with_ordinary(kind, effect, false)
}

fn filesystem_with_ordinary(
    kind: FsErrorKind,
    effect: FsEffectState,
    ordinary: bool,
) -> (FileSystem, Arc<AtomicUsize>, Arc<AtomicUsize>) {
    filesystem_configured(kind, effect, ordinary, false)
}

fn filesystem_configured(
    kind: FsErrorKind,
    effect: FsEffectState,
    ordinary: bool,
    omit_effect: bool,
) -> (FileSystem, Arc<AtomicUsize>, Arc<AtomicUsize>) {
    filesystem_with_progress(kind, effect, ordinary, omit_effect, TransferProgress::Exact(0), false)
}

fn filesystem_with_progress(
    kind: FsErrorKind,
    effect: FsEffectState,
    ordinary: bool,
    omit_effect: bool,
    progress: TransferProgress,
    recovery_required: bool,
) -> (FileSystem, Arc<AtomicUsize>, Arc<AtomicUsize>) {
    filesystem_with_source_cycle(kind, effect, ordinary, omit_effect, progress, recovery_required, None)
}

fn filesystem_with_source_cycle(
    kind: FsErrorKind,
    effect: FsEffectState,
    ordinary: bool,
    omit_effect: bool,
    progress: TransferProgress,
    recovery_required: bool,
    source_cycle: Option<Arc<StdAtomicUsize>>,
) -> (FileSystem, Arc<AtomicUsize>, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let commits = Arc::new(AtomicUsize::new(0));
    (
        FileSystem::from_spi(Provider(
            Arc::clone(&calls),
            Arc::clone(&commits),
            kind,
            effect,
            ordinary,
            omit_effect,
            progress,
            recovery_required,
            source_cycle,
            None,
        ))
        .unwrap(),
        calls,
        commits,
    )
}

fn accounting_filesystem(
    progress: TransferProgress,
    mirrored_progress: Option<TransferProgress>,
    short_before_failure: bool,
    accepted_on_failure: usize,
) -> (FileSystem, Arc<AccountingFixture>, Arc<AtomicUsize>) {
    accounting_filesystem_with_kinds(
        progress,
        mirrored_progress,
        short_before_failure,
        accepted_on_failure,
        io::ErrorKind::StorageFull,
        io::ErrorKind::Other,
        None,
    )
}

fn accounting_filesystem_with_kinds(
    progress: TransferProgress,
    mirrored_progress: Option<TransferProgress>,
    short_before_failure: bool,
    accepted_on_failure: usize,
    primary_kind: io::ErrorKind,
    mirrored_kind: io::ErrorKind,
    outer_kind: Option<io::ErrorKind>,
) -> (FileSystem, Arc<AccountingFixture>, Arc<AtomicUsize>) {
    let fixture = Arc::new(AccountingFixture {
        calls: StdAtomicUsize::new(0),
        accepted: Mutex::new(Vec::new()),
        progress,
        mirrored_progress,
        primary_kind,
        mirrored_kind,
        outer_kind,
        short_before_failure,
        accepted_on_failure,
        flushes: StdAtomicUsize::new(0),
    });
    let commits = Arc::new(AtomicUsize::new(0));
    let filesystem = FileSystem::from_spi(Provider(
        Arc::new(AtomicUsize::new(0)),
        Arc::clone(&commits),
        FsErrorKind::Io,
        FsEffectState::Applied,
        false,
        false,
        TransferProgress::Exact(0),
        false,
        None,
        Some(Arc::clone(&fixture)),
    ))
    .unwrap();
    (filesystem, fixture, commits)
}

#[test]
fn test_write_fully_stops_on_cyclic_source_without_commit() {
    let source_calls = Arc::new(StdAtomicUsize::new(0));
    let (fs, calls, commits) = filesystem_with_source_cycle(
        FsErrorKind::Interrupted,
        FsEffectState::Unchanged,
        false,
        false,
        TransferProgress::Exact(0),
        false,
        Some(Arc::clone(&source_calls)),
    );
    let mut writer = fs
        .open_writer(&Path::parse("/target").unwrap(), WriteOptions::default())
        .unwrap();
    let error = writer.write_fully(b"payload").expect_err("cycle denies write replay");
    assert_eq!(1, calls.load_seq_cst());
    assert_eq!(0, commits.load_seq_cst());
    assert_eq!(WriterState::Indeterminate, writer.state());
    assert!(
        error.raw_io_error().is_some(),
        "the original transfer failure remains inspectable"
    );
    let inspected = source_calls.load(Ordering::SeqCst);
    assert!(
        inspected > 0 && inspected <= 256,
        "source calls stay within fixture guardrail"
    );
}

fn contains_recovery_required(error: &(dyn Error + 'static)) -> bool {
    let mut current = Some(error);
    while let Some(source) = current {
        if source
            .downcast_ref::<TransferError>()
            .is_some_and(|transfer| matches!(transfer, TransferError::RecoveryRequired { .. }))
        {
            return true;
        }
        current = if let Some(transfer) = source.downcast_ref::<TransferError>() {
            transfer
                .raw_io_error()
                .map(|nested| nested as &(dyn Error + 'static))
                .or_else(|| source.source())
        } else if let Some(io_error) = source.downcast_ref::<io::Error>() {
            io_error
                .get_ref()
                .map(|nested| nested as &(dyn Error + 'static))
                .or_else(|| source.source())
        } else {
            source.source()
        };
    }
    false
}

#[test]
fn test_write_fully_does_not_retry_conflicting_interruption() {
    for kind in [
        FsErrorKind::PermissionDenied,
        FsErrorKind::Io,
        FsErrorKind::Indeterminate,
    ] {
        let (fs, calls, commits) = filesystem(kind, FsEffectState::Unchanged);
        let mut writer = fs
            .open_writer(&Path::parse("/target").unwrap(), WriteOptions::default())
            .unwrap();
        let error = writer
            .write_fully(b"payload")
            .expect_err("conflicting error must propagate");
        assert_eq!(1, calls.load_seq_cst(), "inner kind {kind:?}");
        assert_eq!(io::ErrorKind::Other, error.kind());
        let mut cause: Option<&(dyn std::error::Error + 'static)> = error.raw_io_error().map(|e| e as _);
        let typed = loop {
            let current = cause.expect("typed cause retained");
            if let Some(typed) = current.downcast_ref::<FsError>() {
                break typed;
            }
            cause = current
                .downcast_ref::<io::Error>()
                .and_then(io::Error::get_ref)
                .map(|e| e as &(dyn std::error::Error + 'static))
                .or_else(|| current.source());
        };
        assert_eq!(kind, typed.kind());
        assert_eq!(Some("scripted provider"), typed.provider());
        assert_eq!(Some(&Path::parse("/target").unwrap()), typed.path());
        assert_eq!(0, commits.load_seq_cst());
        assert_eq!(WriterState::Indeterminate, writer.state());
        assert_eq!(WriteAbortOutcome::Indeterminate, writer.abort().unwrap());
    }
}

#[test]
fn test_write_fully_blocks_interruption_replay_with_progress_or_recovery() {
    for (progress, recovery_required) in [
        (TransferProgress::Exact(1), false),
        (TransferProgress::AtLeast(0), false),
        (TransferProgress::Exact(0), true),
    ] {
        let (fs, calls, commits) = filesystem_with_progress(
            FsErrorKind::Interrupted,
            FsEffectState::Unchanged,
            true,
            false,
            progress,
            recovery_required,
        );
        let mut writer = fs
            .open_writer(&Path::parse("/target").unwrap(), WriteOptions::default())
            .unwrap();
        let error = writer
            .write_fully(b"payload")
            .expect_err("uncertain interruption must be a one-shot failure");
        assert_eq!(1, calls.load_seq_cst());
        assert_eq!(0, commits.load_seq_cst());
        assert_eq!(WriterState::Indeterminate, writer.state());
        assert_eq!(progress, error.progress());
        assert!(
            error.raw_io_error().is_some(),
            "the original error must remain available"
        );
        assert!(writer.commit().is_err(), "an uncertain writer must reject commit");
        assert_eq!(0, commits.load_seq_cst());
        if recovery_required {
            assert!(contains_recovery_required(&error));
        }
    }
}

#[test]
fn test_typed_interrupted_with_unchanged_is_a_retry_candidate() {
    for effect in [
        FsEffectState::Unchanged,
        FsEffectState::PartiallyApplied,
        FsEffectState::Applied,
        FsEffectState::Indeterminate,
    ] {
        let (fs, calls, _) = filesystem(FsErrorKind::Interrupted, effect);
        let mut writer = fs
            .open_writer(&Path::parse("/target").unwrap(), WriteOptions::default())
            .unwrap();
        let result = writer.write_fully(b"payload");
        if effect == FsEffectState::Unchanged {
            assert!(result.is_ok());
            assert_eq!(2, calls.load_seq_cst());
        } else {
            assert!(result.is_err());
            assert_eq!(1, calls.load_seq_cst());
        }
    }
}

#[test]
fn test_typed_interrupted_without_effect_is_not_retried() {
    let (fs, calls, _) = filesystem_configured(FsErrorKind::Interrupted, FsEffectState::Unchanged, false, true);
    let mut writer = fs
        .open_writer(&Path::parse("/target").unwrap(), WriteOptions::default())
        .unwrap();
    assert!(writer.write_fully(b"payload").is_err());
    assert_eq!(1, calls.load_seq_cst());
}

#[test]
fn test_ordinary_interrupted_remains_retryable() {
    let (fs, calls, _) = filesystem_with_ordinary(FsErrorKind::Interrupted, FsEffectState::Unchanged, true);
    let mut writer = fs
        .open_writer(&Path::parse("/target").unwrap(), WriteOptions::default())
        .unwrap();
    assert!(writer.write_fully(b"payload").is_ok());
    assert_eq!(2, calls.load_seq_cst());
}

#[test]
fn test_stream_copy_does_not_retry_conflicting_interruption() {
    let (fs, calls, commits) = filesystem(FsErrorKind::PermissionDenied, FsEffectState::Unchanged);
    let failure = fs
        .copy(
            &Path::parse("/source").unwrap(),
            &Path::parse("/target").unwrap(),
            CopyOptions::file(),
        )
        .expect_err("stream write failure must be reported");
    assert_eq!(1, calls.load_seq_cst());
    assert_eq!(0, commits.load_seq_cst());
    assert_eq!(FsErrorKind::PermissionDenied, failure.error().kind());
    assert_eq!(CopyFailureState::Indeterminate, failure.state());
    assert_eq!(FsOperation::Copy, failure.error().operation());
    assert_eq!(Some("scripted provider"), failure.error().provider());
    assert_eq!(Some(&Path::parse("/target").unwrap()), failure.error().path());
    assert!(
        matches!(failure.recovery(), Some(WriterRecovery::Opened(writer)) if writer.state() == WriterState::Indeterminate)
    );
}

#[test]
fn test_stream_copy_does_not_replay_interruption_with_progress_or_recovery() {
    for (progress, recovery_required) in [
        (TransferProgress::Exact(1), false),
        (TransferProgress::AtLeast(0), false),
        (TransferProgress::Exact(0), true),
    ] {
        let (fs, calls, commits) = filesystem_with_progress(
            FsErrorKind::Interrupted,
            FsEffectState::Unchanged,
            true,
            false,
            progress,
            recovery_required,
        );
        let failure = fs
            .copy(
                &Path::parse("/source").unwrap(),
                &Path::parse("/target").unwrap(),
                CopyOptions::file(),
            )
            .expect_err("uncertain write interruption must stop copy");
        assert_eq!(1, calls.load_seq_cst());
        assert_eq!(0, commits.load_seq_cst());
        assert_eq!(FsErrorKind::Io, failure.error().kind());
        assert_eq!(Some(&Path::parse("/target").unwrap()), failure.error().path());
        assert_eq!(CopyFailureState::Indeterminate, failure.state());
        assert!(matches!(
            failure.recovery(),
            Some(WriterRecovery::Opened(writer)) if writer.state() == WriterState::Indeterminate
        ));
        let transfer = failure
            .error()
            .source()
            .and_then(|source| source.downcast_ref::<TransferError>())
            .expect("original transfer error must remain in the filesystem error chain");
        assert_eq!(progress, transfer.progress());
        if recovery_required {
            assert!(contains_recovery_required(transfer));
        }
    }
}

#[test]
fn test_write_all_records_confirmed_bytes_from_provider_failure_once() {
    for (short_before_failure, expected, expected_calls) in [(false, 1, 1), (true, 2, 2)] {
        let (filesystem, fixture, commits) =
            accounting_filesystem(TransferProgress::Exact(1), None, short_before_failure, 1);
        let failure = filesystem
            .write_all(&Path::parse("/target").unwrap(), b"xy", WriteOptions::default())
            .expect_err("provider failure is preserved");

        assert_eq!(expected, failure.written_bytes());
        assert_eq!(expected_calls, fixture.calls.load(Ordering::SeqCst));
        assert_eq!(0, fixture.flushes.load(Ordering::SeqCst));
        assert_eq!(0, commits.load_seq_cst());
        assert_eq!(
            if short_before_failure {
                b"xy".as_slice()
            } else {
                b"x".as_slice()
            },
            fixture.accepted.lock().unwrap().as_slice(),
        );
        assert_eq!(WriteFailureState::Indeterminate, failure.state());
        let transfer = failure
            .error()
            .source()
            .and_then(|source| source.downcast_ref::<TransferError>())
            .expect("original transfer failure remains the source");
        assert_eq!(TransferProgress::Exact(expected as usize), transfer.progress());
        assert_eq!(
            Some(io::ErrorKind::StorageFull),
            transfer.raw_io_error().map(io::Error::kind)
        );
        assert!(matches!(
            failure.recovery(),
            Some(WriterRecovery::Opened(writer)) if writer.state() == WriterState::Indeterminate
        ));
    }
}

#[test]
fn test_stream_copy_records_provider_confirmed_bytes_and_failed_count() {
    let (filesystem, fixture, commits) = accounting_filesystem(TransferProgress::Exact(1), None, false, 1);
    let failure = filesystem
        .copy(
            &Path::parse("/source").unwrap(),
            &Path::parse("/target").unwrap(),
            CopyOptions::file(),
        )
        .expect_err("streaming write failure is preserved");

    assert_eq!(1, failure.partial_stats().bytes);
    assert_eq!(1, failure.partial_stats().failed);
    assert_eq!(1, fixture.calls.load(Ordering::SeqCst));
    assert_eq!(b"x", fixture.accepted.lock().unwrap().as_slice());
    assert_eq!(0, fixture.flushes.load(Ordering::SeqCst));
    assert_eq!(0, commits.load_seq_cst());
    assert_eq!(CopyFailureState::Indeterminate, failure.state());
    let transfer = failure
        .error()
        .source()
        .and_then(|source| source.downcast_ref::<TransferError>())
        .expect("original transfer failure remains the source");
    assert_eq!(TransferProgress::Exact(1), transfer.progress());
    assert_eq!(
        Some(io::ErrorKind::StorageFull),
        transfer.raw_io_error().map(io::Error::kind)
    );
    assert!(matches!(
        failure.recovery(),
        Some(WriterRecovery::Opened(writer)) if writer.state() == WriterState::Indeterminate
    ));
}

fn transfer_source(error: &FsError) -> &TransferError {
    error
        .source()
        .and_then(|source| source.downcast_ref::<TransferError>())
        .expect("transfer error remains in the filesystem error source chain")
}

fn mirrored_transfer(error: &TransferError) -> &TransferError {
    match error {
        TransferError::Mirror { .. } => error,
        TransferError::Io { cause, .. } => cause
            .get_ref()
            .and_then(|source| source.downcast_ref::<TransferError>())
            .expect("I/O payload retains the original mirror"),
        _ => panic!("expected mirror transfer error"),
    }
}

fn assert_invalid_mirror_progress(
    transfer: &TransferError,
    primary_progress: TransferProgress,
    mirrored_progress: TransferProgress,
    primary_kind: io::ErrorKind,
    mirrored_kind: io::ErrorKind,
) {
    assert_eq!(TransferProgress::AtLeast(0), transfer.progress());
    let invalid_data = transfer.raw_io_error().expect("contract error exposes its I/O kind");
    assert_eq!(io::ErrorKind::InvalidData, invalid_data.kind());
    let original = invalid_data
        .get_ref()
        .and_then(|source| source.downcast_ref::<TransferError>())
        .expect("contract error retains original mirror");
    assert!(matches!(original, TransferError::Mirror { .. }));
    let mirror = mirrored_transfer(original);
    let primary = mirror.primary_error().expect("primary diagnostic retained");
    let branch = mirror.branch_error().expect("mirror diagnostic retained");
    assert_eq!(primary_progress, primary.progress());
    assert_eq!(mirrored_progress, branch.progress());
    assert_eq!(Some(primary_kind), primary.raw_io_error().map(io::Error::kind));
    assert_eq!(Some(mirrored_kind), branch.raw_io_error().map(io::Error::kind));
}

#[test]
fn test_explicit_io_kind_wrapping_mirror_is_preserved_for_write_all_and_copy() {
    for operation in ["write_all", "copy"] {
        let (filesystem, fixture, commits) = accounting_filesystem_with_kinds(
            TransferProgress::Exact(0),
            Some(TransferProgress::Exact(0)),
            false,
            0,
            io::ErrorKind::NotFound,
            io::ErrorKind::BrokenPipe,
            Some(io::ErrorKind::PermissionDenied),
        );
        if operation == "write_all" {
            let failure = filesystem
                .write_all(&Path::parse("/target").unwrap(), b"xy", WriteOptions::default())
                .expect_err("explicit outer permission error must fail");
            assert_explicit_mirror_error(failure.error(), operation);
        } else {
            let failure = filesystem
                .copy(
                    &Path::parse("/source").unwrap(),
                    &Path::parse("/target").unwrap(),
                    CopyOptions::file(),
                )
                .expect_err("streaming copy must preserve explicit outer permission error");
            assert_explicit_mirror_error(failure.error(), operation);
        }
        assert_eq!(1, fixture.calls.load(Ordering::SeqCst), "{operation}");
        assert_eq!(0, fixture.flushes.load(Ordering::SeqCst), "{operation}");
        assert_eq!(0, commits.load_seq_cst(), "{operation}");
    }
}

fn assert_explicit_mirror_error(error: &FsError, operation: &str) {
    assert_eq!(FsErrorKind::PermissionDenied, error.kind(), "{operation}");
    let transfer = transfer_source(error);
    assert_eq!(
        Some(io::ErrorKind::PermissionDenied),
        transfer.raw_io_error().map(io::Error::kind)
    );
    let mirror = mirrored_transfer(transfer);
    assert_eq!(
        Some(io::ErrorKind::NotFound),
        mirror
            .primary_error()
            .and_then(TransferError::raw_io_error)
            .map(io::Error::kind)
    );
    assert_eq!(
        Some(io::ErrorKind::BrokenPipe),
        mirror
            .branch_error()
            .and_then(TransferError::raw_io_error)
            .map(io::Error::kind)
    );
    assert!(
        transfer.source().is_some(),
        "{operation} source chain stays inspectable"
    );
}

#[test]
fn test_interrupted_mirror_overreport_is_normalized_before_accounting() {
    let (filesystem, fixture, commits) = accounting_filesystem_with_kinds(
        TransferProgress::Exact(1),
        Some(TransferProgress::Exact(3)),
        false,
        1,
        io::ErrorKind::Interrupted,
        io::ErrorKind::BrokenPipe,
        None,
    );
    let mut writer = filesystem
        .open_writer(&Path::parse("/target").unwrap(), WriteOptions::default())
        .unwrap();
    let error = writer
        .write(b"xy")
        .expect_err("mirror progress exceeds the two-byte request");
    assert_eq!(io::ErrorKind::InvalidData, error.raw_io_error().unwrap().kind());
    assert_eq!(TransferProgress::AtLeast(0), error.progress());
    assert_eq!(WriterState::Indeterminate, writer.state());
    assert_eq!(1, fixture.calls.load(Ordering::SeqCst));
    assert_eq!(0, fixture.flushes.load(Ordering::SeqCst));
    assert_eq!(0, commits.load_seq_cst());
    let original = error
        .raw_io_error()
        .and_then(io::Error::get_ref)
        .and_then(|source| source.downcast_ref::<TransferError>())
        .expect("normalized error retains original mirror payload");
    let mirror = mirrored_transfer(original);
    assert_eq!(
        Some(io::ErrorKind::Interrupted),
        mirror
            .primary_error()
            .and_then(TransferError::raw_io_error)
            .map(io::Error::kind)
    );
    assert_eq!(
        Some(io::ErrorKind::BrokenPipe),
        mirror
            .branch_error()
            .and_then(TransferError::raw_io_error)
            .map(io::Error::kind)
    );
    assert_eq!(TransferProgress::Exact(1), mirror.primary_error().unwrap().progress());
    assert_eq!(TransferProgress::Exact(3), mirror.branch_error().unwrap().progress());
}

#[test]
fn test_interrupted_mirror_overreport_is_normalized_by_write_all_and_copy() {
    for operation in ["write_all", "copy"] {
        let (filesystem, fixture, commits) = accounting_filesystem_with_kinds(
            TransferProgress::Exact(1),
            Some(TransferProgress::Exact(3)),
            false,
            1,
            io::ErrorKind::Interrupted,
            io::ErrorKind::BrokenPipe,
            None,
        );
        if operation == "write_all" {
            let failure = filesystem
                .write_all(&Path::parse("/target").unwrap(), b"xy", WriteOptions::default())
                .expect_err("invalid mirror progress must fail write_all");
            assert_eq!(0, failure.written_bytes());
            assert_eq!(WriteFailureState::Indeterminate, failure.state());
            assert_eq!(FsErrorKind::Io, failure.error().kind());
            assert!(matches!(
                failure.recovery(),
                Some(WriterRecovery::Opened(writer)) if writer.state() == WriterState::Indeterminate
            ));
            assert_invalid_mirror_progress(
                transfer_source(failure.error()),
                TransferProgress::Exact(1),
                TransferProgress::Exact(3),
                io::ErrorKind::Interrupted,
                io::ErrorKind::BrokenPipe,
            );
        } else {
            let failure = filesystem
                .copy(
                    &Path::parse("/source").unwrap(),
                    &Path::parse("/target").unwrap(),
                    CopyOptions::file(),
                )
                .expect_err("invalid mirror progress must fail stream copy");
            assert_eq!(0, failure.partial_stats().bytes);
            assert_eq!(1, failure.partial_stats().failed);
            assert_eq!(CopyFailureState::Indeterminate, failure.state());
            assert_eq!(FsErrorKind::Io, failure.error().kind());
            assert!(matches!(
                failure.recovery(),
                Some(WriterRecovery::Opened(writer)) if writer.state() == WriterState::Indeterminate
            ));
            assert_invalid_mirror_progress(
                transfer_source(failure.error()),
                TransferProgress::Exact(1),
                TransferProgress::Exact(3),
                io::ErrorKind::Interrupted,
                io::ErrorKind::BrokenPipe,
            );
        }
        assert_eq!(1, fixture.calls.load(Ordering::SeqCst), "{operation}");
        assert_eq!(b"x", fixture.accepted.lock().unwrap().as_slice(), "{operation}");
        assert_eq!(0, fixture.flushes.load(Ordering::SeqCst), "{operation}");
        assert_eq!(0, commits.load_seq_cst(), "{operation}");
    }
}

#[test]
fn test_mirror_progress_bounds_reject_exact_and_at_least_overreports() {
    for (primary_progress, mirrored_progress, primary_kind) in [
        (
            TransferProgress::Exact(3),
            TransferProgress::Exact(0),
            io::ErrorKind::StorageFull,
        ),
        (
            TransferProgress::AtLeast(3),
            TransferProgress::Exact(0),
            io::ErrorKind::StorageFull,
        ),
        (
            TransferProgress::Exact(1),
            TransferProgress::Exact(3),
            io::ErrorKind::Interrupted,
        ),
        (
            TransferProgress::Exact(1),
            TransferProgress::AtLeast(3),
            io::ErrorKind::Interrupted,
        ),
    ] {
        let (filesystem, fixture, _) = accounting_filesystem_with_kinds(
            primary_progress,
            Some(mirrored_progress),
            false,
            1,
            primary_kind,
            io::ErrorKind::BrokenPipe,
            None,
        );
        let mut writer = filesystem
            .open_writer(&Path::parse("/target").unwrap(), WriteOptions::default())
            .unwrap();
        let error = writer.write(b"xy").expect_err("overreported mirror branch is invalid");
        assert_invalid_mirror_progress(
            &error,
            primary_progress,
            mirrored_progress,
            primary_kind,
            io::ErrorKind::BrokenPipe,
        );
        assert_eq!(WriterState::Indeterminate, writer.state());
        assert_eq!(1, fixture.calls.load(Ordering::SeqCst));
        assert_eq!(0, fixture.flushes.load(Ordering::SeqCst));
        assert_eq!(b"x", fixture.accepted.lock().unwrap().as_slice());
    }
}

#[test]
fn test_legal_interrupted_mirror_progress_is_preserved_without_retry() {
    for (primary_progress, mirrored_progress, expected_bytes) in [
        (TransferProgress::Exact(1), TransferProgress::Exact(1), 1),
        (TransferProgress::Exact(2), TransferProgress::Exact(2), 2),
    ] {
        let (filesystem, fixture, commits) = accounting_filesystem_with_kinds(
            primary_progress,
            Some(mirrored_progress),
            false,
            expected_bytes,
            io::ErrorKind::Interrupted,
            io::ErrorKind::BrokenPipe,
            None,
        );
        let failure = filesystem
            .write_all(&Path::parse("/target").unwrap(), b"xy", WriteOptions::default())
            .expect_err("provider interruption remains a failure");
        assert_eq!(expected_bytes as u64, failure.written_bytes());
        assert_eq!(1, fixture.calls.load(Ordering::SeqCst));
        assert_eq!(0, fixture.flushes.load(Ordering::SeqCst));
        assert_eq!(0, commits.load_seq_cst());
        assert_eq!(WriteFailureState::Indeterminate, failure.state());
        let transfer = transfer_source(failure.error());
        assert_eq!(primary_progress, transfer.progress());
        assert_eq!(Some(io::ErrorKind::Other), transfer.raw_io_error().map(io::Error::kind));
        let mirror = mirrored_transfer(transfer);
        assert_eq!(primary_progress, mirror.primary_error().unwrap().progress());
        assert_eq!(mirrored_progress, mirror.branch_error().unwrap().progress());
    }
}

#[test]
fn test_mirror_overreport_after_short_write_preserves_only_valid_prefix() {
    for operation in ["write_all", "copy"] {
        let (filesystem, fixture, commits) = accounting_filesystem_with_kinds(
            TransferProgress::Exact(1),
            Some(TransferProgress::AtLeast(3)),
            true,
            1,
            io::ErrorKind::Interrupted,
            io::ErrorKind::BrokenPipe,
            None,
        );
        if operation == "write_all" {
            let failure = filesystem
                .write_all(&Path::parse("/target").unwrap(), b"xy", WriteOptions::default())
                .expect_err("overreported mirror progress fails after valid short write");
            assert_eq!(1, failure.written_bytes());
            assert_eq!(WriteFailureState::Indeterminate, failure.state());
            let transfer = transfer_source(failure.error());
            assert_eq!(TransferProgress::AtLeast(1), transfer.progress());
            let invalid_data = transfer.raw_io_error().expect("InvalidData payload retained");
            assert_eq!(io::ErrorKind::InvalidData, invalid_data.kind());
            let original = invalid_data
                .get_ref()
                .and_then(|source| source.downcast_ref::<TransferError>())
                .unwrap();
            let mirror = mirrored_transfer(original);
            assert_eq!(TransferProgress::Exact(1), mirror.primary_error().unwrap().progress());
            assert_eq!(TransferProgress::AtLeast(3), mirror.branch_error().unwrap().progress());
            assert!(matches!(
                failure.recovery(),
                Some(WriterRecovery::Opened(writer)) if writer.state() == WriterState::Indeterminate
            ));
        } else {
            let failure = filesystem
                .copy(
                    &Path::parse("/source").unwrap(),
                    &Path::parse("/target").unwrap(),
                    CopyOptions::file(),
                )
                .expect_err("overreported mirror progress fails streaming copy after short write");
            assert_eq!(1, failure.partial_stats().bytes);
            assert_eq!(1, failure.partial_stats().failed);
            assert_eq!(CopyFailureState::Indeterminate, failure.state());
            assert_invalid_mirror_progress(
                transfer_source(failure.error()),
                TransferProgress::Exact(1),
                TransferProgress::AtLeast(3),
                io::ErrorKind::Interrupted,
                io::ErrorKind::BrokenPipe,
            );
            assert!(matches!(
                failure.recovery(),
                Some(WriterRecovery::Opened(writer)) if writer.state() == WriterState::Indeterminate
            ));
        }
        assert_eq!(2, fixture.calls.load(Ordering::SeqCst), "{operation}");
        assert_eq!(b"xy", fixture.accepted.lock().unwrap().as_slice(), "{operation}");
        assert_eq!(0, fixture.flushes.load(Ordering::SeqCst), "{operation}");
        assert_eq!(0, commits.load_seq_cst(), "{operation}");
    }
}

#[test]
fn test_provider_failure_progress_validates_primary_and_mirror_bounds() {
    for (progress, mirrored, short_before_failure, accepted, expected, actual_accepted) in [
        (TransferProgress::Exact(0), None, false, 0, 0, 0),
        (TransferProgress::AtLeast(1), None, false, 1, 1, 1),
        (TransferProgress::Exact(3), None, false, 0, 0, 0),
        (TransferProgress::Exact(3), None, true, 0, 1, 1),
        (
            TransferProgress::Exact(1),
            Some(TransferProgress::Exact(3)),
            false,
            1,
            0,
            1,
        ),
    ] {
        let (filesystem, fixture, _) = accounting_filesystem(progress, mirrored, short_before_failure, accepted);
        let failure = filesystem
            .write_all(&Path::parse("/target").unwrap(), b"xy", WriteOptions::default())
            .expect_err("provider failure is preserved");

        assert_eq!(expected, failure.written_bytes());
        assert_eq!(actual_accepted, fixture.accepted.lock().unwrap().len());
        assert_eq!(0, fixture.flushes.load(Ordering::SeqCst));
        assert_eq!(WriteFailureState::Indeterminate, failure.state());
        assert!(
            failure
                .error()
                .source()
                .and_then(|source| source.downcast_ref::<TransferError>())
                .is_some()
        );
    }
}
