//! `tokenmetry run` as a service manager starts it, when its log cannot be written.

mod common;

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Kills and reaps the agent however the test ends.
struct Agent(Child);

impl Drop for Agent {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A port that was free a moment ago. The agent binds it itself, so another process could take
/// it in between; the test then checks the agent's own queue, so it cannot pass on a stranger's
/// answer.
fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

/// The status line the receiver answers an OTLP logs export with, or `None` while nothing
/// listens yet.
fn post_logs(port: u16, body: &str) -> Option<String> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    let request = format!(
        "POST /v1/logs HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).ok()?;
    let mut response = String::new();
    stream.read_to_string(&mut response).ok()?;
    response.lines().next().map(str::to_string)
}

#[test]
fn keeps_receiving_when_its_log_cannot_be_written() {
    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let config = dir.path().join("agent.toml");
    std::fs::write(
        &config,
        format!(
            "listen = \"127.0.0.1:{port}\"\ndatabase = {:?}\ncodex_home = {:?}\n",
            dir.path().join("queue.sqlite"),
            dir.path().join("codex")
        ),
    )
    .unwrap();
    // stderr is a pipe whose reading end is closed before the agent starts, so its first log
    // line already fails, as every write does when the disk behind launchd's log file is full.
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let mut agent = Agent(
        Command::new(env!("CARGO_BIN_EXE_tokenmetry"))
            .args(["--config", config.to_str().unwrap(), "run"])
            .env("HOME", dir.path())
            .env("RUST_LOG", "info")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(writer)
            .spawn()
            .unwrap(),
    );

    let export = common::fixture("claude-logs.json");
    let deadline = Instant::now() + Duration::from_secs(20);
    let answered = loop {
        if let Some(exit) = agent.0.try_wait().unwrap() {
            panic!("the agent exited while its log could not be written: {exit}");
        }
        if let Some(status) = post_logs(port, &export) {
            break status;
        }
        assert!(Instant::now() < deadline, "the receiver never answered");
        std::thread::sleep(Duration::from_millis(100));
    };

    assert!(answered.starts_with("HTTP/1.1 200"), "{answered}");
    assert!(agent.0.try_wait().unwrap().is_none(), "the agent exited after answering");
    let queued: i64 = rusqlite::Connection::open(dir.path().join("queue.sqlite"))
        .unwrap()
        .query_row("select count(*) from events", [], |row| row.get(0))
        .unwrap();
    assert!(queued > 0, "the answer did not come from this agent: its queue is empty");
}
