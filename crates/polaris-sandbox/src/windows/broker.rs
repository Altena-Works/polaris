//! Broker v1 has no Windows execution/ownership protocol. Refuse opt-in before
//! endpoint metadata or command transmission; never use Unix transport.
pub(crate) struct BrokerConfig;

pub(crate) fn from_environment() -> Result<Option<BrokerConfig>, crate::SandboxError> {
    if std::env::var_os("POLARIS_SANDBOX_BROKER").is_some()
        || std::env::var_os("POLARIS_SANDBOX_BROKER_TOKEN").is_some()
    {
        Err(crate::SandboxError::NotEnforced(
            "Windows execution does not support broker v1".into(),
        ))
    } else {
        Ok(None)
    }
}
