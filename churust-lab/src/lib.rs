//! Experimental extractors and middleware for Churust.
//!
//! # This crate will never reach 1.0
//!
//! That is the point, not an oversight. Ideas that are worth trying in public
//! but not worth freezing into `churust-core`'s API live here first. Expect
//! breaking changes on most releases, and do not build anything you cannot
//! afford to edit.
//!
//! # How something graduates
//!
//! When an item earns its place it moves into `churust-core` (or the relevant
//! plugin crate) and the copy here is **deprecated rather than deleted**, so a
//! user migrates by dropping the `churust_lab::` prefix rather than by
//! discovering at compile time that it vanished. The deprecated item stays for
//! at least one release after graduation.
//!
//! # Versioning
//!
//! This crate has its own `0.x` version and is not part of the workspace's shared
//! one, so a 1.0 release of the rest does not promise anything about it.

#![deny(missing_docs)]

mod body_limit;

pub use body_limit::BodyLimit;
