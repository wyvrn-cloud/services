//! Logging, set up the same way by every service.

/// Logs to stderr at `info`, or as `RUST_LOG` says. Every service calls it first,
/// so it is also where a build with the `private-hosts` feature (local tests
/// only) lets the process reach loopback and private-network addresses.
pub fn init() {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();
    #[cfg(feature = "private-hosts")]
    allow_private_hosts();
}

/// What the `private-hosts` feature turns on: the agent posts to private
/// addresses (a mediator on this machine, as wyvrn-chat's e2e runs one), and
/// did:web and did:webvh are resolved at them. By default a service reaches only
/// public addresses (security review 2026-12, LIB-2 and LIB-4); the library
/// leaves this to a call in code, so it is a feature to build with, never a
/// setting a deployment could be given.
#[cfg(feature = "private-hosts")]
fn allow_private_hosts() {
    didcomm_agent::allow_private_hosts();
    didcomm_resolver_web::allow_private_hosts();
    didcomm_resolver_webvh::allow_private_hosts();
    tracing::warn!("built with the private-hosts feature: posts to and resolves at private addresses (local tests only)");
}
