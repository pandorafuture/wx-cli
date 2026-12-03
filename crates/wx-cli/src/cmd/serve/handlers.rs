use std::convert::Infallible;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::rejection::QueryRejection;
use axum::extract::{Query, RawQuery, Request, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::IntoResponse;
use axum::Json;
use serde::Deserialize;
use serde_json::json;
use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::StreamExt;

use crate::cmd::server::types::{RuntimeAccountState, ServerHealthPayload};
use crate::cmd::thin_client::SERVER_CAPABILITIES;
use crate::output::JsonEnvelope;
use crate::schema::{enrich_message, enrich_session, project_message_items};
use crate::search_core::{
    native_search, parse_chat_type, resolve_search_contacts, scan_search, CountBy, SearchOutput,
    SearchRequest,
};
use crate::timeline::{collect_timeline, resolve_timeline_bounds, TimelineOptions};
use crate::timespec::{self, TimeBound};
use crate::visibility_projection::{project_contacts_envelope, project_sessions_envelope_enriched};

use super::error::ServeError;
use super::event::SseEvent;
use super::media::{self, MediaRequest};
use super::state::AppState;

fn default_limit() -> usize {
    20
}

fn default_order() -> String {
    "desc".to_string()
}

fn parse_order(s: &str) -> wx_db::SortOrder {
    match s.to_lowercase().as_str() {
        "asc" => wx_db::SortOrder::Asc,
        _ => wx_db::SortOrder::Desc,
    }
}

pub async fn handler_health(
    State(state): State<Arc<AppState>>,
) -> Result<impl IntoResponse, ServeError> {
    Ok(Json(ServerHealthPayload {
        ready: state.ready.load(Ordering::Acquire),
        worker_id: state.worker_id.clone(),
        cli_version: state.cli_version.clone(),
        current_account: RuntimeAccountState {
            wxid: state.current_account.wxid.clone(),
            name: state.current_account.name.clone(),
        },
        capabilities: SERVER_CAPABILITIES.iter().map(|c| c.to_string()).collect(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn health_payload_can_include_current_account_metadata() {
        let payload = serde_json::to_value(ServerHealthPayload {
            ready: true,
            worker_id: "worker-123".to_string(),
            cli_version: "1.2.3 (abc1234 2026-03-25)".to_string(),
            current_account: RuntimeAccountState {
                wxid: "wxid_me".to_string(),
                name: "Me".to_string(),
            },
            capabilities: vec!["search_filters".to_string()],
        })
        .unwrap();

        assert_eq!(
            payload.get("capabilities"),
            Some(&serde_json::json!(["search_filters"]))
        );

        assert_eq!(payload.get("ready"), Some(&Value::Bool(true)));
        assert_eq!(
            payload.get("worker_id"),
            Some(&Value::String("worker-123".to_string()))
        );
        assert_eq!(
            payload.get("cli_version"),
            Some(&Value::String("1.2.3 (abc1234 2026-03-25)".to_string()))
        );
        assert_eq!(
            payload.get("current_account").and_then(Value::as_object),
            Some(&serde_json::Map::from_iter([
                ("wxid".to_string(), Value::String("wxid_me".to_string())),
                ("name".to_string(), Value::String("Me".to_string())),
            ]))
        );
    }

    fn parse(raw: &str) -> Result<SearchParams, String> {
        parse_search_params(raw, &chrono::Local::now())
    }

    #[test]
    fn search_params_keep_legacy_defaults() {
        let params = parse("q=hello").unwrap();
        assert_eq!(params.q, "hello");
        assert_eq!((params.limit, params.offset), (20, 0));
        assert_eq!((params.since, params.until), (None, None));
        assert!(params.in_chats.is_empty() && params.from.is_empty());
        assert!(!params.from_me);
        assert_eq!(params.chat_type, None);
        assert_eq!(params.order, wx_db::SortOrder::Desc);
        assert_eq!(params.count_by, None);
    }

    #[test]
    fn search_params_parse_all_filters() {
        let params = parse(
            "q=%E5%91%A8%E6%9C%AB&limit=5&offset=10&since=100&until=200&in=team%40chatroom\
             &in=Alice&from=Bob&chat_type=group&order=asc&count_by=talker",
        )
        .unwrap();
        assert_eq!(params.q, "周末");
        assert_eq!((params.limit, params.offset), (5, 10));
        assert_eq!((params.since, params.until), (Some(100), Some(200)));
        assert_eq!(params.in_chats, vec!["team@chatroom", "Alice"]);
        assert_eq!(params.from, vec!["Bob"]);
        assert_eq!(params.chat_type, Some(wx_db::ChatType::Group));
        assert_eq!(params.order, wx_db::SortOrder::Asc);
        assert_eq!(params.count_by, Some(CountBy::Talker));

        assert!(parse("q=x&from_me=1").unwrap().from_me);
        assert!(parse("q=x&from_me=true").unwrap().from_me);
        assert!(!parse("q=x&from_me=0").unwrap().from_me);
    }

    #[test]
    fn search_params_accept_human_time_forms() {
        let now = chrono::Local::now();
        let params = parse_search_params("q=x&since=30d&until=2026-12-01T08:00", &now).unwrap();
        assert_eq!(params.since, Some(now.timestamp() - 30 * 86_400));
        assert_eq!(
            params.until,
            Some(timespec::parse_time_spec("2026-12-01T08:00", TimeBound::Until, &now).unwrap())
        );
    }

    #[test]
    fn search_params_reject_unknown_and_invalid_values() {
        let cases = [
            ("q=x&sinse=1", "unknown parameter: sinse"),
            ("q=x&show_hidden=1", "unknown parameter: show_hidden"),
            ("limit=5", "missing required parameter: q"),
            ("q=x&q=y", "duplicate parameter: q"),
            ("q=x&limit=abc", "invalid limit"),
            ("q=x&offset=-1", "invalid offset"),
            ("q=x&since=soon", "since: invalid time"),
            (
                "q=x&since=200&until=100",
                "since must be less than or equal to until",
            ),
            ("q=x&chat_type=channel", "invalid chat_type"),
            ("q=x&order=newest", "invalid order"),
            ("q=x&count_by=sender", "invalid count_by"),
            ("q=x&from_me=yes", "invalid from_me"),
            (
                "q=x&from=Bob&from_me=1",
                "from and from_me cannot be combined",
            ),
            ("q=x&in=", "in must not be empty"),
        ];
        for (raw, expected) in cases {
            match parse(raw) {
                Ok(_) => panic!("{raw} should be rejected"),
                Err(err) => assert!(err.contains(expected), "{raw}: {err}"),
            }
        }
    }

    #[test]
    fn timeline_chat_type_is_validated() {
        assert_eq!(parse_optional_chat_type(None), Ok(None));
        assert_eq!(
            parse_optional_chat_type(Some("private")),
            Ok(Some(wx_db::ChatType::Private))
        );
        assert!(parse_optional_chat_type(Some("everyone")).is_err());
    }
}

/// Turn axum's plain-text query rejection into the JSON 400 used by every other error.
fn query_params<T>(result: Result<Query<T>, QueryRejection>) -> Result<T, ServeError> {
    result
        .map(|Query(params)| params)
        .map_err(|rejection| ServeError::InvalidParam(rejection.body_text()))
}

fn parse_optional_chat_type(value: Option<&str>) -> Result<Option<wx_db::ChatType>, String> {
    match value {
        None => Ok(None),
        Some(raw) => parse_chat_type(raw)
            .map(Some)
            .ok_or_else(|| format!("invalid chat_type \"{raw}\": expected private or group")),
    }
}

#[derive(Deserialize)]
pub struct MediaParams {
    server_id: Option<i64>,
    talker: Option<String>,
    format: Option<String>,
}

pub async fn handler_media(
    State(state): State<Arc<AppState>>,
    Query(params): Query<MediaParams>,
    request: Request,
) -> Result<axum::response::Response, ServeError> {
    let server_id = params
        .server_id
        .ok_or_else(|| ServeError::InvalidParam("missing required parameter: server_id".into()))?;
    let talker = params
        .talker
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| ServeError::InvalidParam("missing required parameter: talker".into()))?;
    let format = media::MediaFormat::parse(params.format.as_deref())?;

    media::serve_media(
        state,
        MediaRequest {
            server_id,
            talker,
            format,
        },
        request,
    )
    .await
}

// ---------------------------------------------------------------------------
// Sessions
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
pub struct SessionParams {
    #[serde(default = "default_limit")]
    limit: usize,
    #[serde(default)]
    offset: usize,
    #[serde(default = "default_order")]
    order: String,
    show_hidden: Option<String>,
}

pub async fn handler_sessions(
    State(state): State<Arc<AppState>>,
    Query(params): Query<SessionParams>,
) -> Result<impl IntoResponse, ServeError> {
    let db = Arc::clone(&state.db);
    let resolver = Arc::clone(&state.resolver);
    let visibility = Arc::clone(&state.visibility);
    let self_wxid = state.self_wxid.clone();
    let limit = wx_db::effective_limit(params.limit);
    let offset = params.offset;
    let order = parse_order(&params.order);
    let show_hidden = matches!(params.show_hidden.as_deref(), Some("1") | Some("true"));

    let result = tokio::task::spawn_blocking(move || {
        let guard = db.lock().map_err(|e| ServeError::Internal(e.to_string()))?;
        let result = guard
            .query_sessions(
                &wx_db::SessionQuery::new()
                    .limit(wx_db::MAX_QUERY_LIMIT)
                    .offset(0)
                    .order(order),
            )
            .map_err(|e| ServeError::Db(e.to_string()))?;

        let envelope = JsonEnvelope::from_query_result(result, limit, offset, |s| {
            enrich_session(s, &self_wxid, &resolver, None)
        });
        Ok::<_, ServeError>(project_sessions_envelope_enriched(
            envelope.items,
            &visibility,
            limit,
            offset,
            &envelope.stats,
            show_hidden,
        ))
    })
    .await
    .map_err(|e| ServeError::Internal(e.to_string()))??;

    Ok(Json(result))
}

// ---------------------------------------------------------------------------
// Contacts
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
pub struct ContactParams {
    search: Option<String>,
    #[serde(default = "default_limit")]
    limit: usize,
    #[serde(default)]
    offset: usize,
    show_hidden: Option<String>,
}

pub async fn handler_contacts(
    State(state): State<Arc<AppState>>,
    Query(params): Query<ContactParams>,
) -> Result<impl IntoResponse, ServeError> {
    let db = Arc::clone(&state.db);
    let visibility = Arc::clone(&state.visibility);
    let limit = wx_db::effective_limit(params.limit);
    let offset = params.offset;
    let search = params.search;
    let show_hidden = matches!(params.show_hidden.as_deref(), Some("1") | Some("true"));

    let result = tokio::task::spawn_blocking(move || {
        let guard = db.lock().map_err(|e| ServeError::Internal(e.to_string()))?;
        let mut query = wx_db::ContactQuery::new()
            .limit(wx_db::MAX_QUERY_LIMIT)
            .offset(0);
        if let Some(kw) = &search {
            query = query.keyword(kw);
        }
        let result = guard
            .query_contacts(&query)
            .map_err(|e| ServeError::Db(e.to_string()))?;

        let envelope = JsonEnvelope::from_query_result(result, wx_db::MAX_QUERY_LIMIT, 0, |c| c);
        Ok::<_, ServeError>(project_contacts_envelope(
            envelope.items,
            &visibility,
            limit,
            offset,
            &envelope.stats,
            show_hidden,
        ))
    })
    .await
    .map_err(|e| ServeError::Internal(e.to_string()))??;

    Ok(Json(result))
}

// ---------------------------------------------------------------------------
// Messages
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
pub struct MessageParams {
    pub contact: Option<String>,
    #[serde(default = "default_limit")]
    pub limit: usize,
    #[serde(default)]
    pub offset: usize,
    #[serde(default, deserialize_with = "timespec::serde_query::since")]
    pub since: Option<i64>,
    #[serde(default, deserialize_with = "timespec::serde_query::until")]
    pub until: Option<i64>,
    #[serde(rename = "type")]
    pub msg_type: Option<String>,
    #[serde(default = "default_order")]
    pub order: String,
    pub around_sort_seq: Option<i64>,
    pub around_server_id: Option<i64>,
    pub context: Option<usize>,
    pub after_sort_seq: Option<i64>,
    pub show_hidden: Option<String>,
}

pub async fn handler_messages(
    State(state): State<Arc<AppState>>,
    params: Result<Query<MessageParams>, QueryRejection>,
) -> Result<impl IntoResponse, ServeError> {
    let params = query_params(params)?;
    let contact = params
        .contact
        .ok_or_else(|| ServeError::InvalidParam("missing required parameter: contact".into()))?;

    // Anchor mutual exclusion validation
    let anchor_count = [
        params.around_sort_seq.is_some(),
        params.around_server_id.is_some(),
        params.after_sort_seq.is_some(),
    ]
    .iter()
    .filter(|&&b| b)
    .count();
    if anchor_count > 1 {
        return Err(ServeError::InvalidParam(
            "around_sort_seq, around_server_id, and after_sort_seq are mutually exclusive".into(),
        ));
    }
    let has_anchor = anchor_count == 1;

    // Anchor vs time-range mutual exclusion
    if has_anchor && (params.since.is_some() || params.until.is_some()) {
        return Err(ServeError::InvalidParam(
            "anchor parameters cannot be combined with since/until".into(),
        ));
    }

    // Offset must be 0 in anchor mode
    if has_anchor && params.offset != 0 {
        return Err(ServeError::InvalidParam(
            "offset is not supported with anchor queries".into(),
        ));
    }

    let db = Arc::clone(&state.db);
    let resolver = Arc::clone(&state.resolver);
    let visibility = Arc::clone(&state.visibility);
    let self_wxid = state.self_wxid.clone();
    let limit = wx_db::effective_limit(params.limit);
    let offset = params.offset;
    let order = parse_order(&params.order);
    let contact = contact.clone();
    let since = params.since;
    let until = params.until;
    let msg_type = params.msg_type.clone();
    let around_sort_seq = params.around_sort_seq;
    let around_server_id = params.around_server_id;
    let after_sort_seq = params.after_sort_seq;
    let context = params.context;
    let show_hidden = matches!(params.show_hidden.as_deref(), Some("1") | Some("true"));

    let result = tokio::task::spawn_blocking(move || {
        let guard = db.lock().map_err(|e| ServeError::Internal(e.to_string()))?;

        // Resolve contact — support wxid direct pass-through and fuzzy match
        let talker = resolve_contact(&contact, &resolver, &guard, Some(&visibility), show_hidden)?;

        let result = if has_anchor {
            let mut query = wx_db::MessageQuery::for_talker(&talker);

            if let Some(seq) = around_sort_seq {
                query = query.around_sort_seq(seq);
            } else if let Some(id) = around_server_id {
                query = query.around_server_id(id);
            } else if let Some(seq) = after_sort_seq {
                query = query.after_sort_seq(seq).limit(limit);
            }

            let has_around = around_sort_seq.is_some() || around_server_id.is_some();
            if has_around {
                if let Some(ctx) = context {
                    query = query.context(ctx);
                }
            }

            if let Some(ref t) = msg_type {
                if let Some(type_val) = wx_db::parse_msg_type(t) {
                    query = query.msg_type(type_val);
                }
            }

            guard
                .query_messages_anchor(&query)
                .map_err(|e| ServeError::Db(e.to_string()))?
        } else {
            let mut query = wx_db::MessageQuery::for_talker(&talker)
                .limit(limit)
                .offset(offset)
                .order(order);
            if let Some(s) = since {
                query = query.since(s);
            }
            if let Some(u) = until {
                query = query.until(u);
            }
            if let Some(ref t) = msg_type {
                if let Some(type_val) = wx_db::parse_msg_type(t) {
                    query = query.msg_type(type_val);
                }
            }

            guard
                .query_messages(&query)
                .map_err(|e| ServeError::Db(e.to_string()))?
        };

        let mut envelope = JsonEnvelope::from_message_query_result(result, limit, offset, |m| {
            enrich_message(m, &self_wxid, &resolver)
        });

        // When limit pushdown was used (non-anchor), total_rows only reflects the
        // scanned window. Use a lightweight COUNT(*) query for accurate DB-level total.
        if !has_anchor {
            let mt_filter = msg_type.as_ref().and_then(|s| wx_db::parse_msg_type(s));
            let db_total = guard.count_messages(
                &talker,
                since.unwrap_or(0),
                until.unwrap_or(i64::MAX),
                mt_filter,
            );
            envelope.paging.total = db_total;
            envelope.paging.has_more = offset + envelope.paging.returned < db_total;
        }

        // Phase 2: sender-level projection
        let projected = project_message_items(envelope.items, &talker, &visibility, show_hidden);
        envelope.paging.returned = projected.len();
        envelope.items = projected;

        Ok::<_, ServeError>(envelope)
    })
    .await
    .map_err(|e| ServeError::Internal(e.to_string()))??;

    Ok(Json(result))
}

// ---------------------------------------------------------------------------
// Timeline — messages across every conversation in one bounded query
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
pub struct TimelineParams {
    /// Lower bound. Default: 24 hours before `until`.
    #[serde(default, deserialize_with = "timespec::serde_query::since")]
    pub since: Option<i64>,
    /// Upper bound. Default: now.
    #[serde(default, deserialize_with = "timespec::serde_query::until")]
    pub until: Option<i64>,
    #[serde(default = "default_limit")]
    pub limit: usize,
    #[serde(default)]
    pub offset: usize,
    #[serde(rename = "type")]
    pub msg_type: Option<String>,
    pub chat_type: Option<String>,
    #[serde(default = "default_order")]
    pub order: String,
    pub show_hidden: Option<String>,
}

/// Read a time-bounded timeline across all conversations in one server request.
///
/// This is intentionally implemented inside the warm server process. Agent memory jobs and
/// archive tools no longer need to launch one CLI process and make one HTTP round-trip for every
/// active conversation.
pub async fn handler_timeline(
    State(state): State<Arc<AppState>>,
    params: Result<Query<TimelineParams>, QueryRejection>,
) -> Result<impl IntoResponse, ServeError> {
    let params = query_params(params)?;
    let (since, until) =
        resolve_timeline_bounds(params.since, params.until, chrono::Utc::now().timestamp())
            .map_err(ServeError::InvalidParam)?;
    let options = TimelineOptions {
        since,
        until,
        limit: wx_db::effective_limit(params.limit),
        offset: params.offset,
        order: parse_order(&params.order),
        msg_type: params.msg_type.as_deref().and_then(wx_db::parse_msg_type),
        chat_type: parse_optional_chat_type(params.chat_type.as_deref())
            .map_err(ServeError::InvalidParam)?,
        show_hidden: matches!(params.show_hidden.as_deref(), Some("1") | Some("true")),
    };
    let db = Arc::clone(&state.db);
    let resolver = Arc::clone(&state.resolver);
    let visibility = Arc::clone(&state.visibility);
    let self_wxid = state.self_wxid.clone();

    let result = tokio::task::spawn_blocking(move || {
        let guard = db.lock().map_err(|e| ServeError::Internal(e.to_string()))?;
        collect_timeline(&guard, &resolver, &visibility, &self_wxid, &options)
            .map_err(|e| ServeError::Db(e.to_string()))
    })
    .await
    .map_err(|e| ServeError::Internal(e.to_string()))??;

    Ok(Json(result))
}

// ---------------------------------------------------------------------------
// Search
// ---------------------------------------------------------------------------

/// Query parameters of `GET /api/v1/search`.
///
/// Parsed by hand (instead of `Query<T>`) so that `in` / `from` can repeat and
/// unknown or malformed parameters are rejected rather than silently ignored.
#[derive(Debug)]
pub(crate) struct SearchParams {
    q: String,
    limit: usize,
    offset: usize,
    since: Option<i64>,
    until: Option<i64>,
    /// Conversations to search (contact names or wxids, resolved later).
    in_chats: Vec<String>,
    /// Senders to match (contact names or wxids, resolved later).
    from: Vec<String>,
    from_me: bool,
    chat_type: Option<wx_db::ChatType>,
    order: wx_db::SortOrder,
    count_by: Option<CountBy>,
}

pub(crate) fn parse_search_params<Tz: chrono::TimeZone>(
    raw: &str,
    now: &chrono::DateTime<Tz>,
) -> Result<SearchParams, String> {
    let mut q: Option<String> = None;
    let mut params = SearchParams {
        q: String::new(),
        limit: default_limit(),
        offset: 0,
        since: None,
        until: None,
        in_chats: Vec::new(),
        from: Vec::new(),
        from_me: false,
        chat_type: None,
        order: wx_db::SortOrder::Desc,
        count_by: None,
    };
    let mut seen: Vec<String> = Vec::new();

    for (key, value) in url::form_urlencoded::parse(raw.as_bytes()) {
        let repeatable = matches!(key.as_ref(), "in" | "from");
        if !repeatable {
            if seen.iter().any(|k| k == key.as_ref()) {
                return Err(format!("duplicate parameter: {key}"));
            }
            seen.push(key.to_string());
        }
        match key.as_ref() {
            "q" => q = Some(value.into_owned()),
            "limit" => {
                params.limit = value
                    .parse()
                    .map_err(|_| format!("invalid limit \"{value}\": expected a number"))?
            }
            "offset" => {
                params.offset = value
                    .parse()
                    .map_err(|_| format!("invalid offset \"{value}\": expected a number"))?
            }
            "since" => {
                params.since = Some(
                    timespec::parse_time_spec(&value, TimeBound::Since, now)
                        .map_err(|err| format!("since: {err}"))?,
                )
            }
            "until" => {
                params.until = Some(
                    timespec::parse_time_spec(&value, TimeBound::Until, now)
                        .map_err(|err| format!("until: {err}"))?,
                )
            }
            "in" | "from" => {
                if value.trim().is_empty() {
                    return Err(format!("{key} must not be empty"));
                }
                if key == "in" {
                    params.in_chats.push(value.into_owned());
                } else {
                    params.from.push(value.into_owned());
                }
            }
            "from_me" => {
                params.from_me = match value.as_ref() {
                    "1" | "true" => true,
                    "0" | "false" => false,
                    other => {
                        return Err(format!(
                            "invalid from_me \"{other}\": expected 1, true, 0, or false"
                        ))
                    }
                }
            }
            "chat_type" => params.chat_type = parse_optional_chat_type(Some(&value))?,
            "order" => {
                params.order = match value.as_ref() {
                    "asc" => wx_db::SortOrder::Asc,
                    "desc" => wx_db::SortOrder::Desc,
                    other => {
                        return Err(format!("invalid order \"{other}\": expected asc or desc"))
                    }
                }
            }
            "count_by" => {
                params.count_by = Some(
                    CountBy::parse(&value)
                        .ok_or_else(|| format!("invalid count_by \"{value}\": expected talker"))?,
                )
            }
            other => {
                return Err(format!(
                    "unknown parameter: {other} (supported: q, limit, offset, since, until, in, \
                     from, from_me, chat_type, order, count_by)"
                ))
            }
        }
    }

    params.q = q.ok_or_else(|| "missing required parameter: q".to_string())?;
    if params.from_me && !params.from.is_empty() {
        return Err("from and from_me cannot be combined".to_string());
    }
    if let (Some(since), Some(until)) = (params.since, params.until) {
        if since > until {
            return Err("since must be less than or equal to until".to_string());
        }
    }
    Ok(params)
}

pub async fn handler_search(
    State(state): State<Arc<AppState>>,
    RawQuery(raw): RawQuery,
) -> Result<impl IntoResponse, ServeError> {
    let search_start = std::time::Instant::now();
    let params = parse_search_params(raw.as_deref().unwrap_or(""), &chrono::Local::now())
        .map_err(ServeError::InvalidParam)?;
    let resolver = Arc::clone(&state.resolver);
    let self_wxid = state.self_wxid.clone();

    // Resolve `in` / `from` names to wxids. Only this step needs the main DB lock, and only
    // when a name filter is present.
    let (talkers, senders) = if params.in_chats.is_empty() && params.from.is_empty() {
        (Vec::new(), Vec::new())
    } else {
        let db = Arc::clone(&state.db);
        let resolver = Arc::clone(&resolver);
        let visibility = Arc::clone(&state.visibility);
        let in_chats = params.in_chats.clone();
        let from = params.from.clone();
        tokio::task::spawn_blocking(move || {
            let guard = db.lock().map_err(|e| ServeError::Internal(e.to_string()))?;
            let talkers = resolve_search_contacts(&in_chats, &resolver, &guard, &visibility)
                .map_err(ServeError::InvalidParam)?;
            let senders = resolve_search_contacts(&from, &resolver, &guard, &visibility)
                .map_err(ServeError::InvalidParam)?;
            Ok::<_, ServeError>((talkers, senders))
        })
        .await
        .map_err(|e| ServeError::Internal(e.to_string()))??
    };

    let req = Arc::new(SearchRequest {
        keyword: params.q,
        filter: wx_db::SearchFilter {
            since: params.since,
            until: params.until,
            talkers,
            senders: if params.from_me {
                vec![self_wxid.clone()]
            } else {
                senders
            },
            chat_type: params.chat_type,
            order: params.order,
        },
        limit: wx_db::effective_limit(params.limit),
        offset: params.offset,
        count_by: params.count_by,
    });

    // Phase 1: Try native FTS using the independent connection (NO main DB lock).
    if let Some(fts_mutex) = state.fts_conn.clone() {
        let req = Arc::clone(&req);
        let resolver = Arc::clone(&resolver);
        let self_wxid = self_wxid.clone();
        let state_arc = Arc::clone(&state);

        let native: Result<Option<SearchOutput>, ServeError> =
            tokio::task::spawn_blocking(move || {
                let fts_guard = fts_mutex
                    .lock()
                    .map_err(|e: std::sync::PoisonError<_>| ServeError::Internal(e.to_string()))?;
                // Lazy-init name2id cache with proper error propagation.
                let name2id = {
                    let mut cache_guard = state_arc.name2id_cache.lock().map_err(
                        |e: std::sync::PoisonError<_>| ServeError::Internal(e.to_string()),
                    )?;
                    match cache_guard.as_ref() {
                        Some(map) => map.clone(),
                        None => {
                            let loaded = wx_db::native_fts::load_name2id(&fts_guard)
                                .map_err(|e| ServeError::Db(e.to_string()))?;
                            *cache_guard = Some(loaded.clone());
                            loaded
                        }
                    }
                };
                match native_search(
                    &fts_guard,
                    Some(&name2id),
                    &req,
                    &self_wxid,
                    &resolver,
                    &search_start,
                ) {
                    Ok(output) => Ok(Some(output)),
                    Err(e) => {
                        eprintln!("warn: native FTS search failed, falling back to scan: {e}");
                        Ok(None)
                    }
                }
            })
            .await
            .map_err(|e| ServeError::Internal(e.to_string()))?;

        // Any failure here (including name2id load errors) falls through to phase 2.
        if let Ok(Some(output)) = native {
            return Ok(Json(output));
        }
    }

    // Phase 2: Scan fallback — requires main DB lock.
    let db = Arc::clone(&state.db);
    let result = tokio::task::spawn_blocking(move || {
        let mut guard = db.lock().map_err(|e| ServeError::Internal(e.to_string()))?;

        // Try native FTS first using pooled connection.
        // On failure: reopen FTS connection and retry once before falling back to scan.
        let pooled_search = |guard: &wx_db::WechatDb| {
            guard
                .pool()
                .and_then(|pool| pool.fts_conn())
                .map(|fts_conn| {
                    native_search(fts_conn, None, &req, &self_wxid, &resolver, &search_start)
                })
        };

        let native_result: Option<SearchOutput> = match pooled_search(&guard) {
            Some(Ok(output)) => Some(output),
            Some(Err(e)) => {
                // FTS query failed — attempt reopen + retry
                eprintln!("warn: native FTS search failed, attempting reopen: {e}");
                match guard.reopen_fts() {
                    Ok(()) => match pooled_search(&guard) {
                        Some(Ok(output)) => Some(output),
                        Some(Err(e2)) => {
                            eprintln!(
                                "warn: native FTS search failed after reopen, \
                                 falling back to scan: {e2}"
                            );
                            None
                        }
                        None => None,
                    },
                    Err(reopen_err) => {
                        eprintln!("warn: FTS reopen failed, falling back to scan: {reopen_err}");
                        None
                    }
                }
            }
            // No pool or no fts_conn — skip directly to scan fallback
            None => None,
        };

        match native_result {
            Some(output) => Ok(output),
            None => scan_search(&guard, &req, &self_wxid, &resolver, &search_start)
                .map_err(|e| ServeError::Db(e.to_string())),
        }
    })
    .await
    .map_err(|e| ServeError::Internal(e.to_string()))??;

    Ok(Json(result))
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn resolve_contact(
    contact: &str,
    resolver: &wx_context::ContactResolver,
    db: &wx_db::WechatDb,
    visibility: Option<&wx_context::VisibilityIndex>,
    show_hidden: bool,
) -> Result<String, ServeError> {
    use crate::contact_id::{resolve_contact_id, ContactResolveError};

    match resolve_contact_id(contact, resolver, db, visibility, show_hidden) {
        Ok(resolved) => Ok(resolved.wxid),
        Err(ContactResolveError::NotFound(msg)) | Err(ContactResolveError::Hidden(msg)) => {
            Err(ServeError::InvalidParam(msg))
        }
        Err(ContactResolveError::Ambiguous(msg)) => Err(ServeError::InvalidParam(msg)),
    }
}

// ---------------------------------------------------------------------------
// SSE
// ---------------------------------------------------------------------------

pub async fn handler_sse(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    if !state.ready.load(Ordering::Acquire) {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "bridge initializing, SSE not ready"})),
        )
            .into_response();
    }

    let rx = state.broadcast_tx.subscribe();
    let shutdown = state.shutdown.clone();
    let base = BroadcastStream::new(rx).filter_map(|result| match result {
        Ok(event) => {
            let json = serde_json::to_string(event.as_ref()).ok()?;
            let event_type = match event.as_ref() {
                SseEvent::Session(_) => "session",
                SseEvent::Message(_) => "message",
                SseEvent::Heartbeat => "heartbeat",
            };
            Some(Ok::<_, Infallible>(
                Event::default().event(event_type).data(json),
            ))
        }
        Err(_) => None, // Lagged — skip
    });
    let stream = futures_util::StreamExt::take_until(base, shutdown.cancelled_owned());
    Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(30)))
        .into_response()
}
