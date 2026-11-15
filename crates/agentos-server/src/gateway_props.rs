//! Property tests for private gateway helpers: chat chunking and the
//! bot hop counter. A child module of `gateway`, declared with one
//! `#[cfg(test)]` line at the end of `gateway.rs`, so it reaches the
//! private functions without changing their visibility.

use std::sync::atomic::{AtomicU64, Ordering};

use proptest::prelude::*;

use super::{bot_hops, chat_chunks};

/// `chat_chunks`' limit, in chars.
const LIMIT: usize = 1900;

/// Text built from pieces that exercise every boundary `chat_cut` looks
/// for (paragraph and line breaks, sentence ends, spaces, code fences),
/// multi-byte characters, separator-less walls and arbitrary characters.
fn chat_text() -> impl Strategy<Value = String> {
    let piece = prop_oneof![
        4 => "[a-z]{1,8}",
        3 => Just(" ".to_owned()),
        2 => Just("\n".to_owned()),
        1 => Just("\n\n".to_owned()),
        1 => prop::sample::select(vec![". ", "! ", "? ", ".\n"]).prop_map(str::to_owned),
        1 => Just("```".to_owned()),
        1 => prop::sample::select(vec!["é", "🙂", "語", "\u{200d}"]).prop_map(str::to_owned),
        1 => any::<char>().prop_map(String::from),
        1 => (1usize..700).prop_map(|n| "w".repeat(n)),
    ];
    prop::collection::vec(piece, 0..1500).prop_map(|pieces| pieces.concat())
}

fn fence_parity_even(text: &str) -> bool {
    text.matches("```").count() % 2 == 0
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 64,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    /// `chat_chunks` (Discord answers): concatenating the chunks gives the
    /// input back exactly (it drops nothing, not even whitespace); every
    /// chunk is non-empty and at most 1900 chars; and every cut lies
    /// outside an open code fence, unless that chunk or an earlier one is
    /// a hard cut (exactly 1900 chars: the documented last resort when the
    /// first 1900 chars hold no usable boundary outside a fence).
    #[test]
    fn chat_chunks_are_lossless_bounded_and_fence_safe(text in chat_text()) {
        let chunks = chat_chunks(&text);
        prop_assert_eq!(chunks.concat(), text.clone());
        prop_assert_eq!(chunks.is_empty(), text.is_empty());
        let mut prefix = String::new();
        let mut hard_cut_seen = false;
        for (index, chunk) in chunks.iter().enumerate() {
            let chars = chunk.chars().count();
            prop_assert!(chars > 0, "chunk {} is empty", index);
            prop_assert!(chars <= LIMIT, "chunk {} has {} chars", index, chars);
            prefix.push_str(chunk);
            hard_cut_seen |= chars == LIMIT;
            if index + 1 < chunks.len() && !hard_cut_seen {
                prop_assert!(
                    fence_parity_even(&prefix),
                    "cut after chunk {} is inside an open code fence",
                    index
                );
            }
        }
    }
}

/// A channel name no other test uses: the hop counter is process global.
fn fresh_channel() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!("props-hops-{}", NEXT.fetch_add(1, Ordering::Relaxed))
}

/// One Discord message as the hop counter sees it.
#[derive(Debug, Clone)]
struct Message {
    channel: usize,
    author_is_bot: bool,
    names_a_bot: bool,
    /// How many bots of the process receive it (each calls `bot_hops`).
    bots: usize,
}

fn message() -> impl Strategy<Value = Message> {
    (
        0usize..2,
        prop::bool::weighted(0.75),
        any::<bool>(),
        1usize..4,
    )
        .prop_map(|(channel, author_is_bot, names_a_bot, bots)| Message {
            channel,
            author_is_bot,
            names_a_bot,
            bots,
        })
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 64,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    /// `bot_hops` with every bot receiving a message before the next
    /// message arrives: a person's message resets the channel to 0; a bot
    /// message that mentions a bot adds one hop however many bots of the
    /// process see it; other bot messages add nothing; channels never
    /// affect each other.
    #[test]
    fn bot_hops_count_each_bot_message_once_per_channel(
        messages in prop::collection::vec(message(), 1..40)
    ) {
        let channels = [fresh_channel(), fresh_channel()];
        let mut counted: [std::collections::HashSet<String>; 2] = Default::default();
        for (index, message) in messages.iter().enumerate() {
            let id = format!("m{index}");
            let channel = &channels[message.channel];
            if !message.author_is_bot {
                counted[message.channel].clear();
            } else if message.names_a_bot {
                counted[message.channel].insert(id.clone());
            }
            for _ in 0..message.bots {
                let hops = bot_hops(channel, &id, message.author_is_bot, message.names_a_bot);
                // Bot-authored messages that mention a bot, each id once,
                // since the last message from a person in this channel.
                let expected = if message.author_is_bot {
                    counted[message.channel].len() as u32
                } else {
                    0
                };
                prop_assert_eq!(hops, expected, "message {} in channel {}", index, message.channel);
            }
        }
    }
}

/// Minimal counterexample for the interleaved case below: two bot
/// messages that mention a bot, each received by two bots of the process,
/// with the second message reaching bot A before the first reaches bot B.
/// Two hops happened, but the counter reports three, because it remembers
/// only the last id it counted.
#[test]
#[ignore = "known defect: bot_hops counts a message again when deliveries interleave"]
fn bot_hops_interleaved_deliveries_counterexample() {
    let channel = fresh_channel();
    assert_eq!(bot_hops(&channel, "m1", true, true), 1); // bot A sees m1
    assert_eq!(bot_hops(&channel, "m2", true, true), 2); // bot A sees m2
    assert_eq!(
        bot_hops(&channel, "m1", true, true), // bot B sees m1 late
        2,
        "m1 was already counted"
    );
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 64,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    /// `bot_hops` when the bots of the process receive bot messages in an
    /// interleaved order (each bot reads its own gateway connection, and
    /// handlers run concurrently): the documented contract, "a message id
    /// is counted once", still means the count is the number of distinct
    /// bot-mentioning bot messages seen so far.
    #[test]
    #[ignore = "known defect: bot_hops counts a message again when deliveries interleave"]
    fn bot_hops_count_each_message_once_when_deliveries_interleave(
        order in prop::collection::vec((0usize..4, 0usize..3), 1..24)
    ) {
        // `order` is a sequence of (message, bot) deliveries; message k
        // reaches a given bot at most once.
        let channel = fresh_channel();
        let mut delivered = std::collections::HashSet::new();
        let mut counted = std::collections::HashSet::new();
        for (message, bot) in order {
            if !delivered.insert((message, bot)) {
                continue;
            }
            let id = format!("m{message}");
            counted.insert(id.clone());
            prop_assert_eq!(bot_hops(&channel, &id, true, true), counted.len() as u32);
        }
    }
}
