# Qubit FS architecture and recovery contracts

[中文设计](file_system_design.zh_CN.md) · [User guide](user_guide.md)

This document describes the ^0.6 design. It separates application policy,
provider capabilities, publication facts, and resource ownership. Rust 1.100.1,
edition 2024, an empty default feature set, and opt-in `async` remain the baseline.

## Layers and ownership

```mermaid
flowchart TD
    App[Application] --> Facade[FileSystem / AsyncFileSystem]
    Registry[rs-fs-registry configuration and resolution] --> Facade
    Facade --> SPI[qubit_fs::spi requests and sessions]
    SPI --> Adapter[Provider adapter]
    Adapter --> Native[Native implementation / provider SDK]
    Testkit[rs-fs-testkit contract suite] --> Facade
```

The facade owns deterministic validation, limits, context enrichment, opened
identity checks, outcome validation, and bounded composite operations. The SPI
owns provider extension points. Adapters translate logical requests and native
results without inventing guarantees. Native libraries own OS/SDK behavior.
Registry owns provider selection and configuration, not filesystem algorithms.
Testkit exercises public facades with provider-owned observation hooks.

The core does not depend on a local backend, registry discovery, a network SDK,
or an executor. Public values are grouped by read/write/copy/directory/temp and
other domains. Private helpers belong to their owning domain. Synchronous and
asynchronous operations share proven policy rules, not a generic operation engine.

## Configured filesystems, names, and trust boundaries

A provider can create many configured filesystems with distinct roots, buckets,
endpoints or credentials. Identity and logical path form part of resource
identity; a `Path` alone cannot name an arbitrary cross-filesystem resource.
A registry resolution binds a facade, logical path, and canonical URI.

`Path` supports hierarchical and literal object-key semantics. Facades validate
accepted absolute/relative forms and declared component/path limits. Host-path
conversion belongs to the local adapter, including non-UTF-8 and percent-escape
handling. Core parsing cannot enforce a native root authority by itself.
Appending to a hierarchical `/` root omits one separator; literal object-key
paths preserve their text, so appending to `/` produces `//x`. Append does not
reparse or normalize provider text.

`Uri` is secret-free canonical text interpreted with filesystem context.
Username-only authority is allowed; passwords, sensitive query fields and
fragments are rejected. `ConnectionUri` is configuration ingress and retains
controlled access to original text while redacting formatting. Explicit policies
can add sensitive names but cannot weaken the standard floor. Provider-private
credentials must be consumed before canonical URI construction. Unredacted text
must not flow into diagnostics, metadata, serialization or cache keys.

## Properties, primitive dispatch, and envelopes

`FileSystemSpi::properties()` and its async counterpart return
`ProviderProperties`: stable identity, `ProviderOperations`, declared
capabilities, limits, path constraints and symlink policy. The facade captures
this once and derives application-facing `FileSystemProperties`. Properties are
immutable and reading them performs no I/O.

The declared capability dependency graph is:

| Derived capability | Required base capability |
| --- | --- |
| `RangeRead`, `ConditionalRead`, `ChecksumValidation` | `Read` |
| `Append`, `ConditionalWrite`, `AtomicReplace`, `DurableWrite` | `Write` |
| `RecursiveDelete`, `ConditionalDelete` | `Delete` |
| `AtomicRename`, `DurableRename` | `Rename` |
| `ServerSideCopy`, `AtomicFileCopy`, `AtomicTreeCopy`, `DurableFileCopy`, `DurableTreeCopy` | `Copy` |

This table expands to the sixteen pairs in `CAPABILITY_DEPENDENCIES`. A
conditional derived capability requires a supported base; a guaranteed derived
capability requires a guaranteed base. `ProviderProperties` is the provider
declaration, while `FileSystemProperties` is the facade's validated effective
view. `ProviderOperations` selects primitive dispatch; capabilities describe
semantic guarantees.

Concrete primitive availability and effective capabilities are separate.
Dispatch consults `ProviderOperation`; a facade composite can be available
without a native fast path. A regular-file stream copy uses eligible reader and
writer primitives when native copy is absent or explicitly declines without
effects. Advertising a capability without its required primitive is rejected.
Optional/required request guarantees are still checked for each operation.

Requests under `qubit_fs::spi` carry facade-validated paths and resolved options.
Providers return envelopes rather than constructing application handles.
`stat` returns `FsResult<StatResponse>`: path-bound metadata. The facade checks
the response path before exposing `FileMetadata`. Opened readers, writers, and
temporary resources carry identity information that the facade verifies before
conversion into facade-owned handles. Directory streams are constrained by the
requested scope and options; the facade validates each returned entry path
against those constraints. The directory-stream SPI does not expose an opened
identity to validate.

The pipeline is: validate request → check capabilities and limits → dispatch
provider primitive → validate the applicable opened identity, entry paths, and
outcome → enrich typed results. Invalid provider success is a contract
violation, not permission to invent a successful fallback or repeat an
operation that may already have published.

## Managed submission ownership

Legacy direct facade methods use the facade's SPI and cached properties; the
facade owns their deterministic preflight, and the calls remain non-managed.
Managed facade `submit_*_in` methods instead accept an explicit provider and an
active parent scope. The provider owns its preparation and provider-specific
preflight, while the manager decides admission and records the child under that
parent. A closed parent rejects before claim, and rejection returns the owned
request. A stop after admission propagates to the child but cannot establish
that provider effects were rolled back. These methods do not use the facade's
SPI or cached properties as a substitute for the explicit provider.

The bound receiver is the manager view that determines the submission target:
a root manager view passed to `FsExecutionBinding::new` targets the manager
root, while `scope.manager()` passed to it retains that view's parent target.
`with_group` layers service-group ownership onto the current target, including
a parent target. Separately, a facade `submit_*_in` call receives an active
parent scope as an argument and submits its child under that scope. The
user-guide examples identify their manager as a root manager view; use a parent
manager view or the facade scope argument when parent ownership is intended.
The filesystem crate never creates a replacement manager root or retains a
borrowed scope.

## Publication and failure facts

Publication, source/staging cleanup, and recovery-handle ownership are distinct.
Errors preserve operation, provider and path context. Stream errors recover
embedded filesystem context without requiring source-message formatting.
`exists` maps only `NotFound` to false.

For managed effects, `FsEffectReservation` is the sole publisher of the final
`FsEffectFact`; an observer only reads the snapshot and waits. Publish a state
through `reservation.publish(FsEffectFact::State(state))`. Each live async wait
future owns one private registration keyed by that future's identity. Polling
again replaces its waker, while separate futures retain independent
registrations. A future unregisters on drop or when it becomes ready, and a
replaced waker is released. Publication removes registrations under the lock
and wakes them after unlocking, so callback code does not run under the
registration lock. Registration count is bounded by live waiting futures, not
by total poll count.

If the final reservation is released while its snapshot is still pending, the
snapshot becomes `FsEffectSnapshot::Closed` and final waits return
`FsEffectObservationError::PublisherClosed`. This means no final fact can be
obtained; the provider effect remains unknown.

Writer opening has a deliberately conservative rule:

| Opening evidence | Whole write | Whole copy |
| --- | --- | --- |
| Facade rejection before provider I/O | `NotPublished` | `Unchanged` |
| Explicit `Unchanged`, no indeterminate kind/effect | `NotPublished` | `Unchanged` |
| Missing effect, `Applied`, `PartiallyApplied`, or uncertainty | `Indeterminate` | `Indeterminate` |

An `Indeterminate` error kind wins over a conflicting unchanged annotation.
Opening effects can concern parent creation or staging, so `Applied` does not
prove complete file publication. Original error effects remain available for
diagnostics. `AlreadyExists + Skip` succeeds only with explicit unchanged proof.
SPI default unsupported opens are unchanged because they perform no I/O. An
adapter may annotate pure path/option conversion failures, but not unknown
native I/O solely from an error name.

This mapping applies only to opening. Commit failures retain their typed state,
including `RetryableNotPublished`, `NotPublished`, `Published`, or
`Indeterminate`. Copy additionally models partial publication. A known published
result remains published when later guarantee checking or cleanup fails.
Neither the absence of a writer nor successful cleanup proves no target effect.
Only `RetryableNotPublished` permits an explicit repeat commit; `NotPublished`
is terminal and allows only aborting a retained writer to release its
still-owned session or staging resources. A staged replacement of an existing
`/report` that fails before publication leaves the old `/report` intact;
cleanup must not delete the target path. `Published` must not be resent, and
`Indeterminate` requires reconciliation. No write/copy failure triggers an
implicit retry.

For streamed copy, an opened `WriterState::Open` does not establish destination
isolation. A read, write, or deadline failure before a confirmed commit or abort
result is `Indeterminate`, including when no bytes were accepted; commit
failures use the provider's typed `WriteFailureState`. `Unchanged` requires
explicit non-publication evidence. Recovery or abort after failure preserves
the original copy-failure state and statistics snapshot, so later cleanup
facts remain separate. Never infer retry safety from the absence of commit.

Direct synchronous and asynchronous writers keep two additional facts without
changing `WriterState`: `has_confirmed_publication()` is monotonic history for
explicitly confirmed publication, while `cleanup_state()` records cleanup
progress independently. `false` publication history is not proof of no side
effects. A successful commit, a `Published` commit failure, or an abort that
reports `Published` confirms history; later cleanup cannot retract it. Every
successful abort completes cleanup regardless of its publication outcome, and
an error or cancellation after polling leaves cleanup `Indeterminate`. An
unpolled async abort changes neither fact. Drop eligibility continues to follow
the existing lifecycle state and cleanup completion rules.

## Owning asynchronous whole-file writes

The public entry point consumes `Path`, `Vec<u8>`, and `WriteOptions`, returning
`Result<AsyncWriteAllOperation, AsyncWriteAllOperationFailure>`. The operation
owns a cheap filesystem clone and has no borrowing lifetime. `filesystem()` and
`path()` permit reconciliation when opening did not return a writer.

```mermaid
stateDiagram-v2
    Ready --> Running: first execute poll
    Running --> Completed: successful commit
    Running --> Failed: explicit failure or cancellation
```

Only `Ready` may execute. Dropping an unpolled execution future leaves it ready.
Cancellation after polling records `Failed(Indeterminate)`, confirmed bytes, and
any opened writer. An opening cancelled before a writer is returned still needs
reconciliation. Repeated execution returns `InvalidState` without changing
historical facts or calling the provider.

Execution borrows the payload from the operation rather than moving it into the
future. Cancellation and failure retain the full payload allocation;
`remaining_bytes()` is only a borrowed view of the suffix after confirmed
writes. Resumption is valid only when the provider accepts the retained session
as resumable and the confirmed offset is authoritative; the suffix view alone
does not make a retry safe. Confirmed byte counts include only completed
successful writes, including short writes, never an in-flight or failed call.
On success, the operation snapshots the count, releases the committed writer,
and frees the payload allocation. Failures retain a relevant writer, including
published failures that still require cleanup. Taking the writer transfers
responsibility; later recovery does not rewrite the operation's historical
snapshot. Debug omits payload and provider-session contents. The old async
`write_all` and failure wrapper are removed; synchronous `write_all` retains
its natural synchronous ownership model.

Async copy follows the same ownership principle with its own copy statistics.
The two operations share opening evidence rules but keep domain-specific state.
Drop does not start a runtime or confirm asynchronous network cleanup. Applications
must keep recovery ownership through explicit cleanup and preserve both primary
and cleanup errors.

## Copy, listing, deadlines, and guarantees

Native `try_copy` may complete, explicitly decline without effects, or fail.
Only the first two outcomes allow success or eligible fallback. The fallback is
bounded file-like streaming. Required atomicity does not categorically exclude
it: with the `Fail` conflict policy, a file or object copy can stream after a
side-effect-free decline. For that path, `CopyOptions::validate_against`
must accept the required `AtomicFileCopy` capability and the target writer
must satisfy `AtomicReplace`; `AtomicReplace` alone is insufficient for copy
preflight. The facade passes Required atomicity to its `CreateNew` writer and
validates the achieved atomicity at commit. `Skip` with Required atomicity and
`Overwrite` remain ineligible.

The streamed fallback stats the source first and rejects unsupported metadata
or a known length over the configured limit before opening the reader. After
opening it, metadata from that reader takes precedence when present; otherwise
the stat result is reused. The selected metadata is checked again before the
destination writer opens, and its resource kind supplies successful copy
accounting. Providers are not required to return reader metadata. The byte
limit bounds bytes transferred to the writer: a read chunk that would exceed
it may already have been consumed from the source, but is rejected before any
of that chunk is written. These checks do not promise continuous source
identity across the stat and open calls.

Required server-side or durable copy, tree copying, metadata preservation,
parent creation, continue-on-error, and a changed symlink policy remain outside
the fallback policy; the actual source must be file-like. Required atomicity
does not imply durability. Requirements that cannot be satisfied are rejected
before side effects where determinable.
An unsupported required server-side request is rejected before dispatch.
Conditional `ServerSideCopy` support permits an attempt, but the completed
outcome must report `CopyMethod::ServerSide`; streamed fallback is not allowed.
`max_entries` is a source-entry processing budget that providers must enforce
before handling each entry. Completed-resource and skipped statistics provide
a checked lower bound for facade validation; failed counts are checked
independently because the summary does not prove disjointness. `overwritten` is
not counted again. These fields cannot prove the provider's total scan count.
If the writer publishes non-atomically, the facade reports a provider-contract
violation while retaining the `Published` fact; do not retry or roll back that
copy.

Copy deadlines are cooperative cumulative budgets starting at operation
construction. Checks surround provider work and stream stages. They do not
interrupt an arbitrary pending provider future. Provider errors stay primary;
timeout after confirmed publication preserves publication and successful stats.
An expired deadline after an eligible Skip returns the deadline error with the
skipped count and known publication state retained; callers must not interpret
that error as a completed copy.

`NonSensitiveMetadata` rejects keys recognized as sensitive by the standard
policy when added and hides values from automatic `Debug` output. It retains
values unchanged: reading them through an accessor does not make them safe to
log. Providers sanitize native errors, URIs, and SDK output before storing
diagnostics, while applications apply their own policy before explicit export.

`CopyMethod::Streamed` names only the facade-owned streamed fallback. A provider
must not report it in a completed `try_copy` outcome; provider-managed
client-side streaming reports `CopyMethod::Native`. `Clone`, `ServerSide`, and
`Mixed` retain their corresponding provider strategy classifications.

Directory streams are incremental and can fail after earlier entries. They are
not snapshots. `Subtree` preserves hierarchical boundaries. `LiteralPrefix`
compares raw object-key text relative to `ListScope::Path`, or complete logical
keys for `ListScope::Namespace`; it does not decode or normalize keys. List/copy symlink overrides remain scoped to each operation.
For hierarchical paths, `Subtree` selects the named path and its descendants;
`recursive = false` does not remove that filter scope, while `max_depth` bounds
returned descendant depth from the list root.
Without a filter, non-recursive listing limits descendants to immediate
children, and a provider may also return the listed root itself. Applications
that recurse through returned directories must skip an entry equal to that root.

Dropping a polled `AsyncDirectoryStream::next_entry_async()` future marks the
stream `Failed`, because the provider may have advanced. Further reads return
`InvalidState` without another provider call. The SPI does not promise rewind or
resume. Reopen the stream and let the application deduplicate or reconcile
results; re-enumeration has no snapshot, stable-order, or duplicate-free
guarantee. Synchronous `DirectoryStream::next_entry()` completes inline and has
no future-drop cancellation boundary.

Native copy `Declined` is the facade's permission to stream-fallback and
therefore requires no external change and no remaining cleanup responsibility.
Changed or uncertain effects must be represented as `SpiCopyFailure`. A
successful temporary publication remains successful when
`PersistOutcome::cleanup_state()` is `ResidualTemporaryContainer`; callers must
not repeat publication or remove the published target. The portable API does
not expose private-container cleanup retry or promise provider background work.
Listing with `include_metadata = true` fails if an entry lacks metadata. A
synchronous directory stream returns `None` at its first EOF observation and
rejects later reads with `InvalidState`; after failure it must be reopened.

Atomicity and durability are independent. `WriteOutcome`, `RenameOutcome`,
and `CopyOutcome` expose durability facts alongside applicable atomicity,
publication/copy method and metadata. `PersistOutcome` reports publication and
cleanup without a durability field; persistence success does not establish durability. `PersistOptions`
defaults to `overwrite = false`, `AtomicityRequirement::Required`,
`MetadataPreservePolicy::Portable`, and `create_parent = false`. Required
atomicity does not imply durability; applications may explicitly request
`AtomicityRequirement::Preferred` when weaker atomicity is acceptable, without
guaranteeing persistence success. Required guarantees are validated both before
dispatch where possible and after outcomes.
Rename remains a same-filesystem primitive, not a cross-filesystem move protocol.

Metadata-preservation policies select a requested category, not a portable
field-by-field guarantee. Providers document required, best-effort, and
excluded fields for each copy or persist operation. `CopyOutcome` records the
provider's declared category and facade validation compares that category; it
does not verify every target field. `PersistOutcome` has no field-level
preservation evidence. See [provider metadata contracts](provider_guide.md#metadata-preservation).

## Temporary resources

Temporary file/directory handles own cleanup responsibility and expose explicit
`cleanup`, `keep`, and `persist`. Child creation validates relative paths and
prevents escaping the owned temporary namespace. Drop cleanup is best effort
where supported and is not a substitute for confirmation.

For synchronous `TempFile` and `TempDirectory`, Drop calls provider cleanup on
the current thread only in `Owned` and `CleanupRequired`; it may block and its
cleanup error is ignored. Explicit `cleanup()` is required when the result
matters. If cleanup fails while the state remains `CleanupRequired`, Drop may
try again. In `Cleaned`, `Persisted`, `Kept`, and `Indeterminate`, the facade
does not call session cleanup from Drop. Async and rejected handles retain
their separate cancellation and recovery behavior. See the [user guide](user_guide.md#temporary-publication-cleanup).

When a request supplies a parent, the facade also validates the returned
location after filesystem identity and resource-kind checks. Hierarchical paths
must be strict component descendants; a provider may project a relative parent
to an absolute logical path when preserving its exact component prefix, while
an absolute parent requires an absolute result. Object keys must begin with the raw parent
prefix, with equality permitted. Provider-specific semantics and an absent
parent have no inferred location rule. This lexical relation is not a host
filesystem permission or symlink boundary.

`PersistOutcome` distinguishes successful private-container removal
(`Complete`) from successful publication with residual private data
(`ResidualTemporaryContainer`). The latter is not a publication failure and
does not keep the published source under handle control. The outcome preserves
diagnostics whose keys passed sensitivity checks, with values unchanged;
providers must sanitize values before storage. The portable API exposes no private-container locator or cleanup
retry. A `Persisted` or `Kept` handle is terminal, so later `cleanup`, `persist`,
and `keep` calls are rejected.

| Persist failure state | Target fact | Source responsibility |
| --- | --- | --- |
| `NotPublished` | Not published | Retained |
| `NotPublishedSourceIndeterminate` | Not published | Mutation authority is uncertain; read-only reconciliation only |
| `NotPublishedSourceCleanupRequired` | Not published | Only residual cleanup is permitted |
| `NotPublishedSourceReleased` | Not published | Released |
| `PublishedSourceRetained` | Published | Retained |
| `PublishedSourceIndeterminate` | Published | Mutation authority is uncertain; read-only reconciliation only |
| `PublishedSourceReleased` | Published | Released |
| `Indeterminate` | Uncertain | Must reconcile |

The provider reports publication for the current attempt, while the facade
retains a lifecycle recovery snapshot. For example, a retry rejected before
provider I/O is not a new publication, but the returned facade failure may keep
an earlier `PublishedSource*` state and `publication_target()`. Conversely, a
provider's `NotPublished` result for a later call cannot erase that historical
target. The confirmed target is preserved when a later request names another
target, fails validation, cleanup fails, or an asynchronous lifecycle future is
cancelled. Source-indeterminate states remain indeterminate across ordinary
errors; a path-validation failure cannot restore ownership. `PersistOutcome`
records actual publication and cleanup information; source release and target
rollback must never be conflated.

## Verification and maintenance

Core tests cover opening evidence and Skip parity, short writes and failures,
success counts, empty payloads, cancellation stages, repeated execution and
recovery ownership. Pending tests use controlled polling rather than sleeps.
Testkit's async write catalog requires owning-operation, repeated-execute, and
open/write/flush/commit cancellation evidence. Providers must acknowledge a
stage through `WriteCancellationProbe`. When Write capability is unavailable,
these checks are not applicable. When Write is advertised but a stage
acknowledgement probe is missing, the check is `SkippedOptional` with a
non-empty reason. The default `run.assert_satisfied()` accepts these optional
skips; an executed probe failure still fails the run. A missing applicable
probe keeps `run.all_applicable_checks_verified()` false. Use
`run.assert_satisfied_with(&[check_id])` when a particular optional probe is a
release requirement. These `run` methods include execution and cleanup results;
report-only evidence checks do not. Sync catalogs exclude async requirements.

The documentation checker compares marked guide snippets as text with the
checked-in sources under `tests/fixtures/documentation_examples/src`; it does
not compile or run those examples. The separate `tests/fixtures/core_consumer`
package is an independent synchronous Cargo test of the core public API. Neither
check runs the local adapter or verifies async recovery. Rustdoc builds,
executable example integration, and package link checks provide separate
evidence. Default/all-feature tests, downstream integration, benchmarks, fuzz
compilation and actual coverage provide other evidence.
Coverage thresholds must not be lowered to hide missing behavior. A green
subset is not a claim of
full platform or repository-wide compliance.

The maintenance boundary is targeted policy/lifecycle helpers and documented
public contracts. No generic all-operation engine, provider runtime, or native
I/O algorithm rewrite is introduced by the recovery work.

## Listing scopes and bounded reads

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

## Opening failures and recovery in ^0.6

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

Whole-write and copy recovery uses `WriterRecovery` / `AsyncWriterRecovery`:
match `Opened` for a validated writer and `Rejected` for cleanup-only authority.
Use `recovery`, `recovery_mut` where available, and `take_recovery` instead of
the removed writer-only accessors. Synchronous `WriteAllFailure::state()` and
`written_bytes()` capture immutable failure facts, including short writes and
exact commit states; abort or transferring recovery never changes those facts.
The failure's `into_parts` returns error, state, confirmed bytes, and recovery.
A copy collision during opening can count as Skip only when the provider failed
with proven unchanged effects and no rejected session. Invalid opened identities
remain indeterminate failures.
## Read windows and allocation limits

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

`open_random_access_reader` is a separate optional facade operation for
consumers that need several non-sequential samples from one object. Providers
declare `ProviderOperation::OpenRandomAccessReader` (value 11), which depends
on `Read`; the default SPI method returns `UnsupportedOperation` without I/O.
No global capability is added and support is not inferred from `RangeRead`.

The provider returns one session with identity and metadata captured from that
same opened object. Metadata must identify a regular file or an object and
include a known length; zero is valid. Directories, symlinks, prefixes, other
resource kinds, and missing lengths violate the provider contract. The facade
validates the envelope and caches its length as the readable upper bound. It is
not a content snapshot: in-place mutation may be visible, truncation may cause
short reads or EOF, and growth beyond the cached length is not exposed. Reads
use caller buffers and independent offsets; the provider must not resolve the
path again. Short reads are valid. An empty
buffer returns zero without observing EOF; a non-overflowing request at or
beyond the open-time length also returns zero without provider I/O. For a
non-empty in-range provider request, zero means that request observed EOF. An
over-reported count is a contract violation. On errors,
the buffer may contain partial data and must be discarded. Applications may
fall back to legacy path reads only when opening reports
`UnsupportedOperation` or `UnsupportedCapability`; after another open error,
or after a read error, they must not reopen by path.

The async session uses an exclusive pinned borrow. Dropping an unpolled future
performs no provider I/O; cancellation of a pending future ends the buffer
borrow but does not guarantee remote work stopped. The provider must preserve
the opened-object binding, permit a later request at a new offset, and ensure
no background work retains or mutates the buffer after cancellation.
