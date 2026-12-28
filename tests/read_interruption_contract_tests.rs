// =============================================================================
//    Copyright (c) 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================
//! Synchronous aggregate reads retry only interruptions known to be safe.

use std::collections::VecDeque;
use std::error::Error;
use std::fmt;
use std::io;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize as StdAtomicUsize;
use std::sync::atomic::Ordering;

use qubit_atomic::atomic::primitive::AtomicUsize;
use qubit_fs::FileSystem;
use qubit_fs::FsError;
use qubit_fs::FsResult;
use qubit_fs::Path;
use qubit_fs::error::FsEffectState;
use qubit_fs::error::FsErrorKind;
use qubit_fs::error::FsOperation;
use qubit_fs::metadata::FileSystemCapabilities;
use qubit_fs::metadata::FileSystemCapability;
use qubit_fs::metadata::FileSystemId;
use qubit_fs::metadata::FileSystemInfo;
use qubit_fs::metadata::FileSystemLimits;
use qubit_fs::metadata::OpenedFileInfo;
use qubit_fs::metadata::SymlinkPolicy;
use qubit_fs::path::PathConstraints;
use qubit_fs::path::PathSemantics;
use qubit_fs::read::PrefixReadTermination;
use qubit_fs::read::ReadOptions;
use qubit_fs::spi::FileSystemSpi;
use qubit_fs::spi::OpenReaderRequest;
use qubit_fs::spi::OpenedReader;
use qubit_fs::spi::ProviderOperation;
use qubit_fs::spi::ProviderOperations;
use qubit_fs::spi::ProviderProperties;
use qubit_fs::spi::StatRequest;
use qubit_fs::spi::StatResponse;
use qubit_io::TransferError;
use qubit_io::TransferProgress;
use qubit_io::TransferResult;

mod common;
use common::error_source::LoopSource;
use common::error_source::finite_chain;

fn fs_error_source(error: &TransferError) -> &FsError {
    let mut current: Option<&(dyn Error + 'static)> = Some(error);
    while let Some(source) = current {
        if let Some(error) = source.downcast_ref::<FsError>() {
            return error;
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
    panic!("transfer error should retain its filesystem source")
}

fn source_contains<T: Error + 'static>(error: &(dyn Error + 'static)) -> bool {
    let mut current = Some(error);
    while let Some(source) = current {
        if source.is::<T>() {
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
use qubit_io::Input;

const REQUEST_PATH: &str = "/payload";
const PROVIDER_ID: &str = "read-interrupt";
const CUSTOM_PROVIDER_ID: &str = "read-custom";

#[derive(Clone, Copy)]
enum TypedEffect {
    None,
    Unchanged,
    State(FsEffectState),
}

#[derive(Clone)]
enum Step {
    Data(&'static [u8]),
    OrdinaryInterrupted,
    InterruptedProgress(TransferProgress),
    RecoveryRequired {
        nested: bool,
    },
    DataCorruption,
    DataCorruptionAfterPrefix,
    TypedInterrupted(TypedEffect),
    TypedInterruptedKindMismatch,
    TypedInterruptedFromCustomProvider,
    CyclicInterrupted(Arc<StdAtomicUsize>),
    DeepInterrupted {
        depth: usize,
        source_calls: Arc<StdAtomicUsize>,
    },
    OrdinaryError,
    Eof,
}

struct ScriptReader {
    steps: VecDeque<Step>,
    data: Option<(&'static [u8], usize)>,
    calls: Arc<AtomicUsize>,
}

impl Input for ScriptReader {
    type Item = u8;

    unsafe fn read_unchecked(&mut self, output: &mut [u8], index: usize, count: usize) -> TransferResult<usize> {
        self.calls.seq_cst().fetch_add(1);
        let target = &mut output[index..index + count];
        loop {
            if let Some((bytes, position)) = self.data {
                let length = target.len().min(bytes.len() - position);
                target[..length].copy_from_slice(&bytes[position..position + length]);
                self.data = (position + length < bytes.len()).then_some((bytes, position + length));
                return Ok(length);
            }
            match self.steps.pop_front().expect("script must end with an explicit EOF") {
                Step::Data(bytes) => self.data = Some((bytes, 0)),
                Step::OrdinaryInterrupted => {
                    return Err(TransferError::from_io(
                        io::Error::from(io::ErrorKind::Interrupted),
                        TransferProgress::Exact(0),
                    ));
                }
                Step::InterruptedProgress(progress) => {
                    return Err(TransferError::from_io(
                        io::Error::from(io::ErrorKind::Interrupted),
                        progress,
                    ));
                }
                Step::RecoveryRequired { nested } => {
                    let cause =
                        TransferError::from_io(io::Error::from(io::ErrorKind::Interrupted), TransferProgress::Exact(0));
                    let recovery = TransferError::recovery_required(Arc::new(cause));
                    return Err(if nested {
                        TransferError::from_io(
                            io::Error::new(io::ErrorKind::Interrupted, recovery),
                            TransferProgress::Exact(0),
                        )
                    } else {
                        recovery
                    });
                }
                Step::DataCorruption => {
                    return Err(TransferError::from_io(
                        FsError::with_source(
                            FsErrorKind::DataCorruption,
                            FsOperation::Read,
                            "provider confirmed corrupt data",
                            SourceMarker,
                        )
                        .with_path(Path::parse(REQUEST_PATH).expect("script path"))
                        .with_provider(PROVIDER_ID)
                        .into_io_error(),
                        TransferProgress::Exact(0),
                    ));
                }
                Step::DataCorruptionAfterPrefix => {
                    return Err(TransferError::from_io(
                        FsError::with_source(
                            FsErrorKind::DataCorruption,
                            FsOperation::Read,
                            "provider confirmed corrupt data after progress",
                            SourceMarker,
                        )
                        .with_path(Path::parse(REQUEST_PATH).expect("script path"))
                        .with_provider(PROVIDER_ID)
                        .into_io_error(),
                        TransferProgress::Exact(1),
                    ));
                }
                Step::TypedInterrupted(effect) => {
                    let mut error = FsError::with_source(
                        FsErrorKind::Interrupted,
                        FsOperation::Read,
                        "scripted typed interruption",
                        SourceMarker,
                    );
                    error = match effect {
                        TypedEffect::None => error,
                        TypedEffect::Unchanged => error.with_effect_state(FsEffectState::Unchanged),
                        TypedEffect::State(state) => error.with_effect_state(state),
                    };
                    error = error
                        .with_path(Path::parse(REQUEST_PATH).expect("script path"))
                        .with_provider(PROVIDER_ID);
                    return Err(TransferError::from_io(
                        error.into_io_error(),
                        TransferProgress::Exact(0),
                    ));
                }
                Step::TypedInterruptedKindMismatch => {
                    return Err(TransferError::from_io(
                        io::Error::new(
                            io::ErrorKind::Interrupted,
                            FsError::with_source(
                                FsErrorKind::Io,
                                FsOperation::Read,
                                "scripted conflicting interruption",
                                SourceMarker,
                            )
                            .with_effect_state(FsEffectState::Applied)
                            .with_path(Path::parse(REQUEST_PATH).expect("script path"))
                            .with_provider(PROVIDER_ID),
                        ),
                        TransferProgress::Exact(0),
                    ));
                }
                Step::TypedInterruptedFromCustomProvider => {
                    return Err(TransferError::from_io(
                        FsError::with_source(
                            FsErrorKind::Interrupted,
                            FsOperation::Read,
                            "scripted typed interruption",
                            SourceMarker,
                        )
                        .with_provider(CUSTOM_PROVIDER_ID)
                        .with_path(Path::parse(REQUEST_PATH).expect("script path"))
                        .with_effect_state(FsEffectState::Applied)
                        .into_io_error(),
                        TransferProgress::Exact(0),
                    ));
                }
                Step::CyclicInterrupted(source_calls) => {
                    return Err(TransferError::from_io(
                        io::Error::new(
                            io::ErrorKind::Interrupted,
                            LoopSource::new(Arc::clone(&source_calls), 256),
                        ),
                        TransferProgress::Exact(0),
                    ));
                }
                Step::DeepInterrupted { depth, source_calls } => {
                    let typed = FsError::new(FsErrorKind::Interrupted, FsOperation::Read, "deep interruption")
                        .with_effect_state(FsEffectState::Unchanged);
                    let cause = finite_chain(depth, Box::new(typed), Arc::clone(&source_calls));
                    return Err(TransferError::from_io(
                        io::Error::new(io::ErrorKind::Interrupted, cause),
                        TransferProgress::Exact(0),
                    ));
                }
                Step::OrdinaryError => {
                    return Err(TransferError::from_io(
                        io::Error::other("scripted ordinary read error"),
                        TransferProgress::Exact(0),
                    ));
                }
                Step::Eof => return Ok(0),
            }
        }
    }
}

#[test]
fn test_script_reader_preserves_typed_effect_evidence() {
    for (typed_effect, expected_effect) in [
        (TypedEffect::None, None),
        (TypedEffect::Unchanged, Some(FsEffectState::Unchanged)),
        (TypedEffect::State(FsEffectState::Applied), Some(FsEffectState::Applied)),
    ] {
        let mut reader = ScriptReader {
            steps: [Step::TypedInterrupted(typed_effect)].into_iter().collect(),
            data: None,
            calls: Arc::new(AtomicUsize::new(0)),
        };
        let mut output = [0; 1];
        let io_error = unsafe { reader.read_unchecked(&mut output, 0, 1) }.expect_err("typed interruption");
        assert_eq!(io::ErrorKind::Interrupted, io_error.kind());
        let fs_error = fs_error_source(&io_error);
        assert_eq!(expected_effect, fs_error.effect_state());
        assert!(Error::source(fs_error).is_some_and(|source| source.is::<SourceMarker>()));
    }
}

#[derive(Debug)]
struct SourceMarker;

impl fmt::Display for SourceMarker {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("typed read source marker")
    }
}

impl Error for SourceMarker {}

struct ReadSpi {
    steps: VecDeque<Step>,
    calls: Arc<AtomicUsize>,
}

impl FileSystemSpi for ReadSpi {
    fn properties(&self) -> ProviderProperties {
        ProviderProperties::new(
            FileSystemInfo::new(
                FileSystemId::new(PROVIDER_ID).expect("valid id"),
                PROVIDER_ID,
                PathSemantics::Hierarchical,
            ),
            ProviderOperations::new().with(ProviderOperation::OpenReader),
            FileSystemCapabilities::new().with_guaranteed(FileSystemCapability::Read),
            FileSystemLimits::unknown(),
            PathConstraints::absolute(),
            SymlinkPolicy::Reject,
        )
        .expect("valid provider properties")
    }

    fn stat(&self, _: StatRequest<'_>) -> FsResult<StatResponse> {
        Err(FsError::new(
            FsErrorKind::UnsupportedOperation,
            FsOperation::Stat,
            "unexpected stat",
        ))
    }

    fn open_reader(&self, request: OpenReaderRequest<'_>) -> FsResult<OpenedReader> {
        Ok(OpenedReader::new(
            OpenedFileInfo::new(
                FileSystemId::new(PROVIDER_ID).expect("valid id"),
                request.path().clone(),
            ),
            Box::new(ScriptReader {
                steps: self.steps.clone(),
                data: None,
                calls: Arc::clone(&self.calls),
            }),
        ))
    }
}

#[must_use]
fn filesystem(steps: impl IntoIterator<Item = Step>) -> (FileSystem, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let filesystem = FileSystem::from_spi(ReadSpi {
        steps: steps.into_iter().collect(),
        calls: Arc::clone(&calls),
    })
    .expect("filesystem");
    (filesystem, calls)
}

fn assert_safe_read(script: Vec<Step>, expected: &[u8], expected_calls: usize) {
    let (filesystem, calls) = filesystem(script);
    let path = Path::parse(REQUEST_PATH).expect("path");
    let bytes = filesystem
        .read_all(&path, ReadOptions::default(), 128)
        .expect("safe interruption should retry");
    assert_eq!(expected, bytes);
    assert_eq!(expected_calls, calls.load_seq_cst());
}

#[test]
fn test_read_all_retries_safe_interruption_without_repeating_bytes() {
    assert_safe_read(vec![Step::OrdinaryInterrupted, Step::Data(b"ab"), Step::Eof], b"ab", 3);
    assert_safe_read(
        vec![
            Step::Data(b"ab"),
            Step::OrdinaryInterrupted,
            Step::Data(b"cd"),
            Step::Eof,
        ],
        b"abcd",
        4,
    );
    assert_safe_read(
        vec![
            Step::Data(b"ab"),
            Step::TypedInterrupted(TypedEffect::None),
            Step::Data(b"cd"),
            Step::Eof,
        ],
        b"abcd",
        4,
    );
    assert_safe_read(
        vec![
            Step::Data(b"ab"),
            Step::TypedInterrupted(TypedEffect::Unchanged),
            Step::Data(b"cd"),
            Step::Eof,
        ],
        b"abcd",
        4,
    );
}

#[test]
fn test_read_all_stops_on_cyclic_or_budget_exhausted_sources() {
    let source_calls = Arc::new(StdAtomicUsize::new(0));
    let (filesystem, reads) = filesystem([Step::CyclicInterrupted(Arc::clone(&source_calls)), Step::Eof]);
    let error = filesystem
        .read_all(&Path::parse(REQUEST_PATH).expect("path"), ReadOptions::default(), 128)
        .expect_err("a cyclic source cannot prove retry safety");
    assert_eq!(FsErrorKind::Interrupted, error.kind());
    assert_eq!(1, reads.load_seq_cst(), "the input is not replayed");
    assert!(Error::source(&error).is_some_and(|source| source.is::<TransferError>()));
    let inspected = source_calls.load(Ordering::SeqCst);
    assert!(
        inspected > 0 && inspected <= 256,
        "source calls stay within fixture guardrail"
    );
}

#[test]
fn test_read_all_distinguishes_exact_source_budget_from_exhaustion() {
    let at_limit_calls = Arc::new(StdAtomicUsize::new(0));
    let (at_limit_filesystem, at_limit_reads) = filesystem([
        Step::DeepInterrupted {
            depth: 61,
            source_calls: Arc::clone(&at_limit_calls),
        },
        Step::Data(b"ok"),
        Step::Eof,
    ]);
    let bytes = at_limit_filesystem
        .read_all(&Path::parse(REQUEST_PATH).expect("path"), ReadOptions::default(), 128)
        .expect("a complete chain ending at the budget remains eligible");
    assert_eq!(b"ok", bytes.as_slice());
    assert_eq!(3, at_limit_reads.load_seq_cst());
    assert_eq!(at_limit_calls.load(Ordering::SeqCst), 61);

    let over_limit_calls = Arc::new(StdAtomicUsize::new(0));
    let (over_limit_filesystem, over_limit_reads) = filesystem([
        Step::DeepInterrupted {
            depth: 62,
            source_calls: Arc::clone(&over_limit_calls),
        },
        Step::Data(b"must not be read"),
        Step::Eof,
    ]);
    let error = over_limit_filesystem
        .read_all(&Path::parse(REQUEST_PATH).expect("path"), ReadOptions::default(), 128)
        .expect_err("a source beyond the budget cannot prove retry safety");
    assert_eq!(FsErrorKind::Interrupted, error.kind());
    assert_eq!(1, over_limit_reads.load_seq_cst());
    assert_eq!(over_limit_calls.load(Ordering::SeqCst), 124);
    assert!(Error::source(&error).is_some_and(|source| source.is::<TransferError>()));
}

fn assert_unsafe_typed_stops(effect: FsEffectState) {
    let (filesystem, calls) = filesystem([
        Step::TypedInterrupted(TypedEffect::State(effect)),
        Step::Data(b"must not be read"),
        Step::Eof,
    ]);
    let path = Path::parse(REQUEST_PATH).expect("path");
    let error = filesystem
        .read_all(&path, ReadOptions::default(), 128)
        .expect_err("unsafe effect must stop immediately");
    assert_eq!(FsErrorKind::Interrupted, error.kind());
    assert_eq!(FsOperation::Read, error.operation());
    assert_eq!(Some(effect), error.effect_state());
    assert_eq!(Some(&path), error.path());
    assert_eq!(Some(PROVIDER_ID), error.provider());
    let mut source = Error::source(&error);
    let mut has_marker = false;
    while let Some(current) = source {
        has_marker |= current.is::<SourceMarker>();
        source = current.source();
    }
    assert!(has_marker, "typed source marker must survive the stream boundary");
    assert_eq!(1, calls.load_seq_cst());
}

#[test]
fn test_read_all_stops_on_typed_interruption_with_uncertain_or_applied_effect() {
    for effect in [
        FsEffectState::PartiallyApplied,
        FsEffectState::Applied,
        FsEffectState::Indeterminate,
    ] {
        assert_unsafe_typed_stops(effect);
    }
}

#[test]
fn test_read_all_preserves_typed_error_provider() {
    let (filesystem, calls) = filesystem([Step::TypedInterruptedFromCustomProvider]);
    let path = Path::parse(REQUEST_PATH).expect("path");
    let error = filesystem
        .read_all(&path, ReadOptions::default(), 128)
        .expect_err("typed error must be returned");
    assert_eq!(FsErrorKind::Interrupted, error.kind());
    assert_eq!(FsOperation::Read, error.operation());
    assert_eq!(Some(&path), error.path());
    assert_eq!(Some(CUSTOM_PROVIDER_ID), error.provider());
    assert_eq!(Some(FsEffectState::Applied), error.effect_state());
    assert!(source_contains::<SourceMarker>(&error));
    assert_eq!(1, calls.load_seq_cst());
}

#[test]
fn test_read_all_returns_non_interruption_error_without_retry() {
    let (filesystem, calls) = filesystem([Step::OrdinaryError, Step::Eof]);
    let path = Path::parse(REQUEST_PATH).expect("path");
    let error = filesystem
        .read_all(&path, ReadOptions::default(), 128)
        .expect_err("ordinary error must be returned");
    assert_eq!(FsErrorKind::Io, error.kind());
    assert_eq!(FsOperation::Read, error.operation());
    assert_eq!(Some(&path), error.path());
    assert_eq!(Some(PROVIDER_ID), error.provider());
    assert_eq!(None, error.effect_state());
    assert_eq!(
        io::ErrorKind::Other,
        error
            .source()
            .unwrap()
            .downcast_ref::<TransferError>()
            .unwrap()
            .raw_io_error()
            .unwrap()
            .kind()
    );
    assert_eq!(1, calls.load_seq_cst());
}

#[test]
fn test_direct_read_fully_stops_on_unsafe_interruption() {
    let (fs, calls) = filesystem([
        Step::TypedInterrupted(TypedEffect::State(FsEffectState::Applied)),
        Step::Data(b"after"),
        Step::Eof,
    ]);
    let path = Path::parse(REQUEST_PATH).expect("path");
    let mut reader = fs.open_reader(&path, ReadOptions::default()).expect("reader");
    let mut output = [0; 5];
    let error = reader
        .read_fully(&mut output)
        .expect_err("unsafe interruption must stop");
    assert_eq!(io::ErrorKind::Other, error.kind());
    let typed = fs_error_source(&error);
    assert_eq!(FsErrorKind::Interrupted, typed.kind());
    assert_eq!(FsOperation::Read, typed.operation());
    assert_eq!(Some(FsEffectState::Applied), typed.effect_state());
    assert_eq!(Some(&path), typed.path());
    assert_eq!(Some(PROVIDER_ID), typed.provider());
    assert_eq!(1, calls.load_seq_cst());
}

#[test]
fn test_direct_aggregate_reads_stop_on_each_unsafe_typed_effect() {
    for effect in [
        FsEffectState::Applied,
        FsEffectState::PartiallyApplied,
        FsEffectState::Indeterminate,
    ] {
        for use_exactly in [false, true] {
            let (fs, calls) = filesystem([
                Step::TypedInterrupted(TypedEffect::State(effect)),
                Step::Data(b"after"),
                Step::Eof,
            ]);
            let path = Path::parse(REQUEST_PATH).expect("path");
            let mut reader = fs.open_reader(&path, ReadOptions::default()).expect("reader");
            let mut output = [0; 5];
            let error = if use_exactly {
                reader.read_exactly(&mut output)
            } else {
                reader.read_fully(&mut output).map(|_| ())
            }
            .expect_err("unsafe typed interruption must stop");
            assert_eq!(io::ErrorKind::Other, error.kind());
            let typed = fs_error_source(&error);
            assert_eq!(FsErrorKind::Interrupted, typed.kind());
            assert_eq!(FsOperation::Read, typed.operation());
            assert_eq!(Some(effect), typed.effect_state());
            assert_eq!(Some(&path), typed.path());
            assert_eq!(Some(PROVIDER_ID), typed.provider());
            assert!(Error::source(typed).is_some_and(|source| source.is::<SourceMarker>()));
            assert_eq!(1, calls.load_seq_cst());
        }
    }
}

#[test]
fn test_direct_aggregate_reads_retry_safe_interruption() {
    for effect in [TypedEffect::None, TypedEffect::Unchanged] {
        for use_exactly in [false, true] {
            let (fs, calls) = filesystem([Step::TypedInterrupted(effect), Step::Data(b"after"), Step::Eof]);
            let path = Path::parse(REQUEST_PATH).expect("path");
            let mut reader = fs.open_reader(&path, ReadOptions::default()).expect("reader");
            let mut output = [0; 5];
            if use_exactly {
                reader.read_exactly(&mut output).expect("safe interruption retries");
            } else {
                assert_eq!(5, reader.read_fully(&mut output).expect("safe interruption retries"));
            }
            assert_eq!(b"after", &output);
            assert_eq!(2, calls.load_seq_cst());
        }
    }
    for use_exactly in [false, true] {
        let (fs, calls) = filesystem([Step::OrdinaryInterrupted, Step::Data(b"after"), Step::Eof]);
        let path = Path::parse(REQUEST_PATH).expect("path");
        let mut reader = fs.open_reader(&path, ReadOptions::default()).expect("reader");
        let mut output = [0; 5];
        if use_exactly {
            reader.read_exactly(&mut output).expect("ordinary interruption retries");
        } else {
            assert_eq!(
                5,
                reader.read_fully(&mut output).expect("ordinary interruption retries")
            );
        }
        assert_eq!(b"after", &output);
        assert_eq!(2, calls.load_seq_cst());
    }
}

#[test]
fn test_aggregate_reads_stop_on_interruption_with_progress_or_recovery_requirement() {
    for step in [
        Step::InterruptedProgress(TransferProgress::Exact(1)),
        Step::InterruptedProgress(TransferProgress::AtLeast(0)),
        Step::RecoveryRequired { nested: false },
        Step::RecoveryRequired { nested: true },
    ] {
        let (fs, calls) = filesystem([step.clone(), Step::Data(b"must not be read"), Step::Eof]);
        let path = Path::parse(REQUEST_PATH).expect("path");
        let error = fs
            .read_all(&path, ReadOptions::default(), 2)
            .expect_err("unsafe interruption must stop before another read");
        assert_eq!(FsErrorKind::Interrupted, error.kind());
        assert_eq!(FsOperation::Read, error.operation());
        assert_eq!(Some(&path), error.path());
        assert_eq!(Some(PROVIDER_ID), error.provider());
        let transfer = error
            .source()
            .and_then(|source| source.downcast_ref::<TransferError>())
            .expect("transfer error must remain in the source chain");
        match &step {
            Step::InterruptedProgress(progress) => assert_eq!(*progress, transfer.progress()),
            Step::RecoveryRequired { nested: false } => assert!(transfer.recovery_cause().is_some()),
            Step::RecoveryRequired { nested: true } => assert!(
                transfer
                    .raw_io_error()
                    .and_then(io::Error::get_ref)
                    .and_then(|source| source.downcast_ref::<TransferError>())
                    .is_some_and(|nested| matches!(nested, TransferError::RecoveryRequired { .. }))
            ),
            _ => unreachable!(),
        }
        assert_eq!(1, calls.load_seq_cst());

        let (fs, calls) = filesystem([step.clone(), Step::Data(b"must not be read"), Step::Eof]);
        let error = fs
            .read_prefix(&path, ReadOptions::default(), 2)
            .expect_err("unsafe interruption must stop before another read");
        assert_eq!(FsErrorKind::Interrupted, error.kind());
        assert_eq!(FsOperation::Read, error.operation());
        assert_eq!(Some(&path), error.path());
        assert_eq!(Some(PROVIDER_ID), error.provider());
        let transfer = error
            .source()
            .and_then(|source| source.downcast_ref::<TransferError>())
            .expect("transfer error must remain in the source chain");
        match &step {
            Step::InterruptedProgress(progress) => assert_eq!(*progress, transfer.progress()),
            Step::RecoveryRequired { nested: false } => assert!(transfer.recovery_cause().is_some()),
            Step::RecoveryRequired { nested: true } => assert!(
                transfer
                    .raw_io_error()
                    .and_then(io::Error::get_ref)
                    .and_then(|source| source.downcast_ref::<TransferError>())
                    .is_some_and(|nested| matches!(nested, TransferError::RecoveryRequired { .. }))
            ),
            _ => unreachable!(),
        }
        assert_eq!(1, calls.load_seq_cst());
    }
}

#[test]
fn test_aggregate_reads_preserve_direct_typed_data_corruption() {
    let path = Path::parse(REQUEST_PATH).expect("path");
    for prefix in [false, true] {
        let (fs, calls) = filesystem([Step::DataCorruption]);
        let error = if prefix {
            fs.read_prefix(&path, ReadOptions::default(), 2).unwrap_err()
        } else {
            fs.read_all(&path, ReadOptions::default(), 2).unwrap_err()
        };
        assert_eq!(FsErrorKind::DataCorruption, error.kind());
        assert_eq!(FsOperation::Read, error.operation());
        assert_eq!(Some(&path), error.path());
        assert_eq!(Some(PROVIDER_ID), error.provider());
        assert!(source_contains::<SourceMarker>(&error));
        assert_eq!(1, calls.load_seq_cst());
    }
}

#[test]
fn test_aggregate_read_preserves_typed_corruption_after_confirmed_prefix() {
    let (fs, calls) = filesystem([Step::Data(b"a"), Step::DataCorruptionAfterPrefix]);
    let path = Path::parse(REQUEST_PATH).expect("path");
    let error = fs
        .read_all(&path, ReadOptions::default(), 2)
        .expect_err("typed corruption follows one confirmed byte");

    assert_eq!(FsErrorKind::DataCorruption, error.kind());
    assert_eq!(FsOperation::Read, error.operation());
    assert_eq!(Some(&path), error.path());
    assert_eq!(Some(PROVIDER_ID), error.provider());
    assert!(source_contains::<SourceMarker>(&error));
    let transfer = error
        .source()
        .and_then(|source| source.downcast_ref::<TransferError>())
        .expect("transfer error remains the direct source");
    assert_eq!(TransferProgress::Exact(1), transfer.progress());
    assert_eq!(2, calls.load_seq_cst());
}

#[test]
fn test_direct_read_preserves_unsafe_payload_and_partial_buffer() {
    let (fs, calls) = filesystem([
        Step::Data(b"ab"),
        Step::TypedInterrupted(TypedEffect::State(FsEffectState::Applied)),
        Step::Data(b"cde"),
        Step::Eof,
    ]);
    let path = Path::parse(REQUEST_PATH).expect("path");
    let mut reader = fs.open_reader(&path, ReadOptions::default()).expect("reader");
    let mut output = [0; 5];
    let error = reader.read_fully(&mut output).expect_err("unsafe interruption stops");
    assert_eq!(
        TransferProgress::Exact(2),
        error.progress(),
        "aggregate progress includes the successful prefix"
    );
    let outer = error.raw_io_error().expect("outer I/O error");
    assert_eq!(io::ErrorKind::Other, outer.kind());
    let failed_call = outer
        .get_ref()
        .and_then(|source| source.downcast_ref::<TransferError>())
        .expect("outer Other payload is the original failed-call transfer error");
    assert_eq!(TransferProgress::Exact(0), failed_call.progress());
    let typed = failed_call
        .raw_io_error()
        .and_then(io::Error::get_ref)
        .and_then(|source| source.downcast_ref::<FsError>())
        .expect("failed-call transfer error retains the typed filesystem error");
    assert_eq!(FsErrorKind::Interrupted, typed.kind());
    assert_eq!(Some(FsEffectState::Applied), typed.effect_state());
    assert_eq!(FsOperation::Read, typed.operation());
    assert_eq!(Some(&path), typed.path());
    assert_eq!(Some(PROVIDER_ID), typed.provider());
    assert!(Error::source(typed).is_some_and(|source| source.is::<SourceMarker>()));
    assert_eq!(b"ab", &output[..2]);
    assert_eq!(2, calls.load_seq_cst());

    let (fs, calls) = filesystem([
        Step::Data(b"ab"),
        Step::TypedInterrupted(TypedEffect::State(FsEffectState::Applied)),
        Step::Data(b"after"),
        Step::Eof,
    ]);
    let mut reader = fs.open_reader(&path, ReadOptions::default()).expect("reader");
    assert_eq!(2, reader.read(&mut output).expect("successful prefix read"));
    let error = reader.read(&mut output).expect_err("unsafe interruption");
    assert_eq!(TransferProgress::Exact(0), error.progress());
    let outer = error.raw_io_error().expect("outer I/O error");
    assert_eq!(io::ErrorKind::Other, outer.kind());
    let failed_call = outer
        .get_ref()
        .and_then(|source| source.downcast_ref::<TransferError>())
        .expect("outer Other payload is the original failed-call transfer error");
    assert_eq!(TransferProgress::Exact(0), failed_call.progress());
    let typed = failed_call
        .raw_io_error()
        .and_then(io::Error::get_ref)
        .and_then(|source| source.downcast_ref::<FsError>())
        .expect("failed-call transfer error retains the typed filesystem error");
    assert_eq!(FsErrorKind::Interrupted, typed.kind());
    assert_eq!(Some(FsEffectState::Applied), typed.effect_state());
    assert_eq!(FsOperation::Read, typed.operation());
    assert_eq!(Some(&path), typed.path());
    assert_eq!(Some(PROVIDER_ID), typed.provider());
    assert!(Error::source(typed).is_some_and(|source| source.is::<SourceMarker>()));
    assert_eq!(b"ab", &output[..2]);
    assert_eq!(2, calls.load_seq_cst());
}

#[test]
fn test_direct_aggregate_reads_return_ordinary_errors_without_retry() {
    for use_exactly in [false, true] {
        let (fs, calls) = filesystem([Step::OrdinaryError, Step::Data(b"after"), Step::Eof]);
        let path = Path::parse(REQUEST_PATH).expect("path");
        let mut reader = fs.open_reader(&path, ReadOptions::default()).expect("reader");
        let mut output = [0; 5];
        let error = if use_exactly {
            reader.read_exactly(&mut output)
        } else {
            reader.read_fully(&mut output).map(|_| ())
        }
        .expect_err("ordinary errors must be returned");
        assert_eq!(io::ErrorKind::Other, error.kind());
        assert_eq!(
            "scripted ordinary read error",
            error.raw_io_error().unwrap().to_string()
        );
        assert_eq!(1, calls.load_seq_cst());
    }
}

#[test]
fn test_direct_read_reclassifies_conflicting_typed_error_but_preserves_other_errors() {
    let (fs, calls) = filesystem([Step::TypedInterruptedKindMismatch, Step::Data(b"after"), Step::Eof]);
    let path = Path::parse(REQUEST_PATH).expect("path");
    let mut reader = fs.open_reader(&path, ReadOptions::default()).expect("reader");
    let mut output = [0; 5];
    let error = reader.read(&mut output).expect_err("conflicting typed error stops");
    assert_eq!(io::ErrorKind::Other, error.kind());
    let typed = fs_error_source(&error);
    assert_eq!(FsErrorKind::Io, typed.kind());
    assert_eq!(FsOperation::Read, typed.operation());
    assert_eq!(Some(FsEffectState::Applied), typed.effect_state());
    assert_eq!(Some(&path), typed.path());
    assert_eq!(Some(PROVIDER_ID), typed.provider());
    assert!(Error::source(typed).is_some_and(|source| source.is::<SourceMarker>()));
    assert_eq!(1, calls.load_seq_cst());

    let (fs, calls) = filesystem([Step::OrdinaryError, Step::Eof]);
    let mut reader = fs.open_reader(&path, ReadOptions::default()).expect("reader");
    let error = reader.read(&mut output).expect_err("ordinary error");
    assert_eq!(io::ErrorKind::Other, error.kind());
    assert_eq!(
        "scripted ordinary read error",
        error.raw_io_error().unwrap().to_string()
    );
    assert_eq!(1, calls.load_seq_cst());
}

fn assert_safe_prefix(script: Vec<Step>, expected: &[u8], expected_calls: usize) {
    let (filesystem, calls) = filesystem(script);
    let path = Path::parse(REQUEST_PATH).expect("path");
    let outcome = filesystem
        .read_prefix(&path, ReadOptions::default(), 64)
        .expect("safe interruption should retry");
    assert_eq!(expected, outcome.bytes());
    assert_eq!(PrefixReadTermination::StreamEnded, outcome.termination());
    assert_eq!(expected_calls, calls.load_seq_cst());
}

#[test]
fn test_read_prefix_retries_safe_interruption_without_repeating_bytes() {
    assert_safe_prefix(vec![Step::OrdinaryInterrupted, Step::Data(b"ab"), Step::Eof], b"ab", 3);
    assert_safe_prefix(
        vec![
            Step::Data(b"ab"),
            Step::OrdinaryInterrupted,
            Step::Data(b"cd"),
            Step::Eof,
        ],
        b"abcd",
        4,
    );
    assert_safe_prefix(
        vec![
            Step::Data(b"ab"),
            Step::TypedInterrupted(TypedEffect::None),
            Step::Data(b"cd"),
            Step::Eof,
        ],
        b"abcd",
        4,
    );
    assert_safe_prefix(
        vec![
            Step::Data(b"ab"),
            Step::TypedInterrupted(TypedEffect::Unchanged),
            Step::Data(b"cd"),
            Step::Eof,
        ],
        b"abcd",
        4,
    );
}

#[test]
fn test_read_prefix_stops_on_typed_interruption_with_uncertain_or_applied_effect() {
    for effect in [
        FsEffectState::PartiallyApplied,
        FsEffectState::Applied,
        FsEffectState::Indeterminate,
    ] {
        let (filesystem, calls) = filesystem([
            Step::TypedInterrupted(TypedEffect::State(effect)),
            Step::Data(b"must not be read"),
            Step::Eof,
        ]);
        let path = Path::parse(REQUEST_PATH).expect("path");
        let error = filesystem
            .read_prefix(&path, ReadOptions::default(), 64)
            .expect_err("unsafe effect must stop immediately");
        assert_eq!(FsErrorKind::Interrupted, error.kind());
        assert_eq!(FsOperation::Read, error.operation());
        assert_eq!(Some(effect), error.effect_state());
        assert_eq!(Some(&path), error.path());
        assert_eq!(Some(PROVIDER_ID), error.provider());
        let mut source = Error::source(&error);
        let mut has_marker = false;
        while let Some(current) = source {
            has_marker |= current.is::<SourceMarker>();
            source = current.source();
        }
        assert!(has_marker, "typed source marker must survive the stream boundary");
        assert_eq!(1, calls.load_seq_cst());
    }
}

#[test]
fn test_read_prefix_preserves_typed_error_provider() {
    let (filesystem, calls) = filesystem([Step::TypedInterruptedFromCustomProvider]);
    let path = Path::parse(REQUEST_PATH).expect("path");
    let error = filesystem
        .read_prefix(&path, ReadOptions::default(), 64)
        .expect_err("typed error must be returned");
    assert_eq!(FsErrorKind::Interrupted, error.kind());
    assert_eq!(FsOperation::Read, error.operation());
    assert_eq!(Some(&path), error.path());
    assert_eq!(Some(CUSTOM_PROVIDER_ID), error.provider());
    assert_eq!(Some(FsEffectState::Applied), error.effect_state());
    assert!(source_contains::<SourceMarker>(&error));
    assert_eq!(1, calls.load_seq_cst());
}

#[test]
fn test_read_prefix_returns_non_interruption_error_without_retry() {
    let (filesystem, calls) = filesystem([Step::OrdinaryError, Step::Eof]);
    let path = Path::parse(REQUEST_PATH).expect("path");
    let error = filesystem
        .read_prefix(&path, ReadOptions::default(), 64)
        .expect_err("ordinary error must be returned");
    assert_eq!(FsErrorKind::Io, error.kind());
    assert_eq!(FsOperation::Read, error.operation());
    assert_eq!(Some(&path), error.path());
    assert_eq!(Some(PROVIDER_ID), error.provider());
    assert_eq!(None, error.effect_state());
    assert_eq!(
        io::ErrorKind::Other,
        error
            .source()
            .unwrap()
            .downcast_ref::<TransferError>()
            .unwrap()
            .raw_io_error()
            .unwrap()
            .kind()
    );
    assert_eq!(1, calls.load_seq_cst());
}

#[test]
fn test_read_prefix_limit_ends_without_extra_stream_probe() {
    let (filesystem, calls) = filesystem([Step::Data(b"abc"), Step::Eof]);
    let path = Path::parse(REQUEST_PATH).expect("path");
    let outcome = filesystem
        .read_prefix(&path, ReadOptions::default(), 3)
        .expect("prefix");
    assert_eq!(b"abc", outcome.bytes());
    assert_eq!(PrefixReadTermination::LimitReached, outcome.termination());
    assert_eq!(1, calls.load_seq_cst());
}
