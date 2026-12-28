// =============================================================================
//    Copyright (c) 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================

//! Retry policy for recoverable synchronous stream interruptions.

use std::error::Error;
use std::io;

use qubit_io::ByteInput;
use qubit_io::Input;
use qubit_io::TransferError;
use qubit_io::TransferProgress;

use crate::error::FsEffectState;
use crate::error::FsError;
use crate::error::FsErrorKind;

/// Reports whether an interruption is safe to retry without losing effects.
///
/// Filesystem errors are retryable only when their effect state is absent or
/// explicitly unchanged; ordinary interrupted I/O errors are retryable.
///
/// # Parameters
/// - `error`: I/O failure whose retry safety is being classified.
///
/// # Returns
/// `true` only for an ordinary interrupted I/O error or a filesystem
/// interruption known to have no effect.
#[must_use]
fn retryable(error: &TransferError) -> bool {
    let TransferError::Io {
        cause,
        progress: TransferProgress::Exact(0),
    } = error
    else {
        return false;
    };
    if cause.kind() != io::ErrorKind::Interrupted || has_recovery_required_cause(cause) {
        return false;
    }
    if let Some(fs_error) = cause.get_ref().and_then(|source| source.downcast_ref::<FsError>()) {
        return fs_error.kind() == FsErrorKind::Interrupted
            && matches!(fs_error.effect_state(), None | Some(FsEffectState::Unchanged));
    }
    true
}

/// Detects structured recovery requirements nested under a direct I/O error.
///
/// # Parameters
/// - `error`: Direct I/O cause whose source chain is inspected.
///
/// # Returns
/// `true` when a nested transfer error requires stream reconciliation.
fn has_recovery_required_cause(error: &io::Error) -> bool {
    let mut current = error.get_ref().map(|source| source as &(dyn Error + 'static));
    while let Some(source) = current {
        if source
            .downcast_ref::<TransferError>()
            .is_some_and(|transfer| matches!(transfer, TransferError::RecoveryRequired { .. }))
        {
            return true;
        }
        current = if let Some(io_error) = source.downcast_ref::<io::Error>() {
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

/// Reads from `input`, retrying interruptions known not to have changed state.
///
/// `before_read` runs before each read attempt, including retries. An ordinary
/// I/O interruption is retried; a filesystem interruption is retried only when
/// its effect state is absent or explicitly unchanged. Other errors, including
/// filesystem interruptions with uncertain or applied effects, are returned
/// immediately.
///
/// # Type Parameters
/// - `I`: Byte-input implementation being read; unsized implementations are
///   accepted behind a reference.
///
/// # Parameters
///
/// * `input` is the byte input to read.
/// * `output` receives bytes read by the input.
/// * `before_read` performs per-attempt setup and can stop the operation by
///   returning an error.
///
/// # Returns
///
/// The number of bytes read, or zero when the input reaches end of stream.
///
/// # Errors
///
/// Returns an error from `before_read`, a non-retryable input error, or a
/// retryable input error after any later setup attempt fails.
pub(crate) fn read_retry_interrupted<I: ByteInput + ?Sized>(
    input: &mut I,
    output: &mut [u8],
    mut before_read: impl FnMut() -> io::Result<()>,
) -> Result<usize, TransferError> {
    loop {
        before_read().map_err(|error| TransferError::from_io(error, TransferProgress::Exact(0)))?;
        match Input::read(input, output) {
            Err(error) if retryable(&error) => {}
            result => return result,
        }
    }
}
