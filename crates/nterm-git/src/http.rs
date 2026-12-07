//! A small HTTPS client for other parts of nterm (Claude usage, agent-32,
//! Vault), sharing the TLS setup that cross-compiles to Windows.

use std::sync::Arc;
use std::time::Duration;

use ureq::Agent;
use ureq::tls::{TlsConfig, TlsProvider};

fn agent() -> Agent {
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    let tls = TlsConfig::builder()
        .provider(TlsProvider::Rustls)
        .unversioned_rustls_crypto_provider(Arc::new(provider))
        .build();
    Agent::config_builder()
        .tls_config(tls)
        .timeout_global(Some(Duration::from_secs(15)))
        .http_status_as_error(false)
        .user_agent("nterm")
        .build()
        .into()
}

/// GET `url` with these headers; returns the HTTP status and the body as JSON
/// (`Null` if it isn't JSON).
pub fn get_json(url: &str, headers: &[(&str, &str)]) -> Result<(u16, serde_json::Value), String> {
    let mut req = agent().get(url);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let mut resp = req.call().map_err(|e| e.to_string())?;
    let status = resp.status().as_u16();
    let body = resp.body_mut().read_to_string().map_err(|e| e.to_string())?;
    Ok((status, serde_json::from_str(&body).unwrap_or(serde_json::Value::Null)))
}

/// Any method, with an optional JSON body; returns the status and the body as
/// JSON (`Null` if it isn't JSON).
pub fn request(method: &str, url: &str, headers: &[(&str, &str)], body: Option<&serde_json::Value>) -> Result<(u16, serde_json::Value), String> {
    let req = ureq::http::Request::builder().method(method).uri(url);
    let req = headers.iter().fold(req, |r, (k, v)| r.header(*k, *v));
    let mut resp = match body {
        Some(b) => agent().run(req.header("Content-Type", "application/json").body(b.to_string()).map_err(|e| e.to_string())?),
        None => agent().run(req.body(()).map_err(|e| e.to_string())?),
    }
    .map_err(|e| e.to_string())?;
    let status = resp.status().as_u16();
    let text = resp.body_mut().read_to_string().map_err(|e| e.to_string())?;
    Ok((status, serde_json::from_str(&text).unwrap_or(serde_json::Value::Null)))
}
