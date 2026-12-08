#[macro_export]
/// Make a GET request sending and expecting JSON.
/// if JSON deser fails, emit a `WARN` level tracing event
macro_rules! json_get {
    ($client:expr, $url:expr, $expected:ty, $exp_backoff:expr) => {
        json_get!($client, $url, $expected, "", $exp_backoff)
    };
    ($client:expr, $url:expr, $expected:ty, $auth_token:expr, $exp_backoff: expr) => {{
        // Never log `$url` itself: it can carry the endpoint's key (see utils::redact).
        let url = $crate::utils::redact::redact_url(&$url);

        tracing::trace!(method = "GET", url = url.as_str(), "Dispatching API request");

        let mut req = $client.get($url);

        if !$auth_token.is_empty() {
          req = req.bearer_auth($auth_token);
        }

        let resp = if let Some(backoff_builder) = $exp_backoff {
            use backon::Retryable;

            match (|| {
                let req = req.try_clone().unwrap();
                async move {
                    let resp = req.send().await.map_err(|err| -> anyhow::Error { err.without_url().into() })?;
                    let status = resp.status();

                    // A rate limit or a proxy/upstream failure is transient: retry it
                    // like a transport error instead of failing the slot.
                    if status.is_server_error() || status.as_u16() == 429 {
                        let body = resp.text().await.unwrap_or_default();
                        let body: String = body.chars().take(200).collect();

                        return Err(anyhow::anyhow!("{status}: {body}"));
                    }

                    Ok(resp)
                }
            })
            .retry(backoff_builder)
            .notify(|error: &anyhow::Error, duration: std::time::Duration| {
                let duration = duration.as_secs();

                tracing::warn!(
                    method = "GET",
                    url = %url,
                    %error,
                    "Failed to send request. Retrying in {duration} seconds…"
                );
            })
            .await {
                Ok(resp) => resp,
                Err(error) => {
                    tracing::warn!(
                        method = "GET",
                        url = %url,
                        %error,
                        "Failed to send request. All retries failed"
                    );

                    return Err(error.into())
                }
            }
        } else {
            match req.send().await.map_err(reqwest::Error::without_url) {
                Err(error) => {
                    tracing::warn!(
                        method = "GET",
                        url = %url,
                        ?error,
                        "Failed to send request"
                    );

                    return Err(error.into())
                },
                Ok(resp) => resp
            }
        };

        let status = resp.status();

        if status.as_u16() == 404 {
          return Ok(None)
        };

        let text = resp.text().await?;
        let result: Result<$crate::clients::common::ClientResponse<$expected>, _> = serde_json::from_str(&text);

        match result {
            Err(e) => {
                tracing::warn!(
                    method = "GET",
                    url = %url,
                    response = text.as_str(),
                    "Unexpected response from server"
                );

                Err(e.into())
            },
            Ok(response) => {
              response.into_client_result()
            }
        }
    }};
}

#[macro_export]
/// Make a PUT request sending JSON.
/// if JSON deser fails, emit a `WARN` level tracing event
macro_rules! json_put {
    ($client:expr, $url:expr, $auth_token:expr, $body:expr, $exp_backoff: expr) => {
        json_put!($client, $url, (), $auth_token, $body, $exp_backoff)
    };
    ($client:expr, $url:expr, $expected:ty, $auth_token:expr, $body:expr, $exp_backoff: expr) => {{
        // Never log `$url` itself: it can carry the endpoint's key (see utils::redact).
        let url = $crate::utils::redact::redact_url(&$url);
        let body = format!("{:?}", $body);

        tracing::trace!(method = "PUT", url = url.as_str(), body, "Dispatching API client request");

        let req = $client
            .put($url)
            .bearer_auth($auth_token)
            .json($body);

        let resp_text = if let Some(backoff_builder) = $exp_backoff {
            use backon::Retryable;

            match (|| {
                let req = req.try_clone().unwrap();

                async move {
                    let resp = req.send().await.map_err(|err| -> anyhow::Error { err.without_url().into() })?;
                    let status = resp.status();
                    let resp_text = resp.text().await.map_err(|err| -> anyhow::Error { err.without_url().into() })?;

                    if status.is_server_error() || status.as_u16() == 429 {
                        let err = anyhow::anyhow!("{}: {}", status, resp_text);

                        return Err(err);
                    }

                    Ok(resp_text)
                }
            })
            .retry(backoff_builder)
            .notify(|error: &anyhow::Error, duration: std::time::Duration| {
                let duration = duration.as_secs();

                tracing::warn!(
                    method = "PUT",
                    url = %url,
                    %error,
                    "Failed to send request. Retrying in {duration} seconds…"
                );
            })
            .await {
                Ok(resp) => resp,
                Err(error) => {
                    tracing::warn!(
                        method = "PUT",
                        url = %url,
                        %error,
                        "Failed to send request. All retries failed"
                    );

                    return Err(error.into())
                }
            }
        } else {
            match req.send().await.map_err(reqwest::Error::without_url) {
                Err(error) => {
                    tracing::warn!(
                        method = "PUT",
                        url = %url,
                        body = body,
                        ?error,
                        "Failed to send request"
                    );

                    return Err(error.into())
                },
                Ok(resp) => resp.text().await?
            }
        };

        let result: $crate::clients::common::ClientResponse<$expected> = resp_text.parse()?;

        if result.is_err() {
            tracing::warn!(
                method = "PUT",
                url = %url,
                body,
                response = resp_text.as_str(),
                "Unexpected response from server"
            );
        }

        result.into_client_result()
    }};
}
