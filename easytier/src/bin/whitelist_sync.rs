use std::path::PathBuf;
use std::time::Duration;

use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};

type HmacSha256 = Hmac<Sha256>;

const SYNC_KEY_INFO: &[u8] = b"agent-secrets-sync";

fn from_hex(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
        .collect()
}

fn derive_sync_key(secret: &str) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(secret.as_bytes());
    h.update(SYNC_KEY_INFO);
    h.finalize().into()
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt::init();

    let url = std::env::var("WHITELIST_SYNC_URL")
        .expect("WHITELIST_SYNC_URL environment variable is not set");
    let file = PathBuf::from(
        std::env::var("IP_WHITELIST_FILE")
            .unwrap_or_else(|_| "/tmp/ip_whitelist.json".into()),
    );
    let interval_secs: u64 = std::env::var("WHITELIST_SYNC_INTERVAL")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(30);

    // Optional guest-secrets sync: pulls the encrypted secret set from the
    // admin and writes it for the core's EXTRA_SECRETS_FILE loader.
    let secrets_url = std::env::var("SECRETS_SYNC_URL").ok();
    let secrets_file = PathBuf::from(
        std::env::var("EXTRA_SECRETS_FILE")
            .unwrap_or_else(|_| "/tmp/network_secrets.json".into()),
    );
    let sync_secret = std::env::var("AGENT_SYNC_SECRET")
        .ok()
        .or_else(|| std::env::var("TRAFFIC_REPORT_SECRET").ok());
    if secrets_url.is_some() && sync_secret.as_deref().unwrap_or("").is_empty() {
        tracing::error!("SECRETS_SYNC_URL set but AGENT_SYNC_SECRET/TRAFFIC_REPORT_SECRET missing; secrets sync disabled");
    }
    let secrets_enabled =
        secrets_url.is_some() && sync_secret.as_deref().map(|s| !s.is_empty()).unwrap_or(false);

    tracing::info!(
        "whitelist-sync-daemon starting: url={}, file={:?}, interval={}s, secrets_sync={}",
        url,
        file,
        interval_secs,
        if secrets_enabled { "on" } else { "off" }
    );

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .expect("Failed to build HTTP client");

    let mut shutdown = Box::pin(tokio::signal::ctrl_c());

    loop {
        tokio::select! {
            _ = &mut shutdown => {
                tracing::info!("Received shutdown signal, exiting");
                break;
            }
            result = sync_once(&client, &url, &file) => {
                if let Err(e) = result {
                    tracing::error!("Sync error: {}", e);
                }
            }
        }
        if secrets_enabled {
            if let Err(e) = secrets_sync_once(
                &client,
                secrets_url.as_deref().unwrap(),
                &secrets_file,
                sync_secret.as_deref().unwrap(),
            )
            .await
            {
                tracing::error!("Secrets sync error: {}", e);
            }
        }
        tokio::time::sleep(Duration::from_secs(interval_secs)).await;
    }
}

async fn sync_once(
    client: &reqwest::Client,
    url: &str,
    file: &std::path::Path,
) -> Result<(), Box<dyn std::error::Error>> {
    match client.get(url).send().await {
        Ok(resp) => {
            if !resp.status().is_success() {
                tracing::warn!(
                    "Admin returned non-success status: {}, keeping last whitelist",
                    resp.status()
                );
                return Ok(());
            }
            let body = resp.bytes().await?;
            match serde_json::from_slice::<serde_json::Value>(&body) {
                Ok(json) => {
                    if !json.is_array() {
                        tracing::warn!(
                            "Admin response is not an array, keeping last whitelist"
                        );
                        return Ok(());
                    }
                    let tmp = file.with_extension("json.tmp");
                    let content = serde_json::to_string_pretty(&json)?;
                    tokio::fs::write(&tmp, content).await?;
                    tokio::fs::rename(&tmp, file).await?;
                    tracing::info!(
                        "Whitelist synced: {} entries",
                        json.as_array().map(|a| a.len()).unwrap_or(0)
                    );
                }
                Err(e) => {
                    tracing::warn!(
                        "Failed to parse admin JSON response: {}, keeping last whitelist",
                        e
                    );
                }
            }
        }
        Err(e) => {
            tracing::warn!(
                "Failed to reach admin at {}: {}, keeping last whitelist",
                url,
                e
            );
        }
    }
    Ok(())
}

#[derive(serde::Deserialize)]
struct AgentSecretsResponse {
    nonce: String,
    ciphertext: String,
}

async fn secrets_sync_once(
    client: &reqwest::Client,
    url: &str,
    file: &std::path::Path,
    secret: &str,
) -> anyhow::Result<()> {
    let body = "{}";
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes())?;
    mac.update(body.as_bytes());
    let sig: String = mac
        .finalize()
        .into_bytes()
        .iter()
        .map(|b| format!("{:02x}", b))
        .collect();

    let resp = match client
        .post(url)
        .header("X-Report-Sig", sig)
        .body(body)
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("Failed to reach admin at {}: {}, keeping last secrets", url, e);
            return Ok(());
        }
    };
    if !resp.status().is_success() {
        tracing::warn!(
            "Admin secrets sync returned non-success status: {}, keeping last secrets",
            resp.status()
        );
        return Ok(());
    }

    let enc: AgentSecretsResponse = match resp.json().await {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!("Bad secrets response shape: {}, keeping last secrets", e);
            return Ok(());
        }
    };

    let nonce_bytes = match from_hex(&enc.nonce) {
        Some(b) if b.len() == 12 => b,
        _ => anyhow::bail!("invalid nonce hex"),
    };
    let mut ct = from_hex(&enc.ciphertext).ok_or_else(|| anyhow::anyhow!("invalid ciphertext hex"))?;
    if ct.len() < 16 {
        anyhow::bail!("ciphertext too short");
    }

    use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM};
    let mut nonce_arr = [0u8; 12];
    nonce_arr.copy_from_slice(&nonce_bytes);
    let key = LessSafeKey::new(
        UnboundKey::new(&AES_256_GCM, &derive_sync_key(secret))
            .map_err(|_| anyhow::anyhow!("AES key init failed"))?,
    );
    let plaintext = key
        .open_in_place(
            Nonce::assume_unique_for_key(nonce_arr),
            Aad::empty(),
            &mut ct,
        )
        .map_err(|_| anyhow::anyhow!("decrypt secrets failed (bad key or tampered response)"))?;

    let json: serde_json::Value = serde_json::from_slice(plaintext)?;
    if !json.is_array() {
        anyhow::bail!("decrypted secrets payload is not an array");
    }

    let count = json.as_array().map(|a| a.len()).unwrap_or(0);
    let tmp = file.with_extension("json.tmp");
    tokio::fs::write(&tmp, serde_json::to_string_pretty(&json)?).await?;
    tokio::fs::rename(&tmp, file).await?;
    tracing::info!("Secrets synced: {} active entries", count);
    Ok(())
}
