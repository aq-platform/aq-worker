use super::*;
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Write},
    os::unix::{fs::PermissionsExt, net::UnixListener},
    path::PathBuf,
    process::{Child, Command, Stdio},
};

struct Fixture {
    dir: tempfile::TempDir,
    child: Child,
}
impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        mode(dir.path(), 0o700);
        Self {
            dir,
            child: Command::new("/bin/sh")
                .args(["-c", "read line"])
                .stdin(Stdio::piped())
                .spawn()
                .unwrap(),
        }
    }
    fn socket(&self) -> PathBuf {
        self.dir.path().join("git.sock")
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        stop_service(&mut self.child);
    }
}
fn mode(path: &Path, bits: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(bits)).unwrap();
}
fn capabilities() -> Value {
    json!({"protocol_version":1,"artifact_format_version":1,
        "git":{"checkout_profile":"no_attributes_v1"},
        "limits":{"artifact":{"max_expanded_bytes":1024,"max_bundle_bytes":1024}},
        "operations":["repo.show","artifact.import","workspace.create","workspace.checkpoint",
            "workspace.retire","artifact.export","retention.release","repo.cache-evict"]})
}

#[test]
fn initialization_waits_for_trusted_socket_before_capabilities() {
    let mut fixture = Fixture::new();
    let socket = fixture.socket();
    let mut listener = None;
    let mut server = None;
    let mut retries = 0;
    let client = wait_for_service_with(&mut fixture.child, &socket, fixture.dir.path(), || {
        retries += 1;
        match retries {
            1 => {
                // This retry proves the missing path was observed first.
                let bound = UnixListener::bind(&socket).unwrap();
                mode(&socket, 0o755);
                bound.set_nonblocking(true).unwrap();
                listener = Some(bound);
            }
            2 => {
                // This retry proves the bound, non-private socket was observed.
                let bound = listener.take().unwrap();
                assert_eq!(
                    bound.accept().unwrap_err().kind(),
                    std::io::ErrorKind::WouldBlock
                );
                assert!(GitClient::new(&socket, fixture.dir.path()).is_err());
                mode(&socket, 0o600);
                bound.set_nonblocking(false).unwrap();
                server = Some(std::thread::spawn(move || {
                    let (mut stream, _) = bound.accept().unwrap();
                    let mut line = String::new();
                    BufReader::new(stream.try_clone().unwrap())
                        .read_line(&mut line)
                        .unwrap();
                    let request: Value = serde_json::from_str(&line).unwrap();
                    assert_eq!(request["operation"], "capabilities");
                    writeln!(
                        stream,
                        "{}",
                        json!({"protocol_version":1,
                        "request_id":request["request_id"],"ok":true,"result":capabilities()})
                    )
                    .unwrap();
                }));
            }
            _ => panic!("trusted endpoint must become ready"),
        }
        Ok(())
    })
    .unwrap();
    assert_eq!(retries, 2);
    assert_eq!(client.root(), fixture.dir.path());
    server.unwrap().join().unwrap();
}

#[test]
fn private_bound_socket_waits_for_listen_before_capabilities() {
    let mut fixture = Fixture::new();
    stop_service(&mut fixture.child);
    fixture.child = Command::new("/usr/bin/python3")
        .args([
            "-c",
            r#"import json, os, socket, sys
s = socket.socket(socket.AF_UNIX)
s.bind(sys.argv[1])
os.chmod(sys.argv[1], 0o600)
print('bound', flush=True)
sys.stdin.readline()
s.listen()
print('listening', flush=True)
c, _ = s.accept()
request = json.loads(c.makefile().readline())
c.sendall((json.dumps(dict(protocol_version=1, request_id=request['request_id'], ok=True, result=json.loads(sys.argv[2]))) + '\n').encode())
"#,
        ])
        .arg(fixture.socket())
        .arg(capabilities().to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut output = BufReader::new(fixture.child.stdout.take().unwrap());
    let mut line = String::new();
    output.read_line(&mut line).unwrap();
    assert_eq!(line, "bound\n");
    let mut input = fixture.child.stdin.take().unwrap();
    let mut retries = 0;
    let socket = fixture.socket();
    let client = wait_for_service_with(&mut fixture.child, &socket, fixture.dir.path(), || {
        retries += 1;
        assert_eq!(retries, 1);
        writeln!(input).unwrap();
        line.clear();
        output.read_line(&mut line).unwrap();
        assert_eq!(line, "listening\n");
        Ok(())
    })
    .unwrap();
    assert_eq!(retries, 1);
    assert_eq!(client.root(), fixture.dir.path());
}

#[test]
fn invalid_capability_response_is_not_retried_as_readiness() {
    for malformed in [false, true] {
        let mut fixture = Fixture::new();
        let socket = fixture.socket();
        let listener = UnixListener::bind(&socket).unwrap();
        mode(&socket, 0o600);
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            if malformed {
                writeln!(stream, "not json").unwrap();
            } else {
                let mut result = capabilities();
                result["git"]["checkout_profile"] = json!("unsupported");
                writeln!(
                    stream,
                    "{}",
                    json!({"protocol_version":1,
                    "request_id":request["request_id"],"ok":true,"result":result})
                )
                .unwrap();
            }
        });
        let mut retries = 0;
        let error = wait_for_service_with(&mut fixture.child, &socket, fixture.dir.path(), || {
            retries += 1;
            anyhow::bail!("unexpected readiness retry")
        })
        .unwrap_err();
        assert_eq!(retries, 0, "{error:#}");
        if malformed {
            assert!(error.downcast_ref::<serde_json::Error>().is_some());
        } else {
            assert_eq!(error.to_string(), "unsupported aq-git profile");
        }
        server.join().unwrap();
    }
}

#[test]
fn permanently_invalid_socket_keeps_original_five_second_deadline() {
    let mut fixture = Fixture::new();
    let socket = fixture.socket();
    let listener = UnixListener::bind(&socket).unwrap();
    mode(&socket, 0o755);
    listener.set_nonblocking(true).unwrap();
    let started = std::time::Instant::now();
    let error = wait_for_service(&mut fixture.child, &socket, fixture.dir.path()).unwrap_err();
    assert!(started.elapsed() >= Duration::from_secs(5));
    assert!(started.elapsed() < Duration::from_secs(7));
    let error = format!("{error:#}");
    assert!(error.contains("readiness deadline"), "{error}");
    assert!(error.contains("untrusted aq-git socket"), "{error}");
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    assert!(fixture.child.try_wait().unwrap().is_none());
}

#[test]
fn startup_failure_is_observed_on_next_poll() {
    let mut fixture = Fixture::new();
    let socket = fixture.socket();
    // Synchronize the exit with the retry instead of racing process scheduling.
    let pid = fixture.child.id();
    let mut retries = 0;
    let error = wait_for_service_with(&mut fixture.child, &socket, fixture.dir.path(), || {
        retries += 1;
        assert_eq!(unsafe { libc::kill(pid as i32, libc::SIGKILL) }, 0);
        // Observe exit without reaping it, leaving try_wait to do that.
        let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::uninit();
        assert_eq!(
            unsafe {
                libc::waitid(
                    libc::P_PID,
                    pid,
                    info.as_mut_ptr(),
                    libc::WEXITED | libc::WNOWAIT,
                )
            },
            0
        );
        Ok(())
    })
    .unwrap_err();
    assert_eq!(retries, 1);
    assert!(error.to_string().contains("service failed startup"));
    assert!(fixture.child.try_wait().unwrap().is_some());
}

#[test]
fn untrusted_types_symlinks_owners_and_roots_never_connect() {
    let mut fixture = Fixture::new();
    let socket = fixture.socket();
    let real_socket = fixture.dir.path().join("real.sock");
    let listener = UnixListener::bind(&real_socket).unwrap();
    mode(&real_socket, 0o600);
    listener.set_nonblocking(true).unwrap();
    for kind in ["file", "symlink", "root", "owner"] {
        match kind {
            "file" => std::fs::write(&socket, b"").unwrap(),
            "symlink" => std::os::unix::fs::symlink(&real_socket, &socket).unwrap(),
            "root" | "owner" => {
                std::fs::rename(&real_socket, &socket).unwrap();
                if kind == "root" {
                    mode(fixture.dir.path(), 0o755);
                } else if unsafe { libc::geteuid() } == 0 {
                    use std::os::unix::fs::chown;
                    if let Err(error) = chown(&socket, Some(1), None) {
                        // UID 1 can be unmapped even when this namespace's euid is 0.
                        assert!(matches!(
                            error.raw_os_error(),
                            Some(libc::EPERM) | Some(libc::EINVAL)
                        ));
                        eprintln!("foreign-owner fixture unavailable: {error}");
                        std::fs::rename(&socket, &real_socket).unwrap();
                        continue;
                    }
                } else {
                    // Changing ownership requires privilege; validation itself is unchanged.
                    eprintln!("foreign-owner fixture requires chown privilege");
                    std::fs::rename(&socket, &real_socket).unwrap();
                    continue;
                }
            }
            _ => unreachable!(),
        }
        let mut retries = 0;
        let result = wait_for_service_with(&mut fixture.child, &socket, fixture.dir.path(), || {
            retries += 1;
            anyhow::bail!("fixture deadline")
        });
        assert!(result.is_err(), "{kind}");
        assert_eq!(retries, 1, "{kind}");
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        if matches!(kind, "root" | "owner") {
            if kind == "owner" {
                std::os::unix::fs::chown(&socket, Some(0), None).unwrap();
            }
            mode(fixture.dir.path(), 0o700);
            std::fs::rename(&socket, &real_socket).unwrap();
        } else {
            std::fs::remove_file(&socket).unwrap();
        }
    }
}

#[test]
fn supervisor_starts_child_with_ordinary_settings_and_reaps_it() {
    use sha2::{Digest, Sha256};
    let temp = tempfile::tempdir().unwrap();
    let executable = temp.path().join("fixture-git");
    let script = format!(
        r#"#!/usr/bin/python3
import json, os, socket, sys
root, endpoint, git = sys.argv[2], sys.argv[4], sys.argv[6]
assert sys.argv[1::2] == ['--state-dir', '--listen', '--git-executable', 'serve']
mask = os.umask(0)
os.umask(mask)
with open(root + '/settings', 'w') as f:
    json.dump([mask, git], f)
s = socket.socket(socket.AF_UNIX)
s.bind(endpoint)
s.listen()
os.chmod(endpoint, 0o600)
c, _ = s.accept()
request = json.loads(c.makefile().readline())
c.sendall((json.dumps(dict(protocol_version=1, request_id=request['request_id'], ok=True, result=json.loads({:?}))) + '\n').encode())
sys.stdin.read()
# stdin is null; stay alive until the supervisor terminates us.
import signal
signal.pause()
"#,
        capabilities().to_string()
    );
    std::fs::write(&executable, &script).unwrap();
    mode(&executable, 0o700);
    let pin = format!("{:x}", Sha256::digest(script.as_bytes()));
    let root = temp.path().join("state");
    let git = crate::test_support::git_executable();
    let service = GitService::start_with_git(&executable, &pin, &root, Path::new(git)).unwrap();
    let settings: Value =
        serde_json::from_slice(&std::fs::read(root.join("settings")).unwrap()).unwrap();
    let inherited = Command::new("/bin/sh")
        .args(["-c", "umask"])
        .output()
        .unwrap();
    let inherited =
        u32::from_str_radix(std::str::from_utf8(&inherited.stdout).unwrap().trim(), 8).unwrap();
    assert_eq!(settings, json!([inherited, git]));
    let pid = service.child.id();
    drop(service);
    assert_eq!(unsafe { libc::kill(pid as i32, 0) }, -1);
}
