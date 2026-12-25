//! wavey-rt's `_async` methods under tokio (several workers, and one) and
//! under smol: the scenarios of `wavey-rt/tests/async_api.rs`.

#[path = "../../../wavey-rt/tests/support/async_scenarios.rs"]
mod scenarios;

use scenarios::Exec;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

type Boxed = Pin<Box<dyn Future<Output = ()> + Send>>;

#[derive(Clone)]
struct Tokio;

impl Exec for Tokio {
    fn spawn(&self, task: Boxed) -> Boxed {
        let handle = tokio::spawn(task);
        Box::pin(async move { handle.await.unwrap() })
    }

    fn sleep(&self, d: Duration) -> Boxed {
        Box::pin(tokio::time::sleep(d))
    }
}

#[derive(Clone)]
struct Smol;

impl Exec for Smol {
    fn spawn(&self, task: Boxed) -> Boxed {
        Box::pin(smol::spawn(task))
    }

    fn sleep(&self, d: Duration) -> Boxed {
        Box::pin(async move { _ = smol::Timer::after(d).await })
    }
}

macro_rules! scenarios {
    ($($name:ident)*) => {
        mod tokio_four_workers {$(
            #[test]
            fn $name() {
                tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(4)
                    .enable_time()
                    .build()
                    .unwrap()
                    .block_on(super::scenarios::$name(super::Tokio));
            }
        )*}
        mod tokio_current_thread {$(
            #[test]
            fn $name() {
                tokio::runtime::Builder::new_current_thread()
                    .enable_time()
                    .build()
                    .unwrap()
                    .block_on(super::scenarios::$name(super::Tokio));
            }
        )*}
        mod smol_executor {$(
            #[test]
            fn $name() {
                smol::block_on(super::scenarios::$name(super::Smol));
            }
        )*}
    };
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
