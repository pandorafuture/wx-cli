//! `wx-cli moments export` — export the decrypted SnsTimeLine database from
//! wx-cli's own cache to an offline, searchable HTML archive
//! (`moments.js` + `index.html`). Ported from a proven Python tool.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

use clap::Subcommand;

#[derive(Subcommand)]
pub enum MomentsAction {
    /// Export moments (朋友圈) to a self-contained HTML archive
    Export {
        /// Path to a decrypted sns.db (default: auto-discover from the wx-cli cache)
        #[arg(long)]
        db: Option<PathBuf>,

        /// Output directory (created if missing)
        #[arg(short, long, default_value = "./moments")]
        out: PathBuf,

        /// Account directory name or base account ID (default: auto-detect)
        #[arg(long)]
        account: Option<String>,

        /// Own wxid (default: inferred from the account)
        #[arg(long)]
        me: Option<String>,

        /// Only export moments authored by the own account
        #[arg(long)]
        me_only: bool,

        /// Maximum number of moments to export (0 = unlimited)
        #[arg(long, default_value = "0")]
        limit: usize,

        /// Custom wxid → display name JSON mapping (overrides contact.db names)
        #[arg(long)]
        names: Option<PathBuf>,
    },
}

pub fn cmd_moments(action: MomentsAction) -> Result<(), Box<dyn std::error::Error>> {
    match action {
        MomentsAction::Export {
            db,
            out,
            account,
            me,
            me_only,
            limit,
            names,
        } => cmd_moments_export(db, out, account, me, me_only, limit, names),
    }
}

fn cmd_moments_export(
    db: Option<PathBuf>,
    out: PathBuf,
    account: Option<String>,
    me: Option<String>,
    me_only: bool,
    limit: usize,
    names: Option<PathBuf>,
) -> Result<(), Box<dyn std::error::Error>> {
    let t0 = Instant::now();

    let (db_path, me_id, contact_db) = resolve_inputs(db.as_deref(), account.as_deref(), me)?;
    eprintln!("Using sns.db: {}", db_path.display());

    let conn = wx_db::open_sns_db(&db_path)?;
    let rows = wx_db::load_moment_rows(&conn, limit, me_only.then_some(me_id.as_str()))?;
    let row_count = rows.len();

    let (mut items, mut stats) = wx_db::parse_moments(&rows, &me_id);

    // Author display names: remark > nickname from contact.db, JSON override wins.
    let mut name_map: HashMap<String, String> = HashMap::new();
    if let Some(contact_db) = contact_db {
        if contact_db.exists() {
            let contact_conn = wx_db::open_sns_db(&contact_db)?;
            name_map = wx_db::load_contact_names(&contact_conn)?;
        }
    }
    if let Some(names_path) = names {
        let raw = std::fs::read_to_string(&names_path)?;
        let custom: HashMap<String, String> = serde_json::from_str(&raw)?;
        name_map.extend(custom);
    }
    for item in &mut items {
        if let Some(name) = name_map.get(&item.author_id) {
            item.author_name = name.clone();
        }
    }

    // Attach likes/comments; low match rate is expected (most ids point at
    // evicted cache entries).
    let interactions = wx_db::load_interactions(&conn)?;
    let mut matched = 0usize;
    for item in &mut items {
        let key = match wx_db::signed_id(&item.id) {
            Some(k) => k,
            None => continue,
        };
        if let Some(inter) = interactions.get(&key) {
            matched += 1;
            item.likes = inter.likes.clone();
            item.comments = inter.comments.clone();
        }
    }
    stats.with_interactions = matched;
    drop(conn);

    let archive = wx_db::MomentArchive {
        meta: wx_db::MomentMeta::from_stats(&stats, &me_id, chrono::Utc::now().timestamp()),
        items,
    };
    let (js_path, html_path) = write_output(&out, &archive)?;

    println!("解析成功 {} 条，失败 {} 条", stats.parsed, stats.failed);
    println!("作者数 {}", stats.author_count);
    println!("互动匹配 {} 条（赞/评）", matched);
    for path in [&js_path, &html_path] {
        let size = std::fs::metadata(path)?.len();
        println!("输出 {}（{:.0} KB）", path.display(), size as f64 / 1024.0);
    }
    println!(
        "读取 {} 行，解析+导出耗时 {:.1}s",
        row_count,
        t0.elapsed().as_secs_f64()
    );
    Ok(())
}

/// Locate sns.db plus the own wxid and the sibling contact.db.
///
/// With `--db`, the path is used as-is; the own wxid is inferred from a
/// `db_storage/<account>` parent directory when `--me` is not given.
/// Otherwise candidates are scanned under `<cache_root>/<account>/db_storage/sns/sns.db`
/// and the fullest database wins (matching the behavior of the Python tool).
fn resolve_inputs(
    db: Option<&Path>,
    account: Option<&str>,
    me: Option<String>,
) -> Result<(PathBuf, String, Option<PathBuf>), Box<dyn std::error::Error>> {
    if let Some(db) = db {
        let me_id = match me {
            Some(m) => m,
            None => infer_me_from_db_path(db),
        };
        let contact_db = db
            .parent()
            .and_then(|p| p.parent())
            .map(|p| p.join("contact").join("contact.db"));
        return Ok((db.to_path_buf(), me_id, contact_db));
    }

    let paths = wx_paths::AppPaths::new()?;
    let cache_root = paths.cache_root();
    let mut candidates: Vec<(PathBuf, String)> = Vec::new();
    for entry in std::fs::read_dir(cache_root)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let dir_name = entry.file_name().to_string_lossy().into_owned();
        if let Some(account) = account {
            let id = wx_keychain::AccountId::parse(&dir_name);
            if dir_name != account && !id.matches(account) {
                continue;
            }
        }
        let sns_db = entry.path().join("db_storage").join("sns").join("sns.db");
        if sns_db.is_file() {
            candidates.push((sns_db, dir_name));
        }
    }
    if candidates.is_empty() {
        return Err(format!(
            "no sns.db found under {}; run `wx-cli decrypt` first or pass --db",
            cache_root.display()
        )
        .into());
    }

    // Prefer the fullest database (multi-account caches may hold a stale
    // secondary account with only a handful of rows).
    let mut best: Option<(PathBuf, String, i64, u64)> = None;
    for (sns_db, dir_name) in candidates {
        let count = wx_db::open_sns_db(&sns_db)
            .and_then(|c| wx_db::count_moments(&c))
            .unwrap_or(-1);
        let mtime = std::fs::metadata(&sns_db)
            .and_then(|m| m.modified())
            .map(|t| {
                t.duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0)
            })
            .unwrap_or(0);
        let better = match &best {
            None => true,
            Some((_, _, bc, bm)) => (count, mtime) > (*bc, *bm),
        };
        if better {
            best = Some((sns_db, dir_name, count, mtime));
        }
    }
    let (sns_db, dir_name, _, _) = best.unwrap();

    let me_id = match me {
        Some(m) => m,
        None => infer_base_wxid(&dir_name),
    };
    eprintln!("Auto-detected account: {dir_name}");
    let contact_db = sns_db
        .parent()
        .and_then(|p| p.parent())
        .map(|p| p.join("contact").join("contact.db"));
    Ok((sns_db, me_id, contact_db))
}

/// `<cache>/<account>/db_storage/sns/sns.db` → own wxid from the account dir.
fn infer_me_from_db_path(db: &Path) -> String {
    let components: Vec<&str> = db
        .components()
        .filter_map(|c| c.as_os_str().to_str())
        .collect();
    if let Some(pos) = components.iter().position(|c| *c == "db_storage") {
        if pos > 0 {
            return infer_base_wxid(components[pos - 1]);
        }
    }
    String::new()
}

/// Best-effort own-wxid inference from a cache account directory name.
///
/// Prefers the confirmed base wxid from the live WeChat account scan
/// (`all_users/login` signal); falls back to alias/base parsing of the
/// directory name itself.
fn infer_base_wxid(dir_name: &str) -> String {
    if let Ok(accounts) = wx_keychain::find_account_dirs() {
        if let Some(a) = accounts.iter().find(|a| a.account_id == dir_name) {
            return a.base_wxid.clone();
        }
    }
    let id = wx_keychain::AccountId::parse(dir_name);
    id.alias_candidate()
        .unwrap_or_else(|| id.base_for_account_dir())
        .to_string()
}

/// Write `moments.js` (`window.MOMENTS = {...}`) and the self-contained
/// `index.html`. Returns both file paths.
fn write_output(
    out_dir: &Path,
    archive: &wx_db::MomentArchive,
) -> Result<(PathBuf, PathBuf), Box<dyn std::error::Error>> {
    std::fs::create_dir_all(out_dir)?;

    let mut js = String::from("window.MOMENTS = ");
    js.push_str(&serde_json::to_string(archive)?);
    js.push_str(";\n");
    let js_path = out_dir.join("moments.js");
    std::fs::write(&js_path, js)?;

    let html_path = out_dir.join("index.html");
    std::fs::write(&html_path, HTML_TEMPLATE)?;
    Ok((js_path, html_path))
}

const HTML_TEMPLATE: &str = r#"<!DOCTYPE html>
<html lang="zh-CN">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>朋友圈备份</title>
<style>
:root { --bg:#0f1115; --card:#1a1d24; --line:#2a2e38; --fg:#e6e6e6; --dim:#8a8f9c; --accent:#5b9dff; }
* { box-sizing:border-box; margin:0; padding:0; }
body { background:var(--bg); color:var(--fg); font:14px/1.7 -apple-system,"PingFang SC","Microsoft YaHei",sans-serif; }
.wrap { max-width:760px; margin:0 auto; padding:16px; }
header { padding:20px 0 12px; }
h1 { font-size:20px; }
.meta { color:var(--dim); font-size:12px; margin-top:4px; }
.controls { display:flex; gap:8px; flex-wrap:wrap; margin:14px 0; position:sticky; top:0; background:var(--bg); padding:10px 0; z-index:9; }
.controls input, .controls select, .controls button {
  background:var(--card); color:var(--fg); border:1px solid var(--line); border-radius:8px; padding:7px 10px; font-size:13px; }
.controls input { flex:1; min-width:160px; }
.controls button.active { border-color:var(--accent); color:var(--accent); }
.card { background:var(--card); border:1px solid var(--line); border-radius:12px; padding:12px 14px; margin-bottom:10px; cursor:pointer; }
.card .head { display:flex; gap:8px; align-items:baseline; flex-wrap:wrap; font-size:12px; color:var(--dim); }
.card .head .author { color:var(--accent); font-size:13px; font-weight:600; }
.card .text { margin-top:6px; white-space:pre-wrap; word-break:break-word; }
.card .badges { margin-top:6px; display:flex; gap:6px; flex-wrap:wrap; }
.badge { font-size:11px; color:var(--dim); border:1px solid var(--line); border-radius:6px; padding:1px 6px; }
.badge.me { color:#ffd166; border-color:#ffd16655; }
.detail { display:none; margin-top:10px; border-top:1px solid var(--line); padding-top:10px; font-size:13px; }
.card.open .detail { display:block; }
.detail a { color:var(--accent); word-break:break-all; display:block; margin:4px 0; }
.detail .cm { color:var(--dim); margin:3px 0; }
.detail .cm b { color:var(--fg); font-weight:600; }
.empty { text-align:center; color:var(--dim); padding:40px 0; }
</style>
</head>
<body>
<div class="wrap">
<header>
  <h1>朋友圈备份</h1>
  <div class="meta" id="meta">加载中…</div>
</header>
<div class="controls">
  <input id="q" type="search" placeholder="搜索全文…">
  <select id="author"><option value="">全部作者</option></select>
  <button id="btnAll" class="active">全部</button>
  <button id="btnMe">仅自己</button>
</div>
<div id="list"></div>
<div class="empty" id="empty" style="display:none">没有匹配的朋友圈</div>
</div>
<script src="moments.js"></script>
<script>
const D = window.MOMENTS, items = D.items;
const esc = s => String(s??"").replace(/[&<>"']/g, c => ({"&":"&amp;","<":"&lt;",">":"&gt;",'"':"&quot;","'":"&#39;"}[c]));
const fmt = ts => ts ? new Date(ts*1000).toLocaleString("zh-CN",{hour12:false}) : "";
const state = { q:"", author:"", meOnly:false };
const meId = (items.find(i=>i.is_me)||{}).author_id || "";

document.getElementById("meta").textContent =
  `共 ${D.meta.total} 条 · ${D.meta.author_count} 位作者 · ` +
  `${fmt(D.meta.ts_min)} ~ ${fmt(D.meta.ts_max)}`;

const sel = document.getElementById("author");
[...new Set(items.map(i=>i.author_name||i.author_id))].sort().forEach(a=>{
  const o=document.createElement("option"); o.value=o.textContent=a; sel.appendChild(o);
});
document.getElementById("q").oninput = e => { state.q = e.target.value; render(); };
sel.onchange = e => { state.author = e.target.value; render(); };
const bAll=document.getElementById("btnAll"), bMe=document.getElementById("btnMe");
bAll.onclick = () => { state.meOnly=false; bAll.classList.add("active"); bMe.classList.remove("active"); render(); };
bMe.onclick = () => { state.meOnly=true; bMe.classList.add("active"); bAll.classList.remove("active"); render(); };

function filtered(){
  return items.filter(i=>{
    if(state.meOnly && !i.is_me) return false;
    if(state.author && (i.author_name||i.author_id)!==state.author) return false;
    if(state.q){
      const hay = (i.text+" "+(i.author_name||i.author_id)+" "+
        i.comments.map(c=>c.user+" "+c.text).join(" "));
      if(!hay.toLowerCase().includes(state.q.toLowerCase())) return false;
    }
    return true;
  });
}

function render(){
  const list=document.getElementById("list");
  const rows=filtered();
  document.getElementById("empty").style.display = rows.length?"none":"block";
  list.innerHTML = rows.map((i,idx)=>`
  <div class="card" data-i="${idx}">
    <div class="head">
      <span class="author">${esc(i.author_name||i.author_id)}</span>
      ${i.is_me?'<span class="badge me">我</span>':""}
      <span>${esc(fmt(i.ts))}</span>
      ${i.location?'<span class="badge">📍有定位</span>':""}
      ${i.source?`<span class="badge">来源：${esc(i.source)}</span>`:""}
    </div>
    <div class="text">${esc(i.text)||'<span style="color:var(--dim)">（无文字）</span>'}</div>
    <div class="badges">
      ${i.media.length?`<span class="badge">媒体 × ${i.media.length}</span>`:""}
      ${i.likes.length?`<span class="badge">赞 ${i.likes.length}</span>`:""}
      ${i.comments.length?`<span class="badge">评论 ${i.comments.length}</span>`:""}
    </div>
    <div class="detail">
      ${i.media.map(m=>`<a href="${esc(m.url||m.thumb)}" target="_blank" rel="noopener">[${esc(m.kind)}] ${esc(m.thumb||m.url)}</a>`).join("")}
      ${i.likes.length?`<div class="cm">❤ ${esc(i.likes.join("、"))}</div>`:""}
      ${i.comments.map(c=>`<div class="cm"><b>${esc(c.user)}</b>：${esc(c.text)} <span style="opacity:.7">${esc(fmt(c.ts))}</span></div>`).join("")}
    </div>
  </div>`).join("");
  list.querySelectorAll(".card").forEach(el=>el.onclick=()=>el.classList.toggle("open"));
}
render();
</script>
</body>
</html>
"#;

#[cfg(test)]
mod tests {
    use super::*;

    const FULL_XML: &str = "<SnsDataItem><TimelineObject><id>9900000000000000001</id><username>wxid_friend1</username><createTime>1700000001</createTime><contentDesc>今天天气不错，去爬山了。</contentDesc><location latitude=\"39.9042\" longitude=\"116.4074\"/><sourceNickName></sourceNickName><ContentObject><type>3</type><mediaList><media><thumb>http://thumb1/150</thumb><url>http://img1/0</url></media></mediaList></ContentObject></TimelineObject></SnsDataItem>";

    fn sample_archive() -> wx_db::MomentArchive {
        let rows: Vec<(i64, String, Option<String>)> = vec![
            (
                1,
                "alias_demo".to_string(),
                Some(FULL_XML.replace("wxid_friend1", "alias_demo")),
            ),
            (2, "wxid_friend1".to_string(), Some(FULL_XML.to_string())),
        ];
        let (mut items, mut stats) = wx_db::parse_moments(&rows, "alias_demo");
        stats.with_interactions = 1;
        items[0].author_name = "我自己".to_string();
        items[0].likes = vec!["点赞人".to_string()];
        items[0].comments = vec![wx_db::MomentComment {
            user: "评论人".to_string(),
            text: "好棒".to_string(),
            ts: 1700000003,
        }];
        wx_db::MomentArchive {
            meta: wx_db::MomentMeta::from_stats(&stats, "alias_demo", 1_800_000_000),
            items,
        }
    }

    #[test]
    fn write_output_emits_js_and_html() {
        let tmp = tempfile::tempdir().unwrap();
        let out = tmp.path().join("out");
        let (js_path, html_path) = write_output(&out, &sample_archive()).unwrap();

        let js = std::fs::read_to_string(&js_path).unwrap();
        assert!(js.starts_with("window.MOMENTS = "));
        assert!(js.ends_with(";\n"));
        let payload: serde_json::Value = serde_json::from_str(
            js.trim_start_matches("window.MOMENTS = ")
                .trim_end_matches(";\n"),
        )
        .unwrap();
        assert_eq!(payload["meta"]["total"], 2);
        assert_eq!(payload["meta"]["me"], "alias_demo");
        assert_eq!(payload["items"][0]["author_name"], "我自己");
        assert_eq!(payload["items"][0]["likes"][0], "点赞人");
        assert_eq!(payload["items"][0]["comments"][0]["user"], "评论人");
        let mine: Vec<_> = payload["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|i| i["is_me"].as_bool().unwrap())
            .collect();
        assert_eq!(mine.len(), 1);

        let html = std::fs::read_to_string(&html_path).unwrap();
        assert!(html.contains("moments.js"));
        assert!(html.contains("搜索"));
        assert!(html.contains("仅自己"));
        assert!(html.contains("朋友圈备份"));
    }

    #[test]
    fn infer_me_from_db_path_uses_account_dir() {
        let db = Path::new("/cache/alias_demo_f3d3/db_storage/sns/sns.db");
        assert_eq!(infer_me_from_db_path(db), "alias_demo");
        let db = Path::new("/cache/wxid_demoaccount_d1b0/db_storage/sns/sns.db");
        assert_eq!(infer_me_from_db_path(db), "wxid_demoaccount");
        // Unknown layout → empty string (no is_me marking).
        assert_eq!(infer_me_from_db_path(Path::new("/tmp/sns.db")), "");
    }
}
