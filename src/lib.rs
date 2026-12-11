// =============================================================================
//    Copyright (c) 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================
//! # Qubit FS
//!
//! Provider-neutral synchronous and asynchronous filesystem abstraction.
//!
//! This crate defines filesystem properties and operation traits, explicit
//! file handles over [`qubit_io`] streams, distinct URI and provider-local path
//! models, typed capabilities and outcomes, recoverable writer and temporary
//! resource lifecycles. Runtime provider discovery and SPI integration live in
//! the companion `qubit-fs-registry` crate. This crate contains no concrete
//! storage backend and binds to no asynchronous runtime.
//!
//! ## Addressing a resource
//!
//! ```rust
//! use qubit_fs::Path;
//!
//! let path = Path::parse("/reports/2026/summary.csv")?;
//! assert!(path.is_absolute());
//! # Ok::<(), qubit_fs::FsError>(())
//! ```
//!
//! ## Synchronous and asynchronous path validation
//!
//! A facade validates paths against its provider's declared constraints before
//! dispatch. This executable example checks that both facades reject a relative
//! path for an absolute-only filesystem without calling the provider.
//!
//! ```rust
//! use std::sync::Arc;
//! use std::sync::atomic::AtomicUsize;
//! use std::sync::atomic::Ordering;
//!
//! use qubit_fs::FileSystem;
//! use qubit_fs::FsError;
//! use qubit_fs::FsResult;
//! use qubit_fs::Path;
//! use qubit_fs::error::FsErrorKind;
//! use qubit_fs::metadata::FileSystemCapabilities;
//! use qubit_fs::metadata::FileSystemId;
//! use qubit_fs::metadata::FileSystemInfo;
//! use qubit_fs::metadata::FileSystemLimits;
//! use qubit_fs::metadata::SymlinkPolicy;
//! use qubit_fs::path::PathConstraints;
//! use qubit_fs::path::PathSemantics;
//! use qubit_fs::spi::FileSystemSpi;
//! use qubit_fs::spi::ProviderOperation;
//! use qubit_fs::spi::ProviderOperations;
//! use qubit_fs::spi::ProviderProperties;
//! use qubit_fs::spi::StatRequest;
//! use qubit_fs::spi::StatResponse;
//!
//! struct Provider(Arc<AtomicUsize>);
//!
//! fn properties() -> ProviderProperties {
//!     ProviderProperties::new(
//!         FileSystemInfo::new(
//!             FileSystemId::new("docs").expect("valid filesystem id"),
//!             "docs",
//!             PathSemantics::Hierarchical,
//!         ),
//!         ProviderOperations::new().with(ProviderOperation::Stat),
//!         FileSystemCapabilities::new(),
//!         FileSystemLimits::unknown(),
//!         PathConstraints::absolute(),
//!         SymlinkPolicy::Reject,
//!     )
//!     .expect("valid provider properties")
//! }
//!
//! impl FileSystemSpi for Provider {
//!     fn properties(&self) -> ProviderProperties {
//!         properties()
//!     }
//!
//!     fn stat(&self, _request: StatRequest<'_>) -> FsResult<StatResponse> {
//!         self.0.fetch_add(1, Ordering::SeqCst);
//!         Err(FsError::new(
//!             FsErrorKind::UnsupportedOperation,
//!             qubit_fs::error::FsOperation::Stat,
//!             "unexpected provider dispatch",
//!         ))
//!     }
//! }
//!
//! let calls = Arc::new(AtomicUsize::new(0));
//! let filesystem = FileSystem::from_spi(Provider(Arc::clone(&calls)))
//!     .expect("valid facade");
//! let relative = Path::parse("report.txt").expect("valid logical path");
//! let error = filesystem.stat(&relative).expect_err("relative path rejected");
//! assert_eq!(FsErrorKind::InvalidPath, error.kind());
//! assert_eq!(0, calls.load(Ordering::SeqCst));
//!
//! #[cfg(feature = "async")]
//! {
//!     use std::future::Future;
//!     use std::pin::pin;
//!     use std::task::Context;
//!     use std::task::Poll;
//!
//!     use qubit_fs::AsyncFileSystem;
//!     use qubit_fs::spi::AsyncFileSystemSpi;
//!     use qubit_fs::spi::SpiFuture;
//!
//!     impl AsyncFileSystemSpi for Provider {
//!         fn properties(&self) -> ProviderProperties {
//!             properties()
//!         }
//!
//!         fn stat<'a>(
//!             &'a self,
//!             _request: StatRequest<'a>,
//!         ) -> SpiFuture<'a, FsResult<StatResponse>> {
//!             Box::pin(async move {
//!                 self.0.fetch_add(1, Ordering::SeqCst);
//!                 Err(FsError::new(
//!                     FsErrorKind::UnsupportedOperation,
//!                     qubit_fs::error::FsOperation::Stat,
//!                     "unexpected provider dispatch",
//!                 ))
//!             })
//!         }
//!     }
//!
//!     let calls = Arc::new(AtomicUsize::new(0));
//!     let filesystem = AsyncFileSystem::from_spi(Provider(Arc::clone(&calls)))
//!         .expect("valid facade");
//!     let mut operation = pin!(filesystem.stat(&relative));
//!     let mut context = Context::from_waker(std::task::Waker::noop());
//!     let Poll::Ready(Err(error)) = operation.as_mut().poll(&mut context) else {
//!         panic!("relative path validation should complete immediately")
//!     };
//!     assert_eq!(FsErrorKind::InvalidPath, error.kind());
//!     assert_eq!(0, calls.load(Ordering::SeqCst));
//! }
//! ```
//!
//! Application code uses the concrete facades and their handles. Provider
//! contracts are available only under [`spi`]. Legacy resource wrappers and
//! provider-local path values are not public API.
//!
//! ```compile_fail
//! use qubit_fs::FileResource;
//! ```
//!
//! ```compile_fail
//! use qubit_fs::FsPath;
//! ```
//!
//! ```compile_fail
//! use qubit_fs::FileSystemSpi;
//! ```
//!
//! ```compile_fail
//! use qubit_fs::temp::TempFileOptions;
//! ```
//!
//! ```compile_fail
//! use qubit_fs::temp::TempDirOptions;
//! ```
//!
//! ```compile_fail
//! use qubit_fs::TempDirectoryOptions;
//! ```
//!
//! ```compile_fail
//! use qubit_fs::rustdoc_provider;
//! ```

#![deny(missing_docs)]

#[cfg(test)]
mod tests;

#[cfg(feature = "async")]
mod async_file_system;
pub mod copy;
pub mod directory;
pub mod error;
pub mod execution;
mod facade;
mod file_system;
mod file_system_properties;
pub mod metadata;
pub mod path;
mod path_constraints;
mod path_form;
pub mod read;
pub mod rename;
pub mod spi;
pub mod temp;
mod uri;
pub mod write;
#[cfg(feature = "async")]
pub use async_file_system::AsyncFileSystem;
pub use error::FsEffectState;
pub use error::FsError;
pub use error::FsResult;
pub use execution::AsyncFsMutationOperation;
pub use execution::AsyncFsOperation;
pub use execution::FsEffectCapacityError;
pub use execution::FsEffectFact;
pub use execution::FsEffectObservationError;
pub use execution::FsEffectObserver;
pub use execution::FsEffectReservation;
pub use execution::FsEffectSlotPool;
pub use execution::FsEffectSnapshot;
pub use execution::FsEffectWait;
pub use execution::FsExecutionBinding;
pub use execution::FsMutationOperation;
pub use execution::FsOperation;
pub use execution::FsOperationFailure;
pub use execution::FsOperationFailureKind;
pub use execution::FsOwnedCopyRequest;
pub use execution::FsOwnedReadRequest;
pub use execution::FsOwnedRenameRequest;
pub use execution::FsOwnedTreePublishRequest;
pub use execution::FsOwnedWriteRequest;
pub use execution::FsPrepareFailure;
pub use execution::FsPrepareFailureKind;
pub use execution::FsSubmitFailure;
pub use file_system::FileSystem;
pub use path::Path;
pub use read::ConsistentReadOutcome;
pub use read::ReadAllOptions;
pub use read::ReadConsistencyPolicy;
