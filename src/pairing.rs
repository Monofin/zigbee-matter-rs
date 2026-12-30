//! Live requests to the running bridge over a private Unix socket in the state
//! directory. The running bridge owns the radio: `zigbee-matter --pair
//! STATE_DIR` asks it to open joining and interview the next device, and
//! `zigbee-matter --mesh STATE_DIR` asks it for the live mesh table, and the
//! inventory commands ask it to list, preview or apply an inventory plan.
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
const INVENTORY: &str = "inventory";
const INVENTORY_PREVIEW: &str = "inventory-preview";
const INVENTORY_APPLY: &str = "inventory-apply";
/// Answered by the socket itself: they need nothing from the radio.
const STATS: &str = "stats";
const HISTORY: &str = "history";
const LOG: &str = "log";
const DEVICES: &str = "devices";
/// A device parameter request: the word, a space and one JSON object.
const CONFIG: &str = "config";
/// A firmware request: the word, a space and one JSON object.
const FIRMWARE: &str = "firmware";
/// The largest inventory plan the socket takes.
const MAX_PLAN: u64 = 1 << 20;
/// The longest request line read, newline included. A line that does not
/// end within it is refused whole, never acted on in part.
const MAX_REQUEST: u64 = 4096;
/// The final line of a successful session starts with this.
const SUCCESS: &str = "PAIRED ";

/// One operator asking for a pairing session, the mesh table or an inventory
/// change; lines go back to them. The bytes are an inventory plan, if any.
pub struct Request(mpsc::UnboundedSender<String>, pub Kind, pub Vec<u8>);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Pair,
    Mesh,
    Crawl,
    /// List the inventory, or preview or apply a plan.
    Inventory(Inventory),
    /// List, read or set device parameters; the request is in the bytes.
    Config,
    /// Ask a device about its firmware, or approve or withdraw an update; the
    /// request is in the bytes.
    Firmware,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Inventory {
    List,
    Preview,
    Apply,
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
    /// Where further lines for this operator go, for work that outlives the request.
    pub fn replier(&self) -> mpsc::UnboundedSender<String> {
        self.0.clone()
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
                use tokio::io::AsyncReadExt;
                let (read, mut write) = stream.into_split();
                let mut line = String::new();
                let mut read = tokio::io::BufReader::new(read);
                if (&mut read).take(MAX_REQUEST).read_line(&mut line).await.is_err() {
                    return;
                }
                if !line.ends_with('\n') {
                    let _ = write.write_all(b"FAILED the request line is too long or unfinished\n").await;
                    return;
                }
                // Reading the stored digests is file work: off the bridge's thread.
                let request = line.trim().to_owned();
                if let Ok(Some(answer)) = tokio::task::spawn_blocking(move || answer_directly(&request)).await {
                    let text: String = answer.into_iter().map(|l| l + "\n").collect();
                    let _ = write.write_all(text.as_bytes()).await;
                    return;
                }
                let mut plan = Vec::new();
                let kind = match line.trim() {
                    config if config.starts_with(CONFIG) && config[CONFIG.len()..].starts_with(' ') => {
                        plan = config[CONFIG.len()..].trim().as_bytes().to_vec();
                        Kind::Config
                    }
                    line if line.starts_with(FIRMWARE) && line[FIRMWARE.len()..].starts_with(' ') => {
                        plan = line[FIRMWARE.len()..].trim().as_bytes().to_vec();
                        Kind::Firmware
                    }
                    REQUEST => Kind::Pair,
                    MESH => Kind::Mesh,
                    CRAWL => Kind::Crawl,
                    INVENTORY => Kind::Inventory(Inventory::List),
                    INVENTORY_PREVIEW => Kind::Inventory(Inventory::Preview),
                    INVENTORY_APPLY => Kind::Inventory(Inventory::Apply),
                    _ => {
                        let _ = write.write_all(b"FAILED unknown request\n").await;
                        return;
                    }
                };
                // A plan follows its request line, up to the end of the stream.
                if matches!(kind, Kind::Inventory(Inventory::Preview | Inventory::Apply)) {
                    match (&mut read).take(MAX_PLAN + 1).read_to_end(&mut plan).await {
                        Ok(n) if n as u64 <= MAX_PLAN => {}
                        Ok(_) => {
                            let _ = write.write_all(b"FAILED the plan is too large\n").await;
                            return;
                        }
                        Err(e) => {
                            let _ = write.write_all(format!("FAILED reading the plan: {e}\n").as_bytes()).await;
                            return;
                        }
                    }
                }
                let (reply, mut lines) = mpsc::unbounded_channel();
                if tx.send(Request(reply, kind, plan)).await.is_err() {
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

/// The statistics and log requests, which the socket answers itself.
fn answer_directly(line: &str) -> Option<Vec<String>> {
    let (word, rest) = line.split_once(' ').unwrap_or((line, ""));
    Some(match word {
        STATS => crate::stats::current(),
        HISTORY => match rest.trim().parse::<usize>() {
            Ok(hours) => crate::stats::history(hours).unwrap_or_else(|e| vec![format!("FAILED {e:#}")]),
            Err(_) => vec!["FAILED expected a number of hours".to_owned()],
        },
        DEVICES => match crate::visibility::Ask::parse(rest).and_then(|ask| crate::visibility::ask(&ask)) {
            Ok(lines) => lines,
            Err(e) => vec![format!("FAILED {e:#}")],
        },
        LOG => match crate::logging::set(rest) {
            Ok(filters) => vec![format!("Logging now: {filters}")],
            Err(e) => vec![format!("FAILED {e:#}")],
        },
        _ => return None,
    })
}

/// `--matter-stats [--history [HOURS]] STATE_DIR`, `--log SPEC STATE_DIR` and
/// `--devices list|hide EPS|show EPS STATE_DIR` and `--devices
/// hide-from|show-to FABRIC EPS STATE_DIR`, EPS such as `41,106` or `2-164`:
/// ask the running bridge. Returns false for any other arguments.
pub fn stats_cli(args: &[std::ffi::OsString]) -> Result<bool> {
    let args: Vec<&str> = args.iter().map(|a| a.to_str().unwrap_or("")).collect();
    let (request, dir) = match args.as_slice() {
        ["--matter-stats", dir] => (STATS.to_owned(), dir),
        ["--matter-stats", "--history", dir] => (format!("{HISTORY} 24"), dir),
        ["--matter-stats", "--history", hours, dir] => {
            let hours: usize = hours.parse().context("--history takes a number of hours")?;
            (format!("{HISTORY} {hours}"), dir)
        }
        ["--log", spec, dir] => (format!("{LOG} {spec}"), dir),
        ["--devices", "list", dir] => (format!("{DEVICES} list"), dir),
        ["--devices", word, eps, dir] => (format!("{DEVICES} {word} {eps}"), dir),
        ["--devices", word, fabric, eps, dir] => (format!("{DEVICES} {word} {fabric} {eps}"), dir),
        _ => return Ok(false),
    };
    let path = Path::new(dir).join(SOCKET);
    let mut stream = std::os::unix::net::UnixStream::connect(&path)
        .with_context(|| format!("no running bridge is listening on {}", path.display()))?;
    stream.write_all(format!("{request}\n").as_bytes())?;
    for line in BufReader::new(stream).lines() {
        let line = line?;
        ensure!(!line.starts_with("FAILED"), "{line}");
        println!("{line}");
    }
    Ok(true)
}

/// `--config list STATE_DIR`, `--config get DEVICE [NAME] STATE_DIR`,
/// `--config read DEVICE [NAME] STATE_DIR`, `--config set DEVICE NAME VALUE
/// STATE_DIR` and `--config reporting DEVICE CLUSTER ATTRIBUTE [MIN MAX
/// CHANGE] STATE_DIR` (CHANGE `-` for a non-numeric attribute), `--config
/// bindings DEVICE STATE_DIR` and `--config bind DEVICE CLUSTER STATE_DIR`:
/// ask the running bridge about device parameters and reports. DEVICE is a
/// Matter endpoint or an IEEE address. VALUE is JSON (`4.5`, `true`,
/// `"high"`); a bare word is taken as a string. Prints the bridge's lines and
/// waits for the device's answer; returns false for any other arguments.
pub fn config_cli(args: &[std::ffi::OsString]) -> Result<bool> {
    let args: Vec<&str> = args.iter().map(|a| a.to_str().unwrap_or("")).collect();
    let (request, dir) = match args.as_slice() {
        ["--config", "list", dir] => (serde_json::json!({"op": "list"}), dir),
        ["--config", op @ ("get" | "read"), device, dir] => (serde_json::json!({"op": op, "device": device}), dir),
        ["--config", op @ ("get" | "read"), device, name, dir] => {
            (serde_json::json!({"op": op, "device": device, "name": name}), dir)
        }
        ["--config", "bindings", device, dir] => (serde_json::json!({"op": "bindings", "device": device}), dir),
        ["--config", "bind", device, cluster, dir] => {
            (serde_json::json!({"op": "bind", "device": device, "cluster": number(cluster)?}), dir)
        }
        ["--config", "reporting", device, cluster, attribute, dir] => (
            serde_json::json!({"op": "reporting", "device": device, "cluster": number(cluster)?, "attribute": number(attribute)?}),
            dir,
        ),
        ["--config", "reporting", device, cluster, attribute, minimum, maximum, change, dir] => {
            let change = match *change {
                "-" => serde_json::Value::Null,
                c => serde_json::json!(c.parse::<f64>().with_context(|| format!("{c} is not a number"))?),
            };
            (
                serde_json::json!({"op": "reporting", "device": device, "cluster": number(cluster)?, "attribute": number(attribute)?,
                    "minimum": number(minimum)?, "maximum": number(maximum)?, "change": change}),
                dir,
            )
        }
        ["--config", "set", device, name, value, dir] => {
            let value: serde_json::Value =
                serde_json::from_str(value).unwrap_or_else(|_| serde_json::Value::String((*value).to_owned()));
            (serde_json::json!({"op": "set", "device": device, "name": name, "value": value}), dir)
        }
        _ => return Ok(false),
    };
    let path = Path::new(dir).join(SOCKET);
    let mut stream = std::os::unix::net::UnixStream::connect(&path)
        .with_context(|| format!("no running bridge is listening on {}", path.display()))?;
    stream.write_all(format!("{CONFIG} {request}\n").as_bytes())?;
    let mut failed = None;
    for line in BufReader::new(stream).lines() {
        let line = line?;
        println!("{line}");
        if line.starts_with("FAILED") {
            failed = Some(line);
        }
    }
    ensure!(failed.is_none(), "{}", failed.unwrap_or_default());
    Ok(true)
}

/// Send the running bridge one firmware request, and give each line it
/// answers to `heard` until that returns false or the bridge has finished.
pub fn firmware(dir: &Path, request: &serde_json::Value, mut heard: impl FnMut(&str) -> bool) -> Result<()> {
    let path = dir.join(SOCKET);
    let mut stream = std::os::unix::net::UnixStream::connect(&path)
        .with_context(|| format!("no running bridge is listening on {}", path.display()))?;
    stream.write_all(format!("{FIRMWARE} {request}\n").as_bytes())?;
    for line in BufReader::new(stream).lines() {
        let line = line?;
        ensure!(!line.starts_with("FAILED"), "{}", line.trim_start_matches("FAILED "));
        if !heard(&line) {
            break;
        }
    }
    Ok(())
}

/// A 16-bit number written in decimal or as 0x-prefixed hexadecimal.
fn number(text: &str) -> Result<u16> {
    match text.strip_prefix("0x") {
        Some(hex) => u16::from_str_radix(hex, 16),
        None => text.parse(),
    }
    .with_context(|| format!("{text} is not a 16-bit number"))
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

/// The inventory commands: ask the running bridge, which owns the state
/// directory. Returns false when no bridge is listening, so the caller can
/// work offline instead.
pub fn inventory_cli(dir: &Path, kind: Inventory, plan: &[u8]) -> Result<bool> {
    let path = dir.join(SOCKET);
    let mut stream = match std::os::unix::net::UnixStream::connect(&path) {
        Ok(stream) => stream,
        Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused) => {
            return Ok(false);
        }
        Err(e) => return Err(e).with_context(|| format!("connecting to {}", path.display())),
    };
    let word = match kind {
        Inventory::List => INVENTORY,
        Inventory::Preview => INVENTORY_PREVIEW,
        Inventory::Apply => INVENTORY_APPLY,
    };
    stream.write_all(format!("{word}\n").as_bytes())?;
    stream.write_all(plan)?;
    stream.shutdown(std::net::Shutdown::Write)?;
    let mut last = String::new();
    for line in BufReader::new(stream).lines() {
        let line = line?;
        println!("{line}");
        last = line;
    }
    ensure!(!last.is_empty(), "the bridge closed the connection without an answer");
    ensure!(!last.starts_with("FAILED"), "the bridge refused the inventory request");
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_inventory_plan_reaches_the_bridge_and_its_answer_comes_back() -> Result<()> {
        let dir = tempfile::tempdir()?;
        assert!(!inventory_cli(dir.path(), Inventory::List, &[])?, "no bridge is listening");
        let mut requests = listen(dir.path())?;
        let path = dir.path().to_owned();
        let operator = tokio::task::spawn_blocking(move || {
            inventory_cli(&path, Inventory::Apply, br#"{"version":1}"#)
        });
        let request = requests.recv().await.expect("a request");
        assert_eq!(request.1, Kind::Inventory(Inventory::Apply));
        assert_eq!(request.2, br#"{"version":1}"#);
        request.say("APPLIED live");
        drop(request);
        assert!(operator.await??);
        let path = dir.path().to_owned();
        let refused = tokio::task::spawn_blocking(move || inventory_cli(&path, Inventory::Preview, b"{}"));
        let request = requests.recv().await.expect("a request");
        request.say("FAILED no");
        drop(request);
        assert!(refused.await?.is_err());
        Ok(())
    }
}
