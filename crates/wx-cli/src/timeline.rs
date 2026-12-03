//! Cross-conversation timeline shared by `GET /api/v1/timeline` and `wx-cli timeline`.

use serde::{Deserialize, Serialize};
use wx_context::{ContactResolver, Direction, VisibilityIndex};
use wx_db::{ChatType, DbError, SortOrder, WechatDb};

use crate::output::{JsonEnvelope, PagingMeta, StatsMeta};
use crate::schema::{enrich_message, project_message_items, EnrichedMessage};

/// Window used when `since` is omitted: the 24 hours before `until`.
pub const DEFAULT_TIMELINE_WINDOW_SECS: i64 = 24 * 60 * 60;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TimelineMessage {
    pub sort_seq: i64,
    pub server_id: i64,
    pub msg_type: u32,
    pub sub_type: u32,
    pub sender: String,
    pub talker: String,
    pub talker_display_name: String,
    pub create_time: i64,
    pub status: i32,
    pub sender_display_name: String,
    pub direction: Direction,
    pub snippet: String,
}

impl TimelineMessage {
    fn from_enriched(message: EnrichedMessage, talker_display_name: String) -> Self {
        let EnrichedMessage {
            message,
            sender_display_name,
            direction,
            snippet,
        } = message;
        Self {
            sort_seq: message.sort_seq,
            server_id: message.server_id,
            msg_type: message.msg_type,
            sub_type: message.sub_type,
            sender: message.sender,
            talker: message.talker,
            talker_display_name,
            create_time: message.create_time,
            status: message.status,
            sender_display_name,
            direction,
            snippet,
        }
    }
}

/// Fully resolved timeline request.
#[derive(Clone, Copy, Debug)]
pub struct TimelineOptions {
    /// Inclusive lower bound (Unix seconds).
    pub since: i64,
    /// Inclusive upper bound (Unix seconds).
    pub until: i64,
    pub limit: usize,
    pub offset: usize,
    pub order: SortOrder,
    pub msg_type: Option<u32>,
    pub chat_type: Option<ChatType>,
    pub show_hidden: bool,
}

/// Fill in missing bounds: `until` defaults to `now`, `since` to 24 hours before `until`.
pub fn resolve_timeline_bounds(
    since: Option<i64>,
    until: Option<i64>,
    now: i64,
) -> Result<(i64, i64), String> {
    let until = until.unwrap_or(now);
    let since = since.unwrap_or_else(|| until.saturating_sub(DEFAULT_TIMELINE_WINDOW_SECS));
    if since > until {
        return Err("since must be less than or equal to until".to_string());
    }
    Ok((since, until))
}

fn sort_timeline_messages(messages: &mut [TimelineMessage], order: SortOrder) {
    match order {
        SortOrder::Asc => {
            messages.sort_unstable_by_key(|item| (item.create_time, item.sort_seq, item.server_id))
        }
        SortOrder::Desc => messages.sort_unstable_by(|a, b| {
            (b.create_time, b.sort_seq, b.server_id).cmp(&(a.create_time, a.sort_seq, a.server_id))
        }),
    }
}

fn trim_timeline_candidates(
    messages: &mut Vec<TimelineMessage>,
    order: SortOrder,
    keep_limit: usize,
    force: bool,
) {
    if force || messages.len() > keep_limit.saturating_mul(2) {
        sort_timeline_messages(messages, order);
        messages.truncate(keep_limit);
    }
}

/// Read a time-bounded timeline across all conversations.
///
/// Hidden conversations and hidden group senders are dropped unless `show_hidden` is set.
pub fn collect_timeline(
    db: &WechatDb,
    resolver: &ContactResolver,
    visibility: &VisibilityIndex,
    self_wxid: &str,
    options: &TimelineOptions,
) -> Result<JsonEnvelope<TimelineMessage>, DbError> {
    let TimelineOptions {
        since,
        until,
        limit,
        offset,
        order,
        msg_type,
        chat_type,
        show_hidden,
    } = *options;
    let keep_limit = offset.saturating_add(limit);

    let sessions = db.query_sessions(
        &wx_db::SessionQuery::new()
            .limit(wx_db::MAX_QUERY_LIMIT)
            .offset(0),
    )?;

    let mut messages = Vec::new();
    let mut total = 0usize;
    let mut scanned = 0usize;
    let mut skipped = sessions.stats.skipped;
    let mut shard_warnings = Vec::new();

    for session in sessions.items {
        let talker = session.username;
        if !show_hidden && visibility.is_hidden_talker(&talker) {
            continue;
        }
        if chat_type.is_some_and(|ct| ChatType::of(&talker) != ct) {
            continue;
        }

        let talker_display_name = resolver.display_with_id(&talker);
        let mut talker_offset = 0usize;

        loop {
            let mut query = wx_db::MessageQuery::for_talker(&talker)
                .since(since)
                .until(until)
                .limit(wx_db::MAX_QUERY_LIMIT)
                .offset(talker_offset)
                .order(order);
            if let Some(mt) = msg_type {
                query = query.msg_type(mt);
            }

            let page = db.query_messages(&query)?;
            let returned = page.items.len();
            scanned = scanned.saturating_add(page.stats.total_rows);
            skipped = skipped.saturating_add(page.stats.skipped);
            shard_warnings.extend(page.shard_warnings);

            let enriched = page
                .items
                .into_iter()
                .map(|message| enrich_message(message, self_wxid, resolver))
                .collect();
            let projected = project_message_items(enriched, &talker, visibility, show_hidden);
            total = total.saturating_add(projected.len());
            messages.extend(projected.into_iter().map(|message| {
                TimelineMessage::from_enriched(message, talker_display_name.clone())
            }));

            // Retain only the global candidates needed for this page. The common first-page
            // path stays close to 2×limit instead of holding the entire history in memory.
            trim_timeline_candidates(&mut messages, order, keep_limit, false);

            if returned < wx_db::MAX_QUERY_LIMIT {
                break;
            }
            talker_offset = talker_offset.saturating_add(returned);
        }
    }

    trim_timeline_candidates(&mut messages, order, keep_limit, true);
    let start = offset.min(total);
    let items: Vec<_> = messages.into_iter().skip(start).take(limit).collect();
    let returned = items.len();

    Ok(JsonEnvelope {
        items,
        paging: PagingMeta {
            limit,
            offset,
            returned,
            has_more: start + returned < total,
            total,
        },
        stats: StatsMeta {
            scanned,
            skipped,
            elapsed_ms: None,
            shard_warnings,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounds_default_to_the_last_24_hours() {
        let now = 1_000_000;
        assert_eq!(
            resolve_timeline_bounds(None, None, now),
            Ok((now - DEFAULT_TIMELINE_WINDOW_SECS, now))
        );
        // Only `since`: read up to now.
        assert_eq!(resolve_timeline_bounds(Some(10), None, now), Ok((10, now)));
        // Only `until`: the 24 hours leading up to it.
        assert_eq!(
            resolve_timeline_bounds(None, Some(500_000), now),
            Ok((500_000 - DEFAULT_TIMELINE_WINDOW_SECS, 500_000))
        );
        assert_eq!(
            resolve_timeline_bounds(Some(10), Some(20), now),
            Ok((10, 20))
        );
        assert_eq!(
            resolve_timeline_bounds(Some(20), Some(20), now),
            Ok((20, 20))
        );
    }

    #[test]
    fn bounds_reject_inverted_ranges() {
        assert!(resolve_timeline_bounds(Some(20), Some(10), 1_000_000).is_err());
        // `since` in the future with the default `until = now`.
        assert!(resolve_timeline_bounds(Some(2_000_000), None, 1_000_000).is_err());
    }

    fn timeline_message(create_time: i64) -> TimelineMessage {
        TimelineMessage {
            sort_seq: create_time,
            server_id: create_time,
            msg_type: 1,
            sub_type: 0,
            sender: "wxid_other".to_string(),
            talker: "wxid_other".to_string(),
            talker_display_name: "Other".to_string(),
            create_time,
            status: 0,
            sender_display_name: "Other".to_string(),
            direction: Direction::detect("wxid_other", "wxid_me"),
            snippet: create_time.to_string(),
        }
    }

    #[test]
    fn timeline_candidate_trimming_keeps_requested_edge() {
        let source = [5, 1, 3, 2, 4]
            .into_iter()
            .map(timeline_message)
            .collect::<Vec<_>>();

        let mut asc = source.clone();
        trim_timeline_candidates(&mut asc, SortOrder::Asc, 2, false);
        assert_eq!(
            asc.iter().map(|item| item.create_time).collect::<Vec<_>>(),
            vec![1, 2]
        );

        let mut desc = source;
        trim_timeline_candidates(&mut desc, SortOrder::Desc, 2, false);
        assert_eq!(
            desc.iter().map(|item| item.create_time).collect::<Vec<_>>(),
            vec![5, 4]
        );
    }
}
