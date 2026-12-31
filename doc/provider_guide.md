# Provider implementation guide

[中文版本](provider_guide.zh_CN.md)

This guide targets `qubit-fs` ^0.6 provider authors. It explains the smallest
provider that can be trusted by the `FileSystem` facade, and the checks to run
before publishing an adapter. Legacy direct-facade contracts remain
non-managed; the final section describes the ^0.6 managed SPI. It is not a
backend tutorial, a credential manager, or a promise that every backend
supports every operation.

## 1. Facade and SPI trust boundary

Applications call `FileSystem` (or `AsyncFileSystem`); providers implement
`FileSystemSpi` under `qubit_fs::spi`. `ProviderProperties` is the provider's
declaration. The facade validates that declaration and exposes the resulting
`FileSystemProperties` view to applications. Keep the declaration immutable and
return a clone of the cached value from `properties()`.

## 2. Cache `ProviderProperties`

Construct and validate `ProviderProperties` once during provider construction.
Do not reconstruct it on every call or use `expect` to defer validation. The
`provider-minimal` fixture below demonstrates this ownership model.

## 3. Declare only what is implemented

`ProviderOperations` lists operations the provider actually implements;
`FileSystemCapabilities` describes stronger semantic guarantees. A provider
must not advertise an operation or capability merely because its backend has a
similar primitive. Start with the minimum declaration and add a contract test
for every addition.

## 4. Capability dependency strength

Capabilities have `Conditional` and `Guaranteed` support strengths. A
`Conditional` derived capability requires its base capability to be supported;
a `Guaranteed` derived capability requires the base capability to be
`Guaranteed`. A missing base is not the only inconsistency: a conditional base
is also insufficient for a guaranteed derived capability. The
`missing_dependency()` result reports the first absent or insufficient base,
and the facade rejects inconsistent declarations before use.

## 5. A complete minimal provider

The following provider exposes one read-only health resource. The documentation
checker compares this snippet with its checked-in example source; that text
comparison does not compile or run it. It intentionally implements only
the declared sequential `OpenReader` operation; random access remains optional
and the SPI default reports `UnsupportedOperation`.

<!-- example: provider-minimal -->
```rust
use std::io::Cursor;

use qubit_fs::FileSystem;
use qubit_fs::FsError;
use qubit_fs::FsResult;
use qubit_fs::Path;
use qubit_fs::error::FsErrorKind;
use qubit_fs::error::FsOperation;
use qubit_fs::metadata::FileKind;
use qubit_fs::metadata::FileMetadata;
use qubit_fs::metadata::FileSystemCapabilities;
use qubit_fs::metadata::FileSystemCapability;
use qubit_fs::metadata::FileSystemId;
use qubit_fs::metadata::FileSystemInfo;
use qubit_fs::metadata::FileSystemLimits;
use qubit_fs::metadata::OpenedFileInfo;
use qubit_fs::metadata::SymlinkPolicy;
use qubit_fs::path::PathConstraints;
use qubit_fs::path::PathSemantics;
use qubit_fs::read::ReadOptions;
use qubit_fs::spi::FileSystemSpi;
use qubit_fs::spi::OpenReaderRequest;
use qubit_fs::spi::OpenedReader;
use qubit_fs::spi::ProviderOperation;
use qubit_fs::spi::ProviderOperations;
use qubit_fs::spi::ProviderProperties;
use qubit_fs::spi::StatRequest;
use qubit_fs::spi::StatResponse;

/// A minimal synchronous provider that serves a single health resource.
///
/// The provider reports `/health` as a two-byte file containing `ok` and
/// rejects every other path.
///
/// # Examples
///
/// ```
/// use qubit_fs::FileSystem;
/// use qubit_fs::FsResult;
/// use qubit_fs::Path;
/// use qubit_fs::read::ReadOptions;
/// use qubit_fs_documentation_examples::provider_minimal::HealthProvider;
///
/// fn main() -> FsResult<()> {
///     let filesystem = FileSystem::from_spi(HealthProvider::new()?)?;
///     let body = filesystem.read_all(&Path::parse("/health")?, ReadOptions::default(), 16)?;
///     assert_eq!(body, b"ok");
///     Ok(())
/// }
/// ```
pub struct HealthProvider {
    /// Properties advertised to the filesystem when this provider is mounted.
    properties: ProviderProperties,
}

impl HealthProvider {
    /// Creates a provider configured to serve `/health`.
    ///
    /// # Returns
    ///
    /// A provider with the required stat and reader operations enabled.
    ///
    /// # Errors
    ///
    /// Returns an error if the filesystem identity or provider properties are
    /// invalid.
    pub fn new() -> FsResult<Self> {
        let id = FileSystemId::new("docs-health")?;
        let properties = ProviderProperties::new(
            FileSystemInfo::new(id, "docs-health", PathSemantics::Hierarchical),
            ProviderOperations::new()
                .with(ProviderOperation::Stat)
                .with(ProviderOperation::OpenReader),
            FileSystemCapabilities::new().with_guaranteed(FileSystemCapability::Read),
            FileSystemLimits::unknown(),
            PathConstraints::absolute(),
            SymlinkPolicy::Reject,
        )?;
        Ok(Self { properties })
    }

    /// Rejects paths other than the single resource served by this provider.
    ///
    /// # Parameters
    ///
    /// - `path`: The requested logical path.
    /// - `operation`: The provider operation being attempted.
    ///
    /// # Returns
    ///
    /// Returns `Ok(())` for `/health`.
    ///
    /// # Errors
    ///
    /// Returns a `NotFound` error for any path other than `/health`, preserving
    /// the rejected path and requested operation in the error context.
    fn validate_path(path: &Path, operation: FsOperation) -> FsResult<()> {
        if path.as_str() == "/health" {
            Ok(())
        } else {
            Err(FsError::new(FsErrorKind::NotFound, operation, "health resource not found").with_path(path.clone()))
        }
    }
}

impl FileSystemSpi for HealthProvider {
    /// Returns a clone of the provider properties used when it was created.
    ///
    /// # Returns
    ///
    /// The immutable provider property snapshot.
    fn properties(&self) -> ProviderProperties {
        self.properties.clone()
    }

    /// Reports `/health` as a two-byte regular file.
    ///
    /// # Parameters
    ///
    /// - `request`: The validated request containing the path to inspect.
    ///
    /// # Returns
    ///
    /// Metadata identifying `/health` as a two-byte regular file.
    ///
    /// # Errors
    ///
    /// Returns `NotFound` when the request targets a path other than `/health`.
    fn stat(&self, request: StatRequest<'_>) -> FsResult<StatResponse> {
        Self::validate_path(request.path(), FsOperation::Stat)?;
        Ok(StatResponse::new(
            request.path().clone(),
            FileMetadata::new(FileKind::File).with_len(Some(2)),
        ))
    }

    /// Opens `/health` as a reader over the bytes `ok`.
    ///
    /// # Parameters
    ///
    /// - `request`: The validated request containing the path to open.
    ///
    /// # Returns
    ///
    /// A reader bound to this provider's filesystem identity and `/health`.
    ///
    /// # Errors
    ///
    /// Returns `NotFound` when the request targets a path other than `/health`.
    fn open_reader(&self, request: OpenReaderRequest<'_>) -> FsResult<OpenedReader> {
        Self::validate_path(request.path(), FsOperation::OpenReader)?;
        Ok(OpenedReader::new(
            OpenedFileInfo::new(self.properties.info().id().clone(), request.path().clone()),
            Box::new(Cursor::new(b"ok".to_vec())),
        ))
    }
}

/// Mounts the minimal provider and reads its `/health` resource.
///
/// # Returns
///
/// Returns the resource bytes, which are `ok` for this provider.
///
/// # Errors
///
/// Returns an error if provider construction, filesystem mounting, path
/// parsing, or reading the resource fails.
pub fn read_health() -> FsResult<Vec<u8>> {
    let filesystem = FileSystem::from_spi(HealthProvider::new()?)?;
    filesystem.read_all(&Path::parse("/health")?, ReadOptions::default(), 16)
}
```

### Minimal asynchronous provider

This metadata-only provider shows the runtime-neutral `AsyncFileSystemSpi` boundary. It advertises only `Stat`; the boxed future does not perform provider work until polled. It does not implement the optional random-access operation. The documentation checker compares this snippet with its checked-in example source; that text comparison does not compile or run it.

<!-- example: provider-minimal-async -->
```rust
use qubit_fs::AsyncFileSystem;
use qubit_fs::FsError;
use qubit_fs::FsResult;
use qubit_fs::Path;
use qubit_fs::error::FsErrorKind;
use qubit_fs::error::FsOperation;
use qubit_fs::metadata::FileKind;
use qubit_fs::metadata::FileMetadata;
use qubit_fs::metadata::FileSystemCapabilities;
use qubit_fs::metadata::FileSystemId;
use qubit_fs::metadata::FileSystemInfo;
use qubit_fs::metadata::FileSystemLimits;
use qubit_fs::metadata::SymlinkPolicy;
use qubit_fs::path::PathConstraints;
use qubit_fs::path::PathSemantics;
use qubit_fs::spi::AsyncFileSystemSpi;
use qubit_fs::spi::ProviderOperation;
use qubit_fs::spi::ProviderOperations;
use qubit_fs::spi::ProviderProperties;
use qubit_fs::spi::SpiFuture;
use qubit_fs::spi::StatRequest;
use qubit_fs::spi::StatResponse;

/// Provides metadata for one health resource without selecting a runtime.
///
/// # Examples
///
/// ```
/// use qubit_fs::AsyncFileSystem;
/// use qubit_fs::FsResult;
/// use qubit_fs::Path;
/// use qubit_fs_documentation_examples::provider_minimal_async::AsyncHealthProvider;
///
/// fn main() -> FsResult<()> {
///     let future = async {
///         let filesystem = AsyncFileSystem::from_spi(AsyncHealthProvider::new()?)?;
///         let metadata = filesystem.stat(&Path::parse("/health")?).await?;
///         assert_eq!(metadata.len(), Some(2));
///         Ok::<(), qubit_fs::FsError>(())
///     };
///     drop(future);
///     Ok(())
/// }
/// ```
pub struct AsyncHealthProvider {
    /// Immutable declaration returned at the SPI boundary.
    properties: ProviderProperties,
}

impl AsyncHealthProvider {
    /// Creates a provider that advertises only the implemented stat operation.
    ///
    /// # Returns
    ///
    /// A provider configured to serve validated `/health` metadata requests.
    ///
    /// # Errors
    /// Returns an invalid-properties error if the static declaration is
    /// invalid.
    pub fn new() -> FsResult<Self> {
        let properties = ProviderProperties::new(
            FileSystemInfo::new(
                FileSystemId::new("docs-async-health")?,
                "docs-async-health",
                PathSemantics::Hierarchical,
            ),
            ProviderOperations::new().with(ProviderOperation::Stat),
            FileSystemCapabilities::new(),
            FileSystemLimits::unknown(),
            PathConstraints::absolute(),
            SymlinkPolicy::Reject,
        )?;
        Ok(Self { properties })
    }
}

impl AsyncFileSystemSpi for AsyncHealthProvider {
    /// Returns the cached declaration without provider I/O.
    ///
    /// # Returns
    ///
    /// The immutable properties snapshot used to configure this provider.
    fn properties(&self) -> ProviderProperties {
        self.properties.clone()
    }

    /// Returns file metadata for `/health` when polled.
    ///
    /// # Parameters
    ///
    /// - `request`: The validated request containing the path to inspect.
    ///
    /// # Returns
    ///
    /// A future that resolves to `/health` metadata or a contextual error.
    ///
    /// # Errors
    ///
    /// Resolves to `NotFound` when the requested path is not `/health`.
    fn stat<'a>(&'a self, request: StatRequest<'a>) -> SpiFuture<'a, FsResult<StatResponse>> {
        Box::pin(async move {
            let path = request.path();
            if path.as_str() != "/health" {
                return Err(
                    FsError::new(FsErrorKind::NotFound, FsOperation::Stat, "health resource not found")
                        .with_path(path.clone()),
                );
            }
            Ok(StatResponse::new(
                path.clone(),
                FileMetadata::new(FileKind::File).with_len(Some(2)),
            ))
        })
    }
}

/// Queries the health resource through the public asynchronous facade.
///
/// # Returns
///
/// Metadata identifying `/health` as a two-byte regular file.
///
/// # Errors
/// Returns a path, provider, or facade-contract error if metadata is
/// unavailable.
pub async fn stat_health() -> FsResult<FileMetadata> {
    let filesystem = AsyncFileSystem::from_spi(AsyncHealthProvider::new()?)?;
    filesystem.stat(&Path::parse("/health")?).await
}
```

## 6. Errors and context

Return `FsError` with the operation and path that failed. The facade preserves
the operation's `FsEffectState` (for example, whether a publication may have
become visible), so callers can choose recovery without guessing. Include the
target or temporary path whenever the provider knows it.

For synchronous reads, report bytes already transferred as a successful short
read before returning an interruption. Do not report a retryable
`Interrupted` after bytes have been applied or when the effect is uncertain;
use a typed `FsError` with the corresponding effect state so the reader can
stop aggregate retries. `FileReader` performs this protection only when the
outer I/O error directly contains an `FsError`; it does not recursively inspect
arbitrary wrapped errors.

These synchronous interruption rules do not apply to asynchronous inputs.
An async provider reports temporary unavailability with `Poll::Pending` and
registers the task's waker; it must not return `WouldBlock` or `Interrupted`.
The safe `qubit-io` async read methods expose either error as
`io::ErrorKind::InvalidData`, retaining the original cause chain.
`read_all` and `read_prefix` report this wrapped contract violation as
`FsErrorKind::Io` and do not promote a nested `FsError` to the outer error or
promise that its type or effect state is recoverable through
`std::error::Error::source`.
Directly transported typed business errors retain their kind, provider, and
effect state. A failed read may already have changed the destination buffer,
so the error kind does not prove that the buffer is unchanged.

## 7. Publication and cleanup

Writer and temporary-resource implementations must report publication,
cleanup, and recovery failures separately. A failed cleanup is not proof that
the target is absent. Follow the `CopyOutcome` and write recovery contracts;
retain the primary failure and any cleanup error for observability.

If a nonempty write accepts a prefix and a later write makes no progress, the
publication state is indeterminate. The provider may have exposed accepted
bytes directly, and the facade cannot infer isolation even when the provider
uses staging internally. Keep the recovery value and use the explicit abort or
reconciliation result; do not blindly retry commit.

For temporary persistence, report the current call's publication fact and the
source qualification independently. Use `NotPublishedSourceIndeterminate` when
this call is known not to have published the target but source mutation
authority is uncertain,
`PublishedSourceIndeterminate` when publication is confirmed but source
authority is uncertain, and `NotPublishedSourceCleanupRequired` when no target
was published and only residual cleanup is permitted. Do not collapse these
states into `Indeterminate`, infer source ownership from target validation, or
replace a previously confirmed publication target during a rejected retry.

## 8. Async cancellation

An async operation must own its operation state outside the cancellation domain
and retain the operation until cleanup and recovery decisions are complete. Do
not let cancellation discard a writer, temporary path, or publication result.
If cancellation makes source authority uncertain, preserve any already confirmed
publication target. The facade's source lifecycle and failure state may
conservatively become overall `Indeterminate`; use a precise
source-indeterminate state when a provider returns normally and can establish
both axes.

Asynchronous directory enumeration has a local cancellation contract: dropping
a polled `AsyncDirectoryStream::next_entry_async()` future marks that stream
`Failed`, since the provider may already have advanced. A later read returns
`InvalidState` without another provider call. The SPI does not promise rewind or
resume. The caller may open a new stream, then deduplicate or reconcile results
using application-level progress; re-enumeration is not a snapshot and does not
guarantee ordering or duplicate-free entries. This contract applies to the
asynchronous stream API; synchronous `DirectoryStream::next_entry()` completes
as a synchronous call and has no future-drop cancellation boundary.

## 9. Use `qubit-fs-testkit`

Adapters should run the shared contract suite from `qubit-fs-testkit` and add
backend-specific tests for limits, capabilities, path rules, and recovery.
Run the fixture and all-features tests before publishing. The default
`run.assert_satisfied()` accepts optional cancellation probes recorded as
`SkippedOptional` with a non-empty reason; `run.all_applicable_checks_verified()`
requires evidence for every applicable contract check, including optional
probes, and requires successful execution and cleanup. A release gate can
require a particular probe with `run.assert_satisfied_with(&[check_id])`. See the
[testkit quick start](https://github.com/qubit-ltd/rs-fs-testkit#quick-start)
for the assertion boundary and setup.

## 10. Common contract violations

When tests fail, first check that operations and capabilities are declared only
when implemented, that capability dependency strengths are valid, that stat
metadata agrees with operation results, and that every error has path and
operation context. A `NotFound` result may make `exists` false; permission,
authentication, timeout, and I/O errors must remain errors.

## 11. Listing scopes and bounded reads

Pass `ListScope::Path(path)` to list a hierarchical directory or a raw flat-key
prefix. Use `ListScope::Namespace` to list the entire configured flat namespace;
it is rejected for hierarchical filesystems, whose root is `ListScope::Path(Path::root())`.
`Path` still rejects empty strings. Namespace does not permit access beyond the
configured filesystem, and cannot be used to open, stat, or write a resource.

For flat keys, `LiteralPrefix` is relative to the selected scope. A root `folder/`
and filter `a` match `folder/a` and `folder/ab`. A root `folder` also matches
`folderish`; no separator is inserted and no key text is normalized. Namespace
filters match complete logical keys. The combined root/filter text is checked
against the provider's path-text limit before opening a stream.

Listing deadlines start when the stream is constructed and are checked before
and after each provider call. A successful entry or EOF arriving at the deadline
is rejected; a real provider failure retains its category and source. Checks are
cooperative and cannot interrupt a permanently pending provider future. Creating
and dropping an unpolled next-entry future does not change stream state.

`read_prefix` opens once and consumes at most the requested prefix without an
extra stat. It inserts or narrows a provider range only for **Guaranteed**
`RangeRead`, no checksum request, a positive prefix length, and representable
provider limits. Original options are validated first. Conditional or unsupported
range capabilities still permit sequential prefix reads. BestEffort checksum
preserves the original request; Required checksum is rejected with
`RequirementNotMet` because a prefix cannot prove complete checksum validation.
Use a complete `read_all` when that guarantee is needed. Return and consumption
bounds do not promise an identical bound on provider network prefetch.

## 12. Opening failures and recovery in ^0.6

`open_writer`, `create_temp_file`, and `create_temp_directory` return
`OpenFailure<R>` in both facades. There are four recovery cases to distinguish:

1. `Preflight` means local validation rejected the request before provider I/O;
   no provider session exists.
2. `ProviderOpen` means opening failed before a valid envelope was returned.
   Writer opens have no facade recovery session. Temporary-resource opens may
   carry cleanup authority when the provider's recoverable SPI returns a
   partial-create session; the default bridge for legacy create methods wraps
   their error with no session.
3. `OutcomeValidation` means the provider returned a session whose identity,
   kind, or requested location failed facade validation. The error owns a
   `RejectedWriter`, `RejectedAsyncWriter`, `RejectedTempResource`, or
   `RejectedAsyncTempResource`, with explicit abort/cleanup authority only.
4. Once recovery is retained, cleanup failure or cancellation of a polled async
   cleanup keeps the session and records `RecoveryCleanupState::Indeterminate`;
   an unpolled future changes nothing. Confirmed cleanup records `Completed`,
   and another cleanup returns `InvalidState` without provider I/O. Cleanup
   state is separate from target publication facts.

Keep the `OpenFailure` or transfer its session with `take_recovery`; there is
no ordinary `FsError` conversion that discards recovery responsibility. A
rejected handle exposes no writing, commit, keep, persist, or raw session. Its
Drop does not initiate cleanup or call `cancel_on_drop`. Cleanup must use the
session's actual ownership, not an unvalidated diagnostic path. Public cleanup
context uses only the configured provider and known request path; a temporary
request without a parent has no invented path. Preserve the original failure
and any cleanup error together. Providers remain responsible for resources
created internally before a failed or cancelled open unless they return cleanup
authority through the recoverable temporary-create SPI.


When `TempOptions::parent()` is set, return the temporary identity beneath that
requested location: hierarchical paths use strict component descendants and
object keys use their raw prefix. A provider may project a relative hierarchical
parent to an absolute logical path if the returned components preserve the
parent prefix; an absolute parent requires an absolute result. The facade validates this relation after
checking the returned filesystem identity and resource kind. Provider-specific
semantics and requests without a parent do not receive an inferred relation.
This lexical check does not replace the provider's filesystem authority and
symlink protections.

Direct writer handles also expose whether publication was ever confirmed and
the independent cleanup state. This is facade-owned history; providers do not
need a new SPI method or a new abort outcome. `WriteAbortOutcome` still reports
the result of that cleanup attempt. A later `NotPublished` cleanup result does
not retract an earlier confirmed publication, and successful cleanup does not
prove that a published target was rolled back.

Whole-write and copy recovery uses `WriterRecovery` / `AsyncWriterRecovery`:
match `Opened` for a validated writer and `Rejected` for cleanup-only authority.
Use `recovery`, `recovery_mut` where available, and `take_recovery` instead of the
removed writer-only accessors. Synchronous `WriteAllFailure::state()` and
`written_bytes()` capture immutable failure facts, including short writes and
exact commit states; abort or transferring recovery never changes those facts.
The failure's `into_parts` returns error, state, confirmed bytes, and recovery.
A copy collision during opening can count as Skip only when the provider failed with proven
unchanged effects and no rejected session. Invalid opened identities remain
indeterminate failures.

For streamed fallback, an opened writer in `WriterState::Open` does not prove
that the destination is isolated or unchanged. A read, write, or deadline
failure before a confirmed commit or abort result is `Indeterminate`; commit
failures use their typed `WriteFailureState`. Report `Unchanged` only with
explicit non-publication evidence. Keep the recovery writer for explicit
cleanup or reconciliation. Those later results do not rewrite the original
copy failure state or statistics snapshot, so callers must treat them separately
and must not retry solely because commit was not reached.
## 13. Read windows and allocation limits

`ReadOptions::validate()` rejects explicit offset + length overflow as
`InvalidOptions` before capability checks, prefix optimization, or provider I/O.
An omitted offset means zero. A zero-length request still opens or checks the
resource; missing resources and permission failures remain errors. Windows at or
beyond EOF are empty, and windows crossing EOF return the available suffix.
Returned metadata describes the full resource, not the window or a snapshot.

Both sync and async `read_all` and `read_prefix` use fallible geometric buffer
growth. Metadata is a hint, not an allocation instruction: an enormous hint does
not reserve the whole object or reject a short stream before reading it.
Reservation failures return `ResourceLimitExceeded`
with the allocation error as source. `read_all` may consume one extra byte to
prove the limit was exceeded; `read_prefix` never probes past its prefix limit.
These are returned-length and consumption bounds, not process RSS bounds or
limits on provider/network prefetch. The local provider advertises conditional
range support, so automatic prefix narrowing still requires a provider advertising
`RangeRead` as Guaranteed.

## Optional random-access sessions

`ProviderOperation::OpenRandomAccessReader` is the optional operation with
stable value 11. It requires the existing `Read` capability. Providers that do
not implement it should leave it undeclared: the default
`FileSystemSpi::open_random_access_reader` returns `UnsupportedOperation`
without I/O, and the facade also rejects an undeclared operation before SPI
dispatch. It is not inferred from `RangeRead`.

An implementation opens once and returns `OpenedRandomAccessReader` with
`OpenedFileInfo` observed from that same opened object. The returned session
must remain bound to that object or immutable version for every offset; do not
stat or reopen a bare path to obtain metadata or service `read_at`. The facade
requires matching identity, metadata identifying a regular file or an object,
and a known length (including zero). Directories, symlinks, prefixes, other
resource kinds, and metadata without a length violate the provider contract.
`len()` is cached as the session's readable upper bound, not a content
snapshot or promise against in-place mutation.

`read_at` may return a short count; only the prefix of the caller's buffer up
to that count is valid. The facade returns zero without provider I/O for an
empty buffer or a non-overflowing request at or beyond the open-time length;
neither case observes EOF. For a non-empty in-range provider request, zero
means that request observed EOF. Return typed read errors with their source
intact. Do not turn errors into EOF or reopen the path. The
async SPI follows the same contract: after a pending future is cancelled, the
provider must not retain or later modify its borrowed buffer, and the next call
must still use the same object at its requested offset. No background work may
continue to borrow that buffer after the future ends. The minimal sequential
provider examples in this guide intentionally omit operation 11 and remain
valid providers; they demonstrate the default unsupported behavior rather
than making random access a required method.

The shared `qubit-fs-testkit` Read phase includes random-access basic, bounds,
finite-range-limit, and opened-object identity checks; the async suite also
checks cancellation of a pending read. Implement
`FileSystemFixture::random_access_operation` from the provider's actual SPI
configuration. Do not infer it from `Read` or `RangeRead`. The fixture must
seed and observe evidence independently of the facade under test. The basic
and bounds checks exercise out-of-order reads, short-read completion, empty
buffers, EOF, clipped reads, and overflowing ranges. A finite range-limit
check is run when the provider advertises a bounded probeable limit. The
identity check requires `replace_random_access_path`: replace the native path
while preserving the object already held by the open reader. The async
fixture exposes the equivalent replacement hook and pending-read hooks. Those
synchronous hooks must not start a runtime; disarm must release the gate, and
the reader must remain usable after cancellation.

An unknown operation declaration, unavailable path replacement, or inability
to inject a pending read produces `SkippedOptional` for the affected check.
If the provider declares random access but the fixture cannot seed evidence,
or the pending read does not reach and confirm the injected gate, the outcome
is `Unverified`; neither outcome means the behavior passed. A fixture that
independently declares the operation unsupported is checked against the
facade's unsupported-operation behavior.

## 14. Release checklist

- Construct and validate one cached `ProviderProperties` snapshot.
- Add only implemented operations and justified capability strengths.
- Run the shared testkit contract suite and provider-specific recovery tests.
- Run `cargo test --locked --all-features`, doctests, clippy, rustdoc, and the
  documentation checker.
- The documentation checker compares guide snippets as text with checked-in
  sources under `tests/fixtures/documentation_examples/src`; it does not compile
  or run them. The separate `tests/fixtures/core_consumer` Cargo test covers the
  synchronous core API. Rustdoc and executable example integration provide
  separate evidence.
- Review publication, cleanup, cancellation, and error-state behavior.

## Copy and persistence outcomes

Enforce `CopyOptions::max_entries()` before processing each source entry. The
facade validates the returned completed-resource count plus `skipped` as a
checked lower bound, and checks `failed` independently because summary fields
do not prove those entries are disjoint. `overwritten` describes a policy
outcome and is not an additional source entry count. Do not treat facade
outcome validation as proof of the provider's total scan count.

The current local adapter forwards this limit to `rs-local-files`: Host and
Rooted copies charge the source root before work begins, and recursive copying
charges each child before processing it. Its successful outcome maps completed
files and directories plus skipped and overwritten counts, but no failed count.
This supports the completed-plus-skipped lower bound for that adapter; the
facade still validates `failed` independently for providers that report it.

Return `CopyAttempt::Declined` only when the native attempt caused no external
change and left no cleanup responsibility. If it changed external state or the
effects are uncertain, return `SpiCopyFailure` with the known publication
state and statistics. The facade selects streaming fallback directly after a
side-effect-free decline; a failed native attempt is not eligible for fallback.
`CopyMethod::Streamed` is reserved for that facade-owned fallback and must not
be returned in a completed `try_copy` outcome. A provider that completes its
own client-side streamed transfer reports `CopyMethod::Native`; report
`Clone`, `ServerSide`, or `Mixed` when those describe the actual strategy.

For the facade-owned stream fallback, the facade stats the source and rejects
unsupported metadata or a known length over the configured limit before
opening the reader. After opening it, reader metadata takes precedence when
present; if omitted, the facade reuses the stat result. It validates the
selected metadata again before opening the destination writer and uses that
metadata's resource kind for successful copy accounting. Reader metadata is
optional. The byte budget limits bytes transferred to the writer; a read chunk
that exceeds it may already have been consumed from the source, but is rejected
before writing. This does not guarantee continuous source identity between
stat and open.

`NonSensitiveMetadata` checks diagnostic keys against the standard sensitivity
policy and hides values from automatic `Debug` output, but it retains values
unchanged. Providers must sanitize native errors, URIs, and SDK output before
storing diagnostics; reading a value does not make it safe to log.

`PersistOutcome` confirms publication even when
`cleanup_state()` is `ResidualTemporaryContainer`. Preserve that success and do
not publish again or clean up the published target. The portable API provides
no private-container locator or cleanup retry operation, and does not promise
provider background cleanup. The outcome retains `diagnostics()` whose keys
passed sensitivity checks, with values unchanged; providers must sanitize
values before storing them. A handle in `Persisted` or `Kept` state
is terminal: further `cleanup`, `persist`, or `keep` calls are rejected.

## Metadata preservation

`MetadataPreservePolicy` selects a category for one operation. It does not
define a uniform cross-provider field set. Document the operation's supported
fields and any platform or resource-kind differences in a field table that
separates required, best-effort, and excluded fields. A best-effort field must
remain within its published scope; do not silently downgrade a required field.

| Policy | Contract |
| --- | --- |
| `None` | Requests no explicit source-metadata copying; native copy or rename may still give the target inherent properties. |
| `Portable` | Requests the provider's documented, settable common-attribute category for this operation; it promises no common nonempty field set across providers. |
| `UserMetadata` | Requests supported user-defined metadata; it does not implicitly include `Portable` or provider-native metadata. |
| `ProviderNative` | Requests the provider's representable native category; document its support and best-effort limits. |
| `All` | Requests the union of categories representable by this operation; exclude unrepresentable fields explicitly. It does not copy resource identity, generated versions, or every read-only observation. |

When a requested category is unsupported, report `RequirementNotMet` when this
can be determined before I/O. A field-setting failure during I/O must retain
the real error and known publication facts. `CopyOutcome::metadata()` is the
provider's completion declaration; facade validation compares the policy
variant and does not read back every target field. `PersistOptions` is a
request, while `PersistOutcome` has no field-level preservation evidence.
Neither outcome should be documented as proof of individual fields. The
defaults remain `CopyOptions::None` and `PersistOptions::Portable`.

The current local adapter's **copy** mapping is:

| Policy | Local copy mapping |
| --- | --- |
| `None` | Native `None` |
| `Portable` | Native `Permissions` |
| `UserMetadata`, `ProviderNative`, `All` | `RequirementNotMet` |

The precise platform representation of permissions is defined by
`rs-local-files`. This mapping does not promise timestamps, owner, ACL, xattr,
or content type preservation. Do not reuse this table for local persist: its
options map overwrite and parent creation separately, and its outcome does not
prove field preservation. Native rename behavior is not a policy guarantee;
applications with field requirements should consult the operation's provider
documentation and inspect the target.

## Managed SPI migration

Version ^0.6 preserves direct `FileSystem` and `AsyncFileSystem` methods as
non-managed compatibility entry points. Those methods use the facade's own SPI
and cached properties, with facade-owned preflight. Provider work requiring
managed stop, release, and settlement semantics uses the owned preparation protocols:
`ManagedFsReadSpi`, `ManagedFsMutationSpi`, and `ManagedFsTreeSpi`. Preparation
must not start I/O. If it rejects, it returns the same owned request, including
its buffers. Once the manager claims a prepared operation, report failures
through its typed outcome; do not present a post-claim failure as an unstarted
request.

The binding receiver is the manager view that determines the target: a root
manager view passed to `FsExecutionBinding::new` targets the manager root,
while a binding created from `scope.manager()` retains that view's parent
target. `with_group` layers service-group ownership onto the current target,
including a parent target. Separately, a facade `submit_*_in` call receives an
active parent `OperationScope` and submits its child there. The user-guide
examples identify their manager as a root manager view; choose a parent manager
view or pass a parent scope to the facade when parent ownership is intended.
These facade methods take
an explicit managed provider: that provider owns preparation and
provider-specific preflight, while the parent manager decides admission. The
facade does not substitute its own SPI or cached properties. Preparation and
admission rejection return the unclaimed request; a closed parent therefore
cannot claim the child. A stop after admission propagates to the child but does
not establish whether provider effects were rolled back.

Providers map concrete operations into separate synchronous and asynchronous
capability profiles. `Unsupported` means there is no usable entry point;
`Conditional` means the operation exists subject to request/provider
constraints; `Guaranteed` is reserved for an evidenced semantic guarantee.
Method presence alone never proves snapshot consistency, same-object versions,
atomic tree publication, or durability. Reject unmet `Required` guarantees
before side effects and return the achieved guarantee for `Preferred` requests.

Managed mutations install a bounded effect reservation before submission and
publish typed final facts independently from the generic outcome. Keep the
physical owner and any recovery capability in the execution/resource service;
the observer is read-only and must not own a writer, staged directory, or
cleanup callback. Cleanup remains owned after errors and until the resource
service confirms release or accepts recovery responsibility.

The reservation is the only publisher; publish a state fact with
`reservation.publish(FsEffectFact::State(state))`. The observer exposes neither
`publish` nor `publish_fact`. Each live `wait_final_async()` future owns one
private registration by future identity. Re-polling replaces its waker, while
separate futures remain separate registrations even with the same waker.
Drop and `Ready` unregister; waker replacement releases the old waker.
Publication drains registrations and wakes outside the internal lock, so the
number of live registrations follows active waiters rather than poll count.

The application supplies the parent execution scope and owns the shared
`OperationManager`. `qubit-fs` does not create a manager root. At shutdown, the
application first drains or retains filesystem work and cleanup, closes
filesystem-owned services/groups, then closes the shared manager after all
clients are done. Enabling `async` adds async SPI/API surface only; it starts no
thread and chooses no runtime.

Executable managed read examples are linked from the user guide:
[synchronous](user_guide.md#managed-read-example) and
[asynchronous](user_guide.md#managed-read-async-example). Both examples submit
at the manager root; group and parent-scope ownership are described above.

If the last effect publisher releases its reservation while the snapshot is
still pending, observers see `FsEffectSnapshot::Closed` and waits return
`FsEffectObservationError::PublisherClosed`. No final fact is available, so the
provider effect remains unknown.

## 15. Further reading

- [User guide](user_guide.md) · [中文用户指南](user_guide.zh_CN.md)
- [File-system design](file_system_design.md) ·
  [中文设计文档](file_system_design.zh_CN.md)
- [API reference](https://docs.rs/qubit-fs)
