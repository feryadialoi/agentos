//! `/auto on|off|log|report`: the owner's switch and view of auto mode.

use super::*;
use agentos::auto_mode::Mode;

/// Discord shows at most 2000 characters in one message.
const MAX_REPLY: usize = 1900;
/// Decisions `/auto log` shows.
const LATEST: u32 = 20;

/// Whole lines of `text` that fit in one message.
fn fitting(text: &str) -> String {
    let mut out = String::new();
    let mut length = 0;
    for line in text.lines() {
        length += line.chars().count() + 1;
        if length > MAX_REPLY {
            out.push('…');
            break;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// Answers `/auto <what>` of the author of `payload`, in its conversation.
pub(super) async fn auto_reply(
    app: &GatewayApp,
    state: &ServerState,
    payload: &Value,
    what: Option<&str>,
) -> String {
    let user = payload
        .pointer("/author/id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let installation = app.settings.application_id.clone();
    let principal = app
        .core
        .authorizer
        .resolve_principal(&ExternalPrincipal {
            provider: MessageProvider::Discord,
            installation_id: installation.unwrap_or_else(|| "-".into()),
            external_user_id: user.to_owned(),
        })
        .await;
    let is_owner = matches!(
        principal,
        Ok(gw::authorize::AuthorizationDecision::Allowed(principal))
            if principal == UNRESTRICTED_PRINCIPAL
    );
    if !is_owner {
        return app.catalog.text("auto.owner_only");
    }
    let answer =
        match what {
            Some("log") => state
                .auto_log
                .latest(LATEST)
                .await
                .map(|latest| crate::auto_log::log_text(&latest)),
            Some("report") => state
                .auto_log
                .all()
                .await
                .map(|all| crate::auto_log::Report::of(&all, crate::persist::now_ms()).text()),
            Some(switch @ ("on" | "off")) => {
                // The trial run must not be skipped from chat.
                if state.auto_mode != Mode::Auto {
                    return app
                        .catalog
                        .render("auto.not_enabled", &[("mode", &state.auto_mode.as_str())]);
                }
                let key = chat_session_key(app, payload).await;
                match surface_sessions(state, &key).await {
                    Err(error) => Err(error),
                    Ok(sessions) => match current_session(&key, &sessions) {
                        None => Ok(app.catalog.text("auto.no_conversation")),
                        Some(session) => state
                            .auto_log
                            .set_off(&session, switch == "off")
                            .await
                            .map(|()| match switch {
                                "off" => app.catalog.text("auto.off"),
                                _ => app.catalog.text("auto.on"),
                            }),
                    },
                }
            }
            _ => Ok(app
                .catalog
                .render("auto.usage", &[("mode", &state.auto_mode.as_str())])),
        };
    match answer {
        Ok(text) => fitting(&text),
        Err(error) => app
            .catalog
            .render("chat.internal_error", &[("error", &error)]),
    }
}

/// The conversation this surface is in: the one it switched to, or the newest.
fn current_session(key: &str, sessions: &[agentos::session::SessionSummary]) -> Option<String> {
    let bound = chat_sessions()
        .lock()
        .expect("chat sessions")
        .get(key)
        .copied();
    bound
        .or_else(|| sessions.first().map(|session| session.id))
        .map(|session| session.to_string())
}

/// `/auto …` as a slash command, answered only to the person who typed it.
pub(super) async fn slash_auto_reply(
    app: &GatewayApp,
    state: &ServerState,
    interaction: &discord::DiscordInteraction,
    command: &str,
) -> Value {
    let (parent, _) = resolve_surface(app, &interaction.channel_id).await;
    let guild = interaction.guild_id.as_deref();
    if !chat_channel_allowed(app, guild, &parent, &interaction.channel_id) {
        return sticky_response(&app.catalog.text("skill.channel_disabled"));
    }
    let mut payload = json!({
        "channel_id": interaction.channel_id,
        "author": { "id": interaction.user_id },
    });
    if let Some(guild) = guild {
        payload["guild_id"] = json!(guild);
    }
    let what = command.split_whitespace().nth(1);
    sticky_response(&auto_reply(app, state, &payload, what).await)
}
