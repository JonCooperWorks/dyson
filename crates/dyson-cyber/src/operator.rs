//! Who is calling Dyson Cyber's TCP API: the operator (via Swarm), or a
//! local process.
//!
//! Swarm authenticates the person, strips any client-sent `x-swarm-*` header,
//! stamps `x-swarm-user-id` and puts the instance bearer on every request it
//! forwards. So a request is the operator's only when all three hold:
//!
//! - Dyson's instance bearer auth succeeded (`SwarmBearer` mode);
//! - its peer is not local ([`crate::peers::is_local`]): not loopback, not
//!   one of this VM's own addresses, not routed through a container bridge;
//! - it has a single valid non-empty `x-swarm-user-id`.
//!
//! Anything else is [`Who::Local`]: a process in the VM (a terminal agent, a
//! harness). It gets no ledger access; it cannot see or drive another user's
//! runs.

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;

use http::HeaderMap;

pub use dyson_common::contracts::{
    SWARM_ATTACHMENT_EVIDENCE_HEADER as EVIDENCE_HEADER,
    SWARM_ATTACHMENT_ID_HEADER as ATTACHMENT_HEADER, SWARM_ATTACHMENT_ROLE_HEADER as ROLE_HEADER,
    SWARM_INSTANCE_HOST_HEADER as INSTANCE_HOST_HEADER, SWARM_USER_ID_HEADER as USER_HEADER,
};

use crate::peers::{ROUTES, is_local, own_addresses};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Who {
    /// A person Swarm authenticated, by the user ID it stamped.
    Operator { user_id: String },
    /// Anything else on the TCP API.
    Local,
}

impl Who {
    pub fn user_id(&self) -> Option<&str> {
        match self {
            Self::Operator { user_id } => Some(user_id),
            Self::Local => None,
        }
    }
}

/// Checks whether a TCP peer is local to this VM (loopback, own address, or
/// Docker bridge) and classifies authenticated requests as [`Who::Operator`]
/// or [`Who::Local`].
pub struct PeerClassifier {
    routes: PathBuf,
    own: Box<dyn Fn() -> Vec<IpAddr> + Send + Sync>,
}

impl PeerClassifier {
    pub fn new(routes: PathBuf) -> Self {
        Self {
            routes,
            own: Box::new(own_addresses),
        }
    }

    pub fn system() -> Self {
        Self::new(PathBuf::from(ROUTES))
    }

    /// With a route table and an address list of the caller's choosing
    /// (tests).
    pub fn with(routes: PathBuf, own: Box<dyn Fn() -> Vec<IpAddr> + Send + Sync>) -> Self {
        Self { routes, own }
    }

    pub fn routes_path(&self) -> &std::path::Path {
        &self.routes
    }

    /// Whether `peer` is local (loopback, unspecified, own VM IP, or routed
    /// through a container bridge).
    pub fn is_local_peer(&self, peer: Option<SocketAddr>) -> bool {
        let Some(peer) = peer else {
            return true;
        };
        let routes = std::fs::read_to_string(&self.routes).unwrap_or_default();
        is_local(peer.ip(), &(self.own)(), &routes)
    }

    /// Whether a request that already passed Swarm bearer authentication
    /// arrived from Swarm (non-local peer).
    pub fn is_swarm(&self, peer: Option<SocketAddr>, bearer_authenticated: bool) -> bool {
        bearer_authenticated && !self.is_local_peer(peer)
    }

    /// Classify a request that already passed (or failed) Swarm bearer
    /// authentication.
    pub fn identify(
        &self,
        peer: Option<SocketAddr>,
        headers: &HeaderMap,
        bearer_authenticated: bool,
    ) -> Who {
        match stamped(headers, USER_HEADER) {
            Some(user_id) if self.is_swarm(peer, bearer_authenticated) => Who::Operator { user_id },
            _ => Who::Local,
        }
    }
}

/// A header Swarm stamps: present once, printable, at most 256 bytes.
pub fn stamped(headers: &HeaderMap, name: &str) -> Option<String> {
    let mut values = headers.get_all(name).iter();
    let value = values.next()?.to_str().ok()?.trim().to_owned();
    if values.next().is_some()
        || value.is_empty()
        || value.len() > 256
        || value.chars().any(char::is_control)
    {
        return None;
    }
    Some(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::HeaderValue;

    fn classifier(dir: &std::path::Path) -> PeerClassifier {
        PeerClassifier::with(
            dir.join("no-routes"),
            Box::new(|| vec!["10.42.0.5".parse().unwrap()]),
        )
    }

    fn headers(user: Option<&str>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        if let Some(user) = user {
            headers.insert(USER_HEADER, HeaderValue::from_str(user).unwrap());
        }
        headers
    }

    #[test]
    fn only_authenticated_non_local_peer_with_single_user_is_operator() {
        let temp = tempfile::tempdir().unwrap();
        let classifier = classifier(temp.path());
        let swarm: SocketAddr = "10.42.1.9:5000".parse().unwrap();
        let alice = Who::Operator {
            user_id: "alice".into(),
        };
        assert_eq!(
            classifier.identify(Some(swarm), &headers(Some("alice")), true),
            alice
        );
        for (peer, bearer_ok, user) in [
            (Some("127.0.0.1:5000"), true, Some("alice")),
            (Some("[::1]:5000"), true, Some("alice")),
            (Some("10.42.0.5:5000"), true, Some("alice")),
            (None, true, Some("alice")),
            (Some("10.42.1.9:5000"), false, Some("alice")),
            (Some("10.42.1.9:5000"), true, None),
            (Some("10.42.1.9:5000"), true, Some("  ")),
        ] {
            let peer = peer.map(|p| p.parse().unwrap());
            assert_eq!(
                classifier.identify(peer, &headers(user), bearer_ok),
                Who::Local,
                "{peer:?} {bearer_ok} {user:?}"
            );
        }
        let mut doubled = headers(Some("alice"));
        doubled.append(USER_HEADER, HeaderValue::from_static("bob"));
        assert_eq!(classifier.identify(Some(swarm), &doubled, true), Who::Local);
    }

    #[test]
    fn a_bridge_routed_peer_is_local() {
        let temp = tempfile::tempdir().unwrap();
        let routes = temp.path().join("route");
        std::fs::write(
            &routes,
            format!(
                "Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT\ndocker0\t{:08X}\t00000000\t0001\t0\t0\t0\t{:08X}\t0\t0\t0\n",
                u32::from_ne_bytes([172, 17, 0, 0]),
                u32::from_ne_bytes([255, 255, 0, 0])
            ),
        )
        .unwrap();
        let classifier = PeerClassifier::with(routes, Box::new(Vec::new));
        let peer = Some("172.17.0.2:4000".parse().unwrap());
        assert_eq!(
            classifier.identify(peer, &headers(Some("alice")), true),
            Who::Local
        );
        assert!(!classifier.is_swarm(peer, true));
    }

    #[test]
    fn this_vms_own_addresses_are_listed() {
        let own = own_addresses();
        if !own.is_empty() {
            assert!(own.iter().any(IpAddr::is_loopback), "{own:?}");
        }
    }
}
