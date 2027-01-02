#![allow(
    clippy::multiple_crate_versions,
    reason = "The binary integrates Win32 and NLP crates that currently pull parallel transitive major versions."
)]

// The public API keeps the core mapping and input journal available
// without linking the window, hook or notification owners. Both Windows
// binaries declare the application modules independently in main_body.rs.

pub use rust_switcher_core as core;

#[cfg(all(test, windows))]
mod keyboard_test_fixture;

#[cfg(windows)]
#[path = "platform/win/layout_library.rs"]
mod layout_library;
#[cfg(windows)]
#[path = "platform/win/layout_list.rs"]
mod layout_list;
#[cfg(windows)]
#[path = "input/layout_tables.rs"]
mod layout_tables;

// Compatibility shim for existing unit tests that still refer to
// `crate::domain::text::mapping::*`.
pub mod domain {
    pub mod text {
        pub mod mapping {
            pub use rust_switcher_core::text::mapping::*;
        }
    }
}

#[path = "input/ring_buffer.rs"]
pub mod ring_buffer;

// Compatibility shim for unit tests that still refer to
// `crate::input::ring_buffer::*`.
pub mod input {
    pub use super::ring_buffer;
}

#[cfg(test)]
mod core_tests;

// Exercise the real model and cache fixtures in the cross-platform test jobs.
#[cfg(test)]
#[path = "domain/text/ranking.rs"]
mod ranking;
