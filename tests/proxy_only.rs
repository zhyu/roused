mod support;

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::time::{Duration, Instant};

use support::{
    ProxyProcess, connect, read_request, read_response_head, send_request, unused_loopback_address,
    write_response,
};

fn spawn_proxy(upstream: SocketAddr) -> ProxyProcess {
    ProxyProcess::spawn_with_stderr_capture(|listen| {
        format!(
            "listen = \"{listen}\"\n\n[[services]]\nhost = \"plain.apps.test\"\nupstream = \"{upstream}\"\nmanaged = false\n"
        )
    })
}

#[test]
fn proxy_only_service_is_forwarded_without_any_lifecycle_action() {
    let upstream = unused_loopback_address();
    let mut proxy = spawn_proxy(upstream);

    let unavailable = send_request(
        proxy.address(),
        b"GET / HTTP/1.1\r\nHost: plain.apps.test\r\nAccept: text/html\r\n\r\n",
    )
    .expect("request a stopped proxy-only service");
    assert_eq!(unavailable.status, 502);
    assert_eq!(
        unavailable.header("content-type"),
        Some("text/plain; charset=utf-8")
    );
    assert_eq!(unavailable.header("cache-control"), Some("no-store"));
    assert!(!unavailable.has_header("retry-after"));
    assert_eq!(unavailable.body, b"upstream unavailable\n");

    let mut head_client = connect(proxy.address()).expect("connect HEAD client");
    head_client
        .write_all(b"HEAD / HTTP/1.1\r\nHost: plain.apps.test\r\n\r\n")
        .expect("write HEAD request");
    let head = read_response_head(&mut head_client).expect("read HEAD response");
    assert_eq!(head.status, 502);
    assert!(head.buffered_body.is_empty());
    let mut rest = Vec::new();
    head_client
        .read_to_end(&mut rest)
        .expect("read after HEAD response");
    assert!(rest.is_empty(), "HEAD response carried a body");

    // The service becomes reachable on its own; Roused needs no restart.
    let listener = TcpListener::bind(upstream).expect("start proxy-only upstream");
    let server = std::thread::spawn(move || {
        loop {
            let (mut stream, _) = listener.accept().expect("accept upstream connection");
            // Readiness probes connect and close without sending a request.
            let Ok(request) = read_request(&mut stream) else {
                continue;
            };
            write_response(&mut stream, "200 OK", [], request.target.as_bytes())
                .expect("write upstream response");
            return listener;
        }
    });
    let forwarded = send_request(
        proxy.address(),
        b"GET /path?q=1 HTTP/1.1\r\nHost: plain.apps.test\r\n\r\n",
    )
    .expect("request a running proxy-only service");
    assert_eq!(forwarded.status, 200);
    assert_eq!(forwarded.body, b"/path?q=1");
    let _listener = server.join().expect("join upstream");

    let started = Instant::now();
    proxy.send_signal(libc::SIGTERM);
    assert!(proxy.wait_for_exit(Duration::from_secs(8)).success());
    assert!(started.elapsed() < Duration::from_secs(4));

    let log = proxy.stderr_contents();
    assert!(log.contains("gateway shutdown cleanup completed"), "{log}");
    assert!(!log.contains("launchctl"), "{log}");
    assert!(!log.contains("configured service "), "{log}");
}
