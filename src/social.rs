//! Ferrocap Social: accounts, the clip feed and posting clips.
//!
//! Talks to the API on ferrocap.xyz (`/api/v1`, see site/api/v1.js). Every account gets a small free
//! quota of clips hosted by Ferrocap; past that, clips go to the user's own S3-compatible storage
//! (Cloudflare R2, Backblaze B2…), which Ferrocap uploads to itself (signed here, the keys never leave
//! this PC) and only registers the public link with the site.
//!
//! The sign-in token and the storage secret are kept encrypted with Windows' DPAPI (only this Windows
//! user can read them).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use eframe::egui::{self, Align2, Color32, CornerRadius, Pos2, Rect, Sense, Stroke, StrokeKind, Ui, Vec2, pos2, vec2};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::app::{HudPhase, ToastKind, core, hud_set};
use crate::sys;
use crate::theme::*;

pub const DEFAULT_API: &str = "https://www.ferrocap.xyz/api/v1";

fn api_base() -> String {
    std::env::var("FC_API").unwrap_or_else(|_| DEFAULT_API.to_string())
}

// ------------------------------------------------------------------ secrets (DPAPI)

/// Encrypt for this Windows user; hex text for the settings file. Empty stays empty.
pub fn protect(s: &str) -> String {
    use windows_sys::Win32::Security::Cryptography::{CRYPT_INTEGER_BLOB, CryptProtectData};
    if s.is_empty() {
        return String::new();
    }
    unsafe {
        let input = CRYPT_INTEGER_BLOB { cbData: s.len() as u32, pbData: s.as_ptr() as *mut u8 };
        let mut out = CRYPT_INTEGER_BLOB { cbData: 0, pbData: std::ptr::null_mut() };
        if CryptProtectData(&input, std::ptr::null(), std::ptr::null(), std::ptr::null(), std::ptr::null(), 0, &mut out) == 0 {
            return String::new();
        }
        let bytes = std::slice::from_raw_parts(out.pbData, out.cbData as usize);
        let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        windows_sys::Win32::Foundation::LocalFree(out.pbData as _);
        hex
    }
}

pub fn unprotect(hex: &str) -> String {
    use windows_sys::Win32::Security::Cryptography::{CRYPT_INTEGER_BLOB, CryptUnprotectData};
    if hex.is_empty() || hex.len() % 2 != 0 {
        return String::new();
    }
    let Ok(bytes) = (0..hex.len()).step_by(2).map(|i| u8::from_str_radix(&hex[i..i + 2], 16)).collect::<Result<Vec<u8>, _>>() else {
        return String::new();
    };
    unsafe {
        let input = CRYPT_INTEGER_BLOB { cbData: bytes.len() as u32, pbData: bytes.as_ptr() as *mut u8 };
        let mut out = CRYPT_INTEGER_BLOB { cbData: 0, pbData: std::ptr::null_mut() };
        if CryptUnprotectData(&input, std::ptr::null_mut(), std::ptr::null(), std::ptr::null(), std::ptr::null(), 0, &mut out) == 0 {
            return String::new();
        }
        let s = String::from_utf8_lossy(std::slice::from_raw_parts(out.pbData, out.cbData as usize)).to_string();
        windows_sys::Win32::Foundation::LocalFree(out.pbData as _);
        s
    }
}

/// (troubleshooting runs without the app: the token lives here instead of the settings)
static TEST_TOKEN: Mutex<Option<String>> = Mutex::new(None);

fn token() -> Option<String> {
    if !crate::app::core_ready() {
        return TEST_TOKEN.lock().unwrap().clone();
    }
    let t = unprotect(&core().settings().social_token);
    (!t.is_empty()).then_some(t)
}

fn set_token(t: Option<&str>, username: &str) {
    if !crate::app::core_ready() {
        *TEST_TOKEN.lock().unwrap() = t.map(String::from);
        return;
    }
    let mut s = core().settings();
    s.social_token = t.map(protect).unwrap_or_default();
    s.social_user = username.to_string();
    core().apply(s);
}

// ------------------------------------------------------------------ API

/// One API call. JSON in and out; errors are the server's own message.
pub fn call(method: &str, path: &str, body: Option<&Value>) -> Result<Value, String> {
    let url = format!("{}{}", api_base(), path);
    let mut cmd = sys::quiet("curl.exe");
    cmd.args(["-sS", "--max-time", "30", "-X", method, "-H", "content-type: application/json", "-w", "\n%{http_code}"]);
    if let Some(t) = token() {
        cmd.arg("-H").arg(format!("authorization: Bearer {t}"));
    }
    if body.is_some() {
        cmd.args(["--data-binary", "@-"]);
    }
    cmd.arg(&url).stdin(if body.is_some() { Stdio::piped() } else { Stdio::null() }).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("curl: {e}"))?;
    if let Some(b) = body {
        use std::io::Write;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(b.to_string().as_bytes());
        }
    }
    let o = child.wait_with_output().map_err(|e| e.to_string())?;
    let out = String::from_utf8_lossy(&o.stdout).to_string();
    let (json_part, code) = match out.rfind('\n') {
        Some(i) => (&out[..i], out[i + 1..].trim().parse::<u32>().unwrap_or(0)),
        None => ("", 0),
    };
    if code == 0 {
        return Err("Can't reach ferrocap.xyz. Check your internet connection.".into());
    }
    let v: Value = serde_json::from_str(json_part).unwrap_or(Value::Null);
    if (200..300).contains(&code) {
        Ok(v)
    } else {
        if code == 401 && token().is_some() && !path.starts_with("/login") && !path.starts_with("/me/password") && method != "DELETE" {
            set_token(None, "");
        }
        Err(v.get("error").and_then(|e| e.as_str()).map(String::from).unwrap_or_else(|| format!("ferrocap.xyz answered {code}.")))
    }
}

/// Upload a file to a presigned URL (PUT).
fn put_file(url: &str, file: &Path, content_type: &str) -> Result<(), String> {
    let o = sys::quiet("curl.exe")
        .args(["-sS", "--fail", "--max-time", "900", "-X", "PUT", "-H"])
        .arg(format!("content-type: {content_type}"))
        .arg("-T")
        .arg(file)
        .arg(url)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("curl: {e}"))?;
    if o.status.success() {
        Ok(())
    } else {
        Err(crate::engine::tidy_error(String::from_utf8_lossy(&o.stderr).lines().last().unwrap_or("The upload failed.")))
    }
}

// ------------------------------------------------------------------ own storage (S3 SigV4)

fn sha256_hex(data: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(data).iter().map(|b| format!("{b:02x}")).collect()
}

fn hmac(key: &[u8], data: &[u8]) -> Vec<u8> {
    use hmac::Mac;
    let mut m = hmac::Hmac::<sha2::Sha256>::new_from_slice(key).expect("hmac key");
    m.update(data);
    m.finalize().into_bytes().to_vec()
}

fn uri_enc(s: &str) -> String {
    s.bytes()
        .map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") })
        .collect()
}

/// An S3 presigned URL (SigV4, path style). `amz_date` like 20261130T120000Z.
#[allow(clippy::too_many_arguments)]
pub fn presign(method: &str, host: &str, path: &str, region: &str, access_key: &str, secret: &str, expires: u32, amz_date: &str) -> String {
    let date = &amz_date[..8];
    let scope = format!("{date}/{region}/s3/aws4_request");
    let mut params = [
        ("X-Amz-Algorithm", "AWS4-HMAC-SHA256".to_string()),
        ("X-Amz-Credential", format!("{access_key}/{scope}")),
        ("X-Amz-Date", amz_date.to_string()),
        ("X-Amz-Expires", expires.to_string()),
        ("X-Amz-SignedHeaders", "host".to_string()),
    ];
    params.sort_by(|a, b| a.0.cmp(b.0));
    let qs = params.iter().map(|(k, v)| format!("{}={}", uri_enc(k), uri_enc(v))).collect::<Vec<_>>().join("&");
    let canonical = format!("{method}\n{path}\n{qs}\nhost:{host}\n\nhost\nUNSIGNED-PAYLOAD");
    let to_sign = format!("AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}", sha256_hex(canonical.as_bytes()));
    let k = hmac(format!("AWS4{secret}").as_bytes(), date.as_bytes());
    let k = hmac(&k, region.as_bytes());
    let k = hmac(&k, b"s3");
    let k = hmac(&k, b"aws4_request");
    let sig: String = hmac(&k, to_sign.as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
    format!("https://{host}{path}?{qs}&X-Amz-Signature={sig}")
}

fn amz_now() -> String {
    // UTC now as YYYYMMDDTHHMMSSZ
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) as i64;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    // civil from days (Howard Hinnant)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}{m:02}{d:02}T{:02}{:02}{:02}Z", rem / 3600, rem / 60 % 60, rem % 60)
}

#[derive(Clone)]
pub struct OwnStorage {
    pub host: String,
    pub region: String,
    pub bucket: String,
    pub access_key: String,
    pub secret: String,
    pub public_url: String,
}

pub fn own_storage() -> Option<OwnStorage> {
    if !crate::app::core_ready() {
        return None;
    }
    let s = core().settings();
    let host = s.own_endpoint.trim().trim_start_matches("https://").trim_start_matches("http://").trim_end_matches('/').to_string();
    let secret = unprotect(&s.own_secret);
    let o = OwnStorage {
        host,
        region: if s.own_region.trim().is_empty() { "auto".into() } else { s.own_region.trim().to_string() },
        bucket: s.own_bucket.trim().to_string(),
        access_key: s.own_access_key.trim().to_string(),
        secret,
        public_url: s.own_public_url.trim().trim_end_matches('/').to_string(),
    };
    (!o.host.is_empty() && !o.bucket.is_empty() && !o.access_key.is_empty() && !o.secret.is_empty() && o.public_url.starts_with("https://")).then_some(o)
}

/// Upload `file` to the user's own storage as `key`; returns its public URL.
fn own_put(o: &OwnStorage, file: &Path, key: &str, content_type: &str) -> Result<String, String> {
    let path = format!("/{}/{}", uri_enc(&o.bucket), key.split('/').map(uri_enc).collect::<Vec<_>>().join("/"));
    let url = presign("PUT", &o.host, &path, &o.region, &o.access_key, &o.secret, 900, &amz_now());
    put_file(&url, file, content_type).map_err(|e| format!("Your storage refused the upload: {e}"))?;
    Ok(format!("{}/{}", o.public_url, key))
}

/// Upload a tiny file to the user's storage and read it back from the public link.
pub fn test_own_storage() -> Result<(), String> {
    let o = own_storage().ok_or("Fill in every storage field first (the public link must start with https://).")?;
    let tmp = std::env::temp_dir().join(format!("ferrocap-storage-test-{}.txt", std::process::id()));
    std::fs::write(&tmp, b"ferrocap storage test").map_err(|e| e.to_string())?;
    let key = format!("ferrocap/test-{}.txt", std::process::id());
    let url = own_put(&o, &tmp, &key, "text/plain");
    let _ = std::fs::remove_file(&tmp);
    let url = url?;
    let got = sys::quiet("curl.exe").args(["-sS", "--fail", "--max-time", "20"]).arg(&url).output().map_err(|e| e.to_string())?;
    if got.status.success() && got.stdout.starts_with(b"ferrocap storage test") {
        Ok(())
    } else {
        Err(format!("Uploading worked, but the public link doesn't serve the file: {url}"))
    }
}

// ------------------------------------------------------------------ data

#[derive(Clone, Default, Deserialize)]
pub struct Quota {
    #[serde(default)]
    pub used: u32,
    #[serde(default)]
    pub limit: u32,
    #[serde(default)]
    pub max_mb: f64,
    #[serde(default)]
    pub max_seconds: f64,
}

#[derive(Clone, Default, Deserialize)]
pub struct Me {
    pub username: String,
    pub display_name: String,
    #[serde(default)]
    pub bio: String,
    #[serde(default)]
    pub avatar_color: String,
    #[serde(default)]
    pub avatar_url: Option<String>,
    #[serde(default)]
    pub admin: bool,
    #[serde(default)]
    pub banned: bool,
    #[serde(default)]
    pub clips: u32,
    #[serde(default)]
    pub quota: Option<Quota>,
}

#[derive(Clone, Default, Deserialize)]
pub struct GameStat {
    pub game: String,
    #[serde(default)]
    pub clips: u32,
    #[serde(default)]
    pub last: String,
}

/// A player's profile page (GET /users/<name>).
#[derive(Clone, Default, Deserialize)]
pub struct Profile {
    pub username: String,
    pub display_name: String,
    #[serde(default)]
    pub bio: String,
    #[serde(default)]
    pub avatar_color: String,
    #[serde(default)]
    pub avatar_url: Option<String>,
    #[serde(default)]
    pub banner_url: Option<String>,
    #[serde(default)]
    pub admin: bool,
    #[serde(default)]
    pub clips: u32,
    #[serde(default)]
    pub likes: u32,
    #[serde(default)]
    pub views: u32,
    #[serde(default)]
    pub seconds: f64,
    #[serde(default)]
    pub followers: u32,
    #[serde(default)]
    pub following: u32,
    #[serde(default)]
    pub is_following: bool,
    #[serde(default)]
    pub is_me: bool,
    #[serde(default)]
    pub games: Vec<GameStat>,
    #[serde(default)]
    pub recent: Option<Clip>,
    #[serde(default)]
    pub top: Option<Clip>,
    #[serde(default)]
    pub playing: Option<Playing>,
    #[serde(default)]
    pub last_played: Option<LastPlayed>,
    #[serde(default)]
    pub playtime: Vec<PlayStat>,
    #[serde(default)]
    pub playtime_total: f64,
}

#[derive(Clone, Default, Deserialize)]
pub struct Playing {
    pub game: String,
    #[serde(default)]
    pub since: String,
}

#[derive(Clone, Default, Deserialize)]
pub struct LastPlayed {
    pub game: String,
    #[serde(default)]
    pub at: String,
}

#[derive(Clone, Default, Deserialize)]
pub struct PlayStat {
    pub game: String,
    #[serde(default)]
    pub seconds: f64,
    #[serde(default)]
    pub last: String,
}

/// Tells Ferrocap Social which game is running, about once a minute, so your profile shows
/// "Playing <game>" and your playtime adds up. Sends {game: null} once when the game closes.
pub fn spawn_presence() {
    std::thread::Builder::new()
        .name("presence".into())
        .spawn(|| {
            let mut sent: Option<String> = None;
            let mut last = Instant::now() - std::time::Duration::from_secs(3600);
            loop {
                std::thread::sleep(std::time::Duration::from_secs(5));
                if !crate::app::core_ready() {
                    continue;
                }
                let s = core().settings();
                let on = s.share_playing && !s.social_token.is_empty();
                let game = if on { crate::procs::game_name().filter(|g| !g.trim().is_empty()) } else { None };
                let due = match (&game, &sent) {
                    (Some(g), Some(o)) => g != o || last.elapsed().as_secs() >= 60,
                    (Some(_), None) => true,
                    (None, Some(_)) => true,
                    (None, None) => false,
                };
                if !due {
                    continue;
                }
                if token().is_none() {
                    sent = None;
                    continue;
                }
                if let Err(e) = call("POST", "/me/presence", Some(&json!({ "game": game }))) {
                    log::debug!("presence: {e}");
                }
                // next beat in a minute either way (no tight retry loop when offline)
                last = Instant::now();
                sent = game;
            }
        })
        .ok();
}

/// A new recovery code to show once (from sign-up, a reset, or an admin)
static NEW_CODE: Mutex<Option<String>> = Mutex::new(None);

#[derive(Clone, Default, Deserialize)]
pub struct ClipUser {
    pub username: String,
    pub display_name: String,
    #[serde(default)]
    pub avatar_color: String,
    #[serde(default)]
    pub avatar_url: Option<String>,
}

#[derive(Clone, Default, Deserialize)]
pub struct Clip {
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub game: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub thumb_url: Option<String>,
    #[serde(default)]
    pub duration: f64,
    #[serde(default)]
    pub views: u32,
    #[serde(default)]
    pub likes: u32,
    #[serde(default)]
    pub liked: bool,
    #[serde(default)]
    pub created_at: String,
    pub user: ClipUser,
    #[serde(default)]
    pub can_delete: bool,
    #[serde(default)]
    pub page: String,
}

/// Texture coordinates that fill `area` with a picture of `tex` size without stretching (crop the rest).
fn cover_uv(tex: Vec2, area: Vec2) -> Rect {
    if tex.x <= 0.0 || tex.y <= 0.0 || area.x <= 0.0 || area.y <= 0.0 {
        return Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0));
    }
    let k = (area.x / tex.x).max(area.y / tex.y);
    let (u, v) = ((area.x / k) / tex.x, (area.y / k) / tex.y);
    Rect::from_center_size(pos2(0.5, 0.5), vec2(u, v))
}

fn hex_color(s: &str) -> Color32 {
    let h = s.trim_start_matches('#');
    if h.len() == 6 {
        if let Ok(v) = u32::from_str_radix(h, 16) {
            return Color32::from_rgb((v >> 16) as u8, (v >> 8) as u8, v as u8);
        }
    }
    Color32::from_rgb(0xff, 0x7a, 0x2e)
}

/// "1h 12m", "5m", "40s"
fn play_dur(a: i64) -> String {
    let a = a.max(0);
    if a >= 3600 {
        format!("{}h {}m", a / 3600, a / 60 % 60)
    } else if a >= 60 {
        format!("{}m", a / 60)
    } else {
        format!("{a}s")
    }
}

fn ago(iso: &str) -> String {
    let a = secs_since(iso);
    if a < 60 {
        "just now".into()
    } else if a < 3600 {
        format!("{} min ago", a / 60)
    } else if a < 86_400 {
        format!("{} h ago", a / 3600)
    } else {
        format!("{} d ago", a / 86_400)
    }
}

fn secs_since(iso: &str) -> i64 {
    // "2026-11-30T22:42:11.560Z" -> seconds since
    let p = |a: usize, b: usize| iso.get(a..b).and_then(|v| v.parse::<i64>().ok()).unwrap_or(0);
    let (y, mo, d, h, mi, s) = (p(0, 4), p(5, 7), p(8, 10), p(11, 13), p(14, 16), p(17, 19));
    let days = {
        let (y, m) = if mo <= 2 { (y - 1, mo + 9) } else { (y, mo - 3) };
        let era = y.div_euclid(400);
        let yoe = y - era * 400;
        let doy = (153 * m + 2) / 5 + d - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        era * 146_097 + doe - 719_468
    };
    let t = days * 86_400 + h * 3600 + mi * 60 + s;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    (now - t).max(0)
}

// ------------------------------------------------------------------ background jobs

type Job<T> = Arc<Mutex<Option<Result<T, String>>>>;

fn spawn<T: Send + 'static>(f: impl FnOnce() -> Result<T, String> + Send + 'static) -> Job<T> {
    let j: Job<T> = Arc::new(Mutex::new(None));
    let j2 = j.clone();
    std::thread::spawn(move || {
        let r = f();
        *j2.lock().unwrap() = Some(r);
        core().repaint();
    });
    j
}

fn take<T>(j: &mut Option<Job<T>>) -> Option<Result<T, String>> {
    let r = j.as_ref()?.lock().unwrap().take();
    if r.is_some() {
        *j = None;
    }
    r
}

/// Set from the posting thread: the feed / quota should be loaded again.
static DIRTY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

// ------------------------------------------------------------------ posting

pub const GAME_SUGGESTIONS: [&str; 12] =
    ["Roblox", "Minecraft", "Fortnite", "VALORANT", "Counter-Strike 2", "Rocket League", "Apex Legends", "Overwatch 2", "League of Legends", "GTA V", "Marvel Rivals", "Other"];

pub struct PostDialog {
    pub path: PathBuf,
    pub title: String,
    pub game: String,
    opened: Instant,
}

impl PostDialog {
    pub fn new(path: PathBuf, game: Option<String>) -> Self {
        let title = game.clone().map(|g| format!("{g} clip")).unwrap_or_default();
        Self { path, title, game: game.unwrap_or_else(|| "Other".into()), opened: Instant::now() }
    }
}

/// Post a clip in the background: shrink it if needed, upload (Ferrocap's quota first, then your own
/// storage), register it. Progress in the corner notification; the link is copied when it's up.
pub fn start_post(path: PathBuf, title: String, game: String) {
    std::thread::spawn(move || {
        hud_set(HudPhase::Working { title: "Posting to Social".into(), detail: title.clone(), progress: None });
        match post(&path, &title, &game) {
            Ok(page) => {
                if let Ok(mut cb) = arboard::Clipboard::new() {
                    let _ = cb.set_text(page.clone());
                }
                hud_set(HudPhase::Done { title: "Posted".into(), detail: "Link copied".into() });
                core().toast(ToastKind::Clip, "Posted to Social", format!("Link copied: {page}"), None);
            }
            Err(e) => {
                hud_set(HudPhase::Failed { detail: e.clone() });
                core().toast(ToastKind::Error, "Couldn't post the clip", e, None);
            }
        }
        DIRTY.store(true, std::sync::atomic::Ordering::SeqCst);
        core().repaint();
    });
}

fn post(path: &Path, title: &str, game: &str) -> Result<String, String> {
    if token().is_none() {
        return Err("Sign in on the Social page first.".into());
    }
    let me: Me = serde_json::from_value(call("GET", "/me", None)?["user"].clone()).map_err(|e| e.to_string())?;
    let q = me.quota.clone().unwrap_or_default();
    let pr = crate::editor::probe(path).ok_or("Couldn't read the clip.")?;
    let max_s = if q.max_seconds > 0.0 { q.max_seconds } else { 180.0 };
    if pr.duration > max_s + 0.5 {
        return Err(format!("Clips can be up to {max_s:.0} seconds. Trim it in the editor first."));
    }
    let hosted = q.used < q.limit;
    let own = own_storage();
    if !hosted && own.is_none() {
        return Err(format!("You've used your {} free clips. Delete one on the Social page, or add your own storage in Settings → Social.", q.limit));
    }
    // keep it small enough to stream well: Ferrocap's hosting has a size cap, own storage gets the same
    let cap = ((if q.max_mb > 0.0 { q.max_mb } else { 60.0 }) * 1_000_000.0 * 0.9) as u64;
    let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(u64::MAX);
    let mut temp = Vec::new();
    let video = if size > cap || pr.height > 1080 || pr.fps > 61.0 {
        let step = |p: f32| hud_set(HudPhase::Working { title: "Posting to Social".into(), detail: "Making it streamable".into(), progress: Some(p) });
        step(0.0);
        let t = crate::share::shrink_to(path, cap, &step)?;
        temp.push(t.clone());
        t
    } else {
        path.to_path_buf()
    };
    let thumb = std::env::temp_dir().join(format!("ferrocap-thumb-{}.jpg", std::process::id()));
    let ff = sys::ffmpeg_path().ok_or("ffmpeg.exe not found")?;
    let _ = sys::quiet(&ff)
        .args(["-hide_banner", "-loglevel", "error", "-y", "-ss", &format!("{:.2}", (pr.duration / 3.0).min(2.0)), "-i"])
        .arg(&video)
        .args(["-frames:v", "1", "-vf", "scale=640:-2", "-q:v", "4"])
        .arg(&thumb)
        .output();
    temp.push(thumb.clone());
    let has_thumb = thumb.exists();
    let vsize = std::fs::metadata(&video).map(|m| m.len()).unwrap_or(0);
    let pv = crate::editor::probe(&video).unwrap_or(pr);
    hud_set(HudPhase::Working { title: "Posting to Social".into(), detail: "Uploading".into(), progress: None });
    let r = (|| -> Result<String, String> {
        if hosted {
            let up = call("POST", "/clips/upload", Some(&json!({ "size": vsize, "duration": pv.duration, "title": title, "game": game })))?;
            let id = up["id"].as_str().ok_or("Bad answer from ferrocap.xyz")?.to_string();
            put_file(up["video_put_url"].as_str().unwrap_or_default(), &video, "video/mp4")?;
            if has_thumb {
                let _ = put_file(up["thumb_put_url"].as_str().unwrap_or_default(), &thumb, "image/jpeg");
            }
            let done = call("POST", "/clips", Some(&json!({ "id": id, "title": title, "game": game, "duration": pv.duration, "width": pv.width, "height": pv.height })))?;
            Ok(done["page"].as_str().unwrap_or_default().to_string())
        } else {
            let o = own.clone().unwrap();
            let stem = format!("ferrocap/{}-{:08x}", sys::timestamp(), rand_u32());
            let url = own_put(&o, &video, &format!("{stem}.mp4"), "video/mp4")?;
            let thumb_url = if has_thumb { own_put(&o, &thumb, &format!("{stem}.jpg"), "image/jpeg").ok() } else { None };
            let done = call(
                "POST",
                "/clips",
                Some(&json!({ "hosted": "own", "url": url, "thumb_url": thumb_url, "title": title, "game": game, "duration": pv.duration, "width": pv.width, "height": pv.height, "size": vsize })),
            )?;
            Ok(done["page"].as_str().unwrap_or_default().to_string())
        }
    })();
    for t in temp {
        let _ = std::fs::remove_file(t);
    }
    r
}

fn rand_u32() -> u32 {
    let mut b = [0u8; 4];
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    b.copy_from_slice(&(t as u32 ^ (std::process::id().rotate_left(16))).to_le_bytes());
    u32::from_le_bytes(b)
}

// ------------------------------------------------------------------ the Social page

#[derive(Clone, Copy, PartialEq)]
pub enum View {
    Feed,
    Following,
    Profile,
    Account,
    Admin,
}

enum Pic {
    Loading(Job<Vec<u8>>),
    Ready(egui::TextureHandle),
    Failed,
}

pub struct SocialUi {
    pub view: View,
    me: Option<Me>,
    me_job: Option<Job<Option<Me>>>,
    started: bool,
    clips: Vec<Clip>,
    feed_job: Option<Job<(Vec<Clip>, Option<String>, bool)>>,
    next: Option<String>,
    games: Vec<(String, u32)>,
    games_job: Option<Job<Vec<(String, u32)>>>,
    game: Option<String>,
    sort_top: bool,
    pics: HashMap<String, Pic>,
    feed_err: Option<String>,
    // account forms
    li_user: String,
    li_pw: String,
    su_user: String,
    su_name: String,
    su_pw: String,
    ed_name: String,
    ed_bio: String,
    ed_color: String,
    pw_old: String,
    pw_new: String,
    del_pw: String,
    form_err: Option<String>,
    form_ok: Option<String>,
    busy: Option<Job<Option<Me>>>,
    // admin
    admin_q: String,
    admin_users: Vec<Me>,
    admin_job: Option<Job<Vec<Me>>>,
    /// whose profile is shown (None: your own)
    profile_user: Option<String>,
    profile: Option<Profile>,
    profile_job: Option<Job<Profile>>,
    profile_clips: Vec<Clip>,
    profile_clips_job: Option<Job<Vec<Clip>>>,
    ptab: u8,
    ptab_changed: Instant,
    profile_opened: Instant,
    profile_closing: Option<(Instant, View)>,
    prev_view: View,
    follow_job: Option<Job<(bool, u32)>>,
    /// sign-in card: 0 sign in, 1 create account, 2 forgot password
    auth_mode: u8,
    rs_user: String,
    rs_code: String,
    rs_pw: String,
    rec_pw: String,
    show_code: Option<String>,
    /// a clip the app should open in its viewer
    pub open: Option<Clip>,
    pub post: Option<PostDialog>,
    /// the storage secret as typed (the settings keep it encrypted)
    pub secret_edit: Option<String>,
    pub storage_test: Option<Job<()>>,
    pub storage_msg: Option<(bool, String)>,
}

const COLORS: [&str; 10] = ["#ff7a2e", "#ef3b4a", "#f472b6", "#a855f7", "#3b82f6", "#14b8a6", "#22c55e", "#fbbf24", "#f1e9e1", "#64748b"];

impl Default for SocialUi {
    fn default() -> Self {
        Self {
            view: View::Feed,
            me: None,
            me_job: None,
            started: false,
            clips: Vec::new(),
            feed_job: None,
            next: None,
            games: Vec::new(),
            games_job: None,
            game: None,
            sort_top: false,
            pics: HashMap::new(),
            feed_err: None,
            li_user: String::new(),
            li_pw: String::new(),
            su_user: String::new(),
            su_name: String::new(),
            su_pw: String::new(),
            ed_name: String::new(),
            ed_bio: String::new(),
            ed_color: String::new(),
            pw_old: String::new(),
            pw_new: String::new(),
            del_pw: String::new(),
            form_err: None,
            form_ok: None,
            busy: None,
            admin_q: String::new(),
            admin_users: Vec::new(),
            admin_job: None,
            profile_user: None,
            profile: None,
            profile_job: None,
            profile_clips: Vec::new(),
            profile_clips_job: None,
            ptab: 0,
            ptab_changed: Instant::now(),
            profile_opened: Instant::now(),
            profile_closing: None,
            prev_view: View::Feed,
            follow_job: None,
            auth_mode: 0,
            rs_user: String::new(),
            rs_code: String::new(),
            rs_pw: String::new(),
            rec_pw: String::new(),
            show_code: None,
            open: None,
            post: None,
            secret_edit: None,
            storage_test: None,
            storage_msg: None,
        }
    }
}

fn fetch_me() -> Result<Option<Me>, String> {
    if token().is_none() {
        return Ok(None);
    }
    match call("GET", "/me", None) {
        Ok(v) => Ok(serde_json::from_value(v["user"].clone()).ok()),
        Err(_) if token().is_none() => Ok(None), // signed out by the server
        Err(e) => Err(e),
    }
}

impl SocialUi {
    pub fn signed_in(&self) -> Option<&Me> {
        self.me.as_ref()
    }

    pub fn draw_avatar(&mut self, p: &egui::Painter, c: Pos2, r: f32, name: &str, color: &str, url: Option<&str>) {
        self.avatar(p, c, r, name, color, url);
    }

    fn set_me(&mut self, me: Option<Me>) {
        if let Some(m) = &me {
            self.ed_name = m.display_name.clone();
            self.ed_bio = m.bio.clone();
            self.ed_color = m.avatar_color.clone();
        }
        self.me = me;
    }

    fn load_feed(&mut self, more: bool) {
        let mut q = Vec::new();
        if let Some(g) = &self.game {
            q.push(format!("game={}", uri_enc(g)));
        }

        if self.sort_top {
            q.push("sort=top".into());
        }
        if more {
            if let Some(n) = &self.next {
                q.push(format!("before={}", uri_enc(n)));
            }
        }
        let path = if self.view == View::Following { "/following/clips".to_string() } else { format!("/clips?{}", q.join("&")) };
        self.feed_job = Some(spawn(move || {
            let v = call("GET", &path, None)?;
            let clips: Vec<Clip> = serde_json::from_value(v["clips"].clone()).map_err(|e| e.to_string())?;
            Ok((clips, v["next"].as_str().map(String::from), more))
        }));
        self.games_job = Some(spawn(|| {
            let v = call("GET", "/games", None)?;
            Ok(v["games"].as_array().map(|a| a.iter().map(|g| (g["game"].as_str().unwrap_or("").to_string(), g["clips"].as_u64().unwrap_or(0) as u32)).collect()).unwrap_or_default())
        }));
    }

    /// Show a player's profile (None: your own).
    pub fn open_profile(&mut self, user: Option<String>) {
        let name = match user.or_else(|| self.me.as_ref().map(|m| m.username.clone())) {
            Some(n) => n,
            None => {
                self.view = View::Account;
                return;
            }
        };
        if self.view != View::Profile {
            self.prev_view = self.view;
        }
        self.view = View::Profile;
        self.profile_closing = None;
        self.profile_opened = Instant::now();
        self.ptab = 0;
        self.ptab_changed = Instant::now();
        if self.profile.as_ref().is_none_or(|p| p.username != name) {
            self.profile = None;
            self.profile_clips.clear();
        }
        self.profile_user = Some(name.clone());
        let n2 = name.clone();
        self.profile_job = Some(spawn(move || {
            let v = call("GET", &format!("/users/{}", uri_enc(&n2)), None)?;
            serde_json::from_value(v["user"].clone()).map_err(|e| e.to_string())
        }));
        self.profile_clips_job = Some(spawn(move || {
            let v = call("GET", &format!("/clips?user={}&limit=60", uri_enc(&name)), None)?;
            serde_json::from_value(v["clips"].clone()).map_err(|e| e.to_string())
        }));
    }

    pub fn close_profile(&mut self, target: View) {
        if self.view == View::Profile && self.profile_closing.is_none() {
            self.profile_closing = Some((Instant::now(), target));
        } else {
            self.view = target;
        }
    }

    pub fn refresh(&mut self) {
        self.me_job = Some(spawn(fetch_me));
        self.load_feed(false);
    }

    /// Start a test of the user's own storage (Settings → Social).
    pub fn start_storage_test(&mut self) {
        self.storage_test = Some(spawn(test_own_storage));
    }

    /// Keep background work moving (called by the page, the post dialog and Settings).
    pub fn tick(&mut self, ctx: &egui::Context) {
        self.poll(ctx);
    }

    fn poll(&mut self, ctx: &egui::Context) {
        if !self.started {
            self.started = true;
            self.refresh();
        }
        if DIRTY.swap(false, std::sync::atomic::Ordering::SeqCst) {
            self.refresh();
        }
        if let Some(r) = take(&mut self.me_job) {
            if let Ok(me) = r {
                self.set_me(me);
            }
        }
        if let Some(r) = take(&mut self.busy) {
            match r {
                Ok(me) => {
                    let was_signed_in = self.me.is_some();
                    let signed_out = was_signed_in && me.is_none();
                    self.set_me(me);
                    self.form_err = None;
                    if signed_out {
                        self.view = View::Feed;
                    }
                    self.load_feed(false);
                    if self.view == View::Profile {
                        // a new picture or banner: show it
                        let u = self.profile_user.clone();
                        self.open_profile(u);
                    }
                }
                Err(e) => {
                    self.form_ok = None;
                    self.form_err = Some(e);
                }
            }
        }
        if let Some(r) = take(&mut self.feed_job) {
            match r {
                Ok((clips, next, more)) => {
                    if more {
                        self.clips.extend(clips);
                    } else {
                        self.clips = clips;
                    }
                    self.next = next;
                    self.feed_err = None;
                }
                Err(e) => self.feed_err = Some(e),
            }
        }
        if let Some(Ok(g)) = take(&mut self.games_job) {
            self.games = g;
        }
        if let Some(r) = take(&mut self.admin_job) {
            match r {
                Ok(u) => self.admin_users = u,
                Err(e) => core().toast(ToastKind::Error, "Admin", e, None),
            }
        }
        if let Some(r) = take(&mut self.profile_job) {
            match r {
                Ok(p) => self.profile = Some(p),
                Err(e) => core().toast(ToastKind::Error, "Couldn't load the profile", e, None),
            }
        }
        if let Some(Ok(c)) = take(&mut self.profile_clips_job) {
            self.profile_clips = c;
        }
        if let Some(r) = take(&mut self.follow_job) {
            match r {
                Ok((f, n)) => {
                    if let Some(p) = self.profile.as_mut() {
                        p.is_following = f;
                        p.followers = n;
                    }
                }
                Err(e) => core().toast(ToastKind::Error, "Couldn't follow", e, None),
            }
        }
        if let Some(c) = NEW_CODE.lock().unwrap().take() {
            self.show_code = Some(c);
        }
        if let Some(r) = take(&mut self.storage_test) {
            self.storage_msg = Some(match r {
                Ok(()) => (true, "Your storage works: uploaded a test file and read it back from the public link.".into()),
                Err(e) => (false, e),
            });
        }
        // finished picture downloads -> textures
        let mut ready = Vec::new();
        for (k, p) in self.pics.iter() {
            if let Pic::Loading(j) = p {
                if let Some(r) = j.lock().unwrap().take() {
                    ready.push((k.clone(), r));
                }
            }
        }
        for (k, r) in ready {
            let pic = match r.ok().and_then(|b| image::load_from_memory(&b).ok()) {
                Some(img) => {
                    let img = img.thumbnail(640, 640).to_rgba8();
                    let size = [img.width() as usize, img.height() as usize];
                    Pic::Ready(ctx.load_texture(format!("social-{k}"), egui::ColorImage::from_rgba_unmultiplied(size, img.as_raw()), egui::TextureOptions::LINEAR))
                }
                None => Pic::Failed,
            };
            self.pics.insert(k, pic);
        }
        let busy = self.me_job.is_some() || self.feed_job.is_some() || self.busy.is_some() || self.profile_job.is_some() || self.follow_job.is_some() || self.pics.values().any(|p| matches!(p, Pic::Loading(_)));
        if busy {
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
        }
    }

    fn pic(&mut self, url: &str) -> Option<egui::TextureHandle> {
        if url.is_empty() {
            return None;
        }
        match self.pics.get(url) {
            Some(Pic::Ready(t)) => Some(t.clone()),
            Some(_) => None,
            None => {
                if self.pics.values().filter(|p| matches!(p, Pic::Loading(_))).count() < 6 {
                    let u = url.to_string();
                    self.pics.insert(
                        url.to_string(),
                        Pic::Loading(spawn(move || {
                            let o = sys::quiet("curl.exe").args(["-sS", "--fail", "--max-time", "20", "-L"]).arg(&u).output().map_err(|e| e.to_string())?;
                            if o.status.success() { Ok(o.stdout) } else { Err("download failed".into()) }
                        })),
                    );
                }
                None
            }
        }
    }

    fn avatar(&mut self, p: &egui::Painter, c: Pos2, r: f32, name: &str, color: &str, url: Option<&str>) {
        let tex = url.and_then(|u| self.pic(u));
        let rect = Rect::from_center_size(c, vec2(r * 2.0, r * 2.0));
        match tex {
            Some(t) => {
                // round, and cropped to a square from the middle
                p.add(egui::epaint::RectShape::filled(rect, CornerRadius::same(r.min(127.0) as u8), Color32::WHITE).with_texture(t.id(), cover_uv(t.size_vec2(), rect.size())));
                p.circle_stroke(c, r, Stroke::new(1.0, alpha(Color32::BLACK, 0.3)));
            }
            None => {
                let col = hex_color(color);
                p.circle_filled(c, r, col);
                let ch = name.trim().chars().next().unwrap_or('?').to_uppercase().to_string();
                p.text(c, Align2::CENTER_CENTER, ch, semibold(r * 0.95), on(col));
            }
        }
    }

    // ------------------------------------------------------------------ drawing

    pub fn ui(&mut self, ui: &mut Ui, r: Rect) {
        let ctx = ui.ctx().clone();
        self.poll(&ctx);
        let p = pal();
        let pt = ui.painter().clone();
        // header: tabs + who you are
        let mut tabs = vec![(View::Feed, "Feed")];
        if self.me.is_some() {
            tabs.push((View::Following, "Following"));
            tabs.push((View::Profile, "Profile"));
        }
        tabs.push((View::Account, if self.me.is_some() { "Account" } else { "Sign in" }));
        if self.me.as_ref().is_some_and(|m| m.admin) {
            tabs.push((View::Admin, "Admin"));
        }
        let hb = Rect::from_min_size(r.min, vec2(r.width(), 40.0));
        // finish a closing animation when its 160ms completes
        if let Some((t0, target)) = self.profile_closing {
            if t0.elapsed().as_secs_f32() >= 0.16 {
                self.profile_closing = None;
                self.view = target;
                self.form_err = None;
                self.form_ok = None;
                if matches!(target, View::Feed | View::Following) {
                    self.load_feed(false);
                }
                if target == View::Admin {
                    self.admin_search();
                }
            }
        }
        let mut wanted = self.profile_closing.map(|(_, t)| t).unwrap_or(self.view);
        let before = wanted;
        ui.scope_builder(egui::UiBuilder::new().max_rect(hb), |ui| {
            ui.horizontal(|ui| {
                segmented(ui, &mut wanted, &tabs, 104.0);
            });
        });
        if wanted != before {
            self.form_err = None;
            self.form_ok = None;
            let mut next = wanted;
            if matches!(next, View::Following | View::Profile) && self.me.is_none() {
                next = View::Account;
            }
            if self.view == View::Profile && next != View::Profile {
                self.close_profile(next);
            } else if next == View::Profile {
                self.open_profile(None);
            } else {
                self.profile_closing = None;
                self.view = next;
                if matches!(self.view, View::Feed | View::Following) {
                    self.load_feed(false);
                }
                if self.view == View::Admin {
                    self.admin_search();
                }
            }
        }
        if let Some(m) = self.me.clone() {
            let name = m.display_name.clone();
            let g = pt.layout_no_wrap(name.clone(), semibold(14.0), p.text);
            let x = r.right() - g.size().x;
            pt.galley(pos2(x, hb.center().y - g.size().y / 2.0 - 7.0), g, p.text);
            let sub = match &m.quota {
                Some(q) => format!("@{} · {} of {} free clips", m.username, q.used, q.limit),
                None => format!("@{}", m.username),
            };
            let sw = pt.layout_no_wrap(sub.clone(), body(12.0), p.muted).size().x;
            pt.text(pos2(r.right(), hb.center().y + 9.0), Align2::RIGHT_CENTER, sub, body(12.0), p.muted);
            // left of the wider of the two lines
            let ax = r.right() - pt.layout_no_wrap(m.display_name.clone(), semibold(14.0), p.text).size().x.max(sw) - 28.0;
            self.avatar(&pt, pos2(ax, hb.center().y), 17.0, &m.display_name, &m.avatar_color, m.avatar_url.as_deref());
        }
        let body_r = Rect::from_min_max(pos2(r.left(), hb.bottom() + 16.0), r.max);
        match self.view {
            View::Feed | View::Following => self.feed_ui(ui, body_r),
            View::Profile => self.profile_ui(ui, body_r),
            View::Account => self.account_ui(ui, body_r),
            View::Admin => self.admin_ui(ui, body_r),
        }
        self.code_modal(&ctx);
    }

    /// The one-time recovery code, with a copy button.
    fn code_modal(&mut self, ctx: &egui::Context) {
        let Some(code) = self.show_code.clone() else { return };
        let p = pal();
        let mut close = false;
        egui::Modal::new(egui::Id::new("recovery-code")).show(ctx, |ui| {
            ui.set_width(440.0);
            ui.label(egui::RichText::new("Save your recovery code").font(semibold(19.0)).color(p.text));
            ui.label(egui::RichText::new("If you ever forget your password, this code is the only way back in. Keep it somewhere safe; it won't be shown again.").font(body(13.5)).color(p.muted));
            ui.add_space(12.0);
            let (cr, _) = ui.allocate_exact_size(vec2(440.0, 58.0), Sense::hover());
            ui.painter().rect_filled(cr, CornerRadius::same(12), alpha(p.accent, 0.08));
            ui.painter().rect_stroke(cr, CornerRadius::same(12), Stroke::new(1.0, alpha(p.accent, 0.6)), StrokeKind::Inside);
            ui.painter().text(cr.center(), Align2::CENTER_CENTER, &code, mono_bold(22.0), p.text);
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                if button(ui, "Copy").clicked() {
                    ui.ctx().copy_text(code.clone());
                    core().toast(ToastKind::Clip, "Copied", "Recovery code copied", None);
                }
                ui.add_space(200.0);
                if primary(ui, "I saved it", 130.0).clicked() {
                    close = true;
                }
            });
        });
        if close {
            self.show_code = None;
        }
    }

    // ------------------------------------------------------------------ game art & achievements

    /// Game icon URL (Ferrocap badges or Steam cover fallback) for Playing pills and rows.
    fn game_icon_url(game: &str) -> Option<String> {
        const BADGES: &str = "https://raw.githubusercontent.com/maykha3v/ferrocap-releases/main/assets/badges/";
        let g = game.trim().to_lowercase();
        let badge = match g.as_str() {
            "roblox" => Some("robloxplayerbeta.png"),
            "minecraft" => Some("minecraft.windows.png"),
            "rocket league" => Some("rocketleague.png"),
            "gta v" | "grand theft auto v" => Some("gta5.png"),
            "overwatch 2" | "overwatch" => Some("overwatch.png"),
            "league of legends" => Some("league_of_legends.png"),
            "dota 2" => Some("dota2.png"),
            "destiny 2" => Some("destiny2.png"),
            "deadlock" => Some("deadlock.png"),
            "brawlhalla" => Some("brawlhalla.png"),
            "left 4 dead 2" => Some("left4dead2.png"),
            "osu!" => Some("osu!.png"),
            "terraria" => Some("terraria.png"),
            "the finals" => Some("thefinals.png"),
            "pubg" => Some("tslgame.png"),
            "splitgate" => Some("gtx.png"),
            _ => None,
        };
        if let Some(f) = badge {
            return Some(format!("{BADGES}{f}"));
        }
        Self::steam_appid(&g).map(|id| format!("https://cdn.cloudflare.steamstatic.com/steam/apps/{id}/library_600x900.jpg"))
    }

    /// Vertical 2:3 box-art cover URL for Recently Played cards.
    fn game_cover_url(game: &str) -> Option<String> {
        let g = game.trim().to_lowercase();
        if let Some(id) = Self::steam_appid(&g) {
            return Some(format!("https://cdn.cloudflare.steamstatic.com/steam/apps/{id}/library_600x900.jpg"));
        }
        Self::game_icon_url(game)
    }

    fn steam_appid(lower: &str) -> Option<u32> {
        Some(match lower {
            "counter-strike 2" | "cs2" | "cs:go" => 730,
            "dota 2" => 570,
            "apex legends" => 1172470,
            "rocket league" => 252950,
            "gta v" | "grand theft auto v" => 271590,
            "overwatch 2" | "overwatch" => 2357570,
            "marvel rivals" => 2767030,
            "deadlock" => 1422450,
            "destiny 2" => 1085660,
            "elden ring" => 1245620,
            "rust" => 252490,
            "terraria" => 105600,
            "the finals" => 2073850,
            "pubg" => 578080,
            "brawlhalla" => 291550,
            "left 4 dead 2" => 550,
            "rainbow six siege" => 359550,
            "cyberpunk 2077" => 1091500,
            "palworld" => 1623730,
            "helldivers 2" => 553850,
            "geometry dash" => 322170,
            "team fortress 2" => 440,
            "warframe" => 230410,
            "baldur's gate 3" => 1086940,
            "red dead redemption 2" => 1174180,
            "stardew valley" => 413150,
            "hollow knight" => 367520,
            "lethal company" => 1966720,
            "phasmophobia" => 739630,
            "sea of thieves" => 1172620,
            "vrchat" => 438100,
            "splitgate" => 677620,
            "call of duty" => 1938090,
            _ => return None,
        })
    }

    fn game_accent(game: &str) -> Color32 {
        match game.trim().to_lowercase().as_str() {
            "roblox" => Color32::from_rgb(0x4f, 0xc3, 0xf7),
            "minecraft" => Color32::from_rgb(0x52, 0xc4, 0x4b),
            "valorant" => Color32::from_rgb(0xff, 0x46, 0x55),
            "fortnite" => Color32::from_rgb(0x38, 0xbd, 0xf8),
            "counter-strike 2" | "cs2" => Color32::from_rgb(0xf5, 0x9e, 0x0b),
            "rocket league" => Color32::from_rgb(0x3b, 0x82, 0xf6),
            "league of legends" => Color32::from_rgb(0xd4, 0xaf, 0x37),
            "overwatch 2" => Color32::from_rgb(0xf9, 0x73, 0x16),
            "apex legends" => Color32::from_rgb(0xef, 0x44, 0x44),
            "marvel rivals" => Color32::from_rgb(0xfb, 0xbf, 0x24),
            "gta v" => Color32::from_rgb(0x22, 0xc5, 0x5e),
            "osu!" => Color32::from_rgb(0xf4, 0x72, 0xb6),
            _ => {
                let h = game.bytes().fold(0u32, |a, b| a.wrapping_mul(31).wrapping_add(b as u32)) % 360;
                egui::ecolor::Hsva::new(h as f32 / 360.0, 0.58, 0.90, 1.0).into()
            }
        }
    }

    fn draw_game_badge(&mut self, pt: &egui::Painter, rect: Rect, game: &str, round: u8) {
        let col = Self::game_accent(game);
        pt.rect_filled(rect, CornerRadius::same(round), mix(Color32::from_rgb(18, 18, 22), col, 0.22));
        if let Some(url) = Self::game_icon_url(game) {
            if let Some(t) = self.pic(&url) {
                pt.add(egui::epaint::RectShape::filled(rect, CornerRadius::same(round), Color32::WHITE).with_texture(t.id(), cover_uv(t.size_vec2(), rect.size())));
                return;
            }
        }
        pt.rect_filled(rect, CornerRadius::same(round), col);
        let ch = game.chars().next().unwrap_or('?').to_uppercase().to_string();
        pt.text(rect.center(), Align2::CENTER_CENTER, ch, display((rect.height() * 0.48).clamp(11.0, 20.0)), on(col));
    }

    /// Draw a gleaming Medal-inspired hexagonal achievement shield at `c`.
    fn draw_achievement(pt: &egui::Painter, c: Pos2, rad: f32, col: Color32, icon: Icon, unlocked: bool) {
        let pts: Vec<Pos2> = [
            pos2(c.x, c.y - rad),
            pos2(c.x + rad * 0.86, c.y - rad * 0.48),
            pos2(c.x + rad * 0.86, c.y + rad * 0.42),
            pos2(c.x, c.y + rad),
            pos2(c.x - rad * 0.86, c.y + rad * 0.42),
            pos2(c.x - rad * 0.86, c.y - rad * 0.48),
        ]
        .to_vec();
        if unlocked {
            pt.circle_filled(c, rad * 1.12, alpha(col, 0.14));
            let mut m = egui::Mesh::default();
            m.colored_vertex(c, mix(col, Color32::WHITE, 0.22));
            for (i, q) in pts.iter().enumerate() {
                let shade = if i <= 1 || i == 5 { mix(col, Color32::WHITE, 0.12) } else { mix(col, Color32::BLACK, 0.28) };
                m.colored_vertex(*q, shade);
            }
            for i in 0..6u32 {
                m.add_triangle(0, 1 + i, 1 + (i + 1) % 6);
            }
            pt.add(egui::Shape::mesh(m));
            pt.add(egui::Shape::closed_line(pts, Stroke::new(1.5, mix(col, Color32::WHITE, 0.45))));
            draw_icon(pt, icon, c, Color32::WHITE, (rad / 24.0).clamp(0.55, 0.9));
        } else {
            let p = pal();
            let mut m = egui::Mesh::default();
            m.colored_vertex(c, p.panel3);
            for q in &pts {
                m.colored_vertex(*q, p.panel2);
            }
            for i in 0..6u32 {
                m.add_triangle(0, 1 + i, 1 + (i + 1) % 6);
            }
            pt.add(egui::Shape::mesh(m));
            pt.add(egui::Shape::closed_line(pts, Stroke::new(1.0, p.line2)));
            draw_icon(pt, icon, c, p.dim, (rad / 24.0).clamp(0.55, 0.9));
        }
    }

    // ------------------------------------------------------------------ profile (Medal-style)

    fn profile_ui(&mut self, ui: &mut Ui, r: Rect) {
        let p = pal();
        // open / close animation curve
        let (anim_a, anim_dy) = if let Some((t0, _)) = self.profile_closing {
            let k = (1.0 - t0.elapsed().as_secs_f32() / 0.16).clamp(0.0, 1.0);
            ui.ctx().request_repaint();
            (k * k, (1.0 - k) * 14.0)
        } else {
            let k = (self.profile_opened.elapsed().as_secs_f32() / 0.22).min(1.0);
            if k < 1.0 {
                ui.ctx().request_repaint();
            }
            let e = 1.0 - (1.0 - k).powi(3);
            (e, (1.0 - e) * 14.0)
        };
        let r = r.translate(vec2(0.0, anim_dy));
        let Some(pr) = self.profile.clone() else {
            ui.painter().text(r.center_top() + vec2(0.0, 60.0), Align2::CENTER_CENTER, "Loading profile…", body(14.0), p.muted);
            return;
        };
        let mut open: Option<Clip> = None;
        let mut goto_game: Option<String> = None;
        let mut action: Option<&'static str> = None;
        let mut close_back = false;
        if ui.input(|i| i.key_pressed(egui::Key::Escape)) && !pr.is_me {
            close_back = true;
        }
        ui.scope_builder(egui::UiBuilder::new().max_rect(r), |ui| {
            if anim_a < 0.999 {
                ui.set_opacity(anim_a);
            }
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                let w = r.width() - 14.0;
                let banner_h = 190.0;
                // the bio sits in the name column (up to two lines), under the follower counts
                let nx_off = 172.0;
                let bio_galley = (!pr.bio.trim().is_empty()).then(|| {
                    let mut job = egui::text::LayoutJob::simple(pr.bio.trim().to_string(), body(13.5), p.muted, (w - nx_off - 28.0).max(120.0));
                    job.wrap.max_rows = 2;
                    job.wrap.break_anywhere = false;
                    job.wrap.overflow_character = Some('…');
                    ui.painter().layout_job(job)
                });
                let info_h = 112.0 + bio_galley.as_ref().map(|g| g.size().y + 8.0).unwrap_or(0.0);
                let top_h = banner_h + info_h;
                let top = Rect::from_min_size(ui.cursor().min, vec2(w, top_h));
                let pt = ui.painter().clone();
                let t_now = ui.input(|i| i.time) as f32;

                // profile header card + banner
                pt.rect_filled(top, CornerRadius::same(18), p.panel);
                pt.rect_stroke(top, CornerRadius::same(18), Stroke::new(1.0, p.line), StrokeKind::Inside);
                let banner = Rect::from_min_size(top.min, vec2(w, banner_h));
                let banner_cr = CornerRadius { nw: 18, ne: 18, sw: 0, se: 0 };
                match pr.banner_url.as_deref().and_then(|u| self.pic(u)) {
                    Some(t) => {
                        let ts = t.size_vec2();
                        let k = (banner.width() / ts.x).max(banner.height() / ts.y);
                        let (uw, uh) = ((banner.width() / k) / ts.x, (banner.height() / k) / ts.y);
                        let uv = Rect::from_center_size(pos2(0.5, 0.5), vec2(uw, uh));
                        pt.add(egui::epaint::RectShape::filled(banner, banner_cr, Color32::WHITE).with_texture(t.id(), uv));
                        // the banner melts into the card instead of ending on a hard edge (and the floating
                        // Playing pill still reads crisply over bright banners)
                        let mut m = egui::Mesh::default();
                        let sy = banner.bottom() - 96.0;
                        let mid = banner.bottom() - 40.0;
                        m.colored_vertex(pos2(banner.left(), sy), Color32::TRANSPARENT);
                        m.colored_vertex(pos2(banner.right(), sy), Color32::TRANSPARENT);
                        m.colored_vertex(pos2(banner.right(), mid), alpha(p.panel, 0.45));
                        m.colored_vertex(pos2(banner.left(), mid), alpha(p.panel, 0.45));
                        m.colored_vertex(banner.right_bottom(), p.panel);
                        m.colored_vertex(banner.left_bottom(), p.panel);
                        m.add_triangle(0, 1, 2);
                        m.add_triangle(0, 2, 3);
                        m.add_triangle(3, 2, 4);
                        m.add_triangle(3, 4, 5);
                        pt.add(egui::Shape::mesh(m));
                    }
                    None => {
                        let c = hex_color(&pr.avatar_color);
                        let mut m = egui::Mesh::default();
                        let (a, b) = (mix(p.panel2, c, 0.12), mix(p.panel2, c, 0.45));
                        m.colored_vertex(banner.left_top(), a);
                        m.colored_vertex(banner.right_top(), mix(a, b, 0.45));
                        m.colored_vertex(banner.right_bottom(), b);
                        m.colored_vertex(banner.left_bottom(), mix(a, b, 0.35));
                        m.add_triangle(0, 1, 2);
                        m.add_triangle(0, 2, 3);
                        pt.with_clip_rect(banner).add(egui::Shape::mesh(m));
                        if pr.is_me {
                            let ur = Rect::from_center_size(banner.center() - vec2(0.0, 8.0), vec2(320.0, 72.0));
                            let resp = ui.interact(ur, ui.scope_id().with("banner-up"), Sense::click());
                            pt.rect_filled(ur, CornerRadius::same(12), alpha(Color32::BLACK, if resp.hovered() { 0.34 } else { 0.20 }));
                            crate::theme::dashed(&pt, ur.left_top(), ur.right_top(), 5.0, 4.0, Stroke::new(1.2, alpha(Color32::WHITE, 0.4)));
                            crate::theme::dashed(&pt, ur.left_bottom(), ur.right_bottom(), 5.0, 4.0, Stroke::new(1.2, alpha(Color32::WHITE, 0.4)));
                            crate::theme::dashed(&pt, ur.left_top(), ur.left_bottom(), 5.0, 4.0, Stroke::new(1.2, alpha(Color32::WHITE, 0.4)));
                            crate::theme::dashed(&pt, ur.right_top(), ur.right_bottom(), 5.0, 4.0, Stroke::new(1.2, alpha(Color32::WHITE, 0.4)));
                            pt.text(ur.center(), Align2::CENTER_CENTER, "Upload a profile banner", semibold(14.0), alpha(Color32::WHITE, 0.9));
                            if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                                action = Some("banner");
                            }
                        }
                    }
                }
                // top-left back button when viewing another player
                if !pr.is_me {
                    let bkr = Rect::from_min_size(banner.min + vec2(14.0, 14.0), vec2(84.0, 32.0));
                    let resp = ui.interact(bkr, ui.scope_id().with("pf-back"), Sense::click());
                    pt.rect_filled(bkr, CornerRadius::same(16), alpha(Color32::BLACK, if resp.hovered() { 0.78 } else { 0.56 }));
                    pt.rect_stroke(bkr, CornerRadius::same(16), Stroke::new(1.0, alpha(Color32::WHITE, 0.16)), StrokeKind::Inside);
                    pt.text(bkr.center(), Align2::CENTER_CENTER, "←  Back", semibold(13.0), Color32::WHITE);
                    if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                        close_back = true;
                    }
                }
                if pr.is_me && pr.banner_url.is_some() {
                    let br = Rect::from_min_size(pos2(banner.right() - 144.0, banner.top() + 14.0), vec2(130.0, 32.0));
                    let resp = ui.interact(br, ui.scope_id().with("banner-edit"), Sense::click());
                    pt.rect_filled(br, CornerRadius::same(16), alpha(Color32::BLACK, if resp.hovered() { 0.78 } else { 0.56 }));
                    pt.rect_stroke(br, CornerRadius::same(16), Stroke::new(1.0, alpha(Color32::WHITE, 0.16)), StrokeKind::Inside);
                    pt.text(br.center(), Align2::CENTER_CENTER, "Change banner", semibold(12.5), Color32::WHITE);
                    if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                        action = Some("banner");
                    }
                }

                // avatar overlapping banner (Medal-style)
                let ac = pos2(top.left() + 86.0, banner.bottom() + 4.0);
                let live_playing = pr.playing.is_some();
                if live_playing {
                    let pulse = (t_now * 2.2).sin() * 0.5 + 0.5;
                    pt.circle_filled(ac, 67.0 + pulse * 2.5, alpha(Color32::from_rgb(67, 214, 120), 0.22 * (1.0 - pulse)));
                }
                pt.circle_filled(ac, 66.0, p.panel);
                if live_playing {
                    pt.circle_stroke(ac, 63.0, Stroke::new(2.2, alpha(Color32::from_rgb(67, 214, 120), 0.85)));
                }
                self.avatar(&pt, ac, 59.0, &pr.display_name, &pr.avatar_color, pr.avatar_url.as_deref());
                if pr.is_me {
                    let pc = ac + vec2(42.0, 42.0);
                    let resp = ui.interact(Rect::from_center_size(pc, vec2(30.0, 30.0)), ui.scope_id().with("av-plus"), Sense::click());
                    pt.circle_filled(pc, 15.0, p.panel);
                    pt.circle_filled(pc, 12.0, if resp.hovered() { p.accent } else { p.text });
                    let ink = on(if resp.hovered() { p.accent } else { p.text });
                    pt.line_segment([pc - vec2(4.5, 0.0), pc + vec2(4.5, 0.0)], Stroke::new(2.2, ink));
                    pt.line_segment([pc - vec2(0.0, 4.5), pc + vec2(0.0, 4.5)], Stroke::new(2.2, ink));
                    if resp.on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text("Change picture").clicked() {
                        action = Some("avatar");
                    }
                }

                let nx = top.left() + nx_off;

                // Refined frosted glass "Playing" status pill (harmonious colors, clean circular game icon)
                let status = match (&pr.playing, &pr.last_played) {
                    (Some(g), _) => Some((true, g.game.clone(), play_dur(secs_since(&g.since)))),
                    (None, Some(l)) => Some((false, l.game.clone(), ago(&l.at))),
                    _ => None,
                };
                if let Some((live, game_nm, when)) = status {
                    let verb = if live { "Playing " } else { "Last played " };
                    let g_verb = pt.layout_no_wrap(verb.to_string(), body(12.5), alpha(Color32::WHITE, 0.64));
                    let g_game = pt.layout_no_wrap(truncate(ui, &game_nm, &semibold(13.0), w * 0.34), semibold(13.0), Color32::WHITE);
                    let g_when = pt.layout_no_wrap(when.clone(), body(12.5), alpha(Color32::WHITE, 0.64));
                    let dot_w = if live { 14.0 } else { 0.0 };
                    let pw = 8.0 + 24.0 + 10.0 + dot_w + g_verb.size().x + g_game.size().x + 14.0 + g_when.size().x + 14.0;
                    let sr = Rect::from_min_size(pos2(nx - 2.0, banner.bottom() - 46.0), vec2(pw, 36.0));
                    pt.rect_filled(sr, CornerRadius::same(18), alpha(Color32::from_rgb(13, 13, 17), 0.86));
                    pt.rect_stroke(sr, CornerRadius::same(18), Stroke::new(1.0, alpha(Color32::WHITE, 0.14)), StrokeKind::Inside);
                    let ir = Rect::from_min_size(pos2(sr.left() + 6.0, sr.center().y - 12.0), vec2(24.0, 24.0));
                    self.draw_game_badge(&pt, ir, &game_nm, 12);
                    let mut cx = ir.right() + 10.0;
                    if live {
                        let dc = pos2(cx + 3.0, sr.center().y);
                        pt.circle_filled(dc, 5.0, alpha(p.good, 0.22));
                        pt.circle_filled(dc, 3.0, p.good);
                        cx += 14.0;
                    }
                    pt.galley(pos2(cx, sr.center().y - g_verb.size().y / 2.0), g_verb.clone(), alpha(Color32::WHITE, 0.64));
                    cx += g_verb.size().x;
                    pt.galley(pos2(cx, sr.center().y - g_game.size().y / 2.0), g_game.clone(), Color32::WHITE);
                    cx += g_game.size().x + 6.0;
                    pt.text(pos2(cx, sr.center().y), Align2::LEFT_CENTER, "·", body(12.5), alpha(Color32::WHITE, 0.34));
                    cx += 10.0;
                    pt.galley(pos2(cx, sr.center().y - g_when.size().y / 2.0), g_when, alpha(Color32::WHITE, 0.64));
                }

                // name + Staff pill on one line, @handle, follower counts, bio: one left-aligned column
                let name_y = banner.bottom() + 30.0;
                // leave room for the buttons on the right (and the Staff pill)
                let name_max = (w - nx_off - 230.0 - if pr.admin { 86.0 } else { 0.0 }).max(120.0);
                let ng = pt.layout_no_wrap(truncate(ui, &pr.display_name, &display(28.0), name_max), display(28.0), p.text);
                let name_w = ng.size().x;
                pt.galley(pos2(nx, name_y - ng.size().y / 2.0), ng, p.text);
                let u_txt = format!("@{}", pr.username);
                let ug = pt.layout_no_wrap(u_txt, body(13.5), p.muted);
                pt.galley(pos2(nx + 1.0, banner.bottom() + 58.0 - ug.size().y / 2.0), ug, p.muted);
                if pr.admin {
                    let sg = pt.layout_no_wrap("Staff".to_string(), semibold(11.0), mix(p.accent, Color32::WHITE, 0.65));
                    let bw = 22.0 + sg.size().x + 10.0;
                    let ar = Rect::from_min_size(pos2(nx + name_w + 12.0, name_y - 10.5), vec2(bw, 21.0));
                    let aresp = ui.interact(ar, ui.scope_id().with("pf-staff-badge"), Sense::hover());
                    let rim = alpha(mix(p.accent, Color32::WHITE, 0.35), 0.34);
                    pt.rect_filled(ar, CornerRadius::same(10), mix(p.panel2, p.accent, 0.14));
                    pt.rect_stroke(ar, CornerRadius::same(10), Stroke::new(1.0, rim), StrokeKind::Inside);
                    // Crisp mini verified shield icon on the left
                    let sc = pos2(ar.left() + 11.5, ar.center().y);
                    let shield = vec![
                        sc + vec2(0.0, -5.2),
                        sc + vec2(4.4, -3.4),
                        sc + vec2(3.8, 1.4),
                        sc + vec2(0.0, 5.2),
                        sc + vec2(-3.8, 1.4),
                        sc + vec2(-4.4, -3.4),
                    ];
                    pt.add(egui::Shape::convex_polygon(shield, p.accent, Stroke::NONE));
                    let chk_col = on(p.accent);
                    pt.line_segment([sc + vec2(-1.9, 0.2), sc + vec2(-0.4, 1.7)], Stroke::new(1.3, chk_col));
                    pt.line_segment([sc + vec2(-0.4, 1.7), sc + vec2(2.1, -1.6)], Stroke::new(1.3, chk_col));
                    pt.galley(pos2(ar.left() + 21.0, ar.center().y - sg.size().y * 0.5), sg, Color32::WHITE);
                    aresp.on_hover_text("Official Ferrocap Staff");
                }
                // "12 followers · 3 following": numbers bright, words muted, real spacing (not padding spaces)
                let fy = banner.bottom() + 86.0;
                let mut fx = nx + 1.0;
                let counts = [(pr.followers, if pr.followers == 1 { "follower" } else { "followers" }), (pr.following, "following")];
                for (i, (n, word)) in counts.iter().enumerate() {
                    if i > 0 {
                        pt.circle_filled(pos2(fx + 9.0, fy), 1.6, p.dim);
                        fx += 18.0;
                    }
                    let gn = pt.layout_no_wrap(n.to_string(), semibold(14.0), p.text);
                    let gnw = gn.size().x;
                    pt.galley(pos2(fx, fy - gn.size().y / 2.0), gn, p.text);
                    fx += gnw + 5.0;
                    let gw_ = pt.layout_no_wrap(word.to_string(), body(13.5), p.muted);
                    let gww = gw_.size().x;
                    pt.galley(pos2(fx, fy - gw_.size().y / 2.0), gw_, p.muted);
                    fx += gww;
                }
                if let Some(g) = bio_galley {
                    pt.galley(pos2(nx + 1.0, banner.bottom() + 104.0), g, p.muted);
                }

                // right action buttons: Share link + Edit profile / Follow
                // centered on the name line
                let main_br = Rect::from_min_size(pos2(top.right() - 144.0, name_y - 18.0), vec2(124.0, 36.0));
                let share_br = Rect::from_min_size(pos2(main_br.left() - 44.0, name_y - 18.0), vec2(36.0, 36.0));
                let sresp = ui.interact(share_br, ui.scope_id().with("pf-share"), Sense::click());
                pt.rect_filled(share_br, CornerRadius::same(10), if sresp.hovered() { p.panel3 } else { p.panel2 });
                pt.rect_stroke(share_br, CornerRadius::same(10), Stroke::new(1.0, p.line2), StrokeKind::Inside);
                draw_icon(&pt, Icon::Copy, share_br.center(), if sresp.hovered() { p.text } else { p.muted }, 0.65);
                if sresp.on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text("Copy profile link").clicked() {
                    let link = format!("https://www.ferrocap.xyz/clips#u/{}", pr.username);
                    ui.ctx().copy_text(link.clone());
                    core().toast(ToastKind::Clip, "Profile link copied", link, None);
                }
                let (label, strong) = if pr.is_me { ("Edit profile", true) } else if pr.is_following { ("Following", false) } else { ("Follow", true) };
                let resp = ui.interact(main_br, ui.scope_id().with("pf-main"), Sense::click());
                let fill = if strong { mix(p.text, p.accent, if resp.hovered() { 0.25 } else { 0.0 }) } else if resp.hovered() { p.panel3 } else { p.panel2 };
                pt.rect_filled(main_br, CornerRadius::same(10), fill);
                if !strong {
                    pt.rect_stroke(main_br, CornerRadius::same(10), Stroke::new(1.0, p.line2), StrokeKind::Inside);
                }
                pt.text(main_br.center(), Align2::CENTER_CENTER, label, semibold(13.5), if strong { on(fill) } else { p.text });
                if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                    action = Some(if pr.is_me { "edit" } else { "follow" });
                }

                // Medal-style clean underline tabs with sliding indicator
                let gap_y = top.bottom() + 10.0 - ui.cursor().min.y;
                ui.add_space(gap_y.max(0.0));
                let (tab_bar, _) = ui.allocate_exact_size(vec2(w, 42.0), Sense::hover());
                let tpt = ui.painter().clone();
                tpt.line_segment([tab_bar.left_bottom(), tab_bar.right_bottom()], Stroke::new(1.0, p.line));
                let tab_items = [(0u8, "Home"), (1u8, "Clips"), (2u8, "Stats")];
                let tab_w = 88.0;
                let slide = ui.ctx().animate_value_with_time(ui.scope_id().with("pf-tab-slide"), self.ptab as f32, 0.18);
                let ind_x = tab_bar.left() + 8.0 + slide * tab_w;
                tpt.rect_filled(Rect::from_min_size(pos2(ind_x + 12.0, tab_bar.bottom() - 2.5), vec2(tab_w - 24.0, 2.5)), CornerRadius::same(2), p.accent);
                for (i, (id, lbl)) in tab_items.iter().enumerate() {
                    let tr = Rect::from_min_size(pos2(tab_bar.left() + 8.0 + i as f32 * tab_w, tab_bar.top()), vec2(tab_w, 40.0));
                    let tresp = ui.interact(tr, ui.scope_id().with(("pftab", id)), Sense::click());
                    let active = self.ptab == *id;
                    tpt.text(tr.center(), Align2::CENTER_CENTER, *lbl, if active { semibold(14.5) } else { body(14.5) }, if active || tresp.hovered() { p.text } else { p.muted });
                    if tresp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() && !active {
                        self.ptab = *id;
                        self.ptab_changed = Instant::now();
                    }
                }
                ui.add_space(16.0);

                // smooth tab content fade
                let tf = (self.ptab_changed.elapsed().as_secs_f32() / 0.16).min(1.0);
                if tf < 1.0 {
                    ui.ctx().request_repaint();
                }

                let tile = |ui: &mut Ui, icon: Icon, v: String, k: &str, tw: f32, th: f32| {
                    let (tr, _) = ui.allocate_exact_size(vec2(tw, th), Sense::hover());
                    let pt = ui.painter();
                    pt.rect_filled(tr, CornerRadius::same(14), p.panel);
                    pt.rect_stroke(tr, CornerRadius::same(14), Stroke::new(1.0, p.line), StrokeKind::Inside);
                    let g = pt.layout_no_wrap(v, display(26.0), p.text);
                    let total = 30.0 + g.size().x;
                    let x0 = tr.center().x - total / 2.0;
                    draw_icon(pt, icon, pos2(x0 + 11.0, tr.center().y - 12.0), p.muted, 0.72);
                    pt.galley(pos2(x0 + 30.0, tr.center().y - 12.0 - g.size().y / 2.0), g, p.text);
                    pt.text(pos2(tr.center().x, tr.center().y + 20.0), Align2::CENTER_CENTER, k, body(13.0), p.muted);
                };
                let dur = |s: f64| {
                    let s = s.round() as u64;
                    if s >= 3600 { format!("{}h {}m", s / 3600, s / 60 % 60) } else if s >= 60 { format!("{}m {}s", s / 60, s % 60) } else { format!("{s}s") }
                };
                let playtime_short = |s: f64| {
                    let s = s.round() as u64;
                    if s >= 3600 { format!("{}h", s / 3600) } else if s >= 60 { format!("{}m", s / 60) } else { format!("{s}s") }
                };

                // compute earnable achievements from real profile stats
                let achievements: Vec<(&str, &str, Color32, Icon, bool)> = vec![
                    ("First Spark", "Posted your first clip", Color32::from_rgb(0xff, 0x7a, 0x2e), Icon::Clip, pr.clips >= 1),
                    ("Highlight Reel", "Posted 10+ clips", Color32::from_rgb(0xef, 0x3b, 0x4a), Icon::Stream, pr.clips >= 10),
                    ("Crowd Pleaser", "Earned 10+ likes", Color32::from_rgb(0xf4, 0x3f, 0x5e), Icon::Heart, pr.likes >= 10),
                    ("Spotlight", "Reached 100+ views", Color32::from_rgb(0x38, 0xbd, 0xf8), Icon::Eye, pr.views >= 100),
                    ("Locked In", "Tracked 1h+ playtime", Color32::from_rgb(0x22, 0xc5, 0x5e), Icon::Gamepad, pr.playtime_total >= 3600.0),
                    ("Veteran", "Tracked 25h+ playtime", Color32::from_rgb(0xfb, 0xbf, 0x24), Icon::Trophy, pr.playtime_total >= 90_000.0),
                    ("Variety", "Played 3+ games", Color32::from_rgb(0xa8, 0x55, 0xf7), Icon::Library, pr.playtime.len().max(pr.games.len()) >= 3),
                    ("Ferrocap Staff", "Official Ferrocap admin", Color32::from_rgb(0x81, 0x8c, 0xf8), Icon::Check, pr.admin),
                ];

                match self.ptab {
                    0 => {
                        // Medal-style 3-column Bento Grid (always rendered, even with 0 clips!)
                        let gap = 14.0;
                        let card_h = 264.0;
                        let big_w = (w * 0.42).max(300.0);
                        let side_w = ((w - big_w - gap * 2.0) * 0.42).clamp(190.0, 270.0);
                        let mid_w = (w - big_w - side_w - gap * 2.0).max(240.0);
                        let tile_w = (mid_w - gap) / 2.0;

                        ui.horizontal_top(|ui| {
                            ui.spacing_mut().item_spacing = vec2(gap, gap);

                            // 1) Left: Most Recent Clip showcase
                            let (bigr, resp) = ui.allocate_exact_size(vec2(big_w, card_h), Sense::click());
                            let pt = ui.painter().clone();
                            pt.rect_filled(bigr, CornerRadius::same(16), p.panel);
                            pt.rect_stroke(bigr, CornerRadius::same(16), Stroke::new(1.0, p.line), StrokeKind::Inside);
                            if let Some(c) = &pr.recent {
                                pt.rect_filled(bigr, CornerRadius::same(16), Color32::BLACK);
                                if let Some(t) = c.thumb_url.as_deref().and_then(|u| self.pic(u)) {
                                    let ts = t.size_vec2();
                                    let k = (bigr.width() / ts.x).max(bigr.height() / ts.y);
                                    let uv = Rect::from_center_size(pos2(0.5, 0.5), vec2((bigr.width() / k) / ts.x, (bigr.height() / k) / ts.y));
                                    pt.add(egui::epaint::RectShape::filled(bigr, CornerRadius::same(16), Color32::WHITE).with_texture(t.id(), uv));
                                }
                                // clean rounded-bottom footer scrim (no square mesh corners)
                                let lr = Rect::from_min_max(pos2(bigr.left(), bigr.bottom() - 62.0), bigr.max);
                                pt.rect_filled(lr, CornerRadius { nw: 0, ne: 0, sw: 16, se: 16 }, alpha(Color32::from_rgb(8, 8, 10), 0.78));
                                chip_top_left(&pt.with_clip_rect(bigr), bigr.left_top() + vec2(12.0, 12.0), &c.game, Color32::WHITE, alpha(Color32::BLACK, 0.72));
                                if resp.hovered() {
                                    let cc = bigr.center();
                                    pt.circle_filled(cc, 26.0, alpha(Color32::BLACK, 0.62));
                                    pt.add(egui::Shape::convex_polygon(vec![cc + vec2(-6.0, -9.0), cc + vec2(11.0, 0.0), cc + vec2(-6.0, 9.0)], Color32::WHITE, Stroke::NONE));
                                }
                                let title = if c.title.is_empty() { "Untitled clip".to_string() } else { c.title.clone() };
                                pt.text(pos2(bigr.left() + 18.0, bigr.bottom() - 38.0), Align2::LEFT_CENTER, truncate(ui, &title, &semibold(16.0), big_w - 36.0), semibold(16.0), Color32::WHITE);
                                pt.text(pos2(bigr.left() + 18.0, bigr.bottom() - 17.0), Align2::LEFT_CENTER, "Most Recent", body(12.5), alpha(Color32::WHITE, 0.72));
                                if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                                    open = Some(c.clone());
                                }
                            } else {
                                draw_icon(&pt, Icon::Clip, bigr.center() - vec2(0.0, 18.0), p.dim, 1.3);
                                pt.text(bigr.center() + vec2(0.0, 14.0), Align2::CENTER_CENTER, if pr.is_me { "No clips posted yet" } else { "No clips yet" }, semibold(15.0), p.text);
                                pt.text(bigr.center() + vec2(0.0, 36.0), Align2::CENTER_CENTER, if pr.is_me { "Open a clip in Library → Post to Social" } else { "Check back soon" }, body(12.5), p.muted);
                            }

                            // 2) Middle: Achievements card (top) + Total Playtime & Total Clips tiles (bottom)
                            ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing = vec2(gap, gap);
                                let ach_h = card_h - 118.0 - gap;
                                let (ar, _) = ui.allocate_exact_size(vec2(mid_w, ach_h), Sense::hover());
                                let apt = ui.painter().clone();
                                apt.rect_filled(ar, CornerRadius::same(14), p.panel);
                                apt.rect_stroke(ar, CornerRadius::same(14), Stroke::new(1.0, p.line), StrokeKind::Inside);
                                let unlocked_n = achievements.iter().filter(|a| a.4).count();
                                apt.text(ar.left_top() + vec2(16.0, 22.0), Align2::LEFT_CENTER, "Achievements", semibold(15.0), p.text);
                                apt.text(pos2(ar.right() - 16.0, ar.top() + 22.0), Align2::RIGHT_CENTER, format!("{unlocked_n}/{}", achievements.len()), body(12.5), p.muted);
                                // unlocked badges first, then locked slots up to what fits nicely
                                let mut ordered = achievements.clone();
                                ordered.sort_by_key(|a| !a.4);
                                let rad = 21.0;
                                let spacing = 52.0;
                                let max_badges = (((mid_w - 32.0) / spacing).floor() as usize).clamp(3, 6);
                                for (i, (title, desc, col, icon, unlocked)) in ordered.iter().take(max_badges).enumerate() {
                                    let bc = pos2(ar.left() + 36.0 + i as f32 * spacing, ar.bottom() - 44.0);
                                    let br = Rect::from_center_size(bc, vec2(44.0, 44.0));
                                    let bresp = ui.interact(br, ui.scope_id().with(("ach", i)), Sense::hover());
                                    Self::draw_achievement(&apt, bc, rad, *col, *icon, *unlocked);
                                    bresp.on_hover_text(format!("{title} — {desc}{}", if *unlocked { "" } else { " (locked)" }));
                                }

                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing = vec2(gap, gap);
                                    tile(ui, Icon::Gamepad, playtime_short(pr.playtime_total), "total playtime", tile_w, 118.0);
                                    tile(ui, Icon::Clip, pr.clips.to_string(), "total clips", tile_w, 118.0);
                                });
                            });

                            // 3) Right: Recently Played with vertical Game Cover Art (Medal-style!)
                            let (gr, _) = ui.allocate_exact_size(vec2(side_w, card_h), Sense::hover());
                            let gpt = ui.painter().clone();
                            gpt.rect_filled(gr, CornerRadius::same(14), p.panel);
                            gpt.rect_stroke(gr, CornerRadius::same(14), Stroke::new(1.0, p.line), StrokeKind::Inside);
                            gpt.text(gr.left_top() + vec2(16.0, 22.0), Align2::LEFT_CENTER, "Recently Played", semibold(15.0), p.text);

                            // prefer real playtime list sorted by most recently played, falling back to clipped games
                            let mut recent_games: Vec<(String, String)> = {
                                let mut pt_sorted = pr.playtime.clone();
                                pt_sorted.sort_by(|a, b| b.last.cmp(&a.last));
                                pt_sorted.into_iter().map(|g| (g.game, play_dur(g.seconds as i64))).collect()
                            };
                            if recent_games.is_empty() {
                                recent_games = pr.games.iter().map(|g| (g.game.clone(), format!("{} clip{}", g.clips, if g.clips == 1 { "" } else { "s" }))).collect();
                            }
                            if recent_games.is_empty() {
                                draw_icon(&gpt, Icon::Gamepad, gr.center() - vec2(0.0, 8.0), p.dim, 1.2);
                                gpt.text(gr.center() + vec2(0.0, 22.0), Align2::CENTER_CENTER, "No games tracked yet", body(12.5), p.muted);
                            } else {
                                let show_n = if side_w >= 245.0 && recent_games.len() >= 2 { 2 } else { 1 };
                                let inner_w = side_w - 32.0;
                                let cover_gap = 12.0;
                                let cover_top = gr.top() + 44.0;
                                // Generous 42px footer below the cover card so title never touches the bottom border
                                let max_ch = (gr.bottom() - cover_top - 42.0).max(112.0);
                                let cw = if show_n == 1 { (inner_w * 0.66).clamp(112.0, 138.0) } else { (inner_w - cover_gap) / 2.0 };
                                let ch = (cw * 1.28).min(max_ch);
                                let total_w = cw * show_n as f32 + cover_gap * (show_n - 1) as f32;
                                let start_x = gr.center().x - total_w * 0.5;
                                for (i, (gname, gsub)) in recent_games.iter().take(show_n).enumerate() {
                                    let cx0 = start_x + i as f32 * (cw + cover_gap);
                                    let cover_r = Rect::from_min_size(pos2(cx0, cover_top), vec2(cw, ch));
                                    let hit_r = Rect::from_min_size(cover_r.min, vec2(cw, ch + 34.0));
                                    let resp = ui.interact(hit_r, ui.scope_id().with(("rp-game", i)), Sense::click());
                                    let hv = ui.ctx().animate_bool_with_time(resp.id, resp.hovered(), 0.14);
                                    let cr = cover_r.translate(vec2(0.0, -hv * 3.0));
                                    let gcol = Self::game_accent(gname);

                                    // Seamless rounded atmospheric poster card (zero hard seams, zero corner bleed)
                                    gpt.rect_filled(cr, CornerRadius::same(14), mix(p.bg2, gcol, 0.10));
                                    let glow_c = cr.center() - vec2(0.0, 12.0);
                                    let max_rad = (cw * 0.46).min(ch * 0.38);
                                    for (mult, a) in [(1.0f32, 0.05), (0.80, 0.06), (0.60, 0.08), (0.42, 0.10)] {
                                        gpt.circle_filled(glow_c, max_rad * mult, alpha(gcol, a + hv * 0.03));
                                    }

                                    let mut full_art = false;
                                    if let Some(url) = Self::game_cover_url(gname) {
                                        if let Some(t) = self.pic(&url) {
                                            let ts = t.size_vec2();
                                            if ts.y > ts.x * 1.15 {
                                                full_art = true;
                                                gpt.add(egui::epaint::RectShape::filled(cr, CornerRadius::same(14), Color32::WHITE).with_texture(t.id(), cover_uv(ts, cr.size())));
                                            } else {
                                                let sz = (cw * 0.50).min(ch * 0.44);
                                                let ir = Rect::from_center_size(glow_c, vec2(sz, sz));
                                                // Soft elevation shadow behind the game icon
                                                gpt.rect_filled(ir.expand(3.0).translate(vec2(0.0, 4.0)), CornerRadius::same(15), alpha(Color32::BLACK, 0.34));
                                                gpt.add(egui::epaint::RectShape::filled(ir, CornerRadius::same(13), Color32::WHITE).with_texture(t.id(), cover_uv(ts, ir.size())));
                                                gpt.rect_stroke(ir, CornerRadius::same(13), Stroke::new(1.0, alpha(Color32::WHITE, 0.14)), StrokeKind::Inside);
                                            }
                                        } else {
                                            gpt.text(glow_c, Align2::CENTER_CENTER, gname.chars().next().unwrap_or('?').to_uppercase().to_string(), display(34.0), Color32::WHITE);
                                        }
                                    } else {
                                        gpt.text(glow_c, Align2::CENTER_CENTER, gname.chars().next().unwrap_or('?').to_uppercase().to_string(), display(34.0), Color32::WHITE);
                                    }

                                    // Frosted playtime badge cleanly pinned inside the bottom of the cover card
                                    let sg = gpt.layout_no_wrap(gsub.clone(), semibold(11.0), alpha(Color32::WHITE, 0.90));
                                    let pw = (24.0 + sg.size().x + 10.0).min(cw - 16.0);
                                    let pill_r = Rect::from_center_size(pos2(cr.center().x, cr.bottom() - 20.0), vec2(pw, 22.0));
                                    gpt.rect_filled(pill_r, CornerRadius::same(11), alpha(Color32::from_rgb(10, 10, 14), if full_art { 0.80 } else { 0.62 }));
                                    gpt.rect_stroke(pill_r, CornerRadius::same(11), Stroke::new(1.0, alpha(Color32::WHITE, 0.12)), StrokeKind::Inside);
                                    let content_w = 14.0 + sg.size().x;
                                    let px0 = pill_r.center().x - content_w * 0.5;
                                    draw_icon(&gpt, Icon::Gamepad, pos2(px0 + 5.0, pill_r.center().y), alpha(Color32::WHITE, 0.72), 0.48);
                                    gpt.galley(pos2(px0 + 14.0, pill_r.center().y - sg.size().y * 0.5), sg, Color32::WHITE);

                                    let rim = mix(alpha(Color32::WHITE, 0.10), mix(gcol, p.accent, 0.4), 0.20 + hv * 0.65);
                                    gpt.rect_stroke(cr, CornerRadius::same(14), Stroke::new(1.0, rim), StrokeKind::Inside);
                                    gpt.text(pos2(cr.center().x, cover_r.bottom() + 18.0), Align2::CENTER_CENTER, truncate(ui, gname, &semibold(13.5), cw + 14.0), semibold(13.5), if hv > 0.3 { p.text } else { mix(p.text, p.muted, 0.12) });
                                    if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                                        goto_game = Some(gname.clone());
                                    }
                                }
                            }
                        });
                    }
                    1 => {
                        if self.profile_clips.is_empty() {
                            ui.label(egui::RichText::new("No clips yet.").font(body(14.0)).color(p.muted));
                        }
                        let clips = self.profile_clips.clone();
                        if let Some(c) = self.clip_grid(ui, &clips, w) {
                            open = Some(c);
                        }
                    }
                    _ => {
                        let tw = ((w - 14.0 * 2.0) / 3.0).floor();
                        for row in [
                            [(Icon::Clip, pr.clips.to_string(), "clips posted"), (Icon::Eye, pr.views.to_string(), "views"), (Icon::Heart, pr.likes.to_string(), "likes")],
                            [(Icon::Clock, dur(pr.seconds), "time clipped"), (Icon::User, pr.followers.to_string(), "followers"), (Icon::Gamepad, pr.playtime.len().max(pr.games.len()).to_string(), "games")],
                        ] {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing = vec2(14.0, 14.0);
                                for (i, v, k) in row {
                                    tile(ui, i, v, k, tw, 96.0);
                                }
                            });
                            ui.add_space(14.0);
                        }
                        // playtime per game, counted while Ferrocap sees the game running
                        if !pr.playtime.is_empty() {
                            ui.horizontal(|ui| {
                                ui.label(egui::RichText::new("Playtime").font(semibold(16.0)).color(p.text));
                                ui.label(egui::RichText::new(format!("{} total", play_dur(pr.playtime_total as i64))).font(body(13.5)).color(p.muted));
                            });
                            ui.add_space(6.0);
                            let most = pr.playtime.iter().map(|g| g.seconds).fold(1.0, f64::max);
                            for g in &pr.playtime {
                                let (rr, _) = ui.allocate_exact_size(vec2(w, 54.0), Sense::hover());
                                let pt = ui.painter().clone();
                                pt.rect_filled(rr, CornerRadius::same(12), p.panel);
                                pt.rect_stroke(rr, CornerRadius::same(12), Stroke::new(1.0, p.line), StrokeKind::Inside);
                                let ir = Rect::from_min_size(rr.min + vec2(10.0, 10.0), vec2(34.0, 34.0));
                                self.draw_game_badge(&pt, ir, &g.game, 8);
                                let live = pr.playing.as_ref().is_some_and(|x| x.game == g.game);
                                pt.text(pos2(ir.right() + 12.0, rr.center().y - 8.0), Align2::LEFT_CENTER, truncate(ui, &g.game, &semibold(14.0), w * 0.3), semibold(14.0), p.text);
                                pt.text(pos2(ir.right() + 12.0, rr.center().y + 10.0), Align2::LEFT_CENTER, if live { "playing now".to_string() } else { format!("last played {}", ago(&g.last)) }, body(12.0), if live { Color32::from_rgb(67, 214, 120) } else { p.muted });
                                let bx0 = rr.left() + w * 0.42;
                                let bx1 = rr.right() - 110.0;
                                let bar = Rect::from_min_max(pos2(bx0, rr.center().y - 4.0), pos2(bx1, rr.center().y + 4.0));
                                pt.rect_filled(bar, CornerRadius::same(4), p.panel3);
                                let f = (g.seconds / most).clamp(0.03, 1.0) as f32;
                                pt.rect_filled(Rect::from_min_max(bar.min, pos2(bar.left() + bar.width() * f, bar.bottom())), CornerRadius::same(4), p.accent);
                                pt.text(pos2(rr.right() - 16.0, rr.center().y), Align2::RIGHT_CENTER, play_dur(g.seconds as i64), semibold(14.0), p.text);
                                ui.add_space(8.0);
                            }
                            ui.add_space(8.0);
                        }
                        if let Some(c) = pr.top.clone() {
                            ui.label(egui::RichText::new("Top clip").font(semibold(16.0)).color(p.text));
                            ui.add_space(6.0);
                            if let Some(c) = self.clip_grid(ui, &[c], w) {
                                open = Some(c);
                            }
                        }
                    }
                }
            });
        });
        if close_back {
            let prev = if self.prev_view == View::Profile { View::Feed } else { self.prev_view };
            self.close_profile(prev);
        }
        if let Some(c) = open {
            self.open = Some(c);
        }
        if let Some(g) = goto_game {
            self.game = Some(g);
            self.close_profile(View::Feed);
        }
        match action {
            Some("follow") => {
                let name = pr.username.clone();
                if self.me.is_none() {
                    self.close_profile(View::Account);
                } else {
                    self.follow_job = Some(spawn(move || {
                        let v = call("POST", &format!("/users/{}/follow", uri_enc(&name)), None)?;
                        Ok((v["following"].as_bool().unwrap_or(false), v["followers"].as_u64().unwrap_or(0) as u32))
                    }));
                }
            }
            Some("edit") => self.close_profile(View::Account),
            Some(kind @ ("avatar" | "banner")) => {
                if let Some(f) = rfd::FileDialog::new().add_filter("Pictures", &["png", "jpg", "jpeg", "webp", "gif", "bmp"]).pick_file() {
                    let banner = kind == "banner";
                    self.busy = Some(spawn(move || if banner { upload_banner(&f) } else { upload_avatar(&f) }));
                    self.profile_job = None;
                }
            }
            _ => {}
        }
    }

    /// A grid of clip cards; returns the clicked clip.
    fn clip_grid(&mut self, ui: &mut Ui, clips: &[Clip], w: f32) -> Option<Clip> {
        let p = pal();
        let gap = 16.0;
        let cols = (((w + gap) / (260.0 + gap)).floor() as usize).max(1);
        let cw = (w - gap * (cols - 1) as f32) / cols as f32;
        let th = cw * 9.0 / 16.0;
        let ch = th + 66.0;
        let rows = clips.len().div_ceil(cols);
        let (area, _) = ui.allocate_exact_size(vec2(w, rows as f32 * (ch + gap)), Sense::hover());
        let pt = ui.painter().clone();
        let mut out = None;
        for (i, c) in clips.iter().enumerate() {
            let cr = Rect::from_min_size(pos2(area.left() + (i % cols) as f32 * (cw + gap), area.top() + (i / cols) as f32 * (ch + gap)), vec2(cw, ch));
            let resp = ui.interact(cr, ui.id().with(("pclip", &c.id)), Sense::click());
            pt.rect_filled(cr, CornerRadius::same(12), if resp.hovered() { p.panel2 } else { p.panel });
            pt.rect_stroke(cr, CornerRadius::same(12), Stroke::new(1.0, p.line), StrokeKind::Inside);
            let tr = Rect::from_min_size(cr.min, vec2(cw, th));
            pt.rect_filled(tr, CornerRadius { nw: 12, ne: 12, sw: 0, se: 0 }, Color32::BLACK);
            if let Some(t) = c.thumb_url.as_deref().and_then(|u| self.pic(u)) {
                pt.add(egui::epaint::RectShape::filled(tr, CornerRadius { nw: 12, ne: 12, sw: 0, se: 0 }, Color32::WHITE).with_texture(t.id(), cover_uv(t.size_vec2(), tr.size())));
            }
            chip_top_left(&pt.with_clip_rect(tr), tr.left_top() + vec2(8.0, 8.0), &c.game, Color32::WHITE, alpha(Color32::BLACK, 0.72));
            let title = if c.title.is_empty() { "Untitled clip".to_string() } else { c.title.clone() };
            pt.text(pos2(cr.left() + 14.0, tr.bottom() + 20.0), Align2::LEFT_CENTER, truncate(ui, &title, &semibold(14.0), cw - 28.0), semibold(14.0), p.text);
            text_with_heart(&pt, pos2(cr.left() + 14.0, tr.bottom() + 40.0), &format!("{} views  ·  ", c.views), c.likes, &format!("  ·  {}", ago(&c.created_at)), body(12.5), p.muted, c.liked);
            if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                out = Some(c.clone());
            }
        }
        out
    }

    fn feed_ui(&mut self, ui: &mut Ui, r: Rect) {
        let p = pal();
        // game chips + sort
        let mut games: Vec<(Option<String>, String)> = vec![(None, "All games".into())];
        games.extend(self.games.iter().map(|(g, n)| (Some(g.clone()), format!("{g}  {n}"))));
        let chips_r = Rect::from_min_size(r.min, vec2(r.width(), 34.0));
        let mut changed = false;
        ui.scope_builder(egui::UiBuilder::new().max_rect(chips_r), |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                for (g, label) in &games {
                    let on = &self.game == g;
                    let g2 = ui.painter().layout_no_wrap(label.clone(), semibold(13.0), p.text);
                    let (cr, resp) = ui.allocate_exact_size(vec2(g2.size().x + 26.0, 34.0), Sense::click());
                    let hv = resp.hovered();
                    ui.painter().rect_filled(cr, CornerRadius::same(8), if on { p.panel3 } else if hv { p.panel2 } else { Color32::TRANSPARENT });
                    ui.painter().text(cr.center(), Align2::CENTER_CENTER, label, semibold(13.0), if on || hv { p.text } else { p.muted });
                    if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() && !on {
                        self.game = g.clone();
                        changed = true;
                    }
                }
                ui.add_space(12.0);
                let mut top = self.sort_top;
                if segmented(ui, &mut top, &[(false, "Newest"), (true, "Top")], 76.0) {
                    self.sort_top = top;
                    changed = true;
                }
                if button(ui, "Refresh").clicked() {
                    changed = true;
                }
            });
        });
        if changed {
            self.load_feed(false);
        }
        let grid_r = Rect::from_min_max(pos2(r.left(), chips_r.bottom() + 14.0), r.max);
        if let Some(e) = self.feed_err.clone() {
            ui.painter().text(grid_r.center_top() + vec2(0.0, 60.0), Align2::CENTER_CENTER, e, body(14.0), p.muted);
            return;
        }
        if self.clips.is_empty() {
            let msg = if self.feed_job.is_some() {
                "Loading…".to_string()
            } else if self.view == View::Following {
                "Nobody you follow has posted yet. Open a player's profile from the feed and press Follow.".into()
            } else {
                "No clips here yet.".into()
            };
            ui.painter().text(grid_r.center_top() + vec2(0.0, 60.0), Align2::CENTER_CENTER, msg, body(14.0), p.muted);
            return;
        }
        let gap = 16.0;
        let cols = (((grid_r.width() + gap) / (260.0 + gap)).floor() as usize).max(1);
        let cw = (grid_r.width() - gap * (cols - 1) as f32) / cols as f32;
        let thumb_h = cw * 9.0 / 16.0;
        let ch = thumb_h + 66.0;
        let clips = self.clips.clone();
        let mut open = None;
        let mut open_user: Option<String> = None;
        let mut more = false;
        ui.scope_builder(egui::UiBuilder::new().max_rect(grid_r), |ui| {
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                let rows = clips.len().div_ceil(cols);
                let total = Vec2::new(grid_r.width(), rows as f32 * (ch + gap) + if self.next.is_some() { 56.0 } else { 0.0 });
                let (area, _) = ui.allocate_exact_size(total, Sense::hover());
                let pt = ui.painter().clone();
                let clip_r = ui.clip_rect();
                for (i, c) in clips.iter().enumerate() {
                    let (row, col) = (i / cols, i % cols);
                    let cr = Rect::from_min_size(pos2(area.left() + col as f32 * (cw + gap), area.top() + row as f32 * (ch + gap)), vec2(cw, ch));
                    if !cr.intersects(clip_r) {
                        continue;
                    }
                    let resp = ui.interact(cr, ui.id().with(("clip", &c.id)), Sense::click());
                    let hv = ui.ctx().animate_bool_with_time(resp.id, resp.hovered(), 0.12);
                    pt.rect_filled(cr, CornerRadius::same(12), mix(p.panel, p.panel2, hv));
                    pt.rect_stroke(cr, CornerRadius::same(12), Stroke::new(1.0, if hv > 0.5 { p.line2 } else { p.line }), StrokeKind::Inside);
                    let tr = Rect::from_min_size(cr.min, vec2(cw, thumb_h));
                    pt.rect_filled(tr, CornerRadius { nw: 12, ne: 12, sw: 0, se: 0 }, Color32::BLACK);
                    match c.thumb_url.as_deref().and_then(|u| self.pic(u)) {
                        Some(t) => {
                            pt.add(egui::epaint::RectShape::filled(tr, CornerRadius { nw: 12, ne: 12, sw: 0, se: 0 }, Color32::WHITE).with_texture(t.id(), cover_uv(t.size_vec2(), tr.size())));
                        }
                        None => draw_icon(&pt, Icon::Clip, tr.center(), p.dim, 1.2),
                    }
                    chip_top_left(&pt.with_clip_rect(tr), tr.left_top() + vec2(8.0, 8.0), &c.game, Color32::WHITE, alpha(Color32::BLACK, 0.72));
                    let dur = format!("{}:{:02}", (c.duration.round() as u32) / 60, (c.duration.round() as u32) % 60);
                    let dg = pt.layout_no_wrap(dur, mono(11.5), Color32::WHITE);
                    let dr = Rect::from_min_size(tr.right_bottom() - dg.size() - vec2(16.0, 12.0), dg.size() + vec2(10.0, 4.0));
                    pt.rect_filled(dr, CornerRadius::same(5), alpha(Color32::BLACK, 0.75));
                    pt.galley(dr.min + vec2(5.0, 2.0), dg, Color32::WHITE);
                    let my = tr.bottom() + 12.0;
                    self.avatar(&pt, pos2(cr.left() + 24.0, my + 16.0), 13.0, &c.user.display_name, &c.user.avatar_color, c.user.avatar_url.as_deref());
                    let title = if c.title.is_empty() { "Untitled clip".to_string() } else { c.title.clone() };
                    pt.text(pos2(cr.left() + 46.0, my + 8.0), Align2::LEFT_CENTER, truncate(ui, &title, &semibold(14.0), cw - 58.0), semibold(14.0), p.text);
                    let tail = format!("  ·  {}", ago(&c.created_at));
                    let tail_w = pt.layout_no_wrap(format!("{}{}", c.likes, tail), body(12.5), p.muted).size().x + 20.0;
                    let pre = truncate(ui, &format!("{}  ·  {} views  ·  ", c.user.display_name, c.views), &body(12.5), (cw - 58.0 - tail_w).max(40.0));
                    text_with_heart(&pt, pos2(cr.left() + 46.0, my + 27.0), &pre, c.likes, &tail, body(12.5), p.muted, c.liked);
                    let at = resp.interact_pointer_pos().unwrap_or(cr.center());
                    if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                        if at.y > tr.bottom() && at.x < cr.left() + 46.0 + 120.0 && at.y > my + 18.0 || (at.y > tr.bottom() && at.x < cr.left() + 40.0) {
                            open_user = Some(c.user.username.clone());
                        } else {
                            open = Some(c.clone());
                        }
                    }
                }
                if self.next.is_some() {
                    let br = Rect::from_center_size(pos2(area.center().x, area.bottom() - 24.0), vec2(140.0, 36.0));
                    if ui.put(br, egui::Button::new("Load more")).clicked() {
                        more = true;
                    }
                }
            });
        });
        if let Some(c) = open {
            self.open = Some(c);
        }
        if let Some(u) = open_user {
            self.open_profile(Some(u));
        }
        if more {
            self.load_feed(true);
        }
    }

    fn field(ui: &mut Ui, label: &str, v: &mut String, password: bool, w: f32) -> egui::Response {
        let p = pal();
        ui.label(egui::RichText::new(label).font(body(12.5)).color(p.muted));
        ui.add(egui::TextEdit::singleline(v).password(password).desired_width(w).font(body(14.0)).margin(vec2(10.0, 8.0)))
    }

    fn panel_box(ui: &mut Ui, w: f32, title: &str, desc: &str, add: impl FnOnce(&mut Ui)) {
        let p = pal();
        egui::Frame::new().fill(p.panel).stroke(Stroke::new(1.0, p.line)).corner_radius(CornerRadius::same(14)).inner_margin(egui::Margin::same(20)).show(ui, |ui| {
            ui.set_width(w - 40.0);
            ui.label(egui::RichText::new(title).font(semibold(17.0)).color(p.text));
            if !desc.is_empty() {
                ui.label(egui::RichText::new(desc).font(body(13.0)).color(p.muted));
            }
            ui.add_space(10.0);
            add(ui);
        });
    }

    fn messages(&self, ui: &mut Ui) {
        if let Some(e) = &self.form_err {
            ui.label(egui::RichText::new(e).font(body(13.0)).color(Color32::from_rgb(0xfc, 0xa5, 0xa5)));
        }
        if let Some(m) = &self.form_ok {
            ui.label(egui::RichText::new(m).font(body(13.0)).color(Color32::from_rgb(0x86, 0xef, 0xac)));
        }
    }

    fn account_ui(&mut self, ui: &mut Ui, r: Rect) {
        let p = pal();
        let busy = self.busy.is_some();
        ui.scope_builder(egui::UiBuilder::new().max_rect(r), |ui| {
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                let half = ((r.width() - 18.0) / 2.0).max(300.0);
                match self.me.clone() {
                    None => {
                        let cw = 420.0f32.min(r.width() - 20.0);
                        ui.add_space(10.0);
                        ui.vertical_centered(|ui| {
                            ui.set_max_width(cw);
                            let (title, sub) = match self.auth_mode {
                                0 => ("Welcome back", "Sign in to post clips and follow players."),
                                1 => ("Join Ferrocap", "Post clips, build a profile, follow players."),
                                _ => ("Reset your password", "With the recovery code from your sign-up."),
                            };
                            ui.label(egui::RichText::new(title).font(display(28.0)).color(p.text));
                            ui.label(egui::RichText::new(sub).font(body(13.5)).color(p.muted));
                            ui.add_space(14.0);
                            egui::Frame::new().fill(p.panel).stroke(Stroke::new(1.0, p.line2)).corner_radius(CornerRadius::same(16)).inner_margin(egui::Margin::same(20)).show(ui, |ui| {
                                ui.set_width(cw - 40.0);
                                let fw = cw - 40.0;
                                ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                                    if self.auth_mode < 2 {
                                        let mut m = self.auth_mode;
                                        if segmented(ui, &mut m, &[(0u8, "Sign in"), (1u8, "Create account")], (fw - 8.0) / 2.0) {
                                            self.auth_mode = m;
                                            self.form_err = None;
                                        }
                                        ui.add_space(10.0);
                                    }
                                    self.messages(ui);
                                    match self.auth_mode {
                                        0 => {
                                            Self::field(ui, "Username", &mut self.li_user, false, fw);
                                            let pw = Self::field(ui, "Password", &mut self.li_pw, true, fw);
                                            ui.add_space(8.0);
                                            let enter = pw.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                                            if (primary(ui, if busy { "Signing in…" } else { "Sign in" }, fw).clicked() || enter) && !busy {
                                                let (u, pw) = (self.li_user.trim().to_lowercase(), self.li_pw.clone());
                                                self.form_ok = None;
                                                self.busy = Some(spawn(move || {
                                                    let v = call("POST", "/login", Some(&json!({ "username": u, "password": pw })))?;
                                                    let me: Me = serde_json::from_value(v["user"].clone()).map_err(|e| e.to_string())?;
                                                    set_token(v["token"].as_str(), &me.username);
                                                    Ok(Some(me))
                                                }));
                                                self.li_pw.clear();
                                            }
                                            ui.add_space(6.0);
                                            ui.vertical_centered(|ui| {
                                                if link(ui, "Forgot your password?", p.muted).clicked() {
                                                    self.auth_mode = 2;
                                                    self.form_err = None;
                                                    self.rs_user = self.li_user.clone();
                                                }
                                            });
                                        }
                                        1 => {
                                            Self::field(ui, "Username (3 to 20 letters, numbers or _)", &mut self.su_user, false, fw);
                                            Self::field(ui, "Display name (optional)", &mut self.su_name, false, fw);
                                            Self::field(ui, "Password (8+ characters)", &mut self.su_pw, true, fw);
                                            ui.add_space(8.0);
                                            if primary(ui, if busy { "Creating…" } else { "Create account" }, fw).clicked() && !busy {
                                                let (u, n, pw) = (self.su_user.trim().to_lowercase(), self.su_name.trim().to_string(), self.su_pw.clone());
                                                self.form_ok = None;
                                                self.busy = Some(spawn(move || {
                                                    let v = call("POST", "/signup", Some(&json!({ "username": u, "display_name": n, "password": pw })))?;
                                                    let me: Me = serde_json::from_value(v["user"].clone()).map_err(|e| e.to_string())?;
                                                    set_token(v["token"].as_str(), &me.username);
                                                    *NEW_CODE.lock().unwrap() = v["recovery_code"].as_str().map(String::from);
                                                    Ok(Some(me))
                                                }));
                                                self.su_pw.clear();
                                            }
                                            ui.add_space(6.0);
                                            ui.label(egui::RichText::new("Free. 10 clips hosted by Ferrocap; add your own storage in Settings → Social for more.").font(body(12.0)).color(p.dim));
                                        }
                                        _ => {
                                            ui.label(egui::RichText::new("Use the recovery code you saved when you made your account. Lost it too? Ask an admin on the Ferrocap Discord for a new one.").font(body(13.0)).color(p.muted));
                                            ui.add_space(6.0);
                                            Self::field(ui, "Username", &mut self.rs_user, false, fw);
                                            Self::field(ui, "Recovery code", &mut self.rs_code, false, fw);
                                            Self::field(ui, "New password (8+ characters)", &mut self.rs_pw, true, fw);
                                            ui.add_space(8.0);
                                            if primary(ui, if busy { "Resetting…" } else { "Set new password" }, fw).clicked() && !busy {
                                                let b = json!({ "username": self.rs_user.trim().to_lowercase(), "recovery_code": self.rs_code.trim(), "new_password": self.rs_pw });
                                                self.form_ok = Some("Password changed.".into());
                                                self.busy = Some(spawn(move || {
                                                    let v = call("POST", "/reset", Some(&b))?;
                                                    let me: Me = serde_json::from_value(v["user"].clone()).map_err(|e| e.to_string())?;
                                                    set_token(v["token"].as_str(), &me.username);
                                                    *NEW_CODE.lock().unwrap() = v["recovery_code"].as_str().map(String::from);
                                                    Ok(Some(me))
                                                }));
                                                self.rs_pw.clear();
                                                self.rs_code.clear();
                                                self.auth_mode = 0;
                                            }
                                            ui.add_space(6.0);
                                            ui.vertical_centered(|ui| {
                                                if link(ui, "Back to sign in", p.muted).clicked() {
                                                    self.auth_mode = 0;
                                                    self.form_err = None;
                                                }
                                            });
                                        }
                                    }
                                });
                            });
                        });
                    }
                    Some(me) => {
                        // profile card
                        let (hr, _) = ui.allocate_exact_size(vec2(r.width() - 16.0, 74.0), Sense::hover());
                        let pt = ui.painter().clone();
                        self.avatar(&pt, pos2(hr.left() + 34.0, hr.center().y), 32.0, &me.display_name, &me.avatar_color, me.avatar_url.as_deref());
                        pt.text(pos2(hr.left() + 80.0, hr.center().y - 11.0), Align2::LEFT_CENTER, format!("{}{}", me.display_name, if me.admin { "  ·  admin" } else { "" }), semibold(20.0), p.text);
                        pt.text(pos2(hr.left() + 80.0, hr.center().y + 14.0), Align2::LEFT_CENTER, format!("@{}{}", me.username, if me.bio.is_empty() { String::new() } else { format!("  ·  {}", me.bio) }), body(13.5), p.muted);
                        self.messages(ui);
                        ui.add_space(6.0);
                        ui.horizontal_top(|ui| {
                            ui.spacing_mut().item_spacing.x = 18.0;
                            ui.vertical(|ui| {
                                Self::panel_box(ui, half, "Profile", "How others see you.", |ui| {
                                    Self::field(ui, "Display name", &mut self.ed_name, false, half - 60.0);
                                    ui.label(egui::RichText::new("Bio").font(body(12.5)).color(p.muted));
                                    ui.add(egui::TextEdit::multiline(&mut self.ed_bio).desired_rows(2).desired_width(half - 60.0).font(body(14.0)).margin(vec2(10.0, 8.0)));
                                    ui.label(egui::RichText::new("Color").font(body(12.5)).color(p.muted));
                                    ui.horizontal(|ui| {
                                        for c in COLORS {
                                            let (sr, resp) = ui.allocate_exact_size(vec2(26.0, 26.0), Sense::click());
                                            ui.painter().circle_filled(sr.center(), 12.0, hex_color(c));
                                            if self.ed_color.eq_ignore_ascii_case(c) {
                                                ui.painter().circle_stroke(sr.center(), 13.0, Stroke::new(2.0, p.text));
                                            }
                                            if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                                                self.ed_color = c.to_string();
                                            }
                                        }
                                    });
                                    ui.add_space(8.0);
                                    ui.horizontal(|ui| {
                                        if primary(ui, "Save profile", 140.0).clicked() && !busy {
                                            let body = json!({ "display_name": self.ed_name.trim(), "bio": self.ed_bio.trim(), "avatar_color": self.ed_color });
                                            self.form_ok = Some("Profile saved.".into());
                                            self.busy = Some(spawn(move || Ok(serde_json::from_value(call("PATCH", "/me", Some(&body))?["user"].clone()).ok())));
                                        }
                                        if button(ui, "Change picture…").clicked() && !busy {
                                            if let Some(f) = rfd::FileDialog::new().add_filter("Pictures", &["png", "jpg", "jpeg", "webp", "gif", "bmp"]).pick_file() {
                                                self.form_ok = Some("Picture updated.".into());
                                                self.busy = Some(spawn(move || upload_avatar(&f)));
                                            }
                                        }
                                    });
                                });
                            });
                            ui.vertical(|ui| {
                                let q = me.quota.clone().unwrap_or_default();
                                Self::panel_box(ui, half, "Storage", &format!("{} of {} free clips hosted by Ferrocap (up to {:.0} MB and {:.0} s each).", q.used, q.limit, q.max_mb, q.max_seconds), |ui| {
                                    let (br, _) = ui.allocate_exact_size(vec2(half - 60.0, 8.0), Sense::hover());
                                    ui.painter().rect_filled(br, CornerRadius::same(4), p.panel3);
                                    let f = (q.used as f32 / q.limit.max(1) as f32).clamp(0.0, 1.0);
                                    ui.painter().rect_filled(Rect::from_min_size(br.min, vec2(br.width() * f, br.height())), CornerRadius::same(4), p.accent);
                                    ui.add_space(6.0);
                                    let own = own_storage().is_some();
                                    ui.label(egui::RichText::new(if own { "Your own storage is set up: clips past the free ones go there." } else { "Want more? Add your own storage in Settings → Social." }).font(body(13.0)).color(p.muted));
                                });
                                ui.add_space(14.0);
                                Self::panel_box(ui, half, "Password", "", |ui| {
                                    Self::field(ui, "Current password", &mut self.pw_old, true, half - 60.0);
                                    Self::field(ui, "New password (8+ characters)", &mut self.pw_new, true, half - 60.0);
                                    ui.add_space(8.0);
                                    if button(ui, "Change password").clicked() && !busy {
                                        let b = json!({ "old_password": self.pw_old, "new_password": self.pw_new });
                                        let user = me.username.clone();
                                        self.form_ok = Some("Password changed.".into());
                                        self.busy = Some(spawn(move || {
                                            let v = call("POST", "/me/password", Some(&b))?;
                                            set_token(v["token"].as_str(), &user);
                                            fetch_me()
                                        }));
                                        self.pw_old.clear();
                                        self.pw_new.clear();
                                    }
                                });
                            });
                        });
                        ui.add_space(14.0);
                        ui.add_space(14.0);
                        Self::panel_box(ui, r.width() - 16.0, "Recovery code", "The only way back in if you forget your password. Making a new one stops the old one.", |ui| {
                            ui.horizontal(|ui| {
                                ui.add(egui::TextEdit::singleline(&mut self.rec_pw).password(true).hint_text("Your password").desired_width(220.0).font(body(13.5)).margin(vec2(10.0, 7.0)));
                                if button(ui, "Make a new recovery code").clicked() && !busy && !self.rec_pw.is_empty() {
                                    let pw = std::mem::take(&mut self.rec_pw);
                                    self.busy = Some(spawn(move || {
                                        let v = call("POST", "/me/recovery", Some(&json!({ "password": pw })))?;
                                        *NEW_CODE.lock().unwrap() = v["recovery_code"].as_str().map(String::from);
                                        fetch_me()
                                    }));
                                }
                                if button(ui, "Change banner…").clicked() && !busy {
                                    if let Some(f) = rfd::FileDialog::new().add_filter("Pictures", &["png", "jpg", "jpeg", "webp", "gif", "bmp"]).pick_file() {
                                        self.form_ok = Some("Banner updated.".into());
                                        self.busy = Some(spawn(move || upload_banner(&f)));
                                    }
                                }
                            });
                        });
                        ui.add_space(14.0);
                        Self::panel_box(ui, r.width() - 16.0, "Sign out or delete", "Deleting removes your profile and every clip you posted. It can't be undone.", |ui| {
                            ui.horizontal(|ui| {
                                if button(ui, "Sign out").clicked() && !busy {
                                    self.busy = Some(spawn(|| {
                                        let _ = call("POST", "/logout", None);
                                        set_token(None, "");
                                        Ok(None)
                                    }));
                                }
                                ui.add_space(20.0);
                                ui.add(egui::TextEdit::singleline(&mut self.del_pw).password(true).hint_text("Password to delete").desired_width(200.0).font(body(13.5)).margin(vec2(10.0, 7.0)));
                                let del = ui.add(egui::Button::new(egui::RichText::new("Delete my account").color(Color32::from_rgb(0xfc, 0xa5, 0xa5))));
                                if del.clicked() && !busy && !self.del_pw.is_empty() {
                                    let pw = std::mem::take(&mut self.del_pw);
                                    self.form_ok = Some("Account deleted.".into());
                                    self.busy = Some(spawn(move || {
                                        call("DELETE", "/me", Some(&json!({ "password": pw })))?;
                                        set_token(None, "");
                                        Ok(None)
                                    }));
                                }
                            });
                        });
                    }
                }
            });
        });
    }

    fn admin_search(&mut self) {
        let q = uri_enc(&self.admin_q);
        self.admin_job = Some(spawn(move || {
            let v = call("GET", &format!("/admin/users?q={q}"), None)?;
            serde_json::from_value(v["users"].clone()).map_err(|e| e.to_string())
        }));
    }

    fn admin_ui(&mut self, ui: &mut Ui, r: Rect) {
        let p = pal();
        let mut search = false;
        let mut act: Option<(String, bool)> = None;
        let mut view_user: Option<String> = None;
        let mut code_for: Option<String> = None;
        ui.scope_builder(egui::UiBuilder::new().max_rect(r), |ui| {
            ui.label(egui::RichText::new("Find players, ban or unban them. You can also delete any clip from its player.").font(body(13.5)).color(p.muted));
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                let resp = ui.add(egui::TextEdit::singleline(&mut self.admin_q).hint_text("Search usernames").desired_width(280.0).font(body(14.0)).margin(vec2(10.0, 8.0)));
                if button(ui, "Search").clicked() || (resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter))) {
                    search = true;
                }
            });
            ui.add_space(10.0);
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                for u in self.admin_users.clone() {
                    let (row, _) = ui.allocate_exact_size(vec2(r.width() - 16.0, 50.0), Sense::hover());
                    let pt = ui.painter().clone();
                    pt.rect_filled(row, CornerRadius::same(10), p.panel);
                    pt.rect_stroke(row, CornerRadius::same(10), Stroke::new(1.0, p.line), StrokeKind::Inside);
                    self.avatar(&pt, pos2(row.left() + 26.0, row.center().y), 15.0, &u.display_name, &u.avatar_color, u.avatar_url.as_deref());
                    pt.text(pos2(row.left() + 52.0, row.center().y), Align2::LEFT_CENTER, format!("{}   @{} · {} clips{}", u.display_name, u.username, u.clips, if u.admin { " · admin" } else if u.banned { " · BANNED" } else { "" }), body(14.0), if u.banned { p.warn } else { p.text });
                    let br = Rect::from_min_size(pos2(row.right() - 320.0, row.top() + 9.0), vec2(310.0, 32.0));
                    ui.scope_builder(egui::UiBuilder::new().max_rect(br).layout(egui::Layout::right_to_left(egui::Align::Center)), |ui| {
                        if !u.admin && button(ui, if u.banned { "Unban" } else { "Ban" }).clicked() {
                            act = Some((u.username.clone(), !u.banned));
                        }
                        if button(ui, "New code").on_hover_text("Give this player a new recovery code (their old one stops working)").clicked() {
                            code_for = Some(u.username.clone());
                        }
                        if button(ui, "Clips").clicked() {
                            view_user = Some(u.username.clone());
                        }
                    });
                    ui.add_space(6.0);
                }
            });
        });
        if search {
            self.admin_search();
        }
        if let Some((name, ban)) = act {
            let q = uri_enc(&self.admin_q);
            self.admin_job = Some(spawn(move || {
                call("POST", "/admin/ban", Some(&json!({ "username": name, "banned": ban })))?;
                let v = call("GET", &format!("/admin/users?q={q}"), None)?;
                serde_json::from_value(v["users"].clone()).map_err(|e| e.to_string())
            }));
        }
        if let Some(u) = view_user {
            self.open_profile(Some(u));
        }
        if let Some(name) = code_for {
            self.busy = Some(spawn(move || {
                let v = call("POST", "/admin/recovery", Some(&json!({ "username": name })))?;
                *NEW_CODE.lock().unwrap() = v["recovery_code"].as_str().map(String::from);
                fetch_me()
            }));
        }
    }

    // ------------------------------------------------------------------ the "Post to Social" dialog

    /// Draw the post dialog when one is open. Returns true when the user wants to go sign in.
    pub fn post_dialog_ui(&mut self, ctx: &egui::Context) -> bool {
        let Some(d) = self.post.as_mut() else { return false };
        let p = pal();
        let signed_in = self.me.is_some();
        let quota = self.me.as_ref().and_then(|m| m.quota.clone());
        let mut close = false;
        let mut go_sign_in = false;
        let mut submit = false;
        let modal = egui::Modal::new(egui::Id::new("post-social")).show(ctx, |ui| {
            ui.set_width(460.0);
            ui.label(egui::RichText::new("Post to Social").font(display(22.0)).color(p.text));
            ui.label(egui::RichText::new(d.path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()).font(body(12.5)).color(p.muted));
            ui.add_space(10.0);
            if !signed_in {
                ui.label(egui::RichText::new("Sign in (or create a free account) on the Social page to post clips.").font(body(14.0)).color(p.text));
                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    if primary(ui, "Sign in", 120.0).clicked() {
                        go_sign_in = true;
                        close = true;
                    }
                    if button(ui, "Cancel").clicked() {
                        close = true;
                    }
                });
                return;
            }
            ui.label(egui::RichText::new("Title").font(body(12.5)).color(p.muted));
            ui.add(egui::TextEdit::singleline(&mut d.title).hint_text("What happened?").desired_width(460.0).font(body(14.5)).margin(vec2(12.0, 9.0)));
            ui.add_space(10.0);
            ui.label(egui::RichText::new("Game").font(body(12.5)).color(p.muted));
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
                for g in GAME_SUGGESTIONS {
                    let on = d.game.eq_ignore_ascii_case(g);
                    let gl = ui.painter().layout_no_wrap(g.to_string(), semibold(12.5), p.text);
                    let (r, resp) = ui.allocate_exact_size(vec2(gl.size().x + 22.0, 30.0), Sense::click());
                    let hv = resp.hovered();
                    ui.painter().rect_filled(r, CornerRadius::same(15), if on { p.accent } else if hv { p.panel3 } else { p.panel2 });
                    if !on {
                        ui.painter().rect_stroke(r, CornerRadius::same(15), Stroke::new(1.0, p.line2), StrokeKind::Inside);
                    }
                    ui.painter().text(r.center(), Align2::CENTER_CENTER, g, semibold(12.5), if on { crate::theme::on(p.accent) } else { p.muted });
                    if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                        d.game = g.to_string();
                    }
                }
            });
            ui.add_space(6.0);
            ui.add(egui::TextEdit::singleline(&mut d.game).hint_text("Or type the game").desired_width(460.0).font(body(13.5)).margin(vec2(12.0, 8.0)));
            ui.add_space(12.0);
            let host = match &quota {
                Some(q) if q.used < q.limit => format!("Hosted by Ferrocap · {} of {} free clips used", q.used, q.limit),
                _ if own_storage().is_some() => "Your free clips are used: this one goes to your own storage".into(),
                Some(q) => format!("You've used your {} free clips. Delete one, or add your own storage in Settings → Social.", q.limit),
                None => String::new(),
            };
            egui::Frame::new().fill(p.panel2).corner_radius(CornerRadius::same(10)).inner_margin(egui::Margin::symmetric(12, 10)).show(ui, |ui| {
                ui.set_width(436.0);
                ui.label(egui::RichText::new(host).font(semibold(13.0)).color(p.text));
                ui.label(egui::RichText::new("Public: everyone can watch it on ferrocap.xyz/clips.").font(body(12.5)).color(p.muted));
            });
            ui.add_space(14.0);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if primary(ui, "Post", 120.0).clicked() {
                    submit = true;
                }
                if button(ui, "Cancel").clicked() {
                    close = true;
                }
            });
        });
        if modal.should_close() && d.opened.elapsed().as_millis() > 300 {
            close = true;
        }
        if submit {
            let d = self.post.take().unwrap();
            start_post(d.path, d.title.trim().to_string(), if d.game.trim().is_empty() { "Other".into() } else { d.game.trim().to_string() });
        } else if close {
            self.post = None;
        }
        go_sign_in
    }
}

fn upload_avatar(f: &Path) -> Result<Option<Me>, String> {
    let img = image::open(f).map_err(|_| "Couldn't open that picture.".to_string())?;
    let side = img.width().min(img.height());
    let sq = img.crop_imm((img.width() - side) / 2, (img.height() - side) / 2, side, side).resize_exact(256, 256, image::imageops::FilterType::Lanczos3).to_rgb8();
    let tmp = std::env::temp_dir().join(format!("ferrocap-avatar-{}.jpg", std::process::id()));
    {
        let file = std::fs::File::create(&tmp).map_err(|e| e.to_string())?;
        image::codecs::jpeg::JpegEncoder::new_with_quality(std::io::BufWriter::new(file), 88).encode_image(&sq).map_err(|e| e.to_string())?;
    }
    let r = (|| {
        let v = call("POST", "/me/avatar", None)?;
        put_file(v["put_url"].as_str().unwrap_or_default(), &tmp, "image/jpeg")?;
        let done = call("POST", "/me/avatar/done", Some(&json!({ "key": v["key"] })))?;
        Ok(serde_json::from_value(done["user"].clone()).ok())
    })();
    let _ = std::fs::remove_file(&tmp);
    r
}

fn upload_banner(f: &Path) -> Result<Option<Me>, String> {
    let img = image::open(f).map_err(|_| "Couldn't open that picture.".to_string())?;
    let (w, h) = (1500u32, 500u32);
    let k = (w as f32 / img.width() as f32).max(h as f32 / img.height() as f32);
    let (cw, ch) = ((w as f32 / k).round() as u32, (h as f32 / k).round() as u32);
    let cut = img.crop_imm((img.width().saturating_sub(cw)) / 2, (img.height().saturating_sub(ch)) / 2, cw.min(img.width()), ch.min(img.height()));
    let out = cut.resize_exact(w, h, image::imageops::FilterType::Lanczos3).to_rgb8();
    let tmp = std::env::temp_dir().join(format!("ferrocap-banner-{}.jpg", std::process::id()));
    {
        let file = std::fs::File::create(&tmp).map_err(|e| e.to_string())?;
        image::codecs::jpeg::JpegEncoder::new_with_quality(std::io::BufWriter::new(file), 85).encode_image(&out).map_err(|e| e.to_string())?;
    }
    let r = (|| {
        let v = call("POST", "/me/banner", None)?;
        put_file(v["put_url"].as_str().unwrap_or_default(), &tmp, "image/jpeg")?;
        let done = call("POST", "/me/banner/done", Some(&json!({ "key": v["key"] })))?;
        DIRTY.store(true, std::sync::atomic::Ordering::SeqCst);
        Ok(serde_json::from_value(done["user"].clone()).ok())
    })();
    let _ = std::fs::remove_file(&tmp);
    r
}

/// Like / delete for the clip open in the viewer (called by the app's viewer).
pub fn like(id: &str) -> Result<(bool, u32), String> {
    let v = call("POST", &format!("/clips/{id}/like"), None)?;
    Ok((v["liked"].as_bool().unwrap_or(false), v["likes"].as_u64().unwrap_or(0) as u32))
}

pub fn delete_clip(id: &str) -> Result<(), String> {
    call("DELETE", &format!("/clips/{id}"), None)?;
    DIRTY.store(true, std::sync::atomic::Ordering::SeqCst);
    Ok(())
}

/// Troubleshooting: `--sigv4-test` checks the signer against AWS's published example.
pub fn sigv4_selftest() -> bool {
    let u = presign("GET", "examplebucket.s3.amazonaws.com", "/test.txt", "us-east-1", "AKIAIOSFODNN7EXAMPLE", "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY", 86400, "20130524T000000Z");
    u.ends_with("X-Amz-Signature=aeeed9bbccd4d02ee5c0109b86d86835f995330da4c265957d157751f604d404")
}

/// Troubleshooting (`--social-test=VIDEO`, against FC_API): sign up, post VIDEO, read the feed, like it,
/// delete it. Returns a report.
pub fn self_test(video: &Path) -> String {
    let mut rep = String::new();
    let mut step = |name: &str, r: Result<String, String>| {
        rep += &match r {
            Ok(v) => format!("ok   {name} {v}
"),
            Err(e) => format!("FAIL {name} {e}
"),
        };
    };
    let user = format!("t{:08x}", rand_u32());
    step("signup", call("POST", "/signup", Some(&json!({ "username": user, "password": "testpass123", "display_name": "Tester" }))).map(|v| {
        set_token(v["token"].as_str(), &user);
        user.clone()
    }));
    step("me", call("GET", "/me", None).map(|v| format!("quota {}", v["user"]["quota"])));
    step("post", post(video, "Self-test clip", "Roblox"));
    let feed = call("GET", &format!("/clips?user={user}"), None);
    let clip: Option<Clip> = feed.as_ref().ok().and_then(|v| serde_json::from_value::<Vec<Clip>>(v["clips"].clone()).ok()).and_then(|c| c.into_iter().next());
    step("feed", match &clip {
        Some(c) => Ok(format!("{} game={} thumb={} url={}", c.title, c.game, c.thumb_url.is_some(), c.url)),
        None => Err(format!("no clip in feed: {:?}", feed.err())),
    });
    if let Some(c) = &clip {
        let got = sys::quiet("curl.exe").args(["-sS", "--fail", "-o", "NUL", "-w", "%{size_download}"]).arg(&c.url).output();
        step("download", got.map_err(|e| e.to_string()).and_then(|o| if o.status.success() { Ok(format!("{} bytes", String::from_utf8_lossy(&o.stdout))) } else { Err("not served".into()) }));
        let pr = crate::editor::probe(Path::new(&c.url));
        step("probe-url", pr.map(|p| format!("{:.1}s {}x{}", p.duration, p.width, p.height)).ok_or("ffmpeg can't read the link".into()));
        step("like", like(&c.id).map(|(l, n)| format!("liked={l} likes={n}")));
        step("delete", delete_clip(&c.id).map(|_| String::new()));
    }
    step("delete-account", call("DELETE", "/me", Some(&json!({ "password": "testpass123" }))).map(|_| String::new()));
    rep
}
