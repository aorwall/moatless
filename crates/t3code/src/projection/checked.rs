//! The projection functions under their own names, each asserting that the
//! client can decode its answer. A test module that imports these checks every
//! shape its cases build.

use super::origin::OriginContext;
use super::v2::{self, Lineage};
use crate::AgentModelDefaults;
use crate::contract::{assert_thread_projection, assert_thread_shell};
use crate::dao::Conversation;
use crate::transcript::Transcript;
use serde_json::Value;

pub(super) fn thread_projection(
    conversation: &Conversation,
    project_id: &str,
    defaults: &AgentModelDefaults,
    transcript: &Transcript,
    origins: &OriginContext<'_>,
    lineage: &Lineage,
    delegated: &[Conversation],
) -> Value {
    let projection = v2::thread_projection(
        conversation,
        project_id,
        defaults,
        transcript,
        origins,
        lineage,
        delegated,
    );
    assert_thread_projection(&projection);
    projection
}

pub(super) fn thread_shell_v2(
    conversation: &Conversation,
    project_id: &str,
    defaults: &AgentModelDefaults,
    lineage: &Lineage,
) -> Value {
    let shell = v2::thread_shell_v2(conversation, project_id, defaults, lineage);
    assert_thread_shell(&shell);
    shell
}
