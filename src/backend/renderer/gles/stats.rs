//! Counts what the renderers of this process ask of the driver.
//!
//! The counters only ever go up. Take a [`Stats::now`] before and after what is to be measured.

use std::sync::atomic::{AtomicU64, Ordering};

macro_rules! stats {
    ($($(#[$doc:meta])* $name:ident),* $(,)?) => {
        /// The counters at one moment
        #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
        #[non_exhaustive]
        pub struct Stats { $($(#[$doc])* pub $name: u64),* }

        #[derive(Debug, Default)]
        pub(super) struct Counters { $(pub(super) $name: Counter),* }

        impl Stats {
            /// Read all counters
            pub fn now() -> Self {
                Self { $($name: COUNTERS.$name.0.load(Ordering::Relaxed)),* }
            }

            /// What was added since `before`
            pub fn since(&self, before: &Self) -> Self {
                Self { $($name: self.$name.wrapping_sub(before.$name)),* }
            }
        }
    };
}

stats! {
    /// Finished frames, on screen or not
    frames,
    /// Draws of a texture
    texture_draws,
    /// Draws of pixel shaders and plain colours
    other_draws,
    /// Fences that were created. Each one can make the driver submit what it has.
    fences,
    /// Waits on the GPU for a fence of another context or process
    waits,
    /// Uploads from memory
    uploads,
    /// Imports of buffers that were not known yet
    imports,
    /// Bindings of a render target
    binds,
}

#[derive(Debug, Default)]
pub(super) struct Counter(AtomicU64);

impl Counter {
    pub(super) fn add(&self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

pub(super) static COUNTERS: Counters = Counters {
    frames: Counter(AtomicU64::new(0)),
    texture_draws: Counter(AtomicU64::new(0)),
    other_draws: Counter(AtomicU64::new(0)),
    fences: Counter(AtomicU64::new(0)),
    waits: Counter(AtomicU64::new(0)),
    uploads: Counter(AtomicU64::new(0)),
    imports: Counter(AtomicU64::new(0)),
    binds: Counter(AtomicU64::new(0)),
};
