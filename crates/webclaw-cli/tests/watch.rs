#![cfg(unix)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn proxy() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for socket in listener.incoming() {
            let Ok(mut socket) = socket else { return };
            let _ = socket.read(&mut [0; 4096]);
            let body = "<html><body><p>The river is calm this morning.</p></body></html>";
            let _ = write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    format!("http://{addr}")
}

fn ctrl_c_during_the_wait(urls: &[&str]) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_webclaw"))
        .args(urls)
        .args(["--watch", "--watch-interval", "3600", "--render", "never"])
        .args(["-p", &proxy()])
        .env_remove("WEBCLAW_API_KEY")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stderr = BufReader::new(child.stderr.take().unwrap());
    let mut line = String::new();
    while !line.contains("Initial snapshot") {
        line.clear();
        assert_ne!(stderr.read_line(&mut line).unwrap(), 0);
    }

    let sent = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(sent.success());

    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if started.elapsed() > Duration::from_secs(60) {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("still waiting for the next check 60 seconds after Ctrl-C");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let mut rest = String::new();
    stderr.read_to_string(&mut rest).unwrap();
    assert_eq!(status.code(), Some(0));
    assert_eq!(rest, "[watch] Stopped\n");
}

#[test]
fn ctrl_c_ends_the_wait_for_one_url() {
    ctrl_c_during_the_wait(&["http://1.1.1.1/"]);
}

#[test]
fn ctrl_c_ends_the_wait_for_several_urls() {
    ctrl_c_during_the_wait(&["http://1.1.1.1/a", "http://1.1.1.1/b"]);
}
