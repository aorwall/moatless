//! User vocabulary: what a User may do.

crate::string_enum!(
    /// Role assigned to a user.
    UserRole {
        User => "user",
        Admin => "admin",
    }
);

crate::string_enum!(
    /// Whether a user may sign in and be routed work.
    UserStatus {
        Active => "active",
        /// A departed person, or a superseded duplicate account. Every login
        /// path refuses one, and the directory hides one by default.
        Disabled => "disabled",
    }
);

/// One user the deployment declares in `auth.users`, read from
/// `DECLARED_USERS_JSON`.
///
/// Exactly one of `identity` and `bot` is set; `moatless_core::config` refuses
/// the list otherwise.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeclaredUser {
    /// The sign-in key, `provider|subject`: `github|<numeric id>`,
    /// `<oidc providerId>|<sub>`, or `local|local:<email>`.
    #[serde(default)]
    pub identity: Option<String>,
    #[serde(default)]
    pub bot: Option<DeclaredBot>,
    #[serde(default)]
    pub role: Option<UserRole>,
    #[serde(default)]
    pub status: Option<UserStatus>,
    /// Lets the account exist before its first sign-in.
    #[serde(default)]
    pub email: Option<String>,
    #[serde(default)]
    pub login: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    /// The user's id at each Adapter provider (`slack`, `linear`, `github`),
    /// the only source of those links.
    #[serde(default)]
    pub provider_ids: std::collections::BTreeMap<String, String>,
    /// The environment variable holding a local user's first password.
    #[serde(default)]
    pub password_env: Option<String>,
    /// This user's changes to the skills of every Workspace they work in, by
    /// plugin name. A Workspace's `remove` still beats them.
    #[serde(default)]
    pub skills: crate::plugin::UserSkills,
    /// The `accessPolicies.policies` entry the user's Tasks meet. Required
    /// once `accessPolicies` is declared.
    #[serde(default)]
    pub policy: Option<String>,
}

/// A bot user backed by a registered GitHub App.
///
/// arch-allow(floor-type-admission): consumers reach it only through
/// `DeclaredUser::bot`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeclaredBot {
    pub app_key: String,
}

impl DeclaredUser {
    /// The sign-in key this entry is matched on; a bot's is the
    /// `github_app|bot:<appKey>` id its account is created under.
    pub fn sign_in_key(&self) -> Option<String> {
        match (&self.identity, &self.bot) {
            (Some(identity), None) => Some(identity.clone()),
            (None, Some(bot)) => Some(format!("github_app|bot:{}", bot.app_key)),
            _ => None,
        }
    }

    pub fn effective_role(&self) -> UserRole {
        self.role.unwrap_or(UserRole::User)
    }

    pub fn effective_status(&self) -> UserStatus {
        self.status.unwrap_or(UserStatus::Active)
    }
}

/// A user named in Helm values: `{identity: "provider|subject"}` or
/// `{bot: {appKey: …}}`. Never a user id, which differs per database.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub enum UserRef {
    Identity(String),
    Bot(DeclaredBot),
}

impl UserRef {
    /// The sign-in key the account is found by, as [`DeclaredUser::sign_in_key`].
    pub fn sign_in_key(&self) -> String {
        match self {
            Self::Identity(identity) => identity.clone(),
            Self::Bot(bot) => format!("github_app|bot:{}", bot.app_key),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_user_ref_is_an_identity_or_a_bot() {
        let parse = |json: &str| serde_json::from_str::<UserRef>(json);
        assert_eq!(
            parse(r#"{"identity":"google|1"}"#).unwrap().sign_in_key(),
            "google|1"
        );
        assert_eq!(
            parse(r#"{"bot":{"appKey":"ops"}}"#).unwrap().sign_in_key(),
            "github_app|bot:ops"
        );
        assert!(parse(r#"{"bot":{"appKey":"ops","x":1}}"#).is_err());
        assert!(parse(r#""google|1""#).is_err());
    }

    #[test]
    fn a_user_declares_skill_changes_by_plugin() {
        let parse = |json: &str| serde_json::from_str::<DeclaredUser>(json);
        let user = parse(
            r#"{"identity":"google|1","skills":{"soaplabs":
                {"add":["infra/*"],"frontload":["albert-preferences"]}}}"#,
        )
        .unwrap();
        assert_eq!(
            user.skills["soaplabs"].frontload,
            vec!["albert-preferences"]
        );
        assert!(
            parse(r#"{"identity":"google|1","skills":{"soaplabs":["x"]}}"#).is_err(),
            "a person changes the Workspace's set; only a Workspace replaces it"
        );
        assert!(
            parse(r#"{"identity":"google|1","plugins":{}}"#).is_err(),
            "the old `plugins` records must fail the load, not vanish"
        );
    }
}
