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

    // The agent's own virtual IP (exported by agent-entrypoint.sh from
    // core.toml) goes into the HMAC-covered request body so the admin can
    // hand out only the guest keys scoped to this agent. Without it the admin
    // falls back to network-wide keys only, so say so once up front instead
    // of leaving "scoped guests cannot connect" as a mystery.
    let agent_ip = std::env::var("AGENT_VIRTUAL_IP").ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    if secrets_enabled && agent_ip.is_none() {
        tracing::warn!(
            "AGENT_VIRTUAL_IP not set; this agent will only receive network-wide guest keys (agent-scoped keys are withheld)"
        );
    }

    tracing::info!(
        "whitelist-sync-daemon starting: url={}, file={:?}, interval={}s, secrets_sync={}, agent_ip={}",
        url,
        file,
        interval_secs,
        if secrets_enabled { "on" } else { "off" },
        agent_ip.as_deref().unwrap_or("<unset>")
    );

    // 10s bounds the whole request including the response body; the connect
    // phase alone gets 2s, so a down tunnel fails fast instead of eating the
    // whole budget and stalling the 2s/4s/8s fast-retry cadence below.
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(2))
        .timeout(Duration::from_secs(10))
        .build()
        .expect("Failed to build HTTP client");

    let mut shutdown = Box::pin(tokio::signal::ctrl_c());

    // Retry cadence. Right after start the tunnel to the admin is not up yet,
    // so the first attempts fail; waiting the full interval after each
    // failure kept agents blind for guest secrets for ~50s after a restart.
    // Failures therefore back off quickly (2s, 4s, 8s, 16s, ...) capped at the
    // configured interval, so a long outage settles at today's steady-state
    // cadence instead of hammering the admin or flooding the log.
    let mut failures: u32 = 0;
    loop {
        let whitelist_reached = tokio::select! {
            _ = &mut shutdown => {
                tracing::info!("Received shutdown signal, exiting");
                break;
            }
            result = sync_once(&client, &url, &file) => match result {
                Ok(reached) => reached,
                Err(e) => {
                    tracing::error!("Sync error: {}", e);
                    true // admin answered; the error is on our side
                }
            },
        };
        let secrets_reached = if secrets_enabled {
            match secrets_sync_once(
                &client,
                secrets_url.as_deref().unwrap(),
                &secrets_file,
                sync_secret.as_deref().unwrap(),
                agent_ip.as_deref(),
            )
            .await
            {
                Ok(reached) => reached,
                Err(e) => {
                    tracing::error!("Secrets sync error: {}", e);
                    true
                }
            }
        } else {
            true
        };

        let sleep_secs = if whitelist_reached && secrets_reached {
            if failures > 0 {
                tracing::info!("Admin reachable again after {} failed attempt(s)", failures);
            }
            failures = 0;
            interval_secs
        } else {
            failures += 1;
            let which = if whitelist_reached {
                format!("secrets url {}", secrets_url.as_deref().unwrap_or(""))
            } else {
                format!("whitelist url {}", url)
            };
            let backoff =
                FAST_RETRY_BASE_SECS.saturating_mul(1u64 << failures.saturating_sub(1).min(20));
            let delay = backoff.min(interval_secs);
            // One line on the first failure and then only occasionally, so a
            // long outage does not flood the log the way a per-attempt warning
            // would (2 lines every few seconds, ~50k lines/day).
            if failures == 1 {
                tracing::warn!(
                    "Admin unreachable ({}); retrying in {}s with backoff",
                    which,
                    delay
                );
            } else if failures % STILL_DOWN_LOG_EVERY == 0 {
                tracing::warn!(
                    "Admin still unreachable after {} attempt(s) ({}); retrying every ~{}s",
                    failures,
                    which,
                    delay
                );
            }
            delay
        };
        tokio::time::sleep(Duration::from_secs(sleep_secs)).await;
    }
}

/// Delay before the first retry after a failed attempt; doubles each
/// consecutive failure, capped at WHITELIST_SYNC_INTERVAL.
const FAST_RETRY_BASE_SECS: u64 = 2;
/// While the admin is down, log one "still unreachable" line every N failed
/// attempts (at the 30s cap this is roughly every 10 minutes).
const STILL_DOWN_LOG_EVERY: u32 = 20;

/// One whitelist pull. `Ok(true)` = the admin answered (whatever the status or
/// body was); `Ok(false)` = admin unreachable, caller decides when to retry.
async fn sync_once(
    client: &reqwest::Client,
    url: &str,
    file: &std::path::Path,
) -> Result<bool, Box<dyn std::error::Error>> {
    let resp = match client.get(url).send().await {
        Ok(resp) => resp,
        Err(_) => return Ok(false),
    };
    if !resp.status().is_success() {
        tracing::warn!(
            "Admin returned non-success status: {}, keeping last whitelist",
            resp.status()
        );
        return Ok(true);
    }
    let body = resp.bytes().await?;
    match serde_json::from_slice::<serde_json::Value>(&body) {
        Ok(json) => {
            if !json.is_array() {
                tracing::warn!("Admin response is not an array, keeping last whitelist");
                return Ok(true);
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
    Ok(true)
}

#[derive(serde::Deserialize)]
struct AgentSecretsResponse {
    nonce: String,
    ciphertext: String,
}

/// One guest-secrets pull. Same reachability contract as `sync_once`:
/// `Ok(false)` = admin unreachable, everything else means the admin answered.
///
/// `agent_ip` (this agent's virtual IPv4) is placed inside the signed body;
/// the admin uses it to filter the key set. `None` sends `{}`, which the admin
/// answers with network-wide keys only.
fn secrets_request_body(agent_ip: Option<&str>) -> String {
    match agent_ip {
        Some(ip) => serde_json::json!({ "agent_ip": ip }).to_string(),
        None => "{}".to_string(),
    }
}

async fn secrets_sync_once(
    client: &reqwest::Client,
    url: &str,
    file: &std::path::Path,
    secret: &str,
    agent_ip: Option<&str>,
) -> anyhow::Result<bool> {
    let body = secrets_request_body(agent_ip);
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
        Err(_) => return Ok(false),
    };
    if !resp.status().is_success() {
        tracing::warn!(
            "Admin secrets sync returned non-success status: {}, keeping last secrets",
            resp.status()
        );
        return Ok(true);
    }

    let enc: AgentSecretsResponse = match resp.json().await {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!("Bad secrets response shape: {}, keeping last secrets", e);
            return Ok(true);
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
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The body is what the HMAC covers, so its exact bytes matter: an agent
    /// that knows its IP sends it, one that does not must send exactly `{}`
    /// (what older daemons sent, and what the admin treats as "no identity").
    #[test]
    fn test_secrets_request_body() {
        assert_eq!(secrets_request_body(Some("10.0.210.2")), r#"{"agent_ip":"10.0.210.2"}"#);
        assert_eq!(secrets_request_body(None), "{}");
    }
}
