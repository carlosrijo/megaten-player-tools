//! "Open in browser": one character's page data on the BABEL website, for that player only.
//!
//! The page makes the export (`webExport`, MainForm::web_export), gzips it and locks it with AES-256-GCM (WebCrypto) in
//! the same way each time, with the character's own key; BABEL sends the locked bytes to the gallery Worker
//! (gallery-worker\src\share.js) and opens the website with the id and key after the `#` (never sent to a server).
//! What each character was given (id, write secret, key) is kept in `<character folder>\web-share.json`, so every
//! click updates the same entry and the same link keeps working. The address is the gallery's (gallery.rs).

use anyhow::Result;
use imagine::user_error;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

use crate::update::http;

/// The website (its page is at the root, as Community Builds links have it).
pub const SITE_PAGE: &str = "https://shinbabel.pages.dev/";

/// Test builds: BABEL_SITE_URL set at build time (e.g. a local copy of the website from toolsuild-site.ps1)
/// replaces the real address. Never set it for a release.
fn site() -> &'static str {
    option_env!("BABEL_SITE_URL").filter(|s| !s.is_empty()).unwrap_or(SITE_PAGE)
}
/// The Worker takes up to 512 KB (share.js MAX_SHARE).
pub const MAX_SEND: usize = 512 * 1024;
const FILE: &str = "web-share.json";

#[derive(Serialize, Deserialize, Clone, Default)]
pub struct Saved {
    pub id: String,
    pub secret: String,
    pub key: String,
}

fn path(dir: &Path) -> PathBuf {
    dir.join(FILE)
}

/// What this character was given before, when it looks right.
pub fn saved(dir: &Path) -> Option<Saved> {
    let t = std::fs::read_to_string(path(dir)).ok()?;
    let s: Saved = serde_json::from_str(t.trim_start_matches('\u{feff}')).ok()?;
    (is_id(&s.id) && is_token(&s.secret) && is_token(&s.key)).then_some(s)
}

fn save(dir: &Path, s: &Saved) -> Result<()> {
    let tmp = dir.join(format!("{FILE}.tmp"));
    std::fs::write(&tmp, serde_json::to_vec_pretty(s)?)?;
    std::fs::rename(&tmp, path(dir))?;
    Ok(())
}

/// 10 letters and digits (gallery.js newId).
pub fn is_id(s: &str) -> bool {
    s.len() == 10 && s.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// 32 bytes in base64url without padding: the write secret, and the key.
pub fn is_token(s: &str) -> bool {
    s.len() == 43 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The website's address for one upload.
pub fn link(id: &str, key: &str) -> String {
    format!("{}#share={id}.{key}", site())
}

/// Send the locked bytes: an update of the saved entry, or a new one (none yet, or the old one is gone). Answers
/// { url } (saved first), or { offline: true }, or the Worker's error as a message for the person.
pub fn send(dir: &Path, locked: &[u8], key: &str) -> Result<Value> {
    send_to(crate::gallery::base(), dir, locked, key)
}

fn send_to(base: &str, dir: &Path, locked: &[u8], key: &str) -> Result<Value> {
    if !is_token(key) {
        return Err(user_error("That key isn't one BABEL made."));
    }
    if locked.len() > MAX_SEND {
        return Err(user_error("This character's data is too big to send (over 512 KB)."));
    }
    let headers = |secret: Option<&str>| {
        let mut h = vec!["Accept: application/json".to_string(), "Content-Type: application/octet-stream".to_string()];
        if let Some(s) = secret {
            h.push(format!("Authorization: Bearer {s}"));
        }
        h
    };
    let answer = |status: u32, bytes: &[u8]| -> Value {
        serde_json::from_slice::<Value>(bytes).ok().filter(Value::is_object).unwrap_or_else(|| json!({ "error": format!("The website answered {status}.") }))
    };
    // the same entry again when its key is the one used now (a new key means a new link)
    if let Some(old) = saved(dir).filter(|s| s.key == key) {
        let Ok((status, bytes)) = http::send("PUT", &format!("{base}/shares/{}", old.id), &headers(Some(&old.secret)), Some(locked), 4096) else {
            return Ok(json!({ "offline": true }));
        };
        if status == 200 {
            return Ok(json!({ "url": link(&old.id, key) }));
        }
        // 404: more than 30 days since the last upload; 403: not ours any more. Either way a new entry.
        if status != 404 && status != 403 {
            return Err(user_error(answer(status, &bytes)["error"].as_str().unwrap_or("The website didn't take it.").to_string()));
        }
    }
    let Ok((status, bytes)) = http::send("POST", &format!("{base}/shares"), &headers(None), Some(locked), 4096) else {
        return Ok(json!({ "offline": true }));
    };
    let a = answer(status, &bytes);
    let (Some(id), Some(secret)) = (a["id"].as_str().filter(|s| is_id(s)), a["secret"].as_str().filter(|s| is_token(s))) else {
        return Err(user_error(a["error"].as_str().unwrap_or("The website didn't take it.").to_string()));
    };
    save(dir, &Saved { id: id.to_string(), secret: secret.to_string(), key: key.to_string() })?;
    Ok(json!({ "url": link(id, key) }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_and_links() {
        assert!(is_id("AbCdEf1234"));
        assert!(!is_id("AbCdEf123"));
        assert!(!is_id("AbCdEf123/"));
        let k = "A".repeat(42) + "_";
        assert!(is_token(&k));
        assert!(!is_token(&("A".repeat(42) + "=")));
        assert_eq!(link("AbCdEf1234", &k), format!("https://shinbabel.pages.dev/#share=AbCdEf1234.{k}"));
    }

    #[test]
    fn only_a_sane_saved_file_counts() {
        let dir = std::env::temp_dir().join(format!("babel-web-share-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(saved(&dir).is_none());
        let s = Saved { id: "AbCdEf1234".into(), secret: "s".repeat(43), key: "k".repeat(43) };
        save(&dir, &s).unwrap();
        assert_eq!(saved(&dir).unwrap().id, "AbCdEf1234");
        std::fs::write(path(&dir), r#"{"id":"../x","secret":"a","key":"b"}"#).unwrap();
        assert!(saved(&dir).is_none());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Against the Worker on this PC (gallery-worker README, `wrangler dev` with a local KV):
    /// BABEL_TEST_GALLERY=http://127.0.0.1:8799 cargo test -p imagine-tracker -- --ignored web_share_
    #[test]
    #[ignore]
    fn web_share_send_then_update_then_new_key() {
        let base = std::env::var("BABEL_TEST_GALLERY").expect("BABEL_TEST_GALLERY");
        let dir = std::env::temp_dir().join(format!("babel-web-share-live-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut locked = vec![7u8; 200];
        locked[0] = 1;
        let key = "k".repeat(43);
        let first = send_to(&base, &dir, &locked, &key).unwrap();
        let id = saved(&dir).unwrap().id;
        assert!(first["url"].as_str().unwrap().contains(&id), "{first}");
        send_to(&base, &dir, &locked, &key).unwrap();
        assert_eq!(saved(&dir).unwrap().id, id, "the same entry again");
        send_to(&base, &dir, &locked, &"j".repeat(43)).unwrap();
        assert_ne!(saved(&dir).unwrap().id, id, "a new key is a new entry");
        std::fs::remove_dir_all(&dir).ok();
    }
}
