// =============================================================================
//    Copyright (c) 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================
//! Validating synchronous filesystem facade.

use std::sync::Arc;

use qubit_operation::OperationScope;

use crate::FsEffectSlotPool;
use crate::FsMutationOperation;
use crate::FsOperation as ManagedFsOperation;
use crate::FsOwnedCopyRequest;
use crate::FsOwnedRenameRequest;
use crate::FsOwnedTreePublishRequest;
use crate::FsOwnedWriteRequest;
use crate::FsSubmitFailure;
use crate::copy::CopyAssessment;
use crate::copy::CopyFailure;
use crate::copy::CopyOperation;
use crate::copy::CopyOptions;
use crate::copy::CopyOutcome;
use crate::directory::CreateDirectoryOptions;
use crate::directory::CreateDirectoryOutcome;
use crate::directory::DeleteOptions;
use crate::directory::DeleteOutcome;
use crate::directory::DirectoryOperation;
use crate::directory::DirectoryStream;
use crate::directory::ListOptions;
use crate::directory::ListScope;
use crate::directory::TreePublishOutcome;
use crate::error::FsError;
use crate::error::FsErrorKind;
use crate::error::FsOperation;
use crate::error::FsResult;
use crate::error::OpenFailure;
use crate::error::OpenFailureStage;
use crate::execution::FsExecutionBinding;
use crate::execution::FsOwnedReadRequest;
use crate::facade::facade_core::FacadeCore;
use crate::metadata::FileKind;
use crate::metadata::FileMetadata;
use crate::metadata::FileSystemCapability;
use crate::metadata::FileSystemProperties;
use crate::metadata::OpenedFileInfo;
use crate::metadata::WriteOutcome;
use crate::path::Path;
use crate::read::FileReader;
use crate::read::PrefixReadOutcome;
use crate::read::RandomAccessReadPolicy;
use crate::read::RandomAccessReader;
use crate::read::ReadAllOptions;
use crate::read::ReadOperation;
use crate::read::ReadOptions;
use crate::rename::RenameFailure;
use crate::rename::RenameFailureState;
use crate::rename::RenameOptions;
use crate::rename::RenameOutcome;
use crate::rename::validate_rename_outcome;
use crate::spi::CreateDirectoryRequest;
use crate::spi::CreateTempDirectoryRequest;
use crate::spi::CreateTempFileRequest;
use crate::spi::DeleteDirectoryRequest;
use crate::spi::DeleteFileRequest;
use crate::spi::FileSystemSpi;
use crate::spi::ManagedFsMutationSpi;
use crate::spi::ManagedFsReadSpi;
use crate::spi::ManagedFsTreeSpi;
use crate::spi::OpenReaderRequest;
use crate::spi::OpenWriterRequest;
use crate::spi::ProviderOperation;
use crate::spi::RenameRequest;
use crate::spi::ResolvedCreateDirectoryOptions;
use crate::spi::ResolvedDeleteOptions;
use crate::spi::ResolvedReadOptions;
use crate::spi::ResolvedRenameOptions;
use crate::spi::ResolvedWriteOptions;
use crate::spi::StatRequest;
use crate::temp::PersistOptions;
use crate::temp::RejectedTempResource;
use crate::temp::TempDirectory;
use crate::temp::TempFile;
use crate::temp::TempOptions;
use crate::write::FileWriter;
use crate::write::RejectedWriter;
use crate::write::WriteAllFailure;
use crate::write::WriteOperation;
use crate::write::WriteOptions;

/// Application-facing synchronous filesystem facade. Its legacy direct
/// methods are non-managed; use the `*_in` methods to bind work to a parent
/// operation scope.
///
/// # Examples
///
/// Applications obtain their configured facade from a provider or registry
/// integration. The function below reads at most three bytes; the result may
/// be shorter when the file contains fewer bytes.
///
/// ```rust
/// use qubit_fs::{FileSystem, FsResult, Path};
/// use qubit_fs::read::ReadOptions;
///
/// fn read_report_prefix(filesystem: &FileSystem, path: &Path) -> FsResult<Vec<u8>> {
///     let prefix = filesystem.read_prefix(path, ReadOptions::default(), 3)?;
///     Ok(prefix.into_bytes())
/// }
/// ```
#[derive(Clone)]
pub struct FileSystem {
    /// Provider implementation receiving validated synchronous requests.
    spi: Arc<dyn FileSystemSpi>,
    /// Shared immutable state and deterministic preflight policy.
    core: Arc<FacadeCore>,
}

impl FileSystem {
    /// Constructs a facade and caches the provider's single validated property
    /// snapshot.
    ///
    /// # Type Parameters
    ///
    /// - `S`: Concrete provider SPI implementation type.
    ///
    /// # Parameters
    /// - `spi`: Provider implementation whose properties and operations back
    ///   the facade.
    ///
    /// # Returns
    /// The facade when the provider property snapshot is valid.
    ///
    /// # Errors
    /// Returns the provider property validation error when its snapshot is
    /// inconsistent.
    #[inline]
    pub fn from_spi<S>(spi: S) -> FsResult<Self>
    where
        S: FileSystemSpi + 'static,
    {
        Self::from_shared_spi(Arc::new(spi))
    }

    /// Constructs a facade from a shared provider implementation.
    ///
    /// # Parameters
    /// - `spi`: Shared provider implementation retained by the facade.
    ///
    /// # Returns
    /// The facade when the provider property snapshot is valid.
    ///
    /// # Errors
    /// Returns the provider property validation error when its snapshot is
    /// inconsistent.
    #[inline]
    pub fn from_shared_spi(spi: Arc<dyn FileSystemSpi>) -> FsResult<Self> {
        let core = FacadeCore::new(spi.properties())?;
        Ok(Self {
            spi,
            core: Arc::new(core),
        })
    }

    /// Submits a bounded managed read as a child of `parent`.
    ///
    /// Uses the explicit provider for managed preparation and provider-specific
    /// preflight; this facade does not use its own SPI or cached properties.
    /// The parent manager decides admission and owns the child. A parent stop
    /// propagates to the child, without proving provider effects were rolled
    /// back.
    ///
    /// # Parameters
    /// - `parent`: Active parent scope that owns the submitted child operation.
    /// - `provider`: Managed read provider receiving the owned request.
    /// - `path`: Logical path of the file to read.
    /// - `options`: Read bounds and consistency policy.
    ///
    /// # Returns
    /// A handle to the managed read child once it is accepted.
    ///
    /// # Errors
    /// Returns `FsSubmitFailure` with the original request when provider
    /// preparation or manager admission rejects the child, including when
    /// the parent is closed.
    #[inline]
    pub fn submit_read_all_in(
        &self,
        parent: &OperationScope,
        provider: &dyn ManagedFsReadSpi,
        path: Path,
        options: ReadAllOptions,
    ) -> Result<ManagedFsOperation<Vec<u8>>, FsSubmitFailure<FsOwnedReadRequest>> {
        FsExecutionBinding::new(parent.manager()).submit_read_all(provider, FsOwnedReadRequest { path, options })
    }

    /// Submits a managed write under the supplied parent operation scope.
    ///
    /// Uses the explicit provider for managed preparation and provider-specific
    /// preflight; this facade does not use its own SPI or cached properties.
    /// The parent manager decides admission and owns the child. A parent stop
    /// propagates to the child, without proving provider effects were rolled
    /// back.
    ///
    /// # Parameters
    /// - `parent`: Active parent scope that owns the submitted child operation.
    /// - `provider`: Managed mutation provider receiving the write request.
    /// - `request`: Destination, contents, and publication requirements.
    /// - `effects`: Slots used to observe mutation effects.
    ///
    /// # Returns
    /// A handle to the managed write child once it is accepted.
    ///
    /// # Errors
    /// Returns `FsSubmitFailure` with the original request when provider
    /// preparation or manager admission rejects the child, including when
    /// the parent is closed.
    #[inline]
    pub fn submit_write_in(
        &self,
        parent: &OperationScope,
        provider: &dyn ManagedFsMutationSpi,
        request: FsOwnedWriteRequest,
        effects: &FsEffectSlotPool,
    ) -> Result<FsMutationOperation<WriteOutcome>, FsSubmitFailure<FsOwnedWriteRequest>> {
        FsExecutionBinding::new(parent.manager()).submit_write(provider, request, effects)
    }

    /// Submits a managed copy under the supplied parent operation scope.
    ///
    /// Uses the explicit provider for managed preparation and provider-specific
    /// preflight; this facade does not use its own SPI or cached properties.
    /// The parent manager decides admission and owns the child. A parent stop
    /// propagates to the child, without proving provider effects were rolled
    /// back.
    ///
    /// # Parameters
    /// - `parent`: Active parent scope that owns the submitted child operation.
    /// - `provider`: Managed mutation provider receiving the copy request.
    /// - `request`: Source, destination, and copy policy.
    /// - `effects`: Slots used to observe mutation effects.
    ///
    /// # Returns
    /// A handle to the managed copy child once it is accepted.
    ///
    /// # Errors
    /// Returns `FsSubmitFailure` with the original request when provider
    /// preparation or manager admission rejects the child, including when
    /// the parent is closed.
    #[inline]
    pub fn submit_copy_in(
        &self,
        parent: &OperationScope,
        provider: &dyn ManagedFsMutationSpi,
        request: FsOwnedCopyRequest,
        effects: &FsEffectSlotPool,
    ) -> Result<FsMutationOperation<CopyOutcome>, FsSubmitFailure<FsOwnedCopyRequest>> {
        FsExecutionBinding::new(parent.manager()).submit_copy(provider, request, effects)
    }

    /// Submits a managed rename under the supplied parent operation scope.
    ///
    /// Uses the explicit provider for managed preparation and provider-specific
    /// preflight; this facade does not use its own SPI or cached properties.
    /// The parent manager decides admission and owns the child. A parent stop
    /// propagates to the child, without proving provider effects were rolled
    /// back.
    ///
    /// # Parameters
    /// - `parent`: Active parent scope that owns the submitted child operation.
    /// - `provider`: Managed mutation provider receiving the rename request.
    /// - `request`: Source, destination, and rename policy.
    /// - `effects`: Slots used to observe mutation effects.
    ///
    /// # Returns
    /// A handle to the managed rename child once it is accepted.
    ///
    /// # Errors
    /// Returns `FsSubmitFailure` with the original request when provider
    /// preparation or manager admission rejects the child, including when
    /// the parent is closed.
    #[inline]
    pub fn submit_rename_in(
        &self,
        parent: &OperationScope,
        provider: &dyn ManagedFsMutationSpi,
        request: FsOwnedRenameRequest,
        effects: &FsEffectSlotPool,
    ) -> Result<FsMutationOperation<RenameOutcome>, FsSubmitFailure<FsOwnedRenameRequest>> {
        FsExecutionBinding::new(parent.manager()).submit_rename(provider, request, effects)
    }

    /// Submits staged-tree publication under the supplied parent scope.
    ///
    /// Uses the explicit provider for managed preparation and provider-specific
    /// preflight; this facade does not use its own SPI or cached properties.
    /// The parent manager decides admission and owns the child. A parent stop
    /// propagates to the child, without proving provider effects were rolled
    /// back.
    ///
    /// # Parameters
    /// - `parent`: Active parent scope that owns the submitted child operation.
    /// - `provider`: Managed tree provider receiving the staged publication.
    /// - `request`: Staging/destination roots and validation/publication
    ///   policy.
    /// - `effects`: Slots used to observe mutation effects.
    ///
    /// # Returns
    /// A handle to the managed publication child once it is accepted.
    ///
    /// # Errors
    /// Returns `FsSubmitFailure` with the original request when provider
    /// preparation or manager admission rejects the child, including when
    /// the parent is closed.
    #[inline]
    pub fn submit_tree_publish_in(
        &self,
        parent: &OperationScope,
        provider: &dyn ManagedFsTreeSpi,
        request: FsOwnedTreePublishRequest,
        effects: &FsEffectSlotPool,
    ) -> Result<FsMutationOperation<TreePublishOutcome>, FsSubmitFailure<FsOwnedTreePublishRequest>> {
        FsExecutionBinding::new(parent.manager()).submit_tree_publish(provider, request, effects)
    }

    /// Returns the immutable property snapshot without provider I/O.
    ///
    /// # Returns
    /// The validated properties captured when this facade was constructed.
    #[inline]
    #[must_use]
    pub fn properties(&self) -> &FileSystemProperties {
        self.core.properties()
    }

    /// Assesses copy routes without performing provider I/O.
    ///
    /// # Parameters
    /// - `source`: Logical source path.
    /// - `target`: Logical destination path.
    /// - `options`: Copy policy to assess.
    ///
    /// # Returns
    /// The selected route and the first statically rejected fallback, when one
    /// exists.
    /// # Errors
    /// Returns the first path, options or capability, or same-path validation
    /// error, a [`FsErrorKind::ResourceLimitExceeded`](crate::error::FsErrorKind::ResourceLimitExceeded) error for a
    /// zero entry budget, or a requirement error when no provider or stream
    /// route can satisfy the request. Assessment is static and does not check
    /// the dynamic execution deadline.
    #[inline]
    pub fn assess_copy(&self, source: &Path, target: &Path, options: &CopyOptions) -> FsResult<CopyAssessment> {
        self.core.assess_copy(source, target, options)
    }

    /// Reads metadata after all local validation succeeds.
    ///
    /// # Parameters
    /// - `path`: Logical resource path to inspect.
    ///
    /// # Returns
    /// Metadata for the requested path after provider identity validation.
    /// # Errors
    /// Returns the provider or validation error when `path` is invalid, the
    /// provider cannot stat it, or the provider returns a mismatched path.
    pub fn stat(&self, path: &Path) -> FsResult<FileMetadata> {
        self.validate_path(path, FsOperation::Stat)?;
        let response = self
            .spi
            .stat(StatRequest::new(path, ()))
            .map_err(|error| self.enrich(error, path, FsOperation::Stat))?;
        if response.path() != path {
            return Err(self.contract_error(
                path,
                FsOperation::ValidateProviderOutcome,
                "provider returned metadata for a different path",
            ));
        }
        Ok(response.into_metadata())
    }

    /// Returns `false` only for an explicit not-found response.
    ///
    /// # Parameters
    /// - `path`: Logical resource path to check.
    ///
    /// # Returns
    /// `true` when metadata is returned, or `false` for an explicit not-found
    /// response.
    /// # Errors
    /// Returns the original filesystem error for validation, provider, or
    /// provider-contract failures other than `NotFound`.
    pub fn exists(&self, path: &Path) -> FsResult<bool> {
        match self.stat(path) {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == FsErrorKind::NotFound => Ok(false),
            Err(error) => Err(error.with_operation(FsOperation::Exists)),
        }
    }

    /// Copies `source` to `target` through an optional provider fast path and a
    /// safe stream fallback.
    ///
    /// # Parameters
    /// - `source`: Logical resource to copy.
    /// - `target`: Logical destination path.
    /// - `options`: Copy behavior and fallback policy.
    ///
    /// # Returns
    /// The confirmed copy outcome.
    /// # Errors
    /// Returns [`CopyFailure`] with a recovery state for path, option,
    /// capability, deadline, entry-budget, provider, fallback, or outcome
    /// validation failures. A zero entry budget returns
    /// [`FsErrorKind::ResourceLimitExceeded`](crate::error::FsErrorKind::ResourceLimitExceeded). A provider failure
    /// is never retried; only an explicit provider decline can select the
    /// facade's allowlisted fallback.
    #[allow(clippy::result_large_err)]
    pub fn copy(&self, source: &Path, target: &Path, options: CopyOptions) -> Result<CopyOutcome, CopyFailure> {
        CopyOperation::new(self, source, target, options).execute()
    }

    /// Renames one resource through exactly one provider rename primitive.
    ///
    /// # Parameters
    /// - `source`: Existing logical resource path.
    /// - `target`: Destination logical path.
    /// - `options`: Rename policy passed to the provider.
    ///
    /// # Returns
    /// The provider-confirmed rename outcome.
    /// # Errors
    /// Returns [`RenameFailure`] with the provider-confirmed transition state.
    /// This method never implements rename through copy and delete.
    pub fn rename(&self, source: &Path, target: &Path, options: RenameOptions) -> Result<RenameOutcome, RenameFailure> {
        if let Err(error) = self.rename_preflight(source, target, &options) {
            return Err(self.contextualize_rename_failure(
                RenameFailure::new(error, RenameFailureState::Unchanged),
                source,
                target,
            ));
        }
        match self.spi.rename(RenameRequest::new(
            source,
            target,
            ResolvedRenameOptions::new(options.clone()),
        )) {
            Ok(outcome) => match validate_rename_outcome(&outcome, &options, source, target) {
                Some(violation) => Err(RenameFailure::new(
                    self.contract_error(source, FsOperation::Rename, violation.message)
                        .with_target(target.clone()),
                    violation.state,
                )),
                None => Ok(outcome),
            },
            Err(failure) => {
                let (error, state) = failure.into_parts();
                Err(RenameFailure::new(
                    error.with_operation(FsOperation::Rename).with_missing_context(
                        source,
                        Some(target),
                        self.properties().info().provider_id(),
                    ),
                    state,
                ))
            }
        }
    }

    /// Opens a provider directory stream after local option validation.
    ///
    /// # Parameters
    /// - `scope`: Directory scope to enumerate.
    /// - `options`: Listing behavior and limits.
    ///
    /// # Returns
    /// A stream of validated directory entries.
    /// # Errors
    /// Returns an invalid-options, missing-capability, or provider error when
    /// the scope or options cannot be served.
    #[inline]
    pub fn list(&self, scope: &ListScope, options: ListOptions) -> FsResult<DirectoryStream> {
        DirectoryOperation::new(self).list(scope, options)
    }

    /// Opens a provider reader after local option validation.
    ///
    /// # Parameters
    /// - `path`: Logical file path to open.
    /// - `options`: Read range and behavior.
    ///
    /// # Returns
    /// A reader bound to the validated provider handle.
    /// # Errors
    /// Returns an invalid-path, unsupported-capability, provider, or
    /// provider-contract error when the reader cannot be opened safely.
    #[inline]
    pub fn open_reader(&self, path: &Path, options: ReadOptions) -> FsResult<FileReader> {
        self.open_reader_resolved(path, ResolvedReadOptions::new(options))
    }

    /// Opens a complete file for explicit-offset reads on one opened object.
    /// The observed length is an upper bound, not a content snapshot.
    ///
    /// # Parameters
    /// - `path`: Logical file path to open.
    /// - `options`: Read options. Only no offset or offset zero, no length, and
    ///   no checksum validation are accepted; version conditions are kept.
    ///
    /// # Returns
    /// A handle whose reads use the object opened by the provider.
    ///
    /// # Errors
    /// Returns path/option errors, missing read or operation errors, the
    /// provider open error, or a provider-contract error for mismatched
    /// identity, missing metadata, non-file kind, or unknown length.
    pub fn open_random_access_reader(&self, path: &Path, options: ReadOptions) -> FsResult<RandomAccessReader> {
        self.validate_path(path, FsOperation::OpenReader)?;
        RandomAccessReadPolicy::validate_open(&options).map_err(|e| self.enrich(e, path, FsOperation::OpenReader))?;
        RandomAccessReadPolicy::validate_capabilities(&options, self.properties().capabilities())
            .map_err(|e| self.enrich(e, path, FsOperation::OpenReader))?;
        self.require(FileSystemCapability::Read, FsOperation::OpenReader, path)?;
        if !self.core.provider_supports(ProviderOperation::OpenRandomAccessReader) {
            return Err(self.enrich(
                FsError::new(
                    FsErrorKind::UnsupportedOperation,
                    FsOperation::OpenReader,
                    "provider does not implement random-access sessions",
                ),
                path,
                FsOperation::OpenReader,
            ));
        }
        let opened = self
            .spi
            .open_random_access_reader(OpenReaderRequest::new(path, ResolvedReadOptions::new(options)))
            .map_err(|e| self.enrich(e, path, FsOperation::OpenReader))?;
        let (info, session) = opened.into_parts();
        self.validate_opened_info(&info, path)?;
        let len = RandomAccessReadPolicy::opened_len(info.metadata())
            .map_err(|e| self.enrich(e, path, FsOperation::OpenReader))?;
        Ok(RandomAccessReader::new(
            info,
            len,
            self.properties().limits().max_read_range_bytes(),
            self.properties().info().provider_id().to_owned(),
            session,
        ))
    }

    /// Opens a provider writer after local option validation.
    ///
    /// # Parameters
    /// - `path`: Logical file path to open for writing.
    /// - `options`: Write and publication behavior.
    ///
    /// # Returns
    /// The writer, or an `OpenFailure` retaining cleanup state when needed.
    /// # Errors
    /// Returns [`OpenFailure`] identifying preflight, provider-open, or
    /// provider-contract failure; a retained rejected writer is available when
    /// provider cleanup is required.
    pub fn open_writer(&self, path: &Path, options: WriteOptions) -> Result<FileWriter, OpenFailure<RejectedWriter>> {
        self.core
            .validate_write_request(path, &options)
            .map_err(|error| OpenFailure::new(error, OpenFailureStage::Preflight, None))?;
        let atomicity = options.atomicity();
        let durability = options.durability();
        let opened = self
            .spi
            .open_writer(OpenWriterRequest::new(path, ResolvedWriteOptions::new(options)))
            .map_err(|error| {
                OpenFailure::new(
                    self.enrich(error, path, FsOperation::OpenWriter),
                    OpenFailureStage::ProviderOpen,
                    None,
                )
            })?;
        let (info, session) = opened.into_parts();
        if let Err(error) = self.validate_opened_info(&info, path) {
            return Err(OpenFailure::new(
                error,
                OpenFailureStage::OutcomeValidation,
                Some(RejectedWriter::new(
                    session,
                    self.properties().info().provider_id(),
                    Some(path.clone()),
                )),
            ));
        }
        Ok(FileWriter::new(
            info,
            session,
            atomicity,
            durability,
            self.properties().info().provider_id(),
            self.properties().limits().max_write_bytes().maximum(),
        ))
    }

    /// Creates a temporary file and binds its provider session to this facade.
    ///
    /// # Parameters
    /// - `options`: Parent and naming policy for the temporary file.
    ///
    /// # Returns
    /// A temporary file handle bound to this facade.
    /// # Errors
    /// Returns [`OpenFailure`] when preflight, provider creation, or temporary
    /// identity validation fails; the recovery value may retain cleanup work.
    pub fn create_temp_file(&self, options: TempOptions) -> Result<TempFile, OpenFailure<RejectedTempResource>> {
        let parent = options.parent().cloned();
        self.core
            .validate_temp_parent(parent.as_ref())
            .map_err(|error| OpenFailure::new(error, OpenFailureStage::Preflight, None))?;
        self.core
            .require(FileSystemCapability::TempFile, FsOperation::CreateTemp, parent.as_ref())
            .map_err(|error| OpenFailure::new(error, OpenFailureStage::Preflight, None))?;
        let opened = self
            .spi
            .create_temp_file_recoverable(CreateTempFileRequest::new(options))
            .map_err(|failure| {
                let (error, session) = failure.into_parts();
                OpenFailure::new(
                    self.core.enrich(error, parent.as_ref(), FsOperation::CreateTemp),
                    OpenFailureStage::ProviderOpen,
                    session.map(|session| {
                        RejectedTempResource::new(session, self.properties().info().provider_id(), parent.clone())
                    }),
                )
            })?;
        let (info, session) = opened.into_parts();
        if let Err(cause) = self.validate_temp_info(&info, FileKind::File, parent.as_ref()) {
            let error = FsError::with_source(
                FsErrorKind::ProviderContractViolation,
                FsOperation::ValidateProviderOutcome,
                "provider returned an invalid temporary identity",
                cause,
            )
            .with_provider(self.properties().info().provider_id());
            let error = match parent.as_ref() {
                Some(path) => error.with_path(path.clone()),
                None => error,
            };
            return Err(OpenFailure::new(
                error,
                OpenFailureStage::OutcomeValidation,
                Some(RejectedTempResource::new(
                    session,
                    self.properties().info().provider_id(),
                    parent,
                )),
            ));
        }
        Ok(TempFile::new(self.clone(), info.path().clone(), session))
    }

    /// Creates a temporary directory and binds its provider session to this
    /// facade.
    ///
    /// # Parameters
    /// - `options`: Parent and naming policy for the temporary directory.
    ///
    /// # Returns
    /// A temporary directory handle bound to this facade.
    /// # Errors
    /// Returns [`OpenFailure`] when preflight, provider creation, or temporary
    /// identity validation fails; the recovery value may retain cleanup work.
    pub fn create_temp_directory(
        &self,
        options: TempOptions,
    ) -> Result<TempDirectory, OpenFailure<RejectedTempResource>> {
        let parent = options.parent().cloned();
        self.core
            .validate_temp_parent(parent.as_ref())
            .map_err(|error| OpenFailure::new(error, OpenFailureStage::Preflight, None))?;
        self.core
            .require(
                FileSystemCapability::TempDirectory,
                FsOperation::CreateTemp,
                parent.as_ref(),
            )
            .map_err(|error| OpenFailure::new(error, OpenFailureStage::Preflight, None))?;
        let opened = self
            .spi
            .create_temp_directory_recoverable(CreateTempDirectoryRequest::new(options))
            .map_err(|failure| {
                let (error, session) = failure.into_parts();
                OpenFailure::new(
                    self.core.enrich(error, parent.as_ref(), FsOperation::CreateTemp),
                    OpenFailureStage::ProviderOpen,
                    session.map(|session| {
                        RejectedTempResource::new(session, self.properties().info().provider_id(), parent.clone())
                    }),
                )
            })?;
        let (info, session) = opened.into_parts();
        if let Err(cause) = self.validate_temp_info(&info, FileKind::Directory, parent.as_ref()) {
            let error = FsError::with_source(
                FsErrorKind::ProviderContractViolation,
                FsOperation::ValidateProviderOutcome,
                "provider returned an invalid temporary identity",
                cause,
            )
            .with_provider(self.properties().info().provider_id());
            let error = match parent.as_ref() {
                Some(path) => error.with_path(path.clone()),
                None => error,
            };
            return Err(OpenFailure::new(
                error,
                OpenFailureStage::OutcomeValidation,
                Some(RejectedTempResource::new(
                    session,
                    self.properties().info().provider_id(),
                    parent,
                )),
            ));
        }
        Ok(TempDirectory::new(self.clone(), info.path().clone(), session))
    }

    /// Creates a directory after local path validation.
    ///
    /// # Parameters
    /// - `path`: Logical directory path to create.
    /// - `options`: Creation and parent handling policy.
    ///
    /// # Returns
    /// The provider-confirmed directory creation outcome.
    /// # Errors
    /// Returns an invalid-path, missing-capability, provider, or provider-
    /// contract error when the directory cannot be created as requested.
    pub fn create_directory(&self, path: &Path, options: CreateDirectoryOptions) -> FsResult<CreateDirectoryOutcome> {
        self.validate_path(path, FsOperation::CreateDir)?;
        self.require(FileSystemCapability::CreateDirectory, FsOperation::CreateDir, path)?;
        let exists_ok = options.exists_ok();
        let outcome = self
            .spi
            .create_directory(CreateDirectoryRequest::new(
                path,
                ResolvedCreateDirectoryOptions::new(options),
            ))
            .map_err(|error| self.enrich(error, path, FsOperation::CreateDir))?;
        if outcome.already_existed() && !exists_ok {
            return Err(self.contract_error(
                path,
                FsOperation::CreateDir,
                "provider accepted an existing directory without exists_ok",
            ));
        }
        Ok(outcome)
    }

    /// Deletes a file after local option validation.
    ///
    /// # Parameters
    /// - `path`: Logical file path to delete.
    /// - `options`: Deletion policy.
    ///
    /// # Returns
    /// The provider-confirmed deletion outcome.
    /// # Errors
    /// Returns an invalid-options, missing-capability, provider, or
    /// provider-contract error when deletion cannot be confirmed.
    #[inline]
    pub fn delete_file(&self, path: &Path, options: DeleteOptions) -> FsResult<DeleteOutcome> {
        self.delete(path, options, false)
    }

    /// Deletes a directory after local option validation.
    ///
    /// # Parameters
    /// - `path`: Logical directory path to delete.
    /// - `options`: Deletion policy.
    ///
    /// # Returns
    /// The provider-confirmed deletion outcome.
    /// # Errors
    /// Returns an invalid-options, missing-capability, provider, or
    /// provider-contract error when deletion cannot be confirmed.
    #[inline]
    pub fn delete_directory(&self, path: &Path, options: DeleteOptions) -> FsResult<DeleteOutcome> {
        self.delete(path, options, true)
    }

    /// Reads the window selected by `options` and returns at most `max_bytes`
    /// bytes from that window.
    ///
    /// `options` determines which resource window is opened. The byte budget
    /// applies to the contents of that selected window; this reads the entire
    /// resource only when `options` selects the entire resource. An empty
    /// selected window fits a zero-byte budget. To detect whether the selected
    /// window exceeds `max_bytes`, the read may consume one additional
    /// sentinel byte, but it never returns that byte. `usize::MAX` is rejected
    /// before provider I/O because its sentinel capacity cannot be represented.
    ///
    /// It bounds returned content, not total memory use or bytes fetched by a
    /// provider. The aggregate buffer grows fallibly and may temporarily
    /// coexist with its previous allocation.
    ///
    /// # Parameters
    /// - `path`: Logical file path to read.
    /// - `options`: Read range and behavior that determine the window whose
    ///   contents are read and checked against `max_bytes`.
    /// - `max_bytes`: Maximum number of selected-window content bytes returned;
    ///   one additional sentinel byte may be consumed to detect overflow.
    ///
    /// # Returns
    /// The complete selected-window contents when they fit within the byte
    /// cap. These are the complete resource contents only when `options`
    /// selects the entire resource.
    /// # Errors
    /// Returns `ResourceLimitExceeded` before I/O for `usize::MAX`, or after
    /// reading enough of the selected window to detect that its contents exceed
    /// `max_bytes`. Also returns a validation, reader, read, or
    /// buffer-allocation error.
    #[inline]
    pub fn read_all(&self, path: &Path, options: ReadOptions, max_bytes: usize) -> FsResult<Vec<u8>> {
        ReadOperation::new(self).read_all(path, options, max_bytes)
    }

    /// Reads at most max_bytes from a file without requiring a complete read.
    ///
    /// # Parameters
    /// - `path`: Logical file path to read.
    /// - `options`: Read range and behavior.
    /// - `max_bytes`: Maximum number of bytes to consume.
    ///
    /// # Returns
    /// The bytes read and the termination reason, which distinguishes end of
    /// file from reaching the byte limit.
    /// # Errors
    /// Returns the reader or read error when validation, opening, or bounded
    /// reading fails.
    #[inline]
    pub fn read_prefix(&self, path: &Path, options: ReadOptions, max_bytes: usize) -> FsResult<PrefixReadOutcome> {
        ReadOperation::new(self).read_prefix(path, options, max_bytes)
    }

    /// Writes all bytes and retains the writer if transfer or commit fails.
    ///
    /// # Parameters
    /// - `path`: Logical destination path.
    /// - `bytes`: Complete payload to write.
    /// - `options`: Write and publication behavior.
    ///
    /// # Returns
    /// The confirmed write outcome, or a failure retaining the writer and
    /// confirmed transfer state.
    /// # Errors
    /// Returns [`WriteAllFailure`] with the confirmed byte count and retained
    /// writer when validation, transfer, or publication fails.
    #[inline]
    pub fn write_all(&self, path: &Path, bytes: &[u8], options: WriteOptions) -> Result<WriteOutcome, WriteAllFailure> {
        WriteOperation::new(self).write_all(path, bytes, options)
    }

    /// Validates a write request without opening a provider session.
    ///
    /// # Parameters
    /// - `path`: Logical destination path to validate.
    /// - `options`: Write configuration checked against cached capabilities and
    ///   limits.
    ///
    /// # Returns
    /// `Ok(())` when the request is locally valid.
    ///
    /// # Errors
    /// Returns the path, option, capability, or limit validation error.
    #[inline]
    pub fn validate_write(&self, path: &Path, options: &WriteOptions) -> FsResult<()> {
        self.core.validate_write_request(path, options)
    }

    /// Returns shared deterministic facade policy to operation objects.
    ///
    /// # Returns
    /// The cached policy shared by internal operation objects.
    #[must_use]
    #[inline]
    pub(crate) fn core(&self) -> &FacadeCore {
        &self.core
    }

    /// Returns the synchronous provider implementation to operation objects.
    ///
    /// # Returns
    /// The provider implementation retained by this facade.
    #[must_use]
    #[inline]
    pub(crate) fn spi(&self) -> &dyn FileSystemSpi {
        self.spi.as_ref()
    }

    /// Opens a facade-validated reader with an internal resolved option hint.
    ///
    /// # Parameters
    /// - `path`: Logical file path to open.
    /// - `resolved`: Validated read options, including any internal hint.
    ///
    /// # Returns
    /// A reader bound to the validated provider handle.
    ///
    /// # Errors
    /// Returns a path, option, capability, provider, or provider-contract
    /// error when the reader cannot be opened safely.
    pub(crate) fn open_reader_resolved(&self, path: &Path, resolved: ResolvedReadOptions) -> FsResult<FileReader> {
        let options = resolved.options().clone();
        self.validate_path(path, FsOperation::OpenReader)?;
        options
            .validate_against(self.properties().capabilities())
            .map_err(|error| self.enrich(error, path, FsOperation::OpenReader))?;
        self.properties()
            .limits()
            .validate_read_range(path, options.length())
            .map_err(|error| self.enrich(error, path, FsOperation::OpenReader))?;
        self.require(FileSystemCapability::Read, FsOperation::OpenReader, path)?;
        let opened = self
            .spi
            .open_reader(OpenReaderRequest::new(path, resolved))
            .map_err(|error| self.enrich(error, path, FsOperation::OpenReader))?;
        let (info, reader) = opened.into_parts();
        self.validate_opened_info(&info, path)?;
        Ok(FileReader::new(info, reader))
    }

    /// Validates a temporary-resource persistence request before provider
    /// effects.
    ///
    /// This crate-visible preflight preserves source and target context before
    /// a temporary resource is handed to its provider.
    ///
    /// # Parameters
    /// - `source`: Temporary resource path.
    /// - `target`: Requested persistence destination.
    /// - `options`: Persistence behavior to validate.
    ///
    /// # Returns
    /// `Ok(())` when the paths and options pass local validation.
    ///
    /// # Errors
    /// Returns a path or option validation error with source and target
    /// context.
    pub(crate) fn preflight_temp_persist(
        &self,
        source: &Path,
        target: &Path,
        options: &PersistOptions,
    ) -> FsResult<()> {
        self.validate_path(source, FsOperation::PersistTemp).map_err(|error| {
            self.enrich(error, source, FsOperation::PersistTemp)
                .with_failure_path(source.clone())
                .with_path(source.clone())
                .with_target(target.clone())
        })?;
        self.validate_path(target, FsOperation::PersistTemp).map_err(|error| {
            self.enrich(error, source, FsOperation::PersistTemp)
                .with_failure_target(target.clone())
                .with_path(source.clone())
                .with_target(target.clone())
        })?;
        options
            .validate_against(self.properties().capabilities())
            .map_err(|error| {
                self.enrich(error, source, FsOperation::PersistTemp)
                    .with_target(target.clone())
            })?;
        Ok(())
    }

    /// Validates a provider-generated target reported by temporary keep.
    ///
    /// # Parameters
    /// - `source`: Temporary resource path used for error context.
    /// - `target`: Provider-reported destination path.
    ///
    /// # Returns
    /// `Ok(())` when the provider-reported target is a valid logical path.
    ///
    /// # Errors
    /// Returns a provider-contract error when the target path is invalid.
    pub(crate) fn validate_temp_keep_target(&self, source: &Path, target: &Path) -> FsResult<()> {
        self.validate_path(target, FsOperation::KeepTemp).map_err(|_| {
            self.contract_error(
                source,
                FsOperation::ValidateProviderOutcome,
                "provider returned a temporary keep target with an invalid logical path",
            )
            .with_target(target.clone())
        })
    }

    /// Validates and dispatches one deletion primitive.
    ///
    /// # Parameters
    /// - `path`: Logical target path.
    /// - `options`: Deletion policy.
    /// - `directory`: Whether to invoke the directory deletion primitive.
    ///
    /// # Returns
    /// The provider-confirmed deletion outcome.
    ///
    /// # Errors
    /// Returns validation, capability, provider, or provider-contract errors.
    fn delete(&self, path: &Path, options: DeleteOptions, directory: bool) -> FsResult<DeleteOutcome> {
        self.validate_path(path, FsOperation::Delete)?;
        options
            .validate_against(self.properties().capabilities())
            .map_err(|error| self.enrich(error, path, FsOperation::Delete))?;
        self.require(FileSystemCapability::Delete, FsOperation::Delete, path)?;
        let missing_ok = options.missing_ok();
        let outcome = if directory {
            self.spi
                .delete_directory(DeleteDirectoryRequest::new(path, ResolvedDeleteOptions::new(options)))
        } else {
            self.spi
                .delete_file(DeleteFileRequest::new(path, ResolvedDeleteOptions::new(options)))
        }
        .map_err(|error| self.enrich(error, path, FsOperation::Delete))?;
        if outcome.already_missing() && !missing_ok {
            return Err(self.contract_error(
                path,
                FsOperation::Delete,
                "provider accepted a missing target without missing_ok",
            ));
        }
        Ok(outcome)
    }

    /// Performs validation before the single rename provider call.
    ///
    /// # Parameters
    /// - `source`: Existing logical resource path.
    /// - `target`: Requested destination path.
    /// - `options`: Rename policy.
    ///
    /// # Returns
    /// `Ok(())` when the request passes local validation.
    ///
    /// # Errors
    /// Returns a path, option, capability, or same-path validation error.
    fn rename_preflight(&self, source: &Path, target: &Path, options: &RenameOptions) -> FsResult<()> {
        self.validate_path(source, FsOperation::Rename)?;
        self.validate_path(target, FsOperation::Rename)?;
        options
            .validate_against(self.properties().capabilities())
            .map_err(|error| {
                self.enrich(error, source, FsOperation::Rename)
                    .with_target(target.clone())
            })?;
        self.require(FileSystemCapability::Rename, FsOperation::Rename, source)?;
        if source == target {
            return Err(FsError::new(
                FsErrorKind::InvalidOptions,
                FsOperation::Rename,
                "rename source and target must differ",
            )
            .with_path(source.clone())
            .with_target(target.clone()));
        }
        Ok(())
    }

    /// Adds source, target, and provider facts required by public rename
    /// failures.
    ///
    /// # Parameters
    /// - `failure`: Rename failure to enrich.
    /// - `source`: Original source path.
    /// - `target`: Requested destination path.
    ///
    /// # Returns
    /// The failure with missing source, target, and provider context filled.
    fn contextualize_rename_failure(&self, failure: RenameFailure, source: &Path, target: &Path) -> RenameFailure {
        let (error, state) = failure.into_parts();
        RenameFailure::new(
            error.with_missing_context(source, Some(target), self.properties().info().provider_id()),
            state,
        )
    }

    /// Validates a path against the cached provider snapshot before I/O.
    ///
    /// # Parameters
    /// - `path`: Logical resource path to validate.
    /// - `operation`: Operation associated with validation errors.
    ///
    /// # Returns
    /// `Ok(())` when the path is valid for this provider.
    ///
    /// # Errors
    /// Returns the path validation error.
    fn validate_path(&self, path: &Path, operation: FsOperation) -> FsResult<()> {
        self.core.validate_path(path, operation)
    }

    /// Requires an advertised capability before I/O.
    ///
    /// # Parameters
    /// - `capability`: Capability required by the operation.
    /// - `operation`: Operation associated with a missing-capability error.
    /// - `path`: Logical resource path included in error context.
    ///
    /// # Returns
    /// `Ok(())` when the provider advertises the capability.
    ///
    /// # Errors
    /// Returns a missing-capability error when the provider lacks it.
    fn require(&self, capability: FileSystemCapability, operation: FsOperation, path: &Path) -> FsResult<()> {
        self.core.require(capability, operation, Some(path))
    }

    /// Adds missing public error context to a provider error.
    ///
    /// # Parameters
    /// - `error`: Provider error to enrich.
    /// - `path`: Logical resource path associated with the error.
    /// - `operation`: Operation associated with the error.
    ///
    /// # Returns
    /// The error with missing path, operation, and provider context filled.
    fn enrich(&self, error: FsError, path: &Path, operation: FsOperation) -> FsError {
        self.core.enrich(error, Some(path), operation)
    }

    /// Builds a provider-contract error for an invalid outcome.
    ///
    /// # Parameters
    /// - `path`: Path associated with the invalid outcome.
    /// - `operation`: Operation that produced the outcome.
    /// - `message`: Description of the provider contract violation.
    ///
    /// # Returns
    /// A provider-contract error containing the supplied context.
    fn contract_error(&self, path: &Path, operation: FsOperation, message: &str) -> FsError {
        self.core.contract_error(path, operation, message)
    }

    /// Validates the identity the provider attached to an opened file handle.
    ///
    /// # Parameters
    /// - `info`: Provider-reported opened-file identity.
    /// - `path`: Requested logical resource path.
    ///
    /// # Returns
    /// `Ok(())` when filesystem and path identities match.
    ///
    /// # Errors
    /// Returns a provider-contract error when either identity differs.
    fn validate_opened_info(&self, info: &OpenedFileInfo, path: &Path) -> FsResult<()> {
        self.core.validate_opened_info(info, path)
    }

    /// Validates the filesystem identity captured for a newly-created temporary
    /// resource.
    ///
    /// # Parameters
    /// - `info`: Provider-reported temporary-resource identity.
    /// - `expected_kind`: Resource kind requested from the provider.
    ///
    /// # Returns
    /// `Ok(())` when filesystem, path, and resource kind are valid.
    ///
    /// # Errors
    /// Returns a provider-contract error when any identity is inconsistent.
    fn validate_temp_info(
        &self,
        info: &OpenedFileInfo,
        expected_kind: FileKind,
        requested_parent: Option<&Path>,
    ) -> FsResult<()> {
        self.core.validate_temp_info(info, expected_kind, requested_parent)
    }
}
