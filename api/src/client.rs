// SPDX-License-Identifier: GPL-3.0-or-later

use std::borrow::Cow;
use std::fmt;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use serde::Deserialize;
use serde::de::DeserializeOwned;

use crate::error::{ApiCode, Error, Result};

/// Base URL the shipped app falls back to when its mirror discovery finds
/// nothing. The app resolves mirrors through a chain of fetchers (a constant,
/// then `config/urls`, then a remote list) because the domain gets blocked;
/// [`ClientBuilder::base_urls`] exists for the same reason.
pub const DEFAULT_BASE_URL: &str = "https://api-s.anixsekai.com/";

/// The Android client's public identification, used only where the service
/// refuses an honest AniRust vote. Reads, searches and playback keep the
/// application's own name.
pub(crate) const ANIXART_APP_USER_AGENT: &str =
    "AnixartApp/10.0-26090418 (Android 14; SDK 34; x86_64; OnePlus NE2210; ru)";

/// Value the app sends for the `API-Version` header on `search/releases`.
/// Without it that endpoint answers with the older v1 shape.
pub(crate) const SEARCH_API_VERSION: &str = "v2";

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(20);
const DEFAULT_MAX_RETRIES: u32 = 2;
const RETRY_BASE_DELAY: Duration = Duration::from_millis(250);

/// Wraps a response payload alongside the `code` every Anixart body carries.
///
/// Flattening lets one deserialization pass both validate the status and
/// produce the payload, instead of parsing the body twice.
#[derive(Deserialize)]
struct Envelope<T> {
    code: i32,
    #[serde(flatten)]
    payload: T,
}

/// Payload for endpoints that answer with nothing but a `code` — the various
/// `add`/`delete`/`watch` mutations.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
pub struct Ack {}

pub struct ClientBuilder {
    base_urls: Vec<String>,
    token: Option<String>,
    timeout: Duration,
    max_retries: u32,
    user_agent: Cow<'static, str>,
}

impl Default for ClientBuilder {
    fn default() -> Self {
        Self {
            base_urls: vec![DEFAULT_BASE_URL.to_owned()],
            token: None,
            timeout: DEFAULT_TIMEOUT,
            max_retries: DEFAULT_MAX_RETRIES,
            user_agent: Cow::Borrowed(concat!("AniRust/", env!("CARGO_PKG_VERSION"))),
        }
    }
}

impl ClientBuilder {
    /// Candidate base URLs, tried in order when a request fails transiently.
    /// A missing trailing slash is added, since paths resolve relative to it.
    #[must_use]
    pub fn base_urls<I, S>(mut self, urls: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.base_urls = urls
            .into_iter()
            .map(|u| {
                let mut s: String = u.into();
                if !s.ends_with('/') {
                    s.push('/');
                }
                s
            })
            .collect();
        self
    }

    #[must_use]
    pub fn token(mut self, token: impl Into<String>) -> Self {
        self.token = Some(token.into());
        self
    }

    #[must_use]
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Retries per base URL for transient failures. 0 disables retrying.
    #[must_use]
    pub fn max_retries(mut self, n: u32) -> Self {
        self.max_retries = n;
        self
    }

    #[must_use]
    pub fn user_agent(mut self, ua: impl Into<Cow<'static, str>>) -> Self {
        self.user_agent = ua.into();
        self
    }

    pub fn build(self) -> Result<Client> {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .referer(false)
            .timeout(self.timeout)
            .user_agent(self.user_agent.as_ref())
            .build()?;

        // Parsed once at construction so every request avoids re-parsing, and
        // a malformed override is reported here rather than on first use.
        let base_urls = if self.base_urls.is_empty() {
            vec![DEFAULT_BASE_URL.to_owned()]
        } else {
            self.base_urls
        };
        let base_urls = base_urls
            .iter()
            .map(|u| url::Url::parse(u))
            .collect::<std::result::Result<Vec<_>, _>>()?;

        Ok(Client {
            http,
            base_urls,
            auth: Arc::new(RwLock::new(Auth {
                token: self.token.filter(|s| !s.trim().is_empty()),
                generation: 0,
            })),
            generation: None,
            max_retries: self.max_retries,
        })
    }
}

struct Auth {
    token: Option<String>,
    generation: u64,
}

/// Anixart API client.
///
/// Authentication is a `token` **query parameter**, not a header. Endpoints
/// that need one call [`Client::require_token`] first, so an anonymous client
/// fails with [`Error::Unauthenticated`] rather than a puzzling API refusal.
///
/// Cloning is cheap — the underlying `reqwest::Client` shares its connection
/// pool.
///
/// Clones share the token as well as the pool. Signing in happens once and has
/// to reach every request the application is going to make, including the ones
/// held by tasks that were handed a clone before anyone had signed in.
#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    base_urls: Vec<url::Url>,
    auth: Arc<RwLock<Auth>>,
    generation: Option<u64>,
    max_retries: u32,
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client")
            .field("base_urls", &self.base_urls)
            // Never render the token.
            .field("authenticated", &self.is_authenticated())
            .field("max_retries", &self.max_retries)
            .finish()
    }
}

impl Client {
    #[must_use]
    pub fn builder() -> ClientBuilder {
        ClientBuilder::default()
    }

    /// Anonymous client against the default base URL.
    pub fn new() -> Result<Self> {
        ClientBuilder::default().build()
    }

    #[must_use]
    pub fn is_authenticated(&self) -> bool {
        self.require_token().is_ok()
    }

    #[must_use]
    pub fn token(&self) -> Option<String> {
        self.current_auth().ok()?.token.clone()
    }

    /// Signs the client in, or out with `None`.
    ///
    /// Takes `&self` because every clone shares one token: a session that only
    /// reached the clone it was set on would be a session that works for
    /// whichever request happened to hold the right copy.
    /// A handle from [`Self::for_session`] can change only its own session,
    /// and is invalidated by that change.
    pub fn set_token(&self, token: Option<String>) {
        let mut auth = self
            .auth
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.generation.is_none_or(|g| g == auth.generation) {
            auth.token = token.filter(|s| !s.trim().is_empty());
            auth.generation = auth.generation.wrapping_add(1);
        }
    }

    /// Bind background work to the current session before scheduling it.
    /// Even signing back in with the same token invalidates this handle.
    #[must_use]
    pub fn for_session(&self) -> Self {
        let mut client = self.clone();
        client.generation.get_or_insert_with(|| {
            self.auth
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .generation
        });
        client
    }

    /// Check again on the UI thread before applying a background result.
    #[must_use]
    pub fn is_current(&self) -> bool {
        self.current_auth().is_ok()
    }

    fn current_auth(&self) -> Result<std::sync::RwLockReadGuard<'_, Auth>> {
        let auth = self
            .auth
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.generation.is_some_and(|g| g != auth.generation) {
            return Err(Error::SessionChanged);
        }
        Ok(auth)
    }

    pub(crate) fn require_token(&self) -> Result<()> {
        self.current_auth()?
            .token
            .as_ref()
            .map(|_| ())
            .ok_or(Error::Unauthenticated)
    }

    /// Sends a request and answers with its `code`, whatever it is.
    ///
    /// For the endpoints whose success is a code of its own — a friend request
    /// is 2 when it was accepted and 3 when it was sent — where the caller
    /// decides which codes mean what.
    pub(crate) async fn send_code(&self, mut spec: RequestSpec) -> Result<i32> {
        #[derive(Deserialize)]
        struct Code {
            code: i32,
        }
        spec.any_code = true;
        let answer: Code = self.send(spec).await?;
        Ok(answer.code)
    }

    /// Sends a request and decodes the whole body, its `code` included,
    /// whatever the code is — for the steps that word their own codes.
    pub(crate) async fn send_any_code<T: DeserializeOwned>(
        &self,
        mut spec: RequestSpec,
    ) -> Result<T> {
        spec.any_code = true;
        self.send(spec).await
    }

    /// Sends a request by path and answers with the body exactly as it came.
    ///
    /// For capturing responses as test fixtures and for looking at an endpoint
    /// before it has a method of its own. The token goes along when the client
    /// has one; no retries, no mirrors, and no decoding — what is returned is
    /// what the server said, including a refusal.
    pub async fn raw(
        &self,
        method: reqwest::Method,
        path: &str,
        query: &[(String, String)],
    ) -> Result<String> {
        let base = self.base_urls.first().ok_or(Error::Status {
            status: reqwest::StatusCode::SERVICE_UNAVAILABLE,
        })?;
        let url = api_url(base, path.trim_start_matches('/'))?;
        let mut req = self.http.request(method, url).query(query);
        if let Some(token) = &self.current_auth()?.token {
            req = req.query(&[("token", token)]);
        }
        response_text(req.send().await?).await
    }

    /// Starts a request. `path` is relative and must not begin with `/`, so it
    /// resolves against the base URL's trailing slash.
    pub(crate) fn get(&self, path: impl Into<Cow<'static, str>>) -> RequestSpec {
        RequestSpec::new(reqwest::Method::GET, path.into())
    }

    pub(crate) fn post(&self, path: impl Into<Cow<'static, str>>) -> RequestSpec {
        RequestSpec::new(reqwest::Method::POST, path.into())
    }

    /// Sends `spec`, retrying transient failures and falling through to the
    /// next mirror once a mirror's retries are exhausted.
    ///
    /// A deliberate answer from the server — any non-2xx that is not a server
    /// error, or a non-zero body `code` — is final: another mirror is the same
    /// service and would answer identically.
    pub(crate) async fn send<T: DeserializeOwned>(&self, spec: RequestSpec) -> Result<T> {
        debug_assert!(
            !spec.path.starts_with('/'),
            "path must be relative to the base URL: {}",
            spec.path
        );

        let generation = self.current_auth()?.generation;
        let mut last_transient: Option<Error> = None;

        for base in &self.base_urls {
            for attempt in 0..=self.max_retries {
                match self.send_once(base, &spec, generation).await {
                    Ok(payload) => return Ok(payload),
                    Err(err) if spec.retry && err.is_transient() => {
                        tracing::debug!(
                            %base,
                            attempt,
                            path = %spec.path,
                            error = %err,
                            "transient failure"
                        );
                        last_transient = Some(err);
                        if attempt < self.max_retries {
                            tokio::time::sleep(RETRY_BASE_DELAY * 2u32.pow(attempt.min(6))).await;
                        }
                    }
                    Err(err) => return Err(err),
                }
            }
        }

        // Unreachable with a non-empty base_urls, which the builder guarantees.
        Err(last_transient.unwrap_or(Error::Status {
            status: reqwest::StatusCode::SERVICE_UNAVAILABLE,
        }))
    }

    async fn send_once<T: DeserializeOwned>(
        &self,
        base: &url::Url,
        spec: &RequestSpec,
        generation: u64,
    ) -> Result<T> {
        let url = api_url(base, &spec.path)?;
        let mut req = self.http.request(spec.method.clone(), url);

        if !spec.query.is_empty() {
            req = req.query(&spec.query);
        }
        {
            let auth = self.current_auth()?;
            if auth.generation != generation {
                return Err(Error::SessionChanged);
            }
            if spec.with_token
                && let Some(token) = &auth.token
            {
                req = req.query(&[("token", token)]);
            }
        }
        for (name, value) in &spec.headers {
            req = req.header(*name, value.as_ref());
        }
        req = match &spec.body {
            Body::Empty => req,
            Body::Json(value) => req.json(value),
            Body::Form(fields) => req.form(fields),
            Body::Multipart(upload) => req.multipart(upload.form()?),
        };

        let response = req.send().await?;
        let status = response.status();
        if !status.is_success() {
            return Err(Error::Status { status });
        }

        let body = response_text(response).await?;

        // The whole body, code and all, for a caller that judges the code
        // itself. Read without the envelope: the envelope is what takes the
        // code away.
        if spec.any_code {
            return serde_json::from_str::<T>(&body)
                .map_err(|source| Error::Decode { source, body });
        }

        match serde_json::from_str::<Envelope<T>>(&body) {
            Ok(envelope) => {
                let code = ApiCode::from_raw(envelope.code);
                if code.is_success() {
                    Ok(envelope.payload)
                } else {
                    tracing::debug!(%code, "refused");
                    Err(Error::Api { code })
                }
            }
            // The payload did not match, but the status might still explain
            // why — a rejection often replaces the payload with just a code.
            Err(source) => {
                if let Some(code) = parse_code(&body).filter(|c| !c.is_success()) {
                    tracing::debug!(%code, "refused");
                    Err(Error::Api { code })
                } else {
                    Err(Error::Decode { source, body })
                }
            }
        }
    }
}

async fn response_text(mut response: reqwest::Response) -> Result<String> {
    const LIMIT: usize = 32 * 1024 * 1024;
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if chunk.len() > LIMIT - bytes.len() {
            return Err(Error::ResponseTooLarge);
        }
        bytes.extend_from_slice(&chunk);
    }
    let mut text = String::from_utf8(bytes)
        .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned());
    if text.starts_with('\u{feff}') {
        text.remove(0);
    }
    Ok(text)
}

fn api_url(base: &url::Url, path: &str) -> Result<url::Url> {
    let url = base.join(path)?;
    if url.origin() != base.origin() {
        return Err(Error::ForeignOrigin);
    }
    Ok(url)
}

/// Extracts just `code`, for the case where the payload failed to decode.
fn parse_code(body: &str) -> Option<ApiCode> {
    #[derive(Deserialize)]
    struct CodeOnly {
        code: i32,
    }

    serde_json::from_str::<CodeOnly>(body)
        .ok()
        .map(|c| ApiCode::from_raw(c.code))
}

enum Body {
    Empty,
    Json(serde_json::Value),
    Form(Vec<(&'static str, String)>),
    Multipart(Upload),
}

/// A file going up in a multipart body, kept as bytes rather than as a
/// `reqwest` form: a form is consumed by sending it, and a request that is
/// retried has to be able to build its body again.
pub(crate) struct Upload {
    /// The part's name — what the server reads the file from.
    pub part: &'static str,
    pub file_name: String,
    pub mime: &'static str,
    pub bytes: Vec<u8>,
    /// Plain-text parts sent alongside the file.
    pub fields: Vec<(&'static str, String)>,
}

impl Upload {
    fn form(&self) -> Result<reqwest::multipart::Form> {
        let part = reqwest::multipart::Part::bytes(self.bytes.clone())
            .file_name(self.file_name.clone())
            .mime_str(self.mime)?;
        let mut form = reqwest::multipart::Form::new().part(self.part, part);
        for (name, value) in &self.fields {
            form = form.text(*name, value.clone());
        }
        Ok(form)
    }
}

/// A request being assembled. Header and parameter names are `&'static str`
/// because they are always literals at the call sites.
pub(crate) struct RequestSpec {
    method: reqwest::Method,
    path: Cow<'static, str>,
    query: Vec<(&'static str, String)>,
    headers: Vec<(&'static str, Cow<'static, str>)>,
    body: Body,
    with_token: bool,
    retry: bool,
    /// Hand back the body whatever its `code`, for the few endpoints that
    /// answer success with a code other than 0.
    any_code: bool,
}

impl RequestSpec {
    fn new(method: reqwest::Method, path: Cow<'static, str>) -> Self {
        Self {
            method,
            path,
            query: Vec::new(),
            headers: Vec::new(),
            body: Body::Empty,
            with_token: false,
            retry: true,
            any_code: false,
        }
    }

    #[must_use]
    pub(crate) fn no_retry(mut self) -> Self {
        // A lost response doesn't mean the server didn't commit the change.
        // This applies to some GETs too, and includes falling back to mirrors.
        self.retry = false;
        self
    }

    #[must_use]
    pub(crate) fn query(mut self, name: &'static str, value: impl fmt::Display) -> Self {
        self.query.push((name, value.to_string()));
        self
    }

    /// Adds `name` only when `value` is `Some`, matching the nullable query
    /// parameters the app sends (`sort`, `filter_announce`).
    #[must_use]
    pub(crate) fn query_opt(self, name: &'static str, value: Option<impl fmt::Display>) -> Self {
        match value {
            Some(v) => self.query(name, v),
            None => self,
        }
    }

    #[must_use]
    pub(crate) fn header(
        mut self,
        name: &'static str,
        value: impl Into<Cow<'static, str>>,
    ) -> Self {
        self.headers.push((name, value.into()));
        self
    }

    #[must_use]
    pub(crate) fn json(mut self, value: serde_json::Value) -> Self {
        self.body = Body::Json(value);
        self
    }

    /// Form-urlencoded body, as `auth/*` expects.
    #[must_use]
    pub(crate) fn form<I, V>(mut self, fields: I) -> Self
    where
        I: IntoIterator<Item = (&'static str, V)>,
        V: Into<String>,
    {
        self.body = Body::Form(fields.into_iter().map(|(k, v)| (k, v.into())).collect());
        self
    }

    /// A multipart body carrying one file.
    #[must_use]
    pub(crate) fn upload(mut self, upload: Upload) -> Self {
        self.body = Body::Multipart(upload);
        self
    }

    /// Appends the client's `token` query parameter.
    #[must_use]
    pub(crate) fn with_token(mut self) -> Self {
        self.with_token = true;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::Client;

    #[test]
    fn a_blank_token_is_not_a_session_and_a_closed_one_stays_closed() {
        let client = Client::builder().build().unwrap();
        client.set_token(Some("  ".into()));
        assert!(!client.is_authenticated());
        assert_eq!(client.token(), None);

        let late = client.for_session();
        client.set_token(None);
        late.set_token(Some("late".into()));
        assert!(client.token().is_none(), "a signed-out session stays out");

        client.set_token(Some("second".into()));
        assert_eq!(client.token().as_deref(), Some("second"));
        assert!(client.is_authenticated());
    }
}
