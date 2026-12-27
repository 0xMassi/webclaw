#![cfg(unix)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

fn answer(mut socket: TcpStream, pages: &AtomicUsize) {
    let mut buffer = [0; 4096];
    while socket.read(&mut buffer).is_ok_and(|n| n > 0) {
        pages.fetch_add(1, Ordering::SeqCst);
        let _ = socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\n\r\n<p>page</p>");
    }
}

#[test]
fn a_batch_over_more_hosts_than_the_soft_limit_loses_no_page() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy = format!("http://{}", listener.local_addr().unwrap());
    let pages = Arc::new(AtomicUsize::new(0));
    let served = pages.clone();
    std::thread::spawn(move || {
        for socket in listener.incoming().flatten() {
            let served = served.clone();
            std::thread::spawn(move || answer(socket, &served));
        }
    });
    let run = Command::new("sh")
        .args(["-c", r#"ulimit -S -n 64 && exec "$0" "$@""#])
        .arg(env!("CARGO_BIN_EXE_webclaw"))
        .args(["--proxy", &proxy, "--concurrency", "5"])
        .args((1..=100).map(|host| format!("http://93.184.216.{host}/")))
        .env("WEBCLAW_ENV_FILE", "/dev/null")
        .env_remove("WEBCLAW_API_KEY")
        .output()
        .unwrap();
    let errors = String::from_utf8_lossy(&run.stderr);
    assert_eq!(pages.load(Ordering::SeqCst), 100, "{errors}");
    assert!(run.status.success(), "{errors}");
}
