// =============================================================================
//    Copyright (c) 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================
//! Controlled source chains for interruption-boundary integration tests.

use std::error::Error;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

/// Error whose source is itself until the scanner's finite budget stops.
#[derive(Debug)]
pub(crate) struct LoopSource {
    calls: Arc<AtomicUsize>,
    maximum_calls: usize,
}

impl LoopSource {
    /// Creates a self-cycle that fails loudly if source traversal exceeds its
    /// explicitly selected guardrail.
    pub(crate) fn new(calls: Arc<AtomicUsize>, maximum_calls: usize) -> Self {
        Self { calls, maximum_calls }
    }
}

impl fmt::Display for LoopSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("cyclic source fixture")
    }
}

impl Error for LoopSource {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        let count = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        assert!(
            count <= self.maximum_calls,
            "source traversal exceeded fixture guardrail"
        );
        Some(self)
    }
}

/// One node in a finite chain, with an exact source-call counter.
#[derive(Debug)]
pub(crate) struct CountedSource {
    next: Option<Box<dyn Error + Send + Sync>>,
    calls: Arc<AtomicUsize>,
}

impl CountedSource {
    /// Creates one counted wrapper around the supplied source.
    pub(crate) fn new(next: Box<dyn Error + Send + Sync>, calls: Arc<AtomicUsize>) -> Self {
        Self {
            next: Some(next),
            calls,
        }
    }
}

impl fmt::Display for CountedSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("counted source fixture")
    }
}

impl Error for CountedSource {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.next.as_deref().map(|source| source as &(dyn Error + 'static))
    }
}

/// Wraps a terminal error in a finite number of counted source nodes.
pub(crate) fn finite_chain(
    depth: usize,
    terminal: Box<dyn Error + Send + Sync>,
    calls: Arc<AtomicUsize>,
) -> Box<dyn Error + Send + Sync> {
    (0..depth).fold(terminal, |source, _| {
        Box::new(CountedSource::new(source, Arc::clone(&calls))) as Box<dyn Error + Send + Sync>
    })
}
