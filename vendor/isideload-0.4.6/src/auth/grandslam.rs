use super::middleware::WasmProxyMiddleware;
use plist::Dictionary;
use plist_macro::plist_to_xml_string;
use plist_macro::pretty_print_dictionary;
#[cfg(not(feature = "wasm"))]
use reqwest::Certificate;
use reqwest::{
    ClientBuilder,
    header::{HeaderMap, HeaderValue},
};
use reqwest_middleware::ClientBuilder as MwClientBuilder;
use rootcause::prelude::*;
use tracing::debug;
use tracing::warn;

#[cfg(not(feature = "wasm"))]
use crate::sideload::cert_identity::APPLE_ROOT;
use crate::{SideloadError, anisette::AnisetteClientInfo, util::plist::PlistDataExtract};

const URL_BAG: &str = "https://gsa.apple.com/grandslam/GsService2/lookup";
const URL_BAG_CLIENT_INFO: &str =
    "<MacBookPro17,1> <Mac OS X;27.2.1;26B131> <com.apple.AuthKit/1 (com.apple.akd/1.0)>";
const URL_BAG_LEGACY_CLIENT_INFO: &str =
    "<Mac15,7> <Mac OS X;27.0;26A5378j> <com.apple.AuthKit/1 (com.apple.akd/1.0)>";

fn is_html_body(body: &str) -> bool {
    let trimmed = body.trim_start().to_ascii_lowercase();
    trimmed.starts_with("<!doctype html") || trimmed.starts_with("<html")
}

fn extract_html_title(body: &str) -> Option<String> {
    let lower = body.to_ascii_lowercase();
    let start = lower.find("<title")?;
    let after_open = lower[start..].find('>')? + start + 1;
    let end = lower[after_open..].find("</title>")? + after_open;
    let title = body[after_open..end]
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if title.is_empty() {
        None
    } else {
        Some(title.chars().take(120).collect())
    }
}

fn is_retryable_status(status: reqwest::StatusCode) -> bool {
    matches!(
        status,
        reqwest::StatusCode::TOO_MANY_REQUESTS
            | reqwest::StatusCode::INTERNAL_SERVER_ERROR
            | reqwest::StatusCode::BAD_GATEWAY
            | reqwest::StatusCode::SERVICE_UNAVAILABLE
            | reqwest::StatusCode::GATEWAY_TIMEOUT
    )
}

fn format_non_plist_error(
    context: &str,
    status: reqwest::StatusCode,
    version: reqwest::Version,
    server: &str,
    content_type: &str,
    body: &str,
) -> String {
    let ct = if content_type.is_empty() {
        "unknown"
    } else {
        content_type
    };
    let srv = if server.is_empty() {
        "unknown"
    } else {
        server
    };
    let title_part = extract_html_title(body)
        .map(|t| format!("; title: \"{t}\""))
        .unwrap_or_default();
    let hint = if status == reqwest::StatusCode::SERVICE_UNAVAILABLE
        || status == reqwest::StatusCode::FORBIDDEN
        || is_html_body(body)
    {
        " Apple's edge server (or a VPN/proxy/ISP on this network) rejected or intercepted gsa.apple.com. Try switching between Wi-Fi and mobile data or using a VPN, then retry."
    } else {
        ""
    };
    format!("{context} returned HTTP {status} via {version:?} (server: {srv}, type: {ct}{title_part}).{hint}")
}

fn format_error_chain(err: &(dyn std::error::Error + 'static)) -> String {
    let mut parts = vec![err.to_string()];
    let mut current = err.source();
    while let Some(cause) = current {
        parts.push(cause.to_string());
        if parts.len() >= 8 {
            break;
        }
        current = cause.source();
    }
    parts.join(" -> ")
}

pub struct GrandSlam {
    pub client: reqwest_middleware::ClientWithMiddleware,
    pub client_info: AnisetteClientInfo,
    url_bag: Dictionary,
    use_connection_close: bool,
    debug: bool,
    proxy_url: Option<String>,
}

impl GrandSlam {
    /// Create a new GrandSlam instance.
    ///
    /// Tries fresh HTTP/1.1 connections first (so `http1_title_case_headers()` and
    /// `Connection: close` are RFC-compliant and keep-alive slots are never exhausted),
    /// then falls back to default HTTP/2 with `Connection` omitted if HTTP/1.1 receives
    /// a 503/HTML edge response.
    pub async fn new(
        client_info: AnisetteClientInfo,
        debug: bool,
        proxy_url: Option<String>,
    ) -> Result<Self, Report> {
        let mut errors = Vec::new();
        for (http1_only, use_conn_close) in [(true, true), (false, false)] {
            let client = Self::build_client_with_mode(debug, proxy_url.clone(), http1_only)
                .context("Failed to build HTTP client")?;
            let base_headers = Self::base_headers_mode(&client_info, false, use_conn_close)?;
            match Self::fetch_url_bag_mode(&client, base_headers, use_conn_close).await {
                Ok(url_bag) => {
                    debug!(
                        "GrandSlam initialized (http1_only={http1_only}, connection_close={use_conn_close})"
                    );
                    return Ok(Self {
                        client,
                        client_info,
                        url_bag,
                        use_connection_close: use_conn_close,
                        debug,
                        proxy_url,
                    });
                }
                Err(err) => {
                    warn!("GrandSlam URL bag failed (http1_only={http1_only}): {err}");
                    errors.push(err.to_string());
                }
            }
        }
        bail!("{}", errors.last().cloned().unwrap_or_else(|| "Failed to initialize GrandSlam".into()));
    }

    /// Fetch the URL bag from GrandSlam and cache it.
    pub async fn fetch_url_bag(
        client: &reqwest_middleware::ClientWithMiddleware,
        base_headers: HeaderMap,
    ) -> Result<Dictionary, Report> {
        Self::fetch_url_bag_mode(client, base_headers, true).await
    }

    async fn fetch_url_bag_mode(
        client: &reqwest_middleware::ClientWithMiddleware,
        base_headers: HeaderMap,
        use_connection_close: bool,
    ) -> Result<Dictionary, Report> {
        let mode = if use_connection_close { "h1" } else { "h2" };
        debug!("Fetching URL bag from GrandSlam (mode={mode})");

        let mut minimal_akd = HeaderMap::new();
        minimal_akd.insert("Accept", HeaderValue::from_static("text/x-xml-plist"));
        minimal_akd.insert(
            "X-MMe-Client-Info",
            HeaderValue::from_static(URL_BAG_CLIENT_INFO),
        );
        minimal_akd.insert("User-Agent", HeaderValue::from_static("akd/1.0"));
        if use_connection_close {
            minimal_akd.insert(reqwest::header::CONNECTION, HeaderValue::from_static("close"));
        }

        let mut legacy_cf = HeaderMap::new();
        legacy_cf.insert("Accept", HeaderValue::from_static("text/x-xml-plist"));
        legacy_cf.insert(
            "X-MMe-Client-Info",
            HeaderValue::from_static(URL_BAG_LEGACY_CLIENT_INFO),
        );
        legacy_cf.insert(
            "User-Agent",
            HeaderValue::from_static("akd/1.0 CFNetwork/808.1.4"),
        );
        if use_connection_close {
            legacy_cf.insert(reqwest::header::CONNECTION, HeaderValue::from_static("close"));
        }

        let mut base_no_ct = base_headers.clone();
        base_no_ct.remove("Content-Type");
        base_no_ct.insert(
            "X-MMe-Client-Info",
            HeaderValue::from_static(URL_BAG_CLIENT_INFO),
        );
        base_no_ct.insert("User-Agent", HeaderValue::from_static("akd/1.0"));

        let profiles = [
            ("minimal-akd", minimal_akd),
            ("legacy-cfnetwork", legacy_cf),
            ("base-no-ct-akd", base_no_ct),
        ];

        let mut last_err: Option<String> = None;

        for (idx, (label, headers)) in profiles.into_iter().enumerate() {
            if idx > 0 {
                #[cfg(not(feature = "wasm"))]
                tokio::time::sleep(std::time::Duration::from_millis(400 * idx as u64)).await;
            }
            debug!("Fetching URL bag (mode={mode}, profile={label})");
            let response = client
                .get(URL_BAG)
                .headers(headers)
                .send()
                .await
                .context("Failed to fetch URL Bag")?;

            let status = response.status();
            let version = response.version();
            let server = response
                .headers()
                .get(reqwest::header::SERVER)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();
            let content_type = response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();
            let body = response
                .text()
                .await
                .context("Failed to read URL Bag response text")?;

            if !status.is_success() || is_html_body(&body) {
                let diag = format_non_plist_error(
                    "Apple GrandSlam URL Bag",
                    status,
                    version,
                    &server,
                    &content_type,
                    &body,
                );
                warn!("URL Bag attempt {mode}/{label} failed: {diag}");
                last_err = Some(diag);
                if is_retryable_status(status) || is_html_body(&body) {
                    continue;
                }
                bail!("{}", last_err.unwrap_or_else(|| "URL Bag request failed".into()));
            }

            match plist::from_bytes::<Dictionary>(body.as_bytes()) {
                Ok(dict) => {
                    let urls = dict
                        .get("urls")
                        .and_then(|v| v.as_dictionary())
                        .cloned()
                        .ok_or_else(|| report!("URL Bag plist missing 'urls' dictionary"))?;
                    return Ok(urls);
                }
                Err(e) => {
                    let diag = format!(
                        "Failed to parse URL Bag plist (HTTP {status}, {version:?}, server: {server}, {content_type}): {e}"
                    );
                    warn!("URL Bag attempt {mode}/{label} parse failed: {diag}");
                    last_err = Some(diag);
                }
            }
        }

        bail!(
            "{}",
            last_err.unwrap_or_else(|| "Failed to fetch URL Bag after retries".into())
        );
    }

    pub fn get_url(&self, key: &str) -> Result<String, Report> {
        let url = self
            .url_bag
            .get_string(key)
            .context("Unable to find key in URL bag")?;
        Ok(url)
    }

    pub fn get(&self, url: &str) -> Result<reqwest_middleware::RequestBuilder, Report> {
        let builder = self
            .client
            .get(url)
            .headers(Self::base_headers_mode(
                &self.client_info,
                false,
                self.use_connection_close,
            )?);

        Ok(builder)
    }

    pub fn get_sms(&self, url: &str) -> Result<reqwest_middleware::RequestBuilder, Report> {
        let builder = self
            .client
            .get(url)
            .headers(Self::base_headers_mode(
                &self.client_info,
                true,
                self.use_connection_close,
            )?);

        Ok(builder)
    }

    pub fn put_sms(&self, url: &str) -> Result<reqwest_middleware::RequestBuilder, Report> {
        let builder = self
            .client
            .put(url)
            .headers(Self::base_headers_mode(
                &self.client_info,
                true,
                self.use_connection_close,
            )?);

        Ok(builder)
    }

    pub fn post(&self, url: &str) -> Result<reqwest_middleware::RequestBuilder, Report> {
        let builder = self
            .client
            .post(url)
            .headers(Self::base_headers_mode(
                &self.client_info,
                false,
                self.use_connection_close,
            )?);

        Ok(builder)
    }

    pub fn post_sms(&self, url: &str) -> Result<reqwest_middleware::RequestBuilder, Report> {
        let builder = self
            .client
            .post(url)
            .headers(Self::base_headers_mode(
                &self.client_info,
                true,
                self.use_connection_close,
            )?);

        Ok(builder)
    }

    pub fn patch(&self, url: &str) -> Result<reqwest_middleware::RequestBuilder, Report> {
        let builder = self
            .client
            .patch(url)
            .headers(Self::base_headers_mode(
                &self.client_info,
                false,
                self.use_connection_close,
            )?);

        Ok(builder)
    }

    pub async fn plist_request(
        &self,
        url: &str,
        body: &Dictionary,
        additional_headers: Option<HeaderMap>,
        retry_limit: Option<u32>,
    ) -> Result<Dictionary, Report> {
        let extra = additional_headers
            .clone()
            .unwrap_or_else(reqwest::header::HeaderMap::new);
        let xml_body = plist_to_xml_string(body);

        let attempts = [
            (self.use_connection_close, true),
            (!self.use_connection_close, false),
            (self.use_connection_close, false),
        ];
        let mut response_opt = None;
        let mut last_send_err: Option<String> = None;

        for (idx, (use_h1, use_existing)) in attempts.into_iter().enumerate() {
            if idx > 0 {
                #[cfg(not(feature = "wasm"))]
                tokio::time::sleep(std::time::Duration::from_millis(450 * idx as u64)).await;
            }
            let client = if use_existing {
                self.client.clone()
            } else {
                match Self::build_client_with_mode(self.debug, self.proxy_url.clone(), use_h1) {
                    Ok(c) => c,
                    Err(e) => {
                        last_send_err = Some(e.to_string());
                        continue;
                    }
                }
            };
            let mut headers = Self::base_headers_mode(&self.client_info, false, use_h1)?;
            headers.extend(extra.clone());
            match client
                .post(url)
                .headers(headers)
                .body(xml_body.clone())
                .send()
                .await
            {
                Ok(resp) => {
                    response_opt = Some(resp);
                    break;
                }
                Err(e) => {
                    let chain = format_error_chain(&e);
                    let mode = if use_h1 { "h1" } else { "h2" };
                    warn!("GrandSlam POST attempt {idx} ({mode}) send failed: {chain}");
                    last_send_err = Some(format!(
                        "Failed to send grandslam request to {url} ({mode}): {chain}"
                    ));
                }
            }
        }

        let Some(result) = response_opt else {
            bail!(
                "{}",
                last_send_err
                    .unwrap_or_else(|| format!("Failed to send grandslam request to {url}"))
            );
        };

        let status = result.status();
        let version = result.version();
        let server = result
            .headers()
            .get(reqwest::header::SERVER)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        if let Some(retries) = retry_limit
            && is_retryable_status(status)
        {
            if retries > 0 {
                warn!(
                    "Received HTTP {status} from grandslam, retrying request ({} retries left)",
                    retries
                );
                #[cfg(not(feature = "wasm"))]
                tokio::time::sleep(std::time::Duration::from_millis(600)).await;
                return Box::pin(self.plist_request(
                    url,
                    body,
                    additional_headers,
                    Some(retries - 1),
                ))
                .await;
            } else {
                bail!("Received HTTP {status} via {version:?} (server: {server}) from grandslam, no retries left");
            }
        }

        let content_type = result
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let resp = result
            .text()
            .await
            .context("Failed to read grandslam response as text")?;

        if !status.is_success() || is_html_body(&resp) {
            bail!(
                "{}",
                format_non_plist_error("Apple GrandSlam", status, version, &server, &content_type, &resp)
            );
        }

        let dict: Dictionary = plist::from_bytes(resp.as_bytes())
            .context("Failed to parse grandslam response plist")
            .attach_with(|| resp.clone())?;

        let response_plist = dict
            .get("Response")
            .and_then(|v| v.as_dictionary())
            .cloned()
            .ok_or_else(|| {
                report!("grandslam response missing 'Response'")
                    .attach(pretty_print_dictionary(&dict))
            })?;

        Ok(response_plist)
    }

    fn base_headers_mode(
        client_info: &AnisetteClientInfo,
        sms: bool,
        use_connection_close: bool,
    ) -> Result<reqwest::header::HeaderMap, Report> {
        let mut headers = reqwest::header::HeaderMap::new();
        if !sms {
            headers.insert("Content-Type", HeaderValue::from_static("text/x-xml-plist"));
            headers.insert("Accept", HeaderValue::from_static("text/x-xml-plist"));
        } else {
            headers.insert("Content-Type", HeaderValue::from_static("application/json"));
            headers.insert("Accept", HeaderValue::from_static("application/json"));
        }
        headers.insert(
            "X-MMe-Client-Info",
            HeaderValue::from_str(&client_info.client_info)?,
        );
        headers.insert(
            "User-Agent",
            HeaderValue::from_str(&client_info.user_agent)?,
        );
        headers.insert("X-Apple-Client-App-Name", HeaderValue::from_static("Xcode"));
        headers.insert("X-Apple-I-Client-Bundle-Id", HeaderValue::from_static("com.apple.dt.Xcode"));
        headers.insert("X-Apple-I-SRL-NO", HeaderValue::from_static("C02000000000"));
        headers.insert(
            "X-Xcode-Version",
            HeaderValue::from_static("27.0 (27A5218g)"),
        );
        headers.insert(
            "X-Apple-App-Info",
            HeaderValue::from_static("com.apple.gs.xcode.auth"),
        );
        if use_connection_close {
            headers.insert(
                reqwest::header::CONNECTION,
                HeaderValue::from_static("close"),
            );
        }

        Ok(headers)
    }

    /// Build a reqwest client with the Apple root certificate.
    pub fn build_reqwest_client(
        #[cfg(not(feature = "wasm"))] debug: bool,
        #[cfg(feature = "wasm")] _debug: bool,
        proxy_url: Option<String>,
    ) -> Result<reqwest_middleware::ClientWithMiddleware, Report> {
        Self::build_client_with_mode(
            #[cfg(not(feature = "wasm"))]
            debug,
            #[cfg(feature = "wasm")]
            _debug,
            proxy_url,
            true,
        )
    }

    fn build_client_with_mode(
        #[cfg(not(feature = "wasm"))] debug: bool,
        #[cfg(feature = "wasm")] _debug: bool,
        proxy_url: Option<String>,
        http1_only: bool,
    ) -> Result<reqwest_middleware::ClientWithMiddleware, Report> {
        #[cfg(not(feature = "wasm"))]
        let cert = Certificate::from_der(APPLE_ROOT)?;
        #[cfg(not(feature = "wasm"))]
        let client = {
            let mut b = ClientBuilder::new()
                .add_root_certificate(cert)
                .connect_timeout(std::time::Duration::from_secs(12))
                .timeout(std::time::Duration::from_secs(25))
                .pool_max_idle_per_host(0)
                .danger_accept_invalid_certs(debug)
                .connection_verbose(debug);
            if http1_only {
                b = b.http1_only().http1_title_case_headers();
            }
            b.build()?
        };
        #[cfg(feature = "wasm")]
        let client = {
            let _ = http1_only;
            ClientBuilder::new().build()?
        };

        let builder = MwClientBuilder::new(client);
        let builder = if let Some(proxy_url) = proxy_url {
            builder.with(WasmProxyMiddleware::new(proxy_url))
        } else {
            builder
        };
        Ok(builder.build())
    }
}

pub trait GrandSlamErrorChecker {
    fn check_grandslam_error(self) -> Result<Dictionary, Report<SideloadError>>;
}

impl GrandSlamErrorChecker for Dictionary {
    fn check_grandslam_error(self) -> Result<Self, Report<SideloadError>> {
        let result = match self.get("Status") {
            Some(plist::Value::Dictionary(d)) => d,
            _ => &self,
        };

        if result.get_signed_integer("ec").unwrap_or(0) != 0 {
            bail!(SideloadError::AuthWithMessage(
                result.get_signed_integer("ec").unwrap_or(-1),
                result.get_str("em").unwrap_or("Unknown error").to_string(),
            ))
        }

        Ok(self)
    }
}
