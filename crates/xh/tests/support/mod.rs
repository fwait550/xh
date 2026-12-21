//! Scripted openai-completion endpoint for tests that run the real session worker.
use serde_json::json;
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

pub enum Reply {
    Complete(&'static str),
    Partial(&'static str),
}

pub struct Loopback {
    address: SocketAddr,
    count: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl Loopback {
    pub fn start<const N: usize>(script: [Reply; N]) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let count = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let requests = count.clone();
        let done = stop.clone();
        let worker = thread::spawn(move || {
            let mut pending = Vec::new();
            for connection in listener.incoming() {
                if done.load(Ordering::Acquire) {
                    break;
                }
                let mut stream = connection.unwrap();
                // A cancelled turn may disconnect before sending its entire request.
                if read_request(&stream).is_err() {
                    continue;
                }
                let index = requests.fetch_add(1, Ordering::Relaxed);
                // No scripted answer keeps the turn running until cancellation.
                let reply = script.get(index).unwrap_or(&Reply::Partial(""));
                let (content, end) = match reply {
                    Reply::Complete(text) => (text, "data: [DONE]\n\n"),
                    Reply::Partial(text) => (text, ""),
                };
                let event = json!({"choices":[{"index":0,"delta":{"content":content}}]});
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {event}\n\n{end}"
                );
                if end.is_empty() {
                    pending.push(stream);
                }
            }
        });
        Self {
            address,
            count,
            stop,
            worker: Some(worker),
        }
    }

    pub fn configure(&self, dir: &Path) {
        let models = json!({"providers":{"lab":{
            "base_url": format!("http://{}/v1",self.address), "model_metadata":{"loopback-test":{}}
        }}});
        fs::write(dir.join("models.json"), models.to_string()).unwrap();
        fs::write(
            dir.join("settings.json"),
            r#"{"provider":"lab","model":"loopback-test"}"#,
        )
        .unwrap();
    }

    pub fn request_count(&self) -> usize {
        self.count.load(Ordering::Relaxed)
    }
}

// Drain the entire request before closing a completed stream to avoid TCP resets.
fn read_request(stream: &TcpStream) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut reader = BufReader::new(stream);
    let mut length = 0;
    for line in reader.by_ref().lines() {
        let line = line?;
        if line.is_empty() {
            break;
        }
        if let Some((key, value)) = line.split_once(':')
            && key.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().unwrap();
        }
    }
    if length == 0 || std::io::copy(&mut reader.take(length), &mut std::io::sink())? != length {
        return Err(std::io::ErrorKind::UnexpectedEof.into());
    }
    Ok(())
}

impl Drop for Loopback {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.address);
        self.worker.take().unwrap().join().unwrap();
    }
}
