//! The daemon must leave on SIGTERM with exit code 0 and no panic.
//!
//! This starts the real binary. Discovery is off so it does not bind the
//! beacon port the installed service may already be using. Identity and the
//! database stay inside the temp directory.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[test]
fn sigterm_exits_zero_without_a_panic() {
    let dir = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);

    let mut config = lm_swarm_daemon::Config::default();
    config.discovery.enabled = false;
    config.discovery.mdns = false;
    config.node.data_dir = Some(dir.path().join("data").display().to_string());
    config.gateway.bind_addr = format!("127.0.0.1:{port}").parse().unwrap();
    config.auth.gateway_api_key = Some("gateway-key".into());
    config.auth.admin_api_key = Some("admin-key".into());
    let cfg_path = dir.path().join("lm-swarm.toml");
    std::fs::write(&cfg_path, toml::to_string_pretty(&config).unwrap()).unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_lm-swarm"))
        .arg("--config")
        .arg(&cfg_path)
        .env("XDG_CONFIG_HOME", dir.path())
        .env("XDG_DATA_HOME", dir.path())
        .env("RUST_LOG", "info")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(20);
    let mut healthy = false;
    while Instant::now() < deadline {
        if child.try_wait().unwrap().is_some() {
            break;
        }
        if health_ok(port) {
            healthy = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let mut stderr = String::new();
    if !healthy {
        let _ = child.kill();
        if let Some(pipe) = child.stderr.as_mut() {
            let _ = pipe.read_to_string(&mut stderr);
        }
        panic!("daemon did not become healthy on {port}: {stderr}");
    }

    let status = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(status.success(), "kill -TERM failed");

    let deadline = Instant::now() + Duration::from_secs(10);
    let finished = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("daemon did not exit after SIGTERM");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    if let Some(pipe) = child.stderr.as_mut() {
        let _ = pipe.read_to_string(&mut stderr);
    }
    assert!(
        finished.code() == Some(0),
        "exit {finished:?}, stderr: {stderr}"
    );
    assert!(!stderr.contains("panicked"), "{stderr}");
}

fn health_ok(port: u16) -> bool {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_millis(200)) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
    if stream
        .write_all(b"GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
        .is_err()
    {
        return false;
    }
    let mut buf = String::new();
    let _ = stream.read_to_string(&mut buf);
    buf.contains("200") && buf.contains("\"status\":\"ok\"")
}
