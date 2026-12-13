//! Everything's search syntax over the index: space = AND, | = OR (binds tighter than AND), ! = NOT,
//! < > = group, "..." = plain text, and the modifiers file: folder: path: case: regex: ext:.

use crate::index::{Index, Only};
use memchr::memmem::Finder;
use regex::{Regex, RegexBuilder};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::sync::{Arc, LazyLock};

const LIMIT: usize = 200;
static TOKEN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"[|<>]|(?:"[^"]*"?|[^\s|<>"])+"#).unwrap());
static MOD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^(files?|folders?|path|case|regex|ext):").unwrap());

pub enum Node {
    And(Vec<Node>),
    Or(Vec<Node>),
    Not(Box<Node>),
    Term(Term),
}

pub struct Term {
    /// text every match contains, one of them at least: lets run() hop over Index.lows at once
    keys: Vec<String>,
    /// text every match contains, checked with a plain scan before a slow wildcard regex
    lit: String,
    want_dir: Option<bool>,
    test: Test,
    rank: usize,
}

enum Test {
    Nothing,
    /// regex: and wildcards (anchored), over names or paths
    Regex {
        rx: Regex,
        on_path: bool,
        case: bool,
    },
    Ext(Vec<String>),
    Contains {
        s: String,
        case: bool,
    },
    Path {
        s: String,
        case: bool,
    },
}

/// Query -> And / Or / Not / Term tree.
pub fn parse(q: &str) -> Node {
    let mut toks: Vec<&str> = TOKEN.find_iter(q).map(|m| m.as_str()).collect();
    toks.reverse();
    expr(&mut toks, false)
}

fn stray(t: Option<&&str>) -> bool {
    matches!(t, Some(&"|") | Some(&">"))
}

fn expr(toks: &mut Vec<&str>, inner: bool) -> Node {
    let mut ands = vec![];
    while let Some(&t) = toks.last() {
        if inner && t == ">" {
            break;
        }
        if t == "|" || t == ">" {
            toks.pop(); // stray operator
            continue;
        }
        let mut ors = vec![unary(toks)];
        while toks.last() == Some(&"|") {
            toks.pop();
            if !toks.is_empty() && !stray(toks.last()) {
                ors.push(unary(toks));
            }
        }
        ands.push(if ors.len() == 1 {
            ors.pop().unwrap()
        } else {
            Node::Or(ors)
        });
    }
    Node::And(ands)
}

fn unary(toks: &mut Vec<&str>) -> Node {
    let t = toks.pop().unwrap();
    if t == "<" {
        let node = expr(toks, true);
        toks.pop(); // the closing >
        return node;
    }
    let rest = t.trim_start_matches('!');
    let bang = t.len() - rest.len();
    let node = if rest.is_empty() && !toks.is_empty() && !stray(toks.last()) {
        unary(toks)
    } else {
        term(rest)
    };
    if bang % 2 == 1 { Node::Not(Box::new(node)) } else { node }
}

fn chars(s: &str) -> usize {
    s.chars().count()
}

/// The first longest, as Python's max(key=len).
fn longest(xs: &[String]) -> String {
    xs.iter()
        .fold(&xs[0], |a, b| if chars(b) > chars(a) { b } else { a })
        .clone()
}

fn term(t: &str) -> Node {
    let mut mods = BTreeSet::new();
    let mut t = t;
    while let Some(m) = MOD.captures(t) {
        mods.insert(m[1].to_lowercase().trim_end_matches('s').to_owned());
        t = &t[m[0].len()..];
    }
    let t = t.replace('"', "");
    let (regex, ext) = (mods.contains("regex"), mods.contains("ext"));
    let case = mods.contains("case") && !ext;
    let mut s = if case { t.clone() } else { t.to_lowercase() };
    let on_path = mods.contains("path") || !(regex || ext) && (s.contains('/') || s.contains('\\'));
    if !regex {
        s = s.replace('\\', "/");
    }
    let want_dir = if mods.contains("folder") {
        Some(true)
    } else if mods.contains("file") || ext {
        Some(false)
    } else {
        None
    };
    let mut keys: Vec<String> = vec![];
    let mut lit = String::new();
    let test = if regex {
        let build = |p: &str| {
            RegexBuilder::new(p)
                .case_insensitive(!case)
                .dot_matches_new_line(true)
                .build()
        };
        // t, not s: lowercasing would turn \D into \d. A half-typed pattern: match it as plain text
        let rx = build(&t).unwrap_or_else(|_| build(&regex::escape(&t)).unwrap());
        Test::Regex { rx, on_path, case }
    } else if ext {
        let exts: Vec<String> = s
            .split(';')
            .filter(|e| !e.is_empty())
            .map(|e| format!(".{e}"))
            .collect();
        keys = exts.iter().map(|e| format!("{e}\0")).collect();
        Test::Ext(exts)
    } else if s.contains('*') || s.contains('?') {
        // as in Everything, * and ? stop at a path separator
        let mut p = String::from("^(?s:");
        let mut rest = s.as_str();
        while let Some(c) = rest.chars().next() {
            let (piece, n) = match c {
                '*' if rest.starts_with("**") => (".*".to_owned(), 2),
                '*' => ("[^/]*".to_owned(), 1),
                '?' => ("[^/]".to_owned(), 1),
                _ => (regex::escape(&c.to_string()), c.len_utf8()),
            };
            p.push_str(&piece);
            rest = &rest[n..];
        }
        p.push_str(")$");
        if !on_path {
            // wildcards match the whole name, so the first and last literal sit next to a \0
            let low = s.to_lowercase();
            let mut lits: Vec<String> = low.split(['*', '?']).map(str::to_owned).collect();
            lits = merge_runs(lits);
            lit = longest(&lits);
            lits[0].insert(0, '\0');
            lits.last_mut().unwrap().push('\0');
            keys = vec![longest(&lits)];
        }
        Test::Regex {
            rx: Regex::new(&p).unwrap(),
            on_path,
            case,
        }
    } else if on_path {
        Test::Path { s, case }
    } else if !s.is_empty() {
        keys = vec![s.to_lowercase()];
        Test::Contains { s, case }
    } else {
        Test::Nothing
    };
    if !keys.iter().all(|k| !k.trim_matches('\0').is_empty()) {
        keys = vec![]; // a bare * has no text to look for
    }
    let rank = keys.iter().map(|k| chars(k)).max().unwrap_or(0);
    Node::Term(Term {
        keys,
        lit,
        want_dir,
        test,
        rank,
    })
}

/// Python's re.split(r'[*?]+'): a run of wildcards splits once, so drop the empty pieces between them.
fn merge_runs(lits: Vec<String>) -> Vec<String> {
    let n = lits.len();
    lits.into_iter()
        .enumerate()
        .filter(|(i, l)| !l.is_empty() || *i == 0 || *i == n - 1)
        .map(|(_, l)| l)
        .collect()
}

/// Entries whose \0-delimited lowercase name contains key, by one substring search over all of them.
fn find_all(ix: &Index, key: &str, out: &mut Vec<u32>) {
    let big = ix.lows.buf.as_bytes();
    let f = Finder::new(key.as_bytes());
    let mut from = 0;
    while let Some(i) = f.find(&big[from..]) {
        let k = ix.lows.holding(from + i);
        out.push(k as u32);
        from = ix.lows.at[k + 1]; // the next entry: one hit per entry
    }
}

fn find_any(ix: &Index, keys: &[String]) -> Vec<u32> {
    let mut found = vec![];
    for k in keys {
        find_all(ix, k, &mut found);
    }
    found.sort_unstable();
    found.dedup();
    found
}

/// "//NAS/share/folder/" per folder: path terms match the UNC path, with / for \. Made once per scan.
fn prefixes<'a>(ix: &'a Index, nas: &str, case: bool) -> &'a [String] {
    ix.prefixes[case as usize].get_or_init(|| {
        ix.dirs
            .iter()
            .map(|d| format!("//{nas}{d}/"))
            .map(|p| if case { p } else { p.to_lowercase() })
            .collect()
    })
}

fn text(ix: &Index, i: usize, case: bool) -> &str {
    if case { ix.names.get(i) } else { ix.lows.get(i) }
}

impl Term {
    fn run(&self, ix: &Index, nas: &str, cand: Vec<u32>) -> Vec<u32> {
        let mut cand = if !self.keys.is_empty() && cand.len() == ix.len() {
            find_any(ix, &self.keys) // every entry is a candidate: hop to the ones holding a key
        } else if !self.lit.is_empty() {
            let f = Finder::new(self.lit.as_bytes());
            cand.into_iter()
                .filter(|&i| f.find(ix.lows.get(i as usize).as_bytes()).is_some())
                .collect()
        } else {
            cand
        };
        if self.want_dir == Some(true) {
            // folders are few: pick them before the text is tested; files are most entries: after it
            cand.retain(|&i| ix.isdir[i as usize]);
        }
        match &self.test {
            Test::Nothing => {}
            Test::Regex { rx, on_path, case } => {
                let pre = prefixes(ix, nas, *case);
                let mut buf = String::new();
                cand.retain(|&i| {
                    let i = i as usize;
                    if *on_path {
                        buf.clear();
                        buf.push_str(&pre[ix.parent[i] as usize]);
                        buf.push_str(text(ix, i, *case));
                        rx.is_match(&buf)
                    } else {
                        rx.is_match(text(ix, i, *case))
                    }
                });
            }
            Test::Ext(exts) => cand.retain(|&i| {
                let low = ix.lows.get(i as usize);
                exts.iter().any(|e| low.ends_with(e.as_str()))
            }),
            Test::Contains { s, case } => {
                let f = Finder::new(s.as_bytes());
                cand.retain(|&i| f.find(text(ix, i as usize, *case).as_bytes()).is_some());
            }
            Test::Path { s, case } => cand = path_contains(ix, nas, cand, s, *case),
        }
        if self.want_dir == Some(false) {
            cand.retain(|&i| !ix.isdir[i as usize]);
        }
        cand
    }
}

/// path = folder prefix + name, and names have no /: s lies inside the prefix, or inside the name, or (when s has a
/// /) its part up to the last / ends the prefix and the rest starts the name. Folders are checked once each.
fn path_contains(ix: &Index, nas: &str, mut cand: Vec<u32>, s: &str, case: bool) -> Vec<u32> {
    let pre = prefixes(ix, nas, case);
    let inside: Vec<bool> = pre.iter().map(|p| p.contains(s)).collect();
    let dir = |i: u32| ix.parent[i as usize] as usize;
    match s.rsplit_once('/') {
        None => cand.retain(|&i| inside[dir(i)] || text(ix, i as usize, case).contains(s)),
        Some((head, tail)) => {
            let head = format!("{head}/");
            let near: Vec<bool> = pre
                .iter()
                .zip(&inside)
                .map(|(p, &inn)| inn || p.ends_with(&head))
                .collect();
            cand.retain(|&i| near[dir(i)] && (inside[dir(i)] || text(ix, i as usize, case).starts_with(tail)));
        }
    }
    cand
}

/// The entries of cand (ascending, so in name order) that match node.
pub fn matches(node: &Node, ix: &Index, nas: &str, cand: Vec<u32>) -> Vec<u32> {
    match node {
        Node::Term(t) => t.run(ix, nas, cand),
        Node::Not(n) => {
            let drop = matches(n, ix, nas, cand.clone());
            let mut d = drop.iter().peekable();
            cand.into_iter()
                .filter(|i| {
                    while d.next_if(|&&x| x < *i).is_some() {}
                    d.peek() != Some(&i)
                })
                .collect()
        }
        Node::Or(ns) => {
            let mut found: Vec<u32> = ns.iter().flat_map(|n| matches(n, ix, nas, cand.clone())).collect();
            found.sort_unstable();
            found.dedup();
            found
        }
        Node::And(ns) => {
            // longest literal first, so the later terms scan fewer entries; exclusions last
            let mut order: Vec<&Node> = ns.iter().collect();
            order.sort_by_key(|n| match n {
                Node::Not(_) => (true, 0),
                Node::Term(t) => (false, -(t.rank as i64)),
                _ => (false, 0),
            });
            order.into_iter().fold(cand, |cand, n| matches(n, ix, nas, cand))
        }
    }
}

/// Each folder's shared folder, the first part of its path; "" for the NAS root.
fn tops(ix: &Index) -> &[String] {
    ix.tops.get_or_init(|| {
        ix.dirs
            .iter()
            .map(|d| d.get(1..).unwrap_or("").split('/').next().unwrap_or("").to_owned())
            .collect()
    })
}

/// One flag per entry, true where it lies in one of the shared folders in only; None when only is None.
// shortcut: whole shared folders only; a subfolder that DSM denies someone inside a share they may read still shows
// its file names to them (they cannot open the files). Ask DSM per folder if subfolder permissions are used.
fn visible(ix: &Index, only: &Only) -> Option<Arc<Vec<bool>>> {
    let only = only.as_ref()?;
    let mut cache = ix.visible.lock().unwrap();
    let vis = cache.entry((**only).clone()).or_insert_with(|| {
        let top: Vec<String> = tops(ix).iter().map(|t| t.to_lowercase()).collect();
        let vis = (0..ix.len())
            .map(|i| {
                let t = &top[ix.parent[i] as usize];
                // an entry at the NAS root is a shared folder itself
                if t.is_empty() {
                    only.contains(ix.lows.get(i))
                } else {
                    only.contains(t)
                }
            })
            .collect();
        Arc::new(vis)
    });
    Some(vis.clone())
}

/// How many entries a search in the shared folders in only can find.
fn found(ix: &Index, only: &Only) -> usize {
    visible(ix, only).map_or(ix.len(), |v| v.iter().filter(|&&b| b).count())
}

/// Entries matching q, in the shared folders in only (None: all of them).
pub fn search(ix: &Index, nas: &str, q: &str, only: &Only) -> Value {
    let mut hits = matches(&parse(q), ix, nas, (0..ix.len() as u32).collect());
    if let Some(vis) = visible(ix, only) {
        hits.retain(|&i| vis[i as usize]); // after the search: the fast path needs every entry as candidates
    }
    let results: Vec<Value> = hits
        .iter()
        .take(LIMIT)
        .map(|&i| {
            let i = i as usize;
            json!({
                "name": ix.names.get(i),
                "path": format!("\\\\{nas}{}", ix.dirs[ix.parent[i] as usize].replace('/', "\\")),
                "size": (ix.size[i] >= 0).then_some(ix.size[i]),
                "mtime": ix.mtime[i],
            })
        })
        .collect();
    json!({"total": hits.len(), "indexed": found(ix, only), "scanned": ix.scanned, "results": results})
}

/// Usable inside an ext:a;b term.
fn ext_ok(e: &str) -> bool {
    !e.is_empty() && !e.chars().any(|c| c.is_whitespace() || "|<>\";".contains(c))
}

/// Every file extension in the shared folders in only, most files first, as {ext, count}, lowercase like ext:
/// matches. Counted once per scan, not per request.
pub fn exts(ix: &Index, only: &Only) -> Arc<Value> {
    let key = only.as_ref().map(|o| (**o).clone());
    if let Some(v) = ix.exts.lock().unwrap().get(&key) {
        return v.clone();
    }
    let vis = visible(ix, only);
    let mut at = std::collections::HashMap::new();
    let mut counts: Vec<(&str, usize)> = vec![]; // in the order first seen, as Python's Counter
    for i in 0..ix.len() {
        if ix.isdir[i] || vis.as_ref().is_some_and(|v| !v[i]) {
            continue;
        }
        if let Some((_, e)) = ix.lows.get(i).rsplit_once('.') {
            let k = *at.entry(e).or_insert_with(|| {
                counts.push((e, 0));
                counts.len() - 1
            });
            counts[k].1 += 1;
        }
    }
    counts.sort_by_key(|c| std::cmp::Reverse(c.1)); // stable: ties keep the order first seen
    let list: Vec<Value> = counts
        .into_iter()
        .filter(|(e, _)| ext_ok(e))
        .map(|(e, c)| json!({"ext": e, "count": c}))
        .collect();
    let v = Arc::new(json!({"exts": list}));
    ix.exts.lock().unwrap().insert(key, v.clone());
    v
}

/// For the web page: who is logged in, the shared folders they search, how much that is.
pub fn me(ix: &Index, name: &str, only: &Only) -> Value {
    let shares = only.as_ref().map(|only| {
        let set: BTreeSet<&String> = tops(ix)
            .iter()
            .filter(|t| !t.is_empty() && only.contains(&t.to_lowercase()))
            .collect();
        let mut s: Vec<&String> = set.into_iter().collect();
        s.sort_by_key(|t| t.to_lowercase());
        s
    });
    json!({"name": name, "shares": shares, "indexed": found(ix, only), "total": ix.len(), "scanned": ix.scanned})
}
