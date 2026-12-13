//! Live requests to the running bridge over a private Unix socket in the state
//! directory. The running bridge owns the radio: `zigbee-matter --pair
//! STATE_DIR` asks it to open joining and interview the next device, and
//! `zigbee-matter --mesh STATE_DIR` asks it for the live mesh table.
use anyhow::{Context, Result, ensure};
use std::{
    io::{BufRead, BufReader, Write},
    os::unix::fs::{FileTypeExt, PermissionsExt},
    path::Path,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt},
    sync::mpsc,
};

pub const SOCKET: &str = "pairing.sock";
const REQUEST: &str = "pair";
const MESH: &str = "mesh";
const CRAWL: &str = "crawl";
/// The final line of a successful session starts with this.
const SUCCESS: &str = "PAIRED ";

/// One operator asking for a pairing session or the mesh table; lines go back to them.
pub struct Request(mpsc::UnboundedSender<String>, pub Kind);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Pair,
    Mesh,
    Crawl,
}

impl Request {
    pub fn say(&self, line: impl Into<String>) {
        let line = line.into();
        if self.1 == Kind::Pair {
            eprintln!("Live pairing: {line}");
        }
        // The operator may have gone; the session still runs to its end.
        let _ = self.0.send(line);
    }
    pub fn paired(&self, line: impl std::fmt::Display) {
        self.say(format!("{SUCCESS}{line}"));
    }
}

/// Listen on the state directory's socket. Only the directory's owner can
/// reach it: the directory is private and the socket is owner-only.
pub fn listen(dir: &Path) -> Result<mpsc::Receiver<Request>> {
    let path = dir.join(SOCKET);
    match std::fs::symlink_metadata(&path) {
        Ok(meta) if meta.file_type().is_socket() => std::fs::remove_file(&path)?,
        Ok(_) => anyhow::bail!("{} exists and is not a socket", path.display()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let listener = tokio::net::UnixListener::bind(&path)
        .with_context(|| format!("cannot listen on {}", path.display()))?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    let (tx, rx) = mpsc::channel(4);
    tokio::spawn(async move {
        loop {
            let stream = match listener.accept().await {
                Ok((stream, _)) => stream,
                Err(e) => {
                    eprintln!("Pairing socket: {e}");
                    continue;
                }
            };
            let tx = tx.clone();
            tokio::spawn(async move {
                let (read, mut write) = stream.into_split();
                let mut line = String::new();
                let mut read = tokio::io::BufReader::new(tokio::io::AsyncReadExt::take(read, 64));
                let kind = match read.read_line(&mut line).await.map(|_| line.trim()) {
                    Ok(REQUEST) => Kind::Pair,
                    Ok(MESH) => Kind::Mesh,
                    Ok(CRAWL) => Kind::Crawl,
                    _ => {
                        let _ = write.write_all(b"FAILED unknown request\n").await;
                        return;
                    }
                };
                let (reply, mut lines) = mpsc::unbounded_channel();
                if tx.send(Request(reply, kind)).await.is_err() {
                    let _ = write.write_all(b"FAILED the bridge is not accepting pairing requests\n").await;
                    return;
                }
                while let Some(line) = lines.recv().await {
                    if write.write_all(format!("{line}\n").as_bytes()).await.is_err() {
                        break;
                    }
                }
            });
        }
    });
    Ok(rx)
}

/// `--pair STATE_DIR`: ask the running bridge for one pairing session.
pub fn cli(dir: &Path) -> Result<()> {
    let path = dir.join(SOCKET);
    let mut stream = std::os::unix::net::UnixStream::connect(&path)
        .with_context(|| format!("no running bridge is listening on {}", path.display()))?;
    stream.write_all(format!("{REQUEST}\n").as_bytes())?;
    let mut last = String::new();
    for line in BufReader::new(stream).lines() {
        let line = line?;
        println!("{line}");
        last = line;
    }
    ensure!(last.starts_with(SUCCESS), "pairing did not complete");
    Ok(())
}

/// `--mesh STATE_DIR`: print the running bridge's live mesh table. With
/// `crawl`, first ask every router for its tables and print them as they come.
pub fn mesh_cli(dir: &Path, crawl: bool) -> Result<()> {
    let path = dir.join(SOCKET);
    let mut stream = std::os::unix::net::UnixStream::connect(&path)
        .with_context(|| format!("no running bridge is listening on {}", path.display()))?;
    stream.write_all(format!("{}\n", if crawl { CRAWL } else { MESH }).as_bytes())?;
    let mut any = false;
    for line in BufReader::new(stream).lines() {
        let line = line?;
        ensure!(!line.starts_with("FAILED"), "{line}");
        println!("{line}");
        any = true;
    }
    ensure!(any, "the bridge closed the connection without a mesh table");
    Ok(())
}
