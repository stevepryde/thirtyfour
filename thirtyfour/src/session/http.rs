use std::sync::Arc;

use base64::Engine;
use bytes::Bytes;
use http::{
    HeaderValue, Request, Response,
    header::{ACCEPT, AUTHORIZATION, CONNECTION, CONTENT_TYPE, USER_AGENT},
};
use percent_encoding::percent_decode_str;
use serde_json::Value;
use url::Url;

use crate::{
    ElementId, ElementRef, RequestData, WebElement,
    common::config::WebDriverConfig,
    prelude::{WebDriverError, WebDriverResult},
};

use super::handle::SessionHandle;

/// Enum representing the body of an HTTP request.
#[derive(Debug, Clone)]
pub enum Body<'a> {
    /// Empty body.
    Empty,
    /// JSON body.
    Json(&'a Value),
}

impl<'a, T: Into<Option<&'a Value>>> From<T> for Body<'a> {
    fn from(value: T) -> Self {
        match value.into() {
            None => Body::Empty,
            Some(value) => Body::Json(value),
        }
    }
}

/// Trait used to implement a HTTP client.
#[async_trait::async_trait]
pub trait HttpClient: Send + Sync + 'static {
    /// Send an HTTP request and return the response.
    async fn send(&self, request: Request<Body<'_>>) -> WebDriverResult<Response<Bytes>>;

    /// Make a new HttpClient, that **has no connection to the previous I/O drivers of self's runtime**
    /// this is used when dropping the webdriver but the old runtime has already shut down
    /// or couldn't prove its availability
    /// this isn't a simple clone,
    /// this new client needs to be able to run in a new runtime even if the old runtime has been destroyed
    //
    // needed for object safety
    #[allow(clippy::new_ret_no_self)]
    #[allow(clippy::wrong_self_convention)]
    async fn new(&self) -> Arc<dyn HttpClient>;
}

#[cfg(feature = "reqwest")]
#[async_trait::async_trait]
impl HttpClient for reqwest::Client {
    async fn send(&self, request: Request<Body<'_>>) -> WebDriverResult<Response<Bytes>> {
        let (parts, body) = request.into_parts();

        let mut req = self.request(parts.method, parts.uri.to_string());
        for (key, value) in parts.headers.into_iter() {
            let key = match key {
                Some(x) => x,
                None => continue,
            };
            req = req.header(key, value);
        }
        match body {
            Body::Empty => req = req.body(reqwest::Body::default()),
            Body::Json(json) => {
                req = req.json(json);
            }
        }

        let resp = req.send().await?;
        let status = resp.status();
        let mut builder = Response::builder();

        builder = builder.status(status);
        for (key, value) in resp.headers().iter() {
            builder = builder.header(key.clone(), value.clone());
        }

        let body = resp.bytes().await?;
        let body_str = String::from_utf8_lossy(&body).into_owned();
        let resp = builder
            .body(body)
            .map_err(|_| WebDriverError::UnknownResponse(status.as_u16(), body_str))?;
        Ok(resp)
    }

    async fn new(&self) -> Arc<dyn HttpClient> {
        Arc::new(self.clone())
    }
}

#[cfg(all(feature = "reqwest", test))]
mod tests {
    #[test]
    fn test_reqwest_clone_ok() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let client = rt.block_on(async move {
            let client = reqwest::Client::new();
            let resp = client.get("https://google.com/").send().await.unwrap();
            assert_eq!(resp.status(), 200);
            let _ = resp.text().await.unwrap();
            client
        });

        drop(rt);

        tokio::runtime::Runtime::new().unwrap().block_on(async move {
            let resp = client.get("https://google.com/").send().await.unwrap();
            assert_eq!(resp.status(), 200);
            let _ = resp.text().await.unwrap();
        });
    }
}

#[cfg(feature = "reqwest")]
pub(crate) fn create_reqwest_client(timeout: std::time::Duration) -> reqwest::Client {
    reqwest::Client::builder().timeout(timeout).build().expect("Failed to create reqwest client")
}

// Null client so that we can compile without the `reqwest` feature.
#[cfg(not(feature = "reqwest"))]
pub(crate) mod null_client {
    use super::*;

    pub struct NullHttpClient;

    #[async_trait::async_trait]
    impl HttpClient for NullHttpClient {
        async fn send(&self, _: Request<Body<'_>>) -> WebDriverResult<Response<Bytes>> {
            panic!("Either enable the `reqwest` feature or implement your own `HttpClient`")
        }

        async fn new(&self) -> Arc<dyn HttpClient> {
            Arc::new(NullHttpClient)
        }
    }

    pub(crate) fn create_null_client() -> NullHttpClient {
        NullHttpClient
    }
}

/// Percent-decode a URL userinfo component (username or password).
fn percent_decode_userinfo(encoded: &str) -> String {
    percent_decode_str(encoded).decode_utf8_lossy().into_owned()
}

/// Remove URL userinfo from `url` and return decoded HTTP Basic credentials (`user:pass`).
///
/// [`Url::username`] / [`Url::password`] return percent-encoded values. HTTP Basic
/// needs the decoded form, and the request URI must not still contain userinfo
/// or clients such as reqwest will add a second `Authorization` header.
fn take_decoded_basic_credentials(url: &mut Url) -> Option<String> {
    let username = url.username();
    let password = url.password();
    if username.is_empty() && password.is_none() {
        return None;
    }

    let user = percent_decode_userinfo(username);
    let pass = password.map(percent_decode_userinfo).unwrap_or_default();
    let _ = url.set_username("");
    let _ = url.set_password(None);
    Some(format!("{user}:{pass}"))
}

#[tracing::instrument(skip_all)]
pub(crate) async fn run_webdriver_cmd(
    client: &dyn HttpClient,
    request_data: &RequestData,
    server_url: &Url,
    config: &WebDriverConfig,
) -> WebDriverResult<CmdResponse> {
    tracing::debug!("webdriver request: {request_data}");
    let mut uri = server_url
        .join(&request_data.uri)
        .map_err(|e| WebDriverError::ParseError(format!("invalid url: {e}")))?;
    let basic_credentials = take_decoded_basic_credentials(&mut uri);
    let mut builder = http::Request::builder()
        .method(request_data.method.clone())
        .uri(uri.as_str())
        .header(ACCEPT, HeaderValue::from_static("application/json"))
        .header(CONTENT_TYPE, HeaderValue::from_static("application/json;charset=UTF-8"))
        .header(USER_AGENT, config.user_agent.clone());

    // Authentication. Userinfo was stripped from `uri` above so HTTP clients
    // that auto-apply URL credentials (e.g. reqwest) do not send a second header.
    if let Some(credentials) = basic_credentials {
        let base64_string = base64::prelude::BASE64_STANDARD.encode(credentials);
        builder = builder.header(AUTHORIZATION, format!("Basic {base64_string}"));
    }

    // Optional headers.
    if config.keep_alive {
        builder = builder.header(CONNECTION, "keep-alive");
    }

    let body = match &request_data.body {
        Some(body) => Body::from(body),
        None => Body::Empty,
    };

    let request = builder
        .body(body)
        .map_err(|e| WebDriverError::RequestFailed(format!("invalid request body: {e}")))?;
    let response = client.send(request).await?;
    let status = response.status().as_u16();
    let lossy_response = String::from_utf8_lossy(response.body());
    tracing::debug!("webdriver response: {status} {lossy_response}");
    match status {
        200..=399 => match serde_json::from_slice(response.body()) {
            Ok(v) => Ok(CmdResponse {
                body: v,
                status,
            }),
            Err(_) => Err(WebDriverError::parse(status, lossy_response.into_owned())),
        },
        _ => Err(WebDriverError::parse(status, lossy_response.into_owned())),
    }
}

/// Struct representing a WebDriver command response.
#[derive(Debug, Clone)]
pub struct CmdResponse {
    /// The body of the response.
    pub body: Value,
    /// The HTTP status code of the response.
    pub status: u16,
}

impl CmdResponse {
    /// Get the `value` field of the response as a JSON value.
    pub fn value_json(self) -> WebDriverResult<Value> {
        match self.body {
            Value::Object(mut x) => x
                .remove("value")
                .ok_or_else(|| WebDriverError::Json("Unexpected response body".to_string())),
            _ => Err(WebDriverError::Json("Unexpected response body".to_string())),
        }
    }

    /// Deserialize the value of the response.
    pub fn value<T: serde::de::DeserializeOwned>(self) -> WebDriverResult<T> {
        serde_json::from_value(self.value_json()?)
            .map_err(|e| WebDriverError::Json(format!("Failed to decode response body: {:?}", e)))
    }

    /// Deserialize the element from the response.
    pub fn element(self, handle: Arc<SessionHandle>) -> WebDriverResult<WebElement> {
        let elem_id: ElementRef = serde_json::from_value(self.value_json()?)?;
        Ok(WebElement::new(ElementId::from(elem_id.id()), handle))
    }

    /// Deserialize a list of elements from the response.
    pub fn elements(self, handle: Arc<SessionHandle>) -> WebDriverResult<Vec<WebElement>> {
        let values: Vec<ElementRef> = serde_json::from_value(self.value_json()?)?;
        Ok(values
            .into_iter()
            .map(|x| WebElement::new(ElementId::from(x.id()), handle.clone()))
            .collect())
    }
}

#[cfg(test)]
mod cmd_auth_tests {
    use super::*;
    use crate::RequestData;
    use http::Method;
    use std::sync::Mutex;

    struct CapturedRequest {
        uri: String,
        authorization: Vec<String>,
    }

    struct CapturingClient {
        captured: Mutex<Option<CapturedRequest>>,
    }

    #[async_trait::async_trait]
    impl HttpClient for CapturingClient {
        async fn send(&self, request: Request<Body<'_>>) -> WebDriverResult<Response<Bytes>> {
            let authorization = request
                .headers()
                .get_all(AUTHORIZATION)
                .iter()
                .map(|value| value.to_str().unwrap().to_string())
                .collect();
            *self.captured.lock().unwrap() = Some(CapturedRequest {
                uri: request.uri().to_string(),
                authorization,
            });
            Ok(Response::builder().status(200).body(Bytes::from(r#"{"value":null}"#)).unwrap())
        }

        async fn new(&self) -> Arc<dyn HttpClient> {
            panic!("run_webdriver_cmd must not replace the client")
        }
    }

    async fn send_cmd(server_url: &str) -> CapturedRequest {
        let client = CapturingClient {
            captured: Mutex::new(None),
        };
        run_webdriver_cmd(
            &client,
            &RequestData::new(Method::GET, "/status"),
            &Url::parse(server_url).unwrap(),
            &WebDriverConfig::default(),
        )
        .await
        .unwrap();
        client.captured.into_inner().unwrap().unwrap()
    }

    fn decoded_basic_auth(headers: &[String]) -> Vec<String> {
        headers
            .iter()
            .map(|header| {
                let encoded = header.strip_prefix("Basic ").expect("Basic scheme");
                String::from_utf8(base64::prelude::BASE64_STANDARD.decode(encoded).unwrap())
                    .unwrap()
            })
            .collect()
    }

    fn assert_no_userinfo(uri: &str) {
        let parsed = Url::parse(uri).unwrap();
        assert_eq!(parsed.username(), "");
        assert_eq!(parsed.password(), None);
        assert!(!parsed.authority().contains('@'), "request URI still contains userinfo: {uri}");
    }

    #[test]
    fn take_decoded_basic_credentials_strips_userinfo_and_decodes_password() {
        let mut url = Url::parse("http://anna:p%40ss%2F1@grid.example/wd/hub").unwrap();
        assert_eq!(take_decoded_basic_credentials(&mut url).as_deref(), Some("anna:p@ss/1"));
        assert_eq!(url.as_str(), "http://grid.example/wd/hub");
        assert_eq!(url.username(), "");
        assert_eq!(url.password(), None);
    }

    #[test]
    fn take_decoded_basic_credentials_decodes_username_and_password() {
        let mut url = Url::parse("http://a%40nna:p%40ss%2F1@grid.example/").unwrap();
        assert_eq!(take_decoded_basic_credentials(&mut url).as_deref(), Some("a@nna:p@ss/1"));
        assert_eq!(url.as_str(), "http://grid.example/");
    }

    #[test]
    fn take_decoded_basic_credentials_leaves_urls_without_userinfo_unchanged() {
        let mut url = Url::parse("http://grid.example:4444/wd/hub").unwrap();
        assert_eq!(take_decoded_basic_credentials(&mut url), None);
        assert_eq!(url.as_str(), "http://grid.example:4444/wd/hub");
    }

    #[tokio::test]
    async fn run_webdriver_cmd_sends_one_decoded_basic_auth_header_and_strips_userinfo() {
        let captured = send_cmd("http://anna:p%40ss%2F1@grid.example:4444/").await;
        assert_eq!(decoded_basic_auth(&captured.authorization), ["anna:p@ss/1"]);
        assert_no_userinfo(&captured.uri);
        assert_eq!(captured.uri, "http://grid.example:4444/status");
    }

    #[tokio::test]
    async fn run_webdriver_cmd_sends_one_plain_basic_auth_header() {
        let captured = send_cmd("http://anna:secret@grid.example:4444/").await;
        assert_eq!(decoded_basic_auth(&captured.authorization), ["anna:secret"]);
        assert_no_userinfo(&captured.uri);
        assert_eq!(captured.uri, "http://grid.example:4444/status");
    }

    #[tokio::test]
    async fn run_webdriver_cmd_omits_authorization_when_url_has_no_userinfo() {
        let captured = send_cmd("http://grid.example:4444/").await;
        assert!(captured.authorization.is_empty());
        assert_eq!(captured.uri, "http://grid.example:4444/status");
    }
}

#[cfg(all(feature = "reqwest", test))]
mod reqwest_basic_auth_tests {
    use super::*;
    use crate::RequestData;
    use http::Method;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    async fn capture_raw_request(login: &str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut connection, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            loop {
                let mut buf = [0; 4096];
                let n = connection.read(&mut buf).unwrap();
                request.extend_from_slice(&buf[..n]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let _ = connection.write_all(
                b"HTTP/1.1 500 Internal Server Error\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
            );
            String::from_utf8_lossy(&request).into_owned()
        });

        let client = reqwest::Client::new();
        let url = Url::parse(&format!("http://{login}@{addr}/")).unwrap();
        // The toy server only exists to capture headers; the status code is irrelevant.
        let _ = run_webdriver_cmd(
            &client,
            &RequestData::new(Method::GET, "/status"),
            &url,
            &WebDriverConfig::default(),
        )
        .await;

        server.join().unwrap()
    }

    fn authorization_values(request: &str) -> Vec<String> {
        request
            .lines()
            .filter(|line| line.to_ascii_lowercase().starts_with("authorization:"))
            .map(|line| line.split_once(':').unwrap().1.trim().to_string())
            .collect()
    }

    fn decode_basic(value: &str) -> String {
        let encoded = value.strip_prefix("Basic ").expect("Basic scheme");
        String::from_utf8(base64::prelude::BASE64_STANDARD.decode(encoded).unwrap()).unwrap()
    }

    #[tokio::test]
    async fn reqwest_sends_a_single_decoded_basic_authorization_header() {
        for (login, expected) in
            [("anna:secret", "anna:secret"), ("anna:p%40ss%2F1", "anna:p@ss/1")]
        {
            let request = capture_raw_request(login).await;
            let auths = authorization_values(&request);
            assert_eq!(auths.len(), 1, "expected one Authorization header, got:\n{request}");
            assert_eq!(decode_basic(&auths[0]), expected);
            let request_line = request.lines().next().unwrap();
            assert!(
                !request_line.contains('@'),
                "request line still contains userinfo: {request_line}"
            );
        }
    }
}
