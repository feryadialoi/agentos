//! Quiet hours and digest mode for gateway notifications (ADR 0038,
//! "Quiet hours").
//!
//! While a configured daily window is open, informational attention
//! notices (workflow completions, gate failures) are stored as `held`
//! outbox rows instead of being sent. When the window closes, the outbox
//! worker folds them into one digest message per channel. Everything a
//! person must act on, or is waiting for, still goes immediately: see
//! [`routing`].
//!
//! The window is a fixed UTC offset (no DST, no time zone database).

use agentos_gateway::Catalog;
use agentos_gateway::domain::{
    ConversationAddress, MessageField, MessageKind, OutboundMessage, Severity,
};

const MINUTE_MS: i64 = 60_000;
const DAY_MS: i64 = 24 * 60 * MINUTE_MS;

/// Discord embed limits the digest stays inside: 25 fields, 256-char
/// field names, 1024-char field values, 6000 chars per embed in total
/// (the budget leaves room for the title, description and footer).
pub const DIGEST_MAX_FIELDS: usize = 25;
const DIGEST_LABEL_CHARS: usize = 200;
const DIGEST_VALUE_CHARS: usize = 300;
const DIGEST_CHAR_BUDGET: usize = 5_000;

/// Source of "now" for the window decision; tests inject a fixed clock.
pub trait Clock: Send + Sync {
    fn now_ms(&self) -> u64;
}

/// Wall clock.
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> u64 {
        crate::persist::now_ms()
    }
}

/// A daily quiet window: local `[start, end)` on a fixed UTC offset.
/// `start > end` wraps midnight.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuietHours {
    start_minute: u16,
    end_minute: u16,
    offset_minutes: i32,
}

impl QuietHours {
    /// Minutes since local midnight for `start` and `end`, and the
    /// offset of local time east of UTC in minutes.
    pub fn new(start_minute: u16, end_minute: u16, offset_minutes: i32) -> Self {
        Self {
            start_minute,
            end_minute,
            offset_minutes,
        }
    }

    /// Milliseconds since local midnight at `utc_ms`.
    fn local_time_of_day(&self, utc_ms: u64) -> i64 {
        (utc_ms as i64 + i64::from(self.offset_minutes) * MINUTE_MS).rem_euclid(DAY_MS)
    }

    /// Whether the window is open at `utc_ms` (start inclusive, end
    /// exclusive).
    pub fn contains(&self, utc_ms: u64) -> bool {
        let now = self.local_time_of_day(utc_ms);
        let start = i64::from(self.start_minute) * MINUTE_MS;
        let end = i64::from(self.end_minute) * MINUTE_MS;
        if start < end {
            (start..end).contains(&now)
        } else {
            now >= start || now < end
        }
    }

    /// When the open window around `utc_ms` closes (UTC ms), or `None`
    /// when the window is not open.
    pub fn ends_at(&self, utc_ms: u64) -> Option<u64> {
        if !self.contains(utc_ms) {
            return None;
        }
        let now = self.local_time_of_day(utc_ms);
        let end = i64::from(self.end_minute) * MINUTE_MS;
        Some(utc_ms + (end - now).rem_euclid(DAY_MS) as u64)
    }

    /// `(start "HH:MM", end "HH:MM", offset "+HH:MM")`, as configured.
    pub fn parts(&self) -> (String, String, String) {
        (
            clock_text(self.start_minute),
            clock_text(self.end_minute),
            offset_text(self.offset_minutes),
        )
    }

    /// `HH:MM to HH:MM UTC+HH:MM`, for the digest body.
    pub fn describe(&self) -> String {
        format!(
            "{} to {} UTC{}",
            clock_text(self.start_minute),
            clock_text(self.end_minute),
            offset_text(self.offset_minutes)
        )
    }
}

/// `YYYY-MM-DD HH:MM` at `offset_minutes` east of UTC.
fn local_stamp(offset_minutes: i32, utc_ms: u64) -> String {
    let local = utc_ms as i64 + i64::from(offset_minutes) * MINUTE_MS;
    let (year, month, day) = civil_from_days(local.div_euclid(DAY_MS));
    let minute = (local.rem_euclid(DAY_MS) / MINUTE_MS) as u16;
    format!("{year:04}-{month:02}-{day:02} {}", clock_text(minute))
}

fn clock_text(minute: u16) -> String {
    format!("{:02}:{:02}", minute / 60, minute % 60)
}

fn offset_text(minutes: i32) -> String {
    let sign = if minutes < 0 { '-' } else { '+' };
    let magnitude = minutes.unsigned_abs();
    format!("{sign}{:02}:{:02}", magnitude / 60, magnitude % 60)
}

/// Days since 1970-01-01 to a proleptic Gregorian `(year, month, day)`
/// (Howard Hinnant's `civil_from_days`).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

/// What quiet hours do with one queued message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Routing {
    /// Sent now, quiet hours or not.
    Immediate,
    /// Held while the window is open and sent in the next digest.
    Hold,
}

/// The single quiet-hours classification. `kind` is the outbox source.
///
/// - `permission` cards and `mcp_auth` notices answer something a user
///   just did, and chat chunks are answers: always immediate.
/// - `attention` approval requests need a decision and workflow
///   failures need a person: immediate.
/// - Every other `attention` notice (workflow completions, gate
///   failures, other informational notices) is held.
/// - Anything else (digests themselves, unknown kinds) is immediate.
pub fn routing(kind: &str, message: &OutboundMessage) -> Routing {
    if kind != "attention" {
        return Routing::Immediate;
    }
    if matches!(message.kind, MessageKind::ApprovalNotice)
        || matches!(message.severity, Severity::Failure)
    {
        Routing::Immediate
    } else {
        Routing::Hold
    }
}

/// One held row as the digest builder sees it. `message` is `None` when
/// the stored payload could not be read.
pub struct HeldItem {
    pub id: i64,
    pub created_ms: u64,
    pub message: Option<OutboundMessage>,
}

fn clip(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let mut clipped: String = text.chars().take(max_chars.saturating_sub(3)).collect();
    clipped.push_str("...");
    clipped
}

/// The digest line for one held item: label = the notice title (kind
/// and workflow id), value = local time and the outcome line.
fn digest_field(catalog: &Catalog, offset_minutes: i32, item: &HeldItem) -> MessageField {
    let stamp = local_stamp(offset_minutes, item.created_ms);
    match &item.message {
        Some(message) => {
            let untitled = catalog.text("digest.item.untitled");
            let label = message
                .title
                .as_deref()
                .filter(|title| !title.trim().is_empty())
                .unwrap_or(&untitled);
            let no_detail = catalog.text("digest.item.no_detail");
            let outcome = message
                .body
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .unwrap_or(&no_detail);
            MessageField {
                label: clip(label, DIGEST_LABEL_CHARS),
                value: clip(
                    &catalog.render("digest.item", &[("time", &stamp), ("outcome", &outcome)]),
                    DIGEST_VALUE_CHARS,
                ),
            }
        }
        None => MessageField {
            label: catalog.render("digest.item.unreadable.label", &[("id", &item.id)]),
            value: catalog.render("digest.item.unreadable", &[("time", &stamp)]),
        },
    }
}

/// Builds the digest messages for one channel: one message when the
/// items fit Discord's limits, more otherwise. Each digest comes with
/// the ids of the held rows it carries. No items = no digest. `quiet`
/// is `None` when rows held under an earlier configuration are
/// released after quiet hours were turned off (times are then UTC).
pub fn build_digests(
    catalog: &Catalog,
    quiet: Option<&QuietHours>,
    conversation: &ConversationAddress,
    items: &[HeldItem],
) -> Vec<(OutboundMessage, Vec<i64>)> {
    let offset = quiet.map_or(0, |quiet| quiet.offset_minutes);
    let window = quiet.map(|quiet| {
        let (start, end, offset) = quiet.parts();
        catalog.render(
            "digest.window",
            &[("start", &start), ("end", &end), ("offset", &offset)],
        )
    });
    let mut pages: Vec<(Vec<MessageField>, Vec<i64>)> = Vec::new();
    let mut used = 0usize;
    for item in items {
        let field = digest_field(catalog, offset, item);
        let size = field.label.chars().count() + field.value.chars().count();
        let full = pages.last().is_none_or(|(fields, _)| {
            fields.len() >= DIGEST_MAX_FIELDS || used + size > DIGEST_CHAR_BUDGET
        });
        if full {
            pages.push((Vec::new(), Vec::new()));
            used = 0;
        }
        let (fields, ids) = pages.last_mut().expect("a page was just ensured");
        fields.push(field);
        ids.push(item.id);
        used += size;
    }
    let total_pages = pages.len();
    pages
        .into_iter()
        .enumerate()
        .map(|(index, (fields, ids))| {
            let title = if total_pages > 1 {
                catalog.render(
                    "digest.title.paged",
                    &[("page", &(index + 1)), ("pages", &total_pages)],
                )
            } else {
                catalog.text("digest.title")
            };
            let body_id = match (items.len() == 1, window.is_some()) {
                (true, false) => "digest.body.one",
                (true, true) => "digest.body.one.window",
                (false, false) => "digest.body.other",
                (false, true) => "digest.body.other.window",
            };
            let body = catalog.render(
                body_id,
                &[
                    ("count", &items.len()),
                    ("window", &window.as_deref().unwrap_or_default()),
                ],
            );
            let message = OutboundMessage {
                conversation: conversation.clone(),
                kind: MessageKind::Notice,
                severity: Severity::Information,
                title: Some(title),
                body,
                fields,
                actions: Vec::new(),
                link: None,
                replaces: None,
                reply_to: None,
            };
            (message, ids)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentos_gateway::domain::{MessageAction, MessageProvider};

    /// 2026-11-08 00:00:00 UTC.
    const MIDNIGHT_UTC: u64 = 1_794_096_000_000;
    const HOUR: u64 = 3_600_000;
    const MINUTE: u64 = 60_000;

    fn conversation() -> ConversationAddress {
        ConversationAddress {
            provider: MessageProvider::Discord,
            installation_id: "app".into(),
            scope_id: None,
            channel_id: "chan-notify".into(),
            thread_id: None,
        }
    }

    fn message(kind: MessageKind, severity: Severity, title: &str, body: &str) -> OutboundMessage {
        OutboundMessage {
            conversation: conversation(),
            kind,
            severity,
            title: Some(title.into()),
            body: body.into(),
            fields: Vec::new(),
            actions: Vec::<MessageAction>::new(),
            link: None,
            replaces: None,
            reply_to: None,
        }
    }

    #[test]
    fn the_fixed_epoch_is_midnight() {
        assert_eq!(
            civil_from_days((MIDNIGHT_UTC / 86_400_000) as i64),
            (2026, 11, 8)
        );
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(-1), (1969, 12, 31));
    }

    #[test]
    fn routing_table() {
        use MessageKind::*;
        use Severity::*;
        let cases = [
            // (outbox kind, message kind, severity, expected, what)
            (
                "attention",
                ApprovalNotice,
                Attention,
                Routing::Immediate,
                "approval request",
            ),
            (
                "attention",
                Notice,
                Failure,
                Routing::Immediate,
                "workflow failed",
            ),
            (
                "attention",
                Notice,
                Information,
                Routing::Hold,
                "workflow completed",
            ),
            ("attention", Notice, Attention, Routing::Hold, "gate failed"),
            (
                "attention",
                Status,
                Information,
                Routing::Hold,
                "other informational notice",
            ),
            (
                "permission",
                ApprovalNotice,
                Attention,
                Routing::Immediate,
                "permission card",
            ),
            (
                "permission",
                Notice,
                Information,
                Routing::Immediate,
                "permission outcome",
            ),
            (
                "mcp_auth",
                Notice,
                Information,
                Routing::Immediate,
                "mcp sign-in notice",
            ),
            (
                "chat_chunk",
                Notice,
                Information,
                Routing::Immediate,
                "chat answer chunk",
            ),
            (
                "digest",
                Notice,
                Information,
                Routing::Immediate,
                "the digest itself",
            ),
            (
                "future_kind",
                Notice,
                Information,
                Routing::Immediate,
                "unknown kinds",
            ),
        ];
        for (kind, message_kind, severity, expected, what) in cases {
            let message = message(message_kind, severity, "t", "b");
            assert_eq!(routing(kind, &message), expected, "{what}");
        }
    }

    #[test]
    fn window_wraps_midnight_with_an_offset() {
        // 22:00 to 07:00 at UTC+07:00 is 15:00 to 00:00 UTC.
        let quiet = QuietHours::new(22 * 60, 7 * 60, 7 * 60);
        let at = |hour: u64, minute: u64| MIDNIGHT_UTC + hour * HOUR + minute * MINUTE;
        let cases = [
            (at(14, 59), false, "21:59 local"),
            (at(15, 0), true, "22:00 local: start is inclusive"),
            (at(18, 0), true, "01:00 local, after midnight"),
            (at(23, 59), true, "06:59 local"),
            (at(24, 0), false, "07:00 local: end is exclusive"),
            (at(5, 0), false, "12:00 local"),
        ];
        for (utc, expected, what) in cases {
            assert_eq!(quiet.contains(utc), expected, "{what}");
        }
        assert_eq!(quiet.ends_at(at(15, 0)), Some(at(24, 0)), "from the start");
        assert_eq!(
            quiet.ends_at(at(23, 30)),
            Some(at(24, 0)),
            "after local midnight"
        );
        assert_eq!(quiet.ends_at(at(5, 0)), None, "closed window");
        assert_eq!(quiet.describe(), "22:00 to 07:00 UTC+07:00");
    }

    #[test]
    fn window_without_wrap_and_negative_offset() {
        // 09:30 to 17:00 at UTC-05:30 is 15:00 to 22:30 UTC.
        let quiet = QuietHours::new(9 * 60 + 30, 17 * 60, -(5 * 60 + 30));
        let at = |hour: u64, minute: u64| MIDNIGHT_UTC + hour * HOUR + minute * MINUTE;
        assert!(!quiet.contains(at(14, 59)));
        assert!(quiet.contains(at(15, 0)));
        assert!(quiet.contains(at(22, 29)));
        assert!(!quiet.contains(at(22, 30)));
        assert!(!quiet.contains(at(3, 0)), "local 21:30 the previous day");
        assert_eq!(quiet.ends_at(at(16, 0)), Some(at(22, 30)));
        assert_eq!(quiet.describe(), "09:30 to 17:00 UTC-05:30");
    }

    #[test]
    fn one_digest_lists_each_held_item() {
        let quiet = QuietHours::new(22 * 60, 7 * 60, 7 * 60);
        let items = vec![
            HeldItem {
                id: 4,
                created_ms: MIDNIGHT_UTC + 16 * HOUR + 5 * MINUTE,
                message: Some(message(
                    MessageKind::Notice,
                    Severity::Information,
                    "Workflow completed: wf-1",
                    "\nall 3 tasks passed\nmore",
                )),
            },
            HeldItem {
                id: 9,
                created_ms: MIDNIGHT_UTC + 20 * HOUR,
                message: None,
            },
        ];
        let digests = build_digests(&Catalog::english(), Some(&quiet), &conversation(), &items);
        assert_eq!(digests.len(), 1);
        let (digest, ids) = &digests[0];
        assert_eq!(ids, &vec![4, 9]);
        assert_eq!(digest.title.as_deref(), Some("Overnight digest"));
        assert_eq!(
            digest.body,
            "2 notifications were held during quiet hours (22:00 to 07:00 UTC+07:00)."
        );
        assert_eq!(digest.conversation.channel_id, "chan-notify");
        assert!(matches!(digest.severity, Severity::Information));
        assert_eq!(digest.fields[0].label, "Workflow completed: wf-1");
        assert_eq!(
            digest.fields[0].value,
            "2026-11-08 23:05: all 3 tasks passed"
        );
        assert_eq!(digest.fields[1].label, "Held notification #9");
        assert_eq!(
            digest.fields[1].value,
            "2026-11-09 03:00: the stored message could not be read"
        );
        assert!(build_digests(&Catalog::english(), Some(&quiet), &conversation(), &[]).is_empty());

        // Released after quiet hours were turned off: UTC times, no window.
        let released = build_digests(&Catalog::english(), None, &conversation(), &items[..1]);
        assert_eq!(
            released[0].0.body,
            "1 notification was held during quiet hours."
        );
        assert_eq!(
            released[0].0.fields[0].value,
            "2026-11-08 16:05: all 3 tasks passed"
        );
    }

    #[test]
    fn digests_split_at_discord_limits() {
        let quiet = QuietHours::new(22 * 60, 7 * 60, 0);
        let short: Vec<HeldItem> = (0..30)
            .map(|id| HeldItem {
                id,
                created_ms: MIDNIGHT_UTC,
                message: Some(message(
                    MessageKind::Notice,
                    Severity::Information,
                    &format!("Workflow completed: wf-{id}"),
                    "done",
                )),
            })
            .collect();
        let digests = build_digests(&Catalog::english(), Some(&quiet), &conversation(), &short);
        assert_eq!(digests.len(), 2, "25 fields per message");
        assert_eq!(digests[0].0.fields.len(), 25);
        assert_eq!(digests[1].0.fields.len(), 5);
        assert_eq!(
            digests[0].0.title.as_deref(),
            Some("Overnight digest (1 of 2)")
        );
        assert_eq!(
            digests[1].0.title.as_deref(),
            Some("Overnight digest (2 of 2)")
        );
        assert_eq!(digests[1].1, (25..30).collect::<Vec<_>>());

        let long_body = "x".repeat(5_000);
        let long: Vec<HeldItem> = (0..20)
            .map(|id| HeldItem {
                id,
                created_ms: MIDNIGHT_UTC,
                message: Some(message(
                    MessageKind::Notice,
                    Severity::Information,
                    &"T".repeat(400),
                    &long_body,
                )),
            })
            .collect();
        let digests = build_digests(&Catalog::english(), Some(&quiet), &conversation(), &long);
        assert!(digests.len() > 1, "the per-embed character budget splits");
        for (digest, _) in &digests {
            let chars: usize = digest
                .fields
                .iter()
                .map(|field| {
                    assert!(field.label.chars().count() <= 256);
                    assert!(field.value.chars().count() <= 1024);
                    field.label.chars().count() + field.value.chars().count()
                })
                .sum();
            assert!(chars <= DIGEST_CHAR_BUDGET, "{chars}");
        }
        let carried: usize = digests.iter().map(|(_, ids)| ids.len()).sum();
        assert_eq!(carried, 20, "every held item lands in exactly one digest");
    }
}
