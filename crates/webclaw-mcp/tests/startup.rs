use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::TcpListener;
use std::process::{Command, Stdio};

const INITIALIZE: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"0"}}}"#;

#[test]
fn initialize_is_answered_while_ollama_is_still_being_asked() {
    let ollama = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_webclaw-mcp"));
    for key in [
        "WEBCLAW_API_KEY",
        "OPENAI_API_KEY",
        "GEMINI_API_KEY",
        "ANTHROPIC_API_KEY",
        "ATLASCLOUD_API_KEY",
        "ORCAROUTER_API_KEY",
    ] {
        command.env(key, "");
    }
    let mut child = command
        .env(
            "OLLAMA_HOST",
            format!("http://{}", ollama.local_addr().unwrap()),
        )
        .env("NO_PROXY", "127.0.0.1")
        .env("RUST_LOG", "webclaw_mcp=info")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    writeln!(stdin, "{INITIALIZE}").unwrap();
    let mut reply = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut reply)
        .unwrap();
    assert!(reply.contains("serverInfo"), "{reply}");

    let (mut probe, _) = ollama.accept().unwrap();
    let mut buf = [0; 4096];
    let n = probe.read(&mut buf).unwrap();
    assert!(buf[..n].starts_with(b"GET /api/tags"));
    probe.set_nonblocking(true).unwrap();
    let pending = probe.read(&mut buf);
    assert!(
        matches!(&pending, Err(e) if e.kind() == ErrorKind::WouldBlock),
        "the reply came only after the probe was over: {pending:?}"
    );

    probe.set_nonblocking(false).unwrap();
    probe
        .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n{}")
        .unwrap();
    let ready = BufReader::new(child.stderr.take().unwrap())
        .lines()
        .map_while(Result::ok)
        .find(|line| line.contains("LLM provider"));
    assert!(
        ready.as_deref().is_some_and(|l| l.contains("providers=1")),
        "{ready:?}"
    );
    drop(stdin);
    child.wait().unwrap();
}
