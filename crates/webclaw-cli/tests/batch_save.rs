use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

struct Run {
    requests: Vec<String>,
    stderr: String,
    code: Option<i32>,
    saved: Vec<(String, String)>,
}

fn holds(path: &Path, text: &str) -> bool {
    (0..500).any(|_| {
        let found = std::fs::read_to_string(path).is_ok_and(|page| page.contains(text));
        if !found {
            std::thread::sleep(Duration::from_millis(10));
        }
        found
    })
}

fn respond(target: &str, watched: &Path) -> (u16, String) {
    let name = target.rsplit('/').next().unwrap_or_default();
    if name.starts_with("gone") {
        return (404, "<html><body>gone</body></html>".into());
    }
    if name.starts_with("held") && !holds(watched, "PAGE-quick") {
        return (500, "<html><body>nothing was saved</body></html>".into());
    }
    let page = format!(
        "<html><body><article><h1>PAGE-{name}</h1><p>PAGE-{name} has some text to read.</p></article></body></html>"
    );
    (200, page)
}

fn batch(test: &str, watched: &str, list: &[&str], args: &[&str]) -> Run {
    let dir: PathBuf =
        std::env::temp_dir().join(format!("webclaw-batch-{test}-{}", std::process::id()));
    let out = dir.join("out");
    std::fs::create_dir_all(&dir).unwrap();
    let urls: String = list
        .iter()
        .map(|line| format!("http://93.184.215.14/{line}\n"))
        .collect();
    std::fs::write(dir.join("urls.txt"), urls).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy = format!("http://{}", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let (seen, watched) = (Arc::clone(&requests), out.join(watched));
    std::thread::spawn(move || {
        for socket in listener.incoming() {
            let (seen, watched) = (Arc::clone(&seen), watched.clone());
            std::thread::spawn(move || {
                let mut socket = socket.unwrap();
                let mut request = Vec::new();
                let mut buffer = [0; 4096];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    match socket.read(&mut buffer) {
                        Ok(n) if n > 0 => request.extend_from_slice(&buffer[..n]),
                        _ => return,
                    }
                }
                let request = String::from_utf8_lossy(&request).to_string();
                let target = request.split(' ').nth(1).unwrap().to_string();
                seen.lock().unwrap().push(target.clone());
                let (status, page) = respond(&target, &watched);
                let _ = write!(
                    socket,
                    "HTTP/1.1 {status} Status\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{page}",
                    page.len()
                );
            });
        }
    });

    let done = Command::new(env!("CARGO_BIN_EXE_webclaw"))
        .args(["--render", "never", "-p", &proxy, "--urls-file"])
        .arg(dir.join("urls.txt"))
        .arg("--output-dir")
        .arg(&out)
        .args(args)
        .env_remove("WEBCLAW_API_KEY")
        .output()
        .unwrap();
    let mut saved: Vec<(String, String)> = std::fs::read_dir(&out)
        .into_iter()
        .flatten()
        .map(|file| {
            let path = file.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().to_string();
            (name, std::fs::read_to_string(&path).unwrap())
        })
        .collect();
    saved.sort();
    std::fs::remove_dir_all(&dir).unwrap();
    let requests = requests.lock().unwrap().clone();
    Run {
        requests,
        stderr: String::from_utf8_lossy(&done.stderr).to_string(),
        code: done.status.code(),
        saved,
    }
}

fn names(run: &Run) -> Vec<&str> {
    run.saved.iter().map(|(name, _)| name.as_str()).collect()
}

#[test]
fn a_page_is_on_disk_while_an_earlier_url_is_still_pending() {
    let run = batch(
        "pending",
        "quick.md",
        &["held", "gone-1", "quick", "gone-2"],
        &["--concurrency", "4"],
    );
    assert_eq!(names(&run), ["held.md", "quick.md"], "{}", run.stderr);
    let rest: Vec<&str> = run
        .stderr
        .lines()
        .filter(|line| !line.starts_with("Saved: "))
        .collect();
    assert!(
        rest[0].starts_with("error: http://93.184.215.14/gone-1 -- "),
        "{rest:?}"
    );
    assert!(
        rest[1].starts_with("error: http://93.184.215.14/gone-2 -- "),
        "{rest:?}"
    );
    assert!(rest[2].starts_with("Saved 2 files to "), "{rest:?}");
    assert_eq!(
        rest[3..],
        [
            "Fetched 4 URLs (2 ok, 2 errors)",
            "error: 2 of 4 URLs failed"
        ]
    );
    assert_eq!(run.code, Some(1));
}

#[test]
fn the_later_url_keeps_a_shared_file_name_when_it_finishes_first() {
    let run = batch(
        "shared",
        "same.md",
        &["held,same.md", "quick,same.md", "gone,same.md"],
        &["--concurrency", "3"],
    );
    assert_eq!(names(&run), ["same.md"], "{}", run.stderr);
    assert!(run.saved[0].1.contains("PAGE-quick"), "{:?}", run.saved);
    assert_eq!(run.stderr.matches("Saved: ").count(), 2, "{}", run.stderr);
    assert!(run.stderr.contains("Saved 2 files to "), "{}", run.stderr);
}

#[test]
fn a_failed_write_stops_the_run_and_keeps_the_files_before_it() {
    let run = batch(
        "failed",
        "",
        &["a,a.md", "gone", "b,../b.md", "c,c.md"],
        &["--concurrency", "1"],
    );
    assert_eq!(names(&run), ["a.md"], "{}", run.stderr);
    assert_eq!(run.requests.len(), 3, "{:?}", run.requests);
    let last: Vec<&str> = run.stderr.lines().skip(1).collect();
    assert!(
        last[0].starts_with("error: http://93.184.215.14/gone -- "),
        "{last:?}"
    );
    assert_eq!(
        last[1..],
        ["error: refusing path with '..' component: ../b.md"]
    );
    assert_eq!(run.code, Some(1));
}
