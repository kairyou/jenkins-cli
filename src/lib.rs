// use crate::{spinner, utils};
// for tests
// use jenkins::utils::version_compare;

mod cli;
#[doc(hidden)]
pub mod config;
#[doc(hidden)]
pub mod constants;
#[doc(hidden)]
pub mod env_checks;
mod flow;
#[doc(hidden)]
pub mod i18n;
mod interrupts;
pub mod jenkins;
#[doc(hidden)]
pub mod migrations;
#[doc(hidden)]
pub mod models;
mod persistence;
#[doc(hidden)]
pub mod prompt;
#[doc(hidden)]
pub mod spinner;
#[doc(hidden)]
pub mod terminal;
#[cfg(test)]
#[path = "../tests/common/mod.rs"]
mod test_support;
mod update;
pub mod utils;

pub use cli::run;
