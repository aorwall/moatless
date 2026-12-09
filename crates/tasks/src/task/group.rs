//! A viewer's thread group: T3's `ThreadGroup`, kept on their follow of each
//! Task in it. Tasks that share an id form one group across Workspaces.

use uuid::Uuid;

/// The contract's `ThreadGroup.id` length limit.
const ID_MAX_CHARS: usize = 64;
/// The contract's `ThreadGroup.name` length limit.
const NAME_MAX_CHARS: usize = 80;
/// The name of a group made for a parent with no usable title.
const FALLBACK_NAME: &str = "Thread group";

/// One group, as the contract decodes it: both fields trimmed and non-empty.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskGroup {
    id: String,
    name: String,
}

/// Why a group sent by a client is not one the contract accepts.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TaskGroupError {
    #[error("a group id is 1 to 64 letters, digits, `-` or `_`")]
    Id,
    #[error("a group name is 1 to 80 characters on one line")]
    Name,
}

impl TaskGroup {
    /// A group as a client sent it, refused where the contract would refuse it.
    pub fn new(id: &str, name: &str) -> Result<Self, TaskGroupError> {
        let id = id.trim();
        if id.is_empty()
            || id.chars().count() > ID_MAX_CHARS
            || !id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Err(TaskGroupError::Id);
        }
        let name = name.trim();
        if name.is_empty()
            || name.chars().count() > NAME_MAX_CHARS
            || name.chars().any(char::is_control)
        {
            return Err(TaskGroupError::Name);
        }
        Ok(Self {
            id: id.to_string(),
            name: name.to_string(),
        })
    }

    /// A new group for a parent and the Task it just spawned or forked, named
    /// after the parent's title. The id is new each time, so a Task the person
    /// took out of a group never rejoins the Tasks it left.
    pub fn named_after(title: Option<&str>) -> Self {
        let collapsed = title
            .unwrap_or_default()
            .split(|c: char| c.is_whitespace() || c.is_control())
            .filter(|word| !word.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        let name: String = collapsed.chars().take(NAME_MAX_CHARS).collect();
        let name = name.trim_end();
        Self {
            id: Uuid::new_v4().to_string(),
            name: if name.is_empty() {
                FALLBACK_NAME.to_string()
            } else {
                name.to_string()
            },
        }
    }

    /// Rebuilds a stored pair, which only [`Self::new`] and
    /// [`Self::named_after`] ever wrote.
    pub(crate) fn stored(id: String, name: String) -> Self {
        Self { id, name }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn name(&self) -> &str {
        &self.name
    }
}

/// The group a caller saw, which a change is checked against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GroupExpectation {
    /// No check.
    Any,
    /// The Task's group (`None` when ungrouped) must still be this.
    Was(Option<TaskGroup>),
}

impl GroupExpectation {
    /// Whether `current` is what the caller expected.
    pub fn holds_for(&self, current: Option<&TaskGroup>) -> bool {
        match self {
            Self::Any => true,
            Self::Was(expected) => expected.as_ref() == current,
        }
    }
}

/// What a request to set a Task's group did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupChange {
    Changed,
    /// The Task already had that group.
    Unchanged,
    /// The Task's group is not the one the caller expected.
    Conflict,
    /// The viewer does not follow the Task, so it has no row to group.
    NotFollowed,
    /// The viewer's `threadGroupsEnabled` setting is off.
    Disabled,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_client_group_is_trimmed_and_checked_as_the_contract_does() {
        let group = TaskGroup::new(" g-1_a ", "  Billing  ").unwrap();
        assert_eq!((group.id(), group.name()), ("g-1_a", "Billing"));
        assert_eq!(TaskGroup::new("", "x"), Err(TaskGroupError::Id));
        assert_eq!(TaskGroup::new("a b", "x"), Err(TaskGroupError::Id));
        assert_eq!(
            TaskGroup::new(&"a".repeat(65), "x"),
            Err(TaskGroupError::Id)
        );
        assert_eq!(TaskGroup::new("a", " "), Err(TaskGroupError::Name));
        assert_eq!(TaskGroup::new("a", "two\nlines"), Err(TaskGroupError::Name));
        assert_eq!(
            TaskGroup::new("a", &"é".repeat(81)),
            Err(TaskGroupError::Name)
        );
        assert!(TaskGroup::new("a", &"é".repeat(80)).is_ok());
    }

    #[test]
    fn a_made_group_takes_the_title_on_one_line_within_the_limit() {
        let group = TaskGroup::named_after(Some("  Fix\tthe\n\nexport  "));
        assert_eq!(group.name(), "Fix the export");
        assert!(TaskGroup::new(group.id(), group.name()).is_ok());
        let long = TaskGroup::named_after(Some(&format!("{} tail", "x".repeat(79))));
        assert_eq!(long.name(), "x".repeat(79));
        assert_eq!(TaskGroup::named_after(None).name(), FALLBACK_NAME);
        assert_eq!(
            TaskGroup::named_after(Some(" \u{7} ")).name(),
            FALLBACK_NAME
        );
        assert_ne!(
            TaskGroup::named_after(None).id(),
            TaskGroup::named_after(None).id()
        );
    }
}
