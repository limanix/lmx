//! # lmx-model
//!
//! Data contracts shared by the `lmx` guest binaries and the LimaNix host.
//!
//! The guest owner reads its platform configuration from NixOS and answers the host with JSON over
//! management SSH. Both directions are described here: a change to either one is a change to this
//! crate.
//!
//! | Type            | Written by                                        | Read by          |
//! |-----------------|---------------------------------------------------|------------------|
//! | [`Config`]      | NixOS, into [`CONFIG_PATH`]                       | `lmx` and `lmxd` |
//! | [`Help`]        | NixOS, into [`HELP_PATH`]                         | `lmx help TOPIC` |
//! | [`Envelope`]    | `--json` responses and stream failures              | the LimaNix host |
//! | [`Status`]      | `lmx status`                                      | every caller     |
//! | [`Owner`]       | `lmxd`, through `lmx status`                      | every caller     |
//! | [`Reserve`]     | `lmxd`, through `lmx store reserve`               | root             |
//! | [`Apply`]       | `lmxd`, through `lmx apply`, with [`ApplyEvent`]s | root             |
//! | [`CancelApply`] | `lmxd`, through `lmx apply cancel`                | root             |
//! | [`Doctor`]      | `lmx doctor`                                      | every caller     |
//! | [`NetCheck`]    | `lmx net check`                                   | every caller     |
//! | [`NetListeners`] | `lmx net listeners`, with [`ListenerEvent`]s       | every caller     |
//! | [`Version`]     | `lmx version`                                     | every caller     |
//!
//! JSON field names are `snake_case`. The host contract is versioned by [`CONTRACT_VERSION`] and
//! the configuration by [`CONFIG_SCHEMA`]; each changes only with a deliberate migration.
//!
//! The crate performs no I/O except [`Config::load`] and [`Help::load`]. Reading the running system
//! belongs to `lmx-facts`.
#![forbid(unsafe_code)]

mod apply;
mod check;
mod config;
mod contract;
mod help;
mod listeners;
mod owner;
mod run;
mod status;
mod store;
mod version;

pub use apply::{
    Apply, ApplyEvent, ApplyPhase, ApplyState, BuildFailure, CancelApply, OutputStream,
};
pub use check::{Check, CheckStatus, Doctor, NetCheck, Protocol};
pub use config::{
    CONFIG_PATH, CONFIG_SCHEMA, Config, ConfigError, DiskPolicy, Health, Network, Ports, Session,
    Theme, Tools, User, Vm,
};
pub use contract::{CONTRACT_VERSION, Envelope, ErrorBody, ErrorCode};
pub use help::{Card, HELP_PATH, HELP_SCHEMA, Help, HelpError, Tip};
pub use listeners::{ListenerEvent, ListenerProcess, NetListener, NetListeners};
pub use owner::{
    CONVERGED, Condition, DEGRADED, DISK_LOW, FINALIZE_FAILED, OUT_OF_DATE, Operation, Owner,
    RESTART_REQUIRED,
};
pub use run::{RunList, RunState, RunSummary, WatchEvent, valid_run_id};
pub use status::{DiskUsage, Generations, Interface, Problem, Status};
pub use store::{Reserve, Shortage};
pub use version::Version;
