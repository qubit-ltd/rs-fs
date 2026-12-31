# Qubit FS User Guide

[简体中文](user_guide.zh_CN.md) | English

This guide describes `qubit-fs` `^0.6` for Rust 1.100.1 and later. It is for
applications that publish reports through a configured filesystem and need to
retain recovery facts when a write, copy, or cancellation does not complete
normally.

## Purpose and Audience

Use this guide when an application must:

1. read and write through `FileSystem` or `AsyncFileSystem` without embedding
   provider SDK details in business logic;
2. bound reads, listings, and copies with explicit options and resource limits;
3. retain typed publication and cleanup facts after partial writes, copies, or
   cancellation; and
4. choose retry, cleanup, or read-only reconciliation from those facts instead
   of inferring safety from error kinds alone.

The guide covers the public `qubit_fs` API and application-facing recovery
patterns. Existing direct facade examples are non-managed compatibility calls;
the final chapter describes ^0.6 managed-operation migration. It does not replace
the provider guide or promise behavior that is not stated by the public API and tests.

## Conceptual Model

`FileSystem` and `AsyncFileSystem` are concrete application facades. Providers
implement `qubit_fs::spi`; registry discovery, configuration, and credentials
belong to `qubit-fs-registry`. The core has no backend and no async runtime.
`qubit-fs-local` supplies a synchronous host or rooted local filesystem.

`FileSystemProperties` is an immutable snapshot of identity, effective
capabilities, limits, path constraints, and symlink policy. Reading it performs
no I/O. Successful registry resolution validates static constraints; it does not
prove that a resource exists or that future I/O will succeed.

| Concept | Meaning |
| --- | --- |
| `Path` | Logical name in one configured filesystem; hierarchical and object-key namespaces have distinct semantics. |
| `Uri` | Secret-free canonical location interpreted with filesystem context; username-only authority is allowed, passwords, sensitive query fields and fragments are rejected. |
| `ConnectionUri` | Configuration ingress that can retain credentials; `Display` and `Debug` redact them. |
| Publication | Whether the requested target data became visible. |
| Cleanup | Whether staging/source resources have been released; this does not prove target rollback. |
| Recovery handle | Ownership of a session still needing a decision; its absence does not prove no side effects. |

## Scenario: Publish and Read a Local Report

Suppose a batch job writes a status report to configured storage, reads it back
with a byte limit, and lists the directory to confirm visibility. Success means:

- business logic uses only the public facade and logical paths;
- the read respects an explicit byte limit rather than whole-object allocation;
- listing observes the published entry incrementally; and
- if publication fails later, the application can inspect retained facts before
  retrying or cleaning up.

The sections below start from minimal installation, walk through the local report
path, then cover copy and async recovery, error decisions, and operational
limits.

## Installation and Minimal Configuration

The public crates.io index checked on 2026-11-24 lists `qubit-fs` only through
0.3, so version ^0.6 is not installable from the registry. Create an independent
Cargo project (for example `report-app`) beside `rs-fs` and use these marked
source dependencies. Copy the complete report program from the [README](../README.md#quick-start)
to `report-app/src/main.rs`; then run
`cargo run --manifest-path ../report-app/Cargo.toml`. It prints `report ready`.

<!-- dependencies: quick-start -->
```toml
[dependencies]
qubit-fs = { version = "^0.6", path = "../rs-fs" }
qubit-fs-local = { path = "../rs-fs-local" }
tempfile = "3"
```

<!-- dependencies: quick-start-async -->
```toml
[dependencies]
qubit-fs = { version = "^0.6", path = "../rs-fs", features = ["async"] }
```

<!-- release-status: quick-start -->
```toml
[release]
core_status = "not-published"
checked = "2026-11-24"
```

The default feature set is empty and provides synchronous APIs. Enable the
`async` feature on the same source dependency above for asynchronous APIs. The
application chooses its executor; the library does not require Tokio. The
published 0.11 local adapter has not been validated against `qubit-fs` ^0.6, so
use a provider built against the same ^0.6 source until compatible releases are
available.

## Core Workflow

### Listing scopes and bounded reads

Pass `ListScope::Path(path)` to list a hierarchical directory or a raw flat-key
prefix. Use `ListScope::Namespace` to list the entire configured flat namespace;
it is rejected for hierarchical filesystems, whose root is `ListScope::Path(Path::root())`.
`Path` still rejects empty strings. Namespace does not permit access beyond the
configured filesystem, and cannot be used to open, stat, or write a resource.

`Path::child` and `Path::join` preserve literal object-key text. For a
hierarchical root `/`, appending `x` produces `/x`; for a literal object-key
path whose text is `/`, appending `x` produces `//x`. Appending does not parse
or normalize provider text. Code that relied on the former slash-only literal
special case should construct the complete key it needs.

For a hierarchical listing rooted at `/root`, `ListFilter::Subtree("nested")`
selects `/root/nested` and its descendants, including a deeper entry such as
`/root/nested/child/report.txt`, even when `recursive` is false. Without a
filter, `recursive = false` limits results to immediate children; `max_depth`
limits descendant depth relative to `/root`. A provider may also return the
listed root itself. Applications that recursively enumerate returned
directories must skip an entry whose path equals the root used for that list.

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

Dropping a polled `next_entry_async()` future makes that stream `Failed`, because
the provider may have advanced before cancellation. Further reads return
`InvalidState` without another provider call. Open a new stream to continue, but
re-enumeration is not a snapshot and does not guarantee stable ordering or
duplicate-free results. Applications should record progress and deduplicate or
reconcile entries according to their own needs.

`read_prefix` opens once and consumes at most the requested prefix without an
extra stat. It inserts or narrows a provider range only for **Guaranteed**
`RangeRead`, no checksum request, a positive prefix length, and representable
provider limits. Original options are validated first. Conditional or unsupported
range capabilities still permit sequential prefix reads. BestEffort checksum
preserves the original request; Required checksum is rejected with
`RequirementNotMet` because a prefix cannot prove complete checksum validation.
Use a complete `read_all` when that guarantee is needed. Return and consumption
bounds do not promise an identical bound on provider network prefetch.

Async `read_all` and `read_prefix` periodically yield even when the provider
remains ready. This gives the executor an opportunity to schedule other tasks
and observe cancellation. It does not bound the time spent in one provider poll
or guarantee a scheduling order; cancellation cannot interrupt a provider poll
already in progress. The byte limit bounds the result size, not elapsed time.

For observed aggregate reads, the observer surrounds the actual SPI calls. After
local path, option, range, capability, and sentinel-capacity validation, the
facade calls `before_io(Open)` and reports `Started` on the first actual poll,
then the resulting `Pending` or `Ready` state for the SPI open future. It
validates the returned reader envelope after the open `Ready` event. Each read
similarly reports transitions while polling the SPI read future; successful
bytes are reported only after that future returns `Ready`, including zero at
EOF and the extra sentinel byte used to detect an over-limit result. Local
validation failures have no provider poll or callback, and fairness yields do
not create I/O events. Dropping a pending future does not synthesize `Ready`.

The result is a `PrefixReadOutcome`: use `bytes()` to borrow or `into_bytes()`
to take the data, and inspect `info()`, `options()`, `max_bytes()`, and
`termination()`. `LimitReached` means the bound was consumed without probing
another byte; only `StreamEnded` confirms EOF was observed before the bound.

### Publish and read a report

Put the following in `src/main.rs` and run `cargo run`. The example isolates its
files in a temporary rooted filesystem, writes a report, reads at most 1024 bytes,
and prints `report ready`. `tempfile` is only a convenience for this demo's root.
In an application, construct the provider with its configured existing root and
choose explicit resource budgets for the workload.

<!-- example: quick-start -->
```rust
// =============================================================================
//    Copyright (c) 2025 - 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================
//! Demonstrates basic operations on a rooted local filesystem.

use qubit_fs::Path;
use qubit_fs::copy::CopyExecutionRoute;
use qubit_fs::copy::CopyOptions;
use qubit_fs::directory::ListScope;
use qubit_fs::read::PrefixReadTermination;
use qubit_fs::read::ReadOptions;
use qubit_fs::write::WriteOptions;
use qubit_fs_local::LocalFileSystems;
use qubit_fs_local::LocalResourcePolicy;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let policy = LocalResourcePolicy::standard();
    let filesystem = LocalFileSystems::rooted(directory.path(), policy)?;
    let path = Path::parse("/report.txt")?;
    filesystem.write_all(&path, b"report ready", WriteOptions::default())?;
    let bytes = filesystem.read_all(&path, ReadOptions::default(), 1024)?;
    assert_eq!(b"report ready", bytes.as_slice());
    let prefix = filesystem.read_prefix(&path, ReadOptions::default(), 6)?;
    assert_eq!(prefix.bytes(), b"report");
    assert_eq!(prefix.termination(), PrefixReadTermination::LimitReached);
    let target = Path::parse("/report-copy.txt")?;
    let assessment = filesystem.assess_copy(&path, &target, &CopyOptions::default())?;
    assert_eq!(assessment.route(), CopyExecutionRoute::ProviderThenStream);
    assert_eq!(assessment.fallback_rejection(), None);
    let scope = ListScope::Path(Path::root());
    let mut entries = filesystem.list(&scope, Default::default())?;
    assert_eq!(entries.next_entry()?.expect("published report").path, path);
    assert!(entries.next_entry()?.is_none());
    println!("{}", String::from_utf8(bytes)?);
    Ok(())
}
```

`WriteOptions::default()` replaces an existing destination. To refuse an
existing target, configure `CreateNew` and pass the options to `write_all`:

```rust
use qubit_fs::write::WriteDisposition;
use qubit_fs::write::WriteOptions;

let options = WriteOptions::default().with_disposition(WriteDisposition::CreateNew);
filesystem.write_all(&path, b"report ready", options)?;
```

`CreateNew` rejects an existing destination. It does not guarantee atomicity or
durability; request those requirements explicitly and check the write outcome
when the application depends on them. Do not check whether a target exists and
then write: that creates a race window.

Logical `/report.txt` is inside that root; it is not the host path `/report.txt`.
Use `host_path_to_logical` from `qubit-fs-local` when converting a native host
path. Do not feed arbitrary OS path text through logical path parsing.

For larger data, use `open_reader` or `open_writer` and bounded chunks.
`read_all` requires a byte limit and applies it to the selected range, rather
than the entire metadata length. `read_prefix` bounds the returned prefix.
Commit a writer explicitly; flushing alone does not confirm publication.

## Advanced Usage

### Copy and retain recovery responsibility

Call `assess_copy` before execution to inspect the no-I/O route selected from
the provider snapshot. It returns `ProviderThenStream`, `ProviderOnly`, or
`StreamOnly`, plus the first `FallbackRejection` when the stream fallback is
ineligible. Assessment applies path, option and capability checks before same-path validation, and reports a zero entry budget as `ResourceLimitExceeded`. It does not check the dynamic execution deadline. The later copy can still fail or return an indeterminate outcome.

A completed report can be copied using the following application helper. On
failure it returns the original `CopyFailure`, its publication state, partial
statistics, and any retained writer. An abort failure is stored separately.
The caller must keep the returned recovery object until it decides how to
reconcile or finish cleanup. The helper does not automatically repeat the copy.
The failure's publication state is a snapshot from the failed operation;
`cleanup_outcome` records the later abort result and does not revise that snapshot.
For a rejected writer, the abort result describes cleanup of the isolated session,
not the unvalidated identity returned by the provider.

Metadata preservation policies select a provider-defined category for the
operation; they do not guarantee that every `FileMetadata` field is copied.
Check the provider's copy or persist documentation for its required,
best-effort, and excluded fields, including platform and resource-kind limits.
When a field is required by the application, verify it on the target. The
`CopyOutcome` metadata value is the provider's declaration that it completed
the requested category; the facade checks that declaration against the request,
not each target field. `PersistOptions` makes a request as well, and
`PersistOutcome` carries no field-by-field proof. See the
[provider guide](provider_guide.md#metadata-preservation) for category meanings
and the local-copy mapping. Do not automatically retry or remove a published
target based only on a policy name or a field mismatch; first reconcile the
operation's publication facts.

<!-- example: sync-recovery -->
```rust
use qubit_fs::FileSystem;
use qubit_fs::Path;
use qubit_fs::copy::CopyFailure;
use qubit_fs::copy::CopyOptions;
use qubit_fs::copy::CopyOutcome;
use qubit_fs::error::FsError;
use qubit_fs::write::WriteAbortOutcome;
use qubit_fs::write::WriterRecovery;

/// Retains a copy failure and any error from aborting its writer.
#[must_use = "inspect the copy failure and recovery cleanup state"]
#[derive(Debug)]
pub struct CopyRecovery {
    /// The copy failure, including its publication and recovery state.
    pub failure: CopyFailure,
    /// An error returned while aborting the retained writer, if any.
    pub cleanup_error: Option<FsError>,
    /// The provider's confirmed result after cleanup, if cleanup succeeded.
    pub cleanup_outcome: Option<WriteAbortOutcome>,
}

/// Copies a file and retains recovery details when the operation fails.
///
/// If a writer remains available after failure, this function attempts to
/// abort it. Aborting does not guarantee that the target was rolled back.
pub fn copy_report(filesystem: &FileSystem, source: &Path, target: &Path) -> Result<CopyOutcome, CopyRecovery> {
    match filesystem.copy(source, target, CopyOptions::default()) {
        Ok(outcome) => Ok(outcome),
        Err(mut failure) => {
            // Abort handles the retained session; it does not promise target rollback.
            let cleanup = match failure.recovery_mut() {
                Some(WriterRecovery::Opened(writer)) => Some(writer.abort()),
                Some(WriterRecovery::Rejected(writer)) => Some(writer.abort()),
                None => None,
            };
            let (cleanup_outcome, cleanup_error) = match cleanup {
                Some(Ok(outcome)) => (Some(outcome), None),
                Some(Err(error)) => (None, Some(error)),
                None => (None, None),
            };
            // Preserve the publication facts and writer even when cleanup fails.
            Err(CopyRecovery {
                failure,
                cleanup_error,
                cleanup_outcome,
            })
        }
    }
}
```

After success, enumerate the containing directory with
`filesystem.list(&ListScope::Path(Path::root()), ListOptions::default())` and
call `next_entry()` in a bounded loop. Import `ListOptions` from
`qubit_fs::directory`. Entries arrive incrementally and errors can occur after
earlier entries were processed. Record progress before fetching the next entry;
a listing is not an atomic snapshot.

Use `ListFilter::Subtree` for hierarchical subtrees. For flat object keys,
`ListOptions::object_keys().with_filter(Some(ListFilter::LiteralPrefix(...)))`
performs raw prefix matching without decoding or normalizing keys. A nonempty
root is required only with `ListScope::Path`; `ListScope::Namespace` has no path
root and applies the filter to complete logical keys. The complete async example
below uses `Namespace`. Providers can reject requests they cannot represent
faithfully.

### Async writing and cancellation

`begin_write_all` consumes a `Vec<u8>` and returns an operation that owns a
filesystem clone, path, options, and payload. Borrowed input must be explicitly
copied with `to_vec()`. For streaming without a whole-file allocation, manage an
`AsyncFileWriter` directly. The removed asynchronous `write_all` has no wrapper.
Only completed successful writes contribute to the confirmed byte count. On
failure or cancellation, `remaining_bytes()` exposes the suffix after confirmed
writes for inspection. If publication is uncertain, that suffix alone is not a
safe retry basis; complete provider-specific recovery or reconciliation before
deciding whether to retry. Successful execution freezes the count, releases the
committed writer, and frees the original payload allocation.

The following complete helper takes an application cancellation future. Keep
this helper running through recovery; cancel the write through its `cancel`
argument, rather than dropping the entire helper during cleanup. The operation
lives outside the scope containing the execution future. Successful execution
wins if both execution and cancellation are ready on the same poll.

<!-- example: async-recovery -->
```rust
use std::future::Future;
use std::future::poll_fn;
use std::pin::pin;
use std::task::Poll;

use qubit_fs::AsyncFileSystem;
use qubit_fs::Path;
use qubit_fs::directory::ListFilter;
use qubit_fs::directory::ListOptions;
use qubit_fs::directory::ListScope;
use qubit_fs::error::FsError;
use qubit_fs::metadata::WriteOutcome;
use qubit_fs::write::AsyncWriteAllOperation;
use qubit_fs::write::AsyncWriteAllOperationFailure;
use qubit_fs::write::AsyncWriterRecovery;
use qubit_fs::write::WriteAbortOutcome;
use qubit_fs::write::WriteOptions;

/// Retains an asynchronous write operation when cleanup cannot finish.
///
/// This guide type keeps the original operation, primary failure, and cleanup
/// failure together so callers can reconcile publication state before retrying.
#[must_use = "retain the operation and reconcile its publication state"]
#[derive(Debug)]
pub struct WriteRecovery {
    /// The operation containing the write's publication and recovery state.
    pub operation: AsyncWriteAllOperation,
    /// The failure that triggered recovery, or `None` when cancellation did.
    pub primary: Option<AsyncWriteAllOperationFailure>,
    /// An error returned while aborting a retained writer, if any.
    pub cleanup_error: Option<FsError>,
    /// The provider's confirmed result after cleanup, if cleanup succeeded.
    pub cleanup_outcome: Option<WriteAbortOutcome>,
}

/// Describes whether report writing failed before execution or needs recovery.
#[must_use = "handle the error or retain its recovery state"]
#[derive(Debug)]
pub enum WriteReportError {
    /// The operation could not be prepared before asynchronous execution.
    Preflight(AsyncWriteAllOperationFailure),
    /// The operation and any cleanup failure needed for reconciliation.
    Recovery(Box<WriteRecovery>),
}

/// Writes report bytes and retains ambiguous outcomes for caller
/// reconciliation.
///
/// Cancellation applies only to execution. Once execution completes or is
/// cancelled, any retained writer is aborted, and the operation state is
/// returned when the result cannot safely be treated as published.
pub async fn write_report(
    filesystem: &AsyncFileSystem,
    path: Path,
    bytes: Vec<u8>,
    cancel: impl Future<Output = ()>,
) -> Result<WriteOutcome, WriteReportError> {
    let mut operation = filesystem
        .begin_write_all(path, bytes, WriteOptions::default())
        .map_err(WriteReportError::Preflight)?;
    // Only the execute future enters the cancellation scope.
    let result = {
        let mut execution = pin!(operation.execute());
        let mut cancellation = pin!(cancel);
        poll_fn(|context| {
            if let Poll::Ready(result) = execution.as_mut().poll(context) {
                return Poll::Ready(Some(result));
            }
            if cancellation.as_mut().poll(context).is_ready() {
                return Poll::Ready(None);
            }
            Poll::Pending
        })
        .await
    };
    let primary = match result {
        Some(Ok(outcome)) => return Ok(outcome),
        Some(Err(failure)) => Some(failure),
        None => None, // The operation now records cancellation facts.
    };
    let cleanup = match operation.recovery() {
        Some(AsyncWriterRecovery::Opened(writer)) => Some(writer.abort_async().await),
        Some(AsyncWriterRecovery::Rejected(writer)) => Some(writer.abort_async().await),
        None => None,
    };
    let (cleanup_outcome, cleanup_error) = match cleanup {
        Some(Ok(outcome)) => (Some(outcome), None),
        Some(Err(error)) => (None, Some(error)),
        None => (None, None),
    };
    // Published means do not resend. Indeterminate requires reconciliation,
    // including when no writer was returned. A missing stat result is not
    // proof that a remote request cannot finish later.
    Err(WriteReportError::Recovery(Box::new(WriteRecovery {
        operation,
        primary,
        cleanup_error,
        cleanup_outcome,
    })))
}

/// Collects all report keys in a flat namespace, rejecting listings above
/// 1000 entries.
///
/// Returns the complete collection only after reaching the end of the stream.
/// A 1001st matching entry returns ResourceLimitExceeded; this helper returns
/// no partial collection on error. The limit does not bound provider-side
/// scanning or prefetch work. Applications that need partial progress should
/// consume the directory stream directly and retain that progress themselves.
pub async fn list_reports(filesystem: &AsyncFileSystem) -> Result<Vec<Path>, FsError> {
    let scope = ListScope::Namespace;
    let options = ListOptions::object_keys()
        .with_filter(Some(ListFilter::LiteralPrefix("reports/".to_owned())))
        .with_max_entries(Some(1000));
    let mut stream = filesystem.list(&scope, options).await?;
    let mut paths = Vec::new();
    while let Some(entry) = stream.next_entry_async().await? {
        paths.push(entry.path);
    }
    Ok(paths)
}
```

If the stream reaches EOF with at most 1000 matching entries, this helper
returns the complete collection. The 1001st entry instead produces
`ResourceLimitExceeded`, and the helper returns no `Vec` containing the entries
it already collected. Do not treat that error as a complete directory
snapshot. The entry limit does not bound provider-side scanning or prefetch.
Applications that need partial progress must consume the directory stream
directly and retain their own progress. If they stop early to truncate the
listing, their result must explicitly say it is incomplete.

An explicit error is in `primary`; cancellation has `primary == None` and leaves
its state in `operation`. A failed abort leaves both `cleanup_error` and the
writer in the returned recovery object. A successful abort result is retained in
`cleanup_outcome`; it is later than and independent of the operation snapshot. For
a rejected writer, that result describes cleanup of its isolated session and is
not a guarantee about the unvalidated provider identity. Inspect `operation.filesystem()` and
`operation.path()` when no writer was returned. Neither a missing writer nor
one `stat` returning `NotFound` establishes that pending remote work cannot
publish later. Reconciliation depends on the provider's request identity and
completion guarantees.

| Execution event | Retained facts |
| --- | --- |
| Drop an unpolled execute future | `Ready`; no provider call; payload retained. |
| Cancel after execution starts | `Failed(Indeterminate)`; confirmed byte count and any opened writer remain. |
| Success | `Completed`; full confirmed byte count; committed writer and payload released. |
| Explicit failure | Typed publication state, confirmed byte count, and relevant recovery writer. |
| Execute again | `InvalidState`; no new provider call; historical state and count unchanged. |
| Take recovery writer | Responsibility transfers; later writer recovery does not rewrite the operation snapshot. |

`begin_copy` follows the same ownership principle for streamed async copy.
Retain its operation across cancellation. `Drop` does not start an executor or
perform required asynchronous cleanup; await cleanup when confirmation matters.

## Errors and Diagnostics

`NonSensitiveMetadata` checks metadata keys against the standard sensitivity
policy when values are added, but retains values unchanged. Its automatic
`Debug` output includes keys only. Reading a value through `get`, `iter`, or
`as_metadata` does not establish that the value is safe to log or expose.
Providers must sanitize native errors, URIs, and SDK output before storing
diagnostic values; applications must apply their own logging policy before
explicitly exporting values.

### Guarantees and error decisions

Writer opening only proves no side effects when the provider explicitly reports
`FsEffectState::Unchanged` without an indeterminate error. Missing effect,
`Applied`, `PartiallyApplied`, or indeterminate evidence becomes `Indeterminate`
for the whole write/copy. Applied opening is not completed file publication.
`AlreadyExists + Skip` is successful only with explicit unchanged evidence.
Preflight rejection before provider I/O is known not to publish.

Commit failures retain their stage-specific publication facts. `Published` is
not a reason to resend; cleanup may still be necessary. Never infer safe retry
from an error kind alone. `exists` returns false only for `NotFound`; permission,
authentication, timeout, and I/O failures remain errors.

For synchronous `FileReader` reads, ordinary interruptions and typed
`FsErrorKind::Interrupted` errors with no effect evidence or
`FsEffectState::Unchanged` may be retried by aggregate reads. If a typed
interruption reports `Applied`, `PartiallyApplied`, or `Indeterminate`, the
reader returns outer `io::ErrorKind::Other`. Its direct payload is the original
failed-call `TransferError`; that transfer error's raw I/O error contains the
original `FsError`, including its source and operation, path, and provider
context. Inspect the layers in this order, then read the effect:

```rust
let outer_io = error.raw_io_error().expect("outer I/O error");
assert_eq!(io::ErrorKind::Other, outer_io.kind());
let failed_call = outer_io
    .get_ref()
    .and_then(|source| source.downcast_ref::<TransferError>())
    .expect("original failed-call transfer error");
let typed = failed_call
    .raw_io_error()
    .and_then(io::Error::get_ref)
    .and_then(|source| source.downcast_ref::<FsError>())
    .expect("original typed filesystem error");
assert_eq!(FsErrorKind::Interrupted, typed.kind());
let effect = typed.effect_state();
```

The failed-call `TransferError` retains the provider call's progress and
`FsError` source/context. The aggregate error's progress can also include a
prefix read successfully before that failed call. Do not retry solely because
the typed error's kind is `Interrupted`. A failed aggregate read may already
have written a prefix into the destination buffer; the reader does not roll it
back.

Direct `FileWriter` and `AsyncFileWriter` users can inspect
`has_confirmed_publication()` and `cleanup_state()` separately from `state()`.
The publication accessor records whether this writer session has ever received
confirmed publication evidence; `false` does not prove that nothing happened.
After publication is confirmed, do not submit the write again. Inspect cleanup
state and retain the original commit and cleanup errors when reconciliation is
needed. A later abort result cannot erase publication history.

Requests distinguish optional and required guarantees. `WriteOutcome`,
`RenameOutcome`, and `CopyOutcome` expose durability facts. `PersistOutcome`
reports publication and cleanup but has no durability field; successful temporary
persistence alone does not establish durable publication. Atomicity and durability are different; neither implies
the other. Required guarantees are checked before I/O when statically impossible
and against provider outcomes after completion. A violated guarantee after known
publication does not change that publication into an unchanged result.

`PersistOptions::default()` uses `overwrite = false`,
`atomicity = AtomicityRequirement::Required`, portable metadata preservation,
and `create_parent = false`. Required atomicity does not guarantee durability.
When the application can accept a weaker atomicity requirement, set
`with_atomicity(AtomicityRequirement::Preferred)` explicitly; this does not
guarantee that persistence will succeed. See [`PersistOptions` Rustdoc](https://docs.rs/qubit-fs/0.6/qubit_fs/temp/struct.PersistOptions.html)
for the options and defaults.

The facade can perform allowlisted file-like stream copy without native
copy, or after a provider explicitly declines without effects. It does not
retry a failed native copy. `CopyMethod::Streamed` describes only this
facade-owned fallback; providers that complete client-side streaming internally
report `CopyMethod::Native`. Required atomicity does not categorically exclude
streamed fallback: a file or object copy using the `Fail` conflict policy can
stream after a side-effect-free provider decline. For that path,
`CopyOptions::validate_against` must accept the required `AtomicFileCopy`
capability and the target writer must satisfy `AtomicReplace`; `AtomicReplace`
alone does not satisfy copy preflight. The facade passes Required atomicity to
its `CreateNew` writer and validates the achieved atomicity at commit. `Skip`
with Required atomicity remains ineligible, as do `Overwrite`, required
server-side or durable copy, tree mode, metadata preservation, parent creation,
continue-on-error, and a changed symlink policy. The actual source must be a
file-like resource. Required atomicity does not imply durability.
If the writer publishes non-atomically, the facade reports a provider-contract
violation while retaining the `Published` fact; do not retry or roll back that
copy.
An unsupported required server-side request is rejected before dispatch;
conditional support allows a provider attempt for that request, but the
completed outcome must still report `CopyMethod::ServerSide`. Such a request
does not permit streamed fallback.
`CopyOptions::max_entries` is sent to the provider as a source-entry processing
budget. The facade checks completed-resource and skipped counts as a verifiable
lower bound, and checks `failed` separately; `CopyStats` cannot prove the total
number of entries a provider scanned or processed. Do not treat this outcome
check as a complete scan quota.
The `failed` counter describes failures represented in that snapshot; it can
be nonzero in partial failure statistics with continue-on-error disabled. A
stream fallback failure after its destination writer opens reports one failed
entry, while failures before a writer opens may have no partial statistics.
Use `CopyFailure::state()` or `AsyncCopyFailure::state()` for publication
certainty; neither `failed` nor the statistics snapshot determines what was
published or whether copying continued.
After a streamed fallback opens its destination writer, `WriterState::Open`
does not prove that the target is isolated or unchanged. The failure is
`Indeterminate` when a read, write, or deadline error occurs before a confirmed
commit or abort result. Commit failures use the provider's typed publication
state. `Unchanged` must not be inferred from the absence of a commit or accepted
bytes; it requires explicit non-publication evidence.
Retain the recovery writer for explicit abort or reconciliation. Later recovery
results do not rewrite the original copy failure state or statistics snapshot,
and must be considered separately. Do not retry automatically from the fact
that commit was not reached.
`CopyOptions::deadline` is a cooperative cumulative budget starting at operation
construction. It is checked around stages; it is not a timer that interrupts
an arbitrary pending provider future. Provider failures remain the primary error.

Temporary files and directories retain explicit lifecycle ownership. Their
`cleanup`, `keep`, and `persist` methods report what happened. In 0.3, the
recovery snapshot has two separate axes: the retained target-publication fact
and the source's current qualification.

| `PersistFailureState` | Retained target fact | Source qualification | Safe next step |
| --- | --- | --- | --- |
| `NotPublished` | Not published | Owned | Correct the target and retry, or clean up |
| `NotPublishedSourceIndeterminate` | Not published | Indeterminate | Read-only reconciliation; do not delete a replacement |
| `NotPublishedSourceCleanupRequired` | Not published | Cleanup required | Retry cleanup only |
| `NotPublishedSourceReleased` | Not published | Released | No source operation remains |
| `PublishedSourceRetained` | Published | Cleanup required | Keep the target; clean the retained source |
| `PublishedSourceIndeterminate` | Published | Indeterminate | Keep the target fact and reconcile source read-only |
| `PublishedSourceReleased` | Published | Released | Do not publish again |
| `Indeterminate` | Indeterminate | Indeterminate | Reconcile without automatic retry |

`PersistFailure::publication_target()` is the last positively confirmed target,
not merely the target named by the failing call. A later invalid retry is rejected
before provider I/O, while its facade failure may retain an earlier
`PublishedSource*` state and target. That snapshot does not mean the retry
published again. Cleanup errors and asynchronous cancellation preserve the same
target history. Once source qualification is indeterminate, a later path or
option error cannot make it owned again. Inspect `failure.state()`,
`failure.publication_target()`, and the handle's `TempResourceState` before
choosing retry, cleanup, or read-only reconciliation.

### Opening failures and recovery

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
   and another cleanup returns `InvalidState` without provider I/O.
Cleanup state describes whether cleanup is confirmed; it does not state whether
the target was published. Inspect the original failure and publication facts
separately.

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

When a temporary request specifies `parent`, the facade checks the returned
path against that requested location: hierarchical paths must be strict
component descendants. A provider may project a relative parent to an absolute
logical path when it preserves the exact component prefix; an absolute parent
requires an absolute result. Object-key paths must retain the raw prefix (the
returned key may equal that prefix). Provider-specific paths and requests with
no parent remain provider-defined. This lexical check does not establish host
filesystem permissions or symlink isolation.

Whole-write and copy recovery uses `WriterRecovery` / `AsyncWriterRecovery`:
match `Opened` for a validated writer and `Rejected` for cleanup-only authority.
Use `recovery`, `recovery_mut` where available, and `take_recovery` instead of the
removed writer-only accessors. Synchronous `WriteAllFailure::state()` and
`written_bytes()` capture immutable failure facts, including short writes and
exact commit states; abort or transferring recovery never changes those facts.
Only `RetryableNotPublished` leaves an asynchronous writer open for another
explicit commit attempt. `NotPublished` is terminal and permits only a valid
abort; `Published` must not be resent, and `Indeterminate` requires reconciliation.
The failure's `into_parts` returns error, state, confirmed bytes, and recovery.
A copy collision during opening can count as Skip only when the provider failed with proven
unchanged effects and no rejected session. Invalid opened identities remain
indeterminate failures.
## Troubleshooting

- Missing backend: configure a provider or registry resolution; the core does not select one.
- Unsupported requirement: inspect effective capabilities and request options; changing providers or requirements is an application decision.
- Partial listing: preserve processed-entry progress and account for provider consistency; do not assume a snapshot.
- Uncertain write/copy: retain operation and errors, inspect publication facts, then reconcile without implicit retry.
- URI rejection: keep credentials at the configuration boundary. `expose_unredacted` is for controlled provider consumption, never logging or cache keys.
- Custom secret names: use an explicit redaction policy. The standard policy remains a mandatory floor; providers must remove unrecognized private credentials before creating a canonical `Uri`.
- Resource usage: `Vec` ownership makes whole-file memory cost explicit. Choose limits for reads, listings, copies and temporary resources; advertised limits are not aggregate quotas across concurrent requests.

## Limitations and Best Practices

No portable contract turns object keys into hierarchical paths, guarantees every
provider capability, or implements cross-filesystem move. Platform behavior and
rooted authority are provided by the backend.

### Read windows and allocation limits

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

### Sampling the same opened object at several offsets

Use the optional random-access session when one task needs disjoint samples,
such as a file header and a trailer. Open it once, then pass caller-owned
buffers to `read_at`; each call names its own offset and does not share a public
cursor:

```rust
let mut reader = filesystem
    .open_random_access_reader(&path, ReadOptions::default())?;
let opened_len = reader.len();
let mut header = [0; 8];
let header_count = reader.read_at(0, &mut header)?;
// A short count is valid; header[..header_count] contains this call's data.
let mut tail = [0; 8];
let tail_offset = opened_len.saturating_sub(tail.len() as u64);
let tail_count = reader.read_at(tail_offset, &mut tail)?;
// Use tail[..tail_count], and retain `reader` through all samples.
```

The cached `len()` is the length observed from metadata on the opened object
and bounds this session. It is not a content snapshot: in-place writes may be
visible, and truncation may produce a short read or EOF. Growth beyond the
open-time length is outside the session's readable range. An empty output
buffer returns zero without observing EOF. A non-overflowing request at or
beyond the open-time length also returns zero without provider I/O. For a
non-empty request within that bound, a provider result of zero means that
request observed EOF. Handle short reads by advancing the offset and slicing
the remaining buffer. Discard a sample buffer after an error because a provider may have filled
part of it before failing.

The operation is optional. If opening returns `UnsupportedOperation` or
`UnsupportedCapability`, an application that has a legacy path-based workflow
may use that workflow. Do not retry by path after any other open error, and do
not reopen by path after a session read error or cancellation: that could mix
bytes from another object. See the provider guide for the default SPI behavior.
For async reads, the future borrows the destination until it completes or is
dropped. Cancellation ends that borrow but does not promise remote work stopped;
discard any partial sample, then use the same reader for a new offset. Providers
must not keep or mutate the buffer after the future ends.

### Sampling a large range with bounded reads

`read_at` enforces the provider's `max_read_range_bytes` on each call; it does
not split a large request automatically. The fixture-only helpers below read a
larger sample through a caller-owned reader. A finite maximum limits each
segment, not the total sample. `Unknown` means no stable limit was reported and
does not guarantee that a backend accepts arbitrarily large requests. A
successful zero read ends the sample at EOF and returns the count filled, which
may be short.

Open the reader once, then pass it together with the filesystem that opened it.
The filesystem supplies the configured limits and provider context, so the
reader and filesystem must be a pair. For example:

```rust
let mut reader = filesystem.open_random_access_reader(&path, ReadOptions::default())?;
let count = sample(&filesystem, &mut reader, offset, &mut output)?;
```

On an error, earlier calls or the failing call may have written into the output,
so discard the whole sample. The helpers do not retry, switch paths, or reopen
the resource. The async future borrows both reader and output until it completes
or is dropped. If an in-flight future is cancelled, let it drop before borrowing
the reader again, discard its partial output, and use a fresh buffer for the next
sample. Continue with the same reader session; do not combine bytes from the
failed or cancelled sample with the next result. Keeping the session does not
provide a content snapshot: in-place changes may be observed, truncation may
cause a short read or EOF, and growth beyond the opened length is outside its
readable range.

The synchronous example uses the same `FileSystem`, reader session, offset, and
output arguments as the asynchronous example:

<!-- example: random-access-sampling -->
```rust
//! Samples caller-owned storage from one opened random-access session.
//!
//! A finite provider range limit bounds each read request, not the sample's
//! total size. Errors can follow partial writes, so callers must discard the
//! output on error. This helper never retries or reopens the path.
use qubit_fs::FileSystem;
use qubit_fs::FsError;
use qubit_fs::FsResult;
use qubit_fs::error::FsErrorKind;
use qubit_fs::error::FsOperation;
use qubit_fs::metadata::FileSystemLimit;
use qubit_fs::read::RandomAccessReader;

/// Reads a sample in provider-sized ranges, retaining one opened session.
///
/// `reader` must have been opened by `filesystem`, which supplies this sample's
/// configured limits and provider context.
///
/// A short positive read advances to the next offset. A zero read ends the
/// sample and returns the number of bytes filled; it does not claim the output
/// was filled. `Unknown` does not guarantee that a backend accepts an
/// arbitrarily large request. On any error, discard `output` because it may
/// contain bytes from earlier or partially completed reads.
///
/// # Parameters
///
/// - `filesystem`: The filesystem that opened `reader` and supplies its range
///   limit and provider context.
/// - `reader`: The already-open random-access reader to sample from.
/// - `offset`: The starting byte offset in the opened resource.
/// - `output`: Caller-owned storage that receives sampled bytes.
///
/// # Returns
///
/// The number of bytes filled, which may be less than `output.len()` when the
/// reader reaches the end of the resource.
///
/// # Errors
///
/// Returns a contextual error when the range is invalid or a read fails. The
/// output may contain bytes from earlier reads or a partial read and must be
/// discarded on error.
pub fn sample(
    filesystem: &FileSystem,
    reader: &mut RandomAccessReader,
    offset: u64,
    output: &mut [u8],
) -> FsResult<usize> {
    let path = reader.info().path().clone();
    let limit = filesystem.properties().limits().max_read_range_bytes();
    let mut position = offset;
    let mut filled = 0;
    if output.is_empty() || position >= reader.len() {
        return Ok(0);
    }
    let output_len = u64::try_from(output.len()).map_err(|_| {
        FsError::new(
            FsErrorKind::InvalidOptions,
            FsOperation::Read,
            "sample length cannot be represented",
        )
        .with_path(path.clone())
        .with_provider(filesystem.properties().info().provider_id())
    })?;
    position.checked_add(output_len).ok_or_else(|| {
        FsError::new(FsErrorKind::InvalidOptions, FsOperation::Read, "sample range overflows")
            .with_path(path.clone())
            .with_provider(filesystem.properties().info().provider_id())
    })?;
    let segment_limit = match limit {
        FileSystemLimit::Maximum(maximum) => usize::try_from(maximum).unwrap_or(usize::MAX),
        FileSystemLimit::Unknown | FileSystemLimit::Unbounded | FileSystemLimit::NotApplicable => usize::MAX,
    };
    if segment_limit == 0 {
        return Err(FsError::new(
            FsErrorKind::ResourceLimitExceeded,
            FsOperation::Read,
            "random-access sample cannot progress with a zero range limit",
        )
        .with_path(path.clone())
        .with_provider(filesystem.properties().info().provider_id()));
    }
    while filled < output.len() && position < reader.len() {
        let request_len = (output.len() - filled).min(segment_limit);
        let count = reader.read_at(position, &mut output[filled..filled + request_len])?;
        if count == 0 {
            break;
        }
        let count_u64 = u64::try_from(count).map_err(|_| {
            FsError::new(
                FsErrorKind::InvalidOptions,
                FsOperation::Read,
                "read count cannot be represented",
            )
            .with_path(path.clone())
            .with_provider(filesystem.properties().info().provider_id())
        })?;
        position = position.checked_add(count_u64).ok_or_else(|| {
            FsError::new(
                FsErrorKind::InvalidOptions,
                FsOperation::Read,
                "sample offset overflows",
            )
            .with_path(path.clone())
            .with_provider(filesystem.properties().info().provider_id())
        })?;
        filled += count;
    }
    Ok(filled)
}
```

<!-- example: random-access-sampling-async -->
```rust
//! Samples caller-owned storage asynchronously from one opened session.
//!
//! A finite provider range limit bounds each read request, not the sample's
//! total size. Errors or cancellation can follow partial writes, so discard
//! the output and do not reopen the path.
use qubit_fs::AsyncFileSystem;
use qubit_fs::FsError;
use qubit_fs::FsResult;
use qubit_fs::error::FsErrorKind;
use qubit_fs::error::FsOperation;
use qubit_fs::metadata::FileSystemLimit;
use qubit_fs::read::AsyncRandomAccessReader;

/// Reads a sample in provider-sized ranges, retaining one opened session.
///
/// `reader` must have been opened by `filesystem`, which supplies this sample's
/// configured limits and provider context.
///
/// A short positive read advances to the next offset. A zero read ends the
/// sample and returns the number of bytes filled. `Unknown` does not guarantee
/// that a backend accepts an arbitrarily large request. If this future is
/// cancelled or returns an error, discard `output`; the buffer may contain
/// partial data and this helper does not retry or reopen the path.
///
/// # Parameters
///
/// - `filesystem`: The filesystem that opened `reader` and supplies its range
///   limit and provider context.
/// - `reader`: The already-open asynchronous random-access reader to sample
///   from.
/// - `offset`: The starting byte offset in the opened resource.
/// - `output`: Caller-owned storage that receives sampled bytes.
///
/// # Returns
///
/// The number of bytes filled, which may be less than `output.len()` when the
/// reader reaches the end of the resource.
///
/// # Errors
///
/// Returns a contextual error when the range is invalid or a read fails. The
/// output may contain bytes from earlier reads or a partial read and must be
/// discarded on error.
pub async fn sample_async(
    filesystem: &AsyncFileSystem,
    reader: &mut AsyncRandomAccessReader,
    offset: u64,
    output: &mut [u8],
) -> FsResult<usize> {
    let path = reader.info().path().clone();
    let limit = filesystem.properties().limits().max_read_range_bytes();
    let mut position = offset;
    let mut filled = 0;
    if output.is_empty() || position >= reader.len() {
        return Ok(0);
    }
    let output_len = u64::try_from(output.len()).map_err(|_| {
        FsError::new(
            FsErrorKind::InvalidOptions,
            FsOperation::Read,
            "sample length cannot be represented",
        )
        .with_path(path.clone())
        .with_provider(filesystem.properties().info().provider_id())
    })?;
    position.checked_add(output_len).ok_or_else(|| {
        FsError::new(FsErrorKind::InvalidOptions, FsOperation::Read, "sample range overflows")
            .with_path(path.clone())
            .with_provider(filesystem.properties().info().provider_id())
    })?;
    let segment_limit = match limit {
        FileSystemLimit::Maximum(maximum) => usize::try_from(maximum).unwrap_or(usize::MAX),
        FileSystemLimit::Unknown | FileSystemLimit::Unbounded | FileSystemLimit::NotApplicable => usize::MAX,
    };
    if segment_limit == 0 {
        return Err(FsError::new(
            FsErrorKind::ResourceLimitExceeded,
            FsOperation::Read,
            "random-access sample cannot progress with a zero range limit",
        )
        .with_path(path.clone())
        .with_provider(filesystem.properties().info().provider_id()));
    }
    while filled < output.len() && position < reader.len() {
        let request_len = (output.len() - filled).min(segment_limit);
        let count = reader
            .read_at(position, &mut output[filled..filled + request_len])
            .await?;
        if count == 0 {
            break;
        }
        let count_u64 = u64::try_from(count).map_err(|_| {
            FsError::new(
                FsErrorKind::InvalidOptions,
                FsOperation::Read,
                "read count cannot be represented",
            )
            .with_path(path.clone())
            .with_provider(filesystem.properties().info().provider_id())
        })?;
        position = position.checked_add(count_u64).ok_or_else(|| {
            FsError::new(
                FsErrorKind::InvalidOptions,
                FsOperation::Read,
                "sample offset overflows",
            )
            .with_path(path.clone())
            .with_provider(filesystem.properties().info().provider_id())
        })?;
        filled += count;
    }
    Ok(filled)
}
```

### Listing metadata and stream completion

`ListOptions::with_include_metadata(true)` requires metadata on every returned
entry. If an entry has no metadata, the stream fails instead of returning a
metadata-free entry. For the synchronous `DirectoryStream`, the first
`next_entry()` that returns `None` observes EOF and ends the stream; subsequent
calls return `InvalidState`. A stream that fails must be reopened before another
enumeration attempt.

### Temporary publication cleanup

A successful `PersistOutcome` remains successful when its cleanup state is
`ResidualTemporaryContainer`. Do not repeat publication or clean up the
published target. `Complete` means the private temporary container was removed;
`ResidualTemporaryContainer` means publication succeeded but private data
remains. It is not a publication failure and does not leave the published source
under the handle's control. The outcome retains `diagnostics()` whose keys
passed sensitivity checks, with values unchanged. Providers must sanitize
diagnostic values before storing them. The portable API
does not locate or retry cleanup of a private container, and providers do not
promise background cleanup. A handle in `Persisted` or `Kept` state is terminal;
later `cleanup`, `persist`, and `keep` calls are rejected.

Dropping a synchronous `TempFile` or `TempDirectory` in `Owned` or
`CleanupRequired` state calls provider cleanup synchronously on the current
thread. It may perform I/O or block, and Drop ignores cleanup errors. Call
`cleanup()` explicitly when the result matters. If that call fails and the
state remains `CleanupRequired`, Drop may make another best-effort attempt;
cleanup is not guaranteed to be called only once. The facade does not call
session cleanup from Drop in `Cleaned`, `Persisted`, `Kept`, or `Indeterminate`
state. Async handles and rejected handles follow their separate cancellation
and explicit-recovery contracts; do not infer that every temporary handle
automatically deletes its resource. See [temporary resources in the design](file_system_design.md#temporary-resources).

Dropping an unpolled cleanup future changes nothing. Cancelling cleanup after it
returns `Pending` leaves source authority indeterminate while preserving whether
the target was already known to be published or not published. Later `persist`
or `keep` calls are rejected and retain that distinction in their failure
snapshot. This does not authorize another source mutation.

## Managed operations and 0.3 migration

Version ^0.6 keeps the existing direct methods on both `FileSystem` and
`AsyncFileSystem` as explicitly **non-managed** operations. They do not acquire
cancellation, release, or settlement tracking from `qubit-operation`. For
binding submissions, the supplied manager view determines the target: a root
manager view submits at the manager root, while `scope.manager()` retains the
parent target represented by that view. `FsExecutionBinding::with_group`
adds group ownership to the current target, including a parent target.
Separately, a facade's `submit_*_in` method receives an active parent scope and
submits its child under that scope. The examples below use a root manager view;
use a parent manager view or pass the scope to the facade when parent ownership
is intended. The filesystem library does not create a replacement root manager
or retain a borrowed scope.

The legacy direct facade methods use the facade's own SPI and cached
properties, and their validation is owned by the facade; they remain
non-managed. In contrast, managed facade `submit_*_in` methods take an explicit
provider. That provider owns managed preparation and provider-specific
preflight, while the parent manager owns admission and child identity. A
preparation or admission rejection returns the unclaimed request. These methods
do not substitute the facade's SPI or cached properties for the provider.

<a id="managed-read-example"></a>

<!-- example: managed-read -->
```rust
use qubit_fs::FsExecutionBinding;
use qubit_fs::FsOwnedReadRequest;
use qubit_fs::Path;
use qubit_fs::ReadAllOptions;
use qubit_fs_documentation_examples::managed_read_support::MemoryReadProvider;
use qubit_operation::ManagerOptions;
use qubit_operation::OperationManager;
use qubit_operation::OperationOutcome;
use qubit_operation::ShutdownMode;

pub fn read_report() -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let manager = OperationManager::new(ManagerOptions::default())?;
    let provider = MemoryReadProvider::new();
    let binding = FsExecutionBinding::new(manager.clone());
    let request = FsOwnedReadRequest {
        path: Path::parse("/report.txt")?,
        options: ReadAllOptions::default(),
    };
    let mut operation = binding
        .submit_read_all(&provider, request)
        .map_err(|failure| std::io::Error::other(format!("managed read rejected: {failure:?}")))?;
    let outcome = operation.wait_outcome()?;
    let bytes = match outcome {
        OperationOutcome::Succeeded(bytes) => bytes,
        other => return Err(format!("unexpected managed read outcome: {other:?}").into()),
    };
    assert_eq!(bytes, b"report ready");
    operation.wait_settlement()?;
    let _shutdown = manager.request_shutdown(ShutdownMode::Drain).wait()?;
    Ok(bytes)
}

pub fn rejected_request() -> (FsOwnedReadRequest, bool) {
    let manager = OperationManager::new(ManagerOptions::default()).expect("manager creation succeeds");
    let provider = MemoryReadProvider::rejecting();
    let binding = FsExecutionBinding::new(manager.clone());
    let request = FsOwnedReadRequest {
        path: Path::parse("/report.txt").expect("valid path"),
        options: ReadAllOptions::default(),
    };
    let failure = match binding.submit_read_all(&provider, request) {
        Ok(_) => panic!("provider preparation must reject"),
        Err(failure) => failure,
    };
    let (admission, preparation, request) = failure.into_parts();
    assert!(admission.is_none());
    assert!(preparation.is_some());
    let _shutdown = manager
        .request_shutdown(ShutdownMode::Drain)
        .wait()
        .expect("manager shuts down");
    (request, provider.io_started())
}
```

The sync and async examples both submit through a root manager view; a group binding layers group ownership onto its current target, and a parent view preserves parent ownership as described above. The async form uses the application's manager and an async shutdown observer. It awaits both the typed outcome and settlement; it does not select a runtime. The fixture helper [`shutdown_manager_async`](https://github.com/qubit-ltd/rs-fs/blob/dev-starfish/tests/fixtures/documentation_examples/src/managed_read_support.rs) shows the complete shutdown wait path.

When the last publisher releases an effect reservation before publishing a
fact, the snapshot becomes `FsEffectSnapshot::Closed` and final-effect waits
return `FsEffectObservationError::PublisherClosed`. This means no final fact
can be obtained; the provider effect remains unknown. A stopped child also
does not prove that an already-started provider effect was rolled back.

<a id="managed-read-async-example"></a>

<!-- example: managed-read-async -->
```rust
use qubit_fs::FsExecutionBinding;
use qubit_fs::FsOwnedReadRequest;
use qubit_fs::Path;
use qubit_fs::ReadAllOptions;
use qubit_fs_documentation_examples::managed_read_support::MemoryReadProvider;
use qubit_fs_documentation_examples::managed_read_support::shutdown_manager_async;
use qubit_operation::ManagerOptions;
use qubit_operation::OperationManager;
use qubit_operation::OperationOutcome;

pub async fn read_report_async() -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let manager = OperationManager::new(ManagerOptions::default())?;
    let provider = MemoryReadProvider::new();
    let binding = FsExecutionBinding::new(manager.clone());
    let request = FsOwnedReadRequest {
        path: Path::parse("/report.txt")?,
        options: ReadAllOptions::default(),
    };
    let mut operation = binding
        .submit_read_all_async(&provider, request)
        .map_err(|failure| std::io::Error::other(format!("managed read rejected: {failure:?}")))?;
    let outcome = operation.wait_outcome().await?;
    let bytes = match outcome {
        OperationOutcome::Succeeded(bytes) => bytes,
        other => return Err(format!("unexpected managed read outcome: {other:?}").into()),
    };
    assert_eq!(bytes, b"report ready");
    let _settlement = operation.wait_settlement().await;
    shutdown_manager_async(&manager).await?;
    Ok(bytes)
}

pub async fn rejected_request_async() -> (FsOwnedReadRequest, bool) {
    let manager = OperationManager::new(ManagerOptions::default()).expect("manager creation succeeds");
    let provider = MemoryReadProvider::rejecting();
    let binding = FsExecutionBinding::new(manager.clone());
    let request = FsOwnedReadRequest {
        path: Path::parse("/report.txt").expect("valid path"),
        options: ReadAllOptions::default(),
    };
    let failure = match binding.submit_read_all_async(&provider, request) {
        Ok(_) => panic!("provider preparation must reject"),
        Err(failure) => failure,
    };
    let (_, _, request) = failure.into_parts();
    shutdown_manager_async(&manager).await.expect("manager shuts down");
    (request, provider.io_started())
}
```

For writes, copies, and renames, use the corresponding `submit_*` method with an
`FsEffectSlotPool`. These return an operation plus an independent read-only
effect observer. Inspect the typed outcome and effect fact as needed, return all
resource references, and then wait for settlement. An early `Stopped` outcome
does not prove that a provider effect was rolled back. Settlement confirms
resource release; it does not change a separately observed publication fact.
Do not wait for settlement while retaining a resource reference that settlement
itself must release.

The reservation is the sole publisher. Publish a state fact with
`reservation.publish(FsEffectFact::State(state))`; the observer has no
`publish` or `publish_fact` operation. Each live `wait_final_async()` future
has one private registration identified by that future. Re-polling replaces
its waker, and different futures remain separate even if they share a waker.
Dropping the future or returning `Ready` unregisters it; replacing a waker
releases the old one. Publication removes registrations under the lock and
wakes them after unlocking. Live registrations therefore track active waiting
futures rather than poll count.

The independent `tests/fixtures/core_consumer` Cargo test exercises the
synchronous public API through a source-only sibling dependency. The
documentation checker only compares guide snippets with checked-in example
sources as text. Rustdoc builds and executable example integration provide
separate evidence; none of these checks establishes compatibility with a
package installed from crates.io.

The migration breaks the provider SPI deliberately. Providers add the
`ManagedFsReadSpi`, `ManagedFsMutationSpi`, and `ManagedFsTreeSpi` preparation
contracts and return owned requests unchanged when preparation rejects them.
Preparation reserves capacity but performs no I/O; activation follows manager
admission. Unclaimed requests can be recovered from a failed submission, while
failures after claim are represented by the operation's typed outcome. A
provider must retain cleanup ownership until cleanup or recovery is confirmed.

`ProviderOperations` records implemented entry points. The synchronous and
asynchronous capability profiles map those entry points separately to
`Unsupported`, `Conditional`, or `Guaranteed` support. An entry point alone
establishes at most conditional support; it does not imply snapshot reads,
atomic publication, durability, or any other stronger guarantee. Required
guarantees that cannot be met must be rejected before side effects.

`async` is opt-in and only exposes async APIs. It does not start a thread or
choose an executor. Keep the application manager alive while managed work and
cleanup remain active. At application shutdown, finish or retain recovery work,
close filesystem-owned services/groups, and then shut down the shared manager
once no other client needs it. This crate does not close an application-owned
manager on the caller's behalf.

## Further reading

- [README](../README.md)
- [中文用户手册](user_guide.zh_CN.md)
- [Architecture design](file_system_design.md)
- [中文架构设计](file_system_design.zh_CN.md)
- [API documentation on docs.rs](https://docs.rs/qubit-fs)
- [Repository](https://github.com/qubit-ltd/rs-fs)

<a id="managed-operations-and-03-migration"></a>
