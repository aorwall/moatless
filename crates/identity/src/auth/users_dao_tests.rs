//! Internal-uuid identity: provider-id resolution and the native-uuid foreign
//! keys. `#[sqlx::test]` applies every migration (0090 included) to a throwaway
//! database, so these run against the real uuid-typed `users.id`.

use chrono::Utc;
use sqlx::PgPool;
use uuid::Uuid;

use super::{PgUserDao, UserDao};
use crate::auth::password::dao::{PgUserCredentialDao, UserCredentialDao};
use crate::auth::users::User;

fn make_user(id: Uuid, login: &str, provider: &str, provider_user_id: &str) -> User {
    let now = Utc::now();
    User {
        id,
        login: login.to_string(),
        email: Some(format!("{login}@example.test")),
        name: None,
        avatar_url: None,
        provider: provider.to_string(),
        provider_user_id: Some(provider_user_id.to_string()),
        created_at: now,
        last_login_at: now,
        settings: serde_json::json!({}),
        is_bot: false,
    }
}

/// Login resolves by `(provider, provider_user_id)`; legacy references resolve
/// by `provider_user_id` alone. `github`/`github_app` collapse to one key.
#[sqlx::test]
async fn resolves_users_by_provider_and_legacy_id(pool: PgPool) {
    let repo = PgUserDao(pool.clone());

    // GitHub OAuth user: internal uuid + preserved numeric provider id.
    let gh = Uuid::new_v4();
    repo.upsert_user(&make_user(gh, "octocat", "github", "609489"))
        .await
        .unwrap();
    repo.upsert_provider_id(&gh, "github", "609489")
        .await
        .unwrap();

    let a0 = Uuid::new_v4();
    repo.upsert_user(&make_user(a0, "alice", "auth0", "auth0|abc"))
        .await
        .unwrap();
    repo.upsert_provider_id(&a0, "auth0", "auth0|abc")
        .await
        .unwrap();

    let loc = Uuid::new_v4();
    repo.upsert_user(&make_user(loc, "bob", "local", "local:bob"))
        .await
        .unwrap();
    repo.upsert_provider_id(&loc, "local", "local:bob")
        .await
        .unwrap();

    // Bot: `github_app` collapses to the `github` lookup key at the call site.
    let bot = Uuid::new_v4();
    repo.upsert_user(&make_user(
        bot,
        "reviewer[bot]",
        "github_app",
        "bot:reviewer",
    ))
    .await
    .unwrap();
    repo.upsert_provider_id(&bot, "github", "bot:reviewer")
        .await
        .unwrap();

    // Login path: (provider, provider_user_id) -> internal uuid.
    assert_eq!(
        repo.find_user_by_sign_in_key("github", "609489")
            .await
            .unwrap()
            .unwrap()
            .id,
        gh
    );
    assert_eq!(
        repo.find_user_by_sign_in_key("auth0", "auth0|abc")
            .await
            .unwrap()
            .unwrap()
            .id,
        a0
    );
    assert_eq!(
        repo.find_user_by_sign_in_key("github", "bot:reviewer")
            .await
            .unwrap()
            .unwrap()
            .id,
        bot
    );
    assert!(
        repo.find_user_by_sign_in_key("github", "does-not-exist")
            .await
            .unwrap()
            .is_none()
    );
    // A github user is not reachable under the auth0 provider key.
    assert!(
        repo.find_user_by_sign_in_key("auth0", "609489")
            .await
            .unwrap()
            .is_none()
    );

    // Legacy path: provider_user_id alone, regardless of provider.
    assert_eq!(
        repo.find_user_by_legacy_id("609489")
            .await
            .unwrap()
            .unwrap()
            .id,
        gh
    );
    assert_eq!(
        repo.find_user_by_legacy_id("auth0|abc")
            .await
            .unwrap()
            .unwrap()
            .id,
        a0
    );
    assert_eq!(
        repo.find_user_by_legacy_id("local:bob")
            .await
            .unwrap()
            .unwrap()
            .id,
        loc
    );
    assert_eq!(
        repo.find_user_by_legacy_id("bot:reviewer")
            .await
            .unwrap()
            .unwrap()
            .id,
        bot
    );
    assert!(repo.find_user_by_legacy_id("nope").await.unwrap().is_none());

    // The provider id is preserved on the user row.
    assert_eq!(
        repo.get_user(&gh)
            .await
            .unwrap()
            .unwrap()
            .provider_user_id
            .as_deref(),
        Some("609489")
    );
}

/// An account's sign-in keys come from its own row, its `user_provider_ids`
/// rows and its `oidc_identities` rows, which is what `auth.users` matches.
#[sqlx::test]
async fn sign_in_keys_gather_every_source(pool: PgPool) {
    let repo = PgUserDao(pool.clone());
    let uid = Uuid::new_v4();
    repo.upsert_user(&make_user(uid, "octocat", "github_app", "609489"))
        .await
        .unwrap();
    repo.upsert_provider_id(&uid, "github", "609489")
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO oidc_identities (id, issuer, subject, provider_id, user_id) \
         VALUES (gen_random_uuid(), 'https://idp.example', 'sub-1', 'corp', $1)",
    )
    .bind(uid)
    .execute(&pool)
    .await
    .unwrap();
    let other = Uuid::new_v4();
    repo.upsert_user(&make_user(other, "other", "github", "2"))
        .await
        .unwrap();

    let mut keys = repo.sign_in_keys(&uid).await.unwrap();
    keys.sort();
    assert_eq!(keys, ["corp|sub-1", "github_app|609489", "github|609489"]);
    assert_eq!(
        repo.find_user_by_sign_in_key("corp", "sub-1")
            .await
            .unwrap()
            .unwrap()
            .id,
        uid
    );
    let all = repo.sign_in_keys_of(&[uid, other]).await.unwrap();
    assert_eq!(all[&other], ["github|2"]);
    assert!(repo.sign_in_keys(&Uuid::new_v4()).await.unwrap().is_empty());
}

/// `user_credentials.user_id` is a native `uuid` referencing `users.id`; rows
/// resolve through the DAO and the FK rejects an unknown user.
#[sqlx::test]
async fn native_uuid_foreign_keys_resolve_and_enforce(pool: PgPool) {
    let users = PgUserDao(pool.clone());
    let creds = PgUserCredentialDao(pool.clone());

    let uid = Uuid::new_v4();
    users
        .upsert_user(&make_user(uid, "carol", "github", "12345"))
        .await
        .unwrap();

    creds
        .upsert(&uid, "carol", "$argon2id$hash", false)
        .await
        .unwrap();
    assert_eq!(
        creds.find_by_user_id(&uid).await.unwrap().unwrap().user_id,
        uid
    );

    // The FK is load-bearing: a credential for an unknown user is rejected.
    let err = creds
        .upsert(&Uuid::new_v4(), "orphan", "$argon2id$hash", false)
        .await;
    assert!(
        err.is_err(),
        "user_credentials.user_id FK must reject an unknown user"
    );
}

/// A merge keeps the entry's other fields and every other entry, and names no
/// user it cannot find.
#[sqlx::test]
async fn a_settings_entry_merge_keeps_what_it_does_not_name(pool: PgPool) {
    let repo = PgUserDao(pool.clone());
    let id = Uuid::new_v4();
    let user = make_user(id, "settings-user", "github", "4242");
    repo.upsert_user(&user).await.unwrap();
    sqlx::query("UPDATE users SET settings = $2 WHERE id = $1")
        .bind(id)
        .bind(serde_json::json!({ "other": { "kept": true }, "t3": "not an object" }))
        .execute(&pool)
        .await
        .unwrap();

    let merged = repo
        .merge_settings_entry(&id, "t3", &serde_json::json!({ "a": 1 }))
        .await
        .unwrap();
    assert_eq!(merged, Some(serde_json::json!({ "a": 1 })));
    repo.merge_settings_entry(&id, "t3", &serde_json::json!({ "b": [2] }))
        .await
        .unwrap();

    assert_eq!(
        repo.settings_entry(&id, "t3").await.unwrap(),
        Some(serde_json::json!({ "a": 1, "b": [2] }))
    );
    assert_eq!(
        repo.settings_entry(&id, "other").await.unwrap(),
        Some(serde_json::json!({ "kept": true }))
    );
    assert_eq!(repo.settings_entry(&id, "absent").await.unwrap(), None);
    let nobody = Uuid::new_v4();
    assert_eq!(repo.settings_entry(&nobody, "t3").await.unwrap(), None);
    assert_eq!(
        repo.merge_settings_entry(&nobody, "t3", &serde_json::json!({}))
            .await
            .unwrap(),
        None
    );
}
