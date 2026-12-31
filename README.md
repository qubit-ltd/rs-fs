# Qubit FS

[![Rust CI](https://github.com/qubit-ltd/rs-fs/actions/workflows/ci.yml/badge.svg)](https://github.com/qubit-ltd/rs-fs/actions/workflows/ci.yml)
[![Coverage](https://img.shields.io/endpoint?url=https://qubit-ltd.github.io/rs-fs/coverage-badge.json)](https://qubit-ltd.github.io/rs-fs/coverage/)
[![Crates.io](https://img.shields.io/crates/v/qubit-fs.svg?color=blue)](https://crates.io/crates/qubit-fs)
[![Rust](https://img.shields.io/badge/rust-1.100.1+-blue.svg?logo=rust)](https://www.rust-lang.org)
[![License](https://img.shields.io/badge/license-Apache%202.0-blue.svg)](LICENSE)
[![中文文档](https://img.shields.io/badge/文档-中文版-blue.svg)](README.zh_CN.md)

`qubit-fs` is a provider-neutral, synchronous and asynchronous filesystem
abstraction for Rust 1.100.1 or later. It supplies application-facing concrete
facades—`FileSystem` and `AsyncFileSystem`—instead of choosing a storage backend
or an async runtime for you.

## Quick Start

The public crates.io index checked on 2026-11-24 lists `qubit-fs` only through
0.3, so version ^0.6 is not installable from the registry. For now, create an
independent Cargo project (for example `report-app`) beside `rs-fs`, put the
marked dependency block below in its `Cargo.toml`, and copy the complete program
in the [Direct-call compatibility example](#direct-call-compatibility-example)
to `report-app/src/main.rs`. Run it with
`cargo run --manifest-path ../report-app/Cargo.toml`; it prints `report ready`.
The core library and local adapter paths point to sibling checkouts. The
automated consumer fixture tests only the core crate.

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

The default feature set is empty: it exposes the synchronous API and does not
start threads. The optional `async` feature exposes async APIs without selecting
an executor. Version ^0.6 introduces owned provider operations and explicit
execution bindings; see the [managed operation migration](doc/user_guide.md#managed-operations-and-03-migration)
and [provider guide](doc/provider_guide.md#managed-spi-migration).

## Direct-call compatibility example

A report job can keep its reads and writes on `FileSystem` while provider setup
chooses the storage authority. This example creates an isolated local root,
writes a report, reads it with a 1 KiB limit, and prints `report ready`.
The temporary directory is removed when the demo ends. This direct-call example
shows the non-managed compatibility API. The referenced `qubit-fs-local` release
is not asserted to implement the ^0.6 SPI; use a provider built for ^0.6 before
using the snippet as an integration example.

The Quick Start program demonstrates integration with `qubit-fs-local`; its
source is maintained under `tests/fixtures/documentation_examples/src`. The
documentation checker compares the bilingual snippets with those checked-in
sources as text; this comparison does not compile or run the examples. The
separate automated `tests/fixtures/core_consumer` Cargo test depends only on
`qubit-fs` and exercises synchronous public core types. It does not run the
local adapter example or exercise asynchronous recovery.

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

`assess_copy` performs static validation and route assessment without provider I/O. It checks paths, options and capabilities before same-path rejection, reports a zero entry budget as `ResourceLimitExceeded`, and does not check the dynamic execution deadline.

`WriteOptions::default()` replaces an existing target; use `CreateNew` to
refuse replacement. See the [user guide](doc/user_guide.md) for the configuration.

For a report assembled in several writes, create a temporary file under the
same logical parent, write through its returned path, and call `persist` only
when generation is complete. The final report name then stays free of
incomplete output. If publication fails, use the retained publication fact,
source qualification, and `publication_target()` to decide between retry,
cleanup, and read-only reconciliation.

## Why This Project Exists

Application code often needs the same read, write, copy, and listing workflow
across local disks, object stores, and hosted filesystems, but provider SDKs
expose different path models, error shapes, and recovery behavior. Scattering
provider details through business logic makes retries, cleanup, and cancellation
hard to reason about after a partial failure.

`qubit-fs` keeps applications on concrete `FileSystem` and `AsyncFileSystem`
facades while providers implement extension contracts under `qubit_fs::spi`.
Provider discovery, configuration, and credential handling stay in
`qubit-fs-registry`, so the core crate does not embed a backend or async runtime.

## What It Provides—and What It Does Not

The stable application surface is the public facade API, typed paths and URIs,
explicit listing scopes, bounded reads, and recovery objects that retain
publication facts across failed writes, copies, and cancellations. Detailed
workflows, error tables, and operational limits are in the user guide; provider
integration is documented separately.

The facade makes these semantics explicit:

- `Path` is a logical name inside one configured filesystem. `Uri` is the
  secret-free canonical addressing form, while `ConnectionUri` is configuration
  ingress: it may accept credentials but redacts them in `Display` and `Debug`.
- Default URI parsing uses the fixed standard redaction policy; pass an explicit
  policy to `Uri::parse_with_policy` or `ConnectionUri::parse_with_policy` when
  application-specific query names must be protected.
- Copy, rename, writes, and temporary-resource publication (including `keep`)
  preserve typed recovery facts. Temporary persistence reports target
  publication separately from source qualification, and
  `publication_target()` retains an earlier confirmed target across rejected
  retries, cleanup failures, and asynchronous cancellation. Inspect both facts
  before retrying, cleaning up, or reconciling a visible target.
- `exists` returns `false` only when `stat` reports `NotFound`; permission,
  authentication, timeout, and I/O failures remain errors.
- `DirectoryStream` reads entries incrementally. Consume it in a bounded loop
  instead of assuming that a directory is a preloaded collection.
- Listing uses explicit `ListScope::Path` or flat `ListScope::Namespace`; prefix
  reads add a byte range only when `RangeRead` is Guaranteed.
- Repeated, non-sequential sampling can use `open_random_access_reader` to keep
  one opened object and read into caller-owned buffers by offset. Its cached
  length is an open-time bound, not a content snapshot; providers may leave the
  optional operation unsupported. See the user guide and provider guide for
  fallback and implementation rules.

The core crate has no built-in backend and does not select an async runtime.
It does not implement cross-filesystem move, guarantee every provider capability,
or turn object keys into hierarchical paths without provider-specific rules.
Platform roots and authority boundaries come from the configured provider.

The `rs-redact` crate provides the `qubit-redact` ^0.12 dependency used
for URI redaction.

## Learn More

- [English user guide](doc/user_guide.md)
- [中文用户手册](doc/user_guide.zh_CN.md)
- [English provider guide](doc/provider_guide.md)
- [中文 provider 指南](doc/provider_guide.zh_CN.md)
- [Architecture design](doc/file_system_design.md)
- [中文架构设计](doc/file_system_design.zh_CN.md)
- [API documentation on docs.rs](https://docs.rs/qubit-fs)
- [中文 README](README.zh_CN.md)
- [Repository](https://github.com/qubit-ltd/rs-fs)

## Testing

The documentation entry point compares bilingual example text with checked-in
example sources, checks versions and package-relative links, then runs the
independent `tests/fixtures/core_consumer` synchronous Cargo test. Rustdoc builds
and executable example integration provide separate evidence. This entry point
does not run the Quick Start local adapter example or test asynchronous
recovery. CI does not check out or run downstream projects.
From the `rs-fs` root, run:

```bash
bash scripts/check-documentation-examples.sh
```

The workflow checks the documentation checker and core consumer test from this
repository checkout. To run the Quick Start example with a compatible
local adapter, create this optional sibling layout and run it in your own
application project:

<!-- source-layout -->
```text
parent/
├── rs-atomic/
├── rs-fs/
└── rs-fs-local/
```

```bash
# Run tests with the default feature set
cargo test

# Run tests with all declared features
cargo test --all-features

# Project CI checks
./.infra/bin/ci-check.sh

# Check code coverage
./.infra/bin/coverage.sh
```

## License

Copyright (c) 2025 - 2026. Haixing Hu. All rights reserved.

Licensed under the Apache License, Version 2.0. See [LICENSE](LICENSE) for the
full license text.

## Contributing

Contributions are welcome. Please follow the Rust API guidelines, keep public
API documentation and tests current, and run `./.infra/bin/align-ci.sh` to format code and
`./.infra/bin/ci-check.sh` to satisfy CI requirements before submitting a pull request.

## Author

**Haixing Hu** - *Qubit Co. Ltd.*

Repository: [https://github.com/qubit-ltd/rs-fs](https://github.com/qubit-ltd/rs-fs)
