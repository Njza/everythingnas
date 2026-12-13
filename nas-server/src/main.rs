//! Everything-style instant file name search for a Synology NAS.
//!
//! Checks ROOT's folders for changes every CHECK_MINUTES, rescans it all every SCAN_MINUTES, keeps all names in
//! memory and answers /search, /exts and /me for NasSearch.exe and the web page at /, which can also /update it.

mod index;
mod login;
mod search;
#[cfg(test)]
mod tests;
mod update;

use axum::Router;
use axum::extract::{ConnectInfo, Query, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum_server::tls_rustls::RustlsConfig;
use index::{Index, ScanConfig};
use login::{Logins, Refused};
use std::collections::HashMap;
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

// the release's tag: the release workflow writes it into Cargo.toml
const VERSION: &str = env!("CARGO_PKG_VERSION");

pub struct App {
    /// only shown, and in the \\NAS\... paths
    nas: String,
    scan: ScanConfig,
    /// full rescan: also catches edited files' sizes and dates
    scan_minutes: f64,
    /// lists again only folders whose date modified changed
    check_minutes: f64,
    index: RwLock<Index>,
    logins: Logins,
    updater: update::Updater,
    /// update::restart, but in tests
    restart: fn(&Path),
}

impl App {
    fn index(&self) -> Index {
        self.index.read().unwrap().clone() // one snapshot: the scan thread swaps it while searches run
    }

    /// Checks for changes every check_minutes, rescans everything every scan_minutes. Never returns.
    fn scan_forever(&self) {
        let mut full: Option<Instant> = None; // when the last full scan started
        loop {
            let t = Instant::now();
            let quick = full.is_some_and(|f| t.duration_since(f).as_secs_f64() < self.scan_minutes * 60.0);
            if !quick {
                full = Some(t);
            }
            let old = quick.then(|| self.index());
            let ix = index::build(&self.scan, old.as_ref());
            *self.index.write().unwrap() = ix.clone();
            drop(old);
            for only in self.logins.known() {
                search::exts(&ix, &only); // count the formats now, so the first format list after a scan does not wait
            }
            if !quick || ix.listed > 0 {
                println!(
                    "{} {} entries, listed {} of {} folders in {:.1}s",
                    if quick { "checked" } else { "indexed" },
                    ix.len(),
                    ix.listed,
                    ix.dirs.len(),
                    t.elapsed().as_secs_f64()
                );
            }
            drop(ix);
            std::thread::sleep(Duration::from_secs_f64(self.check_minutes * 60.0));
        }
    }
}

fn reply(code: StatusCode, body: String, ctype: &'static str) -> Response {
    // No WWW-Authenticate on a 401: the browser's own login box keeps an account until the browser closes, with no
    // way to log out, and stays stuck on one DSM refuses (403). The page and NasSearch.exe send the account.
    (code, [(header::CONTENT_TYPE, ctype)], body).into_response()
}

const JSON: &str = "application/json";
const TEXT: &str = "text/plain; charset=utf-8";

async fn handle(
    State(app): State<Arc<App>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    let path = uri.path();
    let known = ["/", "/search", "/exts", "/me", "/update"].contains(&path);
    if !(method == Method::GET && known || method == Method::POST && path == "/update") {
        return reply(StatusCode::NOT_FOUND, String::new(), JSON);
    }
    if path == "/" {
        // the page holds no names: it logs in with its own form
        static PAGE: std::sync::LazyLock<String> =
            std::sync::LazyLock::new(|| include_str!("page.html").replace("__VERSION__", VERSION));
        return reply(StatusCode::OK, PAGE.clone(), "text/html; charset=utf-8");
    }
    let auth = headers
        .get(header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let only = match app.logins.login(&auth, &addr.ip().to_string(), Instant::now()).await {
        Ok(only) => only,
        Err(e) => return reply(StatusCode::from_u16(e.code).unwrap(), e.why, TEXT),
    };
    if path == "/update" {
        return update(app, method).await;
    }
    let q = Query::<HashMap<String, String>>::try_from_uri(&uri)
        .map(|p| p.0.get("q").cloned())
        .ok()
        .flatten();
    let path = path.to_owned();
    // a search over a million names is CPU work: off the threads that answer connections
    let body = tokio::task::spawn_blocking(move || {
        let ix = app.index();
        match path.as_str() {
            "/search" => search::search(&ix, &app.nas, q.as_deref().unwrap_or(""), &only).to_string(),
            "/exts" => search::exts(&ix, &only).to_string(),
            _ => {
                let mut me = search::me(&ix, &login::credentials(&auth).0, &only);
                me["every"] = app.scan_minutes.into();
                me["check"] = app.check_minutes.into();
                me["version"] = VERSION.into();
                me.to_string()
            }
        }
    })
    .await
    .expect("a search");
    reply(StatusCode::OK, body, JSON)
}

/// GET /update: whether there is a newer release. POST /update: install it and restart into it a second later.
async fn update(app: Arc<App>, method: Method) -> Response {
    let done = if method == Method::GET {
        app.updater.check().await
    } else {
        app.updater.update().await.map(|v| {
            if v.is_some() {
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_secs(1)).await; // once this request's reply is out
                    (app.restart)(&app.updater.exe);
                });
            }
            serde_json::json!({ "updating": v })
        })
    };
    match done {
        Ok(v) => reply(StatusCode::OK, v.to_string(), JSON),
        Err(Refused { code, why }) => reply(StatusCode::from_u16(code).unwrap(), why, TEXT),
    }
}

/// DSM's certificate in cert_dir, as (chain, key); Err when there is none but logins would send passwords.
fn certificate(cert_dir: &Path, dsm_url: &str) -> Result<Option<(PathBuf, PathBuf)>, String> {
    let chain = ["fullchain.pem", "cert.pem"]
        .iter()
        .map(|f| cert_dir.join(f))
        .find(|p| p.exists());
    match chain {
        Some(chain) => Ok(Some((chain, cert_dir.join("privkey.pem")))),
        None if !dsm_url.is_empty() => Err(format!(
            "DSM_URL is set but there is no certificate in {}: NAS passwords would cross the LAN in plain text. \
             Mount DSM's certificate there (see docker-compose.yml).",
            cert_dir.display()
        )),
        None => Ok(None), // no logins, no passwords: plain HTTP is fine
    }
}

/// Serves app on listener, on HTTPS with DSM's certificate when there is one. Each connection does its TLS handshake
/// in its own task: one client that never speaks blocks nobody else.
async fn serve(app: Arc<App>, listener: TcpListener, tls: Option<(PathBuf, PathBuf)>) -> std::io::Result<()> {
    let service = Router::new()
        .fallback(handle)
        .with_state(app)
        .into_make_service_with_connect_info::<SocketAddr>();
    listener.set_nonblocking(true)?;
    match tls {
        Some((chain, key)) => {
            let config = RustlsConfig::from_pem_file(chain, key).await?;
            axum_server::from_tcp_rustls(listener, config)?.serve(service).await
        }
        None => axum_server::from_tcp(listener)?.serve(service).await,
    }
}

fn env(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.to_owned())
}

fn minutes(name: &str, default: &str) -> f64 {
    env(name, default)
        .parse()
        .unwrap_or_else(|_| panic!("{name} must be a number of minutes"))
}

#[tokio::main]
async fn main() {
    if std::env::args().nth(1).as_deref() == Some("--version") {
        println!("{VERSION}"); // an update runs the new binary so before it installs it
        return;
    }
    let root = env("ROOT", "/data");
    let port: u16 = env("PORT", "8765").parse().expect("PORT must be a port number");
    // DSM on this NAS, as the container reaches it. Set: every search needs a NAS account (each person's own, as for
    // \\NAS) and finds only the shared folders DSM lets that account open. Unset: no login, everyone finds everything.
    let dsm_url = env("DSM_URL", "");
    let app = Arc::new(App {
        nas: env("NAS_NAME", "NAS"),
        scan: ScanConfig {
            root: PathBuf::from(root.trim_end_matches('/')),
            // shared folders left out when a whole volume is mounted; homes holds every user's own folder
            skip_shares: env("SKIP_SHARES", "homes")
                .split(',')
                .map(|s| s.trim().to_lowercase())
                .filter(|s| !s.is_empty())
                .collect(),
        },
        scan_minutes: minutes("SCAN_MINUTES", "30"),
        check_minutes: minutes("CHECK_MINUTES", "1"),
        index: RwLock::new(Index::empty()),
        logins: Logins::new(&dsm_url, Duration::from_secs(4)),
        updater: update::Updater::new(
            update::RELEASES,
            std::env::current_exe().expect("this binary's path"),
            VERSION,
        ),
        restart: update::restart,
    });
    // DSM's own certificate, mounted read-only: the server then speaks HTTPS, so NAS passwords never cross the LAN
    // in plain text
    let tls = certificate(Path::new(&env("CERT_DIR", "/cert")), &dsm_url).unwrap_or_else(|e| {
        eprintln!("{e}");
        std::process::exit(1)
    });
    let listener = TcpListener::bind(("0.0.0.0", port)).expect("the port");
    let scanner = app.clone();
    std::thread::spawn(move || scanner.scan_forever());
    let logins = if dsm_url.is_empty() {
        "no logins (DSM_URL unset)".to_owned()
    } else {
        format!("NAS account logins via {dsm_url}")
    };
    println!(
        "nas-search {VERSION} serving {}://0.0.0.0:{port}  root={root}  {logins}",
        if tls.is_some() { "https" } else { "http" }
    );
    serve(app, listener, tls).await.expect("the server");
}
