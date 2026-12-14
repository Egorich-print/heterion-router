//! D1 conversation stickiness (ADR-033).
//!
//! A conversation keeps the candidate that served it, so the upstream prompt
//! cache can stay warm. The binding is a preference, not a bypass: the
//! candidate must already be in the plan (admission, health, capabilities,
//! cooldown, breaker, context all ran before), and only its own 45-second
//! soft rotation is skipped. A failure is never bound; a success rebinds.
//!
//! Identity, in order of preference: an allow-listed incoming session id
//! (header or explicit body field), then a keyed hash of the stable system +
//! first user + canonical tools. The installation salt never leaves the
//! process, and only a short fingerprint is ever logged.

use heterion_router_core::ChatCompletionRequest;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Mutex;

/// The private request field the gateway stamps the incoming session id into.
pub const STICKY_SESSION_FIELD: &str = "_heterion_router_sticky_session";
/// The private request field carrying the tenant (api key id) scope.
pub const STICKY_TENANT_FIELD: &str = "_heterion_router_sticky_tenant";

/// Longest session id the gateway accepts.
pub const MAX_IDENTITY_LEN: usize = 200;

/// How many bindings one process keeps before the oldest is dropped.
pub const MAX_BINDINGS: usize = 4096;
/// How long an idle conversation keeps its binding: 30 minutes.
pub const IDLE_SECS: u64 = 30 * 60;

/// HETERION_ROUTER_STICKY=0 switches the layer off (the kill switch).
pub fn sticky_enabled_from(value: Option<&str>) -> bool {
    match value {
        Some(value) => !matches!(value.trim(), "0" | "false" | "no" | "off"),
        None => true,
    }
}

/// Whether the running gateway should attach the sticky layer.
pub fn sticky_enabled() -> bool {
    sticky_enabled_from(std::env::var("HETERION_ROUTER_STICKY").ok().as_deref())
}

/// The installation salt: explicit env, then the storage secret, then a
/// random per-process value. It never leaves the process.
pub fn installation_salt(data_dir: &std::path::Path) -> Vec<u8> {
    if let Ok(value) = std::env::var("HETERION_ROUTER_STICKY_SALT")
        && !value.trim().is_empty()
    {
        return value.into_bytes();
    }
    if let Some(secret) = heterion_router_crypto::load_secret(Some(data_dir)) {
        return secret.into_bytes();
    }
    let mut salt = vec![0u8; 32];
    if getrandom::fill(&mut salt).is_err() {
        return b"heterion-sticky-fallback".to_vec();
    }
    salt
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct StickyKey {
    /// Hashed tenant (api key id or anonymous).
    tenant: String,
    /// Hashed conversation identity.
    identity: String,
}

#[derive(Debug, Clone)]
struct Binding {
    provider: String,
    model: String,
    generation: u64,
    last_used_unix: u64,
}

#[derive(Default)]
struct StickyState {
    bindings: HashMap<StickyKey, Binding>,
}

/// What one request learned about its conversation binding.
#[derive(Debug, Clone)]
pub struct StickyTicket {
    key: StickyKey,
    /// The generation the request saw; a newer rebind wins over a late one.
    generation: u64,
    /// The bound candidate, if the conversation has one.
    pub bound: Option<(String, String)>,
    /// Short, non-reversible fingerprint for logs.
    pub fingerprint: String,
}

/// The bounded, idle-expiring map of conversation bindings.
pub struct StickyStore {
    salt: Vec<u8>,
    capacity: usize,
    idle_secs: u64,
    state: Mutex<StickyState>,
}

impl StickyStore {
    /// A store with an installation salt.
    pub fn new(salt: Vec<u8>, capacity: usize, idle_secs: u64) -> Self {
        Self {
            salt,
            capacity: capacity.max(1),
            idle_secs: idle_secs.max(1),
            state: Mutex::new(StickyState::default()),
        }
    }

    fn digest(&self, parts: &[&str]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(&self.salt);
        for part in parts {
            hasher.update([0u8]);
            hasher.update(part.as_bytes());
        }
        hex::encode(&hasher.finalize()[..16])
    }

    fn tenant_hash(&self, tenant: &str) -> String {
        self.digest(&["tenant", tenant])
    }

    /// The conversation identity of a request, within its tenant.
    fn key(&self, request: &ChatCompletionRequest, tenant: &str) -> Option<(StickyKey, String)> {
        let explicit = request
            .extra
            .get(STICKY_SESSION_FIELD)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty() && value.len() <= MAX_IDENTITY_LEN)
            .filter(|value| !value.chars().any(char::is_control));
        let (source, raw) = if let Some(session) = explicit {
            ("session", session.to_string())
        } else {
            let stable = stable_prefix(request)?;
            ("stable", stable)
        };
        let tenant = self.tenant_hash(tenant);
        let identity = self.digest(&["identity", &tenant, source, &raw]);
        let fingerprint = identity[..8].to_string();
        Some((StickyKey { tenant, identity }, fingerprint))
    }

    /// What this request should be pinned to, if anything.
    pub fn ticket(
        &self,
        request: &ChatCompletionRequest,
        tenant: &str,
        now_unix: u64,
    ) -> Option<StickyTicket> {
        let (key, fingerprint) = self.key(request, tenant)?;
        let mut state = self.lock();
        let binding = state.bindings.get(&key).cloned();
        let binding = match binding {
            Some(binding) if now_unix.saturating_sub(binding.last_used_unix) < self.idle_secs => {
                Some(binding)
            }
            Some(_) => {
                state.bindings.remove(&key);
                None
            }
            None => None,
        };
        if let Some(binding) = binding.as_ref() {
            if let Some(current) = state.bindings.get_mut(&key) {
                current.last_used_unix = now_unix;
            }
            return Some(StickyTicket {
                key,
                generation: binding.generation,
                bound: Some((binding.provider.clone(), binding.model.clone())),
                fingerprint,
            });
        }
        Some(StickyTicket {
            key,
            generation: 0,
            bound: None,
            fingerprint,
        })
    }

    /// Move the bound candidate to the head of the plan, if it is there.
    ///
    /// The local reserve is not held while the main pool serves the request;
    /// a candidate that admission or capabilities dropped is not in steps and
    /// therefore cannot be forced back in.
    pub fn reorder(
        &self,
        ticket: &StickyTicket,
        steps: &mut Vec<(String, String)>,
        is_reserve: impl Fn(&str) -> bool,
    ) -> bool {
        let Some((provider, model)) = ticket.bound.as_ref() else {
            return false;
        };
        if is_reserve(provider)
            && steps
                .iter()
                .any(|(candidate, _)| !is_reserve(candidate.as_str()))
        {
            return false;
        }
        let Some(index) = steps
            .iter()
            .position(|(candidate, target)| candidate == provider && target == model)
        else {
            return false;
        };
        if index == 0 {
            return true;
        }
        let step = steps.remove(index);
        steps.insert(0, step);
        true
    }

    /// Bind the conversation to the candidate that actually answered.
    ///
    /// A newer binding (a rebind that happened while this request was in
    /// flight) wins: the late success returns false and changes nothing.
    pub fn rebind(
        &self,
        ticket: &StickyTicket,
        provider: &str,
        model: &str,
        now_unix: u64,
    ) -> bool {
        let mut state = self.lock();
        if let Some(current) = state.bindings.get(&ticket.key)
            && current.generation != ticket.generation
        {
            return false;
        }
        let generation = ticket.generation.saturating_add(1);
        state.bindings.insert(
            ticket.key.clone(),
            Binding {
                provider: provider.to_string(),
                model: model.to_string(),
                generation,
                last_used_unix: now_unix,
            },
        );
        if state.bindings.len() > self.capacity {
            let oldest = state
                .bindings
                .iter()
                .min_by_key(|(_, binding)| (binding.last_used_unix, binding.generation))
                .map(|(key, _)| key.clone());
            if let Some(key) = oldest {
                state.bindings.remove(&key);
            }
        }
        true
    }

    /// Bind an explicit session id (tests and the scoped reset path).
    pub fn bind(&self, tenant: &str, session: &str, provider: &str, model: &str) {
        let mut request = ChatCompletionRequest {
            model: "sticky-bind".to_string(),
            ..Default::default()
        };
        request.extra.insert(
            STICKY_SESSION_FIELD.to_string(),
            serde_json::Value::String(session.to_string()),
        );
        let Some((key, _)) = self.key(&request, tenant) else {
            return;
        };
        let mut state = self.lock();
        state.bindings.insert(
            key,
            Binding {
                provider: provider.to_string(),
                model: model.to_string(),
                generation: 1,
                last_used_unix: unix_now(),
            },
        );
    }

    /// Clear bindings: one tenant's, or every tenant's. Returns the count.
    pub fn reset(&self, tenant: Option<&str>) -> usize {
        let mut state = self.lock();
        match tenant {
            Some(tenant) => {
                let hashed = self.tenant_hash(tenant);
                let before = state.bindings.len();
                state.bindings.retain(|key, _| key.tenant != hashed);
                before - state.bindings.len()
            }
            None => {
                let cleared = state.bindings.len();
                state.bindings.clear();
                cleared
            }
        }
    }

    /// How many bindings are held (diagnostics).
    pub fn len(&self) -> usize {
        self.lock().bindings.len()
    }

    /// Whether no conversation is bound.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, StickyState> {
        match self.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

/// Stable conversation identity for upstream session/cache keys.
///
/// Hex sha256 of the stable prefix, so the same conversation produces the
/// same value on every request and a different conversation cannot collide by
/// accident. None when the request has no first user turn.
pub(crate) fn conversation_key(request: &ChatCompletionRequest) -> Option<String> {
    let prefix = stable_prefix(request)?;
    Some(hex::encode(Sha256::digest(prefix.as_bytes())))
}

/// Seconds since the unix epoch.
pub fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

/// The stable part of a conversation: system text, the first user turn and
/// the canonical tool schemas. Later turns are deliberately absent.
fn stable_prefix(request: &ChatCompletionRequest) -> Option<String> {
    let mut system = String::new();
    let mut first_user: Option<String> = None;
    for message in &request.messages {
        let text = message.text();
        match message.role.as_str() {
            "system" if !text.is_empty() => {
                if !system.is_empty() {
                    system.push('\n');
                }
                system.push_str(&text);
            }
            "user" if first_user.is_none() && !text.is_empty() => {
                first_user = Some(text);
            }
            _ => {}
        }
    }
    let first_user = first_user?;
    let tools = request.tools.as_ref().map(canonical).unwrap_or_default();
    Some(format!("{system}\x1f{first_user}\x1f{tools}"))
}

/// Canonical JSON: object keys sorted, so the identity does not depend on
/// the order a client wrote its tool schemas in.
fn canonical(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let fields: Vec<String> = keys
                .iter()
                .map(|key| format!("{}:{}", key, canonical(&map[*key])))
                .collect();
            format!("{{{}}}", fields.join(","))
        }
        serde_json::Value::Array(items) => {
            let values: Vec<String> = items.iter().map(canonical).collect();
            format!("[{}]", values.join(","))
        }
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use heterion_router_core::ChatMessage;

    fn conversation(step: usize) -> ChatCompletionRequest {
        ChatCompletionRequest {
            model: "heterion-router/auto".into(),
            messages: vec![
                ChatMessage::plain("system", "You are an agent."),
                ChatMessage::plain("user", "Fix the router."),
                ChatMessage::plain("user", format!("step {step}")),
            ],
            ..Default::default()
        }
    }

    fn store() -> StickyStore {
        StickyStore::new(b"test-salt".to_vec(), 16, 1800)
    }

    #[test]
    fn the_identity_survives_later_turns_and_differs_across_tenants() {
        let store = store();
        let first = store.ticket(&conversation(1), "tenant-a", 100).unwrap();
        let later = store.ticket(&conversation(2), "tenant-a", 101).unwrap();
        assert_eq!(first.key, later.key);
        let other = store.ticket(&conversation(1), "tenant-b", 100).unwrap();
        assert_ne!(first.key, other.key);
    }

    #[test]
    fn an_explicit_session_wins_over_the_fallback() {
        let store = store();
        let mut request = conversation(1);
        request.extra.insert(
            STICKY_SESSION_FIELD.to_string(),
            serde_json::Value::String("session-42".to_string()),
        );
        let explicit = store.ticket(&request, "t", 1).unwrap();
        let fallback = store.ticket(&conversation(1), "t", 1).unwrap();
        assert_ne!(explicit.key, fallback.key);
        assert_eq!(explicit.fingerprint.len(), 8);
    }

    #[test]
    fn a_late_success_does_not_overwrite_a_newer_binding() {
        let store = store();
        let old = store.ticket(&conversation(1), "t", 10).unwrap();
        let newer = store.ticket(&conversation(2), "t", 11).unwrap();
        assert!(store.rebind(&newer, "p", "m", 11));
        assert!(
            !store.rebind(&old, "q", "n", 12),
            "the late ticket is stale"
        );
    }

    #[test]
    fn an_idle_binding_expires() {
        let store = store();
        let ticket = store.ticket(&conversation(1), "t", 10).unwrap();
        assert!(store.rebind(&ticket, "p", "m", 10));
        assert!(
            store
                .ticket(&conversation(1), "t", 10 + IDLE_SECS + 1)
                .unwrap()
                .bound
                .is_none()
        );
    }

    #[test]
    fn a_tenant_reset_leaves_the_other_tenant_alone() {
        let store = store();
        let a = store.ticket(&conversation(1), "a", 10).unwrap();
        store.rebind(&a, "p", "m", 10);
        let b = store.ticket(&conversation(1), "b", 10).unwrap();
        store.rebind(&b, "p", "m", 10);
        assert_eq!(store.reset(Some("a")), 1);
        assert!(
            store
                .ticket(&conversation(1), "a", 11)
                .unwrap()
                .bound
                .is_none()
        );
        assert!(
            store
                .ticket(&conversation(1), "b", 11)
                .unwrap()
                .bound
                .is_some()
        );
    }

    #[test]
    fn the_kill_switch_is_on_unless_disabled() {
        assert!(sticky_enabled_from(None));
        assert!(sticky_enabled_from(Some("1")));
        assert!(!sticky_enabled_from(Some("0")));
        assert!(!sticky_enabled_from(Some("false")));
    }

    #[test]
    fn the_reserve_is_not_held_while_the_main_pool_is_available() {
        let store = store();
        let mut request = conversation(1);
        request.extra.insert(
            STICKY_SESSION_FIELD.to_string(),
            serde_json::Value::String("s".to_string()),
        );
        store.bind("t", "s", "heterion-local", "m");
        let ticket = store.ticket(&request, "t", 10).unwrap();
        let mut steps = vec![
            ("p".to_string(), "m".to_string()),
            ("heterion-local".to_string(), "m".to_string()),
        ];
        assert!(!store.reorder(&ticket, &mut steps, |provider| provider == "heterion-local"));
        assert_eq!(steps[0].0, "p", "the main pool keeps the head");
        let mut only_reserve = vec![("heterion-local".to_string(), "m".to_string())];
        assert!(
            store.reorder(&ticket, &mut only_reserve, |provider| provider
                == "heterion-local")
        );
    }

    #[test]
    fn the_capacity_drops_the_oldest_binding() {
        let store = StickyStore::new(b"salt".to_vec(), 2, 1800);
        for step in 0..3 {
            // A distinct first user makes a distinct conversation.
            let mut request = conversation(step);
            request.messages[1] = ChatMessage::plain("user", format!("Task {step}"));
            let ticket = store.ticket(&request, "t", step as u64).unwrap();
            store.rebind(&ticket, "p", "m", step as u64);
        }
        assert_eq!(store.len(), 2);
    }
}
