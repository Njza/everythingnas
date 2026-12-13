//! Logins with each person's own NAS (DSM) account: DSM says which shared folders that account may open.

use crate::index::Only;
use base64::Engine;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A login is checked with DSM this often: a permission change in DSM counts within this time.
pub const LOGIN: Duration = Duration::from_secs(30 * 60);
/// When DSM did not answer, everyone is told so at once for this long, not after another timeout each.
const DSM_DOWN: Duration = Duration::from_secs(30);

/// A request that cannot search; code is the HTTP status to answer, why says why for the person.
#[derive(Clone, Debug, PartialEq)]
pub struct Refused {
    pub code: u16,
    pub why: String,
}

fn refused(code: u16, why: impl Into<String>) -> Refused {
    Refused { code, why: why.into() }
}

/// DSM's login error codes (DSM Login Web API guide) -> what to answer.
fn login_error(code: i64) -> Refused {
    let two_step = "这个 NAS 账号开了两步验证，不能用来搜索";
    let expired = "这个 NAS 账号的密码过期了，先在 DSM 里改密码";
    match code {
        400 => refused(401, "NAS 账号或密码不对"),
        401 => refused(403, "这个 NAS 账号已停用"),
        402 => refused(
            403,
            "这个 NAS 账号没有 File Station 权限（控制面板 → 用户账号 → 应用程序）",
        ),
        403 | 404 | 406 => refused(403, two_step),
        407 => refused(
            502,
            "群晖封锁了搜索服务的 IP：控制面板 → 安全性 → 保护 → 允许/封锁列表 里解除",
        ),
        408 | 409 => refused(403, expired),
        410 => refused(403, "这个 NAS 账号要先在 DSM 里改密码"),
        411 => refused(403, "这个 NAS 账号被锁定了"),
        _ => refused(502, format!("群晖登录出错，错误码 {code}")),
    }
}

enum DsmError {
    /// DSM answered success: false, with this error code
    Code(i64),
    Refused(Refused),
}

type Got = Result<Arc<BTreeSet<String>>, Refused>;

#[derive(Default)]
struct State {
    /// sha256 of an Authorization header -> when DSM was asked, the shares it allows or why it refused
    checked: HashMap<[u8; 32], (Instant, Got)>,
    /// client IP -> when its recent logins were refused
    failed: HashMap<String, Vec<Instant>>,
    /// when DSM last could not be reached, and what was answered then
    dsm_down: Option<(Instant, Refused)>,
}

pub struct Logins {
    /// This NAS's DSM, as the server reaches it; "" turns logins off: everyone finds every file.
    pub dsm_url: String,
    client: reqwest::Client,
    state: Mutex<State>,
    /// one DSM login at a time: keystrokes with a new password ask DSM once, not once each
    asking: tokio::sync::Mutex<()>,
}

/// An Authorization: Basic header -> (name, password); ("", "") when it is missing or broken.
pub fn credentials(header: &str) -> (String, String) {
    let b64 = header.strip_prefix("Basic ").unwrap_or(header);
    let Some(text) = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
    else {
        return (String::new(), String::new());
    };
    let (name, password) = text.split_once(':').unwrap_or((&text, ""));
    (name.to_owned(), password.to_owned())
}

impl Logins {
    /// timeout: per DSM call, under NasSearch.exe's 5 s, so the reason reaches it.
    pub fn new(dsm_url: &str, timeout: Duration) -> Logins {
        let client = reqwest::Client::builder()
            .timeout(timeout)
            // DSM's certificate is self-signed or made for another name, and this hop never leaves the NAS
            .tls_danger_accept_invalid_certs(true)
            .build()
            .expect("an HTTP client");
        Logins {
            dsm_url: dsm_url.trim_end_matches('/').to_owned(),
            client,
            state: Mutex::default(),
            asking: Default::default(),
        }
    }

    /// One DSM Web API call -> its data.
    async fn dsm(&self, api: &str, method: &str, version: &str, params: &[(&str, &str)]) -> Result<Value, DsmError> {
        let mut form = vec![("api", api), ("method", method), ("version", version)];
        form.extend_from_slice(params);
        let url = format!("{}/webapi/entry.cgi", self.dsm_url);
        // POST: no password in a URL
        let reply: Value = match self.client.post(&url).form(&form).send().await {
            Ok(r) => r.json().await,
            Err(e) => Err(e),
        }
        .map_err(|e| DsmError::Refused(refused(502, format!("连不上群晖 DSM（{}）：{e}", self.dsm_url))))?;
        if reply["success"] != Value::Bool(true) {
            return Err(DsmError::Code(reply["error"]["code"].as_i64().unwrap_or(0)));
        }
        Ok(reply.get("data").cloned().unwrap_or(Value::Null))
    }

    /// The shared folders DSM lets this account open, as File Station lists them.
    async fn shares(&self, name: &str, password: &str) -> Result<Vec<String>, Refused> {
        let login = [
            ("account", name),
            ("passwd", password),
            ("session", "FileStation"),
            ("format", "sid"),
        ];
        let sid = match self.dsm("SYNO.API.Auth", "login", "6", &login).await {
            Ok(data) => data["sid"].as_str().unwrap_or_default().to_owned(),
            Err(DsmError::Code(c)) => return Err(login_error(c)),
            Err(DsmError::Refused(r)) => return Err(r),
        };
        let listed = self
            .dsm("SYNO.FileStation.List", "list_share", "2", &[("_sid", &sid)])
            .await;
        // DSM ends the session itself later if this fails
        let _ = self
            .dsm(
                "SYNO.API.Auth",
                "logout",
                "6",
                &[("session", "FileStation"), ("_sid", &sid)],
            )
            .await;
        match listed {
            Ok(data) => Ok(data["shares"]
                .as_array()
                .map(|a| a.iter().filter_map(|s| s["name"].as_str().map(str::to_owned)).collect())
                .unwrap_or_default()),
            Err(DsmError::Code(105)) => Err(login_error(402)),
            Err(DsmError::Code(c)) => Err(refused(502, format!("群晖列共享文件夹出错，错误码 {c}"))),
            Err(DsmError::Refused(r)) => Err(r),
        }
    }

    fn cached(&self, key: &[u8; 32], now: Instant) -> Option<Got> {
        let state = self.state.lock().unwrap();
        state
            .checked
            .get(key)
            .filter(|(t, _)| now.duration_since(*t) <= LOGIN)
            .map(|(_, got)| got.clone())
    }

    /// The lowercase shared folders this request may search, None for all of them (no DSM); else Refused.
    /// A login is checked with DSM once per LOGIN, not once per keystroke. now: Instant::now() but in tests.
    pub async fn login(&self, header: &str, ip: &str, now: Instant) -> Result<Only, Refused> {
        if self.dsm_url.is_empty() {
            return Ok(None);
        }
        let (name, password) = credentials(header);
        if name.is_empty() {
            return Err(refused(401, "要用 NAS 账号登录"));
        }
        let key: [u8; 32] = Sha256::digest(header.as_bytes()).into();
        if let Some(got) = self.cached(&key, now) {
            return got.map(Some);
        }
        let _one = self.asking.lock().await;
        if let Some(got) = self.cached(&key, now) {
            return got.map(Some);
        }
        {
            let mut state = self.state.lock().unwrap();
            if let Some((t, why)) = &state.dsm_down
                && now.duration_since(*t) < DSM_DOWN
            {
                return Err(why.clone());
            }
            // DSM sees every login as coming from this server, and its auto block (10 fails in 5 minutes by default)
            // would then lock everyone out: stop one client well before that
            let fails = state.failed.entry(ip.to_owned()).or_default();
            fails.retain(|t| now.duration_since(*t) < Duration::from_secs(300));
            if fails.len() >= 5 {
                return Err(refused(429, "登录失败太多次，5 分钟后再试"));
            }
        }
        let got = self.shares(&name, &password).await;
        let mut state = self.state.lock().unwrap();
        let got: Got = match got {
            Ok(shares) => Ok(Arc::new(shares.iter().map(|s| s.to_lowercase()).collect())),
            Err(e) if e.code == 502 => {
                // DSM unreachable: no fault of this login, so not remembered for it
                state.dsm_down = Some((now, e.clone()));
                return Err(e);
            }
            Err(e) => {
                state.failed.entry(ip.to_owned()).or_default().push(now);
                Err(e)
            }
        };
        state.checked.retain(|_, (t, _)| now.duration_since(*t) <= LOGIN);
        state.checked.insert(key, (now, got.clone()));
        got.map(Some)
    }

    /// The share sets of the logins DSM let in, to count their formats ahead of the first request after a scan.
    pub fn known(&self) -> Vec<Only> {
        let state = self.state.lock().unwrap();
        let mut sets: Vec<Only> = state
            .checked
            .values()
            .filter_map(|(_, g)| g.clone().ok())
            .map(Some)
            .collect();
        sets.sort();
        sets.dedup();
        if sets.is_empty() { vec![None] } else { sets }
    }
}
