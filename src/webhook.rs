//! Signed Wazapin group messages for the Obayito `instant` command.

use crate::api::ApiState;
use crate::config::Config;
use crate::error::{Error, Result};
use crate::wazapin::WazapinConfig;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use base64::{engine::general_purpose::STANDARD, Engine};
use chrono::Utc;
use ring::hmac;
use tracing::warn;

#[derive(Clone)]
pub struct InstantWebhook {
    cfg: WazapinConfig,
    account_code: String,
    signing_key: hmac::Key,
}

impl InstantWebhook {
    pub fn from_env(cfg: &Config) -> Result<Option<Self>> {
        let Some(wazapin) = cfg.wazapin.clone().filter(|w| w.enabled_for_instant()) else {
            return Ok(None);
        };
        let Ok(secret) = std::env::var("WAZAPIN_WEBHOOK_SECRET") else {
            return Ok(None);
        };
        let secret = secret.trim();
        if secret.is_empty() {
            return Ok(None);
        }
        let key = secret
            .strip_prefix("whsec_")
            .and_then(|encoded| STANDARD.decode(encoded).ok())
            .filter(|bytes| !bytes.is_empty())
            .ok_or_else(|| Error::Config("invalid WAZAPIN_WEBHOOK_SECRET".into()))?;
        Ok(Some(Self {
            cfg: wazapin,
            account_code: cfg
                .account_code
                .as_deref()
                .unwrap_or("default")
                .trim()
                .into(),
            signing_key: hmac::Key::new(hmac::HMAC_SHA256, &key),
        }))
    }
}

#[derive(serde::Deserialize)]
struct GroupMessage {
    #[serde(rename = "_event_type")]
    event_type: String,
    chat_id: String,
    channel_id: String,
    direction: String,
    msg_type: String,
    body: Option<String>,
}

impl GroupMessage {
    fn is_instant_command(&self, cfg: &WazapinConfig) -> bool {
        self.event_type == "message.group"
            && self.chat_id == cfg.group_jid
            && self.chat_id.ends_with("@g.us")
            && self.channel_id == cfg.channel_id
            && self.direction == "inbound"
            && self.msg_type == "text"
            && self
                .body
                .as_deref()
                .is_some_and(|body| body.trim().eq_ignore_ascii_case("instant"))
    }
}

pub async fn wazapin_webhook(
    State(st): State<ApiState>,
    headers: HeaderMap,
    body: Bytes,
) -> StatusCode {
    let Some(settings) = st.instant_webhook else {
        return StatusCode::NOT_FOUND;
    };
    if !valid_signature(
        &settings.signing_key,
        &headers,
        &body,
        Utc::now().timestamp(),
    ) {
        return StatusCode::UNAUTHORIZED;
    }
    let Ok(message) = serde_json::from_slice::<GroupMessage>(&body) else {
        return StatusCode::NO_CONTENT;
    };
    if message.is_instant_command(&settings.cfg) {
        tokio::spawn(async move {
            if let Err(error) =
                crate::obayito_instant::send_today(&st.pool, &settings.account_code, settings.cfg)
                    .await
            {
                warn!(%error, "Obayito instant command failed");
            }
        });
    }
    StatusCode::NO_CONTENT
}

fn valid_signature(key: &hmac::Key, headers: &HeaderMap, body: &[u8], now: i64) -> bool {
    let header = |name| headers.get(name).and_then(|value| value.to_str().ok());
    let (Some(id), Some(timestamp), Some(signature)) = (
        header("svix-id"),
        header("svix-timestamp"),
        header("svix-signature"),
    ) else {
        return false;
    };
    let Ok(seconds) = timestamp.parse::<i64>() else {
        return false;
    };
    if seconds.abs_diff(now) > 300 {
        return false;
    }

    let mut signed = format!("{id}.{timestamp}.").into_bytes();
    signed.extend_from_slice(body);
    signature
        .split_ascii_whitespace()
        .filter_map(|value| value.strip_prefix("v1,"))
        .filter_map(|value| STANDARD.decode(value).ok())
        .any(|tag| hmac::verify(key, &signed, &tag).is_ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instant_requires_the_configured_group_and_channel() {
        let cfg = WazapinConfig {
            base_url: String::new(),
            api_key: String::new(),
            channel_id: "test-channel".into(),
            group_jid: "123@g.us".into(),
            org_slug: None,
            notify_instant: true,
            notify_cancel: false,
            notify_batch: false,
            mention_all: false,
        };
        let mut message: GroupMessage = serde_json::from_value(serde_json::json!({
            "_event_type": "message.group",
            "chat_id": "123@g.us",
            "channel_id": "test-channel",
            "direction": "inbound",
            "msg_type": "text",
            "body": " Instant "
        }))
        .unwrap();
        assert!(message.is_instant_command(&cfg));

        message.chat_id = "999@g.us".into();
        assert!(!message.is_instant_command(&cfg));
        message.chat_id = cfg.group_jid.clone();
        message.channel_id = "other-channel".into();
        assert!(!message.is_instant_command(&cfg));
        message.channel_id = cfg.channel_id.clone();
        message.direction = "outbound".into();
        assert!(!message.is_instant_command(&cfg));
        message.direction = "inbound".into();
        message.event_type = "message.new".into();
        assert!(!message.is_instant_command(&cfg));
    }

    #[test]
    fn validates_signature_over_raw_body_and_timestamp() {
        let key = hmac::Key::new(hmac::HMAC_SHA256, b"test key");
        let body = br#"{"body":"instant"}"#;
        let mut signed = b"msg_test.1000.".to_vec();
        signed.extend_from_slice(body);
        let signature = STANDARD.encode(hmac::sign(&key, &signed).as_ref());
        let mut headers = HeaderMap::new();
        headers.insert("svix-id", "msg_test".parse().unwrap());
        headers.insert("svix-timestamp", "1000".parse().unwrap());
        headers.insert("svix-signature", format!("v1,{signature}").parse().unwrap());

        assert!(valid_signature(&key, &headers, body, 1000));
        assert!(!valid_signature(&key, &headers, b"tampered", 1000));
        assert!(!valid_signature(&key, &headers, body, 1301));
        headers.remove("svix-signature");
        assert!(!valid_signature(&key, &headers, body, 1000));
    }
}
