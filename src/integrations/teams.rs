//! Microsoft Teams integration (Teams → hub and hub → Teams).
//!
//! * **Outgoing webhook** (Teams → hub): users @mention the webhook in a
//!   channel; Teams POSTs the activity to `/integrations/teams/outgoing`, signed
//!   with `Authorization: HMAC <base64(HMAC-SHA256(body, base64decode(secret)))>`.
//!   Teams waits at most 5 s, so the hub acknowledges immediately and posts the
//!   orchestrated result back through the incoming webhook.
//! * **Incoming webhook / Workflows URL** (hub → Teams): results are posted as
//!   Adaptive Cards.

use anyhow::{Context, Result};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use hmac::{Hmac, Mac};
use serde_json::{json, Value};
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;

/// Verify the HMAC Teams puts on outgoing-webhook requests (constant time).
pub fn verify_outgoing(secret_b64: &str, body: &[u8], auth_header: Option<&str>) -> bool {
    let Some(h) = auth_header else { return false };
    let Some(sig_b64) = h.trim().strip_prefix("HMAC ") else { return false };
    let Ok(key) = B64.decode(secret_b64.trim()) else { return false };
    let Ok(sig) = B64.decode(sig_b64.trim()) else { return false };
    let Ok(mut mac) = HmacSha256::new_from_slice(&key) else { return false };
    mac.update(body);
    mac.verify_slice(&sig).is_ok()
}

/// Compute the signature (used by tests and local tooling).
pub fn sign(secret_b64: &str, body: &[u8]) -> Result<String> {
    let key = B64.decode(secret_b64.trim())?;
    let mut mac = HmacSha256::new_from_slice(&key)?;
    mac.update(body);
    Ok(format!("HMAC {}", B64.encode(mac.finalize().into_bytes())))
}

/// Text of a Teams activity without the `<at>bot</at>` mention and HTML.
pub fn activity_text(activity: &Value) -> String {
    let raw = activity.get("text").and_then(Value::as_str).unwrap_or("");
    let no_at = regex::Regex::new(r"(?s)<at>.*?</at>").unwrap().replace_all(raw, "");
    let no_tags = regex::Regex::new(r"<[^>]+>").unwrap().replace_all(&no_at, " ");
    let decoded = no_tags.replace("&nbsp;", " ").replace("&amp;", "&").replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"");
    decoded.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn sender_name(activity: &Value) -> String {
    activity.pointer("/from/name").and_then(Value::as_str).unwrap_or("Teams user").to_string()
}

/// Synchronous reply to an outgoing webhook call.
pub fn reply(text: &str) -> Value {
    json!({"type": "message", "text": text})
}

/// Adaptive Card message for an incoming webhook / Workflows trigger.
pub fn adaptive_card(title: &str, markdown: &str, facts: &[(&str, String)]) -> Value {
    let body_text: String = markdown.chars().take(20_000).collect();
    let mut body = vec![
        json!({"type": "TextBlock", "text": title, "weight": "Bolder", "size": "Medium", "wrap": true}),
    ];
    if !facts.is_empty() {
        body.push(json!({
            "type": "FactSet",
            "facts": facts.iter().map(|(k, v)| json!({"title": k, "value": v})).collect::<Vec<_>>()
        }));
    }
    body.push(json!({"type": "TextBlock", "text": body_text, "wrap": true}));
    json!({
        "type": "message",
        "attachments": [{
            "contentType": "application/vnd.microsoft.card.adaptive",
            "contentUrl": null,
            "content": {
                "$schema": "http://adaptivecards.io/schemas/adaptive-card.json",
                "type": "AdaptiveCard",
                "version": "1.4",
                "body": body
            }
        }]
    })
}

pub async fn notify(client: &reqwest::Client, webhook_url: &str, card: &Value) -> Result<()> {
    let r = client.post(webhook_url).json(card).send().await.context("posting to Teams webhook")?;
    if !r.status().is_success() {
        anyhow::bail!("Teams webhook returned {}: {}", r.status(), r.text().await.unwrap_or_default());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hmac_roundtrip_and_tamper() {
        let secret = B64.encode(b"super-secret-key-material");
        let body = br#"{"type":"message","text":"<at>Hub</at> do it"}"#;
        let sig = sign(&secret, body).unwrap();
        assert!(verify_outgoing(&secret, body, Some(&sig)));
        assert!(!verify_outgoing(&secret, b"tampered", Some(&sig)));
        assert!(!verify_outgoing(&secret, body, None));
        assert!(!verify_outgoing(&secret, body, Some("Bearer x")));
    }

    #[test]
    fn strips_mentions_and_html() {
        let a = json!({"text": "<at>Kiro Hub</at>&nbsp;review <b>PR</b> 42 &amp; notify", "from": {"name": "An"}});
        assert_eq!(activity_text(&a), "review PR 42 & notify");
        assert_eq!(sender_name(&a), "An");
    }

    #[test]
    fn card_shape() {
        let c = adaptive_card("Done", "**ok**", &[("Agent", "kiro".into())]);
        assert_eq!(c["attachments"][0]["content"]["type"], "AdaptiveCard");
        assert_eq!(c["attachments"][0]["content"]["body"][1]["facts"][0]["value"], "kiro");
    }
}
