// =============================================================================
//    Copyright (c) 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================
//! Synchronous provider implementation contract.

use super::CopyAttempt;
use super::CopyDeclineReason;
use super::CopyRequest;
use super::CreateDirectoryRequest;
use super::CreateTempDirectoryRequest;
use super::CreateTempFileRequest;
use super::DeleteDirectoryRequest;
use super::DeleteFileRequest;
use super::ListRequest;
use super::OpenReaderRequest;
use super::OpenWriterRequest;
use super::OpenedDirectoryStream;
use super::OpenedRandomAccessReader;
use super::OpenedReader;
use super::OpenedTempDirectory;
use super::OpenedTempFile;
use super::OpenedWriter;
use super::ProviderProperties;
use super::RenameRequest;
use super::SpiCopyFailure;
use super::SpiRenameFailure;
use super::StatRequest;
use super::StatResponse;
use super::TempCreateFailure;
use crate::directory::CreateDirectoryOutcome;
use crate::directory::DeleteOutcome;
use crate::error::FsEffectState;
use crate::error::FsError;
use crate::error::FsErrorKind;
use crate::error::FsOperation;
use crate::error::FsResult;
use crate::rename::RenameFailureState;
use crate::rename::RenameOutcome;

/// Synchronous provider implementation contract.
///
/// # Examples
///
/// ```
/// use qubit_fs::spi::FileSystemSpi;
///
/// fn inspect_provider<T: FileSystemSpi>(provider: &T) {
///     let properties = provider.properties();
///     assert!(!properties.info().provider_id().is_empty());
/// }
/// ```
pub trait FileSystemSpi: Send + Sync {
    /// Returns one immutable property snapshot.
    ///
    /// # Returns
    /// The provider's immutable property snapshot.
    fn properties(&self) -> ProviderProperties;
    /// Reads metadata for a validated request.
    ///
    /// # Parameters
    /// - `request`: Facade-validated stat request.
    ///
    /// # Returns
    /// Path-bound provider metadata.
    ///
    /// # Errors
    /// Returns the provider lookup failure with filesystem context.
    fn stat(&self, request: StatRequest<'_>) -> FsResult<StatResponse>;
    /// Opens a directory stream.
    ///
    /// # Parameters
    /// - `request`: Facade-validated list request.
    ///
    /// # Returns
    /// An opened provider enumeration session.
    ///
    /// # Errors
    /// Returns the provider open failure with filesystem context.
    fn list(&self, request: ListRequest<'_>) -> FsResult<OpenedDirectoryStream> {
        Err(match request.scope().path() {
            Some(path) => unsupported(FsOperation::List, path),
            None => FsError::new(
                FsErrorKind::UnsupportedOperation,
                FsOperation::List,
                "provider operation is not supported",
            ),
        })
    }
    /// Opens a reader.
    ///
    /// # Parameters
    /// - `request`: Facade-validated reader request.
    ///
    /// # Returns
    /// An identity-bound provider reader.
    ///
    /// # Errors
    /// Returns the provider open failure with filesystem context.
    fn open_reader(&self, request: OpenReaderRequest<'_>) -> FsResult<OpenedReader> {
        Err(unsupported(FsOperation::OpenReader, request.path()))
    }
    /// Opens a complete object for provider-bound offset reads.
    ///
    /// Providers must retain one native object or immutable object version;
    /// they must not resolve the request path again during later reads. The
    /// default returns `UnsupportedOperation` without performing I/O.
    ///
    /// # Parameters
    /// - `request`: Facade-validated complete-resource read request, including
    ///   any caller version precondition.
    ///
    /// # Returns
    /// An envelope whose metadata was observed on the same object as its
    /// random-access session.
    ///
    /// # Errors
    /// Returns the provider open error with filesystem context, or the default
    /// `UnsupportedOperation` error when this provider has no implementation.
    fn open_random_access_reader(&self, request: OpenReaderRequest<'_>) -> FsResult<OpenedRandomAccessReader> {
        Err(unsupported(FsOperation::OpenReader, request.path()))
    }
    /// Opens a writer.
    ///
    /// An unsuccessful open must describe its external effects. Attach
    /// `FsEffectState::Unchanged` only when no mutation occurred and no cleanup
    /// responsibility remains. Missing evidence is conservatively indeterminate
    /// in aggregate operations, including an `AlreadyExists` skip request.
    ///
    /// # Parameters
    /// - `request`: Facade-validated writer request.
    ///
    /// # Returns
    /// An identity-bound provider writer.
    ///
    /// # Errors
    /// Returns the provider open failure with filesystem context.
    fn open_writer(&self, request: OpenWriterRequest<'_>) -> FsResult<OpenedWriter> {
        Err(unsupported(FsOperation::OpenWriter, request.path()).with_effect_state(FsEffectState::Unchanged))
    }
    /// Creates a directory.
    ///
    /// # Parameters
    /// - `request`: Facade-validated directory-creation request.
    ///
    /// # Returns
    /// The confirmed creation outcome.
    ///
    /// # Errors
    /// Returns the provider creation failure with filesystem context.
    fn create_directory(&self, request: CreateDirectoryRequest<'_>) -> FsResult<CreateDirectoryOutcome> {
        Err(unsupported(FsOperation::CreateDir, request.path()))
    }
    /// Deletes a file.
    ///
    /// # Parameters
    /// - `request`: Facade-validated file-deletion request.
    ///
    /// # Returns
    /// The confirmed deletion outcome.
    ///
    /// # Errors
    /// Returns the provider deletion failure with filesystem context.
    fn delete_file(&self, request: DeleteFileRequest<'_>) -> FsResult<DeleteOutcome> {
        Err(unsupported(FsOperation::Delete, request.path()))
    }
    /// Deletes a directory.
    ///
    /// # Parameters
    /// - `request`: Facade-validated directory-deletion request.
    ///
    /// # Returns
    /// The confirmed deletion outcome.
    ///
    /// # Errors
    /// Returns the provider deletion failure with filesystem context.
    fn delete_directory(&self, request: DeleteDirectoryRequest<'_>) -> FsResult<DeleteOutcome> {
        Err(unsupported(FsOperation::Delete, request.path()))
    }
    /// Attempts an optional provider copy primitive.
    ///
    /// Return [`CopyAttempt::Declined`] only if this attempt caused no external
    /// change and left no cleanup responsibility. If effects occurred or are
    /// uncertain, return [`SpiCopyFailure`] with the known state and
    /// statistics; the facade may stream-fallback only after a
    /// side-effect-free decline.
    ///
    /// A provider that completes a client-side streamed transfer internally
    /// must report [`crate::copy::CopyMethod::Native`].
    /// [`crate::copy::CopyMethod::Streamed`] is reserved for the facade-owned
    /// fallback and is rejected in completed outcomes; report `Clone`,
    /// `ServerSide`, or `Mixed` when those classifications describe the
    /// provider's actual strategy.
    ///
    /// # Parameters
    /// - `_request`: Facade-validated copy request.
    ///
    /// # Returns
    /// A completed outcome or a typed decline reason.
    ///
    /// # Errors
    /// Returns a typed failure preserving confirmed publication progress.
    #[inline]
    fn try_copy(&self, _request: CopyRequest<'_>) -> Result<CopyAttempt, SpiCopyFailure> {
        Ok(CopyAttempt::Declined(CopyDeclineReason::NotImplemented))
    }
    /// Renames a resource.
    ///
    /// # Parameters
    /// - `request`: Facade-validated rename request.
    ///
    /// # Returns
    /// The confirmed rename outcome.
    ///
    /// # Errors
    /// Returns a typed failure preserving confirmed rename progress.
    fn rename(&self, request: RenameRequest<'_>) -> Result<RenameOutcome, SpiRenameFailure> {
        Err(SpiRenameFailure::new(
            unsupported(FsOperation::Rename, request.source()).with_target(request.target().clone()),
            RenameFailureState::Unchanged,
        ))
    }
    /// Creates a temporary file.
    ///
    /// # Parameters
    /// - `request`: Validated temporary-file creation request.
    ///
    /// # Returns
    /// An identity-bound temporary-file session.
    ///
    /// # Errors
    /// Returns the provider creation failure with filesystem context.
    fn create_temp_file(&self, _request: CreateTempFileRequest) -> FsResult<OpenedTempFile> {
        Err(FsError::new(
            FsErrorKind::UnsupportedOperation,
            FsOperation::CreateTemp,
            "provider does not implement this operation",
        ))
    }
    /// Creates a temporary file while retaining cleanup authority on failure.
    ///
    /// The default bridge preserves providers implementing only
    /// [`Self::create_temp_file`]. Providers that can partially create a
    /// resource before failing may override this method and return its cleanup
    /// session in [`TempCreateFailure`].
    ///
    /// # Parameters
    /// - `request`: Validated temporary-file creation request.
    ///
    /// # Returns
    /// The opened temporary file.
    ///
    /// # Errors
    /// Returns the provider error and any cleanup session for a partial create.
    fn create_temp_file_recoverable(
        &self,
        request: CreateTempFileRequest,
    ) -> Result<OpenedTempFile, TempCreateFailure> {
        self.create_temp_file(request)
            .map_err(|error| TempCreateFailure::new(error, None))
    }
    /// Creates a temporary directory.
    ///
    /// # Parameters
    /// - `request`: Validated temporary-directory creation request.
    ///
    /// # Returns
    /// An identity-bound temporary-directory session.
    ///
    /// # Errors
    /// Returns the provider creation failure with filesystem context.
    fn create_temp_directory(&self, _request: CreateTempDirectoryRequest) -> FsResult<OpenedTempDirectory> {
        Err(FsError::new(
            FsErrorKind::UnsupportedOperation,
            FsOperation::CreateTemp,
            "provider does not implement this operation",
        ))
    }
    /// Creates a temporary directory while retaining cleanup authority on
    /// failure. The default bridge preserves providers implementing only
    /// [`Self::create_temp_directory`].
    ///
    /// # Parameters
    /// - `request`: Validated temporary-directory creation request.
    ///
    /// # Returns
    /// The opened temporary directory.
    ///
    /// # Errors
    /// Returns the provider error and any cleanup session for a partial create.
    fn create_temp_directory_recoverable(
        &self,
        request: CreateTempDirectoryRequest,
    ) -> Result<OpenedTempDirectory, TempCreateFailure> {
        self.create_temp_directory(request)
            .map_err(|error| TempCreateFailure::new(error, None))
    }
}

/// Builds a standard unsupported-operation error for a validated path request.
///
/// # Parameters
/// - `operation`: Provider operation that is not implemented.
/// - `path`: Validated path associated with the request.
///
/// # Returns
/// An unsupported-operation error carrying the path context.
fn unsupported(operation: FsOperation, path: &crate::path::Path) -> FsError {
    FsError::new(
        FsErrorKind::UnsupportedOperation,
        operation,
        "provider does not implement this operation",
    )
    .with_path(path.clone())
}
