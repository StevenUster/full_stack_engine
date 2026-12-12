//! Who and how, for the entries a request (or a command, or a job) writes:
//! the request id, the client address, the browser, web or API. Carried in
//! a task-local for the duration of the request, so the generated code and
//! the auth flows record it without passing it around.
//!
//! The context only exists in an app with the audit log — which is also how
//! code asks whether to log at all ([`active`]).

use std::future::Future;

use actix_web::body::MessageBody;
use actix_web::dev::{ServiceRequest, ServiceResponse};
use actix_web::middleware::Next;
use actix_web::{HttpMessage as _, HttpRequest};
use tracing_actix_web::RequestId;

/// How the current entries come about.
#[derive(Debug, Clone, Default)]
pub struct Context {
    /// `web`, `api`, `command:<name>`, `cron:<job>`, `system`.
    pub via: String,
    pub request_id: Option<String>,
    pub ip: Option<String>,
    pub user_agent: Option<String>,
}

tokio::task_local! {
    static CONTEXT: Context;
}

/// Whether this runs in an app with the audit log (inside a request, a
/// command or a job of one).
#[must_use]
pub fn active() -> bool {
    CONTEXT.try_with(|_| ()).is_ok()
}

/// The current context, when the audit log is on.
#[must_use]
pub fn current() -> Option<Context> {
    CONTEXT.try_with(Clone::clone).ok()
}

/// Runs `f` with `context` — for commands, jobs and anything else outside a
/// request.
pub async fn scope<F: Future>(context: Context, f: F) -> F::Output {
    CONTEXT.scope(context, f).await
}

/// A system context (`via` e.g. `command:seed-defaults`).
#[must_use]
pub fn system(via: impl Into<String>) -> Context {
    Context {
        via: via.into(),
        ..Context::default()
    }
}

/// The longest user agent kept.
const MAX_USER_AGENT: usize = 300;

/// The request's context.
pub(crate) fn of_request(req: &HttpRequest) -> Context {
    let user_agent = req
        .headers()
        .get(actix_web::http::header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(|ua| ua.chars().take(MAX_USER_AGENT).collect());
    Context {
        via: if req.path().starts_with("/api/") || req.path() == "/api" {
            "api".into()
        } else {
            "web".into()
        },
        request_id: req.extensions().get::<RequestId>().map(ToString::to_string),
        ip: crate::rate_limiter::client_addr_of(req).map(|ip| ip.to_string()),
        user_agent,
    }
}

/// Puts the request's context in place for everything the request runs.
pub(crate) async fn middleware(
    req: ServiceRequest,
    next: Next<impl MessageBody + 'static>,
) -> Result<ServiceResponse<impl MessageBody>, actix_web::Error> {
    let context = of_request(req.request());
    CONTEXT.scope(context, next.call(req)).await
}
