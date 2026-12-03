//! Message search shared by `GET /api/v1/search` and `wx-cli search`.
//!
//! Two execution paths produce the same output shape and honour the same
//! [`SearchFilter`]: the native WeChat FTS index (filters pushed into SQL) and the
//! per-conversation scan fallback (filters applied while scanning).

use std::collections::HashMap;
use std::time::Instant;

use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use wx_context::{ContactResolver, VisibilityIndex};
use wx_db::{ChatType, DbError, SearchFilter, SortOrder, TalkerHitCount, WechatDb};

use crate::contact_id::resolve_contact_id;
use crate::output::{JsonEnvelope, PagingMeta, StatsMeta};
use crate::schema::{enrich_message_as_hit, enrich_native_fts_hit, SearchHit};

/// Grouping applied to search results instead of returning individual hits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CountBy {
    /// One row per conversation with its hit count.
    Talker,
}

impl CountBy {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "talker" => Some(CountBy::Talker),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            CountBy::Talker => "talker",
        }
    }
}

pub fn parse_chat_type(value: &str) -> Option<ChatType> {
    match value {
        "private" => Some(ChatType::Private),
        "group" => Some(ChatType::Group),
        _ => None,
    }
}

/// A fully resolved search: contact names are already wxids inside `filter`.
#[derive(Clone, Debug)]
pub struct SearchRequest {
    pub keyword: String,
    pub filter: SearchFilter,
    pub limit: usize,
    pub offset: usize,
    pub count_by: Option<CountBy>,
}

/// One conversation in `count_by=talker` output.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TalkerCount {
    pub talker: String,
    pub talker_display_name: String,
    /// `private` or `group`.
    pub chat_type: String,
    /// Number of matching messages in this conversation.
    pub hits: usize,
    /// `create_time` of the most recent matching message.
    pub last_create_time: i64,
}

/// `count_by=talker` response. `paging` counts conversations; `total_hits` counts messages.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TalkerCountEnvelope {
    pub items: Vec<TalkerCount>,
    pub paging: PagingMeta,
    pub stats: StatsMeta,
    pub total_hits: usize,
}

#[derive(Clone, Debug, Serialize)]
#[serde(untagged)]
pub enum SearchOutput {
    Hits(JsonEnvelope<SearchHit>),
    Talkers(TalkerCountEnvelope),
}

impl SearchOutput {
    pub fn stats(&self) -> &StatsMeta {
        match self {
            SearchOutput::Hits(envelope) => &envelope.stats,
            SearchOutput::Talkers(envelope) => &envelope.stats,
        }
    }
}

/// Resolve `--in` / `--from` values to wxids the same way `query <CONTACT>` does.
///
/// Hidden contacts are not resolvable here (search has no `--show-hidden`).
pub fn resolve_search_contacts(
    names: &[String],
    resolver: &ContactResolver,
    db: &WechatDb,
    visibility: &VisibilityIndex,
) -> Result<Vec<String>, String> {
    let mut wxids: Vec<String> = Vec::new();
    for name in names {
        let resolved = resolve_contact_id(name, resolver, db, Some(visibility), false)
            .map_err(|err| err.to_string())?;
        if !wxids.contains(&resolved.wxid) {
            wxids.push(resolved.wxid);
        }
    }
    Ok(wxids)
}

fn stats(started: &Instant, scanned: usize, skipped: usize) -> StatsMeta {
    StatsMeta {
        scanned,
        skipped,
        elapsed_ms: Some(started.elapsed().as_millis() as u64),
        shard_warnings: Vec::new(),
    }
}

fn talker_output(
    req: &SearchRequest,
    page: Vec<TalkerHitCount>,
    total_talkers: usize,
    total_hits: usize,
    stats: StatsMeta,
    resolver: &ContactResolver,
) -> SearchOutput {
    let items: Vec<TalkerCount> = page
        .into_iter()
        .map(|item| TalkerCount {
            talker_display_name: resolver.display_with_id(&item.talker),
            chat_type: ChatType::of(&item.talker).as_str().to_string(),
            talker: item.talker,
            hits: item.hits,
            last_create_time: item.last_create_time,
        })
        .collect();
    let returned = items.len();
    SearchOutput::Talkers(TalkerCountEnvelope {
        items,
        paging: PagingMeta {
            limit: req.limit,
            offset: req.offset,
            returned,
            has_more: req.offset + returned < total_talkers,
            total: total_talkers,
        },
        stats,
        total_hits,
    })
}

fn hits_output(
    req: &SearchRequest,
    items: Vec<SearchHit>,
    total_hits: usize,
    stats: StatsMeta,
) -> SearchOutput {
    let returned = items.len();
    SearchOutput::Hits(JsonEnvelope {
        items,
        paging: PagingMeta {
            limit: req.limit,
            offset: req.offset,
            returned,
            has_more: req.offset + returned < total_hits,
            total: total_hits,
        },
        stats,
    })
}

/// Search through WeChat's own `message_fts.db`.
///
/// `conn` must have the MMFts tokenizer registered.
pub fn native_search(
    conn: &Connection,
    name2id: Option<&HashMap<i64, String>>,
    req: &SearchRequest,
    self_wxid: &str,
    resolver: &ContactResolver,
    started: &Instant,
) -> Result<SearchOutput, DbError> {
    match req.count_by {
        Some(CountBy::Talker) => {
            let result = wx_db::native_fts::count_message_fts_by_talker(
                conn,
                &req.keyword,
                &req.filter,
                req.limit,
                req.offset,
                name2id,
            )?;
            Ok(talker_output(
                req,
                result.items,
                result.total_talkers,
                result.total_hits,
                stats(started, 0, 0),
                resolver,
            ))
        }
        None => {
            let result = wx_db::native_fts::search_message_fts_filtered(
                conn,
                &req.keyword,
                &req.filter,
                req.limit,
                req.offset,
                name2id,
            )?;
            let items = result
                .hits
                .into_iter()
                .map(|hit| enrich_native_fts_hit(hit, self_wxid, resolver))
                .collect();
            Ok(hits_output(
                req,
                items,
                result.total_hits,
                stats(started, 0, 0),
            ))
        }
    }
}

/// Conversations the scan fallback has to visit for this request.
fn scan_talkers(db: &WechatDb, filter: &SearchFilter) -> Result<Vec<String>, DbError> {
    if !filter.talkers.is_empty() {
        // Explicit conversations: no need to walk the session list (this also covers
        // conversations that no longer have a session row).
        return Ok(filter
            .talkers
            .iter()
            .filter(|talker| filter.matches_talker(talker))
            .cloned()
            .collect());
    }

    // Paginate through ALL sessions so we never miss conversations.
    let mut talkers = Vec::new();
    let mut sess_offset = 0;
    loop {
        let page = db.query_sessions(
            &wx_db::SessionQuery::new()
                .limit(wx_db::MAX_QUERY_LIMIT)
                .offset(sess_offset),
        )?;
        if page.items.is_empty() {
            break;
        }
        sess_offset += page.items.len();
        let done = sess_offset >= page.stats.total_rows;
        talkers.extend(
            page.items
                .into_iter()
                .map(|session| session.username)
                .filter(|talker| filter.matches_talker(talker)),
        );
        if done {
            break;
        }
    }
    Ok(talkers)
}

/// Scan fallback: per-conversation keyword query, then filter + sort + paginate in memory.
pub fn scan_search(
    db: &WechatDb,
    req: &SearchRequest,
    self_wxid: &str,
    resolver: &ContactResolver,
    started: &Instant,
) -> Result<SearchOutput, DbError> {
    let filter = &req.filter;
    let mut all_hits: Vec<(wx_db::Message, String)> = Vec::new();
    let mut total_scanned: usize = 0;
    let mut total_skipped: usize = 0;
    let mut shard_warnings: Vec<wx_db::ShardWarning> = Vec::new();

    for talker in scan_talkers(db, filter)? {
        // Per-conversation query uses MAX_QUERY_LIMIT (not the user limit).
        let mut query = wx_db::MessageQuery::for_talker(&talker)
            .keyword(&req.keyword)
            .limit(wx_db::MAX_QUERY_LIMIT);
        if let Some(since) = filter.since {
            query = query.since(since);
        }
        if let Some(until) = filter.until {
            query = query.until(until);
        }

        let result = db.query_messages(&query)?;
        total_scanned += result.stats.total_rows;
        total_skipped += result.stats.skipped;
        shard_warnings.extend(result.shard_warnings);
        all_hits.extend(
            result
                .items
                .into_iter()
                .filter(|msg| filter.matches(&talker, &msg.sender, msg.create_time))
                .map(|msg| (msg, talker.clone())),
        );
    }

    let mut stats = stats(started, total_scanned, total_skipped);
    stats.shard_warnings = shard_warnings;

    if req.count_by == Some(CountBy::Talker) {
        let total_hits = all_hits.len();
        let mut counts: HashMap<String, TalkerHitCount> = HashMap::new();
        for (msg, talker) in all_hits {
            let entry = counts
                .entry(talker.clone())
                .or_insert_with(|| TalkerHitCount {
                    talker,
                    hits: 0,
                    last_create_time: msg.create_time,
                });
            entry.hits += 1;
            entry.last_create_time = entry.last_create_time.max(msg.create_time);
        }
        let mut items: Vec<TalkerHitCount> = counts.into_values().collect();
        wx_db::sort_talker_counts(&mut items);
        let total_talkers = items.len();
        let page = items.into_iter().skip(req.offset).take(req.limit).collect();
        return Ok(talker_output(
            req,
            page,
            total_talkers,
            total_hits,
            stats,
            resolver,
        ));
    }

    // Sort by (sort_seq, create_time, server_id) to align with query_messages() stable
    // ordering. server_id provides a unique tie-breaker.
    all_hits.sort_by(|a, b| {
        let ordering =
            a.0.sort_seq
                .cmp(&b.0.sort_seq)
                .then_with(|| a.0.create_time.cmp(&b.0.create_time))
                .then_with(|| a.0.server_id.cmp(&b.0.server_id));
        match filter.order {
            SortOrder::Asc => ordering,
            SortOrder::Desc => ordering.reverse(),
        }
    });

    let total_hits = all_hits.len();
    let items = all_hits
        .into_iter()
        .skip(req.offset)
        .take(req.limit)
        .map(|(msg, talker)| enrich_message_as_hit(msg, talker, self_wxid, resolver))
        .collect();
    Ok(hits_output(req, items, total_hits, stats))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_enumerated_values_strictly() {
        assert_eq!(parse_chat_type("private"), Some(ChatType::Private));
        assert_eq!(parse_chat_type("group"), Some(ChatType::Group));
        assert_eq!(parse_chat_type("Group"), None);
        assert_eq!(CountBy::parse("talker"), Some(CountBy::Talker));
        assert_eq!(CountBy::parse("sender"), None);
    }
}
