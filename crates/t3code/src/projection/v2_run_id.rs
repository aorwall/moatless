//! The run ids a V2 client is sent, and what one it sends back names.

/// A queued message's run id. Deliberately not `{taskId}:{n}`: the client's
/// settled-run rule parses that form as a turn that already ran.
pub(crate) fn queued_run_id(task_id: &str, message_uuid: &str) -> String {
    format!("{task_id}:queued:{message_uuid}")
}

/// The message a [`queued_run_id`] names.
pub(crate) fn queued_message_uuid(run_id: &str) -> Option<&str> {
    run_id
        .split_once(":queued:")
        .map(|(_, uuid)| uuid)
        .filter(|uuid| !uuid.is_empty())
}

/// The Moatless turn number a run id names; `None` for a queued run or an id
/// this server did not mint.
pub(crate) fn turn_number_of_run(run_id: &str) -> Option<i32> {
    if queued_message_uuid(run_id).is_some() {
        return None;
    }
    run_id
        .rsplit_once(':')?
        .1
        .parse()
        .ok()
        .filter(|turn| *turn > 0)
}

/// [`turn_number_of_run`] for a run of `thread_id`; `None` when it is another
/// thread's.
pub(crate) fn turn_number_of_thread_run(thread_id: &str, run_id: &str) -> Option<i32> {
    run_id
        .strip_prefix(thread_id)
        .filter(|rest| rest.starts_with(':'))
        .and_then(|_| turn_number_of_run(run_id))
}

/// The run a send waits in while its turn is still owed. Like
/// [`queued_run_id`], never `{taskId}:{n}`.
pub(super) fn starting_run_id(task_id: &str, message_uuid: &str) -> String {
    format!("{task_id}:starting:{message_uuid}")
}

pub(super) fn is_starting_run_of(run_id: &str, message_uuid: &str) -> bool {
    run_id
        .strip_suffix(message_uuid)
        .is_some_and(|prefix| prefix.ends_with(":starting:"))
}
