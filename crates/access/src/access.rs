//! The Task access value a sandbox carries.

/// What one task may do.
///
/// The fields are private so that no other crate can build or widen one; it
/// comes only from [`TaskAccess::open`] or [`TaskAccess::of_profile`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskAccess {
    /// The Sandbox profile it was taken from, for [`crate::explain`].
    pub(crate) profile: Option<String>,
    pub(crate) sealed: Option<Sealed>,
}

/// What a sealed profile still lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Sealed {
    pub(crate) service_proxy: bool,
}

/// The facts about a Sandbox profile that Task access is taken from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Profile<'a> {
    pub name: &'a str,
    /// The profile's egress zone is `sealed`.
    pub sealed: bool,
    /// The zone's gateway relays `/proxy/{service}`: its `egress.services`
    /// is not empty.
    pub services: bool,
}

impl TaskAccess {
    /// The access of a task whose Sandbox profile is not sealed: every
    /// operation today's access control allows.
    pub fn open() -> Self {
        Self {
            profile: None,
            sealed: None,
        }
    }

    /// The access a task takes from its Workspace's Sandbox profile; `None`
    /// when the Workspace names none.
    pub fn of_profile(profile: Option<Profile<'_>>) -> Self {
        let Some(profile) = profile else {
            return Self::open();
        };
        Self {
            profile: Some(profile.name.to_string()),
            sealed: profile.sealed.then_some(Sealed {
                service_proxy: profile.services,
            }),
        }
    }

    /// The value's name in the decision log: `sealed` or `open`. Stands in
    /// for the access hash until Task access is stored.
    pub fn name(&self) -> &'static str {
        if self.sealed.is_some() {
            "sealed"
        } else {
            "open"
        }
    }

    pub fn is_sealed(&self) -> bool {
        self.sealed.is_some()
    }
}
