//! The protocol between the daemon and its clients (CLI, GUI), over a Unix socket.
//!
//! Each message is a 4-byte big-endian length followed by that many bytes of JSON.
//! A client sends a [`Request`] and reads one [`Response`]; it may send more on the same connection.

use std::path::Path;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio_util::sync::CancellationToken;

use crate::manager::Handle;
use crate::model::{Download, Id, NewDownload, Settings};

/// Bumped when requests or responses change incompatibly.
pub const PROTOCOL: u32 = 1;
const MAX_MESSAGE: u32 = 64 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Request {
    Ping,
    Add {
        items: Vec<NewDownload>,
        /// Add even if the URL is already in the list.
        #[serde(default)]
        force: bool,
        /// Add paused instead of queued.
        #[serde(default)]
        paused: bool,
    },
    List,
    Get {
        id: Id,
    },
    Pause {
        ids: Selection,
    },
    Resume {
        ids: Selection,
    },
    Remove {
        ids: Selection,
        /// Also delete downloaded and partial files.
        #[serde(default)]
        delete_files: bool,
    },
    /// Remove finished downloads from the list (files stay).
    Clean,
    GetConfig,
    SetConfig {
        key: String,
        value: String,
    },
    Shutdown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Selection {
    All,
    Ids(Vec<Id>),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Response {
    Pong {
        version: String,
        protocol: u32,
    },
    Ok,
    /// How many downloads a command changed.
    Count {
        count: usize,
    },
    Added {
        ids: Vec<Id>,
        skipped: Vec<Skipped>,
    },
    List {
        downloads: Vec<Download>,
    },
    Download {
        download: Box<Download>,
    },
    Config {
        settings: Settings,
    },
    Error {
        message: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Skipped {
    pub url: String,
    pub reason: String,
}

pub async fn write_msg<W: AsyncWrite + Unpin, T: Serialize>(
    w: &mut W,
    msg: &T,
) -> std::io::Result<()> {
    // A folder whose name is not UTF-8 cannot be sent.
    let body = serde_json::to_vec(msg)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    w.write_all(&(body.len() as u32).to_be_bytes()).await?;
    w.write_all(&body).await?;
    w.flush().await
}

/// Reads one message; `Ok(None)` when the peer closed the connection cleanly.
pub async fn read_msg<R: AsyncRead + Unpin, T: DeserializeOwned>(
    r: &mut R,
) -> std::io::Result<Option<T>> {
    let mut len = [0u8; 4];
    match r.read_exact(&mut len).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_be_bytes(len);
    if len > MAX_MESSAGE {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "message too large",
        ));
    }
    let mut body = vec![0u8; len as usize];
    r.read_exact(&mut body).await?;
    serde_json::from_slice(&body)
        .map(Some)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

/// How long to wait for the last answers to be sent when stopping.
const DRAIN: std::time::Duration = std::time::Duration::from_secs(2);

/// Answers clients until `stop` is cancelled, then sends the answers still due.
pub async fn serve(listener: UnixListener, handle: Handle, stop: CancellationToken) {
    let mut clients = tokio::task::JoinSet::new();
    loop {
        let stream = tokio::select! {
            _ = stop.cancelled() => break,
            Some(_) = clients.join_next() => continue,
            r = listener.accept() => match r {
                Ok((s, _)) => s,
                Err(e) => {
                    tracing::warn!("accept failed: {e}");
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    continue;
                }
            },
        };
        let (handle, stop) = (handle.clone(), stop.clone());
        clients.spawn(async move {
            if let Err(e) = serve_client(stream, handle, stop).await {
                tracing::debug!("client connection ended: {e}");
            }
        });
    }
    // New clients are refused from here on, instead of waiting for an answer in vain.
    drop(listener);
    // Else the process could end before `rget shutdown` gets its answer.
    let _ = tokio::time::timeout(DRAIN, async {
        while clients.join_next().await.is_some() {}
    })
    .await;
}

async fn serve_client(
    mut stream: UnixStream,
    handle: Handle,
    stop: CancellationToken,
) -> std::io::Result<()> {
    loop {
        let req = tokio::select! {
            _ = stop.cancelled() => return Ok(()),
            r = read_msg::<_, Request>(&mut stream) => r,
        };
        let resp = match req {
            Ok(None) => return Ok(()),
            Ok(Some(req)) => handle.call(req).await,
            Err(e) if e.kind() == std::io::ErrorKind::InvalidData => Response::Error {
                message: format!("bad request: {e}"),
            },
            Err(e) => return Err(e),
        };
        write_msg(&mut stream, &resp).await?;
    }
}

/// A connection to the daemon.
pub struct Client {
    stream: UnixStream,
}

impl Client {
    pub async fn connect(socket: &Path) -> std::io::Result<Client> {
        Ok(Client {
            stream: UnixStream::connect(socket).await?,
        })
    }

    pub async fn call(&mut self, req: &Request) -> std::io::Result<Response> {
        write_msg(&mut self.stream, req).await?;
        read_msg(&mut self.stream).await?.ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "daemon closed the connection",
            )
        })
    }
}
