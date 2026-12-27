//! Pure simulation engine for `rsim` — deterministic worlds, wire intercept plane,
//! transparent proxy recorder, guard runtime & verifier, statistical comparison, and scheduler.

macro_rules! debug_fields {
    ($name:ident $(<$lifetime:lifetime>)? $(, $field:ident)*) => {
        impl std::fmt::Debug for $name $(<$lifetime>)? {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.debug_struct(stringify!($name))
                    $(.field(stringify!($field), &self.$field))*
                    .finish_non_exhaustive()
            }
        }
    };
}

mod accept;
mod budget;
pub mod cache;
pub mod calibration;
pub mod cell_selection;
pub mod comparison;
pub mod decision;
pub mod diagnose;
pub mod episode;
pub mod evidence;
#[cfg(unix)]
pub mod file_limit;
pub mod forecast;
pub mod frozen_grading;
pub mod frozen_user;
pub mod grader;
pub mod guards;
mod hook_io;
pub mod hosted_safety;
pub mod hosted_state;
pub mod hosted_turn;
pub mod import_seeds;
pub mod inference;
pub mod intercept;
mod json;
pub mod judge;
pub mod llm;
pub mod mutate;
pub mod pack;
pub mod plan;
pub mod prefix_reuse;
pub mod pricing;
pub mod proxy;
pub mod rate_limit;
pub mod recorded_turn;
pub mod regrade;
pub mod repair;
pub mod scheduler;
pub mod scope;
pub mod sim_user;
pub mod spec;
pub mod sse;
pub mod stamp;
pub mod stats;
pub mod step_replay;
mod sync;
pub mod target;
mod tool_order;
pub mod trace_replay;
pub mod warm;
pub mod wire;
pub mod world;

fn is_default<T: Default + PartialEq>(value: &T) -> bool {
    value == &T::default()
}

fn count_u64(count: usize) -> u64 {
    u64::try_from(count).expect("usize fits in u64 on supported targets")
}
