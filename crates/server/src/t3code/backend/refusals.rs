//! What a T3 client is told when a thread command fails.

use moatless_t3code::ports::CommandRefusal;
use moatless_tasks::action::error::ActionError;
use moatless_tasks::message::error::MessageError;
use moatless_tasks::task::error::TaskError;
use moatless_tasks::task::group::GroupChange;
use moatless_tasks::task_request::error::TaskRequestError;

pub(super) fn send_refusal(task_id: &str, error: MessageError) -> CommandRefusal {
    match error {
        MessageError::NotFound(_) => CommandRefusal::NotWritable {
            task_id: task_id.to_string(),
        },
        MessageError::TaskClosed(_) => CommandRefusal::Rejected {
            message: "This task is closed and cannot take new messages.".to_string(),
        },
        MessageError::BadRequest(message) => CommandRefusal::Rejected { message },
        refused @ (MessageError::SpendLimit { .. } | MessageError::AlreadyAnswered) => {
            CommandRefusal::Rejected {
                message: refused.to_string(),
            }
        }
        other => {
            tracing::warn!(error = %other, task_id, "T3 send failed");
            CommandRefusal::Failed {
                message: "The message could not be sent.".to_string(),
            }
        }
    }
}

pub(super) fn create_refusal(task_id: &str, error: TaskError) -> CommandRefusal {
    match error {
        TaskError::NotFound(_) | TaskError::Forbidden(_) => CommandRefusal::NotWritable {
            task_id: task_id.to_string(),
        },
        TaskError::BadRequest(message) | TaskError::Preflight(message) => {
            CommandRefusal::Rejected { message }
        }
        // Understood, and refused for something the person can act on — a turn
        // still in flight, a lifecycle operation already holding the Sandbox.
        // The message carries through because it names what to do next, and
        // because the HTTP surface already answers these with the same string
        // as its 409 body, so repeating it here discloses nothing further.
        TaskError::Conflict(message) => CommandRefusal::Rejected { message },
        TaskError::RepoNotFound(id) => CommandRefusal::Rejected {
            message: format!("Repository {id} could not be found."),
        },
        other => {
            tracing::warn!(error = %other, task_id, "T3 task command failed");
            CommandRefusal::Failed {
                message: "The action could not be completed.".to_string(),
            }
        }
    }
}

pub(super) fn task_request_refusal(task_id: &str, error: TaskRequestError) -> CommandRefusal {
    match error {
        TaskRequestError::TaskNotFound(_) => CommandRefusal::NotWritable {
            task_id: task_id.to_string(),
        },
        TaskRequestError::NotFound(_) | TaskRequestError::AlreadyAnswered => {
            CommandRefusal::Rejected {
                message: "That request is no longer waiting on an answer.".to_string(),
            }
        }
        TaskRequestError::BadRequest(message)
        | TaskRequestError::Forbidden(message)
        | TaskRequestError::LinkClosed(message) => CommandRefusal::Rejected { message },
        other @ (TaskRequestError::Access(_) | TaskRequestError::Db(_)) => {
            tracing::warn!(error = %moatless_core::error::causal_chain(&other), task_id, "T3 task request answer failed");
            CommandRefusal::Failed {
                message: "The request could not be answered.".to_string(),
            }
        }
    }
}

pub(super) fn action_refusal(task_id: &str, error: ActionError) -> CommandRefusal {
    match error {
        ActionError::TaskNotFound(_) => CommandRefusal::NotWritable {
            task_id: task_id.to_string(),
        },
        ActionError::RequestNotFound(_) | ActionError::AlreadyAnswered => {
            CommandRefusal::Rejected {
                message: "That request is no longer waiting on an answer.".to_string(),
            }
        }
        ActionError::NotFound(message)
        | ActionError::BadRequest(message)
        | ActionError::Forbidden(message)
        | ActionError::Busy(message)
        | ActionError::Conflict(message)
        | ActionError::DryRunFailed(message) => CommandRefusal::Rejected { message },
        other @ (ActionError::Executor(_) | ActionError::Store(_) | ActionError::Db(_)) => {
            tracing::warn!(error = %moatless_core::error::causal_chain(&other), task_id, "T3 Action request answer failed");
            CommandRefusal::Failed {
                message: "The request could not be answered.".to_string(),
            }
        }
    }
}

/// What the client is told about a `thread.group.set` that did not land.
pub(super) fn group_refusal(task_id: &str, change: GroupChange) -> Result<(), CommandRefusal> {
    let rejected = |message: &str| CommandRefusal::Rejected {
        message: message.to_string(),
    };
    match change {
        GroupChange::Changed | GroupChange::Unchanged => Ok(()),
        GroupChange::Conflict => Err(rejected(
            "The thread group changed. Review its membership and try again.",
        )),
        GroupChange::Disabled => Err(rejected(
            "Thread groups is off for you. Turn it on in Settings → Labs.",
        )),
        GroupChange::NotFollowed => Err(CommandRefusal::NotWritable {
            task_id: task_id.to_string(),
        }),
    }
}
