//! The harness server's composition root. `run` builds the store, engine,
//! harness registry, and transport from a parsed `HarnessConfig`, recovers
//! durable work, and serves until shutdown or loss of the process lock. The
//! `kiteframe-harness` binary only parses arguments and the environment and
//! calls in here.

mod harness_registry;
mod logging;
mod model_health;
mod remote;
mod scheduler;
mod shutdown;
mod startup;
mod stdio;
mod version;

#[cfg(feature = "test-support")]
#[doc(hidden)]
pub use harness_registry::{configured_harness_registry, external_acp_profiles};
pub use logging::init_logging;
#[cfg(feature = "test-support")]
#[doc(hidden)]
pub use scheduler::{SchedulerError, run_scheduler};
pub use startup::run;
pub use version::standalone_version;
