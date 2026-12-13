//! Updates from the web page, like NasSearch.exe's own: the latest GitHub release's server for this CPU replaces
//! this binary, and the server restarts into it. Anyone who may search may start one; it only ever installs a newer
//! version from this repo's releases, checked against GitHub's SHA-256 digest and run once before it is put in place.

use crate::login::Refused;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const RELEASES: &str = "https://api.github.com/repos/Njza/everythingnas/releases/latest";

/// This CPU's binary in a release: nas-search-x86_64 or nas-search-aarch64, as `uname -m` names them.
pub fn asset() -> String {
    format!("nas-search-{}", std::env::consts::ARCH)
}

pub struct Updater {
    /// GitHub's latest release, as its API describes it
    pub releases: String,
    /// this binary; docker-compose.yml mounts its folder writable, so it can be replaced
    pub exe: PathBuf,
    pub current: String,
    client: reqwest::Client,
    /// one install at a time
    lock: tokio::sync::Mutex<()>,
}

struct Latest {
    version: String,
    url: String,
    digest: Option<String>,
}

/// Whether version v, like "1.2.0", comes after current.
pub fn newer(v: &str, current: &str) -> bool {
    let parts = |s: &str| s.split('.').map(str::parse::<u64>).collect::<Result<Vec<_>, _>>();
    matches!((parts(v), parts(current)), (Ok(a), Ok(b)) if a > b)
}

fn refused(code: u16, why: String) -> Refused {
    Refused { code, why }
}

impl Updater {
    pub fn new(releases: &str, exe: PathBuf, current: &str) -> Updater {
        // GitHub's API answers no request without a User-Agent; its certificate is checked
        let client = reqwest::Client::builder()
            .user_agent("nas-search")
            .build()
            .expect("an HTTP client");
        Updater {
            releases: releases.to_owned(),
            exe,
            current: current.to_owned(),
            client,
            lock: Default::default(),
        }
    }

    async fn latest(&self) -> Result<Latest, String> {
        let get = async {
            self.client
                .get(&self.releases)
                .send()
                .await?
                .error_for_status()?
                .json::<Value>()
                .await
        };
        let r = get.await.map_err(|e| e.to_string())?;
        let version = r["tag_name"]
            .as_str()
            .ok_or("no tag_name")?
            .trim_start_matches(['v', 'V'])
            .to_owned();
        let name = asset();
        let a = r["assets"]
            .as_array()
            .and_then(|a| a.iter().find(|a| a["name"] == name.as_str()));
        let a = a.ok_or_else(|| format!("v{version} 里没有 {name}"))?;
        Ok(Latest {
            version,
            url: a["browser_download_url"].as_str().unwrap_or_default().to_owned(),
            digest: a["digest"].as_str().map(str::to_owned),
        })
    }

    /// For the web page: this version, the latest one, and whether that is newer.
    pub async fn check(&self) -> Result<Value, Refused> {
        let l = self
            .latest()
            .await
            .map_err(|e| refused(502, format!("查不到 GitHub 上的版本：{e}")))?;
        Ok(json!({"version": self.current, "latest": l.version, "newer": newer(&l.version, &self.current)}))
    }

    /// Installs the latest release's binary when it is newer. Returns the version it installed; None when this one
    /// is the newest. The caller restarts into it.
    pub async fn update(&self) -> Result<Option<String>, Refused> {
        let _one = self.lock.lock().await;
        let fetch = |e: String| refused(502, format!("取不到 GitHub 上的新版本：{e}"));
        let l = self.latest().await.map_err(fetch)?;
        if !newer(&l.version, &self.current) {
            return Ok(None);
        }
        let get = async { self.client.get(&l.url).send().await?.error_for_status()?.bytes().await };
        let data = get.await.map_err(|e| fetch(e.to_string()))?;
        // a release without a digest (an older upload) is trusted on HTTPS alone, as by NasSearch.exe
        if let Some(want) = l.digest.as_deref().and_then(|d| d.strip_prefix("sha256:")) {
            let got: String = Sha256::digest(&data).iter().map(|b| format!("{b:02x}")).collect();
            if got != want.to_lowercase() {
                return Err(refused(502, "下载的文件校验不对".to_owned()));
            }
        }
        let new = self.exe.with_extension("new");
        let cannot_write = |e: std::io::Error| {
            refused(
                500,
                format!(
                    "写不了 {}：{e}。docker-compose.yml 里要用 - .:/app 挂载整个文件夹",
                    self.exe.display()
                ),
            )
        };
        std::fs::write(&new, &data).map_err(cannot_write)?;
        std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o755)).map_err(cannot_write)?;
        // a binary that would not even start here (another CPU, a broken build) is never installed
        let ran = Command::new(&new).arg("--version").output();
        let said = ran
            .as_ref()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned());
        if said.as_deref().ok() != Some(l.version.as_str()) {
            let _ = std::fs::remove_file(&new);
            let why = match ran {
                Err(e) => e.to_string(),
                Ok(o) => format!("它说自己是 {:?}", String::from_utf8_lossy(&o.stdout).trim()),
            };
            return Err(refused(502, format!("v{} 在这台 NAS 上运行不了：{why}", l.version)));
        }
        std::fs::rename(&new, &self.exe).map_err(cannot_write)?; // the whole new file or the old one, never half
        Ok(Some(l.version))
    }
}

/// The same command, new code; the index is built again. If it cannot start, Docker starts the container again.
pub fn restart(exe: &Path) {
    println!("restarting into the new nas-search");
    let e = Command::new(exe).args(std::env::args_os().skip(1)).exec();
    eprintln!("could not restart into {}: {e}", exe.display());
    std::process::exit(1);
}
