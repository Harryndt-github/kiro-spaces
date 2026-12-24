//! The assistant: one chat (typed or spoken) in front of everything. Each
//! message is routed to a direct reply, an Autopilot run (work in a web app:
//! open, sign in, search, fill in, read data) or an orchestrated task (writing,
//! code, analysis by the agents). The routing agent is the Autopilot brain
//! (Copilot, Kiro, Claude, ...); without one, a keyword heuristic decides.

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const ROUTER_SYSTEM: &str = r#"You are the front desk of OrchestraAI, an assistant that gets work done for the user.
Decide what to do with the user's latest message and reply with ONE JSON object, nothing else:
- {"mode":"reply","text":"..."} for greetings, small talk, or a question you can answer right away from general knowledge.
- {"mode":"autopilot","task":"...","start_url":"https://... or null","say":"..."} when the work needs operating a website or web app: open a page, sign in, search, fill in or submit a form, buy, book, read data shown on a site, check a dashboard. Write "task" as a complete instruction for a browser agent, with every detail the user gave. Set start_url when the site is known.
- {"mode":"orchestrate","task":"...","say":"..."} for work that agents do with text, code or files: write, summarise, translate, plan, review code, analyse, research.
"say" is one short sentence telling the user what you are starting. Use the language the user writes in."#;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum Route {
    Reply { text: String },
    Autopilot { task: String, #[serde(default)] start_url: Option<String>, #[serde(default)] say: Option<String> },
    Orchestrate { task: String, #[serde(default)] say: Option<String> },
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Turn {
    pub role: String,
    pub text: String,
}

/// The router prompt: recent turns, then the new message.
pub fn router_prompt(message: &str, history: &[Turn]) -> String {
    let mut p = String::new();
    let recent = &history[history.len().saturating_sub(6)..];
    if !recent.is_empty() {
        p.push_str("Conversation so far:\n");
        for t in recent {
            let text: String = t.text.chars().take(600).collect();
            p.push_str(&format!("{}: {}\n", if t.role == "user" { "User" } else { "Assistant" }, text));
        }
        p.push('\n');
    }
    p.push_str(&format!("User's latest message:\n{message}\n\nReply with the JSON object only."));
    p
}

/// Parse the router's reply; `None` when it is not a usable route.
pub fn parse_route(reply: &str) -> Option<Route> {
    let v: Value = crate::orchestrator::sentie::parse_json_loose(reply).ok()?;
    let mut r: Route = serde_json::from_value(v).ok()?;
    match &mut r {
        Route::Reply { text } if text.trim().is_empty() => return None,
        Route::Autopilot { task, start_url, .. } => {
            if task.trim().is_empty() {
                return None;
            }
            if start_url.as_deref().is_some_and(|u| u.trim().is_empty() || u == "null") {
                *start_url = None;
            }
        }
        Route::Orchestrate { task, .. } if task.trim().is_empty() => return None,
        _ => {}
    }
    Some(r)
}

fn first_url(text: &str) -> Option<String> {
    regex::Regex::new(r#"https?://[^\s<>"')]+"#).unwrap().find(text).map(|m| m.as_str().trim_end_matches(['.', ',']).to_string())
}

/// Without a routing agent: web-app words or a link → Autopilot, else orchestrate.
pub fn heuristic_route(message: &str) -> Route {
    let m = message.to_lowercase();
    let url = first_url(message);
    let web = regex::Regex::new(
        r"\b(open|go to|visit|log ?in|sign ?in|website|web ?site|browser|click|fill|submit|book|order|buy|checkout|search on|dashboard|portal|crm|jira|sharepoint|outlook|gmail)\b|mở |truy cập|vào trang|trang web|đăng nhập|điền|bấm|nhấn|đặt hàng|đặt vé|mua |tra cứu|cổng thông tin",
    )
    .unwrap();
    if url.is_some() || web.is_match(&m) {
        Route::Autopilot { task: message.trim().to_string(), start_url: url, say: None }
    } else {
        Route::Orchestrate { task: message.trim().to_string(), say: None }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_routes_and_falls_back() {
        assert_eq!(parse_route(r#"Sure: {"mode":"reply","text":"Xin chào!"}"#), Some(Route::Reply { text: "Xin chào!".into() }));
        assert_eq!(
            parse_route(r#"{"mode":"autopilot","task":"Find X","start_url":null,"say":"On it"}"#),
            Some(Route::Autopilot { task: "Find X".into(), start_url: None, say: Some("On it".into()) })
        );
        assert!(parse_route(r#"{"mode":"orchestrate","task":""}"#).is_none());
        assert!(parse_route("no json here").is_none());

        assert!(matches!(heuristic_route("Mở trang CRM và tìm khách hàng Acme"), Route::Autopilot { .. }));
        match heuristic_route("check https://shop.example.com/p/1, is it in stock?") {
            Route::Autopilot { start_url, .. } => assert_eq!(start_url.as_deref(), Some("https://shop.example.com/p/1")),
            r => panic!("{r:?}"),
        }
        assert!(matches!(heuristic_route("Viết email cảm ơn khách hàng"), Route::Orchestrate { .. }));
        assert!(router_prompt("hi", &[Turn { role: "user".into(), text: "before".into() }]).contains("User: before"));
    }
}
