//! Test client for the real localhost dashboard.

use serde_json::Value;
use std::{
    io::{self, BufRead, BufReader, Read, Write},
    net::TcpStream,
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::Duration,
};

pub struct Dashboard {
    child: Child,
    pub port: u16,
}

impl Dashboard {
    pub fn start(database: &Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_dictum-mcp"))
            .args(["dashboard", "--port", "0"])
            .env("DICTUM_DATABASE", database)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stderr = BufReader::new(child.stderr.take().unwrap());
        let mut dashboard = Self { child, port: 0 };
        let (sender, receiver) = mpsc::sync_channel(1);
        thread::spawn(move || {
            let mut startup = String::new();
            let port = loop {
                let mut line = String::new();
                match stderr.read_line(&mut line) {
                    Ok(0) => break Err(format!("dashboard exited before listening:\n{startup}")),
                    Ok(_) => {}
                    Err(error) => break Err(format!("could not read dashboard stderr: {error}")),
                }
                if let Some(url) = line
                    .trim()
                    .strip_prefix("dictum-mcp dashboard: listening on ")
                {
                    break url
                        .rsplit_once(':')
                        .and_then(|(_, port)| port.parse().ok())
                        .ok_or_else(|| format!("invalid dashboard listener address: {url}"));
                }
                startup.push_str(&line);
            };
            let _ = sender.send(port);
            let _ = io::copy(&mut stderr, &mut io::sink());
        });
        dashboard.port = receiver
            .recv_timeout(Duration::from_secs(10))
            .expect("timed out waiting for dashboard listener")
            .unwrap_or_else(|error| panic!("{error}"));
        dashboard
    }

    pub fn origin(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    pub fn get(&self, path: &str) -> (u16, Value) {
        request(self.port, "GET", path, &[], "")
    }

    pub fn token(&self) -> String {
        let (status, body) = self.get("/api/request-token");
        assert_eq!(status, 200);
        body["token"].as_str().unwrap().to_owned()
    }

    pub fn post(&self, path: &str, token: &str, body: Value) -> (u16, Value) {
        request(
            self.port,
            "POST",
            path,
            &[
                ("Origin", &self.origin()),
                ("Content-Type", "application/json"),
                ("X-Dictum-CSRF", token),
            ],
            &body.to_string(),
        )
    }
}

impl Drop for Dashboard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub fn request(
    port: u16,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> (u16, Value) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut wire =
        format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n");
    for (name, value) in headers {
        wire.push_str(&format!("{name}: {value}\r\n"));
    }
    if !headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("content-length"))
    {
        wire.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    wire.push_str("\r\n");
    wire.push_str(body);
    stream.write_all(wire.as_bytes()).unwrap();
    let mut bytes = Vec::new();
    stream.read_to_end(&mut bytes).unwrap();
    let text = String::from_utf8(bytes).unwrap();
    let (head, body) = text.split_once("\r\n\r\n").unwrap();
    let status = head.split_whitespace().nth(1).unwrap().parse().unwrap();
    (status, serde_json::from_str(body).unwrap())
}
