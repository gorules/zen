//! Test-only choices of physical execution. Never a public engine mode.
//! Keep tests on a single thread while polling the evaluation future.
use std::cell::Cell;

#[derive(Clone, Copy, Default)]
pub(super) struct Controls {
    pub separate_blocks: bool,
    pub adjacent_only: bool,
    pub row_loops: bool,
    pub row_children: bool,
    pub batch_layout: bool,
    pub dense_writes: bool,
}

thread_local! {
    static CURRENT: Cell<Controls> = const { Cell::new(Controls {
        separate_blocks: false, adjacent_only: false, row_loops: false,
        row_children: false, batch_layout: false, dense_writes: false,
    }) };
}

impl Controls {
    pub fn get() -> Self {
        CURRENT.get()
    }

    pub fn run<T>(self, run: impl FnOnce() -> T) -> T {
        struct Restore(Controls);
        impl Drop for Restore {
            fn drop(&mut self) {
                CURRENT.set(self.0);
            }
        }
        let _restore = Restore(CURRENT.replace(self));
        run()
    }
}
