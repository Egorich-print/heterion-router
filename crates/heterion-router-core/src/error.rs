//! Gateway error type.

/// Errors surfaced by a backend while serving a completion.
///
/// `thiserror` rather than a hand-written `Display`: the same convention the
/// other workspace crates already follow, and it keeps the message next to the
/// variant it describes instead of in a `match` that can drift.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GatewayError {
    /// The requested model is not known to any configured provider.
    #[error("unknown model: {0}")]
    UnknownModel(String),
    /// The upstream provider rejected or failed the request.
    #[error("upstream error: {0}")]
    Upstream(String),
    /// The request was malformed.
    #[error("invalid request: {0}")]
    InvalidRequest(String),
    /// The pinned egress (proxy) could not carry the request.
    ///
    /// Not a provider fault: the router must not open the breaker, penalise
    /// the model or fall back to a direct connection. A separate variant
    /// rather than a prefixed [`Self::Upstream`] so the compiler forces every
    /// classification site to decide what an egress failure means.
    #[error("egress unavailable: {0}")]
    Egress(String),
}
