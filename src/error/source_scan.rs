// =============================================================================
//    Copyright (c) 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================
//! Result of bounded error-source traversal.

/// Result of visiting an error-source tree within the configured node budget.
///
/// # Type Parameters
/// - `T`: Value returned by the visitor when it finds a matching source.
pub(crate) enum SourceScan<T> {
    /// A visitor returned a value before traversal completed.
    Found(
        /// Value returned by the visitor for the first matching source.
        T,
    ),
    /// The entire reachable source tree ended within the budget.
    End,
    /// More source nodes remained after the budget was consumed.
    BudgetExhausted,
}
