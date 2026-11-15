use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{oneshot, watch};

static NEXT_REQUEST_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChoiceOption {
    pub label: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ParsedAskChoice {
    pub question: String,
    pub options: Vec<ChoiceOption>,
}

pub fn parse_ask_choice_args(args: &Value) -> Result<ParsedAskChoice, String> {
    let question = args
        .get("question")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "ask_choice requires a non-empty 'question' string".to_string())?
        .to_string();

    let raw_options = args
        .get("options")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "ask_choice requires an 'options' array".to_string())?;

    if !(2..=6).contains(&raw_options.len()) {
        return Err(format!(
            "ask_choice requires between 2 and 6 options (got {})",
            raw_options.len()
        ));
    }

    let mut options = Vec::with_capacity(raw_options.len());
    let mut seen_labels = HashSet::with_capacity(raw_options.len());

    for (idx, item) in raw_options.iter().enumerate() {
        let option = match item {
            Value::String(s) => {
                let label = s.trim();
                if label.is_empty() {
                    return Err(format!("Option {} has an empty label", idx + 1));
                }
                ChoiceOption {
                    label: label.to_string(),
                    description: String::new(),
                }
            }
            Value::Object(obj) => {
                let raw_label = obj
                    .get("label")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| obj.get("title").and_then(|v| v.as_str()));

                let label = raw_label
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        format!("Option {} must have a non-empty 'label' string", idx + 1)
                    })?;

                let description = obj
                    .get("description")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .unwrap_or("")
                    .to_string();

                ChoiceOption {
                    label: label.to_string(),
                    description,
                }
            }
            _ => {
                return Err(format!(
                    "Option {} must be a string or an object with 'label'",
                    idx + 1
                ));
            }
        };

        let normalized = option.label.to_lowercase();
        if !seen_labels.insert(normalized) {
            return Err(format!("Duplicate option label: '{}'", option.label));
        }

        options.push(option);
    }

    Ok(ParsedAskChoice { question, options })
}

#[derive(Debug)]
struct PendingChoice {
    id: u64,
    sender: oneshot::Sender<String>,
    #[allow(dead_code)]
    valid_labels: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct ChoiceRegistry {
    inner: Arc<Mutex<HashMap<(String, String), PendingChoice>>>,
}

impl ChoiceRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    fn register(
        &self,
        chat_id: &str,
        tool_call_id: &str,
        valid_labels: Vec<String>,
    ) -> (oneshot::Receiver<String>, PendingChoiceGuard) {
        let id = NEXT_REQUEST_ID.fetch_add(1, Ordering::Relaxed);
        let (sender, receiver) = oneshot::channel();
        let key = (chat_id.to_string(), tool_call_id.to_string());

        {
            let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            map.insert(
                key.clone(),
                PendingChoice {
                    id,
                    sender,
                    valid_labels,
                },
            );
        }

        let guard = PendingChoiceGuard {
            registry: self.clone(),
            key,
            id,
            active: true,
        };

        (receiver, guard)
    }

    fn remove_if_matching(&self, key: &(String, String), id: u64) {
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get(key) {
            if entry.id == id {
                map.remove(key);
            }
        }
    }

    pub fn submit_choice(
        &self,
        chat_id: &str,
        tool_call_id: &str,
        selection: &str,
    ) -> Result<String, String> {
        let trimmed = selection.trim();
        if trimmed.is_empty() {
            return Err("Choice selection cannot be empty".to_string());
        }

        let pending = {
            let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            map.remove(&(chat_id.to_string(), tool_call_id.to_string()))
        };

        let Some(pending) = pending else {
            return Err("Choice request is no longer active".to_string());
        };

        if pending.sender.send(trimmed.to_string()).is_err() {
            return Err("Choice request is no longer active".to_string());
        }

        Ok(trimmed.to_string())
    }

    pub fn cancel_chat(&self, chat_id: &str) {
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|(c, _), _| c != chat_id);
    }

    #[allow(dead_code)]
    pub fn has_pending(&self, chat_id: &str, tool_call_id: &str) -> bool {
        let map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        map.contains_key(&(chat_id.to_string(), tool_call_id.to_string()))
    }
}

struct PendingChoiceGuard {
    registry: ChoiceRegistry,
    key: (String, String),
    id: u64,
    active: bool,
}

impl PendingChoiceGuard {
    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for PendingChoiceGuard {
    fn drop(&mut self) {
        if self.active {
            self.registry.remove_if_matching(&self.key, self.id);
        }
    }
}

async fn wait_for_signal(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow() {
            return;
        }
    }
    // Keep branch pending if the sender is dropped so normal execution is not cancelled/steered.
    std::future::pending::<()>().await;
}

pub async fn exec_ask_choice(
    registry: &ChoiceRegistry,
    chat_id: &str,
    tool_call_id: &str,
    args: &Value,
    mut cancel_rx: watch::Receiver<bool>,
    mut steer_rx: watch::Receiver<bool>,
) -> Result<(String, bool), String> {
    let parsed = parse_ask_choice_args(args)?;

    if *cancel_rx.borrow() {
        return Err("[Stopped by user]".to_string());
    }
    if *steer_rx.borrow() {
        return Ok((
            "[User sent a custom message instead of clicking an option]".to_string(),
            false,
        ));
    }

    let valid_labels = parsed.options.iter().map(|o| o.label.clone()).collect();
    let (rx, mut guard) = registry.register(chat_id, tool_call_id, valid_labels);

    tokio::select! {
        biased;
        _ = wait_for_signal(&mut cancel_rx) => {
            Err("[Stopped by user]".to_string())
        }
        _ = wait_for_signal(&mut steer_rx) => {
            Ok((
                "[User sent a custom message instead of clicking an option]".to_string(),
                false,
            ))
        }
        res = rx => {
            guard.disarm();
            match res {
                Ok(choice) => Ok((format!("Selected: {choice}"), false)),
                Err(_) => Err("[Choice cancelled]".to_string()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_args() -> Value {
        json!({
            "question": "Which database should we use?",
            "options": [
                { "label": "SQLite", "description": "Embedded single-file DB" },
                { "label": "PostgreSQL" }
            ]
        })
    }

    #[test]
    fn parse_valid_object_title_and_string_options() {
        let args = json!({
            "question": "  Choose deployment target  ",
            "options": [
                { "label": "  Local  ", "description": "  Run on localhost  " },
                { "title": "Staging" },
                "Production"
            ]
        });

        let parsed = parse_ask_choice_args(&args).expect("should parse valid args");
        assert_eq!(parsed.question, "Choose deployment target");
        assert_eq!(
            parsed.options,
            vec![
                ChoiceOption {
                    label: "Local".to_string(),
                    description: "Run on localhost".to_string(),
                },
                ChoiceOption {
                    label: "Staging".to_string(),
                    description: String::new(),
                },
                ChoiceOption {
                    label: "Production".to_string(),
                    description: String::new(),
                },
            ]
        );

        let serialized = serde_json::to_value(&parsed.options[1]).unwrap();
        assert!(serialized.get("description").is_none());
    }

    #[test]
    fn parse_rejects_invalid_question() {
        assert!(parse_ask_choice_args(&json!({
            "options": ["A", "B"]
        }))
        .is_err());

        assert!(parse_ask_choice_args(&json!({
            "question": "   ",
            "options": ["A", "B"]
        }))
        .is_err());

        assert!(parse_ask_choice_args(&json!({
            "question": 42,
            "options": ["A", "B"]
        }))
        .is_err());
    }

    #[test]
    fn parse_rejects_invalid_option_counts() {
        assert!(parse_ask_choice_args(&json!({
            "question": "Pick one"
        }))
        .is_err());

        assert!(parse_ask_choice_args(&json!({
            "question": "Pick one",
            "options": []
        }))
        .is_err());

        assert!(parse_ask_choice_args(&json!({
            "question": "Pick one",
            "options": ["Only one"]
        }))
        .is_err());

        assert!(parse_ask_choice_args(&json!({
            "question": "Pick one",
            "options": ["1", "2", "3", "4", "5", "6", "7"]
        }))
        .is_err());

        assert!(parse_ask_choice_args(&json!({
            "question": "Pick one",
            "options": ["1", "2", "3", "4", "5", "6"]
        }))
        .is_ok());
    }

    #[test]
    fn parse_rejects_empty_invalid_and_duplicate_labels() {
        assert!(parse_ask_choice_args(&json!({
            "question": "Pick",
            "options": ["   ", "Valid"]
        }))
        .is_err());

        assert!(parse_ask_choice_args(&json!({
            "question": "Pick",
            "options": [{ "label": "" }, "Valid"]
        }))
        .is_err());

        assert!(parse_ask_choice_args(&json!({
            "question": "Pick",
            "options": [123, "Valid"]
        }))
        .is_err());

        assert!(parse_ask_choice_args(&json!({
            "question": "Pick",
            "options": [
                { "label": "Alpha" },
                { "title": "alpha" }
            ]
        }))
        .is_err());
    }

    #[tokio::test]
    async fn submit_choice_resolves_and_clears_pending() {
        let registry = ChoiceRegistry::new();
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let (_steer_tx, steer_rx) = watch::channel(false);

        let reg_clone = registry.clone();
        let args = sample_args();
        let handle = tokio::spawn(async move {
            exec_ask_choice(&reg_clone, "chat-1", "call-1", &args, cancel_rx, steer_rx).await
        });

        while !registry.has_pending("chat-1", "call-1") {
            tokio::task::yield_now().await;
        }

        // Empty selection is rejected without clearing the pending choice.
        assert!(registry.submit_choice("chat-1", "call-1", "   ").is_err());
        assert!(registry.has_pending("chat-1", "call-1"));

        let submitted = registry
            .submit_choice("chat-1", "call-1", "  SQLite  ")
            .expect("submit should succeed");
        assert_eq!(submitted, "SQLite");
        assert!(!registry.has_pending("chat-1", "call-1"));

        let result = handle.await.unwrap().expect("exec should succeed");
        assert_eq!(result, ("Selected: SQLite".to_string(), false));
    }

    #[test]
    fn submit_choice_when_missing_returns_error() {
        let registry = ChoiceRegistry::new();
        let err = registry
            .submit_choice("missing-chat", "missing-call", "SQLite")
            .unwrap_err();
        assert_eq!(err, "Choice request is no longer active");
    }

    #[tokio::test]
    async fn exec_ask_choice_handles_pre_and_mid_cancel() {
        let registry = ChoiceRegistry::new();

        // Pre-cancelled
        let (_cancel_tx, pre_cancel_rx) = watch::channel(true);
        let (_steer_tx, steer_rx) = watch::channel(false);
        let res = exec_ask_choice(
            &registry,
            "chat-pre",
            "call-pre",
            &sample_args(),
            pre_cancel_rx,
            steer_rx,
        )
        .await;
        assert_eq!(res, Err("[Stopped by user]".to_string()));
        assert!(!registry.has_pending("chat-pre", "call-pre"));

        // Cancelled mid-wait
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (_steer_tx2, steer_rx2) = watch::channel(false);
        let reg_clone = registry.clone();
        let handle = tokio::spawn(async move {
            exec_ask_choice(
                &reg_clone,
                "chat-mid",
                "call-mid",
                &sample_args(),
                cancel_rx,
                steer_rx2,
            )
            .await
        });

        while !registry.has_pending("chat-mid", "call-mid") {
            tokio::task::yield_now().await;
        }

        cancel_tx.send(true).unwrap();
        let res = handle.await.unwrap();
        assert_eq!(res, Err("[Stopped by user]".to_string()));
        assert!(!registry.has_pending("chat-mid", "call-mid"));
    }

    #[tokio::test]
    async fn exec_ask_choice_handles_pre_and_mid_steer() {
        let registry = ChoiceRegistry::new();

        // Pre-steered
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let (_steer_tx, pre_steer_rx) = watch::channel(true);
        let res = exec_ask_choice(
            &registry,
            "chat-pre-steer",
            "call-pre-steer",
            &sample_args(),
            cancel_rx,
            pre_steer_rx,
        )
        .await;
        assert_eq!(
            res,
            Ok((
                "[User sent a custom message instead of clicking an option]".to_string(),
                false
            ))
        );
        assert!(!registry.has_pending("chat-pre-steer", "call-pre-steer"));

        // Steered mid-wait
        let (_cancel_tx2, cancel_rx2) = watch::channel(false);
        let (steer_tx, steer_rx) = watch::channel(false);
        let reg_clone = registry.clone();
        let handle = tokio::spawn(async move {
            exec_ask_choice(
                &reg_clone,
                "chat-mid-steer",
                "call-mid-steer",
                &sample_args(),
                cancel_rx2,
                steer_rx,
            )
            .await
        });

        while !registry.has_pending("chat-mid-steer", "call-mid-steer") {
            tokio::task::yield_now().await;
        }

        steer_tx.send(true).unwrap();
        let res = handle.await.unwrap();
        assert_eq!(
            res,
            Ok((
                "[User sent a custom message instead of clicking an option]".to_string(),
                false
            ))
        );
        assert!(!registry.has_pending("chat-mid-steer", "call-mid-steer"));
    }

    #[tokio::test]
    async fn cancel_chat_only_cancels_matching_chat() {
        let registry = ChoiceRegistry::new();
        let (_c1, c1_rx) = watch::channel(false);
        let (_s1, s1_rx) = watch::channel(false);
        let (_c2, c2_rx) = watch::channel(false);
        let (_s2, s2_rx) = watch::channel(false);
        let (_c3, c3_rx) = watch::channel(false);
        let (_s3, s3_rx) = watch::channel(false);

        let r1 = registry.clone();
        let h1 = tokio::spawn(async move {
            exec_ask_choice(&r1, "chat-a", "call-1", &sample_args(), c1_rx, s1_rx).await
        });

        let r2 = registry.clone();
        let h2 = tokio::spawn(async move {
            exec_ask_choice(&r2, "chat-a", "call-2", &sample_args(), c2_rx, s2_rx).await
        });

        let r3 = registry.clone();
        let h3 = tokio::spawn(async move {
            exec_ask_choice(&r3, "chat-b", "call-1", &sample_args(), c3_rx, s3_rx).await
        });

        while !(registry.has_pending("chat-a", "call-1")
            && registry.has_pending("chat-a", "call-2")
            && registry.has_pending("chat-b", "call-1"))
        {
            tokio::task::yield_now().await;
        }

        registry.cancel_chat("chat-a");

        assert_eq!(h1.await.unwrap(), Err("[Choice cancelled]".to_string()));
        assert_eq!(h2.await.unwrap(), Err("[Choice cancelled]".to_string()));
        assert!(!registry.has_pending("chat-a", "call-1"));
        assert!(!registry.has_pending("chat-a", "call-2"));
        assert!(registry.has_pending("chat-b", "call-1"));

        assert_eq!(
            registry.submit_choice("chat-b", "call-1", "PostgreSQL"),
            Ok("PostgreSQL".to_string())
        );
        assert_eq!(
            h3.await.unwrap(),
            Ok(("Selected: PostgreSQL".to_string(), false))
        );
    }

    #[tokio::test]
    async fn raii_drop_guard_cleans_up_pending_on_abort() {
        let registry = ChoiceRegistry::new();
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let (_steer_tx, steer_rx) = watch::channel(false);

        let reg_clone = registry.clone();
        let handle = tokio::spawn(async move {
            exec_ask_choice(
                &reg_clone,
                "chat-drop",
                "call-drop",
                &sample_args(),
                cancel_rx,
                steer_rx,
            )
            .await
        });

        while !registry.has_pending("chat-drop", "call-drop") {
            tokio::task::yield_now().await;
        }

        handle.abort();
        let _ = handle.await;

        assert!(!registry.has_pending("chat-drop", "call-drop"));
    }
}
