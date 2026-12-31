//! For the tests: a desk without its threads, its blocks run in pretend time by the thread
//! that asks, one each time it waits for the desk. So how many blocks something takes is
//! counted, not measured.

use super::*;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

thread_local! {
    static NO_THREADS: Cell<bool> = const { Cell::new(false) };
    static BLOCK: RefCell<Option<Box<dyn FnMut()>>> = const { RefCell::new(None) };
}

/// A desk of `channels` with blocks of `block` samples and no thread that runs them.
pub(crate) fn desk(name: &str, channels: usize, block: usize) -> Console {
    NO_THREADS.set(true);
    let c = Console::start(ConsoleConfig {
        name: name.into(),
        channels,
        block: Some(block),
        mdns: Some(false),
        ..Default::default()
    });
    NO_THREADS.set(false);
    c.unwrap()
}

/// Whether the desk being started here is to have no threads.
pub(super) fn no_threads() -> bool {
    NO_THREADS.get()
}

/// Runs one block, where this thread has a [`Clock`]: in place of a wait for the desk.
pub(super) fn waited() -> bool {
    BLOCK.with_borrow_mut(|b| b.as_mut().map(|b| b()).is_some())
}

/// A desk's clock, this thread's until dropped.
pub(crate) struct Clock {
    shared: Arc<Shared>,
    blocks: Rc<Cell<u64>>,
}

impl Clock {
    pub(crate) fn begin(c: &Console) -> Clock {
        let sh = c.shared.clone();
        let blocks = Rc::new(Cell::new(0));
        let (inputs, outputs) = sh.said.io();
        let bs = sh.said.block();
        let input = vec![vec![0f32; bs]; inputs];
        let mut out = vec![vec![0f32; bs]; outputs];
        let mut kept = idn_sound::mail::Kept::none();
        // (Its end is `drop`'s.)
        std::mem::forget(sh.mail.begin());
        let ran = blocks.clone();
        let run = move || {
            let first = ran.get() * bs as u64;
            sh.desk.lock_ok().begins_at(first as i64);
            sh.mail.turn(&mut kept, true, |mut ask| {
                let no = sh.mail.count() + 1;
                let mut d = sh.desk.lock_ok();
                asks::take(&mut d, &mut sh.beside.lock_ok(), &mut ask);
                asks::show(&sh, &d, no);
                (no, ask)
            });
            sh.desk.lock_ok().process(&input, &mut out);
            ran.set(ran.get() + 1);
        };
        BLOCK.set(Some(Box::new(run)));
        let clock = Clock {
            shared: c.shared.clone(),
            blocks,
        };
        // (From its first block on, asks are the clock's.)
        clock.block();
        clock
    }

    /// One block.
    pub(crate) fn block(&self) {
        assert!(waited());
    }

    /// The blocks run so far.
    pub(crate) fn blocks(&self) -> u64 {
        self.blocks.get()
    }

    /// The asks it has done so far.
    pub(crate) fn asks(&self) -> u64 {
        self.shared.mail.count()
    }
}

impl Drop for Clock {
    fn drop(&mut self) {
        BLOCK.set(None);
        let mut kept = idn_sound::mail::Kept::none();
        let none = |ask| (0, ask);
        self.shared.mail.turn(&mut kept, false, none);
    }
}
