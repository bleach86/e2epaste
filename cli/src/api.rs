//! The site's JSON API (see the server's src/api.rs and src/access.rs).

use std::time::Duration;

use reqwest::{Response, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;

use crate::error::Error;

/// The paste format this client makes; the server must take it.
pub const FORMAT_VERSION: u32 = e2epaste_format::FORMAT_VERSION;

/// The whole of a small JSON request, body included.
const TIMEOUT: Duration = Duration::from_secs(60);
/// For a request that moves a paste's text or attachment (a 1 MiB chunk up,
/// or the whole file down), which can take longer than that on a slow
/// connection: a limit on each wait for the connection instead, so only a
/// stalled transfer gives up. For an upload the one wait is for the answer,
/// which comes after everything is sent, so this allows for a slow one.
const READ_TIMEOUT: Duration = Duration::from_secs(180);
const TRIES: u32 = 4;

pub struct Api {
    http: reqwest::Client,
    site: Url,
}

#[derive(Deserialize, Serialize, Clone, Debug)]
pub struct Limits {
    pub format_version: u32,
    pub max_paste_bytes: u64,
    pub max_file_bytes: Option<u64>,
    pub max_paste_label: String,
    pub max_file_label: Option<String>,
}

/// A new paste, as /api/submit_paste takes it.
#[derive(Serialize)]
pub struct NewPaste {
    pub content: String,
    pub iv: Vec<u8>,
    pub expires_in: u64,
    pub max_views: Option<u64>,
    pub delete_after_open: Option<u64>,
    pub key_fragment: String,
    pub has_password: bool,
    pub version: u32,
    pub title: String,
    pub syntax: String,
    pub file_name: Option<String>,
    pub file_size: Option<u64>,
    pub access_hash: String,
}

#[derive(Deserialize)]
pub struct Created {
    pub id: String,
    pub upload_token: Option<String>,
    pub delete_token: Option<String>,
}

/// What /api/info says about a paste: no content, and no view used.
#[derive(Deserialize, Clone, Debug)]
pub struct Info {
    pub id: String,
    pub version: u32,
    pub iv: Vec<u8>,
    pub has_password: bool,
    pub syntax: String,
    /// Seconds since the epoch.
    pub timestamp: i64,
    /// Milliseconds since the epoch.
    pub expires: Option<u64>,
    pub views: u64,
    pub max_views: Option<u64>,
    pub has_attachment: bool,
    /// v1 and v2 only: their titles weren't encrypted.
    pub title: Option<String>,
    pub delete_after_open: Option<u64>,
}

/// An opened paste (one view counted).
#[derive(Deserialize)]
pub struct Opened {
    pub content: String,
    pub title: String,
    pub file_name: Option<String>,
    pub views: u64,
    pub expires: Option<u64>,
    pub last_view: bool,
    pub download_ticket: Option<String>,
}

impl Api {
    pub fn new(site: Url) -> Result<Api, Error> {
        Api::with_roots(site, system_roots())
    }

    /// A client that trusts `roots`, or with `None`, what the platform's
    /// verifier trusts.
    fn with_roots(site: Url, roots: Option<Vec<reqwest::Certificate>>) -> Result<Api, Error> {
        let mut builder = reqwest::Client::builder()
            .user_agent(concat!("e2ep/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(20))
            .read_timeout(READ_TIMEOUT)
            // Shorter than servers keep idle connections (Apache: 5 s), so one
            // that closed during slow password stretching isn't reused.
            .pool_idle_timeout(Duration::from_secs(3));
        if let Some(roots) = roots {
            builder = builder.tls_certs_only(roots);
        }
        let http = builder
            .build()
            .map_err(|e| Error::Other(format!("can't start the HTTP client: {e}")))?;
        Ok(Api { http, site })
    }

    pub fn site(&self) -> &Url {
        &self.site
    }

    fn url(&self, path: &str) -> Url {
        self.site.join(path).expect("a relative API path")
    }

    /// Sends the request built by `build`. If `repeatable`, tries again after
    /// network errors and server errors (5xx); creating, opening and
    /// deleting aren't, since the first try may have worked (a second paste,
    /// a second view used, or "not found"). Refusals are returned as errors.
    ///
    /// `size` says how long the request may take: a small JSON call has a
    /// limit on the whole thing, a paste's text or attachment only on each
    /// wait.
    async fn send(
        &self,
        what: Refusing,
        size: Size,
        repeatable: bool,
        build: impl Fn() -> reqwest::RequestBuilder,
    ) -> Result<Response, Error> {
        let mut attempt = 1;
        loop {
            let request = match size {
                Size::Small => build().timeout(TIMEOUT),
                Size::Large => build(),
            };
            let result = request.send().await;
            let retry = repeatable
                && match &result {
                    Err(_) => true,
                    Ok(response) => response.status().is_server_error(),
                };
            if retry && attempt < TRIES {
                tokio::time::sleep(Duration::from_secs(attempt as u64)).await;
                attempt += 1;
                continue;
            }
            let response = result.map_err(|e| {
                Error::Network(format!("can't reach {}: {}", self.site, describe(e)))
            })?;
            // The last chunk ends the upload, so sending it again after its
            // answer got lost is refused: the attachment has arrived.
            let already_uploaded = attempt > 1
                && matches!(what, Refusing::Attachment { last: true })
                && response.status() == StatusCode::FORBIDDEN;
            if response.status().is_success() || already_uploaded {
                return Ok(response);
            }
            return Err(refusal(response, what).await);
        }
    }

    pub async fn limits(&self) -> Result<Limits, Error> {
        let response = self
            .send(Refusing::Site, Size::Small, true, || {
                self.http.get(self.url("api/limits"))
            })
            .await
            .map_err(|e| match e {
                Error::NotFound => Error::Unsupported(format!(
                    "{} runs an older e2ePaste without the paste format this client makes",
                    self.site
                )),
                other => other,
            })?;
        let limits: Limits = json(response).await?;
        if limits.format_version < FORMAT_VERSION {
            return Err(Error::Unsupported(format!(
                "{} takes paste format {}, but this client makes format {FORMAT_VERSION}",
                self.site, limits.format_version
            )));
        }
        Ok(limits)
    }

    pub async fn create(&self, paste: &NewPaste) -> Result<Created, Error> {
        let response = self
            .send(Refusing::Paste, Size::Large, false, || {
                self.http.post(self.url("api/submit_paste")).json(paste)
            })
            .await?;
        json(response).await
    }

    pub async fn upload_chunk(
        &self,
        id: &str,
        token: &str,
        index: u64,
        last: bool,
        chunk: Vec<u8>,
    ) -> Result<(), Error> {
        let url = self.url(&format!("api/upload-attachment/{id}/{index}?last={last}"));
        self.send(Refusing::Attachment { last }, Size::Large, true, || {
            self.http
                .post(url.clone())
                .header("Content-Type", "application/octet-stream")
                .header("X-Upload-Token", token)
                .body(chunk.clone())
        })
        .await?;
        Ok(())
    }

    pub async fn info(&self, id: &str) -> Result<Info, Error> {
        let response = self
            .send(Refusing::Paste, Size::Small, true, || {
                self.http.get(self.url(&format!("api/info/{id}")))
            })
            .await?;
        json(response).await
    }

    pub async fn open(&self, id: &str, proof: Option<&str>) -> Result<Opened, Error> {
        let body = serde_json::json!({ "proof": proof });
        let response = self
            .send(Refusing::Open, Size::Large, false, || {
                self.http
                    .post(self.url(&format!("api/open/{id}")))
                    .json(&body)
            })
            .await?;
        json(response).await
    }

    pub async fn download(&self, id: &str, ticket: &str) -> Result<Response, Error> {
        self.send(Refusing::Paste, Size::Large, true, || {
            self.http
                .get(self.url(&format!("api/download-attachment/{id}")))
                .header("X-Download-Ticket", ticket)
        })
        .await
    }

    /// Says that the attachment has been saved, so the site can delete a
    /// used-up paste at once instead of within the hour.
    pub async fn attachment_saved(&self, id: &str, ticket: &str) -> Result<(), Error> {
        self.send(Refusing::Paste, Size::Small, true, || {
            self.http
                .post(self.url(&format!("api/attachment-saved/{id}")))
                .header("X-Download-Ticket", ticket)
        })
        .await?;
        Ok(())
    }

    pub async fn delete(&self, id: &str, token: &str) -> Result<(), Error> {
        self.send(Refusing::Delete, Size::Small, false, || {
            self.http
                .post(self.url(&format!("api/delete/{id}")))
                .header("X-Delete-Token", token)
        })
        .await?;
        Ok(())
    }
}

/// The certificates in the system's bundle file (e.g.
/// /etc/ssl/certs/ca-certificates.crt), or `None` to leave them to reqwest's
/// platform verifier: when SSL_CERT_FILE or SSL_CERT_DIR is set, or there's
/// no bundle.
///
/// The platform verifier reads the bundle and every file in the certificate
/// directory too, which holds the same certificates again (under their hash
/// names). Reading the bundle alone saves that: 0.4 s a command on a 70 MHz
/// computer. A certificate added to the directory but not the bundle (which
/// update-ca-certificates does both of) needs SSL_CERT_DIR.
#[cfg(all(unix, not(target_os = "android"), not(target_vendor = "apple")))]
fn system_roots() -> Option<Vec<reqwest::Certificate>> {
    if openssl_probe::has_ssl_cert_env_vars() {
        return None;
    }
    let pem = std::fs::read(openssl_probe::probe().cert_file?).ok()?;
    roots_from_pem(&pem)
}

/// macOS and Windows: their own certificate stores, through the platform
/// verifier.
#[cfg(not(all(unix, not(target_os = "android"), not(target_vendor = "apple"))))]
fn system_roots() -> Option<Vec<reqwest::Certificate>> {
    None
}

/// The certificates in a PEM bundle, or `None` if there are none. Like the
/// platform verifier, it skips any that can't be used rather than failing,
/// which reqwest would do for all of them.
#[cfg(all(unix, not(target_os = "android"), not(target_vendor = "apple")))]
fn roots_from_pem(pem: &[u8]) -> Option<Vec<reqwest::Certificate>> {
    use rustls::pki_types::{pem::PemObject, CertificateDer};
    let roots: Vec<_> = CertificateDer::pem_slice_iter(pem)
        .filter_map(Result::ok)
        .filter(|der| rustls::RootCertStore::empty().add(der.clone()).is_ok())
        .filter_map(|der| reqwest::Certificate::from_der(&der).ok())
        .collect();
    (!roots.is_empty()).then_some(roots)
}

/// How much a request moves, which decides its timeout.
#[derive(Clone, Copy)]
enum Size {
    /// A JSON call: all of it within `TIMEOUT`.
    Small,
    /// A paste's text, an attachment chunk or a download: no limit on the
    /// whole, only `READ_TIMEOUT` on each wait. Giving up on one can lose a
    /// paste: opening it may have used its last view.
    Large,
}

/// What a request was for, to say what a 403 or 413 means.
#[derive(Clone, Copy)]
enum Refusing {
    Site,
    Paste,
    Attachment {
        /// Whether it's the last chunk.
        last: bool,
    },
    Open,
    Delete,
}

async fn json<T: serde::de::DeserializeOwned>(response: Response) -> Result<T, Error> {
    response.json().await.map_err(|e| {
        Error::Network(format!(
            "the site sent an unexpected answer: {}",
            describe(e)
        ))
    })
}

async fn refusal(response: Response, what: Refusing) -> Error {
    let status = response.status();
    let retry_header = response
        .headers()
        .get("Retry-After")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok());
    let body: Value = response.json().await.unwrap_or_default();
    let reason = body["reason"].as_str().map(str::to_string);
    match status {
        StatusCode::NOT_FOUND => Error::NotFound,
        StatusCode::FORBIDDEN => match what {
            Refusing::Open => Error::WrongKey(
                "the link or the password is wrong (the server checked the access proof)".into(),
            ),
            Refusing::Delete => Error::WrongKey("the delete link isn't valid".into()),
            Refusing::Attachment { .. } => {
                Error::Refused("the upload is no longer allowed (it's complete or expired)".into())
            }
            _ => Error::Refused("forbidden".into()),
        },
        StatusCode::TOO_MANY_REQUESTS => Error::RateLimited {
            limit: body["limit"].as_str().map(str::to_string),
            allowed: body["allowed"].as_u64(),
            retry_after: body["retry_after"].as_u64().or(retry_header).unwrap_or(60),
        },
        StatusCode::PAYLOAD_TOO_LARGE => Error::Refused(match what {
            Refusing::Attachment { .. } => "the attachment is larger than the site allows".into(),
            _ => "it's larger than the site allows".into(),
        }),
        StatusCode::INSUFFICIENT_STORAGE => Error::Refused(
            if body["reason"] == "attachments" {
                "the site's attachment storage is full (a paste without one may still work)"
            } else {
                "the site is out of storage space"
            }
            .into(),
        ),
        StatusCode::BAD_REQUEST => {
            Error::Refused(reason.unwrap_or_else(|| "the request was invalid".into()))
        }
        status if status.is_server_error() => {
            Error::Network(format!("the site had an error ({status}); try again later"))
        }
        status => Error::Other(format!("unexpected answer from the site: {status}")),
    }
}

/// What went wrong with a request: reqwest's error and what caused it (as in
/// "error sending request: invalid peer certificate: UnknownIssuer"), which
/// its message leaves out. Without the URL: ours already name the site.
pub(crate) fn describe(e: reqwest::Error) -> String {
    let e = e.without_url();
    let mut message = e.to_string();
    let mut cause = std::error::Error::source(&e);
    while let Some(error) = cause {
        let text = error.to_string();
        // Some causes repeat the error they caused.
        if !message.ends_with(&text) {
            message = format!("{message}: {text}");
        }
        cause = error.source();
    }
    message
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    /// A site that hangs up on connections that have been idle for `idle`.
    /// Returns a client for it, and how many connections it has had.
    fn site(idle: Duration) -> (Api, Arc<AtomicUsize>) {
        // Answers both /api/limits and /api/submit_paste.
        let body = serde_json::json!({
            "format_version": FORMAT_VERSION,
            "max_paste_bytes": 1024,
            "max_paste_label": "1 KB",
            "id": "abcd1234",
        })
        .to_string();
        let (listener, api) = listen();
        let connections = Arc::new(AtomicUsize::new(0));
        let count = connections.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                count.fetch_add(1, Ordering::SeqCst);
                let (stream, body) = (stream.unwrap(), body.clone());
                stream.set_read_timeout(Some(idle)).unwrap();
                std::thread::spawn(move || while answer(&stream, &body).is_some() {});
            }
        });
        (api, connections)
    }

    /// A port for a site, and a client for it.
    fn listen() -> (TcpListener, Api) {
        // As main() does: reqwest is built without a TLS provider of its own.
        crate::install_tls_provider();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        (listener, Api::new(url.parse().unwrap()).unwrap())
    }

    /// Reads one request and answers it. `None` once there isn't another.
    fn answer(stream: &TcpStream, body: &str) -> Option<()> {
        read_request(stream)?;
        respond(stream, "200 OK", body)
    }

    fn read_request(stream: impl Read) -> Option<()> {
        let mut reader = BufReader::new(stream);
        let mut length = 0;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).ok()? == 0 {
                return None;
            }
            let line = line.trim_end().to_ascii_lowercase();
            if line.is_empty() {
                break;
            }
            if let Some(value) = line.strip_prefix("content-length:") {
                length = value.trim().parse().ok()?;
            }
        }
        reader.read_exact(&mut vec![0; length]).ok()
    }

    fn respond(mut stream: impl Write, status: &str, body: &str) -> Option<()> {
        write!(
            stream,
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .ok()
    }

    /// Blocks the thread, as stretching a password does (for over a minute on
    /// a very slow computer), so the client can't notice a connection closing
    /// in the meantime.
    fn stretch_password() {
        std::thread::sleep(Duration::from_millis(3200));
    }

    #[tokio::test]
    async fn idle_connections_arent_reused() {
        let (api, connections) = site(Duration::from_secs(60));
        api.limits().await.unwrap();
        api.limits().await.unwrap();
        assert_eq!(connections.load(Ordering::SeqCst), 1, "reused while fresh");

        stretch_password();
        api.limits().await.unwrap();
        assert_eq!(connections.load(Ordering::SeqCst), 2, "a new one after 3 s");
    }

    /// A network error says what caused it, which reqwest's own message
    /// ("error decoding response body") doesn't, and leaves out the URL.
    #[tokio::test]
    async fn network_errors_give_their_cause() {
        let (listener, api) = listen();
        let address = listener.local_addr().unwrap().to_string();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            read_request(&stream);
            // Less than the length it gives, then it hangs up.
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                  Content-Length: 100\r\n\r\n{\"format_version\":",
            );
        });
        let result = api.limits().await;
        let Err(Error::Network(message)) = result else {
            panic!("{result:?}");
        };
        assert!(
            message.contains("end of file before message length reached"),
            "{message}"
        );
        assert!(!message.contains(&address), "{message}");
    }

    #[tokio::test]
    async fn creates_after_the_site_hung_up() {
        let (api, _) = site(Duration::from_secs(1));
        api.limits().await.unwrap();
        stretch_password();
        let paste = NewPaste {
            content: String::new(),
            iv: Vec::new(),
            expires_in: 600,
            max_views: None,
            delete_after_open: None,
            key_fragment: String::new(),
            has_password: false,
            version: FORMAT_VERSION,
            title: String::new(),
            syntax: "auto".into(),
            file_name: None,
            file_size: None,
            access_hash: String::new(),
        };
        // Creating isn't retried, so it fails if it's sent on the connection
        // the site closed.
        api.create(&paste).await.unwrap();
    }

    /// Uploads a chunk to a site that loses its first `lost` answers and then
    /// says 403, as it does once an upload is complete.
    async fn upload_refused_after(lost: usize, last: bool) -> Result<(), Error> {
        let (listener, api) = listen();
        std::thread::spawn(move || {
            for (n, stream) in listener.incoming().enumerate() {
                let stream = stream.unwrap();
                read_request(&stream).unwrap();
                if n >= lost {
                    respond(&stream, "403 Forbidden", "{}").unwrap();
                }
            }
        });
        api.upload_chunk("abcd1234", "token", 0, last, vec![0; 100])
            .await
    }

    #[tokio::test]
    async fn a_lost_answer_to_the_last_chunk_isnt_a_failure() {
        upload_refused_after(1, true).await.unwrap();
        // Refused straight away, or not the last: those are.
        for (lost, last) in [(0, true), (1, false)] {
            let result = upload_refused_after(lost, last).await;
            assert!(matches!(result, Err(Error::Refused(_))), "{lost} {last}");
        }
    }

    /// Reading the system's bundle (`roots_from_pem`), with the certificates
    /// tests/tls/make.sh makes.
    #[cfg(all(unix, not(target_os = "android"), not(target_vendor = "apple")))]
    mod bundle {
        use super::*;
        use rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};

        const CA: &[u8] = include_bytes!("../tests/tls/ca.pem");
        const OTHER_CA: &[u8] = include_bytes!("../tests/tls/other-ca.pem");
        const SERVER_CERT: &[u8] = include_bytes!("../tests/tls/server.pem");
        const SERVER_KEY: &[u8] = include_bytes!("../tests/tls/server.key");
        /// Decodes to three bytes, which aren't a certificate.
        const NOT_A_CERT: &[u8] = b"-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n";

        /// An HTTPS site on 127.0.0.1 with SERVER_CERT, answering /api/limits.
        /// Returns a client for it that trusts the certificates in `bundle`.
        fn tls_site(bundle: &[u8]) -> Api {
            let (listener, _) = listen();
            let certs = CertificateDer::pem_slice_iter(SERVER_CERT)
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            let key = PrivateKeyDer::from_pem_slice(SERVER_KEY).unwrap();
            let config = Arc::new(
                // The provider listen() installs.
                rustls::ServerConfig::builder_with_provider(
                    rustls::crypto::CryptoProvider::get_default()
                        .unwrap()
                        .clone(),
                )
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(certs, key)
                .unwrap(),
            );
            let body = serde_json::json!({
                "format_version": FORMAT_VERSION,
                "max_paste_bytes": 1024,
                "max_paste_label": "1 KB",
            })
            .to_string();
            let url = format!("https://{}/", listener.local_addr().unwrap());
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let connection = rustls::ServerConnection::new(config.clone()).unwrap();
                    let mut tls = rustls::StreamOwned::new(connection, stream.unwrap());
                    // A client that doesn't trust the site hangs up in the
                    // handshake, so there's no request.
                    if read_request(&mut tls).is_some() {
                        respond(&mut tls, "200 OK", &body);
                    }
                }
            });
            Api::with_roots(url.parse().unwrap(), roots_from_pem(bundle)).unwrap()
        }

        #[tokio::test]
        async fn trusts_the_bundles_certificates() {
            let bundle = [OTHER_CA, CA].concat();
            tls_site(&bundle).limits().await.unwrap();
        }

        #[tokio::test]
        async fn trusts_no_others() {
            // Opening isn't retried, so this fails at once.
            let result = tls_site(OTHER_CA).open("abcd1234", None).await;
            let Err(Error::Network(message)) = result else {
                panic!("{:?}", result.err());
            };
            // The site once, in our own message.
            assert!(
                message.contains("invalid peer certificate: UnknownIssuer"),
                "{message}"
            );
            assert_eq!(message.matches("127.0.0.1").count(), 1, "{message}");
        }

        #[test]
        fn skips_what_it_cant_use() {
            let bundle = [NOT_A_CERT, CA, b"not PEM at all\n"].concat();
            assert_eq!(roots_from_pem(&bundle).map(|roots| roots.len()), Some(1));
            assert!(roots_from_pem(NOT_A_CERT).is_none());
            assert!(roots_from_pem(b"").is_none());
        }
    }
}
