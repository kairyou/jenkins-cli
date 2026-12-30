use anyhow::{anyhow, Result};
use colored::*;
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
                    HeaderValue::from_str(authorization).map_err(|e| anyhow!(e.to_string()))?,
                );
            }
        }
        if let Some(cookie) = self.cookie_store.header_value() {
            headers.insert(
                COOKIE,
                HeaderValue::from_str(&cookie).map_err(|e| anyhow!(e.to_string()))?,
            );
        }
        if let Some(extra) = extra_headers {
            for (key, value) in extra {
                headers.insert(
                    key.parse::<HeaderName>().map_err(|e| anyhow!(e.to_string()))?,
                    HeaderValue::from_str(&value).map_err(|e| anyhow!(e.to_string()))?,
                );
            }
        }
        Ok(headers)
    }

    async fn send_request(&self, builder: reqwest::RequestBuilder) -> Result<reqwest::Response, reqwest::Error> {
        let response = builder.send().await?;
        self.cookie_store
            .update_from_response_async(&response, &self.base_url)
            .await;
        Ok(response)
    }

    /// Handles the response from the Jenkins server.
    ///
    /// # Arguments
    ///
    /// * `result` - The result of the response from the server.
    ///
    /// # Returns
    ///
    /// A `Result` indicating success or an `anyhow::Error` if the response is not successful.
    pub(super) async fn handle_response(
        &self,
        result: Result<reqwest::Response, reqwest::Error>,
    ) -> Result<reqwest::Response> {
        match result {
            Ok(response) => {
                let status = response.status();
                if !status.is_success() {
                    let url = response.url().to_string();
                    let error_message = match status {
                        reqwest::StatusCode::UNAUTHORIZED => "Unauthorized (401): Please check your credentials.",
                        reqwest::StatusCode::FORBIDDEN => "Forbidden (403): You may not have sufficient permissions.",
                        reqwest::StatusCode::NOT_FOUND => "Not Found (404): The requested resource does not exist.",
                        _ => "Request failed",
                    };

                    let response_body = response.text().await.unwrap_or_default();
                    let response_body = response_body.trim();
                    eprintln!("Error: {} (HTTP {})", error_message.red(), status);
                    eprintln!("URL: {}", url);
                    if !response_body.is_empty() {
                        const MAX_ERROR_BODY_LENGTH: usize = 1000;
                        let body = if response_body.len() > MAX_ERROR_BODY_LENGTH {
                            format!(
                                "{}...",
                                response_body.chars().take(MAX_ERROR_BODY_LENGTH).collect::<String>()
                            )
                        } else {
                            response_body.to_string()
                        };
                        eprintln!("Response: {}", body);
                    }

                    return Err(anyhow::anyhow!("{} Status code: {}", error_message, status));
                }
                Ok(response)
            }
            Err(e) => {
                let base_msg = format!("{:?}", e).replace("reqwest::Error ", "");
                let error_msg = if let Some(source) = std::error::Error::source(&e) {
                    let source_msg = source
                        .source()
                        .map(|s| s.to_string())
                        .unwrap_or_else(|| source.to_string());
                    base_msg.replace(&format!("{:?}", source), &source_msg)
                } else {
                    base_msg
                };

                // eprintln!("Error {:?}", e);
                if e.is_connect() {
                    eprintln!("Connection error: {}", error_msg);
                } else if e.is_timeout() {
                    eprintln!("Request timed out: {}", error_msg);
                } else if e.is_request() {
                    eprintln!("Request error: {}", error_msg);
                } else {
                    eprintln!("Other error: {}", error_msg);
                }
                Err(anyhow::anyhow!(e))
            }
        }
    }

    // HTTP helpers (crumb + refresh-aware GET/POST).
    /// Try to fetch Jenkins crumb info. Returns None if crumb is not available.
    async fn try_get_crumb(&self) -> Result<Option<(String, String)>, anyhow::Error> {
        let url = format_url(&format!("{}/crumbIssuer/api/json", self.base_url));
        let headers = self.build_headers(true, None)?;
        let response = self
            .send_request(self.client.get(&url).headers(headers))
            .await
            .map_err(|e| anyhow!(e))?;
        if !response.status().is_success() {
            return Ok(None);
        }
        let payload: serde_json::Value = response.json().await?;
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
        match self.send_request(builder).await {
            Ok(response) => Ok(response),
            Err(error) => self.handle_response(Err(error)).await,
        }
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
        self.handle_response(Ok(response)).await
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
        self.handle_response(Ok(response)).await
    }

    async fn send_get_once(&self, url: &str) -> Result<reqwest::Response, anyhow::Error> {
        let headers = self.build_headers(true, None)?;
        let response = self.send_request(self.client.get(url).headers(headers)).await?;
        Ok(response)
    }

    // GET once (optionally refresh cookie on 401/403), without handle_response.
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

    // GET with refresh + standard error handling.
    pub(super) async fn get_with_refresh(&self, url: &str) -> Result<reqwest::Response, anyhow::Error> {
        let response = self.get_with_refresh_raw(url).await?;
        self.handle_response(Ok(response)).await
    }

    // Cookie refresh helpers.
    // Best-effort refresh once per client to avoid stale cookies before first API call.
    async fn ensure_cookie_refresh_once(&self) -> Result<(), anyhow::Error> {
        if self.cookie_refresh.is_none() {
            return Ok(());
        }
        if crate::utils::debug_enabled() {
            crate::utils::debug_line(&format!(
                "[debug] cookie_refresh: attempting (already_attempted={}, has_cookie={})",
                self.cookie_refresh_attempted.load(Ordering::SeqCst),
                self.cookie_store.header_value().is_some()
            ));
        }
        if self.cookie_refresh_attempted.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        let has_cookie = self.cookie_store.header_value().is_some();
        if let Err(e) = self.refresh_cookie().await {
            if crate::utils::debug_enabled() {
                crate::utils::debug_line(&format!("[debug] cookie_refresh: failed: {}", e));
            }
            if !has_cookie {
                return Err(e);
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
        let mut headers = self.build_headers(false, Some(extra_headers))?;
        let resolved_url = self.resolve_template(&config.url)?;
        if crate::utils::debug_enabled() {
            let mut debug_url = resolved_url.clone();
            if let Ok(mut parsed) = reqwest::Url::parse(&resolved_url) {
                for (key, value) in &query {
                    parsed.query_pairs_mut().append_pair(key, value);
                }
                debug_url = parsed.to_string();
            }
            crate::utils::debug_line(&format!("[debug] cookie_refresh: {} {}", method, debug_url));
            if let Some(value) = headers.get(COOKIE).and_then(|v| v.to_str().ok()) {
                crate::utils::debug_line(&format!("[debug] cookie_refresh: request_header_cookie={}", value));
            }
            if !query.is_empty() || !form.is_empty() || has_json_body {
                crate::utils::debug_line(&format!(
                    "[debug] cookie_refresh: params query={:?} form={:?} json={:?}",
                    query, form, json
                ));
            }
        }
        if has_json_body && !headers.contains_key(CONTENT_TYPE) {
            headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        }
        let mut request = self
            .client
            .request(method.parse::<reqwest::Method>()?, &resolved_url)
            .headers(headers);
        if !query.is_empty() {
            request = request.query(&query);
        }
        if has_json_body {
            request = request.json(&json);
        } else if !form.is_empty() {
            request = request.form(&form);
        }

        let response = self.handle_response(self.send_request(request).await).await?;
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
            let end = after.find('}').ok_or_else(|| anyhow!("Invalid template: {}", input))?;
            let key = &after[..end];
            let value = self
                .cookie_store
                .get_value(key)
                .ok_or_else(|| anyhow!("Missing cookie value: {}", key))?;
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
        let body = response.text().await.unwrap_or_default();
        let mut json: Option<serde_json::Value> = None;

        let mut updates = Vec::new();
        for (cookie_name, spec) in specs {
            let token = Self::extract_token_value(&headers, &body, &mut json, spec)?;
            if crate::utils::debug_enabled() {
                eprintln!(
                    "[debug] cookie_refresh: extracted {} (len={}) from {}",
                    cookie_name,
                    token.len(),
                    spec
                );
            }
            updates.push((cookie_name.to_string(), token));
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
            .ok_or_else(|| anyhow!("Invalid cookie_updates spec: {}", spec))?;
        match kind {
            "body.json" => {
                if json.is_none() {
                    *json = Some(serde_json::from_str(body).map_err(|e| {
                        anyhow!("Response is not valid JSON: {}. Body: {}", e, Self::truncate_body(body))
                    })?);
                }
                let payload = json.as_ref().unwrap();
                let token_path = value;
                if let Some(token) = Self::get_json_path(payload, token_path).and_then(|value| value.as_str()) {
                    return Ok(token.to_string());
                }
                Err(anyhow!(
                    "Missing token at path: {}. Body: {}",
                    token_path,
                    Self::truncate_body(body)
                ))
            }
            "header" => headers
                .get(value)
                .and_then(|v| v.to_str().ok())
                .map(|v| v.to_string())
                .ok_or_else(|| anyhow!("Missing token header: {}", value)),
            "body.regex" => {
                let re = Regex::new(value)?;
                let caps = re.captures(body).ok_or_else(|| anyhow!("Token regex not matched"))?;
                caps.get(1)
                    .map(|m| m.as_str().to_string())
                    .ok_or_else(|| anyhow!("Token regex missing capture group"))
            }
            _ => Err(anyhow!("Unsupported cookie_updates spec: {}", spec)),
        }
    }

    pub(super) fn truncate_body(body: &str) -> String {
        const MAX_BODY_BYTES: usize = 1200;
        if body.len() <= MAX_BODY_BYTES {
            return body.to_string();
        }
        let mut end = MAX_BODY_BYTES;
        while end > 0 && !body.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}...[truncated]", &body[..end])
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
