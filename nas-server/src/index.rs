//! The in-memory index of every name under ROOT, and the scan that builds it.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::OsStr;
use std::ops::Deref;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

/// The lowercase shared folders a login may search; None: all of them (no logins).
pub type Only = Option<Arc<BTreeSet<String>>>;

/// Strings back to back in one buffer, each between \0 separators: one allocation, and a substring search can hop
/// over all of them at once. at[i] is the offset of the \0 before string i.
pub struct Strs {
    pub buf: String,
    pub at: Vec<usize>,
}

impl Strs {
    fn new<'a>(items: impl Iterator<Item = &'a str>) -> Strs {
        let mut buf = String::from("\0");
        let mut at = vec![0];
        for s in items {
            buf.push_str(s);
            at.push(buf.len());
            buf.push('\0');
        }
        Strs { buf, at }
    }

    pub fn get(&self, i: usize) -> &str {
        &self.buf[self.at[i] + 1..self.at[i + 1]]
    }

    /// The string whose text holds byte offset pos (a \0 counts for the string after it).
    pub fn holding(&self, pos: usize) -> usize {
        self.at.partition_point(|&a| a <= pos) - 1
    }
}

/// Entries sorted by lowercase name; parent indexes dirs (relative to ROOT, like "/video/Movies").
/// size (-1 for folders) and mtime come from the scan, so a search reads no disk.
/// Per folder, for the next check: rels is its path on disk under ROOT, dirtime its date modified in ns when it was
/// listed (-1: list it again).
pub struct Data {
    pub names: Strs,
    pub lows: Strs,
    pub parent: Vec<u32>,
    pub isdir: Vec<bool>,
    pub dirs: Vec<String>,
    pub size: Vec<i64>,
    pub mtime: Vec<f64>,
    pub rels: Vec<Vec<u8>>,
    pub dirtime: Vec<i64>,
    // worked out once per scan, and go with the index
    pub prefixes: [OnceLock<Vec<String>>; 2],
    pub tops: OnceLock<Vec<String>>,
    pub visible: Mutex<HashMap<BTreeSet<String>, Arc<Vec<bool>>>>,
    pub exts: Mutex<HashMap<Option<BTreeSet<String>>, Arc<serde_json::Value>>>,
}

/// One snapshot of the index; a check that finds nothing changed shares data with the one before it.
#[derive(Clone)]
pub struct Index {
    pub data: Arc<Data>,
    pub scanned: f64,
    /// how many folders this scan read from disk
    pub listed: usize,
}

impl Deref for Index {
    type Target = Data;
    fn deref(&self) -> &Data {
        &self.data
    }
}

impl Index {
    pub fn len(&self) -> usize {
        self.parent.len()
    }

    pub fn empty() -> Index {
        pack(
            vec![],
            vec![],
            vec![],
            vec![String::new()],
            0.0,
            vec![],
            vec![],
            vec![],
            vec![],
            0,
        )
    }
}

pub struct ScanConfig {
    pub root: PathBuf,
    /// shared folders left out when a whole volume is mounted, lowercase
    pub skip_shares: HashSet<String>,
}

#[allow(clippy::too_many_arguments)]
pub fn pack(
    names: Vec<String>,
    parent: Vec<u32>,
    isdir: Vec<bool>,
    dirs: Vec<String>,
    scanned: f64,
    size: Vec<i64>,
    mtime: Vec<f64>,
    rels: Vec<Vec<u8>>,
    dirtime: Vec<i64>,
    listed: usize,
) -> Index {
    let n = names.len();
    let lows: Vec<String> = names.iter().map(|s| s.to_lowercase()).collect();
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by(|&a, &b| lows[a].cmp(&lows[b])); // stable, like Python's sorted
    Index {
        data: Arc::new(Data {
            names: Strs::new(order.iter().map(|&i| names[i].as_str())),
            lows: Strs::new(order.iter().map(|&i| lows[i].as_str())),
            parent: order.iter().map(|&i| parent[i]).collect(),
            isdir: order.iter().map(|&i| isdir[i]).collect(),
            size: if size.is_empty() {
                vec![0; n]
            } else {
                order.iter().map(|&i| size[i]).collect()
            },
            mtime: if mtime.is_empty() {
                vec![0.0; n]
            } else {
                order.iter().map(|&i| mtime[i]).collect()
            },
            dirs,
            rels,
            dirtime,
            prefixes: Default::default(),
            tops: OnceLock::new(),
            visible: Mutex::default(),
            exts: Mutex::default(),
        }),
        scanned,
        listed,
    }
}

fn skip(d: &[u8]) -> bool {
    // Synology metadata (@eaDir thumbnails, @tmp, ...; on a whole volume also @appstore, @docker...) and
    // recycle bin / snapshots
    d.starts_with(b"@") || d == b"#recycle" || d == b"#snapshot"
}

/// A whole storage volume mounted as /data/volume1 (the default docker-compose.yml): its top folders are the shared
/// folders, so /volume1/video/Movies is \\NAS\video\Movies. Per-share mounts (/data/video) need no stripping.
// shortcut: a shared folder itself named like "volume1" would lose that name in its paths; nobody names one so.
fn volume(name: &[u8]) -> bool {
    name.len() > 6 && name.starts_with(b"volume") && name[6..].iter().all(u8::is_ascii_digit)
}

/// "/volume1/video/Movies" or "/video/Movies" -> "/video/Movies", the folder as \\NAS\... shows it.
fn unc_dir(rel: &[u8]) -> &[u8] {
    let tail = rel.get(1..).unwrap_or_default();
    let (head, rest) = match tail.iter().position(|&c| c == b'/') {
        Some(p) => (&tail[..p], &tail[p..]),
        None => (tail, &b""[..]),
    };
    if volume(head) { rest } else { rel }
}

/// A name as JSON readers take it: bytes that are not UTF-8 on disk (an old GBK zip, say) become U+FFFD.
pub fn shown(name: &[u8]) -> String {
    String::from_utf8_lossy(name).into_owned()
}

pub fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn path(cfg: &ScanConfig, rel: &[u8]) -> PathBuf {
    let mut p = cfg.root.as_os_str().as_bytes().to_vec();
    p.extend_from_slice(rel);
    PathBuf::from(OsStr::from_bytes(&p))
}

/// A folder's date modified in ns: it changes when an entry in it is added, deleted or renamed. -1: unreadable.
fn stamp(cfg: &ScanConfig, rel: &[u8]) -> i64 {
    std::fs::metadata(path(cfg, rel)).map_or(-1, |m| m.mtime() * 1_000_000_000 + m.mtime_nsec())
}

/// Every folder under ROOT, listed -> Index. With old, a quick check: a folder whose date modified is the same as
/// when old listed it is not listed again, its entries are copied from old (as Everything's fast rescan).
// shortcut: a check sees names added, deleted or renamed, but an edited file's size and date, and a folder date set
// back by a copy tool (robocopy /DCOPY:T, rsync -t), wait for the next full scan. Upgrade to inotify past a few
// million files.
pub fn build(cfg: &ScanConfig, old: Option<&Index>) -> Index {
    let mut same: HashMap<&[u8], usize> = HashMap::new();
    let mut subs: Vec<Vec<&[u8]>> = vec![];
    let mut moved: Vec<i64> = vec![];
    if let Some(old) = old {
        let now: Vec<i64> = old.rels.iter().map(|r| stamp(cfg, r)).collect(); // one stat per folder, no listing
        if now == old.dirtime {
            return Index {
                data: old.data.clone(),
                scanned: self::now(),
                listed: 0,
            };
        }
        let at: HashMap<&[u8], usize> = old.rels.iter().enumerate().map(|(k, r)| (r.as_slice(), k)).collect();
        same = at
            .iter()
            .filter(|&(_, &k)| now[k] == old.dirtime[k])
            .map(|(&r, &k)| (r, k))
            .collect();
        subs = vec![vec![]; old.rels.len()]; // per folder: its folders' rels
        for r in &old.rels[1..] {
            // [0] is ROOT itself
            let up = &r[..r.iter().rposition(|&c| c == b'/').unwrap_or(0)];
            subs[at[up]].push(r);
        }
        moved = vec![-1; old.rels.len()]; // old folder -> its number now; -1: listed again or gone, with its entries
    }
    let (mut names, mut parent, mut isdir, mut dirs, mut rels, mut dirtime) =
        (vec![], vec![], vec![], vec![], vec![], vec![]);
    let (mut size, mut mtime) = (vec![], vec![]);
    let mut listed = 0;
    let mut todo: Vec<Vec<u8>> = vec![vec![]]; // folders still to list, relative to ROOT
    while let Some(rel) = todo.pop() {
        let here = dirs.len() as u32;
        dirs.push(shown(unc_dir(&rel))); // only for showing and path terms: searches read no disk
        if let Some(&k) = same.get(rel.as_slice()) {
            // not listed: its entries stay as old has them
            moved[k] = here as i64;
            dirtime.push(old.unwrap().dirtime[k]);
            todo.extend(subs[k].iter().map(|s| s.to_vec()));
            rels.push(rel);
            continue;
        }
        listed += 1;
        let t = stamp(cfg, &rel); // before listing: a change made while listing then shows at the next check
        // changed within the last 2 s: a change later in the same clock tick would keep this date, so list it again
        let now_ns = (now() * 1e9) as i64;
        dirtime.push(if now_ns - t < 2_000_000_000 { -1 } else { t });
        let entries = std::fs::read_dir(path(cfg, &rel));
        let top_of_volume = volume(rel.get(1..).unwrap_or_default());
        if let Ok(entries) = entries {
            for e in entries.flatten() {
                let name = e.file_name();
                let name = name.as_bytes();
                // like os.walk: never into a linked folder
                let Ok(folder) = e.file_type().map(|t| t.is_dir()) else {
                    continue;
                };
                if folder && (skip(name) || top_of_volume && cfg.skip_shares.contains(&shown(name).to_lowercase())) {
                    continue; // the second: a skipped shared folder at the top of a mounted volume
                }
                let Ok(st) = e.metadata() else { continue }; // one stat per entry per scan, none per search
                let mut sub = rel.clone();
                sub.push(b'/');
                sub.extend_from_slice(name);
                if folder && rel.is_empty() && volume(name) {
                    todo.push(sub); // a mounted volume: list its shares, but it is no entry itself
                    continue;
                }
                names.push(shown(name));
                parent.push(here);
                isdir.push(folder);
                size.push(if folder { -1 } else { st.len() as i64 });
                mtime.push(st.mtime() as f64 + st.mtime_nsec() as f64 / 1e9);
                if folder {
                    todo.push(sub);
                }
            }
        } // else: gone or unreadable since its folder was listed
        rels.push(rel);
    }
    if let Some(old) = old {
        // the kept entries go first, still in name order: the sort then only slots the listed ones in
        let keep: Vec<usize> = (0..old.len()).filter(|&i| moved[old.parent[i] as usize] >= 0).collect();
        let fresh = (names, parent, isdir, size, mtime);
        names = keep
            .iter()
            .map(|&i| old.names.get(i).to_owned())
            .chain(fresh.0)
            .collect();
        parent = keep
            .iter()
            .map(|&i| moved[old.parent[i] as usize] as u32)
            .chain(fresh.1)
            .collect();
        isdir = keep.iter().map(|&i| old.isdir[i]).chain(fresh.2).collect();
        size = keep.iter().map(|&i| old.size[i]).chain(fresh.3).collect();
        mtime = keep.iter().map(|&i| old.mtime[i]).chain(fresh.4).collect();
    }
    pack(names, parent, isdir, dirs, now(), size, mtime, rels, dirtime, listed)
}
