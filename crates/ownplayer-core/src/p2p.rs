//! The iroh transport between `ownplayer server` and the apps (experimental).
//!
//! The server is addressed by its endpoint ID and needs no public address.
//! One connection carries any number of bi-directional streams, and each
//! stream is one plain HTTP/1.1 connection: the server hands accepted streams
//! to its axum router, and the app's side ([`client`]) is a loopback TCP
//! listener that copies each local connection onto a stream. So the app's HTTP
//! stack is unchanged, and so is authentication: the same requests, with the
//! same bearer token, as over a URL.
//!
//! `crate::ffi` is the C interface the iOS app links (`apple/ownplayer_p2p.h`).

use std::net::{Ipv4Addr, Ipv6Addr, SocketAddrV4, SocketAddrV6};
use std::sync::Arc;

pub use iroh;
use iroh::address_lookup::{DnsAddressLookup, PkarrResolver};
use iroh::endpoint::{BindError, BindOpts, InvalidSocketAddr, default_relay_mode, presets};
use iroh::{Endpoint, EndpointId, KeyParsingError, RelayMode, SecretKey};

pub mod client;
pub mod paths;

/// The protocol of a connection: HTTP/1.1 on every bi-directional stream.
/// Changes with that framing, not with the API version, which stays in the
/// request path.
pub const ALPN: &[u8] = b"ownplayer/http/1";

/// Make iroh's crypto provider the process's default. A `reqwest` client needs
/// one before it is built: iroh has it compiled in without a provider of its
/// own.
pub fn install_crypto_provider() {
    // An error only says that an earlier call has installed it.
    let _ = Arc::unwrap_or_clone(iroh::tls::default_provider()).install_default();
}

/// Why [`parse_endpoint_id`] refused a text.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ParseEndpointIdError {
    /// It has another length than an endpoint ID's.
    #[error("an endpoint ID is 64 hex characters, got {length}")]
    Length { length: usize },
    /// It has the length, but is not hex, or not a public key: iroh's error
    /// says which.
    #[error("not a valid endpoint ID (64 hex characters)")]
    Invalid(#[source] KeyParsingError),
}

/// Parse an endpoint ID as iroh prints it: 64 hex characters. iroh accepts
/// only lowercase hex, so the input is lowercased first.
pub fn parse_endpoint_id(text: &str) -> Result<EndpointId, ParseEndpointIdError> {
    let text = text.trim().to_ascii_lowercase();
    if text.len() != 64 {
        return Err(ParseEndpointIdError::Length { length: text.len() });
    }
    text.parse().map_err(ParseEndpointIdError::Invalid)
}

/// [`parse_secret_key`] was given something else than 64 hex characters. It
/// says no more, so that nothing of a mistyped key ends up in a log.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("not a valid secret key (64 hex characters)")]
#[non_exhaustive]
pub struct ParseSecretKeyError;

/// Parse a secret key from the 64 hex characters [`secret_key_to_string`]
/// writes.
pub fn parse_secret_key(text: &str) -> Result<SecretKey, ParseSecretKeyError> {
    let mut bytes = [0u8; 32];
    hex::decode_to_slice(text.trim(), &mut bytes).map_err(|_| ParseSecretKeyError)?;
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

/// What an endpoint is for, which decides whether it can be found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// Accepts [`ALPN`] connections and publishes how to reach it. Its key
    /// is a lasting one: the public half is the address clients dial.
    Server,
    /// Dials out and publishes nothing: nobody connects to a client. Its key
    /// is whatever the app made for its sign-in, and the server does not
    /// tell clients apart by it.
    Client,
}

/// What [`bind_endpoint`] makes an endpoint from.
#[derive(Clone, Debug)]
pub struct EndpointConfig {
    pub role: Role,
    /// The endpoint's identity: its public half is the endpoint ID.
    pub secret_key: SecretKey,
    pub mdns: Mdns,
    /// n0's relays and address lookup. Off only in tests, which connect by
    /// address.
    pub relay: bool,
    /// A fixed UDP port instead of a random one, on IPv4 and IPv6 alike.
    pub bind_port: Option<u16>,
}

/// Why [`bind_endpoint`] made no endpoint.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum BindEndpointError {
    /// iroh refused the address of [`EndpointConfig::bind_port`].
    #[error("invalid bind address")]
    Address(#[source] InvalidSocketAddr),
    /// iroh could not bind the endpoint: the port is taken, for one.
    #[error("failed to bind the endpoint")]
    Bind(#[source] BindError),
}

/// Bind an iroh endpoint for `config`'s role. It contacts no peer.
pub async fn bind_endpoint(config: EndpointConfig) -> Result<Endpoint, BindEndpointError> {
    let mut builder = match (config.role, config.relay) {
        (_, false) => Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Disabled),
        (Role::Server, true) => Endpoint::builder(presets::N0),
        // `N0` without its publisher.
        (Role::Client, true) => Endpoint::builder(presets::Minimal)
            .address_lookup(PkarrResolver::n0_dns())
            .address_lookup(DnsAddressLookup::n0_dns())
            .relay_mode(default_relay_mode()),
    }
    .secret_key(config.secret_key);
    if config.role == Role::Server {
        builder = builder.alpns(vec![ALPN.to_vec()]);
    }
    if let Some(port) = config.bind_port {
        // Each replaces iroh's own bind for its family only, so both are
        // named: a firewall rule for the port has to hold for IPv6 too. IPv6
        // stays optional, as it is in iroh's default, for hosts without it.
        builder = builder
            .bind_addr(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port))
            .map_err(BindEndpointError::Address)?
            .bind_addr_with_opts(
                SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, port, 0, 0),
                BindOpts::default().set_is_required(false),
            )
            .map_err(BindEndpointError::Address)?;
    }
    #[cfg(not(target_os = "ios"))]
    if config.mdns != Mdns::Off {
        builder = builder.address_lookup(
            iroh_mdns_address_lookup::MdnsAddressLookup::builder()
                .advertise(config.mdns == Mdns::Advertise),
        );
    }
    builder.bind().await.map_err(BindEndpointError::Bind)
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
        for bad in ["", "abc", &text[1..], &format!("{text}0")] {
            let error = parse_endpoint_id(bad).unwrap_err();
            assert!(
                matches!(error, ParseEndpointIdError::Length { length } if length == bad.len()),
                "{bad}: {error:?}"
            );
        }
    }

    #[test]
    fn an_invalid_endpoint_id_keeps_iroh_s_word_for_why() {
        let cause = |text: &str| match parse_endpoint_id(text).unwrap_err() {
            ParseEndpointIdError::Invalid(cause) => cause,
            error => panic!("{text}: {error:?}"),
        };
        let not_hex = cause(&"z".repeat(64));
        assert!(
            matches!(not_hex, KeyParsingError::FailedToDecodeHex { .. }),
            "{not_hex:?}"
        );
        // Hex, but no point of the curve.
        let no_key = cause(&format!("02{}", "0".repeat(62)));
        assert!(
            matches!(no_key, KeyParsingError::InvalidKeyData { .. }),
            "{no_key:?}"
        );
    }

    #[tokio::test]
    async fn a_taken_port_is_a_bind_error_that_keeps_its_cause() {
        let taken = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
        let error = bind_endpoint(EndpointConfig {
            role: Role::Client,
            secret_key: SecretKey::generate(),
            mdns: Mdns::Off,
            relay: false,
            bind_port: Some(taken.local_addr().unwrap().port()),
        })
        .await
        .unwrap_err();

        assert!(matches!(error, BindEndpointError::Bind(_)), "{error:?}");
        assert!(std::error::Error::source(&error).is_some());
    }

    #[tokio::test]
    async fn a_fixed_port_is_bound_for_every_address_family() {
        // A port that was free a moment ago, as the end-to-end tests pick one.
        let port = {
            let probe = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
            probe.local_addr().unwrap().port()
        };
        let endpoint = bind_endpoint(EndpointConfig {
            role: Role::Client,
            secret_key: SecretKey::generate(),
            mdns: Mdns::Off,
            relay: false,
            bind_port: Some(port),
        })
        .await
        .unwrap();
        let sockets = endpoint.bound_sockets();
        endpoint.close().await;

        assert!(sockets.iter().any(|s| s.is_ipv4()), "{sockets:?}");
        assert!(sockets.iter().all(|s| s.port() == port), "{sockets:?}");
        // IPv6 is optional, so only a host that has it must have bound it.
        if std::net::UdpSocket::bind((Ipv6Addr::LOCALHOST, 0)).is_ok() {
            assert!(sockets.iter().any(|s| s.is_ipv6()), "{sockets:?}");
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
