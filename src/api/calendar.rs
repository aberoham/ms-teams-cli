use jiff::Timestamp;

use crate::config::{ensure_offline_access, DEFAULT_DELEGATED_SCOPES};
use crate::error::{Result, TeamsError};
use crate::models::calendar::Event;
use crate::models::common::Page;

use super::client::{GraphClient, PaginationOpts};
use super::endpoints;

/// What `calendar list`, `free` and `busy` read of each event. Without `$select` Graph sends
/// the whole event, body included.
const LIST_SELECT: &str = "id,subject,start,end,isAllDay,showAs,responseStatus,isCancelled,\
    isOrganizer,isOnlineMeeting,onlineMeeting,organizer,location,type,seriesMasterId,sensitivity,\
    webLink";

/// `calendar get` adds who was invited and the start of the body.
const GET_SELECT: &str = "id,subject,start,end,isAllDay,showAs,responseStatus,isCancelled,\
    isOrganizer,isOnlineMeeting,onlineMeeting,organizer,location,type,seriesMasterId,sensitivity,\
    webLink,bodyPreview,attendees";

/// Page size when every event in a range is needed, whatever `--page-size` says.
const SWEEP_PAGE_SIZE: u64 = 200;

/// The delegated scope the calendar commands need. It is not in the default login scopes.
pub const CALENDAR_SCOPE: &str = "Calendars.Read";

/// The scopes that let these commands read the user's calendar in full. `Calendars.ReadBasic`
/// does not: it leaves out fields such as the body preview.
const READS_CALENDAR: &[&str] = &[
    CALENDAR_SCOPE,
    "Calendars.ReadWrite",
    "Calendars.Read.Shared",
    "Calendars.ReadWrite.Shared",
];

/// Events between `from` and `to`, by start time, with recurring series expanded into their
/// occurrences. Times are in UTC, which unlike a wall-clock time in another zone always names one
/// instant.
///
/// Graph matches an all-day event against its UTC days, not the reader's: pass the range that
/// [`crate::cli::calendar_slots::fetch_range`] gives.
pub async fn list_events(
    client: &GraphClient,
    from: Timestamp,
    to: Timestamp,
    pagination: &PaginationOpts,
) -> Result<Page<Event>> {
    list_events_at(client, &endpoints::my_calendar_view(), from, to, pagination).await
}

pub(crate) async fn list_events_at(
    client: &GraphClient,
    url: &str,
    from: Timestamp,
    to: Timestamp,
    pagination: &PaginationOpts,
) -> Result<Page<Event>> {
    let (from, to) = (from.to_string(), to.to_string());
    client
        .get_paged(
            url,
            &[
                ("startDateTime", from.as_str()),
                ("endDateTime", to.as_str()),
                ("$select", LIST_SELECT),
                ("$orderby", "start/dateTime"),
            ],
            pagination,
        )
        .await
        .map_err(|err| with_calendar_scope_hint(client, err))
}

/// Every event between `from` and `to`, for the free and busy arithmetic.
pub async fn list_all_events(
    client: &GraphClient,
    from: Timestamp,
    to: Timestamp,
) -> Result<Vec<Event>> {
    list_all_events_at(client, &endpoints::my_calendar_view(), from, to).await
}

pub(crate) async fn list_all_events_at(
    client: &GraphClient,
    url: &str,
    from: Timestamp,
    to: Timestamp,
) -> Result<Vec<Event>> {
    let sweep = PaginationOpts {
        page_size: SWEEP_PAGE_SIZE,
        all_pages: true,
    };
    Ok(list_events_at(client, url, from, to, &sweep).await?.items)
}

/// One event, with its attendees. Times are in UTC.
pub async fn get_event(client: &GraphClient, event_id: &str) -> Result<Event> {
    get_event_at(client, &endpoints::my_event(event_id)).await
}

pub(crate) async fn get_event_at(client: &GraphClient, url: &str) -> Result<Event> {
    client
        .get(url, &[("$select", GET_SELECT)])
        .await
        .map_err(|err| with_calendar_scope_hint(client, err))
}

/// Graph answers a calendar read without the scope with 403 `ErrorAccessDenied` and "Access is
/// denied. Check credentials and try again.", which names no permission. The scope is not in the
/// default login scopes, so nearly every first use ends here: say which one and how to get it.
/// A token that already carries a calendar scope was refused for another reason and gets no hint.
fn with_calendar_scope_hint(client: &GraphClient, err: TeamsError) -> TeamsError {
    let TeamsError::PermissionDenied(message) = err else {
        return err;
    };
    let claims = client.token.unverified_claims();
    let granted = claims
        .as_ref()
        .and_then(|claims| claims.scp.as_deref())
        // A token the CLI cannot read still came with a list of what it was granted.
        .or(client.token.scope.as_deref())
        .unwrap_or_default()
        .trim();
    if granted
        .split_whitespace()
        .any(|scope| READS_CALENDAR.iter().any(|s| s.eq_ignore_ascii_case(scope)))
    {
        return TeamsError::PermissionDenied(message);
    }
    let remedy = if claims
        .as_ref()
        .is_some_and(|claims| claims.auth_type() == "app-only")
    {
        "an app-only token cannot read `/me`; sign in as a user".to_string()
    } else {
        // A login replaces the profile's token, so ask again for what this one has.
        let scopes = if granted.is_empty() {
            DEFAULT_DELEGATED_SCOPES.to_string()
        } else {
            ensure_offline_access(granted)
        };
        let login = format!(
            "`teams --profile {} auth login --scopes \"{scopes} {CALENDAR_SCOPE}\"` (add \
             `--device-code` on a machine with no browser)",
            client.token.profile
        );
        if std::env::var_os("TEAMS_CLI_ACCESS_TOKEN").is_some() {
            format!(
                "the token in TEAMS_CLI_ACCESS_TOKEN is used ahead of any login, so replace it \
                 with one that has the permission, or unset it and run {login}"
            )
        } else {
            format!(
                "it is not in the default login scopes, so sign in again and ask for it: {login}"
            )
        }
    };
    // The client's own hint for a 403 is general; this one replaces it.
    let message = message
        .split_once("\nHint: ")
        .map_or(message.as_str(), |(error, _)| error);
    TeamsError::PermissionDenied(format!(
        "{message}\nHint: calendar commands need the delegated Microsoft Graph permission \
         {CALENDAR_SCOPE}; {remedy}."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::token::TokenInfo;
    use crate::config::NetworkConfig;
    use reqwest::Client;
    use wiremock::matchers::{header, method, path, query_param, query_param_is_missing};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn client_with_token(access_token: &str) -> GraphClient {
        GraphClient {
            http: Client::new(),
            token: TokenInfo {
                access_token: access_token.into(),
                expires_at: None,
                token_type: "Bearer".into(),
                scope: None,
                refresh_token: None,
                profile: "default".into(),
            },
            network: NetworkConfig {
                timeout: 30,
                max_retries: 0,
                retry_backoff_base: 2,
            },
        }
    }

    fn test_client() -> GraphClient {
        client_with_token("test-token")
    }

    fn jwt_with(claims: serde_json::Value) -> String {
        use base64::Engine;
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string());
        format!("header.{payload}.signature")
    }

    fn utc(value: &str) -> Timestamp {
        value.parse().unwrap()
    }

    fn range() -> (Timestamp, Timestamp) {
        (utc("2026-12-22T09:00:00Z"), utc("2026-12-22T17:00:00Z"))
    }

    fn one_page(page_size: u64) -> PaginationOpts {
        PaginationOpts {
            page_size,
            all_pages: false,
        }
    }

    fn graph_event(id: &str, start: &str, end: &str) -> serde_json::Value {
        serde_json::json!({
            "id": id,
            "subject": id,
            "start": { "dateTime": format!("{start}.0000000"), "timeZone": "UTC" },
            "end": { "dateTime": format!("{end}.0000000"), "timeZone": "UTC" },
            "isAllDay": false,
            "showAs": "busy",
            "responseStatus": { "response": "accepted", "time": "0001-01-01T00:00:00Z" },
            "isCancelled": false,
            "isOnlineMeeting": false,
            "onlineMeeting": null,
        })
    }

    #[tokio::test]
    async fn list_asks_calendar_view_for_the_range() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/me/calendarView"))
            .and(query_param("startDateTime", "2026-12-22T09:00:00Z"))
            .and(query_param("endDateTime", "2026-12-22T17:00:00Z"))
            .and(query_param("$orderby", "start/dateTime"))
            .and(query_param("$select", LIST_SELECT))
            .and(query_param("$top", "25"))
            .and(header("Authorization", "Bearer test-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "value": [graph_event("standup", "2026-12-22T09:00:00", "2026-12-22T09:15:00")],
                "@odata.nextLink": "https://graph.microsoft.com/v1.0/me/calendarView?$skip=25"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let (from, to) = range();
        let page = list_events_at(
            &test_client(),
            &endpoints::my_calendar_view_at(&server.uri()),
            from,
            to,
            &one_page(25),
        )
        .await
        .unwrap();

        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].subject.as_deref(), Some("standup"));
        assert_eq!(page.items[0].response(), "accepted");
        // One page keeps Graph's link, so the caller can report `has_more`.
        assert!(page.next_link.unwrap().contains("$skip=25"));
    }

    /// `free` and `busy` must see the whole range whatever `--page-size` is.
    #[tokio::test]
    async fn the_sweep_for_free_and_busy_reads_every_page() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/me/calendarView"))
            .and(query_param("$top", "200"))
            .and(query_param_is_missing("$skip"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "value": [graph_event("a", "2026-12-22T10:00:00", "2026-12-22T11:00:00")],
                "@odata.nextLink": format!("{}/me/calendarView?$skip=200", server.uri())
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/me/calendarView"))
            .and(query_param("$skip", "200"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "value": [graph_event("b", "2026-12-22T14:00:00", "2026-12-22T15:00:00")]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let (from, to) = range();
        let events = list_all_events_at(
            &test_client(),
            &endpoints::my_calendar_view_at(&server.uri()),
            from,
            to,
        )
        .await
        .unwrap();

        assert_eq!(events.len(), 2);

        // The same events through the arithmetic `calendar free` runs.
        let tz = &jiff::tz::TimeZone::UTC;
        let busy = crate::cli::calendar_slots::busy(&events, from, to, tz, false).unwrap();
        let gaps =
            crate::cli::calendar_slots::free(&busy, from, to, jiff::SignedDuration::from_mins(60));
        assert_eq!(
            gaps,
            [
                (from, utc("2026-12-22T10:00:00Z")),
                (utc("2026-12-22T11:00:00Z"), utc("2026-12-22T14:00:00Z")),
                (utc("2026-12-22T15:00:00Z"), to),
            ]
        );
    }

    /// Event IDs are base64 with `/`, `+` and `=`; unencoded, a `/` would name another resource.
    #[tokio::test]
    async fn get_reads_one_event_with_attendees() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/me/events/AAMk%2Fab%2Bc%3D"))
            .and(query_param("$select", GET_SELECT))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "AAMk/ab+c=",
                "subject": "Release review",
                "start": { "dateTime": "2026-12-22T14:00:00.0000000", "timeZone": "Europe/London" },
                "end": { "dateTime": "2026-12-22T15:00:00.0000000", "timeZone": "Europe/London" },
                "responseStatus": { "response": "organizer", "time": "0001-01-01T00:00:00Z" },
                "attendees": [
                    {
                        "type": "required",
                        "status": { "response": "accepted", "time": "2026-12-20T10:00:00Z" },
                        "emailAddress": { "name": "Ada", "address": "ada@example.com" }
                    },
                    {
                        "type": "optional",
                        "status": { "response": "none", "time": "0001-01-01T00:00:00Z" },
                        "emailAddress": { "name": "Grace", "address": "grace@example.com" }
                    }
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let event = get_event_at(
            &test_client(),
            &endpoints::my_event_at(&server.uri(), "AAMk/ab+c="),
        )
        .await
        .unwrap();

        let json = serde_json::to_value(&event).unwrap();
        assert_eq!(json["attendees"][0]["type"], "required");
        assert_eq!(json["attendees"][0]["status"]["response"], "accepted");
        assert_eq!(
            json["attendees"][1]["emailAddress"]["address"],
            "grace@example.com"
        );
    }

    async fn forbidden(access_token: &str) -> String {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/me/calendarView"))
            .respond_with(ResponseTemplate::new(403).set_body_json(serde_json::json!({
                "error": {
                    "code": "ErrorAccessDenied",
                    "message": "Access is denied. Check credentials and try again."
                }
            })))
            .mount(&server)
            .await;

        let (from, to) = range();
        let err = list_events_at(
            &client_with_token(access_token),
            &endpoints::my_calendar_view_at(&server.uri()),
            from,
            to,
            &one_page(50),
        )
        .await
        .unwrap_err();

        assert_eq!(err.exit_code(), 4);
        assert_eq!(err.error_code(), "PERMISSION_DENIED");
        err.to_string()
    }

    #[tokio::test]
    async fn a_403_without_the_scope_says_which_scope_and_how_to_log_in_with_it() {
        let token = jwt_with(serde_json::json!({ "scp": "User.Read Chat.ReadWrite" }));
        let message = forbidden(&token).await;

        assert!(message.contains("ErrorAccessDenied"), "{message}");
        assert!(message.contains("need the delegated Microsoft Graph permission Calendars.Read"));
        // The login replaces the token, so it asks again for every scope this one has.
        assert!(
            message.contains(
                "teams --profile default auth login --scopes \"User.Read Chat.ReadWrite \
                 offline_access Calendars.Read\""
            ),
            "{message}"
        );
        // The general hint for a 403 would only repeat it.
        assert_eq!(message.matches("Hint:").count(), 1, "{message}");
    }

    /// Without the profile, the login would replace another profile's token.
    #[test]
    fn the_login_hint_names_the_profile_in_use() {
        let mut client = client_with_token(&jwt_with(serde_json::json!({ "scp": "User.Read" })));
        client.token.profile = "work".into();
        let err = with_calendar_scope_hint(&client, TeamsError::PermissionDenied("no".into()));
        assert!(
            err.to_string().contains("teams --profile work auth login"),
            "{err}"
        );
    }

    /// `Calendars.ReadBasic` leaves out fields these commands print.
    #[tokio::test]
    async fn a_403_with_only_the_basic_calendar_scope_still_names_the_full_one() {
        let token = jwt_with(serde_json::json!({ "scp": "User.Read Calendars.ReadBasic" }));
        let message = forbidden(&token).await;
        assert!(message.contains("calendar commands need"), "{message}");
    }

    /// The mocks answer with every field whatever was asked for, so a field dropped from
    /// `$select` would otherwise go unnoticed.
    #[test]
    fn the_requests_ask_for_the_fields_the_commands_read() {
        let listed = [
            "id",
            "subject",
            "start",
            "end",
            "isAllDay",
            "showAs",
            "responseStatus",
            "isCancelled",
            "isOrganizer",
            "isOnlineMeeting",
            "onlineMeeting",
            "organizer",
            "location",
        ];
        for select in [LIST_SELECT, GET_SELECT] {
            for field in listed {
                assert!(select.split(',').any(|f| f == field), "{field}: {select}");
            }
        }
        for field in ["attendees", "bodyPreview"] {
            assert!(GET_SELECT.split(',').any(|f| f == field), "{field}");
        }
    }

    #[test]
    fn the_login_hint_keeps_the_scopes_recorded_with_an_unreadable_token() {
        let mut client = client_with_token("opaque-token");
        client.token.scope = Some("User.Read Files.Read.All".into());
        let err = with_calendar_scope_hint(&client, TeamsError::PermissionDenied("no".into()));
        assert!(
            err.to_string()
                .contains("\"User.Read Files.Read.All offline_access Calendars.Read\""),
            "{err}"
        );
    }

    /// A token the CLI cannot read (opaque, or from `TEAMS_CLI_ACCESS_TOKEN`) most likely lacks
    /// the scope too.
    #[tokio::test]
    async fn a_403_with_an_unreadable_token_still_names_the_scope() {
        let message = forbidden("opaque-token").await;
        assert!(message.contains("Calendars.Read"), "{message}");
        assert!(
            message.contains(&format!(
                "--scopes \"{DEFAULT_DELEGATED_SCOPES} Calendars.Read\""
            )),
            "{message}"
        );
    }

    /// With the scope already granted, the refusal has another cause and logging in again would
    /// not help.
    #[tokio::test]
    async fn a_403_with_the_scope_granted_gets_no_login_hint() {
        for scp in ["User.Read Calendars.Read", "Calendars.ReadWrite"] {
            let message = forbidden(&jwt_with(serde_json::json!({ "scp": scp }))).await;
            assert!(
                !message.contains("calendar commands need"),
                "{scp}: {message}"
            );
        }
    }

    #[tokio::test]
    async fn a_403_for_an_app_only_token_does_not_suggest_a_scope_login() {
        let token = jwt_with(serde_json::json!({ "roles": ["Calendars.Read"] }));
        let message = forbidden(&token).await;
        assert!(message.contains("sign in as a user"), "{message}");
        assert!(!message.contains("auth login --scopes"), "{message}");
    }

    /// The docs spell out the login the hint gives; a change to the default scopes must reach
    /// them, or following the docs would drop a scope the other commands need.
    #[test]
    fn the_documented_login_carries_the_default_scopes_and_the_calendar_scope() {
        let login =
            format!("teams auth login --scopes \"{DEFAULT_DELEGATED_SCOPES} {CALENDAR_SCOPE}\"");
        for doc in ["README.md", "docs/auth.md"] {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(doc);
            let text = std::fs::read_to_string(&path).unwrap();
            assert!(text.contains(&login), "{doc} lacks `{login}`");
        }
    }

    #[tokio::test]
    async fn other_errors_pass_through_unchanged() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/me/events/missing"))
            .respond_with(ResponseTemplate::new(404).set_body_string("ErrorItemNotFound"))
            .mount(&server)
            .await;

        let err = get_event_at(
            &test_client(),
            &endpoints::my_event_at(&server.uri(), "missing"),
        )
        .await
        .unwrap_err();
        assert_eq!(err.exit_code(), 5);
        assert!(!err.to_string().contains("Calendars.Read"));
    }
}
