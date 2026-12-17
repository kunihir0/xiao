//! `/login start` and `/login cancel` (ADR 0003, flow steps 1 and 5).
//!
//! The adapter talks to the [`CompanionLoginService`] port and nothing else.
//! Both subcommands are slash-only, ephemeral, deferred and `owners_only`;
//! Poise rejects anyone outside the owner set (see [`crate::owner`]) before
//! the handler runs, and the framework error handler answers with the
//! ephemeral denial.
//!
//! One `/login start` invocation owns its whole conversation:
//! 1. it posts the one-time link (angle brackets, embeds suppressed), the
//!    host and the confirm code; if that post fails the login is cancelled;
//! 2. when the coordinator has opened the result it posts the SteamID with
//!    Confirm and Cancel buttons that only the invoking user can press;
//! 3. it shows the outcome.
//!
//! The answer goes back on the `decide` sender of
//! [`LoginEvent::AwaitingConfirm`]. Dropping that sender without an answer
//! counts as Cancel, so every way of not pressing Confirm (a timeout, a
//! failed prompt, shutdown) drops the token.
//!
//! # Logging
//!
//! Nothing here logs the link, the confirm code, a SteamID or Discord's error
//! text (a failed interaction request carries the interaction token in its
//! URL). Log lines carry fixed labels only.

use std::{sync::Arc, time::Duration};

use bot_application::{
    CompanionLoginService, Decision, DiscordUserId, FailureCode, LoginEvent, LoginFailure,
    LoginOutcome, LoginStartError, LoginTicket, SwitchError,
};
use poise::{futures_util::StreamExt, serenity_prelude as serenity};
use tokio::sync::{mpsc, oneshot};

use crate::{ApplicationContext, DiscordError};

/// The registered name of the parent command.
pub const LOGIN_COMMAND_NAME: &str = "login";

/// The ephemeral answer to anyone outside the owner set.
pub(crate) const OWNER_ONLY_DENIAL: &str = "Only the bot owner can use /login.";

/// Answer to a button press by anyone but the invoking user. Ephemeral
/// prompts are only visible to that user, so this is a second line of
/// defence.
const NOT_YOUR_PROMPT: &str = "Only the person who ran /login can answer this.";

/// Backstop on how long the prompt collects presses. The coordinator's own
/// confirmation timeout normally ends the prompt first, with a `Finished`
/// event; if it does not, the prompt gives up and that counts as Cancel.
const PROMPT_LIMIT: Duration = Duration::from_secs(15 * 60);

const STEAM_PROFILE_BASE: &str = "https://steamcommunity.com/profiles/";

/// `/login` parent. Never runs: a subcommand is required.
#[poise::command(
    slash_command,
    owners_only,
    subcommands("start", "cancel"),
    subcommand_required
)]
pub(crate) async fn login(_ctx: ApplicationContext<'_>) -> Result<(), DiscordError> {
    Ok(())
}

/// Start a login: get a one-time link to sign in the Rust+ companion account.
#[poise::command(slash_command, owners_only, ephemeral)]
async fn start(ctx: ApplicationContext<'_>) -> Result<(), DiscordError> {
    ctx.defer_response(true).await.map_err(|_| api("defer"))?;
    let Some(service) = ctx.data().login.clone() else {
        return answer(ctx, LoginStartError::Disabled.to_string()).await;
    };
    let owner = invoker(ctx)?;
    let ticket = match service.begin(owner).await {
        Ok(ticket) => ticket,
        Err(error) => return answer(ctx, start_error_message(error)).await,
    };
    let LoginTicket {
        link,
        confirm_code,
        events,
    } = ticket;
    let posted = match link_message(&link, confirm_code.as_str()) {
        Some(content) => ctx
            .interaction
            .edit_response(
                ctx.serenity_context(),
                serenity::EditInteractionResponse::new()
                    .content(content)
                    .flags(serenity::MessageFlags::SUPPRESS_EMBEDS),
            )
            .await
            .is_ok(),
        None => false,
    };
    drop(link);
    if !posted {
        // Nobody can use a link they never saw: end the login now rather
        // than at its deadline.
        tracing::warn!("posting the /login link failed; cancelling the login");
        drop(events);
        if service.cancel(owner).await.is_err() {
            tracing::warn!("cancelling the unposted login failed; it expires on its own");
        }
        return Err(DiscordError::Command(
            "posting the login link failed".to_owned(),
        ));
    }
    Conversation {
        ctx,
        nonce: ctx.interaction.id.get(),
        invoker: ctx.interaction.user.id,
    }
    .follow(events)
    .await;
    Ok(())
}

/// Cancel the login in progress, if any.
#[poise::command(slash_command, owners_only, ephemeral)]
async fn cancel(ctx: ApplicationContext<'_>) -> Result<(), DiscordError> {
    ctx.defer_response(true).await.map_err(|_| api("defer"))?;
    let Some(service) = ctx.data().login.clone() else {
        return answer(ctx, LoginStartError::Disabled.to_string()).await;
    };
    let message = match service.cancel(invoker(ctx)?).await {
        Ok(true) => "Cancelled the login in progress.".to_owned(),
        Ok(false) => "No login is in progress.".to_owned(),
        Err(error) => start_error_message(error),
    };
    answer(ctx, message).await
}

fn api(step: &'static str) -> DiscordError {
    DiscordError::Api(format!("/login {step} request failed"))
}

fn invoker(ctx: ApplicationContext<'_>) -> Result<DiscordUserId, DiscordError> {
    DiscordUserId::new(ctx.interaction.user.id.get())
        .map_err(|_| DiscordError::Command("invalid invoking user".to_owned()))
}

/// Replaces the deferred response with `content`.
async fn answer(ctx: ApplicationContext<'_>, content: String) -> Result<(), DiscordError> {
    ctx.interaction
        .edit_response(
            ctx.serenity_context(),
            serenity::EditInteractionResponse::new().content(content),
        )
        .await
        .map(|_| ())
        .map_err(|_| api("reply"))
}

/// One `/login start` after its link was posted.
struct Conversation<'a> {
    ctx: ApplicationContext<'a>,
    /// Unique per invocation; namespaces the button IDs.
    nonce: u64,
    invoker: serenity::UserId,
}

/// Where the outcome is shown once the login ends.
enum OutcomeTarget {
    /// The original (link) message, through the command's interaction.
    Original,
    /// The prompt follow-up, through the command's interaction.
    Prompt(serenity::MessageId),
    /// The prompt, through the button press that answered it. A press has its
    /// own interaction token, valid for 15 minutes from the press, so a slow
    /// enrollment can still report back.
    Press(Box<serenity::ComponentInteraction>),
}

impl Conversation<'_> {
    async fn follow(self, mut events: mpsc::Receiver<LoginEvent>) {
        let cancellation = self.ctx.data().cancellation.clone();
        let mut target = OutcomeTarget::Original;
        let (outcome, target) = loop {
            let event = tokio::select! {
                biased;
                () = cancellation.cancelled() => return,
                event = events.recv() => event,
            };
            match event {
                Some(LoginEvent::AwaitingConfirm {
                    steam_id,
                    replaces,
                    decide,
                }) => {
                    self.retire_link().await;
                    let prompt = prompt_message(steam_id.value(), replaces.map(|id| id.value()));
                    match self.ask(prompt, decide, &mut events).await {
                        Asked::Finished(outcome, at) => break (outcome, at),
                        Asked::Answered(at) => target = at,
                        Asked::Shutdown => return,
                    }
                }
                Some(LoginEvent::Finished(outcome)) => break (Some(outcome), target),
                // The coordinator stopped without an outcome.
                None => break (None, target),
            }
        };
        let content = outcome
            .as_ref()
            .map_or_else(|| "The login ended.".to_owned(), outcome_message);
        self.show(target, content).await;
    }

    /// The link is single-use and claimed by now: take it out of the chat.
    async fn retire_link(&self) {
        let edit = serenity::EditInteractionResponse::new()
            .content("The login link was used. Check the confirmation below.");
        if self
            .ctx
            .interaction
            .edit_response(self.ctx.serenity_context(), edit)
            .await
            .is_err()
        {
            tracing::warn!("removing the used /login link from the reply failed");
        }
    }

    /// Posts the confirmation prompt and collects the invoker's answer.
    async fn ask(
        &self,
        prompt: String,
        decide: oneshot::Sender<Decision>,
        events: &mut mpsc::Receiver<LoginEvent>,
    ) -> Asked {
        let ctx = self.ctx;
        let followup = serenity::CreateInteractionResponseFollowup::new()
            .content(prompt)
            .flags(serenity::MessageFlags::EPHEMERAL | serenity::MessageFlags::SUPPRESS_EMBEDS)
            .components(vec![decision_buttons(self.nonce)]);
        let message = match ctx
            .interaction
            .create_followup(ctx.serenity_context(), followup)
            .await
        {
            Ok(message) => message,
            Err(_) => {
                // The owner never saw the SteamID: answer Cancel.
                tracing::warn!("posting the /login confirmation failed; cancelling");
                drop(decide);
                return self.wait_finished(events, OutcomeTarget::Original).await;
            }
        };
        let mut presses = serenity::ComponentInteractionCollector::new(ctx.serenity_context())
            .message_id(message.id)
            .timeout(PROMPT_LIMIT)
            .stream();
        let cancellation = ctx.data().cancellation.clone();
        loop {
            tokio::select! {
                biased;
                () = cancellation.cancelled() => return Asked::Shutdown,
                event = events.recv() => {
                    // The coordinator ended the login first (confirmation
                    // timeout, `/login cancel`, a newer `/login start`).
                    drop(decide);
                    let outcome = finished(event);
                    return Asked::Finished(outcome, OutcomeTarget::Prompt(message.id));
                }
                press = presses.next() => {
                    let Some(press) = press else {
                        // The backstop ran out: that counts as Cancel.
                        drop(decide);
                        return self
                            .wait_finished(events, OutcomeTarget::Prompt(message.id))
                            .await;
                    };
                    match classify_press(&press.data.custom_id, press.user.id, self.invoker, self.nonce) {
                        Press::Unrelated => {}
                        Press::NotInvoker => refuse_press(ctx, &press).await,
                        Press::Decide(decision) => {
                            acknowledge(ctx, &press, decision).await;
                            // The coordinator may have given up a moment ago;
                            // its `Finished` event says so.
                            let _ = decide.send(decision);
                            return Asked::Answered(OutcomeTarget::Press(Box::new(press)));
                        }
                    }
                }
            }
        }
    }

    /// After the decision is gone without a press: wait for the outcome.
    async fn wait_finished(
        &self,
        events: &mut mpsc::Receiver<LoginEvent>,
        target: OutcomeTarget,
    ) -> Asked {
        let cancellation = self.ctx.data().cancellation.clone();
        tokio::select! {
            biased;
            () = cancellation.cancelled() => Asked::Shutdown,
            event = events.recv() => Asked::Finished(finished(event), target),
        }
    }

    async fn show(&self, target: OutcomeTarget, content: String) {
        let ctx = self.ctx;
        let http = ctx.serenity_context();
        let shown = match target {
            OutcomeTarget::Original => ctx
                .interaction
                .edit_response(
                    http,
                    serenity::EditInteractionResponse::new().content(content),
                )
                .await
                .is_ok(),
            OutcomeTarget::Prompt(message) => ctx
                .interaction
                .edit_followup(
                    http,
                    message,
                    serenity::CreateInteractionResponseFollowup::new()
                        .content(content)
                        .components(Vec::new()),
                )
                .await
                .is_ok(),
            OutcomeTarget::Press(press) => press
                .edit_response(
                    http,
                    serenity::EditInteractionResponse::new()
                        .content(content)
                        .components(Vec::new()),
                )
                .await
                .is_ok(),
        };
        if !shown {
            tracing::warn!("showing the /login outcome failed");
        }
    }
}

enum Asked {
    /// The login ended while the prompt was up, or the prompt failed.
    Finished(Option<LoginOutcome>, OutcomeTarget),
    /// The invoker answered; the outcome follows as an event.
    Answered(OutcomeTarget),
    Shutdown,
}

/// A `Finished` outcome, or `None` when the event stream ended or a second
/// prompt arrived (which the coordinator never sends).
fn finished(event: Option<LoginEvent>) -> Option<LoginOutcome> {
    match event {
        Some(LoginEvent::Finished(outcome)) => Some(outcome),
        _ => None,
    }
}

async fn refuse_press(ctx: ApplicationContext<'_>, press: &serenity::ComponentInteraction) {
    let response = serenity::CreateInteractionResponse::Message(
        serenity::CreateInteractionResponseMessage::new()
            .content(NOT_YOUR_PROMPT)
            .ephemeral(true),
    );
    if press
        .create_response(ctx.serenity_context(), response)
        .await
        .is_err()
    {
        tracing::warn!("refusing a /login button press failed");
    }
}

/// Answers the press by replacing the buttons with what happens next.
async fn acknowledge(
    ctx: ApplicationContext<'_>,
    press: &serenity::ComponentInteraction,
    decision: Decision,
) {
    let content = match decision {
        Decision::Confirm => "Confirmed. Registering the account…",
        Decision::Cancel => "Cancelled. Nothing was registered.",
    };
    let response = serenity::CreateInteractionResponse::UpdateMessage(
        serenity::CreateInteractionResponseMessage::new()
            .content(content)
            .components(Vec::new()),
    );
    if press
        .create_response(ctx.serenity_context(), response)
        .await
        .is_err()
    {
        tracing::warn!("acknowledging a /login button press failed");
    }
}

/// What a button press means for one prompt.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Press {
    /// The invoking user answered this prompt.
    Decide(Decision),
    /// Someone else pressed one of this prompt's buttons.
    NotInvoker,
    /// Not one of this prompt's buttons.
    Unrelated,
}

fn button_id(nonce: u64, decision: Decision) -> String {
    format!("xiao.login.{nonce}.{}", decision.as_str())
}

/// Classifies a press on the prompt of invocation `nonce`.
pub(crate) fn classify_press(
    custom_id: &str,
    presser: serenity::UserId,
    invoker: serenity::UserId,
    nonce: u64,
) -> Press {
    let decision = [Decision::Confirm, Decision::Cancel]
        .into_iter()
        .find(|decision| custom_id == button_id(nonce, *decision));
    match decision {
        None => Press::Unrelated,
        Some(_) if presser != invoker => Press::NotInvoker,
        Some(decision) => Press::Decide(decision),
    }
}

fn decision_buttons(nonce: u64) -> serenity::CreateActionRow {
    serenity::CreateActionRow::Buttons(vec![
        serenity::CreateButton::new(button_id(nonce, Decision::Confirm))
            .label("Confirm")
            .style(serenity::ButtonStyle::Success),
        serenity::CreateButton::new(button_id(nonce, Decision::Cancel))
            .label("Cancel")
            .style(serenity::ButtonStyle::Danger),
    ])
}

/// The host of `https://<host>/l#...`, which the coordinator builds.
pub(crate) fn link_host(link: &str) -> Option<&str> {
    let rest = link.strip_prefix("https://")?;
    let (host, _) = rest.split_once('/')?;
    (!host.is_empty()).then_some(host)
}

/// The reply that carries the one-time link. `None` if the link is not the
/// `https://<host>/...` form the coordinator builds, in which case nothing
/// is posted and the login is cancelled.
pub(crate) fn link_message(link: &str, confirm_code: &str) -> Option<String> {
    let host = link_host(link)?;
    Some(format!(
        "Open this one-time link to sign in to Rust+ with your Steam account. \
         It works once and expires soon. Don't share it.\n\
         <{link}>\n\
         The page is on **{host}** and must show the confirm code **{confirm_code}**. \
         If either differs, don't continue."
    ))
}

/// The confirmation prompt. SteamIDs are not secrets; the owner must see the
/// account before anything is registered.
pub(crate) fn prompt_message(steam_id: u64, replaces: Option<u64>) -> String {
    let replacing = match replaces {
        Some(old) => format!(
            "Confirming replaces the current account, SteamID64 {old}, and clears its pairings.\n"
        ),
        None => String::new(),
    };
    format!(
        "Logged in as SteamID64 {steam_id}\n\
         <{STEAM_PROFILE_BASE}{steam_id}>\n\
         {replacing}\
         Confirm only if this is your Steam account. Nothing is registered until you press Confirm."
    )
}

/// What the owner reads when a login ends.
pub(crate) fn outcome_message(outcome: &LoginOutcome) -> String {
    match outcome {
        LoginOutcome::Registered { steam_id } => format!(
            "Registered SteamID64 {}. Pair a server in game to finish.",
            steam_id.value()
        ),
        LoginOutcome::Reregistered { steam_id } => format!(
            "Registered SteamID64 {} again with the new login.",
            steam_id.value()
        ),
        LoginOutcome::Replaced { from, to } => format!(
            "Replaced SteamID64 {} with SteamID64 {}. Pair a server in game to finish. \
             If RUSTPLUS_STEAM_ID and RUSTPLUS_STEAM_AUTH_TOKEN_FILE are still set, remove them.",
            from.value(),
            to.value()
        ),
        LoginOutcome::Cancelled => "Login cancelled. Nothing was registered.".to_owned(),
        LoginOutcome::Superseded => "A newer /login start replaced this login.".to_owned(),
        LoginOutcome::Expired => {
            "The login link expired. Run /login start to get a new one.".to_owned()
        }
        LoginOutcome::Failed(failure) => failure_message(*failure),
    }
}

fn failure_message(failure: LoginFailure) -> String {
    match failure {
        LoginFailure::ConfirmTimeout => {
            "No answer in time, so nothing was registered. Run /login start to try again."
                .to_owned()
        }
        LoginFailure::Browser(FailureCode::SteamSignoutFailed) => {
            "The login failed and the Steam web session it opened could not be signed out. \
             Revoke it in Steam under Authorized Devices."
                .to_owned()
        }
        LoginFailure::Switch(SwitchError::Timeout) => format!(
            "The account is registered, but {}. It may still finish; check the bot logs.",
            SwitchError::Timeout
        ),
        LoginFailure::Switch(error) => {
            format!("The account is registered, but {error}.")
        }
        LoginFailure::AccountsChanged => {
            "The active account changed while you were confirming, so nothing was registered. \
             Run /login start again."
                .to_owned()
        }
        LoginFailure::Interrupted => {
            "The bot shut down while registering. The next start picks up the account if it \
             was registered."
                .to_owned()
        }
        other => format!("The login failed ({}).", other.code()),
    }
}

/// The answer to `/login start` or `/login cancel` when it could not proceed.
pub(crate) fn start_error_message(error: LoginStartError) -> String {
    let mut message = error.to_string();
    if let Some(first) = message.get_mut(..1) {
        first.make_ascii_uppercase();
    }
    message.push('.');
    if error == LoginStartError::Busy {
        message.push_str(" Try again in a moment.");
    }
    message
}

/// Keeps the service type in one place for the framework data.
pub(crate) type LoginService = Arc<dyn CompanionLoginService>;

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use bot_domain::SteamId;

    use super::*;

    const LINK: &str = "https://login.example.org/l#c2VjcmV0.a2V5";
    const INVOKER: u64 = 10;
    const OTHER: u64 = 20;
    const NONCE: u64 = 42;

    fn user(id: u64) -> serenity::UserId {
        serenity::UserId::new(id)
    }

    fn steam(value: u64) -> SteamId {
        SteamId::new(value).unwrap()
    }

    #[test]
    fn only_the_invoker_can_answer_the_prompt() {
        for decision in [Decision::Confirm, Decision::Cancel] {
            let id = button_id(NONCE, decision);
            assert_eq!(
                classify_press(&id, user(INVOKER), user(INVOKER), NONCE),
                Press::Decide(decision)
            );
            assert_eq!(
                classify_press(&id, user(OTHER), user(INVOKER), NONCE),
                Press::NotInvoker
            );
        }
    }

    #[test]
    fn buttons_of_another_prompt_or_unknown_ids_do_nothing() {
        let other_prompt = button_id(NONCE + 1, Decision::Confirm);
        assert_eq!(
            classify_press(&other_prompt, user(INVOKER), user(INVOKER), NONCE),
            Press::Unrelated
        );
        for id in [
            "",
            "confirm",
            "xiao.login.42",
            "xiao.login.42.confirm.",
            "xiao.login.42.CONFIRM",
        ] {
            assert_eq!(
                classify_press(id, user(INVOKER), user(INVOKER), NONCE),
                Press::Unrelated,
                "{id}"
            );
        }
    }

    #[test]
    fn the_prompt_has_exactly_confirm_and_cancel() {
        let row = serde_json::to_value(decision_buttons(NONCE)).unwrap();
        let ids: Vec<&str> = row["components"]
            .as_array()
            .unwrap()
            .iter()
            .map(|button| button["custom_id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["xiao.login.42.confirm", "xiao.login.42.cancel"]);
    }

    #[test]
    fn link_reply_wraps_the_link_and_names_host_and_code() {
        let message = link_message(LINK, "ABC234").unwrap();
        assert!(message.contains(&format!("<{LINK}>")));
        // The bare link appears only inside the angle brackets.
        assert_eq!(message.matches(LINK).count(), 1);
        assert!(message.contains("**login.example.org**"));
        assert!(message.contains("**ABC234**"));
    }

    #[test]
    fn malformed_links_are_not_posted() {
        for link in [
            "",
            "http://login.example.org/l#x",
            "https://",
            "https:///l#x",
            "https://login.example.org",
        ] {
            assert!(link_message(link, "ABC234").is_none(), "{link}");
        }
        assert_eq!(link_host(LINK), Some("login.example.org"));
    }

    #[test]
    fn prompt_shows_the_account_its_profile_and_any_replacement() {
        let plain = prompt_message(76_561_198_000_000_001, None);
        assert!(plain.starts_with("Logged in as SteamID64 76561198000000001"));
        assert!(plain.contains("<https://steamcommunity.com/profiles/76561198000000001>"));
        assert!(!plain.contains("replaces"));
        let replacing = prompt_message(76_561_198_000_000_001, Some(76_561_198_000_000_002));
        assert!(replacing.contains("replaces the current account, SteamID64 76561198000000002"));
    }

    #[test]
    fn outcomes_have_messages_and_failures_carry_only_codes() {
        let a = steam(76_561_198_000_000_001);
        let b = steam(76_561_198_000_000_002);
        let replaced = outcome_message(&LoginOutcome::Replaced { from: a, to: b });
        assert!(replaced.contains("76561198000000001") && replaced.contains("76561198000000002"));
        assert!(replaced.contains("RUSTPLUS_STEAM_ID"));
        for outcome in [
            LoginOutcome::Registered { steam_id: a },
            LoginOutcome::Reregistered { steam_id: a },
            LoginOutcome::Cancelled,
            LoginOutcome::Superseded,
            LoginOutcome::Expired,
            LoginOutcome::Failed(LoginFailure::Decrypt),
            LoginOutcome::Failed(LoginFailure::Store),
            LoginOutcome::Failed(LoginFailure::ConfirmTimeout),
            LoginOutcome::Failed(LoginFailure::Switch(SwitchError::RestoreFailed)),
            LoginOutcome::Failed(LoginFailure::Switch(SwitchError::Timeout)),
        ] {
            assert!(!outcome_message(&outcome).is_empty(), "{outcome:?}");
        }
        assert_eq!(
            outcome_message(&LoginOutcome::Failed(LoginFailure::Decrypt)),
            "The login failed (failed_decrypt)."
        );
    }

    #[test]
    fn steam_signout_failure_tells_the_owner_to_revoke_the_session() {
        let message = failure_message(LoginFailure::Browser(FailureCode::SteamSignoutFailed));
        assert!(message.contains("Revoke"));
    }

    #[test]
    fn start_errors_read_as_sentences() {
        assert_eq!(
            start_error_message(LoginStartError::Disabled),
            "Companion login is not enabled."
        );
        assert_eq!(
            start_error_message(LoginStartError::Busy),
            "Companion login is busy. Try again in a moment."
        );
    }

    #[test]
    fn login_command_is_owner_only_slash_only_with_two_subcommands() {
        let command = login();
        assert_eq!(command.name, LOGIN_COMMAND_NAME);
        assert!(command.owners_only);
        assert!(command.subcommand_required);
        assert!(command.prefix_action.is_none());
        let names: Vec<String> = command
            .subcommands
            .iter()
            .map(|sub| sub.name.to_string())
            .collect();
        assert_eq!(names, ["start", "cancel"]);
        for sub in &command.subcommands {
            assert!(sub.owners_only, "{}", sub.name);
            assert!(sub.ephemeral, "{}", sub.name);
            assert!(sub.slash_action.is_some(), "{}", sub.name);
            assert!(sub.prefix_action.is_none(), "{}", sub.name);
        }
    }
}
