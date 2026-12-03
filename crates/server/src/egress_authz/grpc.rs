//! Envoy's `envoy.service.auth.v3.Authorization` over [`EgressAuthz`].

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use envoy_types::ext_authz::v3::pb::{
    Authorization, AuthorizationServer, CheckRequest, CheckResponse, HeaderAppendAction,
    HttpStatusCode,
};
use envoy_types::ext_authz::v3::{
    CheckRequestExt, CheckResponseExt, DeniedHttpResponseBuilder, OkHttpResponseBuilder,
};
use envoy_types::pb::envoy::config::core::v3::{address, socket_address::PortSpecifier};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tonic::{Request, Response, Status};
use tracing::info;

use super::service::{EgressAuthz, Verdict, ZoneRequest};

/// The context extension a dedicated gateway's `ext_authz` filter sets to its
/// zone. The shared zone gateway sets none.
const ZONE_EXTENSION: &str = "zone";

/// The context extension a dedicated gateway's route chain sets to its host.
const ROUTE_EXTENSION: &str = "route";

/// The gRPC metadata a zone gateway's pass-through listeners send their zone
/// in: a network `ext_authz` filter has no context extensions. As trusted as
/// [`ZONE_EXTENSION`], since both come with the gateway's bearer token.
pub(super) const FORWARD_ZONE_METADATA: &str = "x-moatless-forward-zone";

struct AuthzService {
    authz: Arc<EgressAuthz>,
    /// `Bearer <EGRESS_AUTHZ_TOKEN>`, compared with the call's metadata.
    expected: String,
}

#[tonic::async_trait]
impl Authorization for AuthzService {
    async fn check(
        &self,
        request: Request<CheckRequest>,
    ) -> Result<Response<CheckResponse>, Status> {
        let presented = request
            .metadata()
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        if !constant_time_eq(presented.as_bytes(), self.expected.as_bytes()) {
            return Err(Status::unauthenticated(
                "This listener answers zone gateways only",
            ));
        }
        let forward_zone = request
            .metadata()
            .get(FORWARD_ZONE_METADATA)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let response = match zone_request(request.get_ref(), forward_zone) {
            Ok(zone_request) => respond(self.authz.check(&zone_request).await),
            Err(message) => respond(Verdict::Deny {
                status: 400,
                message,
            }),
        };
        Ok(Response::new(response))
    }
}

/// The [`ZoneRequest`] a `CheckRequest` describes, or why it describes none.
/// A network filter's check carries no HTTP request: a pass-through listener
/// sends one per TLS connection, named by its SNI. `forward_zone` is the
/// [`FORWARD_ZONE_METADATA`] value.
fn zone_request(check: &CheckRequest, forward_zone: Option<String>) -> Result<ZoneRequest, String> {
    let attributes = check
        .attributes
        .as_ref()
        .ok_or("The check carries no attributes")?;
    let terminated = attributes.context_extensions.get(ZONE_EXTENSION).cloned();
    let pass_through = terminated.is_none();
    let route = attributes
        .context_extensions
        .get(ROUTE_EXTENSION)
        .map(|host| host.to_ascii_lowercase());
    let zone = terminated.or(forward_zone);
    let source: IpAddr = check
        .get_client_address()
        .ok_or("The check carries no source address")?
        .parse()
        .map_err(|e| format!("The source address is not an IP: {e}"))?;
    let listener_port = attributes
        .destination
        .as_ref()
        .and_then(|peer| peer.address.as_ref())
        .and_then(|address| match &address.address {
            Some(address::Address::SocketAddress(socket)) => match socket.port_specifier {
                Some(PortSpecifier::PortValue(port)) => u16::try_from(port).ok(),
                _ => None,
            },
            _ => None,
        });
    let Some(http) = attributes
        .request
        .as_ref()
        .and_then(|request| request.http.as_ref())
    else {
        return Ok(ZoneRequest {
            zone,
            pass_through,
            route,
            source,
            host: attributes
                .tls_session
                .as_ref()
                .map_or_default(|tls| tls.sni.to_ascii_lowercase()),
            port: listener_port,
            method: String::new(),
            path: String::new(),
            headers: Vec::new(),
            body: Vec::new(),
            body_complete: true,
        });
    };
    let body = if http.raw_body.is_empty() {
        http.body.clone().into_bytes()
    } else {
        http.raw_body.clone()
    };
    let header = |name: &str| http.headers.get(name).map(String::as_str);
    let declared = header("content-length").and_then(|len| len.trim().parse::<usize>().ok());
    let body_complete = header("x-envoy-auth-partial-body") != Some("true")
        && declared.map_or(
            !(body.is_empty() && header("transfer-encoding").is_some()),
            |len| len == body.len(),
        );
    let port = http
        .host
        .rsplit_once(':')
        .and_then(|(_, port)| port.parse().ok())
        .or(listener_port);
    Ok(ZoneRequest {
        zone,
        pass_through,
        route,
        source,
        host: http.host.clone(),
        port,
        method: http.method.clone(),
        path: http.path.clone(),
        headers: http
            .headers
            .iter()
            .map(|(name, value)| (name.to_ascii_lowercase(), value.clone()))
            .collect(),
        body,
        body_complete,
    })
}

fn respond(verdict: Verdict) -> CheckResponse {
    let mut response = CheckResponse::new();
    match verdict {
        Verdict::Allow { headers, remove } => {
            let mut ok = OkHttpResponseBuilder::new();
            for (name, value) in headers {
                ok.add_header(
                    name,
                    value,
                    Some(HeaderAppendAction::OverwriteIfExistsOrAdd),
                    false,
                );
            }
            for name in remove {
                ok.remove_header(name);
            }
            response.set_status(Status::ok("")).set_http_response(ok);
        }
        Verdict::Deny { status, message } => {
            let mut denied = DeniedHttpResponseBuilder::new();
            denied
                .set_http_status(http_status(status))
                .set_body(serde_json::json!({ "message": message }).to_string())
                .add_header("content-type", "application/json", None, false);
            response
                .set_status(Status::permission_denied(message))
                .set_http_response(denied);
        }
    }
    response
}

fn http_status(status: u16) -> HttpStatusCode {
    match status {
        400 => HttpStatusCode::BadRequest,
        404 => HttpStatusCode::NotFound,
        413 => HttpStatusCode::PayloadTooLarge,
        424 => HttpStatusCode::FailedDependency,
        503 => HttpStatusCode::ServiceUnavailable,
        _ => HttpStatusCode::Forbidden,
    }
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .fold(0u8, |acc, (l, r)| acc | (l ^ r))
            == 0
}

/// Spawn the `ext_authz` listener on `port`, for the root supervisor to own.
pub(crate) fn spawn_egress_authz_server(
    port: u16,
    token: &str,
    authz: Arc<EgressAuthz>,
    cancel: CancellationToken,
) -> JoinHandle<()> {
    let service = AuthzService {
        authz,
        expected: format!("Bearer {token}"),
    };
    tokio::spawn(async move {
        let addr = SocketAddr::from(([0, 0, 0, 0], port));
        info!(port, "Starting egress zone ext_authz server");
        if let Err(e) = tonic::transport::Server::builder()
            .add_service(AuthorizationServer::new(service))
            .serve_with_shutdown(addr, async move { cancel.cancelled().await })
            .await
        {
            tracing::error!(error = %e, "Egress zone ext_authz server failed");
        }
    })
}

#[cfg(test)]
mod tests {
    use envoy_types::pb::envoy::config::core::v3::{Address, SocketAddress};
    use envoy_types::pb::envoy::service::auth::v3::AttributeContext;
    use envoy_types::pb::envoy::service::auth::v3::attribute_context::{
        HttpRequest, Peer, Request as AttrRequest, TlsSession,
    };

    use super::*;

    fn peer(ip: &str, port: u32) -> Peer {
        Peer {
            address: Some(Address {
                address: Some(address::Address::SocketAddress(SocketAddress {
                    address: ip.to_string(),
                    port_specifier: Some(PortSpecifier::PortValue(port)),
                    ..Default::default()
                })),
            }),
            ..Default::default()
        }
    }

    fn check(ip: &str, zone: Option<&str>) -> CheckRequest {
        CheckRequest {
            attributes: Some(AttributeContext {
                source: Some(Peer {
                    address: Some(Address {
                        address: Some(address::Address::SocketAddress(SocketAddress {
                            address: ip.to_string(),
                            ..Default::default()
                        })),
                    }),
                    ..Default::default()
                }),
                request: Some(AttrRequest {
                    http: Some(HttpRequest {
                        method: "POST".to_string(),
                        host: "api.example.com:443".to_string(),
                        path: "/v1/cases?x=1".to_string(),
                        body: "{}".to_string(),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                context_extensions: zone
                    .map_or_default(|z| [(ZONE_EXTENSION.to_string(), z.to_string())].into()),
                ..Default::default()
            }),
        }
    }

    #[test]
    fn a_check_names_the_zone_source_and_request() {
        let request = zone_request(&check("10.0.1.5", Some("smoke")), None).unwrap();
        assert_eq!(request.zone.as_deref(), Some("smoke"));
        assert_eq!(request.source.to_string(), "10.0.1.5");
        assert_eq!(request.host, "api.example.com:443");
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/v1/cases?x=1");
        assert_eq!(&request.body[..], b"{}");

        assert_eq!(request.port, Some(443));

        assert!(request.body_complete, "no length and no transfer-encoding");
        assert!(zone_request(&check("not-an-ip", Some("smoke")), None).is_err());
    }

    #[test]
    fn a_route_chain_check_names_its_route() {
        let mut routed = check("10.0.1.5", Some("smoke"));
        let extensions = &mut routed.attributes.as_mut().unwrap().context_extensions;
        extensions.insert(ROUTE_EXTENSION.to_string(), "API.example.com".to_string());
        let request = zone_request(&routed, None).unwrap();
        assert_eq!(request.route.as_deref(), Some("api.example.com"));
        assert_eq!(
            zone_request(&check("10.0.1.5", Some("smoke")), None)
                .unwrap()
                .route,
            None
        );
    }

    #[test]
    fn a_shared_gateway_connect_names_no_zone_and_keeps_the_port() {
        let mut connect = check("10.0.1.5", None);
        let http = connect
            .attributes
            .as_mut()
            .and_then(|a| a.request.as_mut())
            .and_then(|r| r.http.as_mut())
            .unwrap();
        http.method = "CONNECT".to_string();
        http.host = "pypi.org:443".to_string();
        http.path = String::new();
        http.body = String::new();
        let request = zone_request(&connect, None).unwrap();
        assert_eq!(request.zone, None);
        assert_eq!(request.method, "CONNECT");
        assert_eq!(request.host, "pypi.org:443");
        assert_eq!(request.port, Some(443));
        assert!(request.body.is_empty());
    }

    #[test]
    fn a_network_check_is_named_by_its_sni_and_listener_port() {
        let mut tls = check("10.0.1.5", None);
        let attributes = tls.attributes.as_mut().unwrap();
        attributes.request = None;
        attributes.tls_session = Some(TlsSession {
            sni: "PyPI.org".to_string(),
        });
        attributes.destination = Some(peer("172.20.0.51", 443));
        let request = zone_request(&tls, None).unwrap();
        assert_eq!(request.zone, None);
        assert_eq!(request.host, "pypi.org");
        assert_eq!(request.port, Some(443));
        assert!(request.method.is_empty());
        assert!(request.forwarded());

        tls.attributes.as_mut().unwrap().tls_session = None;
        assert_eq!(
            zone_request(&tls, None).unwrap().host,
            "",
            "a ClientHello without SNI"
        );
    }

    /// A zone gateway's pass-through listener names its zone in metadata, and
    /// a context extension still marks a terminated route.
    #[test]
    fn a_pass_through_check_takes_its_zone_from_the_metadata() {
        let mut tls = check("10.0.1.5", None);
        let attributes = tls.attributes.as_mut().unwrap();
        attributes.request = None;
        attributes.tls_session = Some(TlsSession {
            sni: "pypi.org".to_string(),
        });
        let request = zone_request(&tls, Some("nonprod".to_string())).unwrap();
        assert_eq!(request.zone.as_deref(), Some("nonprod"));
        assert!(request.pass_through);
        assert!(request.forwarded());

        let terminated = zone_request(&check("10.0.1.5", Some("smoke")), Some("x".into())).unwrap();
        assert_eq!(terminated.zone.as_deref(), Some("smoke"));
        assert!(!terminated.forwarded());
    }

    #[test]
    fn plain_http_without_a_port_takes_the_listeners() {
        let mut plain = check("10.0.1.5", None);
        let attributes = plain.attributes.as_mut().unwrap();
        attributes.destination = Some(peer("172.20.0.51", 80));
        let http = attributes.request.as_mut().unwrap().http.as_mut().unwrap();
        http.method = "GET".to_string();
        http.host = "deb.debian.org".to_string();
        let request = zone_request(&plain, None).unwrap();
        assert_eq!(request.port, Some(80));
        assert!(request.forwarded());
    }

    #[test]
    fn a_body_shorter_than_its_length_or_marked_partial_is_incomplete() {
        let with = |headers: &[(&str, &str)]| {
            let mut check = check("10.0.1.5", Some("smoke"));
            let http = check
                .attributes
                .as_mut()
                .and_then(|a| a.request.as_mut())
                .and_then(|r| r.http.as_mut())
                .unwrap();
            http.headers = headers
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect();
            zone_request(&check, None).unwrap().body_complete
        };
        assert!(with(&[("content-length", "2")]));
        assert!(!with(&[("content-length", "4096")]));
        assert!(!with(&[
            ("content-length", "2"),
            ("x-envoy-auth-partial-body", "true")
        ]));
        assert!(with(&[("transfer-encoding", "chunked")]));
        assert!(with(&[]), "an HTTP/2 request may carry no length");
    }

    #[test]
    fn a_verdict_becomes_an_ok_or_a_denied_response() {
        let allowed = respond(Verdict::Allow {
            headers: vec![("authorization".into(), "Bearer s".into())],
            remove: vec!["cookie".into()],
        });
        assert_eq!(allowed.status.unwrap().code, 0);
        let denied = respond(Verdict::Deny {
            status: 403,
            message: "no".into(),
        });
        assert_eq!(
            denied.status.unwrap().code,
            i32::from(tonic::Code::PermissionDenied)
        );
    }

    #[test]
    fn tokens_compare_whole() {
        assert!(constant_time_eq(b"Bearer abc", b"Bearer abc"));
        assert!(!constant_time_eq(b"Bearer abc", b"Bearer abd"));
        assert!(!constant_time_eq(b"Bearer ab", b"Bearer abc"));
    }
}
