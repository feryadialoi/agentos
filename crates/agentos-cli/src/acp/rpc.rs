//! JSON-RPC over standard input and output, one message per line.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead as _, BufReader, Write as _};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc as sync_mpsc};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

pub const INVALID_REQUEST: i64 = -32600;
pub const INVALID_PARAMS: i64 = -32602;
pub const INTERNAL: i64 = -32603;
pub const AUTH_REQUIRED: i64 = -32000;
pub const NOT_FOUND: i64 = -32002;
pub const CANCELLED: i64 = -32800;

#[derive(Debug, Clone)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
}

impl RpcError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            // An error can quote what failed, and that can hold a key.
            message: agentos_core::secrets::redact_owned(message.into()),
            data: None,
        }
    }

    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(INVALID_PARAMS, message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(INTERNAL, message)
    }

    pub fn cancelled() -> Self {
        Self::new(CANCELLED, "the request was cancelled")
    }

    pub fn unknown_session(id: &str) -> Self {
        Self {
            data: Some(json!({ "sessionId": id })),
            ..Self::new(NOT_FOUND, "there is no such session")
        }
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

enum Out {
    Line(String),
    /// Answered when everything before it is written.
    Flush(oneshot::Sender<()>),
}

type Answer = oneshot::Sender<Result<Value, RpcError>>;

struct Inner {
    out: sync_mpsc::Sender<Out>,
    waiting: Mutex<HashMap<u64, Answer>>,
    next_id: AtomicU64,
    gone: CancellationToken,
}

/// The editor at the other end.
#[derive(Clone)]
pub struct Client(Arc<Inner>);

pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Client {
    /// Takes standard input and output for the connection. Each line that
    /// arrives comes out of the receiver, which ends with the input.
    pub fn connect() -> std::io::Result<(Self, mpsc::Receiver<Vec<u8>>)> {
        let (input, mut output) = take_stdio()?;
        let (out, lines) = sync_mpsc::channel::<Out>();
        let gone = CancellationToken::new();
        let writer_gone = gone.clone();
        std::thread::spawn(move || {
            for item in lines {
                match item {
                    Out::Line(line) => {
                        if output.write_all(line.as_bytes()).is_err() {
                            break;
                        }
                    }
                    Out::Flush(done) => {
                        let _ = done.send(());
                    }
                }
            }
            writer_gone.cancel();
        });
        let (arrived, incoming) = mpsc::channel(64);
        // A thread of its own: a blocked read cannot be cancelled, and must
        // not hold up the end of the process.
        std::thread::spawn(move || {
            let mut input = BufReader::new(input);
            loop {
                let mut line = Vec::new();
                match input.read_until(b'\n', &mut line) {
                    Ok(0) | Err(_) => return,
                    Ok(_) => {
                        if line.iter().all(u8::is_ascii_whitespace) {
                            continue;
                        }
                        if arrived.blocking_send(line).is_err() {
                            return;
                        }
                    }
                }
            }
        });
        let inner = Inner {
            out,
            waiting: Mutex::default(),
            next_id: AtomicU64::new(1),
            gone,
        };
        Ok((Self(Arc::new(inner)), incoming))
    }

    /// Resolves when nothing can be sent any more.
    pub async fn gone(&self) {
        self.0.gone.cancelled().await;
    }

    fn send(&self, message: &Value) {
        // Compact JSON has no line breaks: inside strings they are escaped.
        let _ = self.0.out.send(Out::Line(format!("{message}\n")));
    }

    pub fn respond(&self, id: &Value, result: Result<Value, RpcError>) {
        self.send(&match result {
            Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Err(error) => {
                let mut body = json!({ "code": error.code, "message": error.message });
                if let Some(data) = error.data {
                    body["data"] = data;
                }
                json!({ "jsonrpc": "2.0", "id": id, "error": body })
            }
        });
    }

    pub fn notify(&self, method: &str, params: &Value) {
        self.send(&json!({ "jsonrpc": "2.0", "method": method, "params": params }));
    }

    /// Sends a `session/update`.
    pub fn update(&self, session: &str, update: &Value) {
        self.notify(
            "session/update",
            &json!({ "sessionId": session, "update": update }),
        );
    }

    /// Asks the editor. Dropping the future cancels the request there.
    pub async fn request(&self, method: &str, params: &Value) -> Result<Value, RpcError> {
        let id = self.0.next_id.fetch_add(1, Ordering::Relaxed);
        let (answer, answered) = oneshot::channel();
        lock(&self.0.waiting).insert(id, answer);
        let _open = OpenRequest { client: self, id };
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        tokio::select! {
            answer = answered => answer
                .unwrap_or_else(|_| Err(RpcError::internal("the editor closed the connection"))),
            () = self.0.gone.cancelled() => {
                Err(RpcError::internal("the editor closed the connection"))
            }
        }
    }

    /// Like [`Client::request`], for a question a program answers.
    pub async fn request_within(
        &self,
        limit: Duration,
        method: &str,
        params: &Value,
    ) -> Result<Value, RpcError> {
        tokio::time::timeout(limit, self.request(method, params))
            .await
            .unwrap_or_else(|_| {
                Err(RpcError::internal(format!(
                    "the editor did not answer within {} s",
                    limit.as_secs()
                )))
            })
    }

    /// Hands an answer of the editor to who waits for it.
    pub fn answered(&self, message: &Value) {
        let waiting = message["id"]
            .as_u64()
            .and_then(|id| lock(&self.0.waiting).remove(&id));
        let Some(waiting) = waiting else {
            return;
        };
        let _ = waiting.send(match message.get("error") {
            Some(error) => Err(RpcError::new(
                error["code"].as_i64().unwrap_or(INTERNAL),
                error["message"].as_str().unwrap_or("unknown error"),
            )),
            None => Ok(message["result"].clone()),
        });
    }

    /// Waits until everything sent so far is written.
    pub async fn flush(&self) {
        let (done, flushed) = oneshot::channel();
        if self.0.out.send(Out::Flush(done)).is_ok() {
            let _ = flushed.await;
        }
    }
}

struct OpenRequest<'a> {
    client: &'a Client,
    id: u64,
}

impl Drop for OpenRequest<'_> {
    fn drop(&mut self) {
        if lock(&self.client.0.waiting).remove(&self.id).is_some() {
            self.client
                .notify("$/cancel_request", &json!({ "requestId": self.id }));
        }
    }
}

/// Moves the connection off the standard descriptors. What a library or a
/// child process prints then goes to standard error, and a child that reads
/// its input reads nothing, not the messages of the editor.
#[cfg(unix)]
fn take_stdio() -> std::io::Result<(File, File)> {
    use std::os::fd::{AsFd as _, AsRawFd as _};
    // These copies close when a child starts.
    let input = std::io::stdin().as_fd().try_clone_to_owned()?;
    let output = std::io::stdout().as_fd().try_clone_to_owned()?;
    let nothing = File::open("/dev/null")?;
    let replace = |from: i32, to: i32| {
        // SAFETY: both are open descriptors of this process.
        match unsafe { libc::dup2(from, to) } {
            -1 => Err(std::io::Error::last_os_error()),
            _ => Ok(()),
        }
    };
    replace(nothing.as_raw_fd(), libc::STDIN_FILENO)?;
    replace(libc::STDERR_FILENO, libc::STDOUT_FILENO)?;
    Ok((File::from(input), File::from(output)))
}

#[cfg(windows)]
fn take_stdio() -> std::io::Result<(File, File)> {
    use std::os::windows::io::AsHandle as _;
    let input = std::io::stdin().as_handle().try_clone_to_owned()?;
    let output = std::io::stdout().as_handle().try_clone_to_owned()?;
    Ok((File::from(input), File::from(output)))
}
