//! Clarifying questions: the `ask_user` tool asks the person a chat turn
//! acts for, and the call waits for their answer.
//!
//! ```text
//! model calls ask_user → the board registers a pending question
//!   → the surface posts a card with buttons in the turn's conversation
//!   → the person clicks an option, or types an answer in a modal
//!   → the board hands the answer to the waiting call → tool result
//! ```
//!
//! The flow mirrors the permission broker: the question is registered
//! before the card exists, so a fast click cannot race it; the first valid
//! answer wins and every later one is refused; an unanswered question
//! expires after a timeout and is withdrawn when the turn stops. Pending
//! questions live in memory only, so after a restart their buttons answer
//! "expired" (the turn itself is reported by the restart notice).
//!
//! The tool is built before the server state exists (like the reminder
//! tools), so the chat surface attaches to the board later; until it does,
//! and outside chat turns, the tool fails closed.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use agentos_core::tool::{SideEffect, Tool, ToolContext, ToolError, ToolOutput};
use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

/// The tool's name as the model sees it.
pub const TOOL_NAME: &str = "ask_user";
/// Fewest and most answer buttons a question may offer.
pub const MIN_OPTIONS: usize = 2;
pub const MAX_OPTIONS: usize = 5;
/// Discord rejects a button label longer than this.
pub const OPTION_MAX_CHARS: usize = 80;
/// Longest question the card shows.
pub const QUESTION_MAX_CHARS: usize = 1000;
/// Longest typed answer the modal accepts.
pub const ANSWER_MAX_CHARS: usize = 1000;
/// The principal sibling bots talk to each other as; it never asks.
const PEER_PRINCIPAL: &str = "peer";
/// How many answered ids are remembered, so a late second click is told
/// "already answered" rather than "expired".
const REMEMBERED_ANSWERS: usize = 256;

/// One question as the surface shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Question {
    pub id: String,
    /// Installation (bot) whose turn asks; that bot posts the card.
    pub bot: String,
    /// Channel or thread the turn answers in.
    pub conversation: String,
    /// Chat user id of the person the turn acts for.
    pub requester: String,
    pub text: String,
    pub options: Vec<String>,
    pub allow_free_text: bool,
    pub timeout: Duration,
}

/// What the person answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    /// Index of the chosen option; `None` for a typed answer.
    pub option: Option<usize>,
    pub text: String,
    pub user_id: String,
    pub user_name: String,
}

/// Why an answer or a look-up was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// Someone already answered this question.
    AlreadyAnswered,
    /// Expired, withdrawn, unknown, or from before a restart.
    Expired,
}

/// How a question ended without an answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuestionEnd {
    Expired,
    Withdrawn,
}

/// Where a posted card lives, so it can be edited when it ends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostedCard {
    pub channel: String,
    pub message_id: String,
}

/// The chat surface that shows question cards (Discord).
#[async_trait]
pub trait QuestionSurface: Send + Sync {
    /// Posts the card with its answer buttons.
    async fn post(&self, question: &Question) -> Result<PostedCard, String>;
    /// Edits the card of a question that ended unanswered and removes its
    /// buttons. Best effort: a later click still gets "expired".
    async fn close(&self, question: &Question, card: &PostedCard, end: QuestionEnd);
}

/// Why `ask` returned without an answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AskError {
    /// No chat surface is attached.
    NoSurface,
    /// The card could not be posted.
    Post(String),
    /// Nobody answered in time.
    Expired(Duration),
    /// The turn stopped first.
    Withdrawn,
}

struct Pending {
    question: Question,
    reply: oneshot::Sender<Answer>,
}

/// Pending questions, single use. Lock order: `pending`, then `answered`.
#[derive(Default)]
pub struct QuestionBoard {
    pending: Mutex<HashMap<String, Pending>>,
    answered: Mutex<VecDeque<String>>,
    surface: OnceLock<(Arc<dyn QuestionSurface>, Duration)>,
}

impl QuestionBoard {
    pub fn new() -> Self {
        Self::default()
    }

    /// Attaches the chat surface and the answer timeout. Only the first
    /// attach counts; returns whether this one did.
    pub fn attach(&self, surface: Arc<dyn QuestionSurface>, timeout: Duration) -> bool {
        self.surface.set((surface, timeout)).is_ok()
    }

    /// The answer timeout, once a surface is attached.
    pub fn timeout(&self) -> Option<Duration> {
        self.surface.get().map(|(_, timeout)| *timeout)
    }

    /// The pending question, or why it can no longer be answered.
    pub fn peek(&self, id: &str) -> Result<Question, Refusal> {
        let pending = self.pending.lock().expect("pending questions");
        match pending.get(id) {
            Some(entry) => Ok(entry.question.clone()),
            None => Err(self.refusal(id)),
        }
    }

    /// Records the first answer and wakes the waiting call. Every later
    /// answer is refused.
    pub fn answer(&self, id: &str, answer: Answer) -> Result<Question, Refusal> {
        let mut pending = self.pending.lock().expect("pending questions");
        let Some(entry) = pending.remove(id) else {
            return Err(self.refusal(id));
        };
        if entry.reply.send(answer).is_err() {
            // The call stopped waiting as this answer arrived.
            return Err(Refusal::Expired);
        }
        // Remembered before the lock is released, so a concurrent second
        // click is told "already answered", never "expired".
        let mut answered = self.answered.lock().expect("answered questions");
        answered.push_back(id.to_owned());
        while answered.len() > REMEMBERED_ANSWERS {
            answered.pop_front();
        }
        Ok(entry.question)
    }

    /// How many questions wait for an answer.
    pub fn pending_count(&self) -> usize {
        self.pending.lock().expect("pending questions").len()
    }

    fn refusal(&self, id: &str) -> Refusal {
        if self
            .answered
            .lock()
            .expect("answered questions")
            .iter()
            .any(|answered| answered == id)
        {
            Refusal::AlreadyAnswered
        } else {
            Refusal::Expired
        }
    }

    /// Removes a pending question; false when it was already answered.
    fn withdraw(&self, id: &str) -> bool {
        self.pending
            .lock()
            .expect("pending questions")
            .remove(id)
            .is_some()
    }

    /// Posts the question and waits for its answer, its timeout, or
    /// `cancel`. Dropping the future withdraws the question too.
    pub async fn ask(
        self: &Arc<Self>,
        question: Question,
        cancel: &CancellationToken,
    ) -> Result<Answer, AskError> {
        let Some((surface, _)) = self.surface.get() else {
            return Err(AskError::NoSurface);
        };
        let surface = surface.clone();
        // Registered before the card exists, so a fast click finds it.
        let (reply, mut answer) = oneshot::channel();
        self.pending.lock().expect("pending questions").insert(
            question.id.clone(),
            Pending {
                question: question.clone(),
                reply,
            },
        );
        let mut guard = Outstanding {
            board: self.clone(),
            surface: surface.clone(),
            question: question.clone(),
            card: None,
            settled: false,
        };
        match surface.post(&question).await {
            Ok(card) => guard.card = Some(card),
            Err(error) => {
                guard.settled = true;
                self.withdraw(&question.id);
                return Err(AskError::Post(error));
            }
        }

        let end = tokio::select! {
            received = &mut answer => match received {
                Ok(received) => {
                    guard.settled = true;
                    return Ok(received);
                }
                Err(_) => QuestionEnd::Withdrawn,
            },
            _ = tokio::time::sleep(question.timeout) => QuestionEnd::Expired,
            _ = cancel.cancelled() => QuestionEnd::Withdrawn,
        };
        guard.settled = true;
        if !self.withdraw(&question.id) {
            // An answer claimed the question as the wait ended: it wins.
            return answer.try_recv().map_err(|_| AskError::Withdrawn);
        }
        if let Some(card) = guard.card.take() {
            spawn_close(surface, question.clone(), card, end);
        }
        Err(match end {
            QuestionEnd::Expired => AskError::Expired(question.timeout),
            QuestionEnd::Withdrawn => AskError::Withdrawn,
        })
    }
}

/// A question that has not ended yet. When the waiting call is dropped
/// (run cancelled, tool aborted) it withdraws the question and edits its
/// card, so the buttons never stay live for a call nobody waits on.
struct Outstanding {
    board: Arc<QuestionBoard>,
    surface: Arc<dyn QuestionSurface>,
    question: Question,
    card: Option<PostedCard>,
    settled: bool,
}

impl Drop for Outstanding {
    fn drop(&mut self) {
        if self.settled || !self.board.withdraw(&self.question.id) {
            return;
        }
        if let Some(card) = self.card.take() {
            spawn_close(
                self.surface.clone(),
                self.question.clone(),
                card,
                QuestionEnd::Withdrawn,
            );
        }
    }
}

/// Edits the card on its own task: the caller may be stopping.
fn spawn_close(
    surface: Arc<dyn QuestionSurface>,
    question: Question,
    card: PostedCard,
    end: QuestionEnd,
) {
    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        runtime.spawn(async move { surface.close(&question, &card, end).await });
    }
}

/// Validated tool input.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AskInput {
    question: String,
    options: Vec<String>,
    allow_free_text: bool,
}

fn parse_input(input: &Value) -> Result<AskInput, ToolError> {
    let question = input
        .get("question")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|question| !question.is_empty())
        .ok_or_else(|| ToolError::InvalidInput("`question` must not be empty".into()))?;
    if question.chars().count() > QUESTION_MAX_CHARS {
        return Err(ToolError::InvalidInput(format!(
            "`question` is limited to {QUESTION_MAX_CHARS} characters; keep it short"
        )));
    }
    let mut options = Vec::new();
    if let Some(raw) = input.get("options").filter(|raw| !raw.is_null()) {
        let raw = raw
            .as_array()
            .ok_or_else(|| ToolError::InvalidInput("`options` must be a list of labels".into()))?;
        for option in raw {
            let label = option
                .as_str()
                .map(str::trim)
                .filter(|label| !label.is_empty())
                .ok_or_else(|| {
                    ToolError::InvalidInput("every option must be a non-empty label".into())
                })?;
            if label.chars().count() > OPTION_MAX_CHARS {
                return Err(ToolError::InvalidInput(format!(
                    "option labels are limited to {OPTION_MAX_CHARS} characters"
                )));
            }
            if options.iter().any(|seen: &String| seen == label) {
                return Err(ToolError::InvalidInput(format!(
                    "option `{label}` is listed twice"
                )));
            }
            options.push(label.to_owned());
        }
        if !options.is_empty() && !(MIN_OPTIONS..=MAX_OPTIONS).contains(&options.len()) {
            return Err(ToolError::InvalidInput(format!(
                "give {MIN_OPTIONS} to {MAX_OPTIONS} options, or none for a free-text answer"
            )));
        }
    }
    let allow_free_text = match input.get("allow_free_text") {
        None | Some(Value::Null) => options.is_empty(),
        Some(value) => value.as_bool().ok_or_else(|| {
            ToolError::InvalidInput("`allow_free_text` must be true or false".into())
        })?,
    };
    if options.is_empty() && !allow_free_text {
        return Err(ToolError::InvalidInput(
            "a question without options must allow a free-text answer".into(),
        ));
    }
    Ok(AskInput {
        question: question.to_owned(),
        options,
        allow_free_text,
    })
}

/// `ask_user`: asks the person a chat turn acts for and returns the answer.
pub struct AskUserTool {
    board: Arc<QuestionBoard>,
    schema: Value,
}

impl AskUserTool {
    pub fn new(board: Arc<QuestionBoard>) -> Self {
        Self {
            board,
            schema: json!({
                "type": "object",
                "properties": {
                    "question": {
                        "type": "string",
                        "description": "One short question, written for the person to read."
                    },
                    "options": {
                        "type": "array",
                        "items": { "type": "string" },
                        "minItems": MIN_OPTIONS,
                        "maxItems": MAX_OPTIONS,
                        "description": "Optional: 2 to 5 short answer labels, one button each."
                    },
                    "allow_free_text": {
                        "type": "boolean",
                        "description": "Also accept a typed answer. Defaults to true without options, false with them."
                    }
                },
                "required": ["question"],
                "additionalProperties": false
            }),
        }
    }
}

#[async_trait]
impl Tool for AskUserTool {
    fn name(&self) -> &str {
        TOOL_NAME
    }

    fn description(&self) -> &str {
        "Asks the person you are talking to a question in this chat and waits for their \
         answer. Use it only when you need a decision or missing information and a wrong \
         guess would be costly; otherwise proceed on a reasonable assumption and say what \
         you assumed. Give a short `question` and, for a choice, 2 to 5 short `options`. \
         The result states the answer and who gave it. If nobody answers in time the call \
         fails: then do not ask again in this turn."
    }

    fn input_schema(&self) -> &Value {
        &self.schema
    }

    /// Asking has no side effect, so it never raises a permission card.
    fn side_effect(&self) -> SideEffect {
        SideEffect::ReadOnly
    }

    fn waits_for_person(&self) -> bool {
        true
    }

    /// It asks its question again.
    fn repeatable(&self) -> bool {
        true
    }

    fn validate_input(&self, input: &Value) -> Result<(), ToolError> {
        parse_input(input).map(|_| ())
    }

    /// The board enforces the answer timeout; the runtime's limit only
    /// backs it up.
    fn timeout(&self) -> Duration {
        self.board
            .timeout()
            .unwrap_or(Duration::from_secs(15 * 60))
            .saturating_add(Duration::from_secs(60))
    }

    async fn execute(&self, input: &Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let input = parse_input(input)?;
        let caller = ctx.caller.as_ref();
        let (Some(requester), Some(conversation)) = (
            caller.and_then(|caller| caller.user_id.clone()),
            caller.and_then(|caller| caller.conversation.clone()),
        ) else {
            return Err(ToolError::Execution(
                "ask_user only works in a chat conversation, and this run has no person to \
                 ask. Continue without asking and state your assumptions."
                    .into(),
            ));
        };
        let caller = caller.expect("checked above");
        if caller.principal_id == PEER_PRINCIPAL {
            return Err(ToolError::Execution(
                "ask_user is not available when another bot is talking to you.".into(),
            ));
        }
        let Some(timeout) = self.board.timeout() else {
            return Err(ToolError::Execution(
                "no chat surface is connected, so nobody can be asked. Continue without asking."
                    .into(),
            ));
        };
        let question = Question {
            id: uuid::Uuid::now_v7().to_string(),
            bot: caller.installation_id.clone(),
            conversation,
            requester,
            text: input.question.clone(),
            options: input.options.clone(),
            allow_free_text: input.allow_free_text,
            timeout,
        };
        match self.board.ask(question, &ctx.cancellation).await {
            Ok(answer) => Ok(answer_output(&answer)),
            Err(AskError::Expired(timeout)) => Err(ToolError::Execution(format!(
                "Nobody answered within {} minutes, so there is no answer. Do not ask again \
                 in this turn: continue with your best judgment and say what you assumed, or \
                 tell the person what you still need and end the turn.",
                timeout.as_secs().div_ceil(60)
            ))),
            Err(AskError::Withdrawn) => Err(ToolError::Cancelled),
            Err(AskError::NoSurface) => Err(ToolError::Execution(
                "no chat surface is connected, so nobody can be asked. Continue without asking."
                    .into(),
            )),
            Err(AskError::Post(error)) => Err(ToolError::Execution(format!(
                "the question could not be posted ({error}). Continue without asking."
            ))),
        }
    }
}

/// The tool result: which option or what text, and who answered.
fn answer_output(answer: &Answer) -> ToolOutput {
    let who = if answer.user_name.is_empty() {
        format!("user {}", answer.user_id)
    } else {
        format!("{} (user {})", answer.user_name, answer.user_id)
    };
    let content = match answer.option {
        Some(index) => format!("{who} chose option {}: \"{}\".", index + 1, answer.text),
        None => format!("{who} answered: {}", answer.text),
    };
    ToolOutput {
        content,
        metadata: Some(json!({
            "option": answer.option,
            "answer": answer.text,
            "user_id": answer.user_id,
        })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentos_core::tool::ToolCaller;

    /// Records posts and closes; `fail` makes posting fail.
    #[derive(Default)]
    struct FakeSurface {
        posted: Mutex<Vec<Question>>,
        closed: Mutex<Vec<(String, QuestionEnd)>>,
        fail: bool,
    }

    #[async_trait]
    impl QuestionSurface for FakeSurface {
        async fn post(&self, question: &Question) -> Result<PostedCard, String> {
            if self.fail {
                return Err("discord said no".into());
            }
            self.posted.lock().unwrap().push(question.clone());
            Ok(PostedCard {
                channel: question.conversation.clone(),
                message_id: format!("card-{}", question.id),
            })
        }
        async fn close(&self, question: &Question, _card: &PostedCard, end: QuestionEnd) {
            self.closed.lock().unwrap().push((question.id.clone(), end));
        }
    }

    fn board_with(surface: Arc<FakeSurface>, timeout: Duration) -> Arc<QuestionBoard> {
        let board = Arc::new(QuestionBoard::new());
        assert!(board.attach(surface, timeout));
        board
    }

    fn question(id: &str, timeout: Duration) -> Question {
        Question {
            id: id.into(),
            bot: "app-1".into(),
            conversation: "chan-1".into(),
            requester: "42".into(),
            text: "Which colour?".into(),
            options: vec!["Red".into(), "Blue".into()],
            allow_free_text: false,
            timeout,
        }
    }

    fn answer(option: Option<usize>, text: &str, user: &str) -> Answer {
        Answer {
            option,
            text: text.into(),
            user_id: user.into(),
            user_name: "pat".into(),
        }
    }

    /// Waits until the board holds `count` pending questions.
    async fn until_pending(board: &QuestionBoard, count: usize) {
        for _ in 0..200 {
            if board.pending_count() == count {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("never reached {count} pending questions");
    }

    async fn until_closed(surface: &FakeSurface, count: usize) -> Vec<(String, QuestionEnd)> {
        for _ in 0..200 {
            let closed = surface.closed.lock().unwrap().clone();
            if closed.len() >= count {
                return closed;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("never closed {count} cards");
    }

    #[tokio::test]
    async fn the_first_answer_wins_and_a_second_is_told_it_was_answered() {
        let surface = Arc::new(FakeSurface::default());
        let board = board_with(surface.clone(), Duration::from_secs(60));
        let waiting = {
            let board = board.clone();
            tokio::spawn(async move {
                board
                    .ask(
                        question("q1", Duration::from_secs(60)),
                        &CancellationToken::new(),
                    )
                    .await
            })
        };
        until_pending(&board, 1).await;
        assert_eq!(board.peek("q1").unwrap().requester, "42");

        let first = board.answer("q1", answer(Some(1), "Blue", "42"));
        assert_eq!(first.unwrap().id, "q1");
        assert_eq!(
            board.answer("q1", answer(Some(0), "Red", "42")),
            Err(Refusal::AlreadyAnswered)
        );
        assert_eq!(board.peek("q1"), Err(Refusal::AlreadyAnswered));
        assert_eq!(
            waiting.await.unwrap(),
            Ok(answer(Some(1), "Blue", "42")),
            "the waiting call gets the first answer"
        );
        assert!(
            surface.closed.lock().unwrap().is_empty(),
            "an answered card is updated by the click, not closed"
        );
    }

    #[tokio::test]
    async fn an_unanswered_question_expires_and_its_card_says_so() {
        let surface = Arc::new(FakeSurface::default());
        let board = board_with(surface.clone(), Duration::from_millis(50));
        let result = board
            .ask(
                question("q2", Duration::from_millis(50)),
                &CancellationToken::new(),
            )
            .await;
        assert_eq!(result, Err(AskError::Expired(Duration::from_millis(50))));
        assert_eq!(board.pending_count(), 0);
        assert_eq!(
            until_closed(&surface, 1).await,
            vec![("q2".to_owned(), QuestionEnd::Expired)]
        );
        assert_eq!(
            board.answer("q2", answer(Some(0), "Red", "42")),
            Err(Refusal::Expired),
            "a late click is told it expired"
        );
    }

    #[tokio::test]
    async fn a_cancelled_turn_withdraws_its_question() {
        let surface = Arc::new(FakeSurface::default());
        let board = board_with(surface.clone(), Duration::from_secs(60));
        let cancel = CancellationToken::new();
        let waiting = {
            let (board, cancel) = (board.clone(), cancel.clone());
            tokio::spawn(async move {
                board
                    .ask(question("q3", Duration::from_secs(60)), &cancel)
                    .await
            })
        };
        until_pending(&board, 1).await;
        cancel.cancel();
        assert_eq!(waiting.await.unwrap(), Err(AskError::Withdrawn));
        assert_eq!(
            until_closed(&surface, 1).await,
            vec![("q3".to_owned(), QuestionEnd::Withdrawn)]
        );
        assert_eq!(board.peek("q3"), Err(Refusal::Expired));
    }

    #[tokio::test]
    async fn dropping_the_waiting_call_withdraws_the_question_too() {
        let surface = Arc::new(FakeSurface::default());
        let board = board_with(surface.clone(), Duration::from_secs(60));
        let waiting = {
            let board = board.clone();
            tokio::spawn(async move {
                board
                    .ask(
                        question("q4", Duration::from_secs(60)),
                        &CancellationToken::new(),
                    )
                    .await
            })
        };
        until_pending(&board, 1).await;
        waiting.abort();
        assert_eq!(
            until_closed(&surface, 1).await,
            vec![("q4".to_owned(), QuestionEnd::Withdrawn)]
        );
        assert_eq!(board.pending_count(), 0);
    }

    #[tokio::test]
    async fn a_card_that_cannot_be_posted_leaves_nothing_pending() {
        let surface = Arc::new(FakeSurface {
            fail: true,
            ..Default::default()
        });
        let board = board_with(surface, Duration::from_secs(60));
        let result = board
            .ask(
                question("q5", Duration::from_secs(60)),
                &CancellationToken::new(),
            )
            .await;
        assert!(matches!(result, Err(AskError::Post(_))), "{result:?}");
        assert_eq!(board.pending_count(), 0);
    }

    #[test]
    fn unknown_questions_and_questions_from_before_a_restart_are_expired() {
        let board = QuestionBoard::new();
        assert_eq!(board.peek("never-asked"), Err(Refusal::Expired));
        assert_eq!(
            board.answer("never-asked", answer(None, "hi", "42")),
            Err(Refusal::Expired)
        );
    }

    #[test]
    fn input_is_validated_before_anything_is_asked() {
        let ok = parse_input(&json!({ "question": " Ship it? " })).unwrap();
        assert_eq!(ok.question, "Ship it?");
        assert!(ok.allow_free_text, "free text by default without options");
        let choice =
            parse_input(&json!({ "question": "Colour?", "options": ["Red", "Blue"] })).unwrap();
        assert!(!choice.allow_free_text, "options alone are the answers");
        let both = parse_input(
            &json!({ "question": "Colour?", "options": ["Red", "Blue"], "allow_free_text": true }),
        )
        .unwrap();
        assert!(both.allow_free_text);

        for bad in [
            json!({}),
            json!({ "question": "  " }),
            json!({ "question": "x", "options": ["only one"] }),
            json!({ "question": "x", "options": ["a", "b", "c", "d", "e", "f"] }),
            json!({ "question": "x", "options": ["a", "a"] }),
            json!({ "question": "x", "options": ["a", ""] }),
            json!({ "question": "x", "options": ["a", "b".repeat(81)] }),
            json!({ "question": "x", "allow_free_text": false }),
            json!({ "question": "y".repeat(1001) }),
        ] {
            assert!(parse_input(&bad).is_err(), "accepted {bad}");
        }
    }

    fn context(caller: Option<ToolCaller>) -> ToolContext {
        ToolContext {
            workspace: std::env::temp_dir(),
            cancellation: CancellationToken::new(),
            approval: None,
            caller,
            owner: false,
        }
    }

    fn caller(principal: &str) -> ToolCaller {
        ToolCaller {
            installation_id: "app-1".into(),
            principal_id: principal.into(),
            guild_id: Some("g".into()),
            user_id: Some("42".into()),
            conversation: Some("chan-1".into()),
        }
    }

    #[tokio::test]
    async fn the_tool_fails_closed_outside_chat_and_for_bots() {
        let surface = Arc::new(FakeSurface::default());
        let tool = AskUserTool::new(board_with(surface.clone(), Duration::from_secs(60)));
        let input = json!({ "question": "Ship it?" });
        assert_eq!(tool.side_effect(), SideEffect::ReadOnly);

        let outside = tool.execute(&input, &context(None)).await;
        assert!(
            matches!(&outside, Err(ToolError::Execution(text)) if text.contains("chat conversation")),
            "{outside:?}"
        );
        let peer = tool.execute(&input, &context(Some(caller("peer")))).await;
        assert!(
            matches!(&peer, Err(ToolError::Execution(text)) if text.contains("another bot")),
            "{peer:?}"
        );
        let detached = AskUserTool::new(Arc::new(QuestionBoard::new()))
            .execute(&input, &context(Some(caller("member"))))
            .await;
        assert!(matches!(detached, Err(ToolError::Execution(_))));
        assert!(
            surface.posted.lock().unwrap().is_empty(),
            "nothing was posted"
        );
    }

    #[tokio::test]
    async fn the_tool_returns_the_answer_and_who_gave_it() {
        let surface = Arc::new(FakeSurface::default());
        let board = board_with(surface.clone(), Duration::from_secs(60));
        let tool = AskUserTool::new(board.clone());
        let running = tokio::spawn(async move {
            tool.execute(
                &json!({ "question": "Colour?", "options": ["Red", "Blue"] }),
                &context(Some(caller("member"))),
            )
            .await
        });
        until_pending(&board, 1).await;
        let posted = surface.posted.lock().unwrap()[0].clone();
        assert_eq!(posted.requester, "42");
        assert_eq!(posted.bot, "app-1");
        assert_eq!(posted.conversation, "chan-1");
        board
            .answer(&posted.id, answer(Some(1), "Blue", "42"))
            .unwrap();
        let output = running.await.unwrap().unwrap();
        assert_eq!(output.content, "pat (user 42) chose option 2: \"Blue\".");
    }

    #[tokio::test]
    async fn an_expired_question_tells_the_model_nobody_answered() {
        let surface = Arc::new(FakeSurface::default());
        let tool = AskUserTool::new(board_with(surface, Duration::from_millis(30)));
        let result = tool
            .execute(
                &json!({ "question": "Ship it?" }),
                &context(Some(caller("member"))),
            )
            .await;
        assert!(
            matches!(&result, Err(ToolError::Execution(text)) if text.contains("Nobody answered")),
            "{result:?}"
        );
    }
}
