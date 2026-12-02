//! 署名した HTTP で呼ぶ API (CloudFront の invalidation) の受け口。
//!
//! SDK の client を通らない request は `aws-smithy-mocks` の rule で受けられないので、
//! この process の中に HTTP の受け口を立て、[`super::mock_sdk_at`] で宛先をそこへ向ける。
//! 受けた request (method・path・header・body) を記録し、決めた応答を返す。

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

/// 受けた request
#[derive(Clone, Debug)]
pub struct Request {
    pub method: String,
    pub path: String,
    /// header (名前は小文字)
    pub headers: BTreeMap<String, String>,
    pub body: String,
}

/// HTTP の受け口。どの request にも同じ応答を返す
pub struct HttpRecorder {
    /// 宛先 (`http://127.0.0.1:<port>`)
    pub url: String,
    requests: Arc<Mutex<Vec<Request>>>,
}

impl HttpRecorder {
    /// `status` と `body` を返す受け口を立てる (テストの process が終わるまで受け続ける)
    pub fn start(status: u16, body: &'static str) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind");
        let url = format!("http://{}", listener.local_addr().expect("addr"));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = requests.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                if let Some(request) = read_request(&stream) {
                    recorded.lock().expect("lock").push(request);
                }
                respond(&stream, status, body);
            }
        });
        Self { url, requests }
    }

    /// 受けた request (届いた順)
    pub fn requests(&self) -> Vec<Request> {
        self.requests.lock().expect("lock").clone()
    }
}

fn read_request(stream: &TcpStream) -> Option<Request> {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let mut parts = line.split_whitespace();
    let (method, path) = (parts.next()?.to_string(), parts.next()?.to_string());
    let mut headers = BTreeMap::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).ok()?;
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        let (name, value) = line.split_once(':')?;
        headers.insert(name.to_ascii_lowercase(), value.trim().to_string());
    }
    let length: usize = headers
        .get("content-length")
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    let mut body = vec![0; length];
    reader.read_exact(&mut body).ok()?;
    Some(Request {
        method,
        path,
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
    })
}

fn respond(mut stream: &TcpStream, status: u16, body: &str) {
    let _ = write!(
        stream,
        "HTTP/1.1 {status} status\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
}
