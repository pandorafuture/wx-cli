use std::path::PathBuf;

use wx_context::{AccountContext, ContactResolver, Direction, ResolveParams};
use wx_db::{ChatType, SortOrder};

use super::contacts::build_visibility;
use super::search::display_name_only;
use super::thin_client::{ThinClient, ThinClientCliArgs, ThinClientOptions, CAP_TIMELINE_FILTERS};
use crate::output::JsonEnvelope;
use crate::timeline::{
    collect_timeline, resolve_timeline_bounds, TimelineMessage, TimelineOptions,
};
use crate::util::{
    open_db_all_pooled, print_cache_stats, print_detection_note, try_remote_or_local_requiring,
};
use crate::OutputFormat;

/// Everything `wx-cli timeline` accepts besides the routing / account flags.
#[derive(Clone, Debug)]
pub struct TimelineArgs {
    pub since: Option<i64>,
    pub until: Option<i64>,
    pub msg_type: Option<String>,
    pub chat_type: Option<ChatType>,
    pub limit: usize,
    pub offset: usize,
    pub order: SortOrder,
    pub show_hidden: bool,
}

pub fn cmd_timeline(
    args: TimelineArgs,
    data_dir: Option<PathBuf>,
    account: Option<String>,
    key: Option<String>,
    format: OutputFormat,
    server: ThinClientCliArgs,
) -> Result<(), Box<dyn std::error::Error>> {
    // Resolve the window here so remote and local paths read exactly the same range
    // (and so servers that still require both bounds keep working).
    let (since, until) =
        resolve_timeline_bounds(args.since, args.until, chrono::Utc::now().timestamp())
            .map_err(|_| "--since must be earlier than or equal to --until")?;
    let timeline = TimelineOptions {
        since,
        until,
        limit: wx_db::effective_limit(args.limit),
        offset: args.offset,
        order: args.order,
        msg_type: args.msg_type.as_deref().and_then(wx_db::parse_msg_type),
        chat_type: args.chat_type,
        show_hidden: args.show_hidden,
    };

    let options = ThinClientOptions::resolve_from_process_env(server);
    // Older servers silently ignore `chat_type`; only send it to servers that support it.
    let required = args.chat_type.is_some().then_some(CAP_TIMELINE_FILTERS);

    let envelope = try_remote_or_local_requiring(
        &options,
        required,
        |client| fetch_remote_timeline(client, &timeline, args.msg_type.as_deref()),
        || load_local_timeline(&timeline, data_dir, account, key),
        "timeline",
    )?;

    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&envelope)?),
        OutputFormat::Text => render_timeline_text(&envelope.items),
    }
    Ok(())
}

fn load_local_timeline(
    timeline: &TimelineOptions,
    data_dir: Option<PathBuf>,
    account: Option<String>,
    key: Option<String>,
) -> Result<JsonEnvelope<TimelineMessage>, Box<dyn std::error::Error>> {
    let acct = AccountContext::resolve(&ResolveParams {
        account: account.as_deref(),
        data_dir: data_dir.as_deref(),
        key_hex: key.as_deref(),
    })?;
    print_detection_note(&acct);

    // A timeline touches every conversation, so keep shard connections open for the run.
    let (db, stats) = open_db_all_pooled(&acct, crate::util::decrypt_progress_callback)?;
    if let Some(ref s) = stats {
        print_cache_stats(s);
    }
    let resolver = ContactResolver::build(&db)?;
    let visibility = build_visibility(&acct, &resolver);

    let envelope = collect_timeline(&db, &resolver, &visibility, &acct.base_wxid, timeline)?;
    for w in &envelope.stats.shard_warnings {
        eprintln!("warning: shard {}: {}", w.path, w.reason);
    }
    if envelope.stats.skipped > 0 {
        eprintln!(
            "warning: {} messages skipped (decode error)",
            envelope.stats.skipped
        );
    }
    Ok(envelope)
}

fn remote_timeline_query(
    timeline: &TimelineOptions,
    msg_type: Option<&str>,
) -> Vec<(String, String)> {
    let mut query = vec![
        ("since".to_string(), timeline.since.to_string()),
        ("until".to_string(), timeline.until.to_string()),
        ("limit".to_string(), timeline.limit.to_string()),
        ("offset".to_string(), timeline.offset.to_string()),
        (
            "order".to_string(),
            match timeline.order {
                SortOrder::Asc => "asc".to_string(),
                SortOrder::Desc => "desc".to_string(),
            },
        ),
    ];
    if let Some(msg_type) = msg_type {
        query.push(("type".to_string(), msg_type.to_string()));
    }
    if let Some(chat_type) = timeline.chat_type {
        query.push(("chat_type".to_string(), chat_type.as_str().to_string()));
    }
    if timeline.show_hidden {
        query.push(("show_hidden".to_string(), "1".to_string()));
    }
    query
}

fn fetch_remote_timeline(
    client: &ThinClient,
    timeline: &TimelineOptions,
    msg_type: Option<&str>,
) -> Result<JsonEnvelope<TimelineMessage>, super::thin_client::ThinClientError> {
    client.get_json(
        "/api/v1/timeline",
        &remote_timeline_query(timeline, msg_type),
    )
}

fn render_timeline_text(items: &[TimelineMessage]) {
    for item in items {
        println!("{}", timeline_text_line(item));
    }
}

fn timeline_text_line(item: &TimelineMessage) -> String {
    let ts = chrono::DateTime::from_timestamp(item.create_time, 0)
        .map(|dt| {
            dt.with_timezone(&chrono::Local)
                .format("%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_default();
    let talker = display_name_only(&item.talker_display_name, &item.talker);

    if wx_db::is_group_chat(&item.talker) {
        let sender = if item.direction == Direction::Outgoing {
            "我"
        } else {
            display_name_only(&item.sender_display_name, &item.sender)
        };
        format!("{ts}  [群「{talker}」] {sender}: {}", item.snippet)
    } else {
        let arrow = match item.direction {
            Direction::Incoming => "<<",
            Direction::Outgoing => ">>",
        };
        format!("{ts}  [{talker}] {arrow} {}", item.snippet)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options() -> TimelineOptions {
        TimelineOptions {
            since: 100,
            until: 200,
            limit: 50,
            offset: 0,
            order: SortOrder::Desc,
            msg_type: None,
            chat_type: None,
            show_hidden: false,
        }
    }

    fn pairs(query: &[(String, String)]) -> Vec<(&str, &str)> {
        query
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect()
    }

    #[test]
    fn remote_query_always_sends_both_bounds() {
        assert_eq!(
            pairs(&remote_timeline_query(&options(), None)),
            vec![
                ("since", "100"),
                ("until", "200"),
                ("limit", "50"),
                ("offset", "0"),
                ("order", "desc"),
            ]
        );
    }

    #[test]
    fn remote_query_forwards_optional_filters() {
        let timeline = TimelineOptions {
            order: SortOrder::Asc,
            chat_type: Some(ChatType::Private),
            show_hidden: true,
            ..options()
        };
        let query = remote_timeline_query(&timeline, Some("image"));
        let query = pairs(&query);
        assert!(query.contains(&("order", "asc")));
        assert!(query.contains(&("type", "image")));
        assert!(query.contains(&("chat_type", "private")));
        assert!(query.contains(&("show_hidden", "1")));
    }

    fn message(talker: &str, sender: &str) -> TimelineMessage {
        TimelineMessage {
            sort_seq: 1,
            server_id: 1,
            msg_type: 1,
            sub_type: 0,
            sender: sender.to_string(),
            talker: talker.to_string(),
            talker_display_name: format!("Talker（{talker}）"),
            create_time: 0,
            status: 0,
            sender_display_name: format!("Sender（{sender}）"),
            direction: Direction::detect(sender, "wxid_me"),
            snippet: "hello".to_string(),
        }
    }

    #[test]
    fn text_lines_show_conversation_and_direction() {
        let incoming = timeline_text_line(&message("wxid_a", "wxid_a"));
        assert!(incoming.ends_with("[Talker] << hello"), "{incoming}");
        let outgoing = timeline_text_line(&message("wxid_a", "wxid_me"));
        assert!(outgoing.ends_with("[Talker] >> hello"), "{outgoing}");
        let group = timeline_text_line(&message("team@chatroom", "wxid_b"));
        assert!(group.ends_with("[群「Talker」] Sender: hello"), "{group}");
        let group_me = timeline_text_line(&message("team@chatroom", "wxid_me"));
        assert!(group_me.ends_with("[群「Talker」] 我: hello"), "{group_me}");
    }
}
