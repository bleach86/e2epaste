//! SSL_CERT_FILE and SSL_CERT_DIR still decide which certificates e2ep
//! trusts (src/api.rs, system_roots): e2ep is run against an HTTPS site on
//! 127.0.0.1 whose certificate tests/tls/ca.pem signed.

#![cfg(all(unix, not(target_os = "android"), not(target_vendor = "apple")))]

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};

const TLS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/tls");

/// An HTTPS site on 127.0.0.1 answering /api/limits, for as long as the
/// test runs. Returns its address.
fn site() -> String {
    e2ep::install_tls_provider();
    let certs = CertificateDer::pem_file_iter(Path::new(TLS).join("server.pem"))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let key = PrivateKeyDer::from_pem_file(Path::new(TLS).join("server.key")).unwrap();
    let config = Arc::new(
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
    let body = format!(
        r#"{{"format_version":{},"max_paste_bytes":1024,"max_paste_label":"1 KB"}}"#,
        e2epaste_format::FORMAT_VERSION
    );
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("https://{}/", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let connection = rustls::ServerConnection::new(config.clone()).unwrap();
            let mut tls = rustls::StreamOwned::new(connection, stream.unwrap());
            // A client that doesn't trust the site hangs up in the handshake.
            let mut reader = BufReader::new(&mut tls);
            let mut line = String::new();
            while reader.read_line(&mut line).is_ok_and(|n| n > 0) && line != "\r\n" {
                line.clear();
            }
            if line == "\r\n" {
                let _ = write!(
                    tls,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
            }
        }
    });
    url
}

/// e2ep limits against `site` with only `var` (SSL_CERT_FILE or
/// SSL_CERT_DIR) set to `path`: whether it trusted the site. It succeeds,
/// or fails on the site's certificate; anything else fails the test.
fn trusts(site: &str, var: &str, path: &Path) -> bool {
    let output = Command::new(env!("CARGO_BIN_EXE_e2ep"))
        .args(["limits", "--json", "--server", site])
        .env_remove("SSL_CERT_FILE")
        .env_remove("SSL_CERT_DIR")
        .env_remove("E2EPASTE_SERVER")
        .env(var, path)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    match output.status.code() {
        Some(0) => true,
        // 8: a network error, which must be the certificate.
        Some(8) if stderr.contains("invalid peer certificate: UnknownIssuer") => false,
        code => panic!("{var}={}: exit {code:?}: {stderr}", path.display()),
    }
}

/// A new directory holding only `file` from tests/tls.
fn dir_with(file: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("e2ep-cert-env-{}-{file}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::copy(Path::new(TLS).join(file), dir.join(file)).unwrap();
    dir
}

#[test]
fn ssl_cert_file_decides() {
    let site = site();
    assert!(trusts(
        &site,
        "SSL_CERT_FILE",
        &Path::new(TLS).join("ca.pem")
    ));
    assert!(!trusts(
        &site,
        "SSL_CERT_FILE",
        &Path::new(TLS).join("other-ca.pem")
    ));
}

#[test]
fn ssl_cert_dir_decides() {
    let site = site();
    let (good, other) = (dir_with("ca.pem"), dir_with("other-ca.pem"));
    let results = (
        trusts(&site, "SSL_CERT_DIR", &good),
        trusts(&site, "SSL_CERT_DIR", &other),
    );
    for dir in [good, other] {
        std::fs::remove_dir_all(dir).unwrap();
    }
    assert_eq!(results, (true, false));
}
