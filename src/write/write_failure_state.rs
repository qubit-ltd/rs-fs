// =============================================================================
//    Copyright (c) 2025 - 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================
//! Recovery states for failed synchronous writes.

/// Provider-confirmed recovery state when a write commit fails.
///
/// # Examples
///
/// ```rust
/// use qubit_fs::write::WriteFailureState;
///
/// let state = WriteFailureState::RetryableNotPublished;
/// match state {
///     WriteFailureState::RetryableNotPublished => println!("retry the commit"),
///     WriteFailureState::NotPublished => println!("preserve /report; clean only retained writer resources"),
///     WriteFailureState::Published => println!("preserve the published target; clean up only the session or staging resources"),
///     WriteFailureState::Indeterminate => println!("resolve publication status"),
/// }
/// ```
///
/// `NotPublished` means the failed operation did not publish the destination.
/// For a staged replacement of an existing `/report`, that old target remains
/// intact. If the failure retains a writer, clean up only the session or
/// staging data still owned by that writer; never remove `/report` to clean up
/// the failed replacement. `Published` means the destination must be
/// preserved; do not retry publication as though it had failed. Successful
/// cleanup does not roll back a published target.
///
/// # Recovering a failed replacement
///
/// The recovery handle is the cleanup authority for resources still owned by
/// the writer. The failure state is a snapshot and is not changed by aborting
/// that writer.
///
/// ```rust
/// use qubit_fs::error::FsResult;
/// use qubit_fs::write::{WriteAllFailure, WriteFailureState, WriterRecovery};
///
/// fn clean_up_failed_replacement(failure: &mut WriteAllFailure) -> FsResult<()> {
///     if failure.state() != WriteFailureState::NotPublished {
///         return Ok(());
///     }
///
///     if let Some(recovery) = failure.recovery_mut() {
///         match recovery {
///             WriterRecovery::Opened(writer) => {
///                 writer.abort()?;
///             }
///             WriterRecovery::Rejected(writer) => {
///                 writer.abort()?;
///             }
///         }
///     }
///     Ok(())
/// }
/// ```
#[must_use]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WriteFailureState {
    /// Publication can be retried using the retained session.
    RetryableNotPublished,
    /// The failed operation did not publish the target. An existing target,
    /// such as the old `/report` in a staged replacement, remains intact. If a
    /// writer is retained, callers may clean up only its still-owned session
    /// or staging resources through that writer; target-path deletion is not
    /// cleanup.
    NotPublished,
    /// The target was published and must be preserved. Only cleanup of a
    /// retained writer's still-owned session or staging resources remains.
    Published,
    /// The provider cannot determine whether publication occurred.
    Indeterminate,
}
