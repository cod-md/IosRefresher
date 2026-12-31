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
    content_type: &str,
    body: &str,
) -> String {
    let ct = if content_type.is_empty() {
        "unknown"
    } else {
        content_type
    };
    let title_part = extract_html_title(body)
        .map(|t| format!("; title: \"{t}\""))
        .unwrap_or_default();
    let hint = if status == reqwest::StatusCode::SERVICE_UNAVAILABLE
        || status == reqwest::StatusCode::FORBIDDEN
        || is_html_body(body)
    {
        " Apple's edge server (or a VPN/proxy/ISP on this network) rejected or intercepted gsa.apple.com. Try disabling any VPN/proxy, switching between Wi-Fi and mobile data, or retrying in a few minutes."
    } else {
        ""
    };
    format!("{context} returned HTTP {status} ({ct}{title_part}).{hint}")
}

pub struct GrandSlam {
    pub client: reqwest_middleware::ClientWithMiddleware,
    pub client_info: AnisetteClientInfo,
    url_bag: Dictionary,
}

impl GrandSlam {
    /// Create a new GrandSlam instance
    ///
    /// # Arguments
    /// - `client`: The reqwest client to use for requests
    pub async fn new(
        client_info: AnisetteClientInfo,
        debug: bool,
        proxy_url: Option<String>,
    ) -> Result<Self, Report> {
        let client =
            Self::build_reqwest_client(debug, proxy_url).context("Failed to build HTTP client")?;
        let base_headers = Self::base_headers(&client_info, false)?;
        let url_bag = Self::fetch_url_bag(&client, base_headers).await?;
        Ok(Self {
            client,
            client_info,
            url_bag,
        })
    }

    /// Fetch the URL bag from GrandSlam and cache it.
    ///
    /// Uses bodyless GET header profiles (omitting Content-Type on the first attempts),
    /// retries on transient 429/5xx or HTML responses, and surfaces the real HTTP status
    /// and HTML title when Apple's edge or a proxy returns an HTML error page.
    pub async fn fetch_url_bag(
        client: &reqwest_middleware::ClientWithMiddleware,
        base_headers: HeaderMap,
    ) -> Result<Dictionary, Report> {
        debug!("Fetching URL bag from GrandSlam");

        let mut minimal_akd = HeaderMap::new();
        minimal_akd.insert("Accept", HeaderValue::from_static("text/x-xml-plist"));
        minimal_akd.insert(
            "X-Mme-Client-Info",
            HeaderValue::from_static(URL_BAG_CLIENT_INFO),
        );
        minimal_akd.insert("User-Agent", HeaderValue::from_static("akd/1.0"));
        minimal_akd.insert(reqwest::header::CONNECTION, HeaderValue::from_static("close"));

        let mut legacy_cf = HeaderMap::new();
        legacy_cf.insert("Accept", HeaderValue::from_static("text/x-xml-plist"));
        legacy_cf.insert(
            "X-Mme-Client-Info",
            HeaderValue::from_static(URL_BAG_LEGACY_CLIENT_INFO),
        );
        legacy_cf.insert(
            "User-Agent",
            HeaderValue::from_static("akd/1.0 CFNetwork/808.1.4"),
        );
        legacy_cf.insert(reqwest::header::CONNECTION, HeaderValue::from_static("close"));

        let mut base_no_ct = base_headers.clone();
        base_no_ct.remove("Content-Type");
        base_no_ct.insert(
            "X-Mme-Client-Info",
            HeaderValue::from_static(URL_BAG_CLIENT_INFO),
        );
        base_no_ct.insert("User-Agent", HeaderValue::from_static("akd/1.0"));

        let mut base_legacy = base_headers;
        base_legacy.insert(
            "X-Mme-Client-Info",
            HeaderValue::from_static(URL_BAG_LEGACY_CLIENT_INFO),
        );

        let profiles = [
            ("minimal-akd", minimal_akd),
            ("legacy-cfnetwork", legacy_cf),
            ("base-no-ct-akd", base_no_ct),
            ("base-legacy", base_legacy),
        ];

        let mut last_err: Option<String> = None;

        for (idx, (label, headers)) in profiles.into_iter().enumerate() {
            if idx > 0 {
                #[cfg(not(feature = "wasm"))]
                tokio::time::sleep(std::time::Duration::from_millis(450 * idx as u64)).await;
            }
            debug!("Fetching URL bag (profile={label})");
            let response = client
                .get(URL_BAG)
                .headers(headers)
                .send()
                .await
                .context("Failed to fetch URL Bag")?;

            let status = response.status();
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
                    &content_type,
                    &body,
                );
                warn!("URL Bag attempt {label} failed: {diag}");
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
                        "Failed to parse URL Bag plist (HTTP {status}, {content_type}): {e}"
                    );
                    warn!("URL Bag attempt {label} parse failed: {diag}");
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
            .headers(Self::base_headers(&self.client_info, false)?);

        Ok(builder)
    }

    pub fn get_sms(&self, url: &str) -> Result<reqwest_middleware::RequestBuilder, Report> {
        let builder = self
            .client
            .get(url)
            .headers(Self::base_headers(&self.client_info, true)?);

        Ok(builder)
    }

    pub fn put_sms(&self, url: &str) -> Result<reqwest_middleware::RequestBuilder, Report> {
        let builder = self
            .client
            .put(url)
            .headers(Self::base_headers(&self.client_info, true)?);

        Ok(builder)
    }

    pub fn post(&self, url: &str) -> Result<reqwest_middleware::RequestBuilder, Report> {
        let builder = self
            .client
            .post(url)
            .headers(Self::base_headers(&self.client_info, false)?);

        Ok(builder)
    }

    pub fn post_sms(&self, url: &str) -> Result<reqwest_middleware::RequestBuilder, Report> {
        let builder = self
            .client
            .post(url)
            .headers(Self::base_headers(&self.client_info, true)?);

        Ok(builder)
    }

    pub fn patch(&self, url: &str) -> Result<reqwest_middleware::RequestBuilder, Report> {
        let builder = self
            .client
            .patch(url)
            .headers(Self::base_headers(&self.client_info, false)?);

        Ok(builder)
    }

    pub async fn plist_request(
        &self,
        url: &str,
        body: &Dictionary,
        additional_headers: Option<HeaderMap>,
        retry_limit: Option<u32>,
    ) -> Result<Dictionary, Report> {
        let result = self
            .post(url)?
            .headers(
                additional_headers
                    .clone()
                    .unwrap_or_else(reqwest::header::HeaderMap::new),
            )
            .body(plist_to_xml_string(body))
            .send()
            .await
            .context("Failed to send grandslam request")?;

        let status = result.status();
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
                bail!("Received HTTP {status} from grandslam, no retries left");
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
                format_non_plist_error("Apple GrandSlam", status, &content_type, &resp)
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

    fn base_headers(
        client_info: &AnisetteClientInfo,
        sms: bool,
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
            "X-Mme-Client-Info",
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
        headers.insert(
            reqwest::header::CONNECTION,
            HeaderValue::from_static("close"),
        );

        Ok(headers)
    }

    /// Build a reqwest client with the Apple root certificate
    ///
    /// # Arguments
    /// - `debug`: DANGER, If true, accept invalid certificates and enable verbose connection logging
    /// # Errors
    /// Returns an error if the reqwest client cannot be built
    pub fn build_reqwest_client(
        #[cfg(not(feature = "wasm"))] debug: bool,
        #[cfg(feature = "wasm")] _debug: bool,
        proxy_url: Option<String>,
    ) -> Result<reqwest_middleware::ClientWithMiddleware, Report> {
        #[cfg(not(feature = "wasm"))]
        let cert = Certificate::from_der(APPLE_ROOT)?;
        #[cfg(not(feature = "wasm"))]
        let client = ClientBuilder::new()
            .add_root_certificate(cert)
            .http1_title_case_headers()
            .danger_accept_invalid_certs(debug)
            .connection_verbose(debug)
            // .pool_max_idle_per_host(0)
            .build()?;
        #[cfg(feature = "wasm")]
        let client = ClientBuilder::new().build()?;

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
