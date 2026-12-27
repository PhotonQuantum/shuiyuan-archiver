use std::time::{Duration, Instant};

use reqwest::header::{HeaderValue, LOCATION};
use reqwest::{Method, Request, Response, StatusCode};
use reqwest_middleware::{Error, Result};
use reqwest_middleware::{Middleware, Next};
use task_local_extensions::Extensions;
use tracing::warn;

use crate::client::with_timeout;

/// Reqwest's built-in redirect handling doesn't know about User-Api-Key.
/// Check each GET independently, including redirects to storage providers.
pub struct ForumAuth(HeaderValue);

impl ForumAuth {
    pub fn new(token: &str) -> crate::error::Result<Self> {
        let mut value =
            HeaderValue::from_str(token).map_err(|_| crate::error::Error::InvalidToken)?;
        value.set_sensitive(true);
        Ok(Self(value))
    }

    fn authorize(&self, req: &mut Request) {
        let url = req.url();
        if url.scheme() == "https"
            && url.host_str() == Some("shuiyuan.sjtu.edu.cn")
            && url.port().is_none()
        {
            req.headers_mut().insert("user-api-key", self.0.clone());
        } else {
            req.headers_mut().remove("user-api-key");
        }
    }
}

#[async_trait::async_trait]
impl Middleware for ForumAuth {
    async fn handle(
        &self,
        mut req: Request,
        extensions: &mut Extensions,
        next: Next<'_>,
    ) -> Result<Response> {
        let timeout = req.timeout().copied();
        for _ in 0..10 {
            self.authorize(&mut req);
            let get = req.method() == Method::GET;
            let resp = next
                .clone()
                .run(req, extensions)
                .await
                .map_err(|e| match e {
                    Error::Reqwest(e) => Error::Reqwest(e.without_url()),
                    e => e,
                })?;
            if !resp.status().is_redirection() || !get {
                return Ok(resp);
            }
            let url = resp
                .headers()
                .get(LOCATION)
                .and_then(|value| value.to_str().ok())
                .and_then(|location| resp.url().join(location).ok())
                .filter(|url| matches!(url.scheme(), "http" | "https"))
                .ok_or_else(|| Error::middleware(crate::error::Error::InvalidRedirect))?;
            req = Request::new(Method::GET, url);
            *req.timeout_mut() = timeout;
        }
        Err(Error::middleware(crate::error::Error::InvalidRedirect))
    }
}

pub struct RetryMiddleware<C> {
    rate_limit_callback: C,
    rate_limit_lock: tokio::sync::RwLock<()>,
}

pub struct BypassThrottle(pub bool);

impl<C> RetryMiddleware<C> {
    pub fn new(rate_limit_callback: C) -> Self {
        Self {
            rate_limit_callback,
            rate_limit_lock: Default::default(),
        }
    }
}

#[async_trait::async_trait]
impl<C> Middleware for RetryMiddleware<C>
where
    C: 'static + Fn(u64) + Send + Sync,
{
    async fn handle(
        &self,
        req: Request,
        extensions: &mut Extensions,
        next: Next<'_>,
    ) -> Result<Response> {
        loop {
            let duplicate_request = req.try_clone().expect("Request object is not clonable");

            let bypass_throttle = extensions
                .get::<BypassThrottle>()
                .map(|BypassThrottle(b)| *b)
                .unwrap_or_default();
            if !bypass_throttle {
                drop(self.rate_limit_lock.read().await); // ensure no rate limit in effect
            }

            let result = next.clone().run(duplicate_request, extensions).await;
            break match result {
                Ok(payload) if payload.status() == StatusCode::TOO_MANY_REQUESTS => {
                    warn!(host=?payload.url().host_str(), "TOO MANY REQUESTS");
                    let retry_after =
                        payload
                            .headers()
                            .get("retry-after")
                            .and_then(|retry_after| {
                                retry_after.to_str().unwrap_or_default().parse::<u64>().ok()
                            });
                    if let Some(retry_after) = retry_after {
                        // Lock all other requests.
                        let before_lock = Instant::now();

                        let _guard = self.rate_limit_lock.write().await;

                        let elapsed = before_lock.elapsed();
                        let retry_after = retry_after.saturating_sub(elapsed.as_secs());

                        if retry_after != 0 {
                            (self.rate_limit_callback)(retry_after + 1);
                            tokio::time::sleep(Duration::from_secs(retry_after + 1)).await;
                        }
                        continue;
                    }
                    Ok(payload)
                }
                _ => result,
            };
        }
    }
}

#[derive(Debug, Copy, Clone)]
pub struct TimeoutMiddleware(Duration);

impl TimeoutMiddleware {
    pub const fn new(timeout: Duration) -> Self {
        Self(timeout)
    }
}

#[async_trait::async_trait]
impl Middleware for TimeoutMiddleware {
    async fn handle(
        &self,
        req: Request,
        extensions: &mut Extensions,
        next: Next<'_>,
    ) -> Result<Response> {
        with_timeout(next.run(req, extensions), self.0)
            .await
            .map_err(Error::middleware)
    }
}

#[cfg(test)]
mod tests {
    use super::{ForumAuth, Method, Request};

    #[test]
    fn key_is_scoped_to_the_https_forum_origin() {
        let auth = ForumAuth::new("synthetic").unwrap();
        let mut req = Request::new(
            Method::GET,
            "https://shuiyuan.sjtu.edu.cn:443/".parse().unwrap(),
        );
        auth.authorize(&mut req);
        assert!(req.headers()["user-api-key"].is_sensitive());
        for target in [
            "https://cdn.example.org/avatar.png",
            "https://shuiyuan.sjtu.edu.cn.example.org/",
            "http://shuiyuan.sjtu.edu.cn/",
            "https://shuiyuan.sjtu.edu.cn:8443/",
        ] {
            let mut external = req.try_clone().unwrap();
            *external.url_mut() = target.parse().unwrap();
            auth.authorize(&mut external);
            assert!(!external.headers().contains_key("user-api-key"));
        }
        assert!(ForumAuth::new("invalid\nkey").is_err());
    }
}
