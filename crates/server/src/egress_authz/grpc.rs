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

use moatless_core::egress_zones::gateway_token;

use super::service::{EgressAuthz, Verdict, ZoneRequest};

/// The context extension a gateway's route chain sets to its host.
const ROUTE_EXTENSION: &str = "route";

/// The context extension a route chain sets to the route's `methods`, joined
/// by commas, when the route limits them.
const METHODS_EXTENSION: &str = "methods";

/// The context extension a route chain sets to `true` for a host outside
/// the team, which [`ZoneRequest::outside`] describes.
const OUTSIDE_EXTENSION: &str = "outside";

/// The gRPC metadata each gateway sends its name in, with
/// `Bearer <`[`gateway_token`]`>` as `authorization`.
const GATEWAY_METADATA: &str = "x-moatless-gateway";

/// The chart's gateway name rule. Deliberately strict: a SHA-256 length
/// extension of one token yields a name with padding bytes, which this
/// refuses, rather than a valid gateway's token.
fn is_gateway_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 63
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !name.starts_with('-')
        && !name.ends_with('-')
}

struct AuthzService {
    authz: Arc<EgressAuthz>,
    /// `EGRESS_AUTHZ_TOKEN`, from which each gateway's token is derived.
    secret: String,
}

#[tonic::async_trait]
impl Authorization for AuthzService {
    async fn check(
        &self,
        request: Request<CheckRequest>,
    ) -> Result<Response<CheckResponse>, Status> {
        let metadata = |key: &str| {
            request
                .metadata()
                .get(key)
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
        };
        let gateway = metadata(GATEWAY_METADATA);
        let expected = format!("Bearer {}", gateway_token(&self.secret, gateway));
        if !is_gateway_name(gateway)
            || !constant_time_eq(metadata("authorization").as_bytes(), expected.as_bytes())
        {
            return Err(Status::unauthenticated(
                "This listener answers zone gateways only, each with its own token",
            ));
        }
        let response = match zone_request(request.get_ref(), gateway.to_string()) {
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
/// sends one per TLS connection, named by its SNI. `gateway` is the
/// authenticated [`GATEWAY_METADATA`] value.
fn zone_request(check: &CheckRequest, gateway: String) -> Result<ZoneRequest, String> {
    let attributes = check
        .attributes
        .as_ref()
        .ok_or("The check carries no attributes")?;
    let route = attributes
        .context_extensions
        .get(ROUTE_EXTENSION)
        .map(|host| host.to_ascii_lowercase());
    let pass_through = route.is_none();
    let route_methods = attributes
        .context_extensions
        .get(METHODS_EXTENSION)
        .map(|methods| methods.split(',').map(str::to_string).collect());
    let outside = route.is_some()
        && attributes
            .context_extensions
            .get(OUTSIDE_EXTENSION)
            .is_some_and(|v| v == "true");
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
            gateway: gateway.clone(),
            pass_through,
            route,
            route_methods,
            outside,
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
        gateway,
        pass_through,
        route,
        route_methods,
        outside,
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

/// Envoy's enum is numbered by the HTTP codes, so every refusal status maps
/// with no table to keep in step; one Envoy does not name falls back to 403.
fn http_status(status: u16) -> HttpStatusCode {
    HttpStatusCode::try_from(i32::from(status)).unwrap_or(HttpStatusCode::Forbidden)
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
        secret: token.to_string(),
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

    /// An HTTP check carrying `extension` (`(name, value)`) when given.
    fn check(ip: &str, extension: Option<(&str, &str)>) -> CheckRequest {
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
                context_extensions: extension
                    .map_or_default(|(k, v)| [(k.to_string(), v.to_string())].into()),
                ..Default::default()
            }),
        }
    }

    #[test]
    fn a_check_names_the_gateway_source_and_request() {
        let request = zone_request(&check("10.0.1.5", ROUTED), "smoke".into()).unwrap();
        assert_eq!(request.gateway, "smoke");
        assert_eq!(request.source.to_string(), "10.0.1.5");
        assert_eq!(request.host, "api.example.com:443");
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/v1/cases?x=1");
        assert_eq!(&request.body[..], b"{}");

        assert_eq!(request.port, Some(443));

        assert!(request.body_complete, "no length and no transfer-encoding");
        assert!(zone_request(&check("not-an-ip", ROUTED), "smoke".into()).is_err());
    }

    const ROUTED: Option<(&str, &str)> = Some((ROUTE_EXTENSION, "API.example.com"));

    #[test]
    fn a_route_check_is_terminated_and_any_other_passes_through() {
        let routed = zone_request(&check("10.0.1.5", ROUTED), "g".into()).unwrap();
        assert_eq!(routed.route.as_deref(), Some("api.example.com"));
        assert!(!routed.forwarded());

        let plain = zone_request(&check("10.0.1.5", None), "g".into()).unwrap();
        assert!(plain.pass_through);
    }

    #[test]
    fn a_route_names_the_methods_it_admits() {
        let mut limited = check("10.0.1.5", ROUTED);
        let extensions = &mut limited.attributes.as_mut().unwrap().context_extensions;
        extensions.insert(METHODS_EXTENSION.to_string(), "GET,HEAD".to_string());
        let request = zone_request(&limited, "g".into()).unwrap();
        assert_eq!(
            request.route_methods,
            Some(vec!["GET".into(), "HEAD".into()])
        );
        let open = zone_request(&check("10.0.1.5", ROUTED), "g".into()).unwrap();
        assert_eq!(open.route_methods, None);
    }

    #[test]
    fn only_a_route_is_marked_outside() {
        let mut outside = check("10.0.1.5", ROUTED);
        let extensions = &mut outside.attributes.as_mut().unwrap().context_extensions;
        extensions.insert(OUTSIDE_EXTENSION.to_string(), "true".to_string());
        assert!(zone_request(&outside, "g".into()).unwrap().outside);
        assert!(
            !zone_request(&check("10.0.1.5", ROUTED), "g".into())
                .unwrap()
                .outside
        );
        let pass_through = check("10.0.1.5", Some((OUTSIDE_EXTENSION, "true")));
        assert!(!zone_request(&pass_through, "g".into()).unwrap().outside);
    }

    #[test]
    fn a_connect_keeps_its_port() {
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
        let request = zone_request(&connect, "g".into()).unwrap();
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
        let request = zone_request(&tls, "g".into()).unwrap();
        assert_eq!(request.host, "pypi.org");
        assert_eq!(request.port, Some(443));
        assert!(request.method.is_empty());
        assert!(request.forwarded());

        tls.attributes.as_mut().unwrap().tls_session = None;
        assert_eq!(
            zone_request(&tls, "g".into()).unwrap().host,
            "",
            "a ClientHello without SNI"
        );
    }

    #[test]
    fn a_gateway_name_is_a_dns_label() {
        for good in ["shared", "prod-observability", "a1"] {
            assert!(is_gateway_name(good), "{good}");
        }
        for bad in [
            "",
            "-a",
            "a-",
            "Shared",
            "a.b",
            "a\u{80}\0b",
            &"a".repeat(64),
        ] {
            assert!(!is_gateway_name(bad), "{bad:?}");
        }
    }

    #[test]
    fn plain_http_without_a_port_takes_the_listeners() {
        let mut plain = check("10.0.1.5", None);
        let attributes = plain.attributes.as_mut().unwrap();
        attributes.destination = Some(peer("172.20.0.51", 80));
        let http = attributes.request.as_mut().unwrap().http.as_mut().unwrap();
        http.method = "GET".to_string();
        http.host = "deb.debian.org".to_string();
        let request = zone_request(&plain, "g".into()).unwrap();
        assert_eq!(request.port, Some(80));
        assert!(request.forwarded());
    }

    #[test]
    fn a_body_shorter_than_its_length_or_marked_partial_is_incomplete() {
        let with = |headers: &[(&str, &str)]| {
            let mut check = check("10.0.1.5", ROUTED);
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
            zone_request(&check, "g".into()).unwrap().body_complete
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
    fn a_refusal_keeps_its_http_status() {
        for (status, code) in [
            (400, HttpStatusCode::BadRequest),
            (404, HttpStatusCode::NotFound),
            (405, HttpStatusCode::MethodNotAllowed),
            (413, HttpStatusCode::PayloadTooLarge),
            (414, HttpStatusCode::UriTooLong),
            (424, HttpStatusCode::FailedDependency),
            (503, HttpStatusCode::ServiceUnavailable),
            (403, HttpStatusCode::Forbidden),
            (499, HttpStatusCode::Forbidden),
        ] {
            assert_eq!(http_status(status), code, "status {status}");
        }
    }

    #[test]
    fn tokens_compare_whole() {
        assert!(constant_time_eq(b"Bearer abc", b"Bearer abc"));
        assert!(!constant_time_eq(b"Bearer abc", b"Bearer abd"));
        assert!(!constant_time_eq(b"Bearer ab", b"Bearer abc"));
    }
}
