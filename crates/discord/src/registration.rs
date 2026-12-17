//! Global command registration, reconciled by name and shape (ADR 0003, flow
//! step 1).
//!
//! The registered set is compared with the set the bot wants, as a map from
//! name to shape. Shape is what a user sees and what dispatch depends on: the
//! kind, description, NSFW flag, default permissions and the option tree
//! (option kinds, names, descriptions, required flags, choices and limits).
//! When the two maps differ in any way (a missing, extra or changed command),
//! the whole set is replaced in one bulk overwrite, which Discord applies
//! atomically and which keeps the IDs of unchanged commands. When they are
//! equal nothing is written, so a restart costs one read.

use std::collections::BTreeMap;

use poise::serenity_prelude as serenity;
use serde_json::Value;

/// What a registration pass did.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Reconciled {
    Unchanged,
    Replaced,
}

/// The comparable shape of one command or option. Built from Discord's JSON,
/// so a registered `Command` and a `CreateCommand` builder compare directly.
/// Absent fields read as Discord's defaults.
#[derive(Clone, Debug, PartialEq)]
struct Shape {
    kind: Value,
    name: Value,
    description: Value,
    required: bool,
    autocomplete: bool,
    nsfw: bool,
    default_member_permissions: Value,
    choices: Vec<(Value, Value)>,
    channel_types: Vec<Value>,
    limits: [Value; 4],
    options: Vec<Shape>,
}

fn field<'a>(value: &'a Value, key: &str) -> &'a Value {
    value.get(key).unwrap_or(&Value::Null)
}

fn flag(value: &Value, key: &str) -> bool {
    field(value, key).as_bool().unwrap_or(false)
}

fn list<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    field(value, key).as_array().map_or(&[], Vec::as_slice)
}

impl Shape {
    /// `default_kind` is Discord's default for the level: 1 (chat input) for
    /// a command; options always carry their kind.
    fn of(value: &Value, default_kind: u64) -> Self {
        let kind = match field(value, "type") {
            Value::Null => Value::from(default_kind),
            kind => kind.clone(),
        };
        let description = match field(value, "description") {
            Value::Null => Value::from(""),
            description => description.clone(),
        };
        Self {
            kind,
            name: field(value, "name").clone(),
            description,
            required: flag(value, "required"),
            autocomplete: flag(value, "autocomplete"),
            nsfw: flag(value, "nsfw"),
            default_member_permissions: field(value, "default_member_permissions").clone(),
            choices: list(value, "choices")
                .iter()
                .map(|choice| {
                    (
                        field(choice, "name").clone(),
                        field(choice, "value").clone(),
                    )
                })
                .collect(),
            channel_types: list(value, "channel_types").to_vec(),
            limits: ["min_value", "max_value", "min_length", "max_length"]
                .map(|key| field(value, key).clone()),
            options: list(value, "options")
                .iter()
                .map(|option| Self::of(option, 0))
                .collect(),
        }
    }
}

/// Name to shape, for a list of serialized commands.
fn shapes(commands: &[Value]) -> BTreeMap<String, Shape> {
    commands
        .iter()
        .map(|command| {
            let name = field(command, "name")
                .as_str()
                .unwrap_or_default()
                .to_owned();
            (name, Shape::of(command, 1))
        })
        .collect()
}

/// Whether the registered set already matches the wanted set.
pub(crate) fn matches(registered: &[Value], wanted: &[Value]) -> bool {
    shapes(registered) == shapes(wanted)
}

fn to_values<T: serde::Serialize>(items: &[T]) -> Result<Vec<Value>, Box<serenity::Error>> {
    items
        .iter()
        .map(|item| {
            serde_json::to_value(item).map_err(|error| Box::new(serenity::Error::Json(error)))
        })
        .collect()
}

/// Makes the application's global commands equal to `wanted`.
pub(crate) async fn reconcile(
    http: &serenity::Http,
    wanted: Vec<serenity::CreateCommand>,
) -> Result<Reconciled, Box<serenity::Error>> {
    let registered = to_values(&http.get_global_commands().await?)?;
    if matches(&registered, &to_values(&wanted)?) {
        return Ok(Reconciled::Unchanged);
    }
    serenity::Command::set_global_commands(http, wanted).await?;
    Ok(Reconciled::Replaced)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use serde_json::json;

    use super::*;

    fn wanted(commands: &[serenity::CreateCommand]) -> Vec<Value> {
        to_values(commands).expect("builders serialize")
    }

    /// A command as Discord returns it: ids, version and defaults filled in.
    fn registered(mut command: Value) -> Value {
        command["id"] = json!("1");
        command["application_id"] = json!("2");
        command["version"] = json!("3");
        command["default_member_permissions"] = Value::Null;
        command["dm_permission"] = json!(true);
        command["nsfw"] = json!(false);
        command["contexts"] = json!([0, 1, 2]);
        command["integration_types"] = json!([0]);
        if command.get("type").is_none() {
            command["type"] = json!(1);
        }
        command
    }

    fn ping() -> serenity::CreateCommand {
        serenity::CreateCommand::new("ping").description("Responds with pong.")
    }

    fn login(cancel_description: &str) -> serenity::CreateCommand {
        serenity::CreateCommand::new("login")
            .description("Sign in the Rust+ companion account.")
            .add_option(serenity::CreateCommandOption::new(
                serenity::CommandOptionType::SubCommand,
                "start",
                "Start a login.",
            ))
            .add_option(serenity::CreateCommandOption::new(
                serenity::CommandOptionType::SubCommand,
                "cancel",
                cancel_description,
            ))
    }

    fn as_registered(commands: &[serenity::CreateCommand]) -> Vec<Value> {
        wanted(commands).into_iter().map(registered).collect()
    }

    #[test]
    fn identical_sets_match_whatever_the_order_and_server_fields() {
        let want = wanted(&[ping(), login("Cancel the login.")]);
        let mut have = as_registered(&[login("Cancel the login."), ping()]);
        assert!(matches(&have, &want));
        have.reverse();
        assert!(matches(&have, &want));
    }

    #[test]
    fn a_missing_command_needs_a_write() {
        let want = wanted(&[ping(), login("Cancel the login.")]);
        let have = as_registered(&[ping()]);
        assert!(!matches(&have, &want));
    }

    #[test]
    fn a_stale_extra_command_needs_a_write() {
        let want = wanted(&[ping()]);
        let have = as_registered(&[ping(), login("Cancel the login.")]);
        assert!(!matches(&have, &want));
    }

    #[test]
    fn a_changed_option_is_updated_not_skipped() {
        let want = wanted(&[ping(), login("Cancel the login in progress.")]);
        let have = as_registered(&[ping(), login("Cancel the login.")]);
        assert!(!matches(&have, &want));
    }

    #[test]
    fn a_changed_option_kind_or_requirement_needs_a_write() {
        let option = |required| {
            serenity::CreateCommand::new("ping")
                .description("Responds with pong.")
                .add_option(
                    serenity::CreateCommandOption::new(
                        serenity::CommandOptionType::String,
                        "text",
                        "Text.",
                    )
                    .required(required),
                )
        };
        assert!(matches(
            &as_registered(&[option(true)]),
            &wanted(&[option(true)])
        ));
        assert!(!matches(
            &as_registered(&[option(false)]),
            &wanted(&[option(true)])
        ));
        let as_integer = serenity::CreateCommand::new("ping")
            .description("Responds with pong.")
            .add_option(
                serenity::CreateCommandOption::new(
                    serenity::CommandOptionType::Integer,
                    "text",
                    "Text.",
                )
                .required(true),
            );
        assert!(!matches(
            &as_registered(&[as_integer]),
            &wanted(&[option(true)])
        ));
    }

    #[test]
    fn a_changed_description_or_permission_needs_a_write() {
        let have = as_registered(&[ping()]);
        let described = serenity::CreateCommand::new("ping").description("Says pong.");
        assert!(!matches(&have, &wanted(&[described])));
        let restricted = ping().default_member_permissions(serenity::Permissions::ADMINISTRATOR);
        assert!(!matches(&have, &wanted(&[restricted])));
    }

    #[test]
    fn the_poise_command_set_round_trips() {
        let commands = crate::command_set(true);
        let builders = poise::builtins::create_application_commands(&commands);
        let want = wanted(&builders);
        assert!(matches(&as_registered(&builders), &want));
        let names: Vec<&str> = want
            .iter()
            .filter_map(|command| command["name"].as_str())
            .collect();
        assert_eq!(names, ["ping", "login"]);
    }
}
