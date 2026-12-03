use std::path::PathBuf;

use wx_context::{register_mm_fts_tokenizer, AccountContext, ContactResolver, ResolveParams};
use wx_db::{ChatType, SearchFilter, SortOrder};

use super::contacts::build_visibility;
use super::thin_client::{ThinClient, ThinClientCliArgs, ThinClientOptions, CAP_SEARCH_FILTERS};
use crate::output::JsonEnvelope;
use crate::schema::SearchHit;
use crate::search_core::{
    native_search, resolve_search_contacts, scan_search, CountBy, SearchOutput, SearchRequest,
    TalkerCount, TalkerCountEnvelope,
};
use crate::util::{
    effective_limit_all, open_db_all, print_cache_stats, print_detection_note,
    try_remote_or_local_requiring,
};
use crate::OutputFormat;

/// Everything `wx-cli search` accepts besides the routing / account flags.
#[derive(Clone, Debug)]
pub struct SearchArgs {
    pub keyword: String,
    pub since: Option<i64>,
    pub until: Option<i64>,
    /// `--in`: conversations to search (names or wxids).
    pub in_chats: Vec<String>,
    /// `--from`: senders to match (names or wxids).
    pub from: Vec<String>,
    pub from_me: bool,
    pub chat_type: Option<ChatType>,
    pub order: SortOrder,
    pub count_by: Option<CountBy>,
    pub limit: usize,
    pub offset: usize,
    pub all: bool,
}

impl SearchArgs {
    fn uses_filters(&self) -> bool {
        self.since.is_some()
            || self.until.is_some()
            || !self.in_chats.is_empty()
            || !self.from.is_empty()
            || self.from_me
            || self.chat_type.is_some()
            || self.order != SortOrder::Desc
            || self.count_by.is_some()
    }
}

pub fn cmd_search(
    args: SearchArgs,
    data_dir: Option<PathBuf>,
    account: Option<String>,
    key: Option<String>,
    format: OutputFormat,
    server: ThinClientCliArgs,
) -> Result<(), Box<dyn std::error::Error>> {
    if let (Some(since), Some(until)) = (args.since, args.until) {
        if since > until {
            return Err("--since must be earlier than or equal to --until".into());
        }
    }

    let options = ThinClientOptions::resolve_from_process_env(server);
    let effective_limit = effective_limit_all(args.all, args.limit);
    // Servers older than the filter support silently ignore the new parameters, so only
    // send filtered searches to servers that advertise the capability.
    let required = args.uses_filters().then_some(CAP_SEARCH_FILTERS);

    let output = try_remote_or_local_requiring(
        &options,
        required,
        |client| fetch_remote_search(client, &args, effective_limit),
        || load_local_search(&args, data_dir, account, key, effective_limit),
        "search",
    )?;
    print_search_output(&output, format)
}

fn load_local_search(
    args: &SearchArgs,
    data_dir: Option<PathBuf>,
    account: Option<String>,
    key: Option<String>,
    effective_limit: usize,
) -> Result<SearchOutput, Box<dyn std::error::Error>> {
    let acct = AccountContext::resolve(&ResolveParams {
        account: account.as_deref(),
        data_dir: data_dir.as_deref(),
        key_hex: key.as_deref(),
    })?;
    print_detection_note(&acct);

    let (db, _cache, stats) = open_db_all(&acct, crate::util::decrypt_progress_callback)?;
    if let Some(ref s) = stats {
        print_cache_stats(s);
    }
    let resolver = ContactResolver::build(&db)?;
    let self_wxid = &acct.base_wxid;

    let (talkers, senders) = if args.in_chats.is_empty() && args.from.is_empty() {
        (Vec::new(), Vec::new())
    } else {
        let visibility = build_visibility(&acct, &resolver);
        (
            resolve_search_contacts(&args.in_chats, &resolver, &db, &visibility)?,
            resolve_search_contacts(&args.from, &resolver, &db, &visibility)?,
        )
    };

    let req = SearchRequest {
        keyword: args.keyword.clone(),
        filter: SearchFilter {
            since: args.since,
            until: args.until,
            talkers,
            senders: if args.from_me {
                vec![self_wxid.clone()]
            } else {
                senders
            },
            chat_type: args.chat_type,
            order: args.order,
        },
        limit: effective_limit,
        offset: args.offset,
        count_by: args.count_by,
    };

    let search_start = std::time::Instant::now();

    // --- Native FTS search → fallback to scan ---
    // No native FTS DB available → silent fallback.
    if let Some(fts_path) = db.message_fts_path.as_deref() {
        match db.open_related_readonly(fts_path).and_then(|conn| {
            register_mm_fts_tokenizer(&conn).map_err(wx_db::DbError::FtsInit)?;
            Ok(conn)
        }) {
            Ok(conn) => {
                match native_search(&conn, None, &req, self_wxid, &resolver, &search_start) {
                    Ok(output) => return Ok(output),
                    Err(e) => eprintln!("Native FTS query failed, falling back to scan: {e}"),
                }
            }
            Err(e) => eprintln!("Cannot open FTS DB, falling back to scan: {e}"),
        }
    }

    let output = scan_search(&db, &req, self_wxid, &resolver, &search_start)?;
    let stats = output.stats();
    for w in &stats.shard_warnings {
        eprintln!("warning: shard {}: {}", w.path, w.reason);
    }
    if stats.skipped > 0 {
        eprintln!("warning: {} messages skipped (decode error)", stats.skipped);
    }
    Ok(output)
}

/// Query string for `/api/v1/search`. Only non-default options are sent so that plain
/// searches stay compatible with older servers.
fn remote_search_query(args: &SearchArgs, limit: usize) -> Vec<(String, String)> {
    let mut query = vec![
        ("q".to_string(), args.keyword.clone()),
        ("limit".to_string(), limit.to_string()),
        ("offset".to_string(), args.offset.to_string()),
    ];
    if let Some(since) = args.since {
        query.push(("since".to_string(), since.to_string()));
    }
    if let Some(until) = args.until {
        query.push(("until".to_string(), until.to_string()));
    }
    for chat in &args.in_chats {
        query.push(("in".to_string(), chat.clone()));
    }
    for sender in &args.from {
        query.push(("from".to_string(), sender.clone()));
    }
    if args.from_me {
        query.push(("from_me".to_string(), "1".to_string()));
    }
    if let Some(chat_type) = args.chat_type {
        query.push(("chat_type".to_string(), chat_type.as_str().to_string()));
    }
    if args.order == SortOrder::Asc {
        query.push(("order".to_string(), "asc".to_string()));
    }
    if let Some(count_by) = args.count_by {
        query.push(("count_by".to_string(), count_by.as_str().to_string()));
    }
    query
}

fn fetch_remote_search(
    client: &ThinClient,
    args: &SearchArgs,
    limit: usize,
) -> Result<SearchOutput, super::thin_client::ThinClientError> {
    let query = remote_search_query(args, limit);
    match args.count_by {
        Some(CountBy::Talker) => client
            .get_json::<TalkerCountEnvelope>("/api/v1/search", &query)
            .map(SearchOutput::Talkers),
        None => client
            .get_json::<JsonEnvelope<SearchHit>>("/api/v1/search", &query)
            .map(SearchOutput::Hits),
    }
}

fn print_search_output(
    output: &SearchOutput,
    format: OutputFormat,
) -> Result<(), Box<dyn std::error::Error>> {
    match (format, output) {
        (OutputFormat::Json, _) => println!("{}", serde_json::to_string_pretty(output)?),
        (OutputFormat::Text, SearchOutput::Hits(envelope)) => render_search_text(&envelope.items),
        (OutputFormat::Text, SearchOutput::Talkers(envelope)) => {
            render_talker_counts_text(&envelope.items)
        }
    }
    Ok(())
}

fn format_local_time(create_time: i64, format: &str) -> String {
    chrono::DateTime::from_timestamp(create_time, 0)
        .map(|dt| dt.with_timezone(&chrono::Local).format(format).to_string())
        .unwrap_or_default()
}

fn render_search_text(items: &[SearchHit]) {
    for hit in items {
        let ts = format_local_time(hit.create_time, "%m-%d %H:%M");

        if wx_db::is_group_chat(&hit.talker) {
            println!(
                "{ts}  [群「{}」] {}: {}",
                display_name_only(&hit.talker_display_name, &hit.talker),
                display_name_only(&hit.sender_display_name, &hit.sender),
                hit.snippet
            );
        } else {
            println!(
                "{ts}  [{}] {}",
                display_name_only(&hit.talker_display_name, &hit.talker),
                hit.snippet
            );
        }
    }
}

/// One line per conversation: hit count, most recent hit, conversation name.
fn render_talker_counts_text(items: &[TalkerCount]) {
    for item in items {
        let last = format_local_time(item.last_create_time, "%Y-%m-%d %H:%M");
        let name = display_name_only(&item.talker_display_name, &item.talker);
        if wx_db::is_group_chat(&item.talker) {
            println!("{:>6}  {last}  群「{name}」", item.hits);
        } else {
            println!("{:>6}  {last}  {name}", item.hits);
        }
    }
}

pub(crate) fn display_name_only<'a>(display: &'a str, wxid: &str) -> &'a str {
    let suffix = format!("（{wxid}）");
    display
        .strip_suffix(&suffix)
        .filter(|name| !name.is_empty())
        .unwrap_or(display)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args() -> SearchArgs {
        SearchArgs {
            keyword: "周末".into(),
            since: None,
            until: None,
            in_chats: Vec::new(),
            from: Vec::new(),
            from_me: false,
            chat_type: None,
            order: SortOrder::Desc,
            count_by: None,
            limit: 20,
            offset: 0,
            all: false,
        }
    }

    fn pairs(query: &[(String, String)]) -> Vec<(&str, &str)> {
        query
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect()
    }

    #[test]
    fn plain_search_sends_only_legacy_parameters() {
        let plain = args();
        assert!(!plain.uses_filters());
        assert_eq!(
            pairs(&remote_search_query(&plain, 20)),
            vec![("q", "周末"), ("limit", "20"), ("offset", "0")]
        );
    }

    #[test]
    fn filters_are_forwarded_and_require_capability() {
        let filtered = SearchArgs {
            since: Some(100),
            until: Some(200),
            in_chats: vec!["team@chatroom".into(), "Alice".into()],
            from: vec!["Bob".into()],
            chat_type: Some(ChatType::Group),
            order: SortOrder::Asc,
            count_by: Some(CountBy::Talker),
            offset: 5,
            ..args()
        };
        assert!(filtered.uses_filters());
        assert_eq!(
            pairs(&remote_search_query(&filtered, 50)),
            vec![
                ("q", "周末"),
                ("limit", "50"),
                ("offset", "5"),
                ("since", "100"),
                ("until", "200"),
                ("in", "team@chatroom"),
                ("in", "Alice"),
                ("from", "Bob"),
                ("chat_type", "group"),
                ("order", "asc"),
                ("count_by", "talker"),
            ]
        );

        let from_me = SearchArgs {
            from_me: true,
            ..args()
        };
        assert!(from_me.uses_filters());
        assert!(pairs(&remote_search_query(&from_me, 20)).contains(&("from_me", "1")));
    }
}
