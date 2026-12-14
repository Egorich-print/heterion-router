//! Free-route admission for `auto` (ADR-035, mission 2026-12 R1).
//!
//! Discovery, entitlement and health are three separate axes. This module
//! answers only the middle one: may this exact `(provider, model, credential
//! pool)` be dispatched without a surcharge? `auto` asks it for every
//! candidate and for every borrowed upstream (the vision relay included).
//! Direct `provider/model` calls and explicit combos do not.

use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use heterion_router_db::Db;
use heterion_router_providers::ProviderRegistry;

/// What models a piece of evidence covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelScope {
    /// The registry marks the platform `free_only` and lists only the models
    /// the platform itself prices at zero.
    FreeOnlyRegistry,
    /// Every model the registry lists for the provider.
    AllRegistered,
    /// Only these ids.
    Only(&'static [&'static str]),
}

/// Which credentials the evidence covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionScope {
    /// The platform's own zero-priced pool: the credential cannot change the
    /// price of the covered models.
    FreePool,
    /// Only these connection ids; any other live credential makes the pool
    /// mixed and takes the whole backend out of `auto`.
    Only(&'static [&'static str]),
}

/// One proof that a route cannot bill the operator.
#[derive(Debug, Clone, Copy)]
pub struct FreeEvidence {
    /// Provider id, as the registry spells it.
    pub provider: &'static str,
    /// What the proof covers.
    pub models: ModelScope,
    /// Which credentials the proof was measured on.
    pub connections: ConnectionScope,
    /// Where the proof comes from (a measurement, a platform price page).
    pub source: &'static str,
    /// Last valid unix second; `None` for a structural proof (own hardware).
    pub expires_unix: Option<u64>,
}

/// Why `auto` refuses a route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FreeRefusal {
    /// No evidence names this provider.
    NoEvidence,
    /// The evidence existed but its term is over.
    Expired,
    /// The provider is proven free, this model is not part of the proof.
    ModelNotCovered,
    /// The proof covers only some credentials; the live pool holds others.
    MixedCredentialPool,
}

impl FreeRefusal {
    /// The reason string the plan debug view publishes.
    pub fn reason(self) -> &'static str {
        match self {
            Self::NoEvidence => "no_free_evidence",
            Self::Expired => "free_evidence_expired",
            Self::ModelNotCovered => "free_model_not_covered",
            Self::MixedCredentialPool => "mixed_credential_pool",
        }
    }
}

/// The evidence this build ships with (ADR-035).
///
/// Deliberately tiny: a route enters only after a measurement that proves the
/// exact models are zero-priced, or after the platform publishes the zero
/// price and the registry carries only those models. An unmeasured platform is
/// not "probably free" — it is absent.
pub const PRODUCTION_EVIDENCE: &[FreeEvidence] = &[
    FreeEvidence {
        provider: "opencode-free",
        models: ModelScope::FreeOnlyRegistry,
        connections: ConnectionScope::FreePool,
        source: "registry free_only; 12 zero-priced models measured 2026-11-20 (AGENTS.md)",
        // 2026-12-20T00:00:00Z. Renewal needs a new measurement, not a listing.
        expires_unix: Some(1_797_724_800),
    },
    FreeEvidence {
        provider: "heterion-local",
        models: ModelScope::AllRegistered,
        connections: ConnectionScope::FreePool,
        source: "keyless loopback: the operator's own hardware, no billing possible",
        expires_unix: None,
    },
];

/// A snapshot of the active connections, taken once per plan or relay.
#[derive(Debug, Default, Clone)]
pub struct FreeAdmission {
    active: HashMap<String, Vec<String>>,
}

impl FreeAdmission {
    /// Take the snapshot. Without a database there are no connections to
    /// judge, which is enough for a keyless provider and cannot admit a
    /// credential-scoped proof.
    pub fn snapshot(db: Option<&Db>) -> Self {
        let mut active: HashMap<String, Vec<String>> = HashMap::new();
        if let Some(db) = db {
            let guard = db.connection();
            for row in heterion_router_db::repos::list_connections(&guard).unwrap_or_default() {
                if row.is_active {
                    active.entry(row.provider).or_default().push(row.id);
                }
            }
        }
        Self { active }
    }

    /// Active connection ids of one provider, if any.
    pub fn connections(&self, provider: &str) -> &[String] {
        self.active.get(provider).map(Vec::as_slice).unwrap_or(&[])
    }
}

/// The admission gate: evidence plus the date it is judged on.
#[derive(Debug, Clone)]
pub struct FreeGate {
    evidence: Vec<FreeEvidence>,
    now_unix: u64,
}

impl FreeGate {
    /// The production gate: this build's evidence, judged today.
    pub fn configured() -> Self {
        Self::with_evidence(PRODUCTION_EVIDENCE.to_vec())
    }

    /// A gate with an explicit evidence set (tests, staged rollouts).
    pub fn with_evidence(evidence: Vec<FreeEvidence>) -> Self {
        Self {
            evidence,
            now_unix: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|elapsed| elapsed.as_secs())
                .unwrap_or(0),
        }
    }

    /// Judge the evidence on a fixed date (tests, reproducibility).
    pub fn at(mut self, now_unix: u64) -> Self {
        self.now_unix = now_unix;
        self
    }

    /// Is this exact route provably no-charge?
    pub fn verdict(
        &self,
        provider: &str,
        model: &str,
        registry: Option<&ProviderRegistry>,
        connections: &[String],
    ) -> Result<(), FreeRefusal> {
        let Some(evidence) = self.evidence.iter().find(|row| row.provider == provider) else {
            return Err(FreeRefusal::NoEvidence);
        };
        if evidence
            .expires_unix
            .is_some_and(|expiry| self.now_unix >= expiry)
        {
            return Err(FreeRefusal::Expired);
        }
        let registry_entry = registry.and_then(|registry| registry.get(provider));
        let model_covered = match evidence.models {
            ModelScope::Only(ids) => ids.contains(&model),
            ModelScope::AllRegistered => {
                registry_entry.is_some_and(|entry| entry.models.iter().any(|row| row.id == model))
            }
            ModelScope::FreeOnlyRegistry => registry_entry.is_some_and(|entry| {
                entry.free_only == Some(true) && entry.models.iter().any(|row| row.id == model)
            }),
        };
        if !model_covered {
            return Err(FreeRefusal::ModelNotCovered);
        }
        if let ConnectionScope::Only(allowed) = evidence.connections {
            // An empty allowlist means "anonymous only": any live credential
            // is outside the proof and makes the pool mixed.
            if connections.iter().any(|id| !allowed.contains(&id.as_str())) {
                return Err(FreeRefusal::MixedCredentialPool);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry() -> ProviderRegistry {
        ProviderRegistry::load()
    }

    #[test]
    fn a_free_only_platform_admits_only_its_zero_priced_models() {
        let gate = FreeGate::configured().at(1_700_000_000);
        let registry = registry();
        assert!(
            gate.verdict("opencode-free", "big-pickle", Some(&registry), &[])
                .is_ok()
        );
        assert_eq!(
            gate.verdict("opencode-free", "glm-5.2", Some(&registry), &[]),
            Err(FreeRefusal::ModelNotCovered)
        );
    }

    #[test]
    fn an_unmeasured_platform_is_refused() {
        let gate = FreeGate::configured().at(1_700_000_000);
        assert_eq!(
            gate.verdict("gemini", "gemini-3-flash-preview", Some(&registry()), &[]),
            Err(FreeRefusal::NoEvidence)
        );
    }

    #[test]
    fn expired_evidence_never_dispatches() {
        let gate = FreeGate::configured().at(1_900_000_000);
        assert_eq!(
            gate.verdict("opencode-free", "big-pickle", Some(&registry()), &[]),
            Err(FreeRefusal::Expired)
        );
    }

    #[test]
    fn a_credential_scoped_proof_refuses_a_mixed_pool() {
        static EVIDENCE: &[FreeEvidence] = &[FreeEvidence {
            provider: "pollinations",
            models: ModelScope::Only(&["openai"]),
            connections: ConnectionScope::Only(&["conn-free"]),
            source: "unit test",
            expires_unix: None,
        }];
        let gate = FreeGate::with_evidence(EVIDENCE.to_vec());
        let registry = registry();
        assert!(
            gate.verdict(
                "pollinations",
                "openai",
                Some(&registry),
                &["conn-free".into()]
            )
            .is_ok()
        );
        assert_eq!(
            gate.verdict(
                "pollinations",
                "openai",
                Some(&registry),
                &["conn-free".into(), "conn-paid".into()]
            ),
            Err(FreeRefusal::MixedCredentialPool)
        );
        assert_eq!(
            gate.verdict(
                "pollinations",
                "openai",
                Some(&registry),
                &["conn-paid".into()]
            ),
            Err(FreeRefusal::MixedCredentialPool)
        );
    }
}
