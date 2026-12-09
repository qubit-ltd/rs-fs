// =============================================================================
//    Copyright (c) 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================
//! Explicit cleanup authority for a rejected temp session.

use std::fmt::Debug;
use std::fmt::Formatter;
use std::fmt::Result as FmtResult;
use std::pin::Pin;

use crate::error::FsError;
use crate::error::FsErrorKind;
use crate::error::FsOperation;
use crate::error::FsResult;
use crate::error::RecoveryCleanupState;
use crate::facade::internal::RecoveryCleanupGuard;
use crate::path::Path;
use crate::spi::AsyncTempResourceSpi;
use crate::spi::SpiFuture;

/// Isolated cleanup ownership for a rejected temporary-resource session.
///
/// The facade returns this handle when an opened temporary session fails
/// identity, kind, or requested-location validation. Temporary creation may
/// also retain it after a provider-open failure when the provider's recoverable
/// SPI returns a partial-create session. The default bridge for legacy create
/// methods preserves those methods but cannot supply a partial-create session;
/// providers that can fail after creating a resource must override the
/// recoverable method to return cleanup authority.
///
/// This handle cannot write or publish. Cleanup acts only on resources owned by
/// its session, never on a diagnostic path. Explicit cleanup is the caller's
/// responsibility. Drop performs no cleanup or cancellation hook; retain this
/// handle until cleanup is confirmed.
///
/// # Examples
///
/// ```rust
/// use qubit_fs::error::OpenFailure;
/// use qubit_fs::error::RecoveryCleanupState;
/// use qubit_fs::temp::RejectedAsyncTempResource;
///
/// async fn inspect_rejected_open(
///     failure: &mut OpenFailure<RejectedAsyncTempResource>,
/// ) {
///     if let Some(recovery) = failure.recovery_mut() {
///         assert_eq!(recovery.cleanup_state(), RecoveryCleanupState::Pending);
///         let _ = recovery.cleanup_async().await;
///     }
/// }
/// ```
#[must_use = "explicitly clean or retain the isolated recovery session"]
pub struct RejectedAsyncTempResource {
    /// The actual provider session, retained independently of cleanup futures.
    session: Pin<Box<dyn AsyncTempResourceSpi>>,
    /// Last observed cleanup state, never a publication snapshot.
    state: RecoveryCleanupState,
    /// Trusted configured provider identifier.
    provider: Box<str>,
    /// Requested path, never the unvalidated provider identity.
    path: Option<Path>,
}
impl RejectedAsyncTempResource {
    /// Takes ownership of a rejected session and trusted request context.
    ///
    /// # Parameters
    /// - `session`: Rejected provider session retained for explicit cleanup.
    /// - `provider`: Configured provider identity trusted for error context.
    /// - `path`: Validated request path, when one is available.
    ///
    /// # Returns
    /// A recovery handle isolated from the failed open operation.
    pub(crate) fn new(session: Box<dyn AsyncTempResourceSpi>, provider: &str, path: Option<Path>) -> Self {
        Self {
            session: Box::into_pin(session),
            state: RecoveryCleanupState::Pending,
            provider: provider.into(),
            path,
        }
    }
    /// Returns cleanup progress; errors and cancellation do not release
    /// ownership.
    #[inline]
    #[must_use]
    pub const fn cleanup_state(&self) -> RecoveryCleanupState {
        self.state
    }

    /// Explicitly cleans resources actually owned by this isolated session.
    ///
    /// A failed attempt retains the session for explicit retry or
    /// reconciliation. Cleanup responsibility remains with the caller. No
    /// work occurs until polled. Dropping a polled,
    /// unfinished future records Indeterminate; dropping an unpolled future
    /// leaves the state unchanged.
    ///
    /// # Returns
    /// A future resolving after cleanup succeeds or returns a contextual error.
    ///
    /// # Errors
    /// Returns InvalidState after confirmed cleanup, or the contextual provider
    /// error without replacing the original opening failure.
    pub fn cleanup_async(&mut self) -> SpiFuture<'_, FsResult<()>> {
        Box::pin(async move {
            if self.state == RecoveryCleanupState::Completed {
                return Err(self.contextual_error(FsError::new(
                    FsErrorKind::InvalidState,
                    FsOperation::CleanupTemp,
                    "isolated session cleanup already completed",
                )));
            }
            let mut guard = RecoveryCleanupGuard::start(&mut self.state);
            let result = self.session.as_mut().cleanup().await;
            guard.finish(result.is_ok());
            drop(guard);
            result.map_err(|error| self.contextual_error(error))
        })
    }
    /// Adds only trusted request context to a cleanup error.
    ///
    /// # Parameters
    /// - `error`: Provider cleanup error to contextualize.
    ///
    /// # Returns
    /// The error with cleanup operation, validated path, and configured
    /// provider context.
    fn contextual_error(&self, error: FsError) -> FsError {
        error.with_trusted_cleanup_context(FsOperation::CleanupTemp, self.path.as_ref(), &self.provider)
    }
}
impl Debug for RejectedAsyncTempResource {
    /// Omits the session and unvalidated provider identity.
    ///
    /// # Parameters
    /// - `f`: Destination for the safe cleanup-state representation.
    ///
    /// # Returns
    /// `Ok(())` after writing the safe debug representation.
    ///
    /// # Errors
    /// Returns a formatting error if the formatter cannot accept the output.
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.debug_struct("RejectedAsyncTempResource")
            .field("cleanup_state", &self.state)
            .finish_non_exhaustive()
    }
}
