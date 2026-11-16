//! Which site a request is for — read from its host — and the cross-site
//! request guard tenancy adds.
//!
//! The middleware runs on every request of every app; without tenancy it
//! passes the request on untouched.

use actix_web::body::{EitherBody, MessageBody};
use actix_web::dev::{ServiceRequest, ServiceResponse};
use actix_web::http::{Method, header};
use actix_web::middleware::Next;
use actix_web::{HttpMessage as _, web};

use super::{Site, TenancyState};

/// What a host names.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum HostKind {
    Portal,
    Tenant(String),
    /// Anything else: another domain, an IP address, a deeper subdomain.
    Unknown,
}

/// `host` without its port and trailing dot, lower-case. `None` for an IP
/// address (bracketed IPv6 included): sites are reached by name.
pub(crate) fn normalize_host(host: &str) -> Option<String> {
    let host = host.trim().to_ascii_lowercase();
    if host.starts_with('[') {
        return None;
    }
    let host = match host.rsplit_once(':') {
        Some((name, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => {
            name.to_string()
        }
        _ => host,
    };
    let host = host.trim_end_matches('.').to_string();
    if host.is_empty() || host.contains(':') || host.parse::<std::net::IpAddr>().is_ok() {
        return None;
    }
    Some(host)
}

/// Sorts a request's host against `domain` (already normalized).
pub(crate) fn classify(host: &str, domain: &str) -> HostKind {
    let Some(host) = normalize_host(host) else {
        return HostKind::Unknown;
    };
    if host == domain {
        return HostKind::Portal;
    }
    match host
        .strip_suffix(domain)
        .and_then(|rest| rest.strip_suffix('.'))
    {
        Some(label) if super::portal::is_valid_label(label) => HostKind::Tenant(label.to_string()),
        _ => HostKind::Unknown,
    }
}

/// The host the client asked for: `X-Forwarded-Host` when the request came
/// through a trusted proxy (`TRUSTED_PROXIES`), else `Host`.
fn request_host(req: &ServiceRequest) -> String {
    let headers = req.headers();
    let from_trusted_proxy = req
        .peer_addr()
        .zip(req.app_data::<crate::rate_limiter::TrustedProxies>())
        .is_some_and(|(peer, proxies)| proxies.contains(peer.ip()));
    if from_trusted_proxy
        && let Some(forwarded) = headers
            .get("x-forwarded-host")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(',').next())
    {
        return forwarded.trim().to_string();
    }
    headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .or_else(|| req.uri().authority().map(ToString::to_string))
        .unwrap_or_else(|| req.connection_info().host().to_string())
}

/// True when a state-changing request comes from another origin — another
/// tenant's page, the portal's, any site. Browsers say so in `Sec-Fetch-Site`
/// (or, older ones, in `Origin`); a client that sends neither is no browser
/// and carries no ambient session to abuse.
///
/// `SameSite=Strict` cookies alone don't stop this here: every subdomain of
/// `DOMAIN` is the *same site*, so a page on one tenant's subdomain would
/// otherwise post to another's (or to the portal's account settings) with the
/// victim's cookie attached.
fn is_cross_origin(req: &ServiceRequest, host: &str, protocol: &str) -> bool {
    if matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS) {
        return false;
    }
    let headers = req.headers();
    if let Some(site) = headers.get("sec-fetch-site").and_then(|v| v.to_str().ok()) {
        return !matches!(site, "same-origin" | "none");
    }
    if let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
        return !origin.eq_ignore_ascii_case(&format!("{protocol}://{host}"));
    }
    false
}

/// Resolves the request's [`Site`] (404 for a host that is none), refuses
/// cross-origin writes. Without tenancy: passes the request on.
pub(crate) async fn middleware(
    req: ServiceRequest,
    next: Next<impl MessageBody + 'static>,
) -> Result<ServiceResponse<EitherBody<impl MessageBody>>, actix_web::Error> {
    let Some(state) = req.app_data::<web::Data<TenancyState>>().cloned() else {
        return next
            .call(req)
            .await
            .map(ServiceResponse::map_into_left_body);
    };
    // Refusals are answered here as responses (not errors), so they pass
    // back out through `ErrorHandlers` and get the theme's error page.
    let refuse = |req: ServiceRequest, err: actix_web::Error| {
        Ok(req.error_response(err).map_into_right_body())
    };
    let host = request_host(&req);
    let site = match classify(&host, &state.domain_host) {
        HostKind::Portal => Some(Site::Portal(state.portal.clone())),
        HostKind::Tenant(slug) => match state.registry.get(&slug).await {
            Ok(tenant) => tenant.map(Site::Tenant),
            Err(err) => return refuse(req, err.into()),
        },
        HostKind::Unknown => None,
    };
    match site {
        Some(site) => {
            if let Some(tenant) = site.tenant() {
                tracing::Span::current().record("tenant", tenant.slug.as_str());
            }
            req.extensions_mut().insert(site);
        }
        // The probes answer on any host: a container runtime asks by IP.
        None if matches!(req.path(), "/healthz" | "/readyz") => {}
        None => return refuse(req, actix_web::error::ErrorNotFound("no such site")),
    }
    if is_cross_origin(&req, &host, &state.protocol) {
        return refuse(
            req,
            actix_web::error::ErrorForbidden("cross-origin request"),
        );
    }
    next.call(req)
        .await
        .map(ServiceResponse::map_into_left_body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_are_sorted_into_portal_tenant_and_unknown() {
        let domain = "app.example.de";
        assert_eq!(classify("app.example.de", domain), HostKind::Portal);
        assert_eq!(classify("APP.Example.DE:443", domain), HostKind::Portal);
        assert_eq!(classify("app.example.de.", domain), HostKind::Portal);
        assert_eq!(
            classify("acme.app.example.de", domain),
            HostKind::Tenant("acme".into())
        );
        assert_eq!(
            classify("Acme.App.Example.de:8080", domain),
            HostKind::Tenant("acme".into())
        );
        for unknown in [
            "a.b.app.example.de",
            "evil-app.example.de",
            "example.de",
            "app.example.de.evil.com",
            "-x.app.example.de",
            "127.0.0.1",
            "127.0.0.1:8080",
            "[::1]:8080",
            "::1",
            "",
        ] {
            assert_eq!(classify(unknown, domain), HostKind::Unknown, "{unknown}");
        }
    }
}
