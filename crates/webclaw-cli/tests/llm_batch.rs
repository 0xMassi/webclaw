use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

#[derive(Default)]
struct Seen {
    events: Vec<String>,
    in_flight: usize,
    peak: usize,
    replies: usize,
}

struct Fake {
    addr: String,
    state: Arc<(Mutex<Seen>, Condvar)>,
}

fn read_request(socket: &mut TcpStream) -> String {
    let mut request = Vec::new();
    let mut buffer = [0; 8192];
    loop {
        let n = socket.read(&mut buffer).unwrap_or(0);
        request.extend_from_slice(&buffer[..n]);
        let text = String::from_utf8_lossy(&request).to_string();
        let Some((head, body)) = text.split_once("\r\n\r\n") else {
            if n == 0 {
                return text;
            }
            continue;
        };
        let length = head
            .to_ascii_lowercase()
            .lines()
            .find_map(|l| l.strip_prefix("content-length:")?.trim().parse().ok())
            .unwrap_or(0);
        if n == 0 || body.len() >= length {
            return text;
        }
    }
}

fn answer(socket: &mut TcpStream, content_type: &str, body: &str) {
    let _ = write!(
        socket,
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

fn number_after(text: &str, mark: &str) -> usize {
    text.split_once(mark)
        .unwrap()
        .1
        .chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>()
        .parse()
        .unwrap()
}

impl Fake {
    fn start(wanted: usize) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let state = Arc::new((Mutex::new(Seen::default()), Condvar::new()));
        let shared = Arc::clone(&state);
        std::thread::spawn(move || {
            for socket in listener.incoming() {
                let shared = Arc::clone(&shared);
                std::thread::spawn(move || serve(socket.unwrap(), &shared, wanted));
            }
        });
        Self { addr, state }
    }

    fn run(&self, urls: usize, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_webclaw"))
            .args((0..urls).map(url))
            .args(["--render", "never", "--extract-prompt", "the title"])
            .args(["--llm-provider", "openai", "--llm-base-url"])
            .arg(format!("http://{}/v1", self.addr))
            .arg("-p")
            .arg(format!("http://{}", self.addr))
            .args(args)
            .env("OPENAI_API_KEY", "test")
            .env_remove("WEBCLAW_API_KEY")
            .output()
            .unwrap()
    }
}

fn serve(mut socket: TcpStream, shared: &(Mutex<Seen>, Condvar), wanted: usize) {
    let (seen, changed) = shared;
    let request = read_request(&mut socket);
    if request.starts_with("GET") {
        let n = number_after(&request, "/page/");
        seen.lock().unwrap().events.push(format!("page {n}"));
        let page = format!(
            "<html><body><article><h1>PAGE-{n}</h1><p>PAGE-{n} has some text to read.</p></article></body></html>"
        );
        return answer(&mut socket, "text/html", &page);
    }
    let n = number_after(&request, "PAGE-");
    let limit = Duration::from_secs(10);
    let mut now = seen.lock().unwrap();
    now.events.push(format!("llm {n}"));
    now.in_flight += 1;
    now.peak = now.peak.max(now.in_flight);
    changed.notify_all();
    now = changed
        .wait_timeout_while(now, limit, |s| s.peak < wanted)
        .unwrap()
        .0;
    if n == 0 && wanted > 1 {
        now = changed
            .wait_timeout_while(now, limit, |s| s.replies + 1 < wanted)
            .unwrap()
            .0;
    }
    now.in_flight -= 1;
    now.replies += 1;
    now.events.push(format!("reply {n}"));
    changed.notify_all();
    drop(now);
    let reply = serde_json::json!({
        "choices": [{ "message": { "content": format!("{{\"title\":\"PAGE-{n}\"}}") } }]
    });
    answer(&mut socket, "application/json", &reply.to_string());
}

fn url(n: usize) -> String {
    format!("http://93.184.215.14/page/{n}")
}

fn expected(urls: usize) -> (String, String) {
    let stdout = (0..urls)
        .map(|n| format!("--- {}\n{{\n  \"title\": \"PAGE-{n}\"\n}}\n\n", url(n)))
        .collect();
    let progress: String = (0..urls)
        .map(|n| format!("[{}/{urls}] {} -> extracted 1 fields\n", n + 1, url(n)))
        .collect();
    (
        stdout,
        format!("{progress}Processed {urls} URLs ({urls} ok, 0 errors)\n"),
    )
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).to_string()
}

#[test]
fn a_typed_concurrency_runs_that_many_and_prints_in_input_order() {
    let fake = Fake::start(3);
    let out = fake.run(7, &["--concurrency", "3"]);
    let seen = fake.state.0.lock().unwrap();
    assert_eq!(seen.peak, 3, "{:?}", seen.events);
    let position = |event: &str| seen.events.iter().position(|e| e == event).unwrap();
    assert!(
        position("reply 0") > position("reply 1") && position("reply 0") > position("reply 2"),
        "{:?}",
        seen.events
    );
    assert_eq!((text(&out.stdout), text(&out.stderr)), expected(7));
    assert!(out.status.success());
}

#[test]
fn without_a_concurrency_one_url_finishes_before_the_next_starts() {
    for args in [&[][..], &["--concurrency", "0"], &["--concurrency", "1"]] {
        let fake = Fake::start(1);
        let out = fake.run(3, args);
        let serial: Vec<String> = (0..3)
            .flat_map(|n| ["page", "llm", "reply"].map(|e| format!("{e} {n}")))
            .collect();
        assert_eq!(fake.state.0.lock().unwrap().events, serial, "{args:?}");
        assert_eq!((text(&out.stdout), text(&out.stderr)), expected(3));
    }
}

#[test]
fn a_failed_write_stops_the_run_and_keeps_the_files_before_it() {
    let dir: PathBuf =
        std::env::temp_dir().join(format!("webclaw-llm-batch-{}", std::process::id()));
    let saved = dir.join("out");
    std::fs::create_dir_all(&dir).unwrap();
    let list = dir.join("urls.txt");
    let names = ["a.json", "b.json", "../c.json", "d.json"];
    let lines: String = names
        .iter()
        .enumerate()
        .map(|(n, name)| format!("{},{name}\n", url(n)))
        .collect();
    std::fs::write(&list, lines).unwrap();
    let out = Fake::start(4).run(
        0,
        &[
            "--concurrency",
            "4",
            "--urls-file",
            list.to_str().unwrap(),
            "--output-dir",
            saved.to_str().unwrap(),
        ],
    );
    let mut files: Vec<String> = std::fs::read_dir(&saved)
        .unwrap()
        .map(|f| f.unwrap().file_name().to_string_lossy().to_string())
        .collect();
    files.sort();
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(files, ["a.json", "b.json"], "{}", text(&out.stderr));
    assert_eq!(out.status.code(), Some(1));
    assert!(
        !text(&out.stderr).contains("[4/4]"),
        "{}",
        text(&out.stderr)
    );
}
