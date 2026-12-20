use aq_observation_admission::{self as a, Operation, Request};
use aq_observation_store::{
    AuthenticatedOwnerPeer, CursorGap, HttpOwnerConfig, HttpOwnerPeer, node::NodePeer,
};
use std::{
    io::{Read, Write},
    net::TcpListener,
    os::unix::fs::PermissionsExt,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use uuid::Uuid;
fn config(root: &std::path::Path, origin: String) -> HttpOwnerConfig {
    std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o700)).unwrap();
    let token = root.join("node.token");
    std::fs::write(&token, "aqn_synthetic_owner_token_0123456789").unwrap();
    std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
    HttpOwnerConfig {
        version: 1,
        origin,
        node_id: Uuid::from_u128(5),
        boot_id: Uuid::from_u128(6),
        credential_file: token,
        allow_loopback_http: true,
    }
}
fn request() -> Request {
    Request {
        version: 1,
        operation_id: Uuid::from_u128(401),
        node_id: Uuid::from_u128(5),
        operation: Operation::Prepare {
            boot_id: Uuid::from_u128(6),
            store_id: Uuid::from_u128(402),
        },
    }
}
fn reply() -> Vec<u8> {
    let r = request();
    serde_json::to_vec(
        &a::apply(
            None,
            None,
            &r,
            &a::Access {
                node_id: r.node_id,
                boot_id: Uuid::from_u128(6),
                accepted_through: 0,
                max_pending_distance: a::MAX_PENDING_DISTANCE,
                new_boot_previously_owned: false,
            },
            Some(Uuid::from_u128(400)),
        )
        .unwrap()
        .reply,
    )
    .unwrap()
}
/// Serves every connection made before `join`. The client call has returned by
/// then, so a retry it made is already queued and counted.
struct Served {
    done: Arc<AtomicBool>,
    thread: std::thread::JoinHandle<Vec<u8>>,
}
impl Served {
    fn join(self) -> std::thread::Result<Vec<u8>> {
        self.done.store(true, Ordering::SeqCst);
        self.thread.join()
    }
}
fn serve(response: Vec<u8>) -> (String, Arc<AtomicUsize>, Served) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    l.set_nonblocking(true).unwrap();
    let origin = format!("http://{}", l.local_addr().unwrap());
    let count = Arc::new(AtomicUsize::new(0));
    let c = count.clone();
    let done = Arc::new(AtomicBool::new(false));
    let finished = done.clone();
    let thread = std::thread::spawn(move || {
        let mut captured = vec![];
        loop {
            match l.accept() {
                Ok((mut s, _)) => {
                    c.fetch_add(1, Ordering::SeqCst);
                    captured = read_request(&mut s);
                    s.write_all(&response).ok();
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if finished.load(Ordering::SeqCst) {
                        return captured;
                    }
                    std::thread::yield_now();
                }
                Err(e) => panic!("{e}"),
            }
        }
    });
    (origin, count, Served { done, thread })
}
fn response(code: &str, headers: &str, body: &[u8]) -> Vec<u8> {
    let mut b = format!(
        "HTTP/1.1 {code}\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n",
        body.len()
    )
    .into_bytes();
    b.extend_from_slice(body);
    b
}
#[test]
fn exact_http_route_auth_and_bounded_valid_reply() {
    let t = tempfile::tempdir().unwrap();
    let (origin, count, h) = serve(response(
        "200 OK",
        "Content-Type: application/json\r\nCache-Control: no-store\r\n",
        &reply(),
    ));
    let cfg = config(t.path(), origin);
    let mut peer = HttpOwnerPeer::from_config(&cfg).unwrap();
    let r = peer.mutate(&request()).unwrap();
    assert!(r.may_create(&request()).unwrap());
    let raw = h.join().unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 1);
    let raw = String::from_utf8(raw).unwrap();
    assert!(raw.starts_with("POST /v1/worker/observations/transport HTTP/1.1\r\n"));
    assert!(
        raw.to_ascii_lowercase()
            .contains("authorization: bearer aqn_synthetic_owner_token_0123456789")
    );
    assert!(raw.to_ascii_lowercase().contains("cache-control: no-store"));
}
#[test]
fn cursor_gap_uses_authenticated_report_route_and_requires_204() {
    let gap = CursorGap {
        node_id: Uuid::from_u128(5),
        owner_id: Uuid::from_u128(400),
        store_id: Uuid::from_u128(402),
        admitted_boot_id: Uuid::from_u128(6),
        server_owner_revision: 2,
        worker_owner_revision: 2,
        server_through: 1,
        worker_acknowledged_through: 3,
        retained: None,
    };
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let bearer = format!("fixture-{}", Uuid::new_v4());
    let expected_auth = format!("authorization: Bearer {bearer}");
    let server = std::thread::spawn(move || {
        for code in ["204 No Content", "409 Conflict"] {
            let (mut stream, _) = listener.accept().unwrap();
            let request = String::from_utf8(read_request(&mut stream)).unwrap();
            let (headers, body) = request.split_once("\r\n\r\n").unwrap();
            assert!(
                headers
                    .starts_with("POST /v1/worker/observations/transport/cursor-gap HTTP/1.1\r\n")
            );
            assert!(headers.lines().any(|line| line == expected_auth));
            assert!(
                headers
                    .lines()
                    .any(|line| line == "content-type: application/json")
            );
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(body).unwrap(),
                serde_json::json!({
                    "node_id": Uuid::from_u128(5),
                    "owner_id": Uuid::from_u128(400),
                    "store_id": Uuid::from_u128(402),
                    "admitted_boot_id": Uuid::from_u128(6),
                    "server_owner_revision": 2,
                    "worker_owner_revision": 2,
                    "server_through": 1,
                    "worker_acknowledged_through": 3,
                    "retained": null
                })
            );
            stream.write_all(&response(code, "", &[])).unwrap();
        }
    });
    let mut peer =
        HttpOwnerPeer::for_node(&origin, gap.node_id, &bearer, &[], Duration::from_secs(1))
            .unwrap();
    NodePeer::report_cursor_gap(&mut peer, &gap).unwrap();
    assert_eq!(
        NodePeer::report_cursor_gap(&mut peer, &gap)
            .unwrap_err()
            .to_string(),
        "cursor gap report HTTP status 409"
    );
    server.join().unwrap();
}
#[test]
fn dropped_reply_never_retries_and_errors_do_not_expose_credentials() {
    let t = tempfile::tempdir().unwrap();
    let (origin, count, h) = serve(vec![]);
    let mut peer = HttpOwnerPeer::from_config(&config(t.path(), origin)).unwrap();
    let e = peer.mutate(&request()).unwrap_err().to_string();
    assert!(!e.contains("aqn_") && !e.contains("0123456789"));
    h.join().unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 1);
}
#[test]
fn redirect_missing_cache_malformed_oversized_and_encoded_replies_refused() {
    for raw in [
        response("302 Found", "Location: http://127.0.0.1:1/secret\r\n", &[]),
        response("200 OK", "Content-Type: application/json\r\n", &reply()),
        response(
            "200 OK",
            "Content-Type: application/json\r\nCache-Control: no-store\r\n",
            b"{broken",
        ),
        response(
            "200 OK",
            "Content-Type: application/json\r\nCache-Control: no-store\r\n",
            &vec![b' '; 16385],
        ),
        response(
            "200 OK",
            "Content-Type: application/json\r\nCache-Control: no-store\r\nContent-Encoding: gzip\r\n",
            &reply(),
        ),
    ] {
        let t = tempfile::tempdir().unwrap();
        let (origin, count, h) = serve(raw);
        let mut p = HttpOwnerPeer::from_config(&config(t.path(), origin)).unwrap();
        assert!(p.mutate(&request()).is_err());
        h.join().unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }
}
#[test]
fn unsafe_origin_private_input_and_cross_node_requests_refused_without_network() {
    let t = tempfile::tempdir().unwrap();
    let mut cfg = config(t.path(), "http://127.0.0.1:1".into());
    for origin in [
        "http://example.com",
        "http://localhost:1",
        "https://user:secret@example.com",
        "https://example.com/a",
        "https://example.com?secret=x",
        "https://example.com/#x",
        "http://127.0.0.1:0",
        "http://127.0.0.1:1/a/..",
    ] {
        cfg.origin = origin.into();
        assert!(HttpOwnerPeer::from_config(&cfg).is_err());
    }
    cfg.origin = "http://127.0.0.1:1".into();
    cfg.allow_loopback_http = false;
    assert!(HttpOwnerPeer::from_config(&cfg).is_err());
    cfg.allow_loopback_http = true;
    let mut p = HttpOwnerPeer::from_config(&cfg).unwrap();
    let mut r = request();
    r.node_id = Uuid::from_u128(999);
    assert!(
        p.mutate(&r)
            .unwrap_err()
            .to_string()
            .contains("node mismatch")
    );
    assert!(p.status(r.node_id).is_err());
    std::fs::set_permissions(&cfg.credential_file, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(HttpOwnerPeer::from_config(&cfg).is_err());
    std::fs::set_permissions(&cfg.credential_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    let token = cfg.credential_file.clone();
    cfg.credential_file = t.path().join("linked");
    std::os::unix::fs::symlink(token, &cfg.credential_file).unwrap();
    assert!(HttpOwnerPeer::from_config(&cfg).is_err());
}
fn read_request(s: &mut std::net::TcpStream) -> Vec<u8> {
    s.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
    let mut b = [0; 2048];
    let mut bytes = vec![];
    loop {
        let n = s.read(&mut b).unwrap();
        if n == 0 {
            break;
        }
        bytes.extend_from_slice(&b[..n]);
        if complete_request(&bytes) {
            break;
        }
    }
    bytes
}

fn complete_request(bytes: &[u8]) -> bool {
    let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") else {
        return false;
    };
    let header = String::from_utf8_lossy(&bytes[..end]);
    let len = header
        .lines()
        .find_map(|s| {
            s.split_once(':')
                .filter(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                .map(|(_, v)| v.trim().parse::<usize>().unwrap())
        })
        .unwrap_or(0);
    bytes.len() >= end + 4 + len
}
