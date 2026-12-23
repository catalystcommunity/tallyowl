//! The connection to this installation's LinkKeys RP server.
//!
//! D7 makes a domain-backed relying party the default. In that mode the
//! relying party in the protocol is a LinkKeys server with its RP function on,
//! usually the IDP of the installation's own home domain. It holds the domain
//! keys, signs the outgoing request, and decrypts the token that comes back.
//! TallyOwl holds only an API key that lets it call four operations of the `Rp`
//! service, and never a private key.
//!
//! The connection is CSIL-RPC over TLS 1.3 on the LinkKeys TCP port. The server
//! certificate is thrown away with each start and proves nothing. After the
//! handshake the server signs a value that only this TLS session has, with a
//! signing key of its domain. `linkkeys-rpc-client` checks that signature
//! against the configured fingerprints before it sends a request, so the trust
//! anchor is the fingerprints, not a certificate authority and not the host
//! name. A proxy that ends TLS in front of the RP server breaks the proof.
//!
//! The client's own `send_request` refuses private addresses, which is right
//! for a server's outbound calls and wrong here, because the RP server is
//! usually reached by its in-cluster Service address. So this dials the socket
//! itself.

use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

use linkkeys_rpc_client::binding::BoundConnection;

/// One deadline for each stage of a call. A sign-in waits on this, and a
/// person is looking at the page.
const TIMEOUT: Duration = Duration::from_secs(10);

/// A call to one operation of the `Rp` service.
///
/// The sign-in code speaks to this rather than to a socket, so that its tests
/// can answer as an RP server would without a listener.
pub trait RpCaller: Send + Sync {
    /// Send an encoded request to `Rp/<op>` and return the encoded reply. The
    /// error is a sentence for the log. It never contains the API key.
    fn call(&self, op: &str, payload: Vec<u8>) -> Result<Vec<u8>, String>;
}

/// The RP server, over TLS that its domain key proved.
pub struct TcpRpCaller {
    address: String,
    fingerprints: Vec<String>,
    api_key: String,
}

impl TcpRpCaller {
    pub fn new(address: String, fingerprints: Vec<String>, api_key: String) -> Self {
        Self {
            address,
            fingerprints: fingerprints
                .into_iter()
                .map(|fingerprint| fingerprint.trim().to_ascii_lowercase())
                .filter(|fingerprint| !fingerprint.is_empty())
                .collect(),
            api_key,
        }
    }

    fn connect(&self) -> Result<TcpStream, String> {
        let addresses = self.address.to_socket_addrs().map_err(|e| {
            format!(
                "The RP server address {} did not resolve: {e}",
                self.address
            )
        })?;
        let mut last = format!("The RP server address {} resolved to nothing", self.address);
        for address in addresses {
            match TcpStream::connect_timeout(&address, TIMEOUT) {
                Ok(stream) => {
                    stream
                        .set_read_timeout(Some(TIMEOUT))
                        .and_then(|()| stream.set_write_timeout(Some(TIMEOUT)))
                        .map_err(|e| format!("The RP server connection failed: {e}"))?;
                    return Ok(stream);
                }
                Err(e) => last = format!("The RP server at {address} did not answer: {e}"),
            }
        }
        Err(last)
    }
}

impl RpCaller for TcpRpCaller {
    fn call(&self, op: &str, payload: Vec<u8>) -> Result<Vec<u8>, String> {
        if self.fingerprints.is_empty() {
            return Err(
                "No fingerprint is configured for the RP server, so nothing can be \
                        trusted. Set `linkkeys.rp.fingerprints`."
                    .into(),
            );
        }
        let host = linkkeys_rpc_client::extract_hostname(&self.address);
        // TallyOwl holds no domain key, so it proves no domain. The API key is
        // what the RP server knows it by.
        let mut connection = BoundConnection::open(self.connect()?, host, &self.fingerprints, None)
            .map_err(|e| format!("The connection to the RP server was not trusted: {e}"))?;
        let reply = connection
            .call("Rp", op, payload, Some(&self.api_key))
            .map_err(|e| format!("Rp/{op} failed: {e}"))?;
        reply_payload(op, reply.variant.as_deref(), reply.payload)
    }
}

/// The reply of a call that the transport answered. From LinkKeys v0.16.11
/// the four `Rp` operations that the head calls answer either their response or
/// an `RpError`, which names the reason. The error is a sentence for the log.
fn reply_payload(op: &str, variant: Option<&str>, payload: Vec<u8>) -> Result<Vec<u8>, String> {
    if variant != Some("RpError") {
        return Ok(payload);
    }
    match liblinkkeys::generated::decode_rp_error(&payload) {
        Ok(refusal) => Err(format!(
            "Rp/{op} was refused ({}): {}",
            refusal.code.as_str(),
            refusal.message
        )),
        Err(e) => Err(format!(
            "Rp/{op} was refused, and the refusal did not decode: {e}"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use csilgen_transport::rpc::{RpcRequest, RpcResponse};
    use liblinkkeys::generated::types::{RpError, RpErrorCode, RpSignRequest};
    use liblinkkeys::generated::{
        decode_rp_sign_response, encode_rp_error, encode_rp_sign_request,
    };
    use linkkeys_rpc_client::binding::{answer_bind, DomainIdentity};
    use std::io::{Read, Write};

    fn sign_request() -> Vec<u8> {
        encode_rp_sign_request(&RpSignRequest {
            callback_url: "https://tallyowl.example/sign-in/callback".into(),
            nonce: "00112233445566778899aabbccddeeff".into(),
            requested_claims: None,
            authentication_requirements: None,
            flow_context: None,
        })
        .unwrap()
    }

    #[test]
    fn a_refusal_from_the_rp_server_names_its_reason() {
        let refusal = encode_rp_error(&RpError {
            code: RpErrorCode::NotApplicationAccount,
            message: "Only an application account can sign a request.".into(),
        })
        .unwrap();
        let failure = reply_payload("sign-request", Some("RpError"), refusal).unwrap_err();
        assert!(failure.contains("not_application_account"), "{failure}");
        assert!(failure.contains("application account"), "{failure}");

        let answer = reply_payload("sign-request", Some("RpSignResponse"), vec![1, 2]).unwrap();
        assert_eq!(answer, vec![1, 2]);
        assert!(reply_payload("sign-request", Some("RpError"), vec![0xff]).is_err());
    }

    #[test]
    fn no_fingerprint_means_no_connection() {
        // An empty pin set would trust nothing, so the call stops before it
        // dials. The address is one nothing listens on.
        let caller = TcpRpCaller::new("127.0.0.1:1".into(), vec![" ".into()], "k".into());
        let failure = caller.call("sign-request", sign_request()).unwrap_err();
        assert!(failure.contains("linkkeys.rp.fingerprints"), "{failure}");
    }

    /// The operation and the API key that a request carried.
    type Seen = Option<(String, Option<String>)>;

    /// An RP server on loopback that proves `identity` and answers one call.
    /// It returns the operation and the API key it got, or nothing when the
    /// client left after the proof.
    fn rp_server(identity: DomainIdentity) -> (String, std::thread::JoinHandle<Seen>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let served = std::thread::spawn(move || {
            let (socket, _) = listener.accept().unwrap();
            let config =
                linkkeys_rpc_client::tls::throwaway_server_config(&identity.domain).unwrap();
            let mut stream =
                rustls::StreamOwned::new(rustls::ServerConnection::new(config).unwrap(), socket);
            answer_bind(&mut stream, &identity).unwrap();
            let mut length = [0u8; 4];
            stream.read_exact(&mut length).ok()?;
            let mut frame = vec![0u8; u32::from_be_bytes(length) as usize];
            stream.read_exact(&mut frame).ok()?;
            let request = RpcRequest::decode(&frame).unwrap();
            let reply = RpcResponse::ok("RpSignResponse", b"signed".to_vec())
                .encode()
                .unwrap();
            stream
                .write_all(&(reply.len() as u32).to_be_bytes())
                .unwrap();
            stream.write_all(&reply).unwrap();
            stream.flush().unwrap();
            Some((request.op, request.auth))
        });
        (address, served)
    }

    fn domain_key() -> DomainIdentity {
        let (public_key, seed) = liblinkkeys::crypto::generate_signing_keypair();
        DomainIdentity {
            domain: "home.example".into(),
            algorithm: liblinkkeys::crypto::SigningAlgorithm::MlDsa65,
            public_key,
            private_key: seed.to_vec().into(),
        }
    }

    #[test]
    fn a_server_that_proves_a_configured_key_gets_the_request() {
        let identity = domain_key();
        let fingerprint = liblinkkeys::crypto::fingerprint(&identity.public_key);
        let (address, served) = rp_server(identity);
        // An operator can paste a fingerprint in uppercase.
        let caller = TcpRpCaller::new(address, vec![fingerprint.to_uppercase()], "key".into());
        assert_eq!(caller.call("sign-request", vec![1]).unwrap(), b"signed");
        assert_eq!(
            served.join().unwrap(),
            Some(("sign-request".into(), Some("key".into())))
        );
    }

    #[test]
    fn a_server_that_proves_another_key_never_sees_the_api_key() {
        let (address, served) = rp_server(domain_key());
        let caller = TcpRpCaller::new(address, vec!["ab".repeat(32)], "key".into());
        let failure = caller.call("sign-request", vec![1]).unwrap_err();
        assert!(failure.contains("not trusted"), "{failure}");
        assert_eq!(served.join().unwrap(), None);
    }

    /// A deployed RP server signs a request for this API key. It checks the
    /// key, its `api_access` relation, and the domain proof, end to end. Opt in:
    ///
    /// ```sh
    /// LIVE_RP_ADDRESS=127.0.0.1:4987 LIVE_RP_FINGERPRINTS=<fp>,<fp> \
    /// LIVE_RP_API_KEY_FILE=<file> cargo test -p tallyowl-head --lib \
    ///   linkkeys_rp::tests::a_deployed_rp_server_signs -- --ignored
    /// ```
    #[test]
    #[ignore = "needs a deployed LinkKeys RP server; see the comment"]
    fn a_deployed_rp_server_signs_a_request_for_this_key() {
        let variable = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("set {name}"));
        let key = std::fs::read_to_string(variable("LIVE_RP_API_KEY_FILE")).expect("the key file");
        let caller = TcpRpCaller::new(
            variable("LIVE_RP_ADDRESS"),
            variable("LIVE_RP_FINGERPRINTS")
                .split(',')
                .map(str::to_string)
                .collect(),
            key.trim().to_string(),
        );
        let reply = caller
            .call("sign-request", sign_request())
            .unwrap_or_else(|e| panic!("{e}"));
        let signed = decode_rp_sign_response(&reply).expect("a sign response");
        assert!(!signed.signed_request.is_empty());
    }
}
