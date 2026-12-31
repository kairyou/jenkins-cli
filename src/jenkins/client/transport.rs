use anyhow::{anyhow, Result};
use regex::Regex;
use reqwest::{
    header::{HeaderMap, HeaderName, HeaderValue, AUTHORIZATION, CONTENT_TYPE, COOKIE},
    StatusCode,
};
use serde_json::Value as JsonValue;
use std::collections::HashMap;
use std::sync::atomic::Ordering;

use super::JenkinsClient;
use crate::utils::format_url;

impl JenkinsClient {
    fn io_error_kind(error: &(dyn std::error::Error + 'static)) -> Option<std::io::ErrorKind> {
        let mut source = error.source();
        while let Some(err) = source {
            if let Some(io_err) = err.downcast_ref::<std::io::Error>() {
                return Some(io_err.kind());
            }
            source = err.source();
        }
        None
    }

    pub(super) fn sanitize_reqwest_error(error: &reqwest::Error) -> anyhow::Error {
        let category = if error.is_timeout() {
            "Request timed out"
        } else if error.is_connect() {
            "Connection error"
        } else if error.is_redirect() {
            "Redirect error"
        } else if error.is_decode() {
            "Failed to decode response"
        } else if error.is_body() {
            "Failed to read response body"
        } else if error.is_builder() {
            "Invalid HTTP request"
        } else if error.is_status() {
            "HTTP error status"
        } else if error.is_request() {
            "Request error"
        } else {
            "HTTP client error"
        };

        let mut details = Vec::new();
        if let Some(status) = error.status() {
            details.push(format!("HTTP {status}"));
        }
        if let Some(kind) = Self::io_error_kind(error) {
            details.push(format!("{kind:?}"));
        }

        if details.is_empty() {
            anyhow!("{category}")
        } else {
            anyhow!("{category} ({})", details.join(", "))
        }
    }

    pub(super) async fn read_response_json<T: serde::de::DeserializeOwned>(response: reqwest::Response) -> Result<T> {
        response.json().await.map_err(|err| Self::sanitize_reqwest_error(&err))
    }

    pub(super) async fn read_response_text(response: reqwest::Response) -> Result<String> {
        response.text().await.map_err(|err| Self::sanitize_reqwest_error(&err))
    }

    pub(super) async fn read_response_bytes(response: reqwest::Response) -> Result<impl AsRef<[u8]>> {
        response.bytes().await.map_err(|err| Self::sanitize_reqwest_error(&err))
    }

    /// Builds the headers for the request.
    ///
    /// # Arguments
    /// * `extra_headers` - Additional headers to include in the request.
    ///
    /// # Returns
    /// A `Result` containing the headers or an `anyhow::Error` if the headers cannot be built.
    fn build_headers(
        &self,
        include_auth: bool,
        extra_headers: Option<HashMap<String, String>>,
    ) -> Result<HeaderMap, anyhow::Error> {
        let mut headers = HeaderMap::new();
        // client.basic_auth(self.username.clone(), Some(self.token.clone()))
        if include_auth {
            if let Some(authorization) = self.authorization.as_ref() {
                headers.insert(
                    AUTHORIZATION,
                    HeaderValue::from_str(authorization).map_err(|_| anyhow!("Invalid Authorization header value"))?,
                );
            }
        }
        if let Some(cookie) = self.cookie_store.header_value() {
            headers.insert(
                COOKIE,
                HeaderValue::from_str(&cookie).map_err(|_| anyhow!("Invalid Cookie header value"))?,
            );
        }
        if let Some(extra) = extra_headers {
            for (key, value) in extra {
                let header_name = key
                    .parse::<HeaderName>()
                    .map_err(|_| anyhow!("Invalid HTTP header name"))?;
                let header_value = HeaderValue::from_str(&value).map_err(|_| anyhow!("Invalid HTTP header value"))?;
                headers.insert(header_name, header_value);
            }
        }
        Ok(headers)
    }

    async fn send_request(&self, builder: reqwest::RequestBuilder) -> Result<reqwest::Response, anyhow::Error> {
        let response = builder.send().await.map_err(|err| Self::sanitize_reqwest_error(&err))?;
        self.cookie_store
            .update_from_response_async(&response, &self.base_url)
            .await;
        Ok(response)
    }

    /// Validate an HTTP response status and return a sanitized error containing only safe metadata
    /// (error classification and HTTP status). Never prints directly to stderr or embeds URLs or
    /// response bodies so callers report errors once without leaking secrets.
    pub(super) fn check_response_status(response: reqwest::Response) -> Result<reqwest::Response> {
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        let error_message = match status {
            StatusCode::UNAUTHORIZED => "Unauthorized: Please check your credentials.",
            StatusCode::FORBIDDEN => "Forbidden: You may not have sufficient permissions.",
            StatusCode::NOT_FOUND => "Not Found: The requested resource does not exist.",
            _ => "Request failed",
        };
        Err(anyhow!("{error_message} (HTTP {status})"))
    }

    // HTTP helpers (crumb + refresh-aware GET/POST).
    /// Try to fetch Jenkins crumb info. Returns None if crumb is not available.
    async fn try_get_crumb(&self) -> Result<Option<(String, String)>, anyhow::Error> {
        let url = format_url(&format!("{}/crumbIssuer/api/json", self.base_url));
        let headers = self.build_headers(true, None)?;
        let response = self.send_request(self.client.get(&url).headers(headers)).await?;
        if !response.status().is_success() {
            if crate::utils::debug_enabled() {
                crate::utils::debug_line(&format!("[debug] crumb: unavailable (HTTP {})", response.status()));
            }
            return Ok(None);
        }
        let payload: serde_json::Value = Self::read_response_json(response).await?;
        let field = payload["crumbRequestField"].as_str();
        let crumb = payload["crumb"].as_str();
        match (field, crumb) {
            (Some(field), Some(crumb)) if !field.is_empty() && !crumb.is_empty() => {
                Ok(Some((field.to_string(), crumb.to_string())))
            }
            _ => Ok(None),
        }
    }

    fn direct_auth_failure_status(url: &str, response: &reqwest::Response) -> Option<StatusCode> {
        // Only treat 401/403 as a retryable POST rejection when the final URL matches the requested URL.
        // URL comparison rules out redirects to a different URL; same-URL redirects are prevented on
        // trigger_build and queue cancel via `no_redirect_client`.
        let status = match response.status() {
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => response.status(),
            _ => return None,
        };
        let request_url = reqwest::Url::parse(url).ok()?;
        (response.url() == &request_url).then_some(status)
    }

    async fn send_post_once(
        &self,
        http_client: &reqwest::Client,
        url: &str,
        form: Option<&HashMap<String, String>>,
        extra_headers: Option<HashMap<String, String>>,
    ) -> Result<reqwest::Response, anyhow::Error> {
        let headers = self.build_headers(true, extra_headers)?;
        let builder = http_client.post(url).headers(headers);
        let builder = if let Some(form) = form {
            builder.form(form)
        } else {
            builder
        };
        self.send_request(builder).await
    }

    async fn post_after_cookie_refresh(
        &self,
        http_client: &reqwest::Client,
        url: &str,
        form: Option<&HashMap<String, String>>,
        fetch_crumb_first: bool,
    ) -> Result<reqwest::Response, anyhow::Error> {
        if fetch_crumb_first {
            // Re-fetch crumb for the refreshed session; never reuse a pre-refresh crumb.
            // If no crumb is returned (Ok(None)), retry once without a crumb header.
            let extra = self.try_get_crumb().await?.map(|(field, crumb)| {
                let mut headers = HashMap::new();
                headers.insert(field, crumb);
                headers
            });
            return self.send_post_once(http_client, url, form, extra).await;
        }

        let retry = self.send_post_once(http_client, url, form, None).await?;
        if Self::direct_auth_failure_status(url, &retry) == Some(StatusCode::FORBIDDEN) {
            if let Some((field, crumb)) = self.try_get_crumb().await? {
                let mut extra = HashMap::new();
                extra.insert(field, crumb);
                return self.send_post_once(http_client, url, form, Some(extra)).await;
            }
        }
        Ok(retry)
    }

    async fn post_with_crumb_retry_with_client(
        &self,
        http_client: &reqwest::Client,
        url: &str,
        form: Option<&HashMap<String, String>>,
    ) -> Result<reqwest::Response, anyhow::Error> {
        // CSRF retry: attempt to fetch Jenkins crumb on 403 and retry once.
        self.ensure_cookie_refresh_once().await?;
        let response = self.send_post_once(http_client, url, form, None).await?;

        match Self::direct_auth_failure_status(url, &response) {
            Some(StatusCode::UNAUTHORIZED) => {
                if self.refresh_cookie().await? {
                    return self.post_after_cookie_refresh(http_client, url, form, false).await;
                }
                Ok(response)
            }
            Some(StatusCode::FORBIDDEN) => {
                if let Some((field, crumb)) = self.try_get_crumb().await? {
                    let mut extra = HashMap::new();
                    extra.insert(field, crumb);
                    let retry = self.send_post_once(http_client, url, form, Some(extra)).await?;
                    if Self::direct_auth_failure_status(url, &retry).is_some() && self.refresh_cookie().await? {
                        return self.post_after_cookie_refresh(http_client, url, form, true).await;
                    }
                    Ok(retry)
                } else {
                    if self.refresh_cookie().await? {
                        return self.post_after_cookie_refresh(http_client, url, form, false).await;
                    }
                    Ok(response)
                }
            }
            _ => Ok(response),
        }
    }

    pub(super) async fn post_with_crumb_retry_no_redirect_raw(
        &self,
        url: &str,
        form: Option<&HashMap<String, String>>,
    ) -> Result<reqwest::Response, anyhow::Error> {
        self.post_with_crumb_retry_with_client(&self.no_redirect_client, url, form)
            .await
    }

    pub(super) async fn post_with_crumb_retry_no_redirect(
        &self,
        url: &str,
        form: Option<&HashMap<String, String>>,
    ) -> Result<reqwest::Response, anyhow::Error> {
        let response = self.post_with_crumb_retry_no_redirect_raw(url, form).await?;
        Self::check_response_status(response)
    }

    pub(super) async fn post_with_crumb_retry_raw(
        &self,
        url: &str,
        form: Option<&HashMap<String, String>>,
    ) -> Result<reqwest::Response, anyhow::Error> {
        self.post_with_crumb_retry_with_client(&self.client, url, form).await
    }

    pub(super) async fn post_with_crumb_retry(
        &self,
        url: &str,
        form: Option<&HashMap<String, String>>,
    ) -> Result<reqwest::Response, anyhow::Error> {
        let response = self.post_with_crumb_retry_raw(url, form).await?;
        Self::check_response_status(response)
    }

    async fn send_get_once(&self, url: &str) -> Result<reqwest::Response, anyhow::Error> {
        let headers = self.build_headers(true, None)?;
        self.send_request(self.client.get(url).headers(headers)).await
    }

    // GET once (optionally refresh cookie on 401/403), without status error check.
    pub(super) async fn get_with_refresh_raw(&self, url: &str) -> Result<reqwest::Response, anyhow::Error> {
        self.ensure_cookie_refresh_once().await?;
        let response = self.send_get_once(url).await?;
        if (response.status() == StatusCode::UNAUTHORIZED || response.status() == StatusCode::FORBIDDEN)
            && self.refresh_cookie().await?
        {
            return self.send_get_once(url).await;
        }
        Ok(response)
    }

    // GET with refresh + standard status error handling.
    pub(super) async fn get_with_refresh(&self, url: &str) -> Result<reqwest::Response, anyhow::Error> {
        let response = self.get_with_refresh_raw(url).await?;
        Self::check_response_status(response)
    }

    // Cookie refresh helpers.
    // Best-effort refresh once per client to avoid stale cookies before first API call.
    async fn ensure_cookie_refresh_once(&self) -> Result<(), anyhow::Error> {
        if self.cookie_refresh.is_none() || self.cookie_refresh_attempted.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        let has_cookie = self.cookie_store.header_value().is_some();
        if crate::utils::debug_enabled() {
            crate::utils::debug_line(&format!(
                "[debug] cookie_refresh: attempting initial refresh (has_cookie={has_cookie})"
            ));
        }
        if let Err(e) = self.refresh_cookie().await {
            if !has_cookie {
                return Err(e);
            }
            // Only log in debug when the initial refresh failure is suppressed and not returned.
            if crate::utils::debug_enabled() {
                crate::utils::debug_line(&format!(
                    "[debug] cookie_refresh: initial refresh failed (continuing with existing cookie): {}",
                    e
                ));
            }
        }
        Ok(())
    }

    // Perform refresh request and update cookies from response.
    async fn refresh_cookie(&self) -> Result<bool, anyhow::Error> {
        let config = match self.cookie_refresh.as_ref() {
            Some(config) => config,
            None => return Ok(false),
        };
        if config.url.is_empty() {
            return Ok(false);
        }

        let method = if config.method.is_empty() {
            "POST"
        } else {
            config.method.as_str()
        };
        // Resolve template variables in request params (e.g. ${cookie.jwt_token}).
        let query = self.resolve_params(&config.request.query)?;
        let form = self.resolve_params(&config.request.form)?;
        let json = self.resolve_json_value(&config.request.json)?;
        let has_json_body = !json.is_null();
        if !form.is_empty() && has_json_body {
            return Err(anyhow!("cookie_refresh.request cannot include both form and json"));
        }
        if method.eq_ignore_ascii_case("GET") && (!form.is_empty() || has_json_body) {
            return Err(anyhow!("cookie_refresh.request body is not allowed for GET"));
        }

        let extra_headers = self.resolve_params(&config.request.headers)?;
        let extra_header_count = extra_headers.len();
        let mut headers = self.build_headers(false, Some(extra_headers))?;
        let resolved_url = self.resolve_template(&config.url)?;
        if crate::utils::debug_enabled() {
            let cookie_count = headers
                .get(COOKIE)
                .and_then(|v| v.to_str().ok())
                .map(|raw| crate::jenkins::cookie::CookieStore::parse_cookie_map(raw).len())
                .unwrap_or(0);
            let json_kind = match &json {
                JsonValue::Null => "none",
                JsonValue::Bool(_) => "bool",
                JsonValue::Number(_) => "number",
                JsonValue::String(_) => "string",
                JsonValue::Array(_) => "array",
                JsonValue::Object(_) => "object",
            };
            crate::utils::debug_line(&format!(
                "[debug] cookie_refresh: sending request (cookies={}, headers={}, query_params={}, form_fields={}, json={})",
                cookie_count,
                extra_header_count,
                query.len(),
                form.len(),
                json_kind,
            ));
        }
        if has_json_body && !headers.contains_key(CONTENT_TYPE) {
            headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        }
        let http_method = method
            .parse::<reqwest::Method>()
            .map_err(|_| anyhow!("Invalid HTTP method in cookie_refresh"))?;
        let mut request = self.client.request(http_method, &resolved_url).headers(headers);
        if !query.is_empty() {
            request = request.query(&query);
        }
        if has_json_body {
            request = request.json(&json);
        } else if !form.is_empty() {
            request = request.form(&form);
        }

        let response = Self::check_response_status(self.send_request(request).await?)?;
        // Apply extracted cookies; if empty, rely on Set-Cookie headers instead.
        if !config.cookie_updates.is_empty() {
            let updates = self.extract_cookie_updates(response, &config.cookie_updates).await?;
            self.cookie_store.update_from_pairs_async(updates, &self.base_url).await;
        }
        Ok(true)
    }

    // Replace ${cookie.<name>} with current cookie values.
    fn resolve_template(&self, input: &str) -> Result<String> {
        let mut output = String::new();
        let mut rest = input;
        while let Some(start) = rest.find("${cookie.") {
            output.push_str(&rest[..start]);
            let after = &rest[start + 9..];
            let end = after
                .find('}')
                .ok_or_else(|| anyhow!("Invalid cookie_refresh template syntax"))?;
            let key = &after[..end];
            let value = self
                .cookie_store
                .get_value(key)
                .ok_or_else(|| anyhow!("Missing cookie value required by cookie_refresh template"))?;
            output.push_str(&value);
            rest = &after[end + 1..];
        }
        output.push_str(rest);
        Ok(output)
    }

    fn resolve_params(&self, params: &HashMap<String, String>) -> Result<HashMap<String, String>> {
        let mut resolved = HashMap::new();
        for (key, value) in params {
            resolved.insert(key.clone(), self.resolve_template(value)?);
        }
        Ok(resolved)
    }

    fn resolve_json_value(&self, value: &JsonValue) -> Result<JsonValue> {
        match value {
            JsonValue::String(text) => Ok(JsonValue::String(self.resolve_template(text)?)),
            JsonValue::Array(items) => {
                let mut resolved = Vec::with_capacity(items.len());
                for item in items {
                    resolved.push(self.resolve_json_value(item)?);
                }
                Ok(JsonValue::Array(resolved))
            }
            JsonValue::Object(map) => {
                let mut resolved = serde_json::Map::with_capacity(map.len());
                for (key, item) in map {
                    resolved.insert(key.clone(), self.resolve_json_value(item)?);
                }
                Ok(JsonValue::Object(resolved))
            }
            _ => Ok(value.clone()),
        }
    }

    // Extract cookie updates from response by spec (body.json / body.regex / header).
    async fn extract_cookie_updates(
        &self,
        response: reqwest::Response,
        specs: &HashMap<String, String>,
    ) -> Result<Vec<(String, String)>> {
        let headers = response.headers().clone();
        let needs_body = specs
            .values()
            .any(|spec| matches!(spec.split_once(':'), Some(("body.json" | "body.regex", _))));
        let body = if needs_body {
            Self::read_response_text(response).await?
        } else {
            String::new()
        };
        let mut json: Option<serde_json::Value> = None;

        let mut updates = Vec::new();
        for (cookie_name, spec) in specs {
            let token = Self::extract_token_value(&headers, &body, &mut json, spec)?;
            updates.push((cookie_name.to_string(), token));
        }
        if crate::utils::debug_enabled() {
            crate::utils::debug_line(&format!(
                "[debug] cookie_refresh: extracted {} cookie update(s)",
                updates.len()
            ));
        }
        Ok(updates)
    }

    // Parse a single value from response based on the spec.
    fn extract_token_value(
        headers: &reqwest::header::HeaderMap,
        body: &str,
        json: &mut Option<serde_json::Value>,
        spec: &str,
    ) -> Result<String> {
        let (kind, value) = spec
            .split_once(':')
            .ok_or_else(|| anyhow!("Invalid cookie_updates spec"))?;
        match kind {
            "body.json" => {
                if json.is_none() {
                    *json = Some(serde_json::from_str(body).map_err(|_| anyhow!("Response is not valid JSON"))?);
                }
                let payload = json.as_ref().unwrap();
                let token_path = value;
                if let Some(token) = Self::get_json_path(payload, token_path).and_then(|value| value.as_str()) {
                    return Ok(token.to_string());
                }
                Err(anyhow!("Missing token in JSON response"))
            }
            "header" => headers
                .get(value)
                .and_then(|v| v.to_str().ok())
                .map(|v| v.to_string())
                .ok_or_else(|| anyhow!("Missing token response header")),
            "body.regex" => {
                let re = Regex::new(value).map_err(|_| anyhow!("Invalid regex in cookie_updates spec"))?;
                let caps = re.captures(body).ok_or_else(|| anyhow!("Token regex not matched"))?;
                caps.get(1)
                    .map(|m| m.as_str().to_string())
                    .ok_or_else(|| anyhow!("Token regex missing capture group"))
            }
            _ => Err(anyhow!("Unsupported cookie_updates spec kind")),
        }
    }

    fn get_json_path<'a>(value: &'a serde_json::Value, path: &str) -> Option<&'a serde_json::Value> {
        let mut current = value;
        for part in path.split('.') {
            if part.is_empty() {
                continue;
            }
            current = current.get(part)?;
        }
        Some(current)
    }
}
