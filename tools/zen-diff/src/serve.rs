use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Map, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Component, Path, PathBuf};

pub struct Server {
    dir: PathBuf,
}

struct Request {
    method: String,
    path: String,
    body: Vec<u8>,
}

struct Response {
    status: u16,
    kind: &'static str,
    body: Vec<u8>,
}

impl Server {
    const PAGE: &'static str = include_str!("serve.html");
    const STATUSES: [&'static str; 3] = ["open", "fix", "wont-fix"];

    pub fn new(dir: PathBuf) -> Server {
        Server { dir }
    }

    pub fn run(&self, host: &str, port: u16) -> Result<()> {
        let listener =
            TcpListener::bind((host, port)).with_context(|| format!("binding {host}:{port}"))?;
        eprintln!(
            "zen-diff: serving {} on http://{host}:{port}",
            self.dir.display()
        );
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else {
                continue;
            };
            let response = match Request::read(&mut stream) {
                Ok(request) => self.handle(&request),
                Err(error) => Response::text(400, &format!("{error:#}")),
            };
            let _ = response.write(&mut stream);
        }
        Ok(())
    }

    fn handle(&self, request: &Request) -> Response {
        let (outcome, failure) = match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/") => (Ok(Response::html(Self::PAGE)), 500),
            ("GET", "/api/findings") => (self.findings().map(|value| Response::json(&value)), 500),
            ("POST", "/api/triage") => (
                self.triage(&request.body)
                    .map(|value| Response::json(&value)),
                400,
            ),
            _ => (Ok(Response::text(404, "not found")), 404),
        };
        outcome.unwrap_or_else(|error| Response::text(failure, &format!("{error:#}")))
    }

    fn findings(&self) -> Result<Value> {
        let folder = self.dir.join("findings");
        let mut paths: Vec<PathBuf> = match std::fs::read_dir(&folder) {
            Ok(entries) => entries
                .filter_map(|entry| entry.ok().map(|entry| entry.path()))
                .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
                .collect(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(error.into()),
        };
        paths.sort();
        let mut findings = Vec::new();
        let mut broken = Vec::new();
        for path in &paths {
            match self.finding(path) {
                Ok(finding) => findings.push(finding),
                Err(error) => broken.push(json!({
                    "file": path.display().to_string(),
                    "error": format!("{error:#}"),
                })),
            }
        }
        Ok(json!({
            "dir": self.dir.display().to_string(),
            "findings": findings,
            "broken": broken,
            "triage": self.load()?,
        }))
    }

    fn finding(&self, path: &Path) -> Result<Value> {
        let text = std::fs::read_to_string(path)?;
        let mut finding: Value = serde_json::from_str(&text)?;
        let Some(object) = finding.as_object_mut() else {
            bail!("a finding must be a JSON object");
        };
        let file = object
            .get("case_file")
            .and_then(Value::as_str)
            .filter(|file| {
                Path::new(file)
                    .components()
                    .all(|part| matches!(part, Component::Normal(_)))
            })
            .map(|file| self.dir.join(file));
        if let (None | Some(Value::Null), Some(file)) = (object.get("case"), file) {
            if let Ok(text) = std::fs::read_to_string(file) {
                object.insert("case".to_string(), Value::String(text));
            }
        }
        Ok(finding)
    }

    fn load(&self) -> Result<Map<String, Value>> {
        match std::fs::read_to_string(self.dir.join("triage.json")) {
            Ok(text) => Ok(serde_json::from_str(&text)?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Map::new()),
            Err(error) => Err(error.into()),
        }
    }

    fn triage(&self, body: &[u8]) -> Result<Value> {
        let update: Value = serde_json::from_slice(body).context("triage body is not JSON")?;
        let id = update
            .get("id")
            .and_then(Value::as_str)
            .context("triage needs an id")?;
        let status = update
            .get("status")
            .and_then(Value::as_str)
            .context("triage needs a status")?;
        ensure!(
            Self::STATUSES.contains(&status),
            "status must be one of {:?}",
            Self::STATUSES
        );
        let note = update
            .get("note")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let mut triage = self.load()?;
        triage.insert(
            id.to_string(),
            json!({"status": status, "note": note, "updated": chrono::Utc::now().to_rfc3339()}),
        );
        let triage = Value::Object(triage);
        std::fs::write(self.dir.join("triage.json"), format!("{triage:#}\n"))?;
        Ok(triage)
    }
}

impl Request {
    const LIMIT: usize = 1 << 20;

    fn read(stream: &mut TcpStream) -> Result<Request> {
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line)?;
        let mut parts = line.split_whitespace();
        let (Some(method), Some(target)) = (parts.next(), parts.next()) else {
            bail!("malformed request line");
        };
        let path = target.split('?').next().unwrap_or(target).to_string();
        let method = method.to_string();
        let mut length = 0usize;
        loop {
            let mut header = String::new();
            reader.read_line(&mut header)?;
            let header = header.trim_end();
            if header.is_empty() {
                break;
            }
            if let Some((name, value)) = header.split_once(':') {
                if name.eq_ignore_ascii_case("content-length") {
                    length = value.trim().parse().context("bad content-length")?;
                }
            }
        }
        ensure!(length <= Self::LIMIT, "request body too large");
        let mut body = vec![0u8; length];
        reader.read_exact(&mut body)?;
        Ok(Request { method, path, body })
    }
}

impl Response {
    fn html(page: &str) -> Response {
        Response {
            status: 200,
            kind: "text/html; charset=utf-8",
            body: page.as_bytes().to_vec(),
        }
    }

    fn json(value: &Value) -> Response {
        Response {
            status: 200,
            kind: "application/json",
            body: value.to_string().into_bytes(),
        }
    }

    fn text(status: u16, text: &str) -> Response {
        Response {
            status,
            kind: "text/plain; charset=utf-8",
            body: text.as_bytes().to_vec(),
        }
    }

    fn write(&self, stream: &mut TcpStream) -> std::io::Result<()> {
        let reason = match self.status {
            200 => "OK",
            400 => "Bad Request",
            404 => "Not Found",
            _ => "Internal Server Error",
        };
        write!(
            stream,
            "HTTP/1.1 {} {reason}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
            self.status,
            self.kind,
            self.body.len()
        )?;
        stream.write_all(&self.body)?;
        stream.flush()
    }
}
