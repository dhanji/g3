//! Wall-clock stamps on user turns.
//!
//! Without them the model has no clock at all: the system prompt's
//! `{{today}}` is rendered once, at session start, and replayed verbatim on
//! every resume. A chat continued the next evening therefore reads as
//! "still yesterday morning" — the model offers lunch at dinner time and
//! dates things a day early.
//!
//! The stamp is computed ONCE, when the turn is added, and stored on
//! `Message::sent_stamp` (never in `content` — see that field). The gap note
//! is the part that actually moves the model's sense of "now", so it is
//! stated explicitly rather than left to arithmetic over two timestamps.

use chrono::{DateTime, Duration, Local, TimeZone, Utc};
use g3_providers::{Message, MessageRole};

/// Below this, a gap note is noise (a normal back-and-forth).
pub fn gap_note_threshold() -> Duration {
    Duration::hours(1)
}

/// `[sent Wed 2 Dec, 7:42pm]` (year and UTC offset omitted as noise), plus
/// ` — 14h since the previous message` when the conversation sat idle for
/// at least [`gap_note_threshold`].
pub fn format_sent_stamp<Tz: TimeZone>(now: &DateTime<Tz>, previous: Option<DateTime<Utc>>) -> String
where
    Tz::Offset: std::fmt::Display,
{
    let when = now.format("%a %-d %b, %-I:%M%P");
    let gap = previous
        .map(|p| now.with_timezone(&Utc) - p)
        .filter(|g| *g >= gap_note_threshold())
        .map(|g| format!(" — {} since the previous message", humanise_gap(g)));
    format!("[sent {}{}]", when, gap.unwrap_or_default())
}

fn humanise_gap(gap: Duration) -> String {
    if gap >= Duration::hours(48) {
        format!("{} days", gap.num_days())
    } else {
        format!("{}h", gap.num_hours())
    }
}

/// When the conversation was last active: the newest non-system message
/// that knows its own creation time. System messages are excluded — a
/// resumed session may rebuild its system prompt fresh, which would read as
/// "active just now" and hide the real gap.
pub fn last_activity(history: &[Message]) -> Option<DateTime<Utc>> {
    history
        .iter()
        .rev()
        .filter(|m| !matches!(m.role, MessageRole::System))
        .find_map(|m| m.created_at)
}

/// Stamp for a user turn being added now, in local time: `chrono::Local`
/// honours `$TZ` when set, else the system zone. Nothing here assumes a zone.
pub fn stamp_for_new_turn(history: &[Message]) -> String {
    format_sent_stamp(&Local::now(), last_activity(history))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::FixedOffset;

    fn utc_plus_11() -> FixedOffset {
        FixedOffset::east_opt(11 * 3600).unwrap()
    }

    fn at(y: i32, mo: u32, d: u32, h: u32, mi: u32, tz: FixedOffset) -> DateTime<FixedOffset> {
        tz.with_ymd_and_hms(y, mo, d, h, mi, 0).unwrap()
    }

    #[test]
    fn stamp_names_weekday_date_and_time_only() {
        let now = at(2026, 12, 2, 19, 42, utc_plus_11());
        assert_eq!(format_sent_stamp(&now, None), "[sent Wed 2 Dec, 7:42pm]");
    }

    #[test]
    fn morning_reads_am_in_local_time() {
        let winter = FixedOffset::east_opt(10 * 3600).unwrap();
        let now = at(2026, 7, 6, 9, 5, winter);
        assert_eq!(format_sent_stamp(&now, None), "[sent Mon 6 Jul, 9:05am]");
    }

    #[test]
    fn no_gap_note_inside_an_hour() {
        let now = at(2026, 12, 2, 19, 42, utc_plus_11());
        let prev = (now - Duration::minutes(59)).with_timezone(&Utc);
        assert!(!format_sent_stamp(&now, Some(prev)).contains("since"));
    }

    #[test]
    fn overnight_gap_is_stated_in_hours() {
        let now = at(2026, 12, 2, 19, 42, utc_plus_11());
        let prev = (now - Duration::hours(14) - Duration::minutes(20)).with_timezone(&Utc);
        assert_eq!(
            format_sent_stamp(&now, Some(prev)),
            "[sent Wed 2 Dec, 7:42pm — 14h since the previous message]"
        );
    }

    #[test]
    fn exactly_one_hour_gets_a_note() {
        let now = at(2026, 12, 2, 19, 42, utc_plus_11());
        let prev = (now - Duration::hours(1)).with_timezone(&Utc);
        assert!(format_sent_stamp(&now, Some(prev)).contains("1h since"));
    }

    #[test]
    fn long_gaps_are_stated_in_days() {
        let now = at(2026, 12, 2, 19, 42, utc_plus_11());
        let prev = (now - Duration::days(3) - Duration::hours(2)).with_timezone(&Utc);
        assert!(format_sent_stamp(&now, Some(prev)).contains("— 3 days since"));
    }

    #[test]
    fn a_previous_time_in_the_future_never_produces_a_note() {
        let now = at(2026, 12, 2, 19, 42, utc_plus_11());
        let prev = (now + Duration::hours(5)).with_timezone(&Utc);
        assert!(!format_sent_stamp(&now, Some(prev)).contains("since"));
    }

    #[test]
    fn last_activity_skips_system_and_legacy_messages() {
        let t = Utc::now() - Duration::hours(14);
        let mut user = Message::new(MessageRole::User, "u".into());
        user.created_at = Some(t);
        let mut legacy = Message::new(MessageRole::Assistant, "a".into());
        legacy.created_at = None;
        let system = Message::new(MessageRole::System, "s".into()); // fresh: now
        // a fresh system prompt AFTER the turns must not mask the gap
        assert_eq!(last_activity(&[user, legacy, system]), Some(t));
    }

    #[test]
    fn last_activity_is_none_for_an_all_legacy_history() {
        let mut m = Message::new(MessageRole::User, "u".into());
        m.created_at = None;
        assert_eq!(last_activity(&[m]), None);
    }
}
