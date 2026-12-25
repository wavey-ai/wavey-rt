//! Runs the loom models of `src/models.rs`.

macro_rules! models {
    ($($name:ident)*) => {$(
        #[test]
        fn $name() {
            async_check::models::$name();
        }
    )*};
}

models! {
    two_tasks_two_items
    a_thread_and_a_task_share_a_mailbox
    a_cancelled_pop_passes_its_wake_up_on
    a_close_reaches_a_waiting_task
    an_answer_or_its_absence_arrives
    a_place_made_once_is_never_missed
    two_tasks_wait_for_one_place
    a_cancelled_admission_passes_its_wake_up_on
    a_refused_thread_hides_no_room_from_a_task
    two_tasks_with_large_frames_both_get_in
    a_full_queue_that_nobody_empties_lets_nobody_sleep
    a_closed_gate_lets_nobody_sleep
    a_moved_task_is_woken_through_its_last_waker
}
