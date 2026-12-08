//! Files, both ways. Discord's are put at the community's files host (files/1.0,
//! the community's own DID) sealed as a member's app seals one (AES-256-GCM, the
//! key in the post), and carried by the post as a member's would be. A Wyvrn
//! post's are fetched from where it says and opened with the key it gives, to be
//! attached on Discord.

use std::time::Duration;

use serde_json::{json, Value};

use crate::bridge::Bridge;

pub const FILES: &str = "https://wyvrn.app/files/1.0/";

/// A file sealed as wyvrn-chat seals one: its ciphertext, and `ciphering`.
pub fn seal(plain: &[u8]) -> (Vec<u8>, Value) {
    use aes_gcm::aead::{AeadCore, AeadInPlace, KeyInit, OsRng};
    let key = aes_gcm::Aes256Gcm::generate_key(OsRng);
    let nonce = aes_gcm::Aes256Gcm::generate_nonce(OsRng);
    let cipher = aes_gcm::Aes256Gcm::new(&key);
    let mut buffer = plain.to_vec();
    let tag = cipher.encrypt_in_place_detached(&nonce, b"", &mut buffer).expect("AES-GCM takes any length a file has");
    let hex = |bytes: &[u8]| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
    (buffer, json!({ "algorithm": "aes-256-gcm", "parameters": { "key": hex(&key), "iv": hex(&nonce), "tag": hex(&tag) } }))
}

/// A file sealed so, opened with its `ciphering`; as it is with none.
pub fn open(sealed: Vec<u8>, ciphering: &Value) -> Option<Vec<u8>> {
    use aes_gcm::aead::{Aead, KeyInit};
    if ciphering.is_null() {
        return Some(sealed);
    }
    if ciphering["algorithm"] != "aes-256-gcm" {
        return None;
    }
    let hex = |name: &str| -> Option<Vec<u8>> {
        let text = ciphering["parameters"][name].as_str()?;
        (0..text.len()).step_by(2).map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok()).collect()
    };
    let (key, iv, tag) = (hex("key")?, hex("iv")?, hex("tag")?);
    if key.len() != 32 || iv.len() != 12 || tag.len() != 16 {
        return None;
    }
    let cipher = aes_gcm::Aes256Gcm::new_from_slice(&key).ok()?;
    let mut whole = sealed;
    whole.extend_from_slice(&tag);
    cipher.decrypt(aes_gcm::Nonce::from_slice(&iv), whole.as_slice()).ok()
}

/// An http client for files: a long wait, no more.
pub fn client() -> reqwest::Client {
    reqwest::Client::builder().timeout(Duration::from_secs(120)).user_agent("wyvrn-discord-bridge").build().unwrap_or_default()
}

/// The bytes at `url`, named by someone else (a member's post), if there are at
/// most `most` of them: https only, at public addresses only (`wyvrn_service::
/// guard`), following no redirect. Whoever posts the link could otherwise have
/// the bridge fetch from its own network and post the answer on Discord for them
/// to read (security review 2026-12, HOST-4).
pub async fn fetch_public(url: &str, most: u64) -> anyhow::Result<Option<(Vec<u8>, Option<String>)>> {
    static GUARDED: std::sync::LazyLock<reqwest::Client> = std::sync::LazyLock::new(|| {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(120))
            .user_agent("wyvrn-discord-bridge")
            .dns_resolver(std::sync::Arc::new(wyvrn_service::guard::Guard::new(&[])))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_default()
    });
    // (The guard's check looks up a name, and an address written as itself.)
    let checked = wyvrn_service::guard::Guard::new(&[]).check(url, &["https"]).await.map_err(|why| anyhow::anyhow!("{why}"))?;
    fetch(&GUARDED, checked.as_str(), most).await
}

/// The bytes at `url` (http or https), if there are at most `most` of them.
pub async fn fetch(http: &reqwest::Client, url: &str, most: u64) -> anyhow::Result<Option<(Vec<u8>, Option<String>)>> {
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return Ok(None);
    }
    let response = http.get(url).send().await.map_err(|e| anyhow::anyhow!("{}", e.without_url()))?;
    if !response.status().is_success() {
        anyhow::bail!("fetching a file: {}", response.status());
    }
    if response.content_length().is_some_and(|length| length > most) {
        return Ok(None);
    }
    let media_type = response.headers().get(reqwest::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).map(|v| v.split(';').next().unwrap_or(v).trim().to_string());
    let mut bytes = Vec::new();
    let mut response = response;
    while let Some(chunk) = response.chunk().await.map_err(|e| anyhow::anyhow!("{}", e.without_url()))? {
        bytes.extend_from_slice(&chunk);
        if bytes.len() as u64 > most {
            return Ok(None);
        }
    }
    Ok(Some((bytes, media_type)))
}

/// A file put at a community's files host: its attachment (as a member's app
/// sends one) and its media item, with a picture's `width` and `height` where
/// they are known.
pub struct Kept {
    pub attachment: Value,
    pub item: Value,
}

impl Bridge {
    /// Puts `plain` at `community`'s files host, sealed: what a post carries it by.
    pub async fn keep_file(&self, community: &str, name: &str, media_type: &str, plain: &[u8], size: Option<(u64, u64)>) -> anyhow::Result<Kept> {
        let name: String = name.chars().filter(|c| *c != '/' && *c != '\\').take(120).collect();
        let name = if name.trim().is_empty() { "file".to_string() } else { name };
        let (sealed, ciphering) = seal(plain);
        let hash = wyvrn_files::hash::of_bytes(&sealed);
        let granted = self.ask(community, &format!("{FILES}upload"), json!({ "name": name, "media_type": media_type, "byte_count": sealed.len(), "hash": hash })).await?;
        let (Some(file), Some(upload_url)) = (granted["file"].as_str(), granted["upload_url"].as_str()) else { anyhow::bail!("the community gave no upload") };
        let chunk = granted["chunk_bytes"].as_u64().filter(|c| *c > 0).unwrap_or(1024 * 1024) as usize;
        let mut offset = granted["offset"].as_u64().unwrap_or(0) as usize;
        while offset < sealed.len() {
            let end = (offset + chunk).min(sealed.len());
            let answer = self.http.put(upload_url).header("Upload-Offset", offset.to_string()).body(sealed[offset..end].to_vec()).send().await.map_err(|e| anyhow::anyhow!("{}", e.without_url()))?;
            let held = answer.headers().get("Upload-Offset").and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<usize>().ok());
            // (Refused at that offset, it says where to go on from.)
            match (answer.status().as_u16(), held) {
                (200 | 204, Some(held)) if held > offset => offset = held,
                (409, Some(held)) if held != offset => offset = held,
                (status, _) => anyhow::bail!("putting a file: {status}"),
            }
        }
        let done = self.ask(community, &format!("{FILES}complete"), json!({ "file": file })).await?;
        let url = done["url"].as_str().ok_or_else(|| anyhow::anyhow!("the community kept no file"))?;
        // Where the community keeps its files: what of a post is fetched as its own.
        if let Some((place, _)) = url.rsplit_once('/') {
            self.own_files.lock().unwrap_or_else(|p| p.into_inner()).insert(community.to_string(), format!("{place}/"));
        }
        let id = uuid::Uuid::new_v4().to_string();
        let attachment = json!({ "id": id, "media_type": media_type, "filename": name, "byte_count": sealed.len(), "data": { "links": [url], "hash": done["hash"].as_str().unwrap_or(&hash) } });
        let mut item = json!({ "attachment": id, "ciphering": ciphering });
        if let Some((width, height)) = size.filter(|(w, h)| *w > 0 && *h > 0) {
            item["width"] = json!(width);
            item["height"] = json!(height);
        }
        Ok(Kept { attachment, item })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_link_someone_posts_is_fetched_only_out_on_the_internet() {
        // Security review 2026-12, HOST-4: a member's attachment link was fetched
        // wherever it went, and what came back posted on Discord.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut asked = [0u8; 4096];
                let _ = socket.read(&mut asked).await;
                let _ = socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nsecret").await;
            }
        });
        // Reached as any file is (the community's own): there.
        assert!(fetch(&client(), &format!("http://127.0.0.1:{port}/f/x"), 100).await.unwrap().is_some());
        for link in [format!("http://127.0.0.1:{port}/f/x"), format!("https://127.0.0.1:{port}/f/x"), format!("https://localhost:{port}/f/x"), "https://169.254.169.254/latest".to_string(), "https://[::1]/x".to_string()] {
            assert!(fetch_public(&link, 100).await.is_err(), "{link}");
        }
    }

    #[test]
    fn a_sealed_file_opens_with_its_key_alone() {
        let (sealed, ciphering) = seal(b"hello");
        assert_ne!(sealed, b"hello");
        assert_eq!(open(sealed.clone(), &ciphering).as_deref(), Some(&b"hello"[..]));
        let (_, other) = seal(b"hello");
        assert_eq!(open(sealed, &other), None);
        assert_eq!(open(b"plain".to_vec(), &Value::Null).as_deref(), Some(&b"plain"[..]));
    }
}
