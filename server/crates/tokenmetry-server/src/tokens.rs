//! Bearer tokens and fresh ids. Tokens are shown once and stored only as a SHA-256
//! digest; ids and tokens both come from the operating system's random source.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ledger_core::ids::{DeviceId, TenantId, uuid_v4};
use ledger_store::TokenDigest;

/// Which credential a token is; the prefix makes a leaked token recognisable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind {
    /// Delivers usage for one device.
    Device,
    /// Reads reports and the catalog of the tenant it belongs to.
    Read,
}

impl TokenKind {
    fn prefix(self) -> &'static str {
        match self {
            Self::Device => "aul_dev_",
            Self::Read => "aul_read_",
        }
    }
}

/// A token as it is shown to the operator, once, with the digest that is stored.
pub struct IssuedToken {
    pub secret: String,
    pub digest: TokenDigest,
}

impl std::fmt::Debug for IssuedToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("IssuedToken(..)")
    }
}

pub fn issue(kind: TokenKind) -> anyhow::Result<IssuedToken> {
    let secret = format!("{}{}", kind.prefix(), URL_SAFE_NO_PAD.encode(random::<32>()?));
    let digest = TokenDigest::of(&secret);
    Ok(IssuedToken { secret, digest })
}

pub fn new_device_id() -> anyhow::Result<DeviceId> {
    DeviceId::parse(&uuid_v4(random::<16>()?)).ok_or_else(|| anyhow::anyhow!("generated device id is not a uuid"))
}

pub fn new_tenant_id() -> anyhow::Result<TenantId> {
    TenantId::parse(&uuid_v4(random::<16>()?)).ok_or_else(|| anyhow::anyhow!("generated tenant id is not a uuid"))
}

fn random<const N: usize>() -> anyhow::Result<[u8; N]> {
    let mut bytes = [0u8; N];
    getrandom::getrandom(&mut bytes).map_err(|_| anyhow::anyhow!("the operating system random source failed"))?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_carry_their_kind_and_differ() {
        let device = issue(TokenKind::Device).unwrap();
        let read = issue(TokenKind::Read).unwrap();
        assert!(device.secret.starts_with("aul_dev_"));
        assert!(read.secret.starts_with("aul_read_"));
        assert_eq!(device.secret.len(), "aul_dev_".len() + 43);
        assert_eq!(device.digest, TokenDigest::of(&device.secret));
        assert_ne!(device.digest, issue(TokenKind::Device).unwrap().digest);
        assert_eq!(format!("{device:?}"), "IssuedToken(..)");
    }

    #[test]
    fn ids_are_lowercase_uuids() {
        assert_ne!(new_device_id().unwrap(), new_device_id().unwrap());
        assert!(TenantId::parse(new_tenant_id().unwrap().as_str()).is_some());
    }
}
