//! The Python server's tests, case for case.

use crate::index::{Index, Only, ScanConfig, build, pack, shown};
use crate::login::{LOGIN, Logins, Refused};
use crate::search::{exts, matches, me, parse, search};
use crate::update::{Updater, asset, newer};
use crate::{App, certificate, serve};
use axum::extract::{Form, State};
use axum::routing::post;
use base64::Engine;
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::net::TcpListener;
use std::path::Path;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, UNIX_EPOCH};
use tempfile::TempDir;

const FILES: &[&str] = &[
    "video/Movies/Alien.MKV",
    "video/Movies/@eaDir/Alien.MKV/SYNOVIDEO_VIDEO_SCREENSHOT.jpg",
    "video/#recycle/old.mkv",
    "photo/2024/猫咪.jpg",
    "photo/2024/dog.jpg",
    "docs/alien-notes.txt",
    "docs/gone.txt",
    "docs/[2024] 年度 报告.docx",
    "docs/报告 年度.xlsx",
];

fn tree(files: &[&str]) -> TempDir {
    let root = TempDir::new().unwrap();
    for p in files {
        let f = root.path().join(p);
        fs::create_dir_all(f.parent().unwrap()).unwrap();
        fs::write(f, "x").unwrap();
    }
    root
}

fn scan_config(root: &Path) -> ScanConfig {
    ScanConfig {
        root: root.to_path_buf(),
        skip_shares: HashSet::from(["homes".to_owned()]),
    }
}

fn scan(root: &Path) -> Index {
    build(&scan_config(root), None)
}

fn fixture() -> (TempDir, Index) {
    let root = tree(FILES);
    let ix = scan(root.path());
    (root, ix)
}

fn results(ix: &Index, q: &str) -> Vec<Value> {
    search(ix, "DS", q, &None)["results"].as_array().unwrap().clone()
}

fn names(ix: &Index, q: &str) -> Vec<String> {
    results(ix, q)
        .iter()
        .map(|r| r["name"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn substring_ignores_case_and_sorts_by_name() {
    let (_root, ix) = fixture();
    assert_eq!(names(&ix, "ALIEN"), ["alien-notes.txt", "Alien.MKV"]);
}

#[test]
fn synology_metadata_and_recycle_bin_skipped() {
    let (_root, ix) = fixture();
    let everything = names(&ix, "");
    for n in ["SYNOVIDEO_VIDEO_SCREENSHOT.jpg", "old.mkv", "@eaDir"] {
        assert!(!everything.contains(&n.to_owned()), "{n}");
    }
}

#[test]
fn wildcard_matches_whole_name() {
    let (_root, ix) = fixture();
    assert_eq!(names(&ix, "*.jpg"), ["dog.jpg", "猫咪.jpg"]);
    assert!(names(&ix, "*.mk").is_empty());
}

#[test]
fn and_not() {
    let (_root, ix) = fixture();
    assert_eq!(names(&ix, "jpg !dog"), ["猫咪.jpg"]);
    assert_eq!(names(&ix, "alien txt"), ["alien-notes.txt"]);
}

#[test]
fn path_term() {
    let (_root, ix) = fixture();
    assert_eq!(names(&ix, "movies\\"), ["Alien.MKV"]);
    assert_eq!(names(&ix, "photo/ 猫"), ["猫咪.jpg"]);
}

#[test]
fn unc_path_size_and_folders() {
    let (_root, ix) = fixture();
    let r: HashMap<String, Value> = results(&ix, "")
        .into_iter()
        .map(|x| (x["name"].as_str().unwrap().to_owned(), x))
        .collect();
    assert_eq!(r["Alien.MKV"]["path"], "\\\\DS\\video\\Movies");
    assert_eq!(r["Alien.MKV"]["size"], 1);
    assert!(r["Movies"]["size"].is_null());
    assert_eq!(r["video"]["path"], "\\\\DS");
}

#[test]
fn size_and_date_come_from_the_scan() {
    // a search reads no disk: a file deleted since the scan stays listed, as scanned, until the next scan
    let (root, ix) = fixture();
    fs::remove_file(root.path().join("docs/gone.txt")).unwrap();
    let [r] = &results(&ix, "gone")[..] else {
        panic!("one result")
    };
    assert_eq!(r["size"], 1);
    assert!(r["mtime"].as_f64().unwrap() > 0.0);
}

#[test]
fn or_binds_tighter_than_and() {
    let (_root, ix) = fixture();
    assert_eq!(names(&ix, "jpg dog|txt"), ["dog.jpg"]);
    assert_eq!(names(&ix, "jpg dog | txt"), ["dog.jpg"]);
}

#[test]
fn groups() {
    let (_root, ix) = fixture();
    assert_eq!(names(&ix, "<dog|alien> !txt"), ["Alien.MKV", "dog.jpg"]);
    assert_eq!(names(&ix, "jpg !<dog|alien>"), ["猫咪.jpg"]);
}

#[test]
fn quotes_keep_spaces_and_operators() {
    let (_root, ix) = fixture();
    assert_eq!(names(&ix, "年度 报告"), ["[2024] 年度 报告.docx", "报告 年度.xlsx"]);
    assert_eq!(names(&ix, "\"年度 报告\""), ["[2024] 年度 报告.docx"]);
    assert!(names(&ix, "\"dog|txt\"").is_empty());
}

#[test]
fn brackets_are_literal_in_wildcards() {
    let (_root, ix) = fixture();
    assert_eq!(names(&ix, "[2024]*"), ["[2024] 年度 报告.docx"]); // a character class would also match "2024"
}

#[test]
fn modifiers() {
    let (_root, ix) = fixture();
    assert_eq!(names(&ix, "ext:docx;XLSX"), ["[2024] 年度 报告.docx", "报告 年度.xlsx"]);
    assert_eq!(names(&ix, "folder:"), ["2024", "docs", "Movies", "photo", "video"]);
    assert!(names(&ix, "file:movies").is_empty());
    assert_eq!(names(&ix, "case:alien"), ["alien-notes.txt"]);
    assert_eq!(names(&ix, r"regex:^dog\."), ["dog.jpg"]);
    assert_eq!(names(&ix, r"regex:^\D+\.JPG$"), ["dog.jpg", "猫咪.jpg"]);
    assert!(names(&ix, "regex:dog(").is_empty()); // half-typed pattern, no crash
    assert_eq!(names(&ix, "path:movies"), ["Alien.MKV", "Movies"]);
}

#[test]
fn exts_counts_files_most_first() {
    let (_root, ix) = fixture();
    let e = exts(&ix, &None);
    let list = e["exts"].as_array().unwrap();
    let got: HashMap<&str, u64> = list
        .iter()
        .map(|x| (x["ext"].as_str().unwrap(), x["count"].as_u64().unwrap()))
        .collect();
    assert_eq!(
        got,
        HashMap::from([("jpg", 2), ("txt", 2), ("mkv", 1), ("docx", 1), ("xlsx", 1)])
    );
    let counts: Vec<u64> = list.iter().map(|x| x["count"].as_u64().unwrap()).collect();
    assert!(counts.is_sorted_by(|a, b| a >= b));
    assert!(Arc::ptr_eq(&e, &exts(&ix, &None))); // counted once per scan
}

#[test]
fn path_terms() {
    let (_root, ix) = fixture();
    assert_eq!(names(&ix, "movies\\ali"), ["Alien.MKV"]);
    assert_eq!(names(&ix, "\\alien"), ["alien-notes.txt", "Alien.MKV"]);
    assert_eq!(names(&ix, "\\\\ds\\video\\*"), ["Movies"]); // * stops at a separator
    assert_eq!(names(&ix, "\\\\ds\\video\\**"), ["Alien.MKV", "Movies"]);
}

#[test]
fn fast_path_matches_full_scan() {
    // every entry as candidates takes the hop over all names; one left out makes each term test entry by entry
    let (_root, ix) = fixture();
    let n = ix.len() as u32;
    for q in [
        "alien",
        "*.jpg",
        "dog*",
        "ext:jpg;txt",
        "a|o",
        "[2024]*",
        "报告",
        "case:Alien",
        "zzz",
    ] {
        let mut fast = matches(&parse(q), &ix, "DS", (0..n).collect());
        fast.retain(|&i| i != 0);
        assert_eq!(matches(&parse(q), &ix, "DS", (1..n).collect()), fast, "{q}");
    }
}

fn flat(names: &[&str]) -> Index {
    let n = names.len();
    pack(
        names.iter().map(|s| s.to_string()).collect(),
        vec![0; n],
        vec![false; n],
        vec![String::new()],
        0.0,
        vec![],
        vec![],
        vec![],
        vec![],
        0,
    )
}

fn find(ix: &Index, q: &str) -> Vec<String> {
    matches(&parse(q), ix, "DS", (0..ix.len() as u32).collect())
        .iter()
        .map(|&i| ix.names.get(i as usize).to_owned())
        .collect()
}

#[test]
fn chinese_dates_and_full_width_symbols_are_plain_text() {
    let ix = flat(&[
        "2026.11.1 会议纪要.docx",
        "2026.11.01 报价单.xlsx",
        "2026.11.15 发票.pdf",
        "2026-11-01 合同.pdf",
        "2026年11月1日 通知.docx",
        "《三体》全集.pdf",
        "合同、发票.zip",
        "“终版”方案！.pptx",
        "ＡＢＣ.txt",
    ]);
    assert_eq!(
        find(&ix, "2026.11"),
        [
            "2026.11.01 报价单.xlsx",
            "2026.11.1 会议纪要.docx",
            "2026.11.15 发票.pdf"
        ]
    );
    assert_eq!(
        find(&ix, "2026.11.1"),
        ["2026.11.1 会议纪要.docx", "2026.11.15 发票.pdf"]
    ); // substring, as in Everything
    assert_eq!(find(&ix, "\"2026.11.1 \""), ["2026.11.1 会议纪要.docx"]);
    assert_eq!(
        find(&ix, "*2026?11?01*"),
        ["2026-11-01 合同.pdf", "2026.11.01 报价单.xlsx"]
    );
    assert_eq!(find(&ix, "11月1日"), ["2026年11月1日 通知.docx"]);
    assert_eq!(find(&ix, "《三体》"), ["《三体》全集.pdf"]); // full-width 《》 are not < > groups
    assert_eq!(find(&ix, "合同、"), ["合同、发票.zip"]); // 、 is not a path separator
    assert_eq!(find(&ix, "“终版”方案！"), ["“终版”方案！.pptx"]);
    assert_eq!(find(&ix, "合同\u{3000}pdf"), ["2026-11-01 合同.pdf"]); // IME full-width space = AND
    assert_eq!(find(&ix, "ａｂｃ"), ["ＡＢＣ.txt"]);
    assert!(find(&ix, "abc").is_empty()); // no full-width/half-width folding, as in Everything
}

/// xorshift: enough randomness for a test, without a dependency.
struct Rnd(u64);

impl Rnd {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
}

#[test]
fn any_substring_finds_exactly_the_names_containing_it() {
    let mut rnd = Rnd(7);
    let parts = [
        "2026.11.1",
        "2026.11.01",
        "2026-11-1",
        "2026年11月1日",
        "合同",
        "报价单",
        "会议纪要",
        "Final",
        "_",
        " ",
        "（终版）",
        "v2",
        "ǅ",
        "İ",
        "Σ",
    ];
    let tails = [".docx", ".xlsx", ".pdf", ""];
    let names: Vec<String> = (0..3000)
        .map(|_| (0..3).map(|_| parts[rnd.below(parts.len())]).collect::<String>() + tails[rnd.below(4)])
        .collect();
    let ix = flat(&names.iter().map(String::as_str).collect::<Vec<_>>());
    for _ in 0..300 {
        let n: Vec<char> = names[rnd.below(names.len())].chars().collect();
        let a = rnd.below(n.len());
        let s: String = n[a..(a + 1 + rnd.below(12)).min(n.len())].iter().collect();
        let want: Vec<u32> = (0..ix.len())
            .filter(|&i| ix.lows.get(i).contains(&s.to_lowercase()))
            .map(|i| i as u32)
            .collect();
        assert_eq!(
            matches(&parse(&format!("\"{s}\"")), &ix, "DS", (0..ix.len() as u32).collect()),
            want,
            "{s}"
        );
    }
}

#[test]
fn odd_queries_do_not_crash() {
    let (_root, ix) = fixture();
    for q in [
        "|",
        "<",
        ">",
        "!",
        "\"",
        "a||b",
        "<<a",
        "a>>",
        "! <",
        "ext:",
        "*",
        "**\\",
        "file:folder:x",
    ] {
        search(&ix, "DS", q, &None);
    }
    assert_eq!(search(&Index::empty(), "DS", "alien|*.jpg ext:pdf", &None)["total"], 0); // before the first scan
}

// The default docker-compose.yml mounts all of /volume1 as /data/volume1: shares are its top folders.

#[test]
fn volume_folder_is_dropped_from_paths() {
    let root = tree(&[
        "volume1/video/Movies/Alien.mkv",
        "volume1/@appstore/pkg/app.bin",
        "volume1/docs/#recycle/old.txt",
        "volume2/photo/猫.jpg",
    ]);
    let ix = scan(root.path());
    let r: HashMap<String, String> = results(&ix, "")
        .iter()
        .map(|x| {
            (
                x["name"].as_str().unwrap().to_owned(),
                x["path"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert_eq!(r["Alien.mkv"], "\\\\DS\\video\\Movies");
    assert_eq!(r["猫.jpg"], "\\\\DS\\photo");
    assert_eq!(r["video"], "\\\\DS"); // a shared folder, at the NAS root like \\DS\video
    assert!(!r.contains_key("volume1"));
    assert!(!r.contains_key("app.bin")); // Synology's @ folders, also at the volume's top
    assert!(!r.contains_key("old.txt"));
    assert_eq!(names(&ix, "video\\ alien"), ["Alien.mkv"]);
}

#[test]
fn homes_left_out_of_a_whole_volume() {
    let root = tree(&[
        "volume1/homes/mei/diary.txt",
        "volume1/docs/homes/plan.txt",
        "volume1/docs/report.txt",
    ]);
    let all = names(&scan(root.path()), "");
    assert!(!all.contains(&"diary.txt".to_owned())); // every user's own folder, at the volume's top
    assert!(all.contains(&"plan.txt".to_owned())); // a folder called homes inside a share is ordinary
    assert!(all.contains(&"report.txt".to_owned()));
    let none = ScanConfig {
        root: root.path().to_path_buf(),
        skip_shares: HashSet::new(),
    }; // SKIP_SHARES "" indexes homes
    assert!(names(&build(&none, None), "").contains(&"diary.txt".to_owned()));
}

#[test]
fn a_homes_share_mounted_on_its_own_is_searched() {
    let root = tree(&["homes/mei/diary.txt"]);
    let paths: Vec<Value> = results(&scan(root.path()), "diary")
        .iter()
        .map(|r| r["path"].clone())
        .collect();
    assert_eq!(paths, [json!("\\\\DS\\homes\\mei")]);
}

#[test]
fn a_check_finds_what_a_full_scan_finds_listing_only_changed_folders() {
    // Between full scans, a check lists again only the folders whose date modified changed.
    let root = tree(&[
        "volume1/docs/a/old.txt",
        "volume1/docs/b/c/deep.txt",
        "volume1/video/x.mkv",
    ]);
    let cfg = scan_config(root.path());
    fn settle(d: &Path) {
        // dates from long ago: a folder changed in the last 2 s is listed again at every check
        fs::File::open(d)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(1_000_000_000))
            .unwrap();
        for e in fs::read_dir(d).unwrap().flatten() {
            if e.file_type().unwrap().is_dir() {
                settle(&e.path());
            }
        }
    }
    fn entries(ix: &Index) -> Vec<(String, String, i64)> {
        // sizes, not dates: a folder's own date is only refreshed by a full scan
        let mut v: Vec<_> = (0..ix.len())
            .map(|i| {
                (
                    ix.names.get(i).to_owned(),
                    ix.dirs[ix.parent[i] as usize].clone(),
                    ix.size[i],
                )
            })
            .collect();
        v.sort();
        v
    }
    settle(root.path());
    let ix = build(&cfg, None);
    assert_eq!(build(&cfg, Some(&ix)).listed, 0); // nothing changed: only one stat per folder
    let p = |s: &str| root.path().join(s);
    fs::write(p("volume1/docs/a/new.txt"), "x").unwrap();
    fs::rename(p("volume1/docs/b/c"), p("volume1/docs/b/d")).unwrap(); // its content moves along
    fs::remove_file(p("volume1/video/x.mkv")).unwrap();
    let ix = build(&cfg, Some(&ix));
    assert_eq!(entries(&ix), entries(&build(&cfg, None)));
    assert_eq!(ix.listed, 4); // a, b, b/d (new), video; docs and the root are copied
    assert!(entries(&ix).contains(&("deep.txt".to_owned(), "/docs/b/d".to_owned(), 1)));
    assert!(!names(&ix, "x.mkv").contains(&"x.mkv".to_owned()));
}

// DSM_URL set: each person logs in with their NAS account and finds only the shares DSM lets them open.

type Calls = Arc<Mutex<Vec<(String, String)>>>;

/// DSM's /webapi/entry.cgi: login, list_share, logout, for a few accounts. Returns its URL and the calls it got.
async fn fake_dsm() -> (String, Calls) {
    async fn entry(State(calls): State<Calls>, Form(p): Form<HashMap<String, String>>) -> String {
        let accounts = HashMap::from([("婉", "pw"), ("梅", "a:b"), ("2fa", "x"), ("nofs", "x")]);
        let shares = HashMap::from([("婉", vec!["婉", "监控", "home"]), ("梅", vec!["梅"]), ("nofs", vec![])]);
        let who = p.get("account").or(p.get("_sid")).cloned().unwrap_or_default();
        calls.lock().unwrap().push((p["method"].clone(), who.clone()));
        let reply = match p["method"].as_str() {
            "login" => {
                let ok = accounts.get(who.as_str()) == Some(&p["passwd"].as_str()) && p["session"] == "FileStation";
                if ok && who == "2fa" {
                    json!({"success": false, "error": {"code": 403}})
                } else if ok {
                    json!({"success": true, "data": {"sid": who}})
                } else {
                    json!({"success": false, "error": {"code": 400}})
                }
            }
            "list_share" if who == "nofs" => json!({"success": false, "error": {"code": 105}}),
            "list_share" => json!({"success": true, "data": {"offset": 0, "total": 1, "shares":
                shares[who.as_str()].iter().map(|s| json!({"isdir": true, "name": s, "path": format!("/{s}")})).collect::<Vec<_>>()}}),
            _ => json!({"success": true}),
        };
        reply.to_string()
    }
    let calls = Calls::default();
    let app = axum::Router::new()
        .route("/webapi/entry.cgi", post(entry))
        .with_state(calls.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async { axum::serve(listener, app).await.unwrap() });
    (url, calls)
}

fn basic(credentials: &str) -> String {
    // UTF-8, as NasSearch.exe sends it
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(credentials)
    )
}

fn set(xs: &[&str]) -> Only {
    Some(Arc::new(xs.iter().map(|s| s.to_string()).collect::<BTreeSet<_>>()))
}

async fn login(logins: &Logins, who: &str) -> Result<Only, Refused> {
    logins.login(&basic(who), "10.0.0.2", Instant::now()).await
}

#[tokio::test]
async fn dsm_says_which_shares_and_is_asked_once() {
    let (url, calls) = fake_dsm().await;
    let logins = Logins::new(&url, Duration::from_secs(4));
    assert_eq!(login(&logins, "婉:pw").await, Ok(set(&["婉", "监控", "home"])));
    assert_eq!(login(&logins, "梅:a:b").await, Ok(set(&["梅"]))); // the password may hold a ':'
    login(&logins, "婉:pw").await.unwrap();
    let want: Vec<(String, String)> = [
        ("login", "婉"),
        ("list_share", "婉"),
        ("logout", "婉"),
        ("login", "梅"),
        ("list_share", "梅"),
        ("logout", "梅"),
    ]
    .iter()
    .map(|(a, b)| (a.to_string(), b.to_string()))
    .collect();
    assert_eq!(*calls.lock().unwrap(), want);
    let later = Instant::now() + LOGIN + Duration::from_secs(60);
    logins.login(&basic("婉:pw"), "10.0.0.2", later).await.unwrap();
    assert_eq!(calls.lock().unwrap().len(), 9);
}

#[tokio::test]
async fn refusals() {
    let (url, calls) = fake_dsm().await;
    let logins = Logins::new(&url, Duration::from_secs(4));
    for (who, code) in [("婉:wrong", 401), ("nobody:pw", 401), ("2fa:x", 403), ("nofs:x", 403)] {
        assert_eq!(login(&logins, who).await.unwrap_err().code, code, "{who}");
    }
    for junk in ["", "Basic", "Basic %%%", "Bearer abc"] {
        assert_eq!(
            logins.login(junk, "10.0.0.2", Instant::now()).await.unwrap_err().code,
            401,
            "{junk}"
        );
    }
    let n = calls.lock().unwrap().len();
    assert!(login(&logins, "婉:wrong").await.is_err()); // a wrong password is not sent to DSM again
    assert_eq!(calls.lock().unwrap().len(), n);
}

#[tokio::test]
async fn too_many_fails_stop_before_dsm_blocks_this_server() {
    let (url, calls) = fake_dsm().await;
    let logins = Logins::new(&url, Duration::from_secs(4));
    for i in 0..5 {
        assert!(login(&logins, &format!("婉:wrong{i}")).await.is_err());
    }
    let n = calls.lock().unwrap().len();
    assert_eq!(login(&logins, "婉:pw").await.unwrap_err().code, 429);
    assert_eq!(calls.lock().unwrap().len(), n);
    let other = logins.login(&basic("婉:pw"), "10.0.0.3", Instant::now()).await; // other PCs go on
    assert_eq!(other, Ok(set(&["婉", "监控", "home"])));
}

#[tokio::test]
async fn unreachable_dsm_answers_everyone_at_once_for_30_seconds() {
    let silent = TcpListener::bind("127.0.0.1:0").unwrap(); // accepts connections, never answers
    let logins = Logins::new(
        &format!("http://{}", silent.local_addr().unwrap()),
        Duration::from_millis(300),
    );
    let start = Instant::now();
    let mut last = None;
    for who in ["婉:pw", "梅:a:b", "婉:pw"] {
        // only the first waits for the timeout
        let e = login(&logins, who).await.unwrap_err();
        assert_eq!(e.code, 502);
        last = Some(e);
    }
    assert!(start.elapsed() < Duration::from_millis(600));
    assert!(last.unwrap().why.contains("连不上群晖"));
    // no fault of the logins: no step towards the 5-fail stop (the 6th would be 429 otherwise)
    let later = Instant::now() + Duration::from_secs(31);
    let start = Instant::now();
    assert_eq!(
        logins.login(&basic("婉:pw"), "10.0.0.2", later).await.unwrap_err().code,
        502
    );
    assert!(start.elapsed() >= Duration::from_millis(300)); // 30 s on, DSM is asked again
}

#[tokio::test]
async fn each_login_finds_only_its_shares() {
    let (url, _) = fake_dsm().await;
    let logins = Logins::new(&url, Duration::from_secs(4));
    let root = tree(&[
        "volume1/婉/顺德25/报检.docx",
        "volume1/婉/合同.pdf",
        "volume1/梅/合同.pdf",
        "volume1/梅/私人.xlsx",
        "volume1/监控/2025.mp4",
    ]);
    let ix = scan(root.path());
    let wan = login(&logins, "婉:pw").await.unwrap();
    let mei = login(&logins, "梅:a:b").await.unwrap();
    let found = |only: &Only, q: &str| {
        let mut v: Vec<String> = search(&ix, "DS", q, only)["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                format!(
                    "{}\\{}",
                    r["path"].as_str().unwrap().trim_start_matches("\\\\DS"),
                    r["name"].as_str().unwrap()
                )
            })
            .collect();
        v.sort();
        v
    };
    assert_eq!(found(&wan, "合同"), ["\\婉\\合同.pdf"]);
    assert_eq!(found(&mei, "合同"), ["\\梅\\合同.pdf"]);
    assert_eq!(
        found(&wan, ""),
        [
            "\\婉",
            "\\婉\\合同.pdf",
            "\\婉\\顺德25",
            "\\婉\\顺德25\\报检.docx",
            "\\监控",
            "\\监控\\2025.mp4"
        ]
    );
    assert!(found(&wan, "\\梅\\").is_empty()); // path terms too
    assert_eq!(search(&ix, "DS", "", &wan)["indexed"], 6);
    let e = exts(&ix, &mei);
    let got: HashMap<&str, u64> = e["exts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| (x["ext"].as_str().unwrap(), x["count"].as_u64().unwrap()))
        .collect();
    assert_eq!(got, HashMap::from([("pdf", 1), ("xlsx", 1)]));
    assert_eq!(me(&ix, "婉", &wan)["shares"], json!(["婉", "监控"])); // DSM's home is not indexed
}

static RESTARTS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn count_restart(_: &Path) {
    RESTARTS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
}

/// An updater whose GitHub never answers.
fn no_updates() -> Updater {
    Updater::new("http://127.0.0.1:9/latest", "/nonexistent/nas-search".into(), "1.0.0")
}

/// Serves an App over root on a free port; returns its base URL.
fn start(root: &Path, dsm_url: &str, tls: Option<(std::path::PathBuf, std::path::PathBuf)>) -> String {
    start_with(root, dsm_url, tls, no_updates())
}

fn start_with(
    root: &Path,
    dsm_url: &str,
    tls: Option<(std::path::PathBuf, std::path::PathBuf)>,
    updater: Updater,
) -> String {
    let cfg = scan_config(root);
    let app = Arc::new(App {
        nas: "DS".to_owned(),
        index: RwLock::new(build(&cfg, None)),
        scan: cfg,
        scan_minutes: 30.0,
        check_minutes: 1.0,
        logins: Logins::new(dsm_url, Duration::from_secs(4)),
        updater,
        restart: count_restart,
    });
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!(
        "{}://{}",
        if tls.is_some() { "https" } else { "http" },
        listener.local_addr().unwrap()
    );
    tokio::spawn(serve(app, listener, tls));
    base
}

async fn get(base: &str, path: &str, who: Option<&str>) -> (u16, String, reqwest::header::HeaderMap) {
    let mut req = reqwest::Client::new().get(format!("{base}{path}"));
    if let Some(who) = who {
        req = req.header("Authorization", basic(who));
    }
    let r = req.send().await.unwrap();
    let (code, headers) = (r.status().as_u16(), r.headers().clone());
    (code, r.text().await.unwrap(), headers)
}

#[tokio::test]
async fn http() {
    let (url, _) = fake_dsm().await;
    let root = tree(&["volume1/婉/合同.pdf", "volume1/梅/合同.pdf"]);
    let base = start(root.path(), &url, None);
    let q = "/search?q=%E5%90%88%E5%90%8C"; // 合同
    let (code, _, headers) = get(&base, q, None).await;
    assert_eq!(code, 401);
    // no browser login box: it could not log out, and stays stuck on a refused account
    assert!(headers.get("WWW-Authenticate").is_none());
    let (code, body, _) = get(&base, q, Some("婉:wrong")).await;
    assert_eq!((code, body.as_str()), (401, "NAS 账号或密码不对"));
    let (code, body, _) = get(&base, q, Some("2fa:x")).await;
    assert_eq!((code, body.as_str()), (403, "这个 NAS 账号开了两步验证，不能用来搜索"));
    let body: Value = serde_json::from_str(&get(&base, q, Some("梅:a:b")).await.1).unwrap();
    assert_eq!(
        body["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| &r["path"])
            .collect::<Vec<_>>(),
        [&json!("\\\\DS\\梅")]
    );
    assert!(get(&base, "/", None).await.1.contains("<title>NAS 搜索</title>")); // the page logs in with its own form
    let body: Value = serde_json::from_str(&get(&base, "/me", Some("梅:a:b")).await.1).unwrap();
    assert_eq!(body["shares"], json!(["梅"]));
    assert_eq!(body["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(get(&base, "/nope", Some("梅:a:b")).await.0, 404);

    let open = start(root.path(), "", None); // no DSM: no login, everything
    let body: Value = serde_json::from_str(&get(&open, q, None).await.1).unwrap();
    assert_eq!(body["total"], 2);
    let body: Value = serde_json::from_str(&get(&open, "/me", None).await.1).unwrap();
    assert!(body["shares"].is_null());
}

#[test]
fn names_that_are_not_utf8_on_disk_still_make_json_the_exe_reads() {
    let mut gbk = vec![0xba, 0xcf, 0xcd, 0xac]; // 合同 in GBK, as read from a Linux disk
    gbk.extend_from_slice(b".pdf");
    assert!(shown(&gbk).contains('\u{FFFD}'));
    assert_eq!(shown("合同.pdf".as_bytes()), "合同.pdf");
    let root = TempDir::new().unwrap();
    use std::os::unix::ffi::OsStrExt;
    if fs::write(root.path().join(std::ffi::OsStr::from_bytes(&gbk)), "x").is_err() {
        return; // macOS takes UTF-8 names only; Linux, like the NAS, runs the rest
    }
    let ix = scan(root.path());
    assert!(ix.names.get(0).ends_with(".pdf") && ix.names.get(0).contains('\u{FFFD}'));
}

// With DSM's certificate mounted the server speaks HTTPS; NAS passwords never go over plain HTTP.

#[tokio::test]
async fn https_and_a_client_that_never_speaks_blocks_nobody() {
    let cert = TempDir::new().unwrap();
    let made = std::process::Command::new("openssl")
        .args([
            "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1", "-subj", "/CN=nas", "-keyout",
        ])
        .arg(cert.path().join("privkey.pem"))
        .arg("-out")
        .arg(cert.path().join("cert.pem"))
        .output();
    if !made.is_ok_and(|o| o.status.success()) {
        eprintln!("skipped: needs openssl to make a certificate");
        return;
    }
    let root = tree(&["docs/a.txt"]);
    let base = start(root.path(), "", certificate(cert.path(), "").unwrap());
    let addr = base.trim_start_matches("https://").to_owned();
    tokio::time::sleep(Duration::from_millis(100)).await; // the certificate is read as the server starts
    let _silent = std::net::TcpStream::connect(&addr).unwrap(); // connects, never starts the TLS handshake
    let client = reqwest::Client::builder()
        .tls_danger_accept_invalid_certs(true) // DSM's certificate is self-signed too
        .timeout(Duration::from_secs(3))
        .build()
        .unwrap();
    assert_eq!(client.get(format!("{base}/exts")).send().await.unwrap().status(), 200);
}

#[test]
fn no_logins_without_a_certificate() {
    let none = TempDir::new().unwrap();
    assert!(certificate(none.path(), "https://host.docker.internal:5001").is_err());
    assert_eq!(certificate(none.path(), ""), Ok(None)); // no logins, no passwords: plain HTTP is fine
}

// The web page's 更新并重启: installs the latest release's binary for this CPU, like the exe updates itself.

/// What GitHub's latest release holds: its tag, this CPU's binary, and the digest GitHub gives for it.
type Release = Arc<Mutex<(String, Vec<u8>, Option<String>)>>;

/// GitHub: /latest describes the release as its API does, /bin serves the binary. Returns the /latest URL.
async fn fake_github(release: Release) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let url = format!("{base}/bin");
    let app = axum::Router::new()
        .route(
            "/latest",
            axum::routing::get(move |State(r): State<Release>| async move {
                let (tag, _, digest) = r.lock().unwrap().clone();
                json!({"tag_name": tag, "assets": [
                    {"name": "NasSearch.exe", "browser_download_url": "nope", "digest": null},
                    {"name": asset(), "browser_download_url": url, "digest": digest}]})
                .to_string()
            }),
        )
        .route(
            "/bin",
            axum::routing::get(|State(r): State<Release>| async move { r.lock().unwrap().1.clone() }),
        )
        .with_state(release);
    tokio::spawn(async { axum::serve(listener, app).await.unwrap() });
    format!("{base}/latest")
}

fn sha256(data: &[u8]) -> Option<String> {
    use sha2::Digest;
    Some(format!(
        "sha256:{}",
        sha2::Sha256::digest(data)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    ))
}

/// A release of tag whose binary is a script that says it is version says.
fn release(tag: &str, says: &str) -> Release {
    let bin = format!("#!/bin/sh\necho {says}\n").into_bytes();
    let digest = sha256(&bin);
    Arc::new(Mutex::new((tag.to_owned(), bin, digest)))
}

/// An updater at version 1.0.0 of a binary in a fresh folder.
async fn updater(r: &Release) -> (TempDir, Updater) {
    let dir = TempDir::new().unwrap();
    let exe = dir.path().join("nas-search");
    fs::write(&exe, "old").unwrap();
    let u = Updater::new(&fake_github(r.clone()).await, exe, "1.0.0");
    (dir, u)
}

#[test]
fn versions_compare_as_numbers() {
    assert!(newer("1.0.10", "1.0.9"));
    assert!(newer("2", "1.0.0"));
    assert!(!newer("1.0.0", "1.0.0"));
    assert!(!newer("0.9.9", "1.0.0"));
    assert!(!newer("1.1.0-beta", "1.0.0"));
}

#[tokio::test]
async fn a_newer_version_is_installed() {
    let r = release("v1.1.0", "1.1.0");
    let (dir, u) = updater(&r).await;
    assert_eq!(
        u.check().await.unwrap(),
        json!({"version": "1.0.0", "latest": "1.1.0", "newer": true})
    );
    assert_eq!(u.update().await, Ok(Some("1.1.0".to_owned())));
    assert_eq!(fs::read(dir.path().join("nas-search")).unwrap(), r.lock().unwrap().1);
    assert!(!dir.path().join("nas-search.new").exists());
}

#[tokio::test]
async fn nothing_newer_changes_nothing() {
    let r = release("v1.0.0", "1.0.0");
    let (dir, u) = updater(&r).await;
    assert_eq!(u.update().await, Ok(None));
    assert_eq!(fs::read_to_string(dir.path().join("nas-search")).unwrap(), "old");
}

#[tokio::test]
async fn a_binary_that_would_not_run_here_is_never_installed() {
    let wrong_digest = release("v1.1.0", "1.1.0");
    wrong_digest.lock().unwrap().2 = sha256(b"something else");
    let says_another_version = release("v1.1.0", "2.0.0");
    let not_a_program = release("v1.1.0", "1.1.0");
    let page = b"<html>404</html>".to_vec();
    *not_a_program.lock().unwrap() = ("v1.1.0".to_owned(), page.clone(), sha256(&page));
    for r in [wrong_digest, says_another_version, not_a_program] {
        let (dir, u) = updater(&r).await;
        let e = u.update().await.unwrap_err();
        assert_eq!(e.code, 502, "{}", e.why);
        assert_eq!(fs::read_to_string(dir.path().join("nas-search")).unwrap(), "old");
        assert!(!dir.path().join("nas-search.new").exists());
    }
}

#[tokio::test]
async fn a_release_without_this_cpus_binary_says_so() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/latest", listener.local_addr().unwrap());
    let exe_only = axum::Router::new().route(
        "/latest",
        axum::routing::get(|| async {
            json!({"tag_name": "v1.1.0", "assets": [{"name": "NasSearch.exe"}]}).to_string()
        }),
    );
    tokio::spawn(async { axum::serve(listener, exe_only).await.unwrap() });
    let e = Updater::new(&url, "/nonexistent/nas-search".into(), "1.0.0")
        .update()
        .await
        .unwrap_err();
    assert_eq!(e.code, 502);
    assert!(e.why.contains(&asset()), "{}", e.why);
}

#[tokio::test]
async fn a_read_only_mount_says_how_to_fix_it() {
    let r = release("v1.1.0", "1.1.0");
    let u = Updater::new(&fake_github(r).await, "/nonexistent/gone/nas-search".into(), "1.0.0");
    let e = u.update().await.unwrap_err();
    assert_eq!(e.code, 500);
    assert!(e.why.contains(".:/app"), "{}", e.why);
}

#[tokio::test]
async fn only_a_login_may_update_and_it_restarts() {
    let root = tree(&["docs/a.txt"]);
    let r = release("v1.1.0", "1.1.0");
    let post = |base: String| async move {
        reqwest::Client::new()
            .post(format!("{base}/update"))
            .send()
            .await
            .unwrap()
    };
    let (dir, u) = updater(&r).await;
    let locked = start_with(root.path(), "https://127.0.0.1:9", None, u);
    assert_eq!(post(locked).await.status(), 401);
    assert_eq!(fs::read_to_string(dir.path().join("nas-search")).unwrap(), "old");

    let (_dir, u) = updater(&r).await;
    let before = RESTARTS.load(std::sync::atomic::Ordering::SeqCst);
    let open = start_with(root.path(), "", None, u); // no DSM_URL: anyone may
    assert_eq!(
        post(open).await.json::<Value>().await.unwrap(),
        json!({"updating": "1.1.0"})
    );
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(RESTARTS.load(std::sync::atomic::Ordering::SeqCst), before + 1);
}
