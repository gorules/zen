use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

pub(crate) struct Switches {
    census: AtomicBool,
    compilations: AtomicUsize,
    plans: AtomicUsize,
}

impl Switches {
    pub fn census(&self) -> bool {
        self.census.load(Ordering::Relaxed)
    }

    pub fn compiled(&self) {
        self.compilations.fetch_add(1, Ordering::Relaxed);
    }

    pub fn planned_once(&self) {
        self.plans.fetch_add(1, Ordering::Relaxed);
    }

    pub fn plans(&self) -> usize {
        self.plans.load(Ordering::Relaxed)
    }

    pub fn compilations(&self) -> usize {
        self.compilations.load(Ordering::Relaxed)
    }

    pub fn set_census(&self, on: bool) {
        self.census.store(on, Ordering::Relaxed);
    }
}

pub(crate) static SWITCHES: Switches = Switches {
    census: AtomicBool::new(false),
    compilations: AtomicUsize::new(0),
    plans: AtomicUsize::new(0),
};
