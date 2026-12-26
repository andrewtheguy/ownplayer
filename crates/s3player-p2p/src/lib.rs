//! The iroh transport between `s3player server` and the Apple app
//! (experimental).
//!
//! The server is addressed by its endpoint ID and needs no public address.
//! One connection carries any number of bi-directional streams, and each
//! stream is one plain HTTP/1.1 connection: the server hands accepted streams
//! to its axum router, and the app's side ([`client`]) is a loopback TCP
//! listener that copies each local connection onto a stream. So the app's HTTP
//! stack is unchanged, and so is authentication: the same requests, with the
//! same bearer token, as over a URL.
//!
//! [`ffi`] is the C interface the app links (`apple/s3player_p2p.h`).

use std::net::{Ipv4Addr, SocketAddrV4};

use anyhow::{Context, bail};
pub use iroh;
use iroh::address_lookup::{DnsAddressLookup, PkarrResolver};
use iroh::endpoint::{default_relay_mode, presets};
use iroh::{Endpoint, EndpointId, RelayMode, SecretKey};

pub mod client;
pub mod ffi;

/// The protocol of a connection: HTTP/1.1 on every bi-directional stream.
/// Changes with that framing, not with the API version, which stays in the
/// request path.
pub const ALPN: &[u8] = b"s3player/http/1";

/// Parse an endpoint ID as iroh prints it: 64 hex characters. iroh accepts
/// only lowercase hex, so the input is lowercased first.
pub fn parse_endpoint_id(text: &str) -> anyhow::Result<EndpointId> {
    let text = text.trim().to_ascii_lowercase();
    if text.len() != 64 {
        bail!("an endpoint ID is 64 hex characters, got {}", text.len());
    }
    text.parse()
        .ok()
        .context("not a valid endpoint ID (64 hex characters)")
}

/// Parse a secret key from the 64 hex characters [`secret_key_to_string`]
/// writes.
pub fn parse_secret_key(text: &str) -> anyhow::Result<SecretKey> {
    let mut bytes = [0u8; 32];
    hex::decode_to_slice(text.trim(), &mut bytes)
        .ok()
        .context("not a valid secret key (64 hex characters)")?;
    Ok(SecretKey::from_bytes(&bytes))
}

/// A secret key as 64 hex characters. `SecretKey` deliberately has no
/// `Display`.
pub fn secret_key_to_string(key: &SecretKey) -> String {
    hex::encode(key.to_bytes())
}

/// How an endpoint takes part in mDNS on the local network. On iOS every mode
/// is `Off`: see the dependency's comment in `Cargo.toml`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mdns {
    Off,
    /// Find other endpoints, without announcing this one.
    Lookup,
    /// Announce this endpoint, and find others.
    Advertise,
}

/// What an endpoint is for, which decides its identity and whether it can
/// be found.
#[expect(
    clippy::large_enum_variant,
    reason = "one is made per endpoint, and consumed at once"
)]
pub enum Role {
    /// Accepts [`ALPN`] connections under a lasting key, whose public half is
    /// the address clients dial, and publishes how to reach it.
    Server(SecretKey),
    /// Dials out under a key made for the occasion, and publishes nothing:
    /// nobody connects to a client, and the server does not tell clients
    /// apart by key.
    Client,
}

pub struct EndpointConfig {
    pub role: Role,
    pub mdns: Mdns,
    /// n0's relays and address lookup. Off only in tests, which connect by
    /// address.
    pub relay: bool,
    /// A fixed UDP port instead of a random one.
    pub bind_port: Option<u16>,
}

pub async fn bind_endpoint(config: EndpointConfig) -> anyhow::Result<Endpoint> {
    let mut builder = match (&config.role, config.relay) {
        (_, false) => Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Disabled),
        (Role::Server(_), true) => Endpoint::builder(presets::N0),
        // `N0` without its publisher.
        (Role::Client, true) => Endpoint::builder(presets::Minimal)
            .address_lookup(PkarrResolver::n0_dns())
            .address_lookup(DnsAddressLookup::n0_dns())
            .relay_mode(default_relay_mode()),
    };
    if let Role::Server(secret_key) = config.role {
        builder = builder.secret_key(secret_key).alpns(vec![ALPN.to_vec()]);
    }
    if let Some(port) = config.bind_port {
        builder = builder
            .bind_addr(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port))
            .context("invalid bind address")?;
    }
    #[cfg(not(target_os = "ios"))]
    if config.mdns != Mdns::Off {
        builder = builder.address_lookup(
            iroh_mdns_address_lookup::MdnsAddressLookup::builder()
                .advertise(config.mdns == Mdns::Advertise),
        );
    }
    builder.bind().await.context("failed to bind the endpoint")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_ids_parse_in_either_case_and_reject_everything_else() {
        let id = SecretKey::from_bytes(&[7; 32]).public();
        let text = id.to_string();
        assert_eq!(text.len(), 64);
        assert_eq!(parse_endpoint_id(&text).unwrap(), id);
        assert_eq!(parse_endpoint_id(&text.to_uppercase()).unwrap(), id);
        assert_eq!(parse_endpoint_id(&format!("  {text}\n")).unwrap(), id);
        for bad in ["", "abc", &text[1..], &format!("{text}0"), &"z".repeat(64)] {
            assert!(parse_endpoint_id(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn secret_keys_round_trip_as_hex() {
        let key = SecretKey::from_bytes(&[9; 32]);
        let text = secret_key_to_string(&key);
        assert_eq!(text, "09".repeat(32));
        assert_eq!(parse_secret_key(&text).unwrap().public(), key.public());
        for bad in ["", "09", &"0".repeat(63), &"g".repeat(64)] {
            assert!(parse_secret_key(bad).is_err(), "{bad}");
        }
    }
}
