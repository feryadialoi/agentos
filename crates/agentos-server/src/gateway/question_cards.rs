//! Discord side of `ask_user` (see `crate::questions`): the question card,
//! its answer buttons, the free-text modal, and the card edits when a
//! question ends. Who may answer mirrors the permission cards: the person
//! whose turn asks, or an operator, and only from that conversation.
//!
//! Custom ids: `gw:qa:<question>.<option index>` per option button,
//! `gw:qtext:<question>` opens the modal, whose submit is
//! `gw:qmodal:<question>`. The question id is the single-use handle; the
//! board refuses every answer after the first.

use super::*;

use crate::questions::{
    ANSWER_MAX_CHARS, Answer, PostedCard, Question, QuestionEnd, QuestionSurface, Refusal,
};

/// Text input id inside the answer modal.
const ANSWER_INPUT: &str = "answer";

/// Posts and closes question cards through the bot whose turn asks.
pub struct DiscordQuestionCards {
    pub bots: Arc<BotRouter>,
}

#[async_trait::async_trait]
impl QuestionSurface for DiscordQuestionCards {
    async fn post(&self, question: &Question) -> Result<PostedCard, String> {
        let app = self.bots.app(&question.bot);
        let created = app
            .api
            .create_message(&question.conversation, &question_card(app, question))
            .await
            .map_err(|error| error.to_string())?;
        let message_id = created
            .get("id")
            .and_then(Value::as_str)
            .ok_or("discord returned no message id")?;
        Ok(PostedCard {
            channel: question.conversation.clone(),
            message_id: message_id.to_owned(),
        })
    }

    async fn close(&self, question: &Question, card: &PostedCard, end: QuestionEnd) {
        let app = self.bots.app(&question.bot);
        let (title, body) = match end {
            QuestionEnd::Expired => ("question.expired.title", "question.expired.body"),
            QuestionEnd::Withdrawn => ("question.withdrawn.title", "question.withdrawn.body"),
        };
        let mut payload = renderer(app).rest_message(&card_message(
            app,
            &question.conversation,
            &app.catalog.text(title),
            &app.catalog.render(body, &[("question", &question.text)]),
        ));
        payload["components"] = json!([]);
        if let Err(error) = app
            .api
            .edit_message(&card.channel, &card.message_id, &payload)
            .await
        {
            tracing::warn!(%error, question = %question.id, "closing a question card failed");
        }
    }
}

fn renderer(app: &GatewayApp) -> discord::DiscordRenderer {
    discord::DiscordRenderer::from_snapshot(app.identity.snapshot())
}

fn card_message(
    app: &GatewayApp,
    conversation: &str,
    title: &str,
    body: &str,
) -> gw::domain::OutboundMessage {
    gw::domain::OutboundMessage {
        conversation: gw::domain::ConversationAddress {
            provider: MessageProvider::Discord,
            installation_id: app.settings.application_id.clone().unwrap_or_default(),
            scope_id: None,
            channel_id: conversation.to_owned(),
            thread_id: None,
        },
        kind: gw::domain::MessageKind::Notice,
        severity: Severity::Attention,
        title: Some(title.to_owned()),
        body: body.to_owned(),
        fields: Vec::new(),
        actions: Vec::new(),
        link: None,
        replaces: None,
        reply_to: None,
    }
}

/// The card: the question, one button per option on the first row, and
/// the "Answer" button on its own row when typed answers are allowed (a
/// row holds at most five buttons). It mentions the person asked.
fn question_card(app: &GatewayApp, question: &Question) -> Value {
    let minutes = question.timeout.as_secs().div_ceil(60);
    let body = app.catalog.render(
        "question.card.body",
        &[("question", &question.text), ("minutes", &minutes)],
    );
    let mut payload = renderer(app).rest_message(&card_message(
        app,
        &question.conversation,
        &app.catalog.text("question.card.title"),
        &body,
    ));
    let mut rows = Vec::new();
    if !question.options.is_empty() {
        rows.push(json!({
            "type": 1,
            "components": question
                .options
                .iter()
                .enumerate()
                .map(|(index, label)| json!({
                    "type": 2,
                    "style": 1,
                    "label": label,
                    "custom_id": format!("gw:qa:{}.{index}", question.id),
                }))
                .collect::<Vec<_>>(),
        }));
    }
    if question.allow_free_text {
        rows.push(json!({
            "type": 1,
            "components": [{
                "type": 2,
                "style": 2,
                "label": app.catalog.text("question.button.answer"),
                "custom_id": format!("gw:qtext:{}", question.id),
            }],
        }));
    }
    payload["components"] = json!(rows);
    let mention = format!("<@{}>", question.requester);
    payload["content"] = json!(match payload.get("content").and_then(Value::as_str) {
        Some(text) => format!("{mention}\n{text}"),
        None => mention,
    });
    payload["allowed_mentions"] = json!({ "users": [question.requester] });
    payload
}

/// The ephemeral answer for a refused click or submit.
fn refusal_reply(catalog: &gw::Catalog, refusal: Refusal) -> Value {
    sticky_response(&catalog.text(match refusal {
        Refusal::AlreadyAnswered => "question.refused.answered",
        Refusal::Expired => "click.refused.expired",
    }))
}

/// The clicker must be bound, be the person asked or an operator, and
/// click from the conversation the question was asked in.
async fn refuse_clicker(
    app: &GatewayApp,
    interaction: &discord::DiscordInteraction,
    question: &Question,
) -> Option<Value> {
    let Some(principal) = bound_principal(app, &interaction.user_id).await else {
        return Some(sticky_response(&app.catalog.text("click.refused.unbound")));
    };
    if !may_decide_permission(Some(&question.requester), &interaction.user_id, &principal) {
        return Some(sticky_response(
            &app.catalog.text("question.refused.not_requester"),
        ));
    }
    if question.conversation != interaction.channel_id
        && interaction.thread_id.as_deref() != Some(question.conversation.as_str())
    {
        return Some(sticky_response(&app.catalog.text("click.refused.unbound")));
    }
    None
}

/// Records `answer` and turns the card into the answered card (type 7).
fn record_answer(
    app: &GatewayApp,
    board: &crate::questions::QuestionBoard,
    id: &str,
    answer: Answer,
) -> Value {
    match board.answer(id, answer.clone()) {
        Ok(question) => {
            tracing::info!(question = %id, user = %answer.user_id, option = ?answer.option, "question answered via gateway");
            decision_card(
                app,
                &renderer(app),
                &app.catalog.text("question.answered.title"),
                &app.catalog.render(
                    "question.answered.body",
                    &[
                        ("question", &question.text),
                        ("user", &answer.user_name),
                        ("answer", &answer.text),
                    ],
                ),
                Vec::new(),
            )
        }
        Err(refusal) => refusal_reply(&app.catalog, refusal),
    }
}

fn answerer_name(interaction: &discord::DiscordInteraction) -> String {
    if interaction.username.is_empty() {
        interaction.user_id.clone()
    } else {
        interaction.username.clone()
    }
}

/// An option button (`qa`) answers at once; the "Answer" button (`qtext`)
/// opens the modal. Checks run before anything is consumed, so a refused
/// click leaves the card live for the person asked.
pub(super) async fn click_reply(
    app: &GatewayApp,
    state: &Arc<ServerState>,
    interaction: &discord::DiscordInteraction,
    kind: &str,
    token: &str,
) -> Value {
    let Some(board) = state.questions.as_ref() else {
        return refusal_reply(&app.catalog, Refusal::Expired);
    };
    let (id, option) = if kind == "qa" {
        match token
            .rsplit_once('.')
            .and_then(|(id, index)| Some((id, index.parse::<usize>().ok()?)))
        {
            Some((id, index)) => (id, Some(index)),
            None => return sticky_response(&app.catalog.text("click.refused.unreadable")),
        }
    } else {
        (token, None)
    };
    let question = match board.peek(id) {
        Ok(question) => question,
        Err(refusal) => return refusal_reply(&app.catalog, refusal),
    };
    if let Some(refused) = refuse_clicker(app, interaction, &question).await {
        return refused;
    }
    let Some(index) = option else {
        return answer_modal(&app.catalog, id);
    };
    let Some(label) = question.options.get(index) else {
        return sticky_response(&app.catalog.text("click.refused.unreadable"));
    };
    record_answer(
        app,
        board,
        id,
        Answer {
            option: Some(index),
            text: label.clone(),
            user_id: interaction.user_id.clone(),
            user_name: answerer_name(interaction),
        },
    )
}

/// MODAL response (type 9) with one required text input.
fn answer_modal(catalog: &gw::Catalog, id: &str) -> Value {
    json!({
        "type": 9,
        "data": {
            "custom_id": format!("gw:qmodal:{id}"),
            "title": catalog.text("question.modal.title"),
            "components": [{
                "type": 1,
                "components": [{
                    "type": 4,
                    "custom_id": ANSWER_INPUT,
                    "label": catalog.text("question.modal.label"),
                    "style": 2,
                    "required": true,
                    "max_length": ANSWER_MAX_CHARS,
                }],
            }],
        },
    })
}

/// The modal submit: the same checks as a click, then the typed answer.
pub(super) async fn modal_reply(
    app: &GatewayApp,
    state: &Arc<ServerState>,
    interaction: &discord::DiscordInteraction,
    id: &str,
    fields: &[(String, String)],
) -> Value {
    let Some(board) = state.questions.as_ref() else {
        return refusal_reply(&app.catalog, Refusal::Expired);
    };
    let question = match board.peek(id) {
        Ok(question) => question,
        Err(refusal) => return refusal_reply(&app.catalog, refusal),
    };
    if let Some(refused) = refuse_clicker(app, interaction, &question).await {
        return refused;
    }
    let text: String = fields
        .iter()
        .find(|(field, _)| field == ANSWER_INPUT)
        .map(|(_, value)| value.trim())
        .unwrap_or_default()
        .chars()
        .take(ANSWER_MAX_CHARS)
        .collect();
    if text.is_empty() {
        return sticky_response(&app.catalog.text("question.refused.empty"));
    }
    record_answer(
        app,
        board,
        id,
        Answer {
            option: None,
            text,
            user_id: interaction.user_id.clone(),
            user_name: answerer_name(interaction),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_answer_modal_requires_text_and_names_its_question() {
        let modal = answer_modal(&gw::Catalog::english(), "q-1");
        assert_eq!(modal["type"], 9);
        assert_eq!(modal["data"]["custom_id"], "gw:qmodal:q-1");
        let input = &modal["data"]["components"][0]["components"][0];
        assert_eq!(input["custom_id"], ANSWER_INPUT);
        assert_eq!(input["required"], true);
    }
}
