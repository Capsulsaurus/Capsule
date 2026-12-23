use std::sync::atomic::{AtomicU32, Ordering};

use base64::Engine as _;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

use super::*;

/// The PEM file an operator would hand out for `der`.
fn pem(der: &[u8]) -> Vec<u8> {
    let body = base64::engine::general_purpose::STANDARD.encode(der);
    format!("-----BEGIN CERTIFICATE-----\n{body}\n-----END CERTIFICATE-----\n").into_bytes()
}

/// Read one request's head and answer it with `response`.
async fn answer(mut stream: impl AsyncRead + AsyncWrite + Unpin, response: &str) {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        match stream.read_u8().await {
            Ok(byte) => head.push(byte),
            Err(_) => return,
        }
    }
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

/// A server on `https://localhost:{port}` behind a private CA, which it returns as PEM. It
/// answers `200` to everything and reports the key-exchange group of each completed handshake.
async fn private_front() -> (String, Vec<u8>, mpsc::UnboundedReceiver<rustls::NamedGroup>) {
    let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        // The library's own defaults, as a proxy in front of a Capsule server runs them.
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(
        vec![certified.cert.der().clone()],
        rustls::pki_types::PrivateKeyDer::Pkcs8(certified.signing_key.serialize_der().into()),
    )
    .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!(
        "https://localhost:{}",
        listener.local_addr().unwrap().port()
    );
    let (groups, seen) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let Ok(tls) = acceptor.accept(stream).await else {
                continue;
            };
            let group = tls.get_ref().1.negotiated_key_exchange_group().unwrap();
            let _ = groups.send(group.name());
            answer(tls, "HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n").await;
        }
    });
    (origin, pem(certified.cert.der()), seen)
}

/// **Client TLS is post-quantum.** A client the SDK builds and a server on the library's
/// defaults agree on the hybrid group, so a dependency change cannot drop it in silence.
#[tokio::test]
async fn a_client_and_a_server_agree_on_the_hybrid_group() {
    let (origin, ca, mut groups) = private_front().await;
    assert_eq!(trust_ca(&origin, &ca), Ok(1));

    let response = http_client_for(&origin)
        .unwrap()
        .get(&origin)
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), 200);
    assert_eq!(
        groups.recv().await,
        Some(rustls::NamedGroup::X25519MLKEM768)
    );
}

/// **A private CA vouches for the server it was added for and no other.** The very certificate
/// a user trusts for one server does not open another one that presents it.
#[tokio::test]
async fn a_private_ca_vouches_for_its_own_server_alone() {
    let (named, ca, _groups) = private_front().await;
    let (other, _, _other_groups) = private_front().await;
    trust_ca(&named, &ca).unwrap();

    for client in [http_client_for(&named), shared_client(&named)] {
        assert!(client.unwrap().get(&named).send().await.is_ok());
    }
    for client in [http_client_for(&other), shared_client(&other)] {
        assert!(client.unwrap().get(&other).send().await.is_err());
    }
    assert!(
        anchors_for("https://localhost").is_empty(),
        "the port is part of the origin"
    );
    assert_eq!(anchors_for(&format!("{named}/v1/auth")).len(), 1);
}

#[test]
fn an_unusable_ca_file_is_refused_and_trusts_nothing() {
    let server = "https://unusable.test";
    assert_eq!(trust_ca(server, b"no pem here"), Err(TrustError::Empty));
    assert!(matches!(
        trust_ca(server, &pem(b"not a certificate")),
        Err(TrustError::Malformed(_))
    ));
    let ca = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    for address in ["http://unusable.test", "unusable.test"] {
        assert_eq!(
            trust_ca(address, &pem(ca.cert.der())),
            Err(TrustError::NotAServer(address.to_owned()))
        );
    }
    assert!(anchors_for(server).is_empty());
}

/// A plain server answering every request with `response`, and how many it answered.
async fn plain_front(
    response: impl Fn(u32) -> String + Send + 'static,
) -> (String, Arc<AtomicU32>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let served = Arc::new(AtomicU32::new(0));
    let count = Arc::clone(&served);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let earlier = count.fetch_add(1, Ordering::SeqCst);
            answer(stream, &response(earlier)).await;
        }
    });
    (origin, served)
}

fn found(location: &str) -> String {
    format!("HTTP/1.1 302 Found\r\nlocation: {location}\r\ncontent-length: 0\r\n\r\n")
}

const OK: &str = "HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n";

/// **No request leaves the origin it was sent to.** A redirect elsewhere comes back as the
/// `3xx` it is and the other server is never asked; one within the origin is followed.
#[tokio::test]
async fn a_redirect_is_followed_only_within_its_origin() {
    let (elsewhere, asked) = plain_front(|_| OK.to_owned()).await;
    let (away, _) = plain_front(move |_| found(&format!("{elsewhere}/v1/version"))).await;
    let client = http_client_for(&away).unwrap();
    let response = client.get(&away).send().await.unwrap();
    assert_eq!(response.status(), 302);
    assert_eq!(asked.load(Ordering::SeqCst), 0);

    let (home, served) = plain_front(|earlier| match earlier {
        0 => found("/moved"),
        _ => OK.to_owned(),
    })
    .await;
    assert_eq!(client.get(&home).send().await.unwrap().status(), 200);
    assert_eq!(served.load(Ordering::SeqCst), 2);
}
