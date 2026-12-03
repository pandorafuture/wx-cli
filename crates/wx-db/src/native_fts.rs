use std::collections::HashMap;

use rusqlite::Connection;
use serde::Serialize;

use crate::error::DbError;
use crate::fts::build_fts_query;
use crate::model::{is_group_chat, split_local_type, SortOrder};

// ---------------------------------------------------------------------------
// Public types
// ---------------------------------------------------------------------------

/// The type of content hit (message, contact, or image OCR).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum FtsHitType {
    Message,
    Contact,
    Image,
}

/// A single hit from native FTS search.
#[derive(Debug, Clone, Serialize)]
pub struct NativeFtsHit {
    /// Hit type — always `Message` for Task 3 results.
    pub hit_type: FtsHitType,
    /// Resolved wxid or chatroom identifier, via name2id table.
    pub talker: String,
    /// Resolved wxid of the sender, via name2id table.
    pub sender: String,
    /// Raw message content text (acontent column verbatim).
    pub snippet: String,
    /// Unix seconds creation time.
    pub create_time: i64,
    /// Millisecond sort sequence.
    pub sort_seq: i64,
    /// Message local ID (c1), used as unique tie-breaker for stable pagination.
    pub message_local_id: i64,
    /// Primary message type (lower 32 bits of local_type).
    pub msg_type: u32,
    /// Message sub-type (upper 32 bits of local_type).
    pub sub_type: u32,
    /// Always `0` for native FTS results (breaking change — see plan).
    pub server_id: i64,
}

/// Result of a native FTS search operation.
#[derive(Debug, Clone)]
pub struct NativeFtsResult {
    pub hits: Vec<NativeFtsHit>,
    /// Total matched rows (before limit/offset).
    pub total_hits: usize,
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Load the `name2id` lookup table from the given connection.
///
/// Returns a `HashMap<rowid, username>` for resolving session_id and sender_id.
pub fn load_name2id(conn: &Connection) -> Result<HashMap<i64, String>, DbError> {
    let mut stmt = conn.prepare("SELECT rowid, username FROM name2id")?;
    let mut map = HashMap::new();
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let rowid: i64 = row.get(0)?;
        let username: String = row.get(1)?;
        map.insert(rowid, username);
    }
    Ok(map)
}

// ---------------------------------------------------------------------------
// Search filter
// ---------------------------------------------------------------------------

/// Conversation kind used to narrow a search to private chats or group chats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ChatType {
    /// Any conversation that is not a group chat.
    Private,
    /// Group chats (`*@chatroom`).
    Group,
}

impl ChatType {
    /// Classify a talker wxid.
    pub fn of(talker: &str) -> Self {
        if is_group_chat(talker) {
            ChatType::Group
        } else {
            ChatType::Private
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            ChatType::Private => "private",
            ChatType::Group => "group",
        }
    }
}

/// Optional constraints applied to a message search.
///
/// The same filter drives both the native FTS path (pushed down into SQL) and the
/// scan fallback (applied through [`SearchFilter::matches`]), so both paths agree.
#[derive(Debug, Clone, Default)]
pub struct SearchFilter {
    /// Inclusive lower bound on `create_time` (Unix seconds).
    pub since: Option<i64>,
    /// Inclusive upper bound on `create_time` (Unix seconds).
    pub until: Option<i64>,
    /// Restrict to these conversations (talker wxids). Empty = all conversations.
    pub talkers: Vec<String>,
    /// Restrict to these senders (wxids). Empty = all senders.
    pub senders: Vec<String>,
    /// Restrict to private chats or group chats.
    pub chat_type: Option<ChatType>,
    /// Result ordering by time. Default: newest first.
    pub order: SortOrder,
}

impl SearchFilter {
    /// Whether a message with the given talker / sender / time passes this filter.
    pub fn matches(&self, talker: &str, sender: &str, create_time: i64) -> bool {
        self.matches_talker(talker)
            && self.since.is_none_or(|since| create_time >= since)
            && self.until.is_none_or(|until| create_time <= until)
            && (self.senders.is_empty() || self.senders.iter().any(|s| s == sender))
    }

    /// Whether a conversation passes the talker-level part of this filter.
    pub fn matches_talker(&self, talker: &str) -> bool {
        (self.talkers.is_empty() || self.talkers.iter().any(|t| t == talker))
            && self.chat_type.is_none_or(|ct| ChatType::of(talker) == ct)
    }

    /// Build the SQL fragment appended to each shard's `WHERE ... MATCH ?1`.
    ///
    /// Bound values are pushed onto `params` and referenced by explicit `?N`
    /// indices so the same fragment can be repeated for every shard.
    fn sql_clause(&self, params: &mut Vec<rusqlite::types::Value>) -> String {
        use rusqlite::types::Value;

        let mut sql = String::new();
        if let Some(since) = self.since {
            params.push(Value::Integer(since));
            sql.push_str(&format!(" AND create_time >= ?{}", params.len()));
        }
        if let Some(until) = self.until {
            params.push(Value::Integer(until));
            sql.push_str(&format!(" AND create_time <= ?{}", params.len()));
        }
        for (column, names) in [("session_id", &self.talkers), ("sender_id", &self.senders)] {
            if names.is_empty() {
                continue;
            }
            let placeholders: Vec<String> = names
                .iter()
                .map(|name| {
                    params.push(Value::Text(name.clone()));
                    format!("?{}", params.len())
                })
                .collect();
            sql.push_str(&format!(
                " AND {column} IN (SELECT rowid FROM name2id WHERE username IN ({}))",
                placeholders.join(",")
            ));
        }
        match self.chat_type {
            Some(ChatType::Group) => sql.push_str(
                " AND session_id IN (SELECT rowid FROM name2id WHERE username LIKE '%@chatroom')",
            ),
            Some(ChatType::Private) => sql.push_str(
                " AND session_id NOT IN \
                 (SELECT rowid FROM name2id WHERE username LIKE '%@chatroom')",
            ),
            None => {}
        }
        sql
    }
}

/// Per-conversation hit summary produced by [`count_message_fts_by_talker`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TalkerHitCount {
    /// Resolved wxid or chatroom identifier.
    pub talker: String,
    /// Number of matching messages in this conversation.
    pub hits: usize,
    /// `create_time` of the most recent matching message.
    pub last_create_time: i64,
}

/// Result of a per-conversation hit count.
#[derive(Debug, Clone)]
pub struct TalkerCountResult {
    /// Conversations ordered by hits (desc), then most recent hit (desc).
    pub items: Vec<TalkerHitCount>,
    /// Number of conversations with at least one hit (before limit/offset).
    pub total_talkers: usize,
    /// Total matching messages across all conversations.
    pub total_hits: usize,
}

/// Order talker counts by hits (desc), most recent hit (desc), then talker for stability.
pub fn sort_talker_counts(items: &mut [TalkerHitCount]) {
    items.sort_by(|a, b| {
        b.hits
            .cmp(&a.hits)
            .then_with(|| b.last_create_time.cmp(&a.last_create_time))
            .then_with(|| a.talker.cmp(&b.talker))
    });
}

const SHARD_TABLES: [&str; 4] = [
    "message_fts_v4_0",
    "message_fts_v4_1",
    "message_fts_v4_2",
    "message_fts_v4_3",
];

/// `SELECT {columns} FROM shard WHERE shard MATCH ?1 {filter}` across all 4 shards.
fn union_all_shards(columns: &str, filter_sql: &str) -> String {
    SHARD_TABLES
        .iter()
        .map(|table| format!("SELECT {columns} FROM {table} WHERE {table} MATCH ?1{filter_sql}"))
        .collect::<Vec<_>>()
        .join(" UNION ALL ")
}

fn resolve_name(name2id: &HashMap<i64, String>, id: i64) -> String {
    name2id
        .get(&id)
        .cloned()
        .unwrap_or_else(|| format!("unknown:{id}"))
}

// ---------------------------------------------------------------------------
// Message FTS search
// ---------------------------------------------------------------------------

/// Search the native WeChat message FTS database across all 4 shards.
///
/// `conn` must already have `MMFtsTokenizer` registered (via `open_fts_connection`).
///
/// Column layout (named columns in message_fts.db):
/// - acontent        (the text that was indexed)
/// - message_local_id
/// - sort_seq        (milliseconds)
/// - local_type      (encodes msg_type + sub_type)
/// - session_id      (rowid into name2id → talker wxid)
/// - sender_id       (rowid into name2id → sender wxid)
/// - create_time     (Unix seconds)
pub fn search_message_fts(
    conn: &Connection,
    keyword: &str,
    limit: usize,
    offset: usize,
) -> Result<NativeFtsResult, DbError> {
    search_message_fts_with_cache(conn, keyword, limit, offset, None)
}

/// Search the native WeChat message FTS database with an optional pre-loaded name2id cache.
///
/// When `name2id_cache` is `Some`, it is used directly instead of querying the database.
/// This avoids re-loading the name2id table on every search when the caller already has it.
pub fn search_message_fts_with_cache(
    conn: &Connection,
    keyword: &str,
    limit: usize,
    offset: usize,
    name2id_cache: Option<&HashMap<i64, String>>,
) -> Result<NativeFtsResult, DbError> {
    search_message_fts_filtered(
        conn,
        keyword,
        &SearchFilter::default(),
        limit,
        offset,
        name2id_cache,
    )
}

/// Search the native FTS database with time / conversation / sender / chat-type filters.
///
/// All filters are evaluated in SQL, so `total_hits` and pagination reflect the
/// filtered result set.
pub fn search_message_fts_filtered(
    conn: &Connection,
    keyword: &str,
    filter: &SearchFilter,
    limit: usize,
    offset: usize,
    name2id_cache: Option<&HashMap<i64, String>>,
) -> Result<NativeFtsResult, DbError> {
    let fts_query = build_fts_query(keyword);
    if fts_query.is_empty() {
        return Ok(NativeFtsResult {
            hits: Vec::new(),
            total_hits: 0,
        });
    }

    // Use the provided cache or load from the database.
    let owned_name2id;
    let name2id: &HashMap<i64, String> = match name2id_cache {
        Some(cache) => cache,
        None => {
            owned_name2id = load_name2id(conn)?;
            &owned_name2id
        }
    };

    let mut params = vec![rusqlite::types::Value::Text(fts_query)];
    let filter_sql = filter.sql_clause(&mut params);

    // Count total matches
    let count_sql = format!(
        "SELECT count(*) FROM ({})",
        union_all_shards("1", &filter_sql)
    );
    let total_hits: usize = conn.query_row(
        &count_sql,
        rusqlite::params_from_iter(params.iter()),
        |row| row.get::<_, i64>(0),
    )? as usize;

    // Fetch paginated results
    let dir = filter.order.sql_keyword();
    let limit_idx = params.len() + 1;
    let offset_idx = params.len() + 2;
    let union_sql = format!(
        "{} ORDER BY create_time {dir}, sort_seq {dir}, message_local_id {dir} \
         LIMIT ?{limit_idx} OFFSET ?{offset_idx}",
        union_all_shards(
            "acontent, message_local_id, sort_seq, local_type, session_id, sender_id, create_time",
            &filter_sql,
        )
    );
    params.push(rusqlite::types::Value::Integer(limit as i64));
    params.push(rusqlite::types::Value::Integer(offset as i64));

    let mut stmt = conn.prepare(&union_sql)?;
    let hits: Vec<NativeFtsHit> = stmt
        .query_map(rusqlite::params_from_iter(params.iter()), |row| {
            let local_type: i64 = row.get(3)?;
            let (msg_type, sub_type) = split_local_type(local_type);
            Ok(NativeFtsHit {
                hit_type: FtsHitType::Message,
                talker: resolve_name(name2id, row.get(4)?),
                sender: resolve_name(name2id, row.get(5)?),
                snippet: row.get(0)?,
                create_time: row.get(6)?,
                sort_seq: row.get(2)?,
                message_local_id: row.get(1)?,
                msg_type,
                sub_type,
                server_id: 0,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;

    Ok(NativeFtsResult { hits, total_hits })
}

/// Count matching messages per conversation instead of returning the messages.
///
/// Conversations are ordered by hit count (desc), then by their most recent hit (desc).
/// `limit` / `offset` page through conversations. `filter.order` is not used.
pub fn count_message_fts_by_talker(
    conn: &Connection,
    keyword: &str,
    filter: &SearchFilter,
    limit: usize,
    offset: usize,
    name2id_cache: Option<&HashMap<i64, String>>,
) -> Result<TalkerCountResult, DbError> {
    let fts_query = build_fts_query(keyword);
    if fts_query.is_empty() {
        return Ok(TalkerCountResult {
            items: Vec::new(),
            total_talkers: 0,
            total_hits: 0,
        });
    }

    let owned_name2id;
    let name2id: &HashMap<i64, String> = match name2id_cache {
        Some(cache) => cache,
        None => {
            owned_name2id = load_name2id(conn)?;
            &owned_name2id
        }
    };

    let mut params = vec![rusqlite::types::Value::Text(fts_query)];
    let filter_sql = filter.sql_clause(&mut params);
    let sql = format!(
        "SELECT session_id, count(*), max(create_time) FROM ({}) GROUP BY session_id",
        union_all_shards("session_id, create_time", &filter_sql)
    );

    // Group by rowid in SQL, then merge by resolved name: the number of conversations is
    // small, and sorting here keeps the ordering identical to the scan fallback.
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map(rusqlite::params_from_iter(params.iter()), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;

    let mut items: Vec<TalkerHitCount> = rows
        .into_iter()
        .map(|(session_id, hits, last_create_time)| TalkerHitCount {
            talker: resolve_name(name2id, session_id),
            hits: hits as usize,
            last_create_time,
        })
        .collect();
    sort_talker_counts(&mut items);

    let total_talkers = items.len();
    let total_hits = items.iter().map(|item| item.hits).sum();
    let items = items.into_iter().skip(offset).take(limit).collect();

    Ok(TalkerCountResult {
        items,
        total_talkers,
        total_hits,
    })
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    fn open_fts_test_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        // Register the MMFtsTokenizer
        // We need to call register_mm_fts_tokenizer from wx_context, but since
        // wx-db doesn't depend on wx-context, we use the unicode61 tokenizer
        // for unit tests here. The integration test in wx-cli uses the real tokenizer.
        // Use real column names matching message_fts.db schema
        conn.execute_batch(
            "CREATE VIRTUAL TABLE message_fts_v4_0 USING fts5(acontent, message_local_id UNINDEXED, sort_seq UNINDEXED, local_type UNINDEXED, session_id UNINDEXED, sender_id UNINDEXED, create_time UNINDEXED, tokenize='unicode61');
             CREATE VIRTUAL TABLE message_fts_v4_1 USING fts5(acontent, message_local_id UNINDEXED, sort_seq UNINDEXED, local_type UNINDEXED, session_id UNINDEXED, sender_id UNINDEXED, create_time UNINDEXED, tokenize='unicode61');
             CREATE VIRTUAL TABLE message_fts_v4_2 USING fts5(acontent, message_local_id UNINDEXED, sort_seq UNINDEXED, local_type UNINDEXED, session_id UNINDEXED, sender_id UNINDEXED, create_time UNINDEXED, tokenize='unicode61');
             CREATE VIRTUAL TABLE message_fts_v4_3 USING fts5(acontent, message_local_id UNINDEXED, sort_seq UNINDEXED, local_type UNINDEXED, session_id UNINDEXED, sender_id UNINDEXED, create_time UNINDEXED, tokenize='unicode61');
             CREATE TABLE name2id (rowid INTEGER PRIMARY KEY, username TEXT NOT NULL);",
        )
        .unwrap();
        conn
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_row(
        conn: &Connection,
        shard: usize,
        content: &str,
        message_local_id: i64,
        sort_seq: i64,
        local_type: i64,
        session_id: i64,
        sender_id: i64,
        create_time: i64,
    ) {
        let table = format!("message_fts_v4_{shard}");
        conn.execute(
            &format!(
                "INSERT INTO {table}(acontent,message_local_id,sort_seq,local_type,session_id,sender_id,create_time) VALUES(?1,?2,?3,?4,?5,?6,?7)"
            ),
            rusqlite::params![content, message_local_id, sort_seq, local_type, session_id, sender_id, create_time],
        )
        .unwrap();
    }

    // Test 1: load_name2id correctly builds the HashMap using real schema (username column)
    #[test]
    fn load_name2id_basic() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE name2id (rowid INTEGER PRIMARY KEY, username TEXT);
             INSERT INTO name2id VALUES (1, 'wxid_alice');
             INSERT INTO name2id VALUES (2, 'wxid_bob');",
        )
        .unwrap();
        let map = load_name2id(&conn).unwrap();
        assert_eq!(map.get(&1), Some(&"wxid_alice".to_string()));
        assert_eq!(map.get(&2), Some(&"wxid_bob".to_string()));
        assert_eq!(map.len(), 2);
    }

    // Test: load_name2id fails with wrong column name (regression guard for BUG-3)
    #[test]
    fn load_name2id_wrong_column_fails() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE name2id (rowid INTEGER PRIMARY KEY, user_name TEXT);
             INSERT INTO name2id VALUES (1, 'wxid_alice');",
        )
        .unwrap();
        assert!(
            load_name2id(&conn).is_err(),
            "load_name2id should fail when name2id has user_name column instead of username"
        );
    }

    // Test 2: Integration: messages in multiple shards, verify merge + ordering
    #[test]
    fn search_across_shards() {
        let conn = open_fts_test_db();
        // Add name2id entries
        conn.execute_batch(
            "INSERT INTO name2id VALUES (1, 'wxid_alice');
             INSERT INTO name2id VALUES (2, 'wxid_self');",
        )
        .unwrap();

        // Insert rows in different shards
        insert_row(
            &conn,
            0,
            "hello world from shard 0",
            1,
            1000,
            1,
            1,
            2,
            1700000001,
        );
        insert_row(
            &conn,
            1,
            "hello again from shard 1",
            2,
            2000,
            1,
            1,
            2,
            1700000002,
        );
        insert_row(&conn, 2, "goodbye shard 2", 3, 3000, 1, 1, 2, 1700000003);
        insert_row(
            &conn,
            3,
            "hello final shard 3",
            4,
            4000,
            1,
            1,
            2,
            1700000004,
        );

        let result = search_message_fts(&conn, "hello", 10, 0).unwrap();
        assert_eq!(result.total_hits, 3, "should find 3 hello messages");
        assert_eq!(result.hits.len(), 3);
        // Ordered by create_time DESC
        assert!(result.hits[0].create_time >= result.hits[1].create_time);
        assert!(result.hits[1].create_time >= result.hits[2].create_time);
    }

    // Test 3: Empty keyword returns empty results
    #[test]
    fn empty_keyword() {
        let conn = open_fts_test_db();
        let result = search_message_fts(&conn, "", 10, 0).unwrap();
        assert_eq!(result.total_hits, 0);
        assert!(result.hits.is_empty());
    }

    // Test 4: No matches returns 0 hits
    #[test]
    fn no_matches() {
        let conn = open_fts_test_db();
        conn.execute_batch("INSERT INTO name2id VALUES (1, 'wxid_alice');")
            .unwrap();
        insert_row(&conn, 0, "hello world", 1, 1000, 1, 1, 1, 1700000001);

        let result = search_message_fts(&conn, "nonexistent", 10, 0).unwrap();
        assert_eq!(result.total_hits, 0);
        assert!(result.hits.is_empty());
    }

    // Test 5: Pagination: limit/offset work correctly
    #[test]
    fn pagination() {
        let conn = open_fts_test_db();
        conn.execute_batch("INSERT INTO name2id VALUES (1, 'wxid_alice');")
            .unwrap();

        for i in 0..5usize {
            insert_row(
                &conn,
                i % 4,
                "hello message",
                i as i64 + 1, // message_local_id (distinct)
                (i as i64) * 100,
                1,
                1,
                1,
                1700000000 + i as i64,
            );
        }

        // All 5
        let all = search_message_fts(&conn, "hello", 10, 0).unwrap();
        assert_eq!(all.total_hits, 5);
        assert_eq!(all.hits.len(), 5);

        // First 2
        let page1 = search_message_fts(&conn, "hello", 2, 0).unwrap();
        assert_eq!(page1.total_hits, 5);
        assert_eq!(page1.hits.len(), 2);

        // Offset 3, limit 10 → 2 remaining
        let page2 = search_message_fts(&conn, "hello", 10, 3).unwrap();
        assert_eq!(page2.total_hits, 5);
        assert_eq!(page2.hits.len(), 2);
    }

    // name2id resolution
    #[test]
    fn name2id_resolution() {
        let conn = open_fts_test_db();
        conn.execute_batch(
            "INSERT INTO name2id VALUES (10, 'wxid_alice');
             INSERT INTO name2id VALUES (20, 'wxid_bob');",
        )
        .unwrap();
        insert_row(&conn, 0, "hello", 1, 1000, 1, 10, 20, 1700000001);

        let result = search_message_fts(&conn, "hello", 10, 0).unwrap();
        assert_eq!(result.hits.len(), 1);
        assert_eq!(result.hits[0].talker, "wxid_alice");
        assert_eq!(result.hits[0].sender, "wxid_bob");
        assert_eq!(result.hits[0].server_id, 0);
        assert_eq!(result.hits[0].message_local_id, 1);
    }

    // Test: pagination is stable even when (create_time, sort_seq) ties exist
    // Rows with same (c6, c2) but distinct c1 must not appear in both pages.
    #[test]
    fn pagination_stable_with_same_sort_key() {
        let conn = open_fts_test_db();
        conn.execute_batch("INSERT INTO name2id VALUES (1, 'wxid_alice');")
            .unwrap();

        // Insert 6 rows all with the same (create_time=1700000000, sort_seq=1000)
        // but distinct message_local_id (c1) to verify tie-breaker works.
        for mid in 1i64..=6 {
            insert_row(
                &conn,
                ((mid - 1) % 4) as usize,
                "same key message",
                mid,  // message_local_id (distinct tie-breaker)
                1000, // sort_seq (same for all)
                1,
                1,
                1,
                1700000000, // create_time (same for all)
            );
        }

        let page1 = search_message_fts(&conn, "same", 3, 0).unwrap();
        let page2 = search_message_fts(&conn, "same", 3, 3).unwrap();

        assert_eq!(page1.total_hits, 6);
        assert_eq!(page1.hits.len(), 3);
        assert_eq!(page2.total_hits, 6);
        assert_eq!(page2.hits.len(), 3);

        // No overlap: message_local_ids in page1 and page2 must be disjoint
        let ids1: std::collections::HashSet<i64> =
            page1.hits.iter().map(|h| h.message_local_id).collect();
        let ids2: std::collections::HashSet<i64> =
            page2.hits.iter().map(|h| h.message_local_id).collect();
        assert!(
            ids1.is_disjoint(&ids2),
            "Pagination overlap detected! page1={ids1:?}, page2={ids2:?}"
        );
    }

    /// Fixture: alice (private), a group, self; hits spread over time and senders.
    fn filter_fixture() -> Connection {
        let conn = open_fts_test_db();
        conn.execute_batch(
            "INSERT INTO name2id VALUES (1, 'wxid_alice');
             INSERT INTO name2id VALUES (2, 'wxid_self');
             INSERT INTO name2id VALUES (3, 'team@chatroom');
             INSERT INTO name2id VALUES (4, 'wxid_bob');",
        )
        .unwrap();
        // (shard, content, local_id, sort_seq, type, session, sender, time)
        insert_row(&conn, 0, "apple one", 1, 100, 1, 1, 1, 1000); // alice → me
        insert_row(&conn, 1, "apple two", 2, 200, 1, 1, 2, 2000); // me → alice
        insert_row(&conn, 2, "apple three", 3, 300, 1, 3, 4, 3000); // bob in group
        insert_row(&conn, 3, "apple four", 4, 400, 1, 3, 2, 4000); // me in group
        insert_row(&conn, 0, "apple five", 5, 500, 1, 3, 1, 5000); // alice in group
        insert_row(&conn, 1, "banana", 6, 600, 1, 3, 1, 6000); // no match
        conn
    }

    fn filtered_ids(conn: &Connection, filter: &SearchFilter) -> (Vec<i64>, usize) {
        let result = search_message_fts_filtered(conn, "apple", filter, 10, 0, None).unwrap();
        (
            result.hits.iter().map(|h| h.message_local_id).collect(),
            result.total_hits,
        )
    }

    #[test]
    fn filter_time_range_is_inclusive_and_counts_filtered_total() {
        let conn = filter_fixture();
        let filter = SearchFilter {
            since: Some(2000),
            until: Some(4000),
            ..Default::default()
        };
        assert_eq!(filtered_ids(&conn, &filter), (vec![4, 3, 2], 3));
    }

    #[test]
    fn filter_order_asc_reverses_results() {
        let conn = filter_fixture();
        let filter = SearchFilter {
            order: SortOrder::Asc,
            ..Default::default()
        };
        assert_eq!(filtered_ids(&conn, &filter), (vec![1, 2, 3, 4, 5], 5));
    }

    #[test]
    fn filter_by_talker_sender_and_chat_type() {
        let conn = filter_fixture();

        let in_group = SearchFilter {
            talkers: vec!["team@chatroom".into()],
            ..Default::default()
        };
        assert_eq!(filtered_ids(&conn, &in_group), (vec![5, 4, 3], 3));

        let two_talkers = SearchFilter {
            talkers: vec!["team@chatroom".into(), "wxid_alice".into()],
            ..Default::default()
        };
        assert_eq!(filtered_ids(&conn, &two_talkers).1, 5);

        let from_self = SearchFilter {
            senders: vec!["wxid_self".into()],
            ..Default::default()
        };
        assert_eq!(filtered_ids(&conn, &from_self), (vec![4, 2], 2));

        let private = SearchFilter {
            chat_type: Some(ChatType::Private),
            ..Default::default()
        };
        assert_eq!(filtered_ids(&conn, &private), (vec![2, 1], 2));

        let group_from_alice = SearchFilter {
            chat_type: Some(ChatType::Group),
            senders: vec!["wxid_alice".into()],
            ..Default::default()
        };
        assert_eq!(filtered_ids(&conn, &group_from_alice), (vec![5], 1));

        let unknown_talker = SearchFilter {
            talkers: vec!["wxid_nobody".into()],
            ..Default::default()
        };
        assert_eq!(filtered_ids(&conn, &unknown_talker), (vec![], 0));
    }

    #[test]
    fn filter_paginates_within_filtered_set() {
        let conn = filter_fixture();
        let filter = SearchFilter {
            chat_type: Some(ChatType::Group),
            ..Default::default()
        };
        let page = search_message_fts_filtered(&conn, "apple", &filter, 2, 1, None).unwrap();
        assert_eq!(page.total_hits, 3);
        let ids: Vec<i64> = page.hits.iter().map(|h| h.message_local_id).collect();
        assert_eq!(ids, vec![4, 3]);
    }

    /// `SearchFilter::matches` (scan fallback) must agree with the SQL pushdown.
    #[test]
    fn filter_matches_agrees_with_sql() {
        let conn = filter_fixture();
        let filters = [
            SearchFilter::default(),
            SearchFilter {
                since: Some(2000),
                until: Some(4000),
                ..Default::default()
            },
            SearchFilter {
                talkers: vec!["wxid_alice".into()],
                senders: vec!["wxid_self".into()],
                ..Default::default()
            },
            SearchFilter {
                chat_type: Some(ChatType::Private),
                since: Some(1500),
                ..Default::default()
            },
            SearchFilter {
                chat_type: Some(ChatType::Group),
                senders: vec!["wxid_bob".into(), "wxid_alice".into()],
                ..Default::default()
            },
        ];
        let all = search_message_fts(&conn, "apple", 10, 0).unwrap().hits;
        for filter in &filters {
            let mut expected: Vec<i64> = all
                .iter()
                .filter(|h| filter.matches(&h.talker, &h.sender, h.create_time))
                .map(|h| h.message_local_id)
                .collect();
            expected.sort_unstable();
            let (mut actual, total) = filtered_ids(&conn, filter);
            actual.sort_unstable();
            assert_eq!(actual, expected, "filter: {filter:?}");
            assert_eq!(total, expected.len());
        }
    }

    #[test]
    fn count_by_talker_orders_by_hits_and_reports_last_hit() {
        let conn = filter_fixture();
        let result =
            count_message_fts_by_talker(&conn, "apple", &SearchFilter::default(), 10, 0, None)
                .unwrap();
        assert_eq!(result.total_talkers, 2);
        assert_eq!(result.total_hits, 5);
        assert_eq!(
            result.items,
            vec![
                TalkerHitCount {
                    talker: "team@chatroom".into(),
                    hits: 3,
                    last_create_time: 5000,
                },
                TalkerHitCount {
                    talker: "wxid_alice".into(),
                    hits: 2,
                    last_create_time: 2000,
                },
            ]
        );
    }

    #[test]
    fn count_by_talker_applies_filter_and_paging() {
        let conn = filter_fixture();
        let filter = SearchFilter {
            senders: vec!["wxid_self".into()],
            ..Default::default()
        };
        let result = count_message_fts_by_talker(&conn, "apple", &filter, 1, 1, None).unwrap();
        assert_eq!(result.total_talkers, 2);
        assert_eq!(result.total_hits, 2);
        // Equal hit counts → most recent hit first; offset 1 skips the group.
        assert_eq!(result.items.len(), 1);
        assert_eq!(result.items[0].talker, "wxid_alice");

        let empty = count_message_fts_by_talker(&conn, "  ", &SearchFilter::default(), 10, 0, None)
            .unwrap();
        assert_eq!((empty.total_talkers, empty.total_hits), (0, 0));
    }
}
