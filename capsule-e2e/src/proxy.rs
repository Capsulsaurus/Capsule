//! A loopback stand-in for the network between a client and its server, which can lose one kind of
//! request.

use std::io::{Read as _, Write as _};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

/// What becomes of the requests a fault is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Loss {
    /// The server never sees them, and the client is told `404`.
    Refused,
    /// The server acts on them, and the client is told `404`.
    AnswerLost,
    /// The server never sees them, and the client is given this JSON.
    Forged(&'static str),
}

/// The requests a fault is for: a method, and what the path starts and ends with.
#[derive(Debug, Clone, Copy)]
pub struct Fault {
    /// The method.
    pub method: &'static str,
    /// What the path starts with.
    pub starts: &'static str,
    /// What the path ends with.
    pub ends: &'static str,
    /// What becomes of them.
    pub loss: Loss,
}

/// The proxy, with the fault it plays now.
#[derive(Debug, Clone)]
pub struct Proxy {
    address: SocketAddr,
    fault: Arc<Mutex<Option<Fault>>>,
    struck: Arc<Mutex<usize>>,
}

impl Proxy {
    /// Stand before the server at `upstream`, for as long as the test runs.
    pub fn before(upstream: &str) -> Self {
        let upstream: SocketAddr = upstream
            .trim_start_matches("http://")
            .trim_end_matches('/')
            .parse()
            .expect("the server listens on an address");
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let proxy = Self {
            address: listener.local_addr().expect("an address"),
            fault: Arc::default(),
            struck: Arc::default(),
        };
        let shared = proxy.clone();
        std::thread::spawn(move || {
            for client in listener.incoming().flatten() {
                let shared = shared.clone();
                // A client that goes away ends its own exchange only.
                std::thread::spawn(move || shared.exchange(client, upstream));
            }
        });
        proxy
    }

    /// The proxy's own origin, for the client.
    pub fn url(&self) -> String {
        format!("http://{}", self.address)
    }

    /// Play `fault` for the requests from here on.
    pub fn play(&self, fault: Option<Fault>) {
        *self.fault.lock().expect("the fault") = fault;
        *self.struck.lock().expect("the count") = 0;
    }

    /// How many requests the fault met since it was set.
    pub fn struck(&self) -> usize {
        *self.struck.lock().expect("the count")
    }

    /// Carry one request and its answer.
    fn exchange(&self, mut client: TcpStream, upstream: SocketAddr) -> std::io::Result<()> {
        let mut head = Vec::new();
        let mut byte = [0];
        while !head.ends_with(b"\r\n\r\n") {
            if client.read(&mut byte)? == 0 {
                return Ok(());
            }
            head.push(byte[0]);
        }
        let head = String::from_utf8_lossy(&head).into_owned();
        let mut lines = head.trim_end().lines();
        let request = lines.next().unwrap_or_default().to_owned();
        let mut forwarded = format!("{request}\r\n");
        let mut length = 0;
        for line in lines {
            let (name, value) = line.split_once(':').unwrap_or((line, ""));
            if name.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().unwrap_or(0);
            }
            if !name.eq_ignore_ascii_case("connection") {
                forwarded.push_str(line);
                forwarded.push_str("\r\n");
            }
        }
        forwarded.push_str("connection: close\r\n\r\n");
        let mut body = vec![0; length];
        client.read_exact(&mut body)?;

        let loss = self.meets(&request);
        let mut answer = Vec::new();
        if matches!(loss, None | Some(Loss::AnswerLost)) {
            let mut server = TcpStream::connect(upstream)?;
            server.write_all(forwarded.as_bytes())?;
            server.write_all(&body)?;
            server.read_to_end(&mut answer)?;
        }
        match loss {
            None => {}
            Some(Loss::Refused | Loss::AnswerLost) => {
                answer =
                    b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                        .to_vec();
            }
            Some(Loss::Forged(body)) => {
                answer = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
                     connection: close\r\n\r\n{body}",
                    body.len()
                )
                .into_bytes();
            }
        }
        client.write_all(&answer)?;
        client.shutdown(Shutdown::Write)
    }

    fn meets(&self, request: &str) -> Option<Loss> {
        let mut words = request.split(' ');
        let (method, target) = (words.next()?, words.next()?);
        let path = target.split('?').next()?;
        let fault = (*self.fault.lock().expect("the fault"))?;
        let met =
            method == fault.method && path.starts_with(fault.starts) && path.ends_with(fault.ends);
        met.then(|| {
            *self.struck.lock().expect("the count") += 1;
            fault.loss
        })
    }
}
