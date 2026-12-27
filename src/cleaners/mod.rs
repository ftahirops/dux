//! Cleaner registry, strict definitions, activity probes and deterministic
//! plans (spec CLEANER_SPEC.md Draft 2, C01–C12). Independent Rust code.

pub mod activity;
pub mod apply;
#[cfg(test)]
mod bench;
pub mod defs;
pub mod local;
pub mod migrate;
pub mod pkg;
pub mod preview;
pub mod providers;
pub mod registry;
pub mod retention;
pub mod runtime;
pub mod schema;
pub mod validate;

#[cfg(test)]
mod tests_coverage;
#[cfg(test)]
mod tests_safety;
