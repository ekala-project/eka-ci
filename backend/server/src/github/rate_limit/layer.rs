//! Tower layer that holds requests while GitHub rate limits demand it and
//! records the rate-limit headers of every response.

use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Instant;

use futures::future::BoxFuture;
use http::{Request, Response, Uri};
use tower::{Layer, Service};
use tracing::debug;

use super::{RateLimitHeaders, RateLimitState, epoch_now};

/// Wraps a GitHub HTTP client with [`RateLimitState`] gating.
#[derive(Clone)]
pub(crate) struct RateLimitLayer {
    state: Arc<RateLimitState>,
}

impl RateLimitLayer {
    pub(crate) fn new(state: Arc<RateLimitState>) -> Self {
        Self { state }
    }
}

impl<S> Layer<S> for RateLimitLayer {
    type Service = RateLimitService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        RateLimitService {
            inner,
            state: self.state.clone(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct RateLimitService<S> {
    inner: S,
    state: Arc<RateLimitState>,
}

impl<S, ReqBody, ResBody> Service<Request<ReqBody>> for RateLimitService<S>
where
    S: Service<Request<ReqBody>, Response = Response<ResBody>> + Clone + Send + 'static,
    S::Future: Send + 'static,
    ReqBody: Send + 'static,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = BoxFuture<'static, Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: Request<ReqBody>) -> Self::Future {
        // Take the service that was polled ready; leave a fresh clone.
        let clone = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, clone);
        let state = self.state.clone();
        Box::pin(async move {
            let wait = state.reserve(resource_for(req.uri()), Instant::now());
            if !wait.is_zero() {
                debug!(?wait, uri = %req.uri(), "delaying GitHub request for rate limit");
                tokio::time::sleep(wait).await;
            }
            let response = inner.call(req).await?;
            let headers = RateLimitHeaders::from_headers(response.headers());
            state.observe(response.status(), &headers, Instant::now(), epoch_now());
            Ok(response)
        })
    }
}

/// The rate-limit budget a request counts against, judged from its path.
fn resource_for(uri: &Uri) -> &'static str {
    if uri.path().ends_with("/graphql") {
        "graphql"
    } else {
        "core"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn graphql_requests_use_graphql_budget() {
        let gql: Uri = "https://api.github.com/graphql".parse().unwrap();
        let rest: Uri = "https://api.github.com/repos/o/r/check-runs"
            .parse()
            .unwrap();
        let relative: Uri = "/graphql".parse().unwrap();
        assert_eq!(resource_for(&gql), "graphql");
        assert_eq!(resource_for(&relative), "graphql");
        assert_eq!(resource_for(&rest), "core");
    }
}
