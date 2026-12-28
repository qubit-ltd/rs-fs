// =============================================================================
//    Copyright (c) 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================
//! Bounded traversal of standard and transfer error sources.

use std::error::Error;
use std::io;

use qubit_io::TransferError;

use crate::error::source_scan::SourceScan;

/// Maximum number of error nodes inspected by one source traversal.
pub(crate) const SOURCE_BUDGET: usize = 64;

/// Visits each source node in cause order, stopping at the fixed node budget.
///
/// Transfer mirror causes are visited primary-first, then branch. Standard I/O
/// errors expose their direct payload before their fallback source accessor.
///
/// # Type Parameters
/// - `T`: Value returned when the visitor finds a matching source.
///
/// # Parameters
/// - `root`: First error node to inspect.
/// - `visit`: Returns a value for a matching source, or `None` to continue.
///
/// # Returns
/// The first visitor value, complete traversal, or exhausted traversal budget.
pub(crate) fn scan_sources<'a, T>(
    root: &'a (dyn Error + 'static),
    mut visit: impl FnMut(&'a (dyn Error + 'static)) -> Option<T>,
) -> SourceScan<T> {
    let mut pending = vec![root];
    let mut inspected = 0;
    while let Some(error) = pending.pop() {
        if inspected == SOURCE_BUDGET {
            return SourceScan::BudgetExhausted;
        }
        inspected += 1;
        if let Some(value) = visit(error) {
            return SourceScan::Found(value);
        }
        push_sources(error, &mut pending);
    }
    SourceScan::End
}

/// Adds the direct children of one error without recursive transfer accessors.
///
/// # Parameters
/// - `error`: Error whose direct causes are added to the pending stack.
/// - `pending`: Stack receiving causes in reverse visitation order.
fn push_sources<'a>(error: &'a (dyn Error + 'static), pending: &mut Vec<&'a (dyn Error + 'static)>) {
    if let Some(transfer) = error.downcast_ref::<TransferError>() {
        if let Some(branch) = transfer.branch_error() {
            pending.push(branch);
        }
        if let Some(primary) = transfer.primary_error() {
            pending.push(primary);
        } else if transfer.branch_error().is_none()
            && let Some(source) = error.source()
        {
            pending.push(source);
        }
    } else if let Some(io_error) = error.downcast_ref::<io::Error>() {
        if let Some(payload) = io_error.get_ref() {
            pending.push(payload);
        } else if let Some(source) = error.source() {
            pending.push(source);
        }
    } else if let Some(source) = error.source() {
        pending.push(source);
    }
}
