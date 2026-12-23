//! Time arithmetic for the `calendar` commands: reading the times a user types, placing Graph's
//! events on the timeline, and working out busy intervals and the gaps between them.
//!
//! Nothing here calls Graph, so all of it is tested with fixed instants.

use chrono::{
    DateTime, Datelike, Duration, LocalResult, NaiveDate, NaiveDateTime, NaiveTime, SecondsFormat,
    TimeZone, Utc,
};
use chrono_tz::Tz;

use crate::error::{Result, TeamsError};
use crate::models::calendar::{BusyEvent, BusyInterval, DateTimeTimeZone, Event, FreeSlot};

/// The zone for `--tz`: the name given, else the system's, else UTC.
pub fn resolve_tz(arg: Option<&str>) -> Result<Tz> {
    match arg {
        Some(name) => parse_tz(name),
        None => Ok(iana_time_zone::get_timezone()
            .ok()
            .and_then(|name| name.parse().ok())
            .unwrap_or(Tz::UTC)),
    }
}

pub fn parse_tz(name: &str) -> Result<Tz> {
    name.trim().parse().map_err(|_| {
        TeamsError::InvalidInput(format!(
            "`{name}` is not an IANA time zone name; use one such as Europe/London or UTC"
        ))
    })
}

/// The instant a wall-clock time in `tz` names. A time the clocks repeat (the hour after they go
/// back) is read as its first occurrence; one they skip names no instant.
fn local_to_utc(naive: NaiveDateTime, tz: Tz) -> Option<DateTime<Utc>> {
    match tz.from_local_datetime(&naive) {
        LocalResult::Single(at) => Some(at.with_timezone(&Utc)),
        LocalResult::Ambiguous(first, _) => Some(first.with_timezone(&Utc)),
        LocalResult::None => None,
    }
}

/// Start of `date` in `tz`. Where the clocks go forward at midnight the day starts an hour late.
fn start_of_day(date: NaiveDate, tz: Tz) -> DateTime<Utc> {
    let midnight = date.and_time(NaiveTime::MIN);
    local_to_utc(midnight, tz)
        .or_else(|| local_to_utc(midnight + Duration::hours(1), tz))
        .unwrap_or_else(|| midnight.and_utc())
}

/// Refuse a year Graph cannot take. Its times run from year 1 to 9999; a year less at each end
/// leaves room to add or take a day.
fn check_year(value: &str, year: i32) -> Result<()> {
    if (2..=9998).contains(&year) {
        return Ok(());
    }
    Err(TeamsError::InvalidInput(format!(
        "`{value}` is out of range: use a year from 0002 to 9998"
    )))
}

/// Read a `--from` / `--to` value: RFC 3339 with an offset, or a date-time or date without one,
/// which is read in `tz`. A bare date is the start of that day.
pub fn parse_instant(value: &str, tz: Tz) -> Result<DateTime<Utc>> {
    let value = value.trim();
    if let Ok(at) = DateTime::parse_from_rfc3339(value) {
        check_year(value, at.year())?;
        return Ok(at.with_timezone(&Utc));
    }
    for format in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%d %H:%M",
    ] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(value, format) {
            check_year(value, naive.year())?;
            return local_to_utc(naive, tz).ok_or_else(|| {
                TeamsError::InvalidInput(format!(
                    "`{value}` does not exist in {tz}: the clocks skip it. Give a UTC offset or \
                     another time"
                ))
            });
        }
    }
    if let Ok(date) = NaiveDate::parse_from_str(value, "%Y-%m-%d") {
        check_year(value, date.year())?;
        return Ok(start_of_day(date, tz));
    }
    Err(TeamsError::InvalidInput(format!(
        "`{value}` is not a time this command reads. Use ISO 8601: 2026-01-15T09:00:00Z, \
         2026-01-15T09:00:00+01:00, or without an offset (2026-01-15T09:00, 2026-01-15) to mean \
         the --tz time zone"
    )))
}

/// The range to query. Without `--from` it starts at `now`; without `--to` it ends at the end of
/// the day it starts on, in `tz`.
pub fn resolve_range(
    from: Option<&str>,
    to: Option<&str>,
    tz: Tz,
    now: DateTime<Utc>,
) -> Result<(DateTime<Utc>, DateTime<Utc>)> {
    let from = match from {
        Some(value) => parse_instant(value, tz)?,
        None => now,
    };
    let to = match to {
        Some(value) => parse_instant(value, tz)?,
        None => {
            let day = from.with_timezone(&tz).date_naive();
            start_of_day(day + Duration::days(1), tz)
        }
    };
    if to <= from {
        return Err(TeamsError::InvalidInput(format!(
            "--to ({}) must be after --from ({})",
            format_instant(to, tz),
            format_instant(from, tz)
        )));
    }
    Ok((from, to))
}

/// RFC 3339 with the offset `tz` has at that instant.
pub fn format_instant(at: DateTime<Utc>, tz: Tz) -> String {
    at.with_timezone(&tz)
        .to_rfc3339_opts(SecondsFormat::AutoSi, false)
}

/// Graph's `2026-12-22T09:00:00.0000000`.
pub fn parse_graph_time(value: &str) -> Option<NaiveDateTime> {
    NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%S%.f").ok()
}

fn event_instant(time: &DateTimeTimeZone, all_day: bool, tz: Tz) -> Option<DateTime<Utc>> {
    let naive = parse_graph_time(&time.date_time)?;
    // An all-day event has no zone of its own: Graph gives midnight to midnight whichever zone
    // the request asks for, and it covers those calendar days wherever the reader is.
    if all_day && naive.time() == NaiveTime::MIN {
        return Some(start_of_day(naive.date(), tz));
    }
    let zone = time
        .time_zone
        .as_deref()
        .and_then(|name| name.parse::<Tz>().ok())
        .unwrap_or(Tz::UTC);
    local_to_utc(naive, zone).or_else(|| Some(naive.and_utc()))
}

/// When an event starts and ends. `tz` places all-day events; the rest carry their own zone.
pub fn event_span(event: &Event, tz: Tz) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
    let all_day = event.all_day();
    let start = event_instant(event.start.as_ref()?, all_day, tz)?;
    let end = event_instant(event.end.as_ref()?, all_day, tz)?;
    Some((start, end))
}

/// Whether the event's answer or its show-as is tentative.
fn is_tentative(event: &Event) -> bool {
    event.response().eq_ignore_ascii_case("tentativelyAccepted")
        || event
            .show_as
            .as_deref()
            .is_some_and(|show_as| show_as.eq_ignore_ascii_case("tentative"))
}

/// Whether an event takes up time: one the user organizes, accepted or tentatively accepted, that
/// is not cancelled and not shown as free. `ignore_tentative` lets tentative ones go.
pub fn blocks(event: &Event, ignore_tentative: bool) -> bool {
    if event.cancelled() {
        return false;
    }
    if event
        .show_as
        .as_deref()
        .is_some_and(|show_as| show_as.eq_ignore_ascii_case("free"))
    {
        return false;
    }
    let response = event.response();
    let committed = event.organized()
        || ["accepted", "tentativelyAccepted"]
            .iter()
            .any(|answer| response.eq_ignore_ascii_case(answer));
    committed && !(ignore_tentative && is_tentative(event))
}

/// A stretch of blocking events with no gap between them.
#[derive(Debug, Clone)]
pub struct Busy<'a> {
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    /// The events and their own spans, by start time.
    pub events: Vec<(&'a Event, DateTime<Utc>, DateTime<Utc>)>,
}

/// The blocking events between `from` and `to`, merged where they overlap or touch, and clipped
/// to the range.
pub fn busy<'a>(
    events: &'a [Event],
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    tz: Tz,
    ignore_tentative: bool,
) -> Vec<Busy<'a>> {
    let mut spans: Vec<(&Event, DateTime<Utc>, DateTime<Utc>)> = events
        .iter()
        .filter(|event| blocks(event, ignore_tentative))
        .filter_map(|event| event_span(event, tz).map(|(start, end)| (event, start, end)))
        // Graph's calendarView returns an event that only touches the range; it takes no time
        // inside it. A zero-length event takes none anywhere.
        .filter(|(_, start, end)| start < end && *start < to && *end > from)
        .collect();
    spans.sort_by_key(|(_, start, end)| (*start, *end));

    let mut merged: Vec<Busy> = Vec::new();
    for span in spans {
        let (start, end) = (span.1.max(from), span.2.min(to));
        match merged.last_mut() {
            Some(last) if start <= last.end => {
                last.end = last.end.max(end);
                last.events.push(span);
            }
            _ => merged.push(Busy {
                start,
                end,
                events: vec![span],
            }),
        }
    }
    merged
}

/// `--duration` as a length of time. One too long for chrono is longer than any range, so the
/// longest it holds finds the same gaps: none.
pub fn minimum_gap(minutes: i64) -> Duration {
    Duration::try_minutes(minutes).unwrap_or(Duration::MAX)
}

/// The gaps of at least `min` between `from` and `to` that `busy` leaves. `busy` must be sorted
/// and merged, as [`busy`] returns it.
pub fn free(
    busy: &[Busy],
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    min: Duration,
) -> Vec<(DateTime<Utc>, DateTime<Utc>)> {
    let mut gaps = Vec::new();
    let mut cursor = from;
    for interval in busy {
        if interval.start > cursor {
            gaps.push((cursor, interval.start));
        }
        cursor = cursor.max(interval.end);
    }
    if to > cursor {
        gaps.push((cursor, to));
    }
    gaps.retain(|(start, end)| *end - *start >= min);
    gaps
}

pub fn free_slot(start: DateTime<Utc>, end: DateTime<Utc>, tz: Tz) -> FreeSlot {
    FreeSlot {
        start: format_instant(start, tz),
        end: format_instant(end, tz),
        duration_minutes: (end - start).num_minutes(),
    }
}

pub fn busy_interval(busy: &Busy, tz: Tz) -> BusyInterval {
    BusyInterval {
        start: format_instant(busy.start, tz),
        end: format_instant(busy.end, tz),
        duration_minutes: (busy.end - busy.start).num_minutes(),
        events: busy
            .events
            .iter()
            .map(|(event, start, end)| BusyEvent {
                id: event.id.clone(),
                subject: event.subject.clone(),
                start: format_instant(*start, tz),
                end: format_instant(*end, tz),
                is_all_day: event.all_day(),
                show_as: event.show_as.clone(),
                response: event.response().to_string(),
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::calendar::ResponseStatus;

    const LONDON: Tz = chrono_tz::Europe::London;

    fn utc(value: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(value)
            .unwrap()
            .with_timezone(&Utc)
    }

    /// An event as Graph returns it when asked for UTC.
    fn event(subject: &str, start: &str, end: &str, response: &str, show_as: &str) -> Event {
        let time = |value: &str| {
            Some(DateTimeTimeZone {
                date_time: format!("{value}.0000000"),
                time_zone: Some("UTC".into()),
            })
        };
        serde_json::from_value::<Event>(serde_json::json!({ "id": subject, "subject": subject }))
            .map(|mut event| {
                event.start = time(start);
                event.end = time(end);
                event.show_as = Some(show_as.into());
                event.response_status = Some(ResponseStatus {
                    response: Some(response.into()),
                    time: None,
                });
                event
            })
            .unwrap()
    }

    fn meeting(subject: &str, start: &str, end: &str) -> Event {
        event(subject, start, end, "accepted", "busy")
    }

    fn day() -> (DateTime<Utc>, DateTime<Utc>) {
        (utc("2026-12-22T09:00:00Z"), utc("2026-12-22T17:00:00Z"))
    }

    fn slots(events: &[Event], minutes: i64, ignore_tentative: bool) -> Vec<(String, String)> {
        let (from, to) = day();
        let busy = busy(events, from, to, Tz::UTC, ignore_tentative);
        free(&busy, from, to, Duration::minutes(minutes))
            .into_iter()
            .map(|(start, end)| {
                (
                    start.format("%H:%M").to_string(),
                    end.format("%H:%M").to_string(),
                )
            })
            .collect()
    }

    fn pairs(slots: &[(&str, &str)]) -> Vec<(String, String)> {
        slots
            .iter()
            .map(|(start, end)| (start.to_string(), end.to_string()))
            .collect()
    }

    #[test]
    fn an_empty_calendar_is_one_gap() {
        assert_eq!(slots(&[], 30, false), pairs(&[("09:00", "17:00")]));
    }

    #[test]
    fn gaps_lie_between_meetings_and_at_both_ends() {
        let events = [
            meeting("a", "2026-12-22T10:00:00", "2026-12-22T11:00:00"),
            meeting("b", "2026-12-22T14:00:00", "2026-12-22T14:30:00"),
        ];
        assert_eq!(
            slots(&events, 30, false),
            pairs(&[("09:00", "10:00"), ("11:00", "14:00"), ("14:30", "17:00")])
        );
    }

    #[test]
    fn a_gap_shorter_than_the_duration_is_left_out_and_an_exact_fit_kept() {
        let events = [
            meeting("a", "2026-12-22T09:30:00", "2026-12-22T10:00:00"),
            meeting("b", "2026-12-22T11:00:00", "2026-12-22T16:59:00"),
        ];
        // 09:00-09:30 is 30 minutes, 10:00-11:00 is exactly 60, 16:59-17:00 is one.
        assert_eq!(slots(&events, 60, false), pairs(&[("10:00", "11:00")]));
        assert_eq!(slots(&events, 61, false), pairs(&[]));
    }

    #[test]
    fn a_duration_longer_than_any_range_finds_no_gap() {
        let (from, to) = day();
        assert_eq!(minimum_gap(30), Duration::minutes(30));
        assert!(free(&[], from, to, minimum_gap(i64::MAX)).is_empty());
    }

    #[test]
    fn overlapping_and_nested_meetings_merge_into_one_busy_interval() {
        let events = [
            meeting("long", "2026-12-22T10:00:00", "2026-12-22T12:00:00"),
            meeting("nested", "2026-12-22T10:30:00", "2026-12-22T11:00:00"),
            meeting("overlap", "2026-12-22T11:30:00", "2026-12-22T13:00:00"),
        ];
        let (from, to) = day();
        let merged = busy(&events, from, to, Tz::UTC, false);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].start, utc("2026-12-22T10:00:00Z"));
        assert_eq!(merged[0].end, utc("2026-12-22T13:00:00Z"));
        let subjects: Vec<_> = merged[0]
            .events
            .iter()
            .map(|(event, _, _)| event.subject.as_deref().unwrap())
            .collect();
        assert_eq!(subjects, ["long", "nested", "overlap"]);
        assert_eq!(
            slots(&events, 30, false),
            pairs(&[("09:00", "10:00"), ("13:00", "17:00")])
        );
    }

    /// Back-to-back meetings leave no gap, so they are one busy interval, not two with an empty
    /// gap between them.
    #[test]
    fn back_to_back_meetings_merge_and_leave_no_zero_length_gap() {
        let events = [
            meeting("first", "2026-12-22T10:00:00", "2026-12-22T11:00:00"),
            meeting("second", "2026-12-22T11:00:00", "2026-12-22T12:00:00"),
        ];
        let (from, to) = day();
        let merged = busy(&events, from, to, Tz::UTC, false);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].events.len(), 2);
        assert_eq!(
            slots(&events, 1, false),
            pairs(&[("09:00", "10:00"), ("12:00", "17:00")])
        );
    }

    #[test]
    fn events_are_merged_whatever_order_graph_returns_them_in() {
        let events = [
            meeting("late", "2026-12-22T15:00:00", "2026-12-22T16:00:00"),
            meeting("early", "2026-12-22T09:00:00", "2026-12-22T10:00:00"),
        ];
        assert_eq!(
            slots(&events, 30, false),
            pairs(&[("10:00", "15:00"), ("16:00", "17:00")])
        );
    }

    #[test]
    fn meetings_that_cross_the_range_are_clipped_to_it() {
        let events = [
            meeting("before", "2026-12-22T08:00:00", "2026-12-22T09:30:00"),
            meeting("after", "2026-12-22T16:30:00", "2026-12-22T18:00:00"),
            // calendarView includes an event that ends as the range starts.
            meeting("touching", "2026-12-22T08:00:00", "2026-12-22T09:00:00"),
        ];
        let (from, to) = day();
        let merged = busy(&events, from, to, Tz::UTC, false);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].start, from);
        assert_eq!(merged[0].events.len(), 1);
        assert_eq!(merged[1].end, to);
        assert_eq!(slots(&events, 30, false), pairs(&[("09:30", "16:30")]));
    }

    #[test]
    fn a_meeting_covering_the_whole_range_leaves_nothing() {
        let events = [meeting("all", "2026-12-22T08:00:00", "2026-12-22T18:00:00")];
        assert_eq!(slots(&events, 1, false), pairs(&[]));
    }

    #[test]
    fn only_committed_events_not_shown_as_free_block() {
        let at = |response: &str, show_as: &str| {
            event(
                "x",
                "2026-12-22T10:00:00",
                "2026-12-22T11:00:00",
                response,
                show_as,
            )
        };
        assert!(blocks(&at("accepted", "busy"), false));
        assert!(blocks(&at("organizer", "busy"), false));
        assert!(blocks(&at("organizer", "oof"), false));
        assert!(blocks(&at("accepted", "workingElsewhere"), false));
        assert!(blocks(&at("tentativelyAccepted", "tentative"), false));

        assert!(!blocks(&at("accepted", "free"), false));
        assert!(!blocks(&at("organizer", "free"), false));
        assert!(!blocks(&at("declined", "busy"), false));
        assert!(!blocks(&at("notResponded", "tentative"), false));
        assert!(!blocks(&at("none", "busy"), false));

        let mut cancelled = at("accepted", "busy");
        cancelled.is_cancelled = Some(true);
        assert!(!blocks(&cancelled, false));
    }

    /// `isOrganizer` says whose event it is even where there was no invitation to answer.
    #[test]
    fn an_event_you_organize_blocks_without_a_recorded_answer() {
        let mut own = event(
            "x",
            "2026-12-22T10:00:00",
            "2026-12-22T11:00:00",
            "none",
            "busy",
        );
        assert!(!blocks(&own, false));
        own.is_organizer = Some(true);
        assert!(blocks(&own, false));
        own.response_status = None;
        assert!(blocks(&own, false));
        own.show_as = Some("free".into());
        assert!(!blocks(&own, false));
    }

    #[test]
    fn a_fraction_of_a_second_is_kept() {
        let at = parse_instant("2026-12-22T09:00:00.250Z", Tz::UTC).unwrap();
        assert_eq!(format_instant(at, Tz::UTC), "2026-12-22T09:00:00.250+00:00");
        let whole = utc("2026-12-22T09:00:00Z");
        assert_eq!(format_instant(whole, Tz::UTC), "2026-12-22T09:00:00+00:00");
    }

    #[test]
    fn ignore_tentative_frees_tentative_answers_and_tentative_show_as() {
        let events = [
            event(
                "maybe",
                "2026-12-22T10:00:00",
                "2026-12-22T11:00:00",
                "tentativelyAccepted",
                "busy",
            ),
            event(
                "pencilled",
                "2026-12-22T12:00:00",
                "2026-12-22T13:00:00",
                "organizer",
                "tentative",
            ),
            meeting("firm", "2026-12-22T14:00:00", "2026-12-22T15:00:00"),
        ];
        assert_eq!(
            slots(&events, 30, false),
            pairs(&[
                ("09:00", "10:00"),
                ("11:00", "12:00"),
                ("13:00", "14:00"),
                ("15:00", "17:00")
            ])
        );
        assert_eq!(
            slots(&events, 30, true),
            pairs(&[("09:00", "14:00"), ("15:00", "17:00")])
        );
    }

    fn all_day(subject: &str, start: &str, end: &str, show_as: &str) -> Event {
        let mut event = event(
            subject,
            &format!("{start}T00:00:00"),
            &format!("{end}T00:00:00"),
            "organizer",
            show_as,
        );
        event.is_all_day = Some(true);
        event
    }

    /// Outlook creates all-day events shown as free, so a birthday does not take the day.
    #[test]
    fn an_all_day_event_shown_as_free_does_not_block() {
        let events = [all_day("Birthday", "2026-12-22", "2026-12-23", "free")];
        assert_eq!(slots(&events, 30, false), pairs(&[("09:00", "17:00")]));
    }

    #[test]
    fn an_all_day_out_of_office_blocks_the_whole_day() {
        let events = [all_day("Leave", "2026-12-22", "2026-12-23", "oof")];
        assert_eq!(slots(&events, 1, false), pairs(&[]));
    }

    /// Graph gives an all-day event as midnight to midnight with no real zone. In New York the
    /// day runs 05:00Z to 05:00Z, so 02:00Z on the 23rd is still inside it and 06:00Z is not.
    #[test]
    fn an_all_day_event_covers_the_local_day_of_the_requested_zone() {
        let events = [all_day("Leave", "2026-12-22", "2026-12-23", "oof")];
        let tz = chrono_tz::America::New_York;
        let (from, to) = (utc("2026-12-22T00:00:00Z"), utc("2026-12-23T12:00:00Z"));
        let merged = busy(&events, from, to, tz, false);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].start, utc("2026-12-22T05:00:00Z"));
        assert_eq!(merged[0].end, utc("2026-12-23T05:00:00Z"));

        let interval = busy_interval(&merged[0], tz);
        assert_eq!(interval.start, "2026-12-22T00:00:00-05:00");
        assert_eq!(interval.end, "2026-12-23T00:00:00-05:00");
        assert_eq!(interval.duration_minutes, 24 * 60);
        assert!(interval.events[0].is_all_day);
    }

    #[test]
    fn a_multi_day_all_day_event_merges_with_meetings_inside_it() {
        let events = [
            all_day("Conference", "2026-12-21", "2026-12-24", "busy"),
            meeting("Keynote", "2026-12-22T10:00:00", "2026-12-22T11:00:00"),
        ];
        let (from, to) = day();
        let merged = busy(&events, from, to, Tz::UTC, false);
        assert_eq!(merged.len(), 1);
        assert_eq!((merged[0].start, merged[0].end), (from, to));
        assert_eq!(merged[0].events.len(), 2);
    }

    #[test]
    fn an_event_without_times_or_with_no_length_is_skipped() {
        let mut untimed = meeting("untimed", "2026-12-22T10:00:00", "2026-12-22T11:00:00");
        untimed.end = None;
        let events = [
            untimed,
            meeting("instant", "2026-12-22T12:00:00", "2026-12-22T12:00:00"),
        ];
        assert_eq!(slots(&events, 30, false), pairs(&[("09:00", "17:00")]));
    }

    #[test]
    fn slot_times_carry_the_offset_of_the_zone_across_a_clock_change() {
        // British clocks go forward on 2027-03-28 at 01:00Z.
        let slot = free_slot(
            utc("2027-03-28T00:30:00Z"),
            utc("2027-03-28T01:30:00Z"),
            LONDON,
        );
        assert_eq!(slot.start, "2027-03-28T00:30:00+00:00");
        assert_eq!(slot.end, "2027-03-28T02:30:00+01:00");
        assert_eq!(slot.duration_minutes, 60);
    }

    #[test]
    fn instants_are_read_with_an_offset_or_in_the_zone() {
        let summer = utc("2026-07-01T08:00:00Z");
        assert_eq!(
            parse_instant("2026-07-01T09:00:00+01:00", Tz::UTC).unwrap(),
            summer
        );
        assert_eq!(
            parse_instant("2026-07-01T08:00:00Z", LONDON).unwrap(),
            summer
        );
        assert_eq!(parse_instant("2026-07-01T09:00", LONDON).unwrap(), summer);
        assert_eq!(
            parse_instant("2026-07-01T09:00:00", LONDON).unwrap(),
            summer
        );
        assert_eq!(parse_instant("2026-07-01 09:00", LONDON).unwrap(), summer);
        assert_eq!(
            parse_instant("2026-07-01", LONDON).unwrap(),
            utc("2026-06-30T23:00:00Z")
        );
    }

    #[test]
    fn a_time_the_clocks_skip_or_an_unreadable_one_is_invalid_input() {
        let skipped = parse_instant("2027-03-28T01:30", LONDON).unwrap_err();
        assert_eq!(skipped.exit_code(), 2);
        assert!(skipped.to_string().contains("clocks skip"), "{skipped}");

        let unreadable = parse_instant("tomorrow", LONDON).unwrap_err();
        assert_eq!(unreadable.exit_code(), 2);
        assert!(unreadable.to_string().contains("ISO 8601"), "{unreadable}");
    }

    /// chrono reads years far outside what Graph takes, and arithmetic on them overflows.
    #[test]
    fn a_year_graph_cannot_take_is_invalid_input() {
        for value in [
            "+262142-12-31T00:00",
            "-262143-01-01T00:00",
            "+262142-12-31T00:00:00Z",
            "9999-12-31",
            "0001-01-01T00:00:00Z",
        ] {
            let err = resolve_range(Some(value), None, LONDON, utc("2026-07-01T12:00:00Z"))
                .expect_err(value);
            assert_eq!(err.exit_code(), 2, "{value}: {err}");
        }
    }

    /// 01:30 happens twice when the clocks go back; the first is the one in summer time.
    #[test]
    fn a_repeated_time_is_its_first_occurrence() {
        assert_eq!(
            parse_instant("2026-10-25T01:30", LONDON).unwrap(),
            utc("2026-10-25T00:30:00Z")
        );
    }

    #[test]
    fn the_default_range_is_now_to_the_end_of_the_local_day() {
        let now = utc("2026-07-01T22:30:00Z"); // 23:30 in London
        assert_eq!(
            resolve_range(None, None, LONDON, now).unwrap(),
            (now, utc("2026-07-01T23:00:00Z"))
        );
        // The same instant is already the 2nd in Tokyo.
        assert_eq!(
            resolve_range(None, None, chrono_tz::Asia::Tokyo, now).unwrap(),
            (now, utc("2026-07-02T15:00:00Z"))
        );
        // --from alone runs to the end of that day; --to alone starts now.
        assert_eq!(
            resolve_range(Some("2026-07-03T09:00"), None, LONDON, now).unwrap(),
            (utc("2026-07-03T08:00:00Z"), utc("2026-07-03T23:00:00Z"))
        );
        assert_eq!(
            resolve_range(None, Some("2026-07-03"), LONDON, now).unwrap(),
            (now, utc("2026-07-02T23:00:00Z"))
        );
    }

    #[test]
    fn a_range_that_does_not_run_forwards_is_invalid_input() {
        let now = utc("2026-07-01T12:00:00Z");
        let empty = resolve_range(
            Some("2026-07-02T09:00:00Z"),
            Some("2026-07-02T09:00:00Z"),
            Tz::UTC,
            now,
        )
        .unwrap_err();
        assert_eq!(empty.exit_code(), 2);
        let err = resolve_range(
            Some("2026-07-02T09:00:00Z"),
            Some("2026-07-01T09:00:00Z"),
            Tz::UTC,
            now,
        )
        .unwrap_err();
        assert_eq!(err.exit_code(), 2);
        assert!(err.to_string().contains("--to"), "{err}");
    }

    #[test]
    fn time_zone_names_are_checked() {
        assert_eq!(parse_tz("Europe/London").unwrap(), LONDON);
        assert_eq!(parse_tz("UTC").unwrap(), Tz::UTC);
        let err = parse_tz("GMT Standard Time").unwrap_err();
        assert_eq!(err.exit_code(), 2);
        assert!(err.to_string().contains("IANA"), "{err}");
    }

    /// An event fetched in another zone than UTC still lands on the right instant.
    #[test]
    fn an_event_in_a_named_zone_is_placed_by_that_zone() {
        let mut event = meeting("x", "2026-07-01T09:00:00", "2026-07-01T10:00:00");
        for time in [&mut event.start, &mut event.end] {
            time.as_mut().unwrap().time_zone = Some("Europe/London".into());
        }
        assert_eq!(
            event_span(&event, Tz::UTC).unwrap(),
            (utc("2026-07-01T08:00:00Z"), utc("2026-07-01T09:00:00Z"))
        );
    }
}
