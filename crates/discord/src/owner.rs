//! Who may run `/login` (ADR 0003, flow step 1).
//!
//! "Owner" is exactly one Discord user: the application owner for a solo app,
//! and only the team owner for a team app. Admin and Developer team members
//! never qualify, and for team apps `application_info.owner` is a placeholder
//! user, so it is ignored.
//!
//! The owner is looked up once, before Poise's `FrameworkOptions` are built,
//! because Poise reads `owners` as a fixed set. Any failure leaves the set
//! empty, so `/login` refuses everyone (fail closed). Changing the owner needs
//! a restart.

use std::{collections::HashSet, future::Future, time::Duration};

use poise::serenity_prelude as serenity;
use tokio_util::sync::CancellationToken;

/// Bound on the startup owner lookup.
pub(crate) const OWNER_LOOKUP_TIMEOUT: Duration = Duration::from_secs(10);

/// How the startup owner lookup ended.
#[derive(Debug, Eq, PartialEq)]
pub(crate) enum OwnerLookup {
    /// The set Poise checks `owners_only` against. Empty when the lookup
    /// failed or timed out, or the application has no usable owner.
    Resolved(HashSet<serenity::UserId>),
    /// Shutdown was requested during the lookup.
    Cancelled,
}

/// The single user allowed to run `/login`, if the application has one.
pub(crate) fn owner_of(info: &serenity::CurrentApplicationInfo) -> Option<serenity::UserId> {
    match &info.team {
        Some(team) => Some(team.owner_user_id),
        None => info.owner.as_ref().map(|owner| owner.id),
    }
}

/// Runs `lookup` under `cancellation` and `timeout` and reduces its result to
/// the owner set. Never fails: every error becomes an empty set.
pub(crate) async fn resolve_owners<F>(
    lookup: F,
    cancellation: &CancellationToken,
    timeout: Duration,
) -> OwnerLookup
where
    F: Future<Output = Result<serenity::CurrentApplicationInfo, serenity::Error>>,
{
    let info = tokio::select! {
        biased;
        () = cancellation.cancelled() => return OwnerLookup::Cancelled,
        result = tokio::time::timeout(timeout, lookup) => result,
    };
    let owner = match info {
        Ok(Ok(info)) => owner_of(&info),
        // The error text is not logged: the request URL and Discord's answer
        // are not needed to act on this, and the set fails closed anyway.
        Ok(Err(_)) => {
            tracing::warn!("Discord application owner lookup failed; /login denies everyone");
            None
        }
        Err(_) => {
            tracing::warn!(
                timeout_secs = timeout.as_secs(),
                "Discord application owner lookup timed out; /login denies everyone"
            );
            None
        }
    };
    match owner {
        Some(owner) => {
            tracing::info!("Discord application owner resolved for /login");
            OwnerLookup::Resolved(HashSet::from([owner]))
        }
        None => OwnerLookup::Resolved(HashSet::new()),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    const APP_OWNER: u64 = 111_111_111_111_111_111;
    const TEAM_OWNER: u64 = 222_222_222_222_222_222;
    const TEAM_ADMIN: u64 = 333_333_333_333_333_333;
    const TEAM_PLACEHOLDER: u64 = 444_444_444_444_444_444;

    fn user(id: u64, name: &str) -> serde_json::Value {
        serde_json::json!({
            "id": id.to_string(),
            "username": name,
            "discriminator": "0",
            "global_name": null,
            "avatar": null,
        })
    }

    fn member(id: u64, role: &str) -> serde_json::Value {
        serde_json::json!({
            "membership_state": 2,
            "permissions": ["*"],
            "team_id": "555555555555555555",
            "user": user(id, "member"),
            "role": role,
        })
    }

    /// The shape Discord returns from `GET /oauth2/applications/@me`.
    fn info(
        owner: Option<serde_json::Value>,
        team: Option<serde_json::Value>,
    ) -> serenity::CurrentApplicationInfo {
        let mut value = serde_json::json!({
            "id": "999999999999999999",
            "name": "xiao",
            "icon": null,
            "description": "",
            "bot_public": false,
            "bot_require_code_grant": false,
            "verify_key": "00",
            "team": team,
        });
        if let Some(owner) = owner {
            value["owner"] = owner;
        }
        serde_json::from_value(value).expect("application info fixture deserializes")
    }

    fn team() -> serde_json::Value {
        serde_json::json!({
            "icon": null,
            "id": "555555555555555555",
            "name": "xiao team",
            "owner_user_id": TEAM_OWNER.to_string(),
            "members": [member(TEAM_ADMIN, "admin"), member(TEAM_OWNER, "admin")],
        })
    }

    fn id(value: u64) -> serenity::UserId {
        serenity::UserId::new(value)
    }

    #[test]
    fn solo_app_owner_is_the_application_owner() {
        let info = info(Some(user(APP_OWNER, "owner")), None);
        assert_eq!(owner_of(&info), Some(id(APP_OWNER)));
    }

    #[test]
    fn team_app_owner_is_the_team_owner_only() {
        // For team apps Discord reports a placeholder as `owner`.
        let info = info(
            Some(user(TEAM_PLACEHOLDER, "team-placeholder")),
            Some(team()),
        );
        assert_eq!(owner_of(&info), Some(id(TEAM_OWNER)));
    }

    #[test]
    fn app_without_owner_or_team_has_no_owner() {
        assert_eq!(owner_of(&info(None, None)), None);
    }

    #[tokio::test]
    async fn resolved_owner_is_the_only_member_of_the_set() {
        let cancellation = CancellationToken::new();
        let lookup = async { Ok(info(Some(user(TEAM_PLACEHOLDER, "x")), Some(team()))) };
        let owners = resolve_owners(lookup, &cancellation, OWNER_LOOKUP_TIMEOUT).await;
        assert_eq!(
            owners,
            OwnerLookup::Resolved(HashSet::from([id(TEAM_OWNER)]))
        );
    }

    #[tokio::test]
    async fn failed_lookup_fails_closed() {
        let cancellation = CancellationToken::new();
        let lookup = async { Err(serenity::Error::Other("lookup failed")) };
        let owners = resolve_owners(lookup, &cancellation, OWNER_LOOKUP_TIMEOUT).await;
        assert_eq!(owners, OwnerLookup::Resolved(HashSet::new()));
    }

    #[tokio::test]
    async fn ownerless_app_fails_closed() {
        let cancellation = CancellationToken::new();
        let lookup = async { Ok(info(None, None)) };
        let owners = resolve_owners(lookup, &cancellation, OWNER_LOOKUP_TIMEOUT).await;
        assert_eq!(owners, OwnerLookup::Resolved(HashSet::new()));
    }

    #[tokio::test(start_paused = true)]
    async fn hung_lookup_times_out_and_fails_closed() {
        let cancellation = CancellationToken::new();
        let lookup = std::future::pending();
        let owners = resolve_owners(lookup, &cancellation, OWNER_LOOKUP_TIMEOUT).await;
        assert_eq!(owners, OwnerLookup::Resolved(HashSet::new()));
    }

    #[tokio::test]
    async fn cancellation_ends_the_lookup() {
        let cancellation = CancellationToken::new();
        cancellation.cancel();
        let lookup = std::future::pending();
        let owners = resolve_owners(lookup, &cancellation, OWNER_LOOKUP_TIMEOUT).await;
        assert_eq!(owners, OwnerLookup::Cancelled);
    }
}
