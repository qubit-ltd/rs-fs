// =============================================================================
//    Copyright (c) 2025 - 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================

use qubit_fs::Path;
use qubit_fs::copy::CopyExecutionRoute;
use qubit_fs::copy::CopyOptions;
use qubit_fs::directory::ListScope;
use qubit_fs::read::PrefixReadTermination;
use qubit_fs::read::ReadOptions;
use qubit_fs::write::WriteOptions;

/// Exercises a representative set of public types from an independent crate.
#[test]
fn test_public_core_api_is_usable_by_a_consumer() {
    let path = Path::parse("/reports/summary.txt").expect("valid logical path");
    let target = Path::parse("/reports/copy.txt").expect("valid logical path");

    assert_eq!(path.to_string(), "/reports/summary.txt");
    assert_eq!(Path::root().to_string(), "/");
    let _scope = ListScope::Path(Path::root());
    let _read_options = ReadOptions::default();
    let _write_options = WriteOptions::default();
    let _termination = PrefixReadTermination::LimitReached;
    let _copy_options = CopyOptions::default();
    let _route = CopyExecutionRoute::ProviderThenStream;
    assert_ne!(path, target);
}
