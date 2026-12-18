//! Drive async HTTP from the synchronous turn and response parsers.
use bytes::{Buf, Bytes};
use std::io::{self, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::runtime::Runtime;

pub(super) struct Session<'a> {
    runtime: &'a Runtime,
    cancel: &'a AtomicBool,
}

impl<'a> Session<'a> {
    pub(super) fn new(runtime: &'a Runtime, cancel: &'a AtomicBool) -> Self {
        Self { runtime, cancel }
    }

    pub(super) fn check(&self) -> anyhow::Result<()> {
        anyhow::ensure!(!self.cancel.load(Ordering::Acquire), "Stopped by user");
        Ok(())
    }

    pub(super) fn wait<F: Future>(&self, future: F) -> anyhow::Result<F::Output> {
        self.runtime.block_on(async {
            // Only time out the borrow. Keep polling the same operation until
            // it finishes or cancellation drops the actual in-flight future.
            let mut future = std::pin::pin!(future);
            loop {
                self.check()?;
                if let Ok(result) =
                    tokio::time::timeout(Duration::from_millis(20), &mut future).await
                {
                    return Ok(result);
                }
            }
        })
    }

    pub(super) fn reader(&self, response: reqwest::Response) -> impl Read {
        Body {
            session: self,
            response,
            chunk: Bytes::new(),
        }
    }
}

struct Body<'a> {
    session: &'a Session<'a>,
    response: reqwest::Response,
    chunk: Bytes,
}

impl Read for Body<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        while self.chunk.is_empty() {
            let next = self
                .session
                .wait(self.response.chunk())
                .map_err(io::Error::other)?;
            let Some(chunk) = next.map_err(io::Error::other)? else {
                return Ok(0);
            };
            self.chunk = chunk;
        }
        let len = buf.len().min(self.chunk.len());
        self.chunk.copy_to_slice(&mut buf[..len]);
        Ok(len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::{Calls, Llm, Provider, Tristate};
    use serde_json::json;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, mpsc};

    #[test]
    fn cancellation_closes_stalled_headers_json_sse_and_error_responses() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let provider: Provider = serde_json::from_value(json!({
            "api":"chat-completions", "models":["test"],
            "base_url":format!("http://{}/v1", listener.local_addr().unwrap())
        }))
        .unwrap();
        // Keep the client and runtime alive: the request itself must be aborted.
        let llm = Llm::new(&provider, "test").unwrap();
        let limit = Duration::from_secs(2);
        for response in [
            "",
            "HTTP/1.1 200 OK\r\nContent-Length: 1000\r\n\r\n{\"choices\":[",
            "HTTP/1.1 200 OK\r\nContent-Length: 1000\r\n\r\ndata: {",
            "HTTP/1.1 503 Unavailable\r\nContent-Length: 1000\r\n\r\n{",
        ] {
            let cancel = Arc::new(AtomicBool::new(false));
            let flag = cancel.clone();
            let client = llm.clone();
            let (tx, rx) = mpsc::channel();
            let worker = std::thread::spawn(move || {
                let result = client.request_once(
                    &mut json!({"stream": true}),
                    Tristate::Auto,
                    &mut Calls::default(),
                    |_, _, _| Ok(()),
                    |_| Ok(()),
                    &flag,
                );
                tx.send(result.err().unwrap()).unwrap();
            });
            let (mut socket, _) = listener.accept().unwrap();
            socket.set_read_timeout(Some(limit)).unwrap();
            let mut reader = BufReader::new(&socket);
            for line in reader.by_ref().lines() {
                if line.unwrap().is_empty() {
                    break;
                }
            }
            reader
                .read_exact(&mut [0; br#"{"stream":true}"#.len()])
                .unwrap();
            socket.write_all(response.as_bytes()).unwrap();
            assert!(matches!(
                rx.recv_timeout(Duration::from_millis(60)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ));
            cancel.store(true, Ordering::Release);
            let error = rx.recv_timeout(limit).unwrap();
            assert_eq!(error.to_string(), "Stopped by user");
            assert_eq!(socket.read(&mut [0]).unwrap(), 0);
            worker.join().unwrap();
        }
    }
}
