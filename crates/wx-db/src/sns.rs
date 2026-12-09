//! Moments (朋友圈) parsing for the decrypted `SnsTimeLine` database.
//!
//! `sns.db` holds one row per cached feed item. The `content` column is a
//! UTF-8 string of XML (usually rooted at `<SnsDataItem>`) describing a
//! `TimelineObject`. This module parses that XML into [`Moment`] structs,
//! loads like/comment interactions from `SnsMessage_tmp3`, and resolves
//! author display names from the contact table.
//!
//! Ported from a proven Python implementation; keeps behavior identical,
//! including the 500-char text truncation and tolerant handling of the few
//! rows that contain illegal character references (e.g. `&#02;`).

use std::collections::{HashMap, HashSet};

use quick_xml::events::Event;
use quick_xml::Reader;
use serde::Serialize;

use crate::error::DbError;

/// Maximum length of the exported `text` field (characters, not bytes).
pub const TEXT_LIMIT: usize = 500;

/// A single media entry (image/video/finder) attached to a moment.
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct MomentMedia {
    pub kind: String,
    pub url: String,
    pub thumb: String,
}

/// A comment on a moment.
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct MomentComment {
    pub user: String,
    pub text: String,
    pub ts: i64,
}

/// A parsed moment feed item.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Moment {
    pub id: String,
    pub author_id: String,
    pub ts: i64,
    pub text: String,
    pub source: String,
    pub location: bool,
    pub content_type: i64,
    pub media: Vec<MomentMedia>,
    pub likes: Vec<String>,
    pub comments: Vec<MomentComment>,
    pub is_me: bool,
    pub author_name: String,
}

/// Aggregate statistics for one export run.
#[derive(Debug, Clone, Default, Serialize)]
pub struct MomentStats {
    pub total: usize,
    pub parsed: usize,
    pub failed: usize,
    pub author_count: usize,
    pub ts_min: i64,
    pub ts_max: i64,
    pub with_interactions: usize,
}

/// Archive metadata written as `window.MOMENTS.meta`.
#[derive(Debug, Clone, Serialize)]
pub struct MomentMeta {
    pub total: usize,
    pub parsed: usize,
    pub failed: usize,
    pub author_count: usize,
    pub ts_min: i64,
    pub ts_max: i64,
    pub with_interactions: usize,
    pub me: String,
    pub generated: i64,
}

impl MomentMeta {
    pub fn from_stats(stats: &MomentStats, me: &str, generated: i64) -> Self {
        Self {
            total: stats.total,
            parsed: stats.parsed,
            failed: stats.failed,
            author_count: stats.author_count,
            ts_min: stats.ts_min,
            ts_max: stats.ts_max,
            with_interactions: stats.with_interactions,
            me: me.to_string(),
            generated,
        }
    }
}

/// The `window.MOMENTS` payload written to `moments.js`.
#[derive(Debug, Clone, Serialize)]
pub struct MomentArchive {
    pub meta: MomentMeta,
    pub items: Vec<Moment>,
}

/// Convert an unsigned 64-bit feed id string to a signed i64 so it can be
/// matched against `SnsMessage_tmp3.feed_id` (which stores signed values).
pub fn signed_id(id_str: &str) -> Option<i64> {
    let v: u64 = id_str.trim().parse().ok()?;
    Some(v as i64)
}

// --- Minimal XML tree -------------------------------------------------------

enum Node {
    Elem(Element),
    Text(String),
}

struct Element {
    tag: String,
    attrs: Vec<(String, String)>,
    children: Vec<Node>,
}

impl Element {
    fn child(&self, tag: &str) -> Option<&Element> {
        self.children.iter().find_map(|n| match n {
            Node::Elem(e) if e.tag == tag => Some(e),
            _ => None,
        })
    }

    fn children_named(&self, tag: &str) -> Vec<&Element> {
        self.children
            .iter()
            .filter_map(|n| match n {
                Node::Elem(e) if e.tag == tag => Some(e),
                _ => None,
            })
            .collect()
    }

    fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    /// Concatenated text of all descendant text nodes (ElementTree's itertext).
    fn all_text(&self) -> String {
        let mut out = String::new();
        collect_text(self, &mut out);
        out
    }
}

fn collect_text(el: &Element, out: &mut String) {
    for child in &el.children {
        match child {
            Node::Text(t) => out.push_str(t),
            Node::Elem(e) => collect_text(e, out),
        }
    }
}

fn findtext(el: &Element, tag: &str) -> Option<String> {
    let child = el.child(tag)?;
    let text = child.all_text();
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

fn parse_tree(xml: &str) -> Result<Element, ()> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);

    let mut stack: Vec<Element> = Vec::new();
    let mut root: Option<Element> = None;

    loop {
        let event = reader.read_event().map_err(|_| ())?;
        match event {
            Event::Start(e) => {
                let tag = String::from_utf8_lossy(e.name().as_ref()).into_owned();
                let mut attrs = Vec::new();
                for attr in e.attributes().with_checks(false).flatten() {
                    let key = String::from_utf8_lossy(attr.key.as_ref()).into_owned();
                    let value = attr
                        .decode_and_unescape_value(reader.decoder())
                        .map(|v| v.into_owned())
                        .unwrap_or_else(|_| {
                            String::from_utf8_lossy(attr.value.as_ref()).into_owned()
                        });
                    attrs.push((key, value));
                }
                stack.push(Element {
                    tag,
                    attrs,
                    children: Vec::new(),
                });
            }
            Event::Empty(e) => {
                let tag = String::from_utf8_lossy(e.name().as_ref()).into_owned();
                let mut attrs = Vec::new();
                for attr in e.attributes().with_checks(false).flatten() {
                    let key = String::from_utf8_lossy(attr.key.as_ref()).into_owned();
                    let value = attr
                        .decode_and_unescape_value(reader.decoder())
                        .map(|v| v.into_owned())
                        .unwrap_or_else(|_| {
                            String::from_utf8_lossy(attr.value.as_ref()).into_owned()
                        });
                    attrs.push((key, value));
                }
                let node = Node::Elem(Element {
                    tag,
                    attrs,
                    children: Vec::new(),
                });
                match stack.last_mut() {
                    Some(parent) => parent.children.push(node),
                    None => {
                        if root.is_some() {
                            return Err(()); // multiple top-level elements
                        }
                        root = Some(match node {
                            Node::Elem(e) => e,
                            Node::Text(_) => return Err(()),
                        });
                    }
                }
            }
            Event::Text(t) => {
                // Some rows contain illegal character references (e.g. `&#02;`)
                // that fail unescaping; keep the raw text in that case.
                let text = t
                    .unescape()
                    .map(|v| v.into_owned())
                    .unwrap_or_else(|_| String::from_utf8_lossy(&t).into_owned());
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(Node::Text(text));
                }
            }
            Event::CData(t) => {
                let text = t.decode().map_err(|_| ())?.into_owned();
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(Node::Text(text));
                }
            }
            Event::End(_) => {
                let node = match stack.pop() {
                    Some(el) => Node::Elem(el),
                    None => return Err(()), // unmatched close tag
                };
                match stack.last_mut() {
                    Some(parent) => parent.children.push(node),
                    None => {
                        if root.is_some() {
                            return Err(());
                        }
                        root = Some(match node {
                            Node::Elem(e) => e,
                            Node::Text(_) => return Err(()),
                        });
                        // Root complete; ignore anything trailing (some rows are
                        // wrapped in extra outer XML we sliced into).
                        break;
                    }
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }

    if !stack.is_empty() {
        return Err(()); // unclosed tags
    }
    root.ok_or(())
}

/// Python's `_is_nonzero`: parse as float, fall back to non-empty check.
fn is_nonzero(v: Option<&str>) -> bool {
    match v {
        None => false,
        Some(s) => match s.trim().parse::<f64>() {
            Ok(f) => f != 0.0,
            Err(_) => !s.is_empty(),
        },
    }
}

/// Extract the `mediaList/media` entries of a container element.
fn media_from(container: &Element, kind_default: &str) -> Vec<MomentMedia> {
    let mut media = Vec::new();
    let Some(media_list) = container.child("mediaList") else {
        return media;
    };
    for m in media_list.children_named("media") {
        let mut kind = kind_default.to_string();
        if findtext(m, "mediaType").as_deref() == Some("4")
            || is_nonzero(findtext(m, "videoDuration").as_deref())
        {
            kind = "video".to_string();
        }
        let url = findtext(m, "url").unwrap_or_default();
        let thumb = findtext(m, "thumb")
            .or_else(|| findtext(m, "thumbUrl"))
            .unwrap_or_default();
        if !url.is_empty() || !thumb.is_empty() {
            media.push(MomentMedia { kind, url, thumb });
        }
    }
    media
}

/// Fill the scalar fields of `item` from a `TimelineObject` element and
/// return its media list.
fn parse_timeline_object(tl: &Element, item: &mut Moment) -> Vec<MomentMedia> {
    item.id = findtext(tl, "id").unwrap_or_default();
    item.author_id = findtext(tl, "username").unwrap_or_default();
    item.ts = findtext(tl, "createTime")
        .and_then(|s| s.trim().parse::<i64>().ok())
        .unwrap_or(0);
    item.text = truncate_chars(
        tl.child("contentDesc")
            .map_or(String::new(), |e| e.all_text())
            .trim(),
        TEXT_LIMIT,
    );
    item.source = findtext(tl, "sourceNickName").unwrap_or_default();

    item.location = false;
    if let Some(loc) = tl.child("location") {
        item.location = is_nonzero(loc.attr("latitude")) && is_nonzero(loc.attr("longitude"));
    }

    item.content_type = match tl.child("ContentObject") {
        Some(co) => findtext(co, "type")
            .and_then(|s| s.trim().parse::<i64>().ok())
            .unwrap_or(0),
        None => 0,
    };

    let mut media = match tl.child("ContentObject") {
        Some(co) => media_from(co, "image"),
        None => Vec::new(),
    };

    // 视频号 (Channels) feed attached to the ContentObject.
    if let Some(finder) = tl
        .child("ContentObject")
        .and_then(|co| co.child("finderFeed"))
    {
        if item.source.is_empty() {
            item.source = "视频号".to_string();
        }
        media.extend(media_from(finder, "finder"));
    }
    media
}

fn truncate_chars(s: &str, limit: usize) -> String {
    s.chars().take(limit).collect()
}

/// Strip illegal numeric character references (`&#N;` with N < 32 except
/// 9/10/13) so malformed rows get one retry, mirroring the Python sanitizer.
fn sanitize_char_refs(xml: &str) -> String {
    if !xml.contains("&#") {
        return xml.to_string();
    }
    let bytes = xml.as_bytes();
    let mut out = String::with_capacity(xml.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'&' && i + 2 < bytes.len() && bytes[i + 1] == b'#' {
            let mut j = i + 2;
            let mut digits = String::new();
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                digits.push(bytes[j] as char);
                j += 1;
            }
            if !digits.is_empty() && j < bytes.len() && bytes[j] == b';' {
                let n: u32 = digits.parse().unwrap_or(u32::MAX);
                if n == 9 || n == 10 || n == 13 || n >= 32 {
                    out.push_str(&xml[i..=j]);
                }
                i = j + 1;
                continue;
            }
        }
        // Safe: we only skip over ASCII sequences above; copy one char.
        let ch = xml[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Parse a single `SnsTimeLine.content` XML string into a [`Moment`].
/// Returns `None` for unrecoverable rows (bad XML, missing id).
pub fn parse_moment(xml_text: &str) -> Option<Moment> {
    if xml_text.is_empty() || !xml_text.contains("<TimelineObject>") {
        return None;
    }
    // Content may be wrapped in extra outer XML; start at the SnsDataItem.
    let xml_text = if xml_text.starts_with("<SnsDataItem") {
        xml_text
    } else if let Some(idx) = xml_text.find("<SnsDataItem") {
        &xml_text[idx..]
    } else {
        xml_text
    };

    let root = match parse_tree(xml_text) {
        Ok(root) => root,
        Err(()) => {
            let cleaned = sanitize_char_refs(xml_text);
            if cleaned == xml_text {
                return None;
            }
            parse_tree(&cleaned).ok()?
        }
    };

    let tl = if root.tag == "TimelineObject" {
        &root
    } else {
        root.child("TimelineObject")?
    };

    let mut item = Moment::default();
    let mut media = parse_timeline_object(tl, &mut item);

    // Forwarded moment: one level of realTimelineObject nesting; the inner
    // object supplies text/media/source when the outer one lacks them.
    if let Some(inner) = tl
        .child("realTimelineObject")
        .and_then(|r| r.child("TimelineObject"))
    {
        let mut inner_item = Moment::default();
        let inner_media = parse_timeline_object(inner, &mut inner_item);
        if item.text.is_empty() && !inner_item.text.is_empty() {
            item.text = inner_item.text;
        }
        if media.is_empty() && !inner_media.is_empty() {
            media = inner_media;
        }
        if item.source.is_empty() && !inner_item.source.is_empty() {
            item.source = inner_item.source;
        }
    }
    item.media = media;
    Some(item)
}

/// Parse `(tid, user_name, content)` rows into sorted items and stats.
/// `me_id` marks the current account's own posts via `is_me`.
pub fn parse_moments(
    rows: &[(i64, String, Option<String>)],
    me_id: &str,
) -> (Vec<Moment>, MomentStats) {
    let mut items = Vec::new();
    let mut failed = 0usize;
    for (_tid, _user_name, content) in rows {
        let item = match content.as_deref().and_then(parse_moment) {
            Some(item) if !item.id.is_empty() => item,
            _ => {
                failed += 1;
                continue;
            }
        };
        let mut item = item;
        item.is_me = !me_id.is_empty() && item.author_id == me_id;
        item.author_name = item.author_id.clone();
        items.push(item);
    }
    items.sort_by_key(|i| std::cmp::Reverse(i.ts));

    let tss: Vec<i64> = items
        .iter()
        .filter_map(|i| (i.ts != 0).then_some(i.ts))
        .collect();
    let stats = MomentStats {
        total: items.len(),
        parsed: items.len(),
        failed,
        author_count: items
            .iter()
            .map(|i| &i.author_id)
            .collect::<HashSet<_>>()
            .len(),
        ts_min: tss.iter().copied().min().unwrap_or(0),
        ts_max: tss.iter().copied().max().unwrap_or(0),
        with_interactions: 0,
    };
    (items, stats)
}

// --- Database reading -------------------------------------------------------

/// Open a decrypted (plaintext) sns.db read-only.
pub fn open_sns_db(path: &std::path::Path) -> Result<rusqlite::Connection, DbError> {
    if !path.exists() {
        return Err(DbError::NotFound(path.display().to_string()));
    }
    Ok(rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?)
}

/// Count rows in `SnsTimeLine` (used to pick the fullest cached account).
pub fn count_moments(conn: &rusqlite::Connection) -> Result<i64, DbError> {
    Ok(conn.query_row("SELECT count(*) FROM SnsTimeLine", [], |r| r.get(0))?)
}

/// Read `(tid, user_name, content)` rows from `SnsTimeLine`.
/// With `me_only`, only rows authored by `me_id` are kept (matched on the
/// `user_name` column before XML validation, like the Python tool).
pub fn load_moment_rows(
    conn: &rusqlite::Connection,
    limit: usize,
    me_only: Option<&str>,
) -> Result<Vec<(i64, String, Option<String>)>, DbError> {
    let mut stmt = conn.prepare("SELECT tid, user_name, content FROM SnsTimeLine")?;
    let rows = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    let rows: Vec<_> = rows
        .into_iter()
        .filter(|(_, user_name, _)| match me_only {
            Some(me) => user_name == me,
            None => true,
        })
        .take(if limit == 0 { usize::MAX } else { limit })
        .collect();
    Ok(rows)
}

fn table_exists(conn: &rusqlite::Connection, table: &str) -> Result<bool, DbError> {
    let count: i64 = conn.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
        [table],
        |r| r.get(0),
    )?;
    Ok(count > 0)
}

/// `wxid` → display name (remark preferred, then nickname) from the contact
/// table of a decrypted contact.db. Missing table → empty map.
pub fn load_contact_names(conn: &rusqlite::Connection) -> Result<HashMap<String, String>, DbError> {
    let mut names = HashMap::new();
    if !table_exists(conn, "contact")? {
        return Ok(names);
    }
    let mut stmt = conn.prepare("SELECT username, remark, nick_name FROM contact")?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, Option<String>>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for (username, remark, nick) in rows {
        let name = remark
            .map(|r| r.trim().to_string())
            .filter(|r| !r.is_empty())
            .or_else(|| nick.map(|n| n.trim().to_string()).filter(|n| !n.is_empty()));
        if let (Some(username), Some(name)) = (username, name) {
            if !username.is_empty() {
                names.insert(username, name);
            }
        }
    }
    Ok(names)
}

/// Likes and comments keyed by signed feed id (`SnsMessage_tmp3.feed_id`).
#[derive(Debug, Default)]
pub struct MomentInteractions {
    pub likes: Vec<String>,
    pub comments: Vec<MomentComment>,
}

/// Load likes (`type=1`) and comments (`type=2`) from `SnsMessage_tmp3`.
/// Most feed ids point at evicted cache entries, so the match rate is low —
/// that is expected. Missing table → empty map.
pub fn load_interactions(
    conn: &rusqlite::Connection,
) -> Result<HashMap<i64, MomentInteractions>, DbError> {
    let mut result: HashMap<i64, MomentInteractions> = HashMap::new();
    if !table_exists(conn, "SnsMessage_tmp3")? {
        return Ok(result);
    }
    let mut stmt = conn.prepare(
        "SELECT type, feed_id, from_nickname, from_username, create_time, content \
         FROM SnsMessage_tmp3 WHERE type IN (1, 2)",
    )?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<i64>>(4)?,
                r.get::<_, Option<String>>(5)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for (typ, feed_id, nickname, username, cts, content) in rows {
        let name = nickname
            .map(|n| n.trim().to_string())
            .filter(|n| !n.is_empty())
            .or(username)
            .unwrap_or_default();
        let entry = result.entry(feed_id).or_default();
        match typ {
            1 => {
                if !name.is_empty() {
                    entry.likes.push(name);
                }
            }
            2 => entry.comments.push(MomentComment {
                user: name,
                text: content.unwrap_or_default(),
                ts: cts.unwrap_or(0),
            }),
            _ => {}
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL_XML: &str = "<SnsDataItem><TimelineObject><id>9900000000000000001</id><username>wxid_friend1</username><createTime>1700000001</createTime><contentDesc>今天天气不错，去爬山了。</contentDesc><location latitude=\"39.9042\" longitude=\"116.4074\" poiScale=\"0\"/><sourceNickName></sourceNickName><ContentObject><type>3</type><mediaList><media><id>m1</id><type>2</type><thumb>http://thumb1/150</thumb><url>http://img1/0</url></media><media><id>m2</id><type>2</type><thumb>http://thumb2/150</thumb><url>http://img2/0</url></media></mediaList></ContentObject></TimelineObject><LocalExtraInfo><nickname>朋友甲</nickname></LocalExtraInfo></SnsDataItem>";

    const IMG_ONLY_XML: &str = "<SnsDataItem><TimelineObject><id>9900000000000000002</id><username>wxid_friend2</username><createTime>1700000000</createTime><contentDesc></contentDesc><location latitude=\"0\" longitude=\"0\"/><sourceNickName></sourceNickName><ContentObject><type>3</type><mediaList><media><id>mm</id><type>2</type><thumb>http://t/150</thumb><url>http://u/0</url></media></mediaList></ContentObject></TimelineObject><LocalExtraInfo><nickname></nickname></LocalExtraInfo></SnsDataItem>";

    const FINDER_XML: &str = "<SnsDataItem><TimelineObject><id>9900000000000000003</id><username>alias_demo</username><createTime>1700000002</createTime><contentDesc>转一个</contentDesc><location latitude=\"0\" longitude=\"0\"/><sourceNickName>视频号</sourceNickName><ContentObject><type>28</type><mediaList/><finderFeed><nickname>示例公司</nickname><desc>盛大开幕</desc><mediaList><media><mediaType>4</mediaType><url>http://video-url</url><thumbUrl>http://video-thumb</thumbUrl></media></mediaList></finderFeed></ContentObject></TimelineObject><LocalExtraInfo><nickname>测试者</nickname></LocalExtraInfo></SnsDataItem>";

    const NESTED_XML: &str = "<SnsDataItem><TimelineObject><id>999888777</id><username>wxid_friend3</username><createTime>1710000000</createTime><contentDesc></contentDesc><location latitude=\"0\" longitude=\"0\"/><sourceNickName></sourceNickName><ContentObject><type>1</type><mediaList/></ContentObject><realTimelineObject><TimelineObject><id>111222333</id><username>wxid_original</username><createTime>1709900000</createTime><contentDesc>这是被转发的原文内容</contentDesc><ContentObject><type>1</type><mediaList/></ContentObject></TimelineObject></realTimelineObject></TimelineObject><LocalExtraInfo><nickname>朋友丙</nickname></LocalExtraInfo></SnsDataItem>";

    const BAD_XML: &str = "<SnsDataItem><TimelineObject><id>abc";

    const NO_WRAP_XML: &str = "<TimelineObject><id>1</id><username>x</username><createTime>1</createTime><ContentObject><type>1</type></ContentObject></TimelineObject>";

    #[test]
    fn parse_full_sample_with_location_and_media() {
        let item = parse_moment(FULL_XML).unwrap();
        assert_eq!(item.id, "9900000000000000001");
        assert_eq!(item.author_id, "wxid_friend1");
        assert_eq!(item.ts, 1700000001);
        assert!(item.text.contains("爬山"));
        assert!(item.location);
        assert_eq!(item.content_type, 3);
        assert_eq!(item.media.len(), 2);
        assert_eq!(item.media[0].url, "http://img1/0");
        assert_eq!(item.media[0].thumb, "http://thumb1/150");
    }

    #[test]
    fn parse_image_only_no_text() {
        let item = parse_moment(IMG_ONLY_XML).unwrap();
        assert_eq!(item.text, "");
        assert_eq!(item.media.len(), 1);
        assert!(!item.location);
    }

    #[test]
    fn parse_finder_video_feed() {
        let item = parse_moment(FINDER_XML).unwrap();
        assert_eq!(item.content_type, 28);
        assert_eq!(item.source, "视频号");
        assert_eq!(item.media[0].kind, "video");
        assert_eq!(item.media[0].url, "http://video-url");
        assert_eq!(item.media[0].thumb, "http://video-thumb");
    }

    #[test]
    fn parse_real_timeline_object_unwraps_one_level() {
        let item = parse_moment(NESTED_XML).unwrap();
        // Outer author/time kept.
        assert_eq!(item.author_id, "wxid_friend3");
        assert_eq!(item.ts, 1710000000);
        // Inner text supplied by the forwarded object.
        assert!(item.text.contains("原文内容"));
    }

    #[test]
    fn parse_bad_xml_returns_none() {
        assert!(parse_moment(BAD_XML).is_none());
        assert!(parse_moment("").is_none());
    }

    #[test]
    fn parse_content_without_snsdataitem_wrap() {
        let item = parse_moment(NO_WRAP_XML).unwrap();
        assert_eq!(item.id, "1");
    }

    #[test]
    fn parse_wrapped_in_extra_outer_xml() {
        let wrapped = format!("<envelope><head>junk</head>{}</envelope>", FULL_XML);
        let item = parse_moment(&wrapped).unwrap();
        assert_eq!(item.id, "9900000000000000001");
        assert!(item.text.contains("爬山"));
    }

    #[test]
    fn parse_illegal_char_ref_sanitized_and_retried() {
        let xml = FULL_XML.replace("去爬山了。", "去爬山了。&#02;bad");
        let item = parse_moment(&xml).unwrap();
        assert!(item.text.contains("bad"));
        // Truncated XML stays unrecoverable even after sanitization.
        let truncated = format!("{}&#02;", &FULL_XML[..80]);
        assert!(parse_moment(&truncated).is_none());
    }

    #[test]
    fn text_truncated_to_500_chars() {
        let xml = FULL_XML.replace("今天天气不错，去爬山了。", &"字".repeat(800));
        let item = parse_moment(&xml).unwrap();
        assert_eq!(item.text.chars().count(), 500);
    }

    #[test]
    fn signed_id_conversion() {
        assert_eq!(
            signed_id("9900000000000000001").unwrap(),
            (9900000000000000001u64 as i64)
        );
        assert_eq!(signed_id("123"), Some(123));
        assert_eq!(signed_id("not-a-number"), None);
    }

    #[test]
    fn parse_moments_is_me_and_stats() {
        let rows: Vec<(i64, String, Option<String>)> = vec![
            (
                1,
                "alias_demo".to_string(),
                Some(FULL_XML.replace("wxid_friend1", "alias_demo")),
            ),
            (2, "x".to_string(), Some(IMG_ONLY_XML.to_string())),
            (3, "c".to_string(), Some(BAD_XML.to_string())),
            (4, "d".to_string(), None),
        ];
        let (items, stats) = parse_moments(&rows, "alias_demo");
        assert_eq!(stats.parsed, 2);
        assert_eq!(stats.failed, 2);
        assert_eq!(stats.author_count, 2);
        assert_eq!(stats.ts_min, 1700000000);
        assert_eq!(stats.ts_max, 1700000001);
        assert!(items[0].is_me);
        assert_eq!(items[0].author_name, "alias_demo");
        assert!(!items[1].is_me);
        // Sorted by ts descending.
        assert!(items[0].ts >= items[1].ts);
    }

    fn make_sns_db(dir: &std::path::Path) -> std::path::PathBuf {
        let db_path = dir.join("sns.db");
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE SnsTimeLine(tid INTEGER PRIMARY KEY DESC, user_name TEXT, content TEXT, pack_info_buf TEXT);
             CREATE TABLE SnsMessage_tmp3(local_id INTEGER PRIMARY KEY AUTOINCREMENT, create_time INTEGER, type INTEGER, feed_id INTEGER, from_username TEXT, from_nickname TEXT, to_username TEXT, content TEXT);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO SnsTimeLine VALUES(1, 'alias_demo', ?, NULL)",
            [FULL_XML.replace("wxid_friend1", "alias_demo")],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO SnsTimeLine VALUES(2, 'x', ?, NULL)",
            [IMG_ONLY_XML],
        )
        .unwrap();
        let signed = 9900000000000000001u64 as i64;
        conn.execute(
            "INSERT INTO SnsMessage_tmp3(create_time, type, feed_id, from_username, from_nickname, to_username, content) VALUES(1700000003, 2, ?, 'wxid_u1', '评论人甲', 'alias_demo', '好棒')",
            [signed],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO SnsMessage_tmp3(create_time, type, feed_id, from_username, from_nickname, to_username, content) VALUES(1700000004, 1, ?, 'wxid_u2', '点赞人乙', 'alias_demo', '')",
            [signed],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO SnsMessage_tmp3(create_time, type, feed_id, from_username, from_nickname, to_username, content) VALUES(1700000005, 1, ?, 'wxid_u3', '点赞人丙', 'alias_demo', '')",
            [signed],
        )
        .unwrap();
        drop(conn);
        db_path
    }

    #[test]
    fn db_roundtrip_with_interactions() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = make_sns_db(tmp.path());
        let conn = open_sns_db(&db_path).unwrap();
        assert_eq!(count_moments(&conn).unwrap(), 2);

        let rows = load_moment_rows(&conn, 0, None).unwrap();
        let (items, stats) = parse_moments(&rows, "alias_demo");
        assert_eq!(stats.parsed, 2);

        let interactions = load_interactions(&conn).unwrap();
        let mut matched = 0;
        for item in &mut items.into_iter() {
            if let Some(inter) = interactions.get(&signed_id(&item.id).unwrap()) {
                matched += 1;
                assert_eq!(inter.likes, vec!["点赞人乙", "点赞人丙"]);
                assert_eq!(inter.comments[0].user, "评论人甲");
                assert_eq!(inter.comments[0].text, "好棒");
            }
        }
        assert_eq!(matched, 1);
    }

    #[test]
    fn db_me_only_and_limit_filters() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = make_sns_db(tmp.path());
        let conn = open_sns_db(&db_path).unwrap();

        let rows = load_moment_rows(&conn, 0, Some("alias_demo")).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].1, "alias_demo");

        let rows = load_moment_rows(&conn, 1, None).unwrap();
        assert_eq!(rows.len(), 1);
    }

    #[test]
    fn load_interactions_tolerates_missing_table() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("empty.db");
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch("CREATE TABLE Other(id INTEGER);")
            .unwrap();
        drop(conn);
        let conn = open_sns_db(&db_path).unwrap();
        assert!(load_interactions(&conn).unwrap().is_empty());
        assert!(load_contact_names(&conn).unwrap().is_empty());
    }

    #[test]
    fn load_contact_names_prefers_remark() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("contact.db");
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE contact(id INTEGER PRIMARY KEY, username TEXT, remark TEXT, nick_name TEXT);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO contact VALUES(1, 'wxid_a', '备注A', '昵称A')",
            [],
        )
        .unwrap();
        conn.execute("INSERT INTO contact VALUES(2, 'wxid_b', '', '昵称B')", [])
            .unwrap();
        conn.execute("INSERT INTO contact VALUES(3, 'wxid_c', NULL, NULL)", [])
            .unwrap();
        drop(conn);
        let conn = open_sns_db(&db_path).unwrap();
        let names = load_contact_names(&conn).unwrap();
        assert_eq!(names.get("wxid_a").unwrap(), "备注A");
        assert_eq!(names.get("wxid_b").unwrap(), "昵称B");
        assert!(!names.contains_key("wxid_c"));
    }
}
