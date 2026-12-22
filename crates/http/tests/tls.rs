//! TLS: проверяется, что клиент доверяет сертификату только по правилам rustls —
//! через `SSL_CERT_FILE` или встроенные корни, — и отвергает неизвестный CA,
//! чужое имя в SAN и истёкший сертификат.
//!
//! `tls_config()` кеширует корни в `OnceLock`, поэтому сценарии с разными
//! `SSL_CERT_FILE` нельзя проверять в одном процессе. Родительский тест поднимает
//! rustls-сервер, а проверку делает дочерний процесс этого же тестового бинарника
//! (`tls_child` с `--exact --ignored`). Каждый дочерний процесс читает свой
//! `SSL_CERT_FILE` один раз.
#![allow(clippy::unwrap_used)]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use raycat_http::{Client, Request, Url};
use rcgen::{
    BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair, KeyUsagePurpose,
    date_time_ymd,
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

const SCENARIO: &str = "RAYCAT_TLS_SCENARIO";
const PORT: &str = "RAYCAT_TLS_PORT";
const OK: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";

struct Ca {
    params: CertificateParams,
    key: KeyPair,
    pem: String,
}

impl Ca {
    fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);
        let number = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        params
            .distinguished_name
            .push(DnType::CommonName, format!("raycat test CA {number}"));
        let key = KeyPair::generate().unwrap();
        let pem = params.self_signed(&key).unwrap().pem();
        Self { params, key, pem }
    }

    /// Сертификат сервера, подписанный этим CA. `expired` ставит срок в прошлом.
    fn server(
        &self,
        names: &[&str],
        expired: bool,
    ) -> (Vec<CertificateDer<'static>>, PrivateKeyDer<'static>) {
        let mut params = CertificateParams::new(
            names
                .iter()
                .map(|name| (*name).to_owned())
                .collect::<Vec<_>>(),
        )
        .unwrap();
        params
            .distinguished_name
            .push(DnType::CommonName, "raycat test server");
        if expired {
            params.not_before = date_time_ymd(2020, 1, 1);
            params.not_after = date_time_ymd(2021, 1, 1);
        }
        let key = KeyPair::generate().unwrap();
        let issuer = Issuer::from_params(&self.params, &self.key);
        let cert = params.signed_by(&key, &issuer).unwrap();
        (
            vec![cert.der().clone()],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
        )
    }
}

/// Принимает одно TLS-соединение, читает запрос и отвечает. При ошибке рукопожатия
/// (клиент отверг сертификат) просто завершается. ring выбран сознательно, как и в
/// клиенте: проект собирается без aws-lc и OpenSSL.
#[allow(deprecated)]
fn serve_tls(
    chain: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
) -> (u16, JoinHandle<()>) {
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(chain, key)
    .unwrap();
    let config = Arc::new(config);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = thread::spawn(move || {
        let Some(tcp) = accept_with_timeout(&listener) else {
            return;
        };
        let _ = tcp.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = tcp.set_write_timeout(Some(Duration::from_secs(5)));
        let conn = rustls::ServerConnection::new(config).unwrap();
        let mut stream = rustls::StreamOwned::new(conn, tcp);
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            match stream.read(&mut byte) {
                Ok(1) => head.push(byte[0]),
                _ => return,
            }
        }
        let _ = stream.write_all(OK);
        let _ = stream.flush();
    });
    (port, handle)
}

/// Принимает одно TCP-соединение и сразу его закрывает: нужно сценарию, где клиент
/// падает на чтении `SSL_CERT_FILE` ещё до рукопожатия.
fn serve_tcp() -> (u16, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = thread::spawn(move || {
        let _ = accept_with_timeout(&listener);
    });
    (port, handle)
}

fn accept_with_timeout(listener: &TcpListener) -> Option<std::net::TcpStream> {
    listener.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        match listener.accept() {
            Ok((tcp, _)) => {
                tcp.set_nonblocking(false).unwrap();
                return Some(tcp);
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                if Instant::now() >= deadline {
                    return None;
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(_) => return None,
        }
    }
}

fn run_child(scenario: &str, port: u16, cert_file: Option<&Path>) -> Output {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", "--ignored", "tls_child"])
        .env(SCENARIO, scenario)
        .env(PORT, port.to_string())
        .env_remove("SSL_CERT_FILE")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(path) = cert_file {
        command.env("SSL_CERT_FILE", path);
    }
    command.output().unwrap()
}

fn assert_child_ok(output: &Output) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "дочерний процесс упал:\nstdout:\n{stdout}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        stdout.contains("1 passed"),
        "дочерний тест не запустился (неверный фильтр?):\n{stdout}"
    );
}

#[test]
fn trusted_ca_from_ssl_cert_file_is_accepted() {
    let dir = tempfile::tempdir().unwrap();
    let ca = Ca::new();
    let ca_file = dir.path().join("ca.pem");
    std::fs::write(&ca_file, &ca.pem).unwrap();
    let (chain, key) = ca.server(&["127.0.0.1"], false);
    let (port, server) = serve_tls(chain, key);

    assert_child_ok(&run_child("trusted", port, Some(&ca_file)));
    server.join().unwrap();
}

#[test]
fn unknown_ca_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let server_ca = Ca::new();
    let other_ca = Ca::new();
    let other_file = dir.path().join("other-ca.pem");
    std::fs::write(&other_file, &other_ca.pem).unwrap();
    let (chain, key) = server_ca.server(&["127.0.0.1"], false);
    let (port, server) = serve_tls(chain, key);

    assert_child_ok(&run_child("unknown-ca", port, Some(&other_file)));
    server.join().unwrap();
}

#[test]
fn a_certificate_for_another_name_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let ca = Ca::new();
    let ca_file = dir.path().join("ca.pem");
    std::fs::write(&ca_file, &ca.pem).unwrap();
    let (chain, key) = ca.server(&["127.0.0.2"], false);
    let (port, server) = serve_tls(chain, key);

    assert_child_ok(&run_child("wrong-name", port, Some(&ca_file)));
    server.join().unwrap();
}

#[test]
fn an_expired_certificate_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let ca = Ca::new();
    let ca_file = dir.path().join("ca.pem");
    std::fs::write(&ca_file, &ca.pem).unwrap();
    let (chain, key) = ca.server(&["127.0.0.1"], true);
    let (port, server) = serve_tls(chain, key);

    assert_child_ok(&run_child("expired", port, Some(&ca_file)));
    server.join().unwrap();
}

#[test]
fn an_unreadable_ssl_cert_file_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("absent.pem");
    let (port, server) = serve_tcp();

    assert_child_ok(&run_child("missing-file", port, Some(&missing)));
    server.join().unwrap();
}

#[test]
fn a_broken_ssl_cert_file_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let broken = dir.path().join("broken.pem");
    std::fs::write(
        &broken,
        "-----BEGIN CERTIFICATE-----\nnot base64 at all\n-----END CERTIFICATE-----\n",
    )
    .unwrap();
    let (port, server) = serve_tcp();

    assert_child_ok(&run_child("broken-file", port, Some(&broken)));
    server.join().unwrap();
}

/// Проверка клиента в отдельном процессе: `tls_config()` вызывается один раз, и
/// `SSL_CERT_FILE` успевает задать корни именно для этого сценария.
#[test]
#[ignore = "запускается родительскими тестами в отдельном процессе"]
fn tls_child() {
    let scenario = std::env::var(SCENARIO)
        .expect("tls_child запускается только родительскими тестами: нет RAYCAT_TLS_SCENARIO");
    let port: u16 = std::env::var(PORT)
        .expect("tls_child запускается только родительскими тестами: нет RAYCAT_TLS_PORT")
        .parse()
        .unwrap();
    let url = Url::parse(&format!("https://127.0.0.1:{port}/")).unwrap();
    let headers = vec![("Host".to_owned(), "127.0.0.1".to_owned())];
    let request = Request {
        method: "GET",
        target: "/",
        headers: &headers,
        body: &[],
    };
    let result = Client::default().send(&url, &request);
    match scenario.as_str() {
        "trusted" => {
            let response = result.unwrap();
            assert_eq!((response.status, response.body), (200, b"ok".to_vec()));
        }
        "unknown-ca" => assert_error(result, "UnknownIssuer"),
        "wrong-name" => assert_error(result, "not valid for name"),
        "expired" => assert_error(result, "certificate expired"),
        "missing-file" => {
            let text = error_text(result);
            assert!(text.contains("чтение SSL_CERT_FILE"), "{text}");
        }
        "broken-file" => {
            let text = error_text(result);
            assert!(text.contains("разбор SSL_CERT_FILE"), "{text}");
        }
        other => panic!("неизвестный сценарий {other}"),
    }
}

fn assert_error(result: anyhow::Result<raycat_http::Response>, needle: &str) {
    let text = error_text(result);
    assert!(
        text.contains(needle),
        "ожидали «{needle}» в ошибке, получили: {text}"
    );
}

fn error_text(result: anyhow::Result<raycat_http::Response>) -> String {
    format!("{:#}", result.unwrap_err())
}
