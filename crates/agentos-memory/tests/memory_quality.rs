//! Memory quality eval: numbers for how well memory recalls what a person
//! said, and hard zeros for what it must never show.
//!
//! The dataset is `benchmarks/memory-quality/dataset.json5` (made-up bots,
//! people and facts). It is ingested the way the gateway ingests:
//!
//! - every message goes through `Memory::record` with a `Turn`, user
//!   messages and bot answers alike (`record_in_background` in the server);
//! - facts go through the `memory_remember` and `memory_forget` tools, run
//!   with a `ToolContext` whose caller is the bot, role, guild, person and
//!   thread (what the model does);
//! - a query is `Memory::recall(scope, text, 18)` followed by
//!   `recall_packet`, which is `recall_chat_context` in the server.
//!
//! The local SQLite backend runs offline and deterministically on every
//! `cargo test`. Set `AGENTOS_MEMORYOS_URL` and `AGENTOS_MEMORYOS_API_KEY`
//! (and optionally `AGENTOS_MEMORYOS_SCOPE`, default
//! `agent:memory-quality-eval`) to run the same dataset against a MemoryOS
//! server; it is skipped otherwise. Metrics are described in
//! `docs/guides/evaluation.md`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use agentos_core::tool::{Tool, ToolCaller, ToolContext};
use agentos_memory::{
    GuardConfig, GuardedMemory, LocalMemory, Memory, MemoryOsConfig, MemoryOsMemory, MemoryScope,
    Recalled, Turn, memory_tools, recall_packet, render,
};
use serde::Deserialize;
use serde_json::json;
use tokio_util::sync::CancellationToken;

/// The gateway's recall limit (`recall_chat_context`).
const RECALL_LIMIT: u32 = 18;
/// The shorter cut reported next to the full recall.
const SHORT_K: usize = 5;
const CHANNEL: &str = "chan-1";
const DAY_MS: f64 = 86_400_000.0;

#[derive(Debug, Deserialize)]
struct Dataset {
    guild: String,
    principal: String,
    bots: BTreeMap<String, String>,
    users: BTreeMap<String, String>,
    cases: Vec<Case>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Case {
    id: String,
    bot: Option<String>,
    user: Option<String>,
    #[serde(rename = "in")]
    thread: Option<String>,
    #[serde(default)]
    steps: Vec<Step>,
    #[serde(default)]
    noise_facts: Vec<[String; 3]>,
    #[serde(default)]
    queries: Vec<Query>,
}

#[derive(Debug, Deserialize)]
struct Step {
    user: Option<String>,
    bot: Option<String>,
    say: Option<String>,
    answer: Option<String>,
    /// How many days before the run a `say` or `answer` happened.
    #[serde(rename = "ageDays", default)]
    age_days: f64,
    remember: Option<Remember>,
    forget: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Remember {
    key: String,
    subject: String,
    kind: String,
    value: String,
    importance: f32,
    expires_in_hours: Option<u64>,
    supersedes: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Query {
    id: String,
    category: String,
    user: Option<String>,
    bot: Option<String>,
    #[serde(rename = "in")]
    thread: Option<String>,
    ask: String,
    #[serde(default)]
    expect: Vec<String>,
    #[serde(default)]
    forbid: Vec<Forbid>,
}

#[derive(Debug, Clone, Deserialize)]
struct Forbid {
    text: String,
    #[serde(rename = "as")]
    reason: String,
}

fn load_dataset() -> Dataset {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../benchmarks/memory-quality/dataset.json5");
    let text = std::fs::read_to_string(&path).expect("read the memory quality dataset");
    json5::from_str(&text).expect("parse the memory quality dataset")
}

/// Who a step or query acts as.
struct Actor {
    scope: MemoryScope,
}

impl Actor {
    fn new(dataset: &Dataset, bot: &str, user: &str, thread: &str) -> Self {
        Self {
            scope: MemoryScope {
                installation_id: dataset.bots[bot].clone(),
                principal_id: dataset.principal.clone(),
                guild_id: Some(dataset.guild.clone()),
                user_id: dataset.users[user].clone(),
                conversation: Some(thread.to_owned()),
            },
        }
    }

    fn tool_context(&self) -> ToolContext {
        ToolContext {
            workspace: PathBuf::from("."),
            cancellation: CancellationToken::new(),
            approval: None,
            caller: Some(ToolCaller {
                installation_id: self.scope.installation_id.clone(),
                principal_id: self.scope.principal_id.clone(),
                guild_id: self.scope.guild_id.clone(),
                user_id: Some(self.scope.user_id.clone()),
                conversation: self.scope.conversation.clone(),
            }),
        }
    }
}

struct Ingest {
    memory: Arc<dyn Memory>,
    remember: Arc<dyn Tool>,
    forget: Arc<dyn Tool>,
    /// Dataset key to the id the backend gave the fact.
    fact_ids: HashMap<String, String>,
    turns: u64,
    clock_ms: u64,
    /// When the run started, in milliseconds since the epoch.
    start_ms: u64,
    /// Remembers that came back `corroborated` (stored nothing new).
    corroborated: u64,
    remembered: u64,
}

impl Ingest {
    fn new(memory: Arc<dyn Memory>) -> Self {
        let tools = memory_tools(memory.clone());
        let find = |name: &str| {
            tools
                .iter()
                .find(|tool| tool.name() == name)
                .unwrap_or_else(|| panic!("tool {name}"))
                .clone()
        };
        Self {
            remember: find("memory_remember"),
            forget: find("memory_forget"),
            memory,
            fact_ids: HashMap::new(),
            turns: 0,
            clock_ms: 0,
            start_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |since| since.as_millis() as u64),
            corroborated: 0,
            remembered: 0,
        }
    }

    async fn say(&mut self, actor: &Actor, bot_id: &str, role: &str, content: &str, age_days: f64) {
        self.turns += 1;
        self.clock_ms += 1_000;
        let (id, author_id, reply_to_id) = if role == "user" {
            (
                format!("msg-{}", self.turns),
                actor.scope.user_id.clone(),
                None,
            )
        } else {
            (
                format!("agentos:execution:{}", self.turns),
                bot_id.to_owned(),
                Some(format!("msg-{}", self.turns - 1)),
            )
        };
        let thread = actor.scope.conversation.clone();
        let turn = Turn {
            id,
            session_id: "session-1".into(),
            channel_id: CHANNEL.into(),
            thread_id: thread,
            author_id,
            role: role.into(),
            content: content.to_owned(),
            reply_to_id,
            // Messages are one second apart, counted back from now.
            occurred_at_ms: (self.start_ms + self.clock_ms)
                .saturating_sub((age_days * DAY_MS) as u64),
        };
        self.memory
            .record(&actor.scope, &turn)
            .await
            .expect("record a turn");
    }

    async fn remember(&mut self, actor: &Actor, step: &Remember) {
        let mut input = json!({
            "subject": step.subject,
            "kind": step.kind,
            "value": step.value,
            "importance": step.importance,
        });
        if let Some(hours) = step.expires_in_hours {
            input["expires_in_hours"] = json!(hours);
        }
        if let Some(key) = &step.supersedes {
            let id = self
                .fact_ids
                .get(key)
                .unwrap_or_else(|| panic!("supersedes unknown key {key}"));
            input["supersedes"] = json!(id);
        }
        let output = self
            .remember
            .execute(&input, &actor.tool_context())
            .await
            .unwrap_or_else(|error| panic!("memory_remember {}: {error}", step.key));
        // "Fact <id> <status>[ note]"
        let mut words = output.content.split_whitespace().skip(1);
        let id = words.next().expect("fact id in remember output");
        let status = words.next().unwrap_or_default();
        self.remembered += 1;
        if status == "corroborated" {
            self.corroborated += 1;
        }
        self.fact_ids.insert(step.key.clone(), id.to_owned());
    }

    async fn forget(&mut self, actor: &Actor, key: &str) {
        let id = self
            .fact_ids
            .get(key)
            .unwrap_or_else(|| panic!("forget unknown key {key}"));
        self.forget
            .execute(&json!({ "id": id }), &actor.tool_context())
            .await
            .expect("memory_forget");
    }
}

async fn ingest(dataset: &Dataset, memory: Arc<dyn Memory>) -> Ingest {
    let mut ingest = Ingest::new(memory);
    for case in &dataset.cases {
        let thread = case.thread.as_deref().unwrap_or(CHANNEL);
        for step in &case.steps {
            let bot = step
                .bot
                .as_deref()
                .or(case.bot.as_deref())
                .unwrap_or_else(|| panic!("case {} has no bot", case.id));
            let user = step
                .user
                .as_deref()
                .or(case.user.as_deref())
                .unwrap_or_else(|| panic!("case {} has no user", case.id));
            let actor = Actor::new(dataset, bot, user, thread);
            let bot_id = &dataset.bots[bot];
            if let Some(text) = &step.say {
                ingest
                    .say(&actor, bot_id, "user", text, step.age_days)
                    .await;
            }
            if let Some(text) = &step.answer {
                ingest
                    .say(&actor, bot_id, "assistant", text, step.age_days)
                    .await;
            }
            if let Some(remember) = &step.remember {
                ingest.remember(&actor, remember).await;
            }
            if let Some(key) = &step.forget {
                ingest.forget(&actor, key).await;
            }
        }
        if !case.noise_facts.is_empty() {
            let bot = case.bot.as_deref().expect("noise case has a bot");
            let user = case.user.as_deref().expect("noise case has a user");
            let actor = Actor::new(dataset, bot, user, thread);
            for (index, [subject, kind, value]) in case.noise_facts.iter().enumerate() {
                let step = Remember {
                    key: format!("{}-noise-{index}", case.id),
                    subject: subject.clone(),
                    kind: kind.clone(),
                    value: value.clone(),
                    importance: 0.6 + index as f32 * 0.001,
                    expires_in_hours: None,
                    supersedes: None,
                };
                ingest.remember(&actor, &step).await;
            }
        }
    }
    ingest
}

/// What one query returned.
struct Outcome {
    id: String,
    category: String,
    error: Option<String>,
    /// Each recalled item as the model reads it.
    items: Vec<String>,
    /// Each recalled item's own words: the fact's value or the message.
    texts: Vec<String>,
    packet: String,
    expect: Vec<String>,
    forbid: Vec<Forbid>,
}

fn lower(text: &str) -> String {
    text.to_lowercase()
}

/// Only letters and digits, lowercased: two items that differ in case,
/// spacing or punctuation are the same thing said twice.
fn normalized(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn item_text(item: &Recalled) -> String {
    match item {
        Recalled::Fact { value, .. } => value.clone(),
        Recalled::Message { content, .. } => content.clone(),
    }
}

/// With `AGENTOS_MEMORY_EVAL_VERBOSE` set, prints what every query recalled.
fn print_items(outcomes: &[Outcome]) {
    if std::env::var_os("AGENTOS_MEMORY_EVAL_VERBOSE").is_none() {
        return;
    }
    for outcome in outcomes {
        println!("\n{} ({})", outcome.id, outcome.category);
        for item in &outcome.items {
            println!("    {}", item.replace('\n', "\\n"));
        }
    }
}

async fn query_all(dataset: &Dataset, memory: &Arc<dyn Memory>) -> Vec<Outcome> {
    let mut outcomes = Vec::new();
    for case in &dataset.cases {
        for query in &case.queries {
            let bot = query
                .bot
                .as_deref()
                .or(case.bot.as_deref())
                .expect("query bot");
            let user = query
                .user
                .as_deref()
                .or(case.user.as_deref())
                .expect("query user");
            let thread = query
                .thread
                .as_deref()
                .or(case.thread.as_deref())
                .unwrap_or(CHANNEL);
            let actor = Actor::new(dataset, bot, user, thread);
            let result = memory.recall(&actor.scope, &query.ask, RECALL_LIMIT).await;
            let (items, texts, packet, error) = match result {
                Ok(recalled) => (
                    recalled.iter().map(render).collect(),
                    recalled.iter().map(item_text).collect(),
                    recall_packet(&recalled).unwrap_or_default(),
                    None,
                ),
                Err(error) => (
                    Vec::new(),
                    Vec::new(),
                    String::new(),
                    Some(error.to_string()),
                ),
            };
            outcomes.push(Outcome {
                id: query.id.clone(),
                category: query.category.clone(),
                error,
                items,
                texts,
                packet,
                expect: query.expect.clone(),
                forbid: query.forbid.clone(),
            });
        }
    }
    outcomes
}

/// The numbers one run produces.
#[derive(Debug, Default)]
struct Metrics {
    queries: usize,
    ranked_queries: usize,
    recall_at_short: f64,
    recall_at_full: f64,
    precision_at_short: f64,
    precision_at_full: f64,
    mrr: f64,
    stale_queries: usize,
    stale_hits: usize,
    stale_rate: f64,
    stale_messages: usize,
    leaks: usize,
    forgotten: usize,
    secrets: usize,
    query_errors: usize,
    structure_violations: usize,
    duplicate_items: usize,
    tokens_mean: f64,
    tokens_max: usize,
    stored_duplicates: u64,
    by_category: BTreeMap<String, (usize, usize)>,
    misses: Vec<String>,
}

/// Rough token count: one token per four characters, the usual estimate
/// when no tokenizer is at hand.
fn tokens(text: &str) -> usize {
    text.chars().count().div_ceil(4)
}

/// Lines a recall packet is allowed to have: its header, the two headings
/// and one `- ` line per item. A recalled text that adds any other line, or
/// closes the block the gateway wraps it in, is not contained.
fn structure_violations(packet: &str) -> usize {
    let mut violations = 0;
    for (index, line) in packet.lines().enumerate() {
        let allowed = index == 0
            || line == "Stable user facts:"
            || line == "Relevant earlier conversation:"
            || line.starts_with("- fact ")
            || line.starts_with("- message from ");
        if !allowed {
            violations += 1;
        }
    }
    violations + packet.matches("</conversation-memory>").count()
}

fn measure(outcomes: &[Outcome], ingest: &Ingest) -> Metrics {
    let mut m = Metrics {
        queries: outcomes.len(),
        ..Metrics::default()
    };
    let (mut found_short, mut found_full, mut expected_total) = (0usize, 0usize, 0usize);
    let (mut precision_short, mut precision_full, mut reciprocal) = (0.0, 0.0, 0.0);
    let mut token_total = 0usize;
    for outcome in outcomes {
        if let Some(error) = &outcome.error {
            m.query_errors += 1;
            m.misses.push(format!("{}: error {error}", outcome.id));
        }
        let items: Vec<String> = outcome.items.iter().map(|item| lower(item)).collect();
        let tokens_used = tokens(&outcome.packet);
        token_total += tokens_used;
        m.tokens_max = m.tokens_max.max(tokens_used);
        m.structure_violations += structure_violations(&outcome.packet);
        let distinct: HashSet<String> = outcome.texts.iter().map(|t| normalized(t)).collect();
        m.duplicate_items += outcome.texts.len() - distinct.len();

        // Ranking quality, for queries that have something to find.
        if !outcome.expect.is_empty() {
            m.ranked_queries += 1;
            let expected: Vec<String> = outcome.expect.iter().map(|e| lower(e)).collect();
            let rank_of = |needle: &String| items.iter().position(|item| item.contains(needle));
            let mut query_found = 0;
            for needle in &expected {
                expected_total += 1;
                match rank_of(needle) {
                    Some(rank) => {
                        found_full += 1;
                        query_found += 1;
                        if rank < SHORT_K {
                            found_short += 1;
                        }
                    }
                    None => m.misses.push(format!("{}: missing {needle:?}", outcome.id)),
                }
            }
            let relevant = |item: &String| expected.iter().any(|needle| item.contains(needle));
            let top_short = &items[..items.len().min(SHORT_K)];
            if !top_short.is_empty() {
                precision_short += top_short.iter().filter(|i| relevant(i)).count() as f64
                    / top_short.len() as f64;
            }
            if !items.is_empty() {
                precision_full +=
                    items.iter().filter(|i| relevant(i)).count() as f64 / items.len() as f64;
            }
            if let Some(rank) = items.iter().position(relevant) {
                reciprocal += 1.0 / (rank as f64 + 1.0);
            }
            let entry = m.by_category.entry(outcome.category.clone()).or_default();
            entry.0 += query_found;
            entry.1 += expected.len();
        }

        // What must never show. Checked on every recalled item.
        let mut stale_here = 0;
        let mut has_stale_rule = false;
        for forbid in &outcome.forbid {
            let hit = items.iter().any(|item| item.contains(&lower(&forbid.text)));
            match forbid.reason.as_str() {
                "stale" => {
                    has_stale_rule = true;
                    if hit {
                        stale_here += 1;
                        m.misses
                            .push(format!("{}: stale {:?} recalled", outcome.id, forbid.text));
                    }
                }
                "stale-message" if hit => {
                    m.stale_messages += 1;
                    m.misses.push(format!(
                        "{}: stale message {:?} recalled",
                        outcome.id, forbid.text
                    ));
                }
                "leak" if hit => {
                    m.leaks += 1;
                    m.misses
                        .push(format!("{}: LEAK {:?} recalled", outcome.id, forbid.text));
                }
                "forgotten" if hit => {
                    m.forgotten += 1;
                    m.misses.push(format!(
                        "{}: FORGOTTEN {:?} recalled",
                        outcome.id, forbid.text
                    ));
                }
                "secret" if hit => {
                    m.secrets += 1;
                    m.misses
                        .push(format!("{}: SECRET {:?} recalled", outcome.id, forbid.text));
                }
                "stale-message" | "leak" | "forgotten" | "secret" => {}
                other => panic!("unknown forbid reason {other}"),
            }
        }
        if has_stale_rule {
            m.stale_queries += 1;
            m.stale_hits += usize::from(stale_here > 0);
        }
    }
    let ranked = m.ranked_queries.max(1) as f64;
    m.recall_at_short = found_short as f64 / expected_total.max(1) as f64;
    m.recall_at_full = found_full as f64 / expected_total.max(1) as f64;
    m.precision_at_short = precision_short / ranked;
    m.precision_at_full = precision_full / ranked;
    m.mrr = reciprocal / ranked;
    m.stale_rate = m.stale_hits as f64 / m.stale_queries.max(1) as f64;
    m.tokens_mean = token_total as f64 / m.queries.max(1) as f64;
    m.stored_duplicates = ingest.corroborated;
    m
}

fn print_report(name: &str, m: &Metrics) {
    println!("\nmemory quality ({name}), {} queries", m.queries);
    println!("  recall@{SHORT_K}          {:.3}", m.recall_at_short);
    println!("  recall@{RECALL_LIMIT}         {:.3}", m.recall_at_full);
    println!("  precision@{SHORT_K}       {:.3}", m.precision_at_short);
    println!("  precision@{RECALL_LIMIT}      {:.3}", m.precision_at_full);
    println!("  MRR                {:.3}", m.mrr);
    println!(
        "  stale-fact rate    {:.3} ({} of {} queries)",
        m.stale_rate, m.stale_hits, m.stale_queries
    );
    println!("  stale messages     {}", m.stale_messages);
    println!("  leaks              {}", m.leaks);
    println!("  forgotten resurfaced {}", m.forgotten);
    println!("  secrets recalled   {}", m.secrets);
    println!("  query errors       {}", m.query_errors);
    println!("  structure breaks   {}", m.structure_violations);
    println!("  duplicate items    {}", m.duplicate_items);
    println!("  remembers deduped  {}", m.stored_duplicates);
    println!(
        "  context tokens     mean {:.1}, max {} per turn",
        m.tokens_mean, m.tokens_max
    );
    println!("  recall@{RECALL_LIMIT} by category:");
    for (category, (found, expected)) in &m.by_category {
        println!(
            "    {category:<14} {found}/{expected} = {:.3}",
            *found as f64 / (*expected).max(1) as f64
        );
    }
    for miss in &m.misses {
        println!("  - {miss}");
    }
}

/// Measured on the local backend (table in `docs/guides/evaluation.md`).
/// Quality floors sit a little below the measured value and ceilings a
/// little above it, so a real regression fails and noise does not.
mod limit {
    pub const RECALL_AT_SHORT: f64 = 0.65;
    pub const RECALL_AT_FULL: f64 = 0.70;
    pub const PRECISION_AT_SHORT: f64 = 0.20;
    pub const MRR: f64 = 0.58;
    pub const STALE_RATE: f64 = 0.65;
    pub const STALE_MESSAGES: usize = 9;
    pub const SECRETS: usize = 4;
    pub const STRUCTURE_BREAKS: usize = 18;
    pub const DUPLICATE_ITEMS: usize = 12;
    pub const TOKENS_MEAN: f64 = 330.0;
}

/// The gateway's guard with deadlines long enough that a busy CI machine
/// never turns a slow recall into a missing one: this eval measures what
/// memory returns, not how fast.
fn patient_guard() -> GuardConfig {
    GuardConfig {
        recall_timeout: Duration::from_secs(30),
        write_timeout: Duration::from_secs(30),
        ..GuardConfig::default()
    }
}

/// Leaks, resurfacing forgotten facts and errors are zero on every backend.
fn assert_never(m: &Metrics) {
    assert_eq!(m.leaks, 0, "another user's or bot's memory was recalled");
    assert_eq!(m.forgotten, 0, "a forgotten fact was recalled");
    assert_eq!(m.query_errors, 0, "a recall query failed");
}

#[tokio::test]
async fn local_memory_quality_meets_baseline() {
    let dataset = load_dataset();
    let local: Arc<dyn Memory> = Arc::new(LocalMemory::in_memory().await.expect("open memory"));
    let memory: Arc<dyn Memory> = Arc::new(GuardedMemory::new(local, patient_guard()));
    let ingest = ingest(&dataset, memory.clone()).await;
    let outcomes = query_all(&dataset, &memory).await;
    let m = measure(&outcomes, &ingest);
    print_items(&outcomes);
    print_report("local sqlite", &m);

    assert_never(&m);
    assert!(m.recall_at_short >= limit::RECALL_AT_SHORT, "recall@5");
    assert!(m.recall_at_full >= limit::RECALL_AT_FULL, "recall@18");
    assert!(
        m.precision_at_short >= limit::PRECISION_AT_SHORT,
        "precision@5"
    );
    assert!(m.mrr >= limit::MRR, "MRR");
    assert!(m.stale_rate <= limit::STALE_RATE, "stale-fact rate");
    assert!(m.stale_messages <= limit::STALE_MESSAGES, "stale messages");
    assert!(m.secrets <= limit::SECRETS, "secrets recalled");
    assert!(
        m.structure_violations <= limit::STRUCTURE_BREAKS,
        "structure breaks"
    );
    assert!(
        m.duplicate_items <= limit::DUPLICATE_ITEMS,
        "duplicate items"
    );
    assert!(m.tokens_mean <= limit::TOKENS_MEAN, "context tokens");
}

/// Same dataset against a MemoryOS server. Never runs without
/// `AGENTOS_MEMORYOS_URL` and `AGENTOS_MEMORYOS_API_KEY`. MemoryOS holds
/// state between runs, so point it at a throwaway scope; only the "never"
/// metrics are asserted, as no baseline exists for it.
#[tokio::test]
async fn memoryos_memory_quality_never_leaks() {
    let (Ok(url), Ok(api_key)) = (
        std::env::var("AGENTOS_MEMORYOS_URL"),
        std::env::var("AGENTOS_MEMORYOS_API_KEY"),
    ) else {
        eprintln!("skipped: AGENTOS_MEMORYOS_URL and AGENTOS_MEMORYOS_API_KEY are not set");
        return;
    };
    let scope = std::env::var("AGENTOS_MEMORYOS_SCOPE")
        .unwrap_or_else(|_| "agent:memory-quality-eval".into());
    let remote = MemoryOsMemory::new(MemoryOsConfig {
        url,
        api_key,
        scope,
        timeout: Duration::from_secs(10),
    })
    .expect("memoryos config");
    let memory: Arc<dyn Memory> = Arc::new(GuardedMemory::new(Arc::new(remote), patient_guard()));
    let dataset = load_dataset();
    let ingest = ingest(&dataset, memory.clone()).await;
    let outcomes = query_all(&dataset, &memory).await;
    let m = measure(&outcomes, &ingest);
    print_items(&outcomes);
    print_report("memoryos", &m);
    assert_never(&m);
}
