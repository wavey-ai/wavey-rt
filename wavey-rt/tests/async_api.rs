//! The `_async` methods without any async crate: every task is a thread that
//! parks until its waker unparks it. `tools/async-check` runs the same
//! scenarios under tokio and smol.

#[path = "support/async_scenarios.rs"]
mod scenarios;

use scenarios::Exec;
use std::future::Future;
use std::pin::{pin, Pin};
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, Thread};
use std::time::{Duration, Instant};

struct Unpark(Thread);

impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

fn block_on<F: Future>(fut: F) -> F::Output {
    let mut fut = pin!(fut);
    let waker = Waker::from(Arc::new(Unpark(thread::current())));
    let mut cx = Context::from_waker(&waker);
    loop {
        if let Poll::Ready(v) = fut.as_mut().poll(&mut cx) {
            return v;
        }
        thread::park();
    }
}

#[derive(Clone)]
struct Threads;

type Boxed = Pin<Box<dyn Future<Output = ()> + Send>>;

/// Wakes sleepers at their time: one thread for the whole test process.
struct Timer {
    due: Mutex<Vec<(Instant, Waker)>>,
    changed: Condvar,
}

static TIMER: Timer = Timer {
    due: Mutex::new(Vec::new()),
    changed: Condvar::new(),
};

fn timer_thread() {
    let mut due = TIMER.due.lock().unwrap();
    loop {
        let now = Instant::now();
        let mut i = 0;
        while i < due.len() {
            match due[i].0 <= now {
                true => due.swap_remove(i).1.wake(),
                false => i += 1,
            }
        }
        let next = due.iter().map(|d| d.0).min();
        due = match next {
            Some(at) => TIMER.changed.wait_timeout(due, at - now).unwrap().0,
            None => TIMER.changed.wait(due).unwrap(),
        };
    }
}

impl Exec for Threads {
    fn spawn(&self, task: Boxed) -> Boxed {
        let slot = Arc::new(Mutex::new((None::<thread::Result<()>>, None::<Waker>)));
        let done = slot.clone();
        thread::spawn(move || {
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| block_on(task)));
            let mut done = done.lock().unwrap();
            done.0 = Some(r);
            if let Some(w) = done.1.take() {
                w.wake();
            }
        });
        Box::pin(std::future::poll_fn(move |cx| {
            let mut slot = slot.lock().unwrap();
            match slot.0.take() {
                Some(Ok(())) => Poll::Ready(()),
                Some(Err(panic)) => std::panic::resume_unwind(panic),
                None => {
                    slot.1 = Some(cx.waker().clone());
                    Poll::Pending
                }
            }
        }))
    }

    fn sleep(&self, d: Duration) -> Boxed {
        static START: std::sync::Once = std::sync::Once::new();
        START.call_once(|| _ = thread::spawn(timer_thread));
        let at = Instant::now() + d;
        let mut asked = false;
        Box::pin(std::future::poll_fn(move |cx| {
            if Instant::now() >= at {
                return Poll::Ready(());
            }
            if !std::mem::replace(&mut asked, true) {
                TIMER.due.lock().unwrap().push((at, cx.waker().clone()));
                TIMER.changed.notify_one();
            }
            Poll::Pending
        }))
    }
}

macro_rules! scenarios {
    ($($name:ident)*) => {$(
        #[test]
        fn $name() {
            block_on(scenarios::$name(Threads));
        }
    )*};
}

scenarios! {
    frames_flow_and_a_full_queue_is_waited_for
    cancelled_receives_lose_no_frame
    cancelled_sends_queue_nothing
    a_connect_that_fails_or_is_dropped_cleans_up
    a_closed_listener_ends_the_waiting_tasks
    a_runtime_serves_tasks
    a_chosen_id_names_one_session
}
