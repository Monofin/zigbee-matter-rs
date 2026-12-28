//! The bridge binary against the serial coordinator double
//! (`qualification/ember_pty.py`): no radio and no Matter controller.
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

/// How long the test waits for something that takes the bridge well under a
/// second before it calls it stuck.
const STUCK: Duration = Duration::from_secs(20);

/// Killed with the test, so a failure leaves nothing running.
struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn until<T>(what: &str, mut ready: impl FnMut() -> Result<Option<T>>) -> Result<T> {
    let start = Instant::now();
    loop {
        if let Some(value) = ready()? {
            return Ok(value);
        }
        ensure!(start.elapsed() < STUCK, "gave up waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

struct Bench {
    _bridge: Process,
    _radio: Process,
    dir: tempfile::TempDir,
}

impl Bench {
    /// Two temperature sensors on endpoints 2 and 3, and the interview record
    /// of a third that is not bridged yet.
    fn start() -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let suite = Path::new(env!("CARGO_MANIFEST_DIR")).join("qualification/ember_pty.py");
        let radio = Process(
            Command::new("python3")
                .arg("-u")
                .arg(suite)
                .arg(dir.path())
                .stderr(fs::File::create(dir.path().join("radio.log"))?)
                .spawn()?,
        );
        until("the coordinator double", || Ok(dir.path().join("reports").exists().then_some(())))?;
        let state = dir.path().join("state");
        fs::create_dir(&state)?;
        fs::set_permissions(&state, fs::Permissions::from_mode(0o700))?;
        let port = std::net::UdpSocket::bind("[::]:0")?.local_addr()?.port();
        let manifest = json!({
            "port": fs::read_to_string(dir.path().join("tty"))?, "baud": 115200, "hardware_flow": false,
            "channel": 20, "pan": 0x1234, "extended_pan": [1,2,3,4,5,6,7,8],
            "instance_id": "0123456789abcdef0123456789abcdef", "matter_port": port,
            "passcode": 20202021, "discriminator": 1234, "freshness_seconds": 30,
            "sources": [
                {"ieee":"1122334455660001","endpoint":1,"matter_endpoint":2,"kind":"temperature"},
                {"ieee":"1122334455660002","endpoint":1,"matter_endpoint":3,"kind":"temperature"}],
        });
        let path = state.join("bench.json");
        fs::write(&path, serde_json::to_vec(&manifest)?)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        let interview = [
            json!({"unix_ms":0,"event":"target","ieee":"1122334455660003","short":3,"identity_source":"device_reply"}),
            json!({"unix_ms":0,"event":"active_endpoints","sequence":1,"endpoints":[1]}),
            json!({"unix_ms":0,"event":"simple_descriptor","sequence":2,"endpoint":1,
                "descriptor":{"profile":260,"device":770,"version":1,"servers":[0x402],"clients":[]}}),
            json!({"unix_ms":0,"event":"finished"}),
        ];
        fs::write(state.join("new.jsonl"), interview.map(|row| format!("{row}\n")).concat())?;
        let bridge = Process(
            Command::new(env!("CARGO_BIN_EXE_zigbee-matter"))
                .arg(&state)
                .stdout(Stdio::null())
                .stderr(fs::File::create(dir.path().join("bridge.log"))?)
                .spawn()?,
        );
        let bench = Self { _bridge: bridge, _radio: radio, dir };
        bench.logged("Live pairing:")?;
        Ok(bench)
    }

    /// `until`, with what the bridge and the double said if it gives up.
    fn until<T>(&self, what: &str, ready: impl FnMut() -> Result<Option<T>>) -> Result<T> {
        until(what, ready).with_context(|| {
            let log = |name| fs::read_to_string(self.path(name)).unwrap_or_default();
            format!("bridge:\n{}radio:\n{}", log("bridge.log"), log("radio.log"))
        })
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn logged(&self, text: &str) -> Result<()> {
        self.until(text, || Ok(fs::read_to_string(self.path("bridge.log"))?.contains(text).then_some(())))
    }

    /// Have the coordinator double do something: see its command list.
    fn radio(&self, line: &str) -> Result<()> {
        writeln!(fs::OpenOptions::new().write(true).open(self.path("reports"))?, "{line}")?;
        Ok(())
    }

    /// The table questions routers were asked: (router, ZDO cluster).
    fn questions(&self) -> Result<Vec<(u64, u64)>> {
        let ledger = fs::read_to_string(self.path("tables.jsonl")).unwrap_or_default();
        ledger
            .lines()
            .map(|line| {
                let row: Value = serde_json::from_str(line)?;
                Ok((row["short"].as_u64().context("short")?, row["cluster"].as_u64().context("cluster")?))
            })
            .collect()
    }

    /// Apply `plan` through the running bridge and return what it answered.
    fn apply(&self, plan: Value) -> Result<String> {
        fs::write(self.path("plan.json"), serde_json::to_vec(&plan)?)?;
        let answer = self.path("answer");
        let mut cli = Process(
            Command::new(env!("CARGO_BIN_EXE_zigbee-matter"))
                .arg("--inventory-apply")
                .arg(self.path("plan.json"))
                .arg(self.path("state"))
                .stdout(fs::File::create(&answer)?)
                .stderr(Stdio::null())
                .spawn()?,
        );
        let status = self.until("the inventory change", || Ok(cli.0.try_wait()?));
        let answer = fs::read_to_string(answer)?;
        let status = status.with_context(|| answer.clone())?;
        ensure!(status.success(), "the change failed: {answer}");
        Ok(answer)
    }
}

fn add_third_sensor() -> Value {
    json!({"version":1,"add":[{"name":"New sensor","sources":[
        {"ieee":"1122334455660003","endpoint":1,"kind":"temperature","interview":"new.jsonl"}]}]})
}

/// Router 1 takes a table question and its answer never comes. The bridge
/// has no time limit for one, so the question stays open; a newly paired
/// device joins the bridge all the same.
#[test]
fn a_device_is_added_while_a_router_question_is_unanswered() -> Result<()> {
    let bench = Bench::start()?;
    bench.radio("silence-tables 1")?;
    bench.radio("route 1")?;
    bench.radio("route 2")?;
    // Device 2 now reaches the coordinator through router 1.
    bench.radio("route 2 1")?;
    bench.until("the table question", || Ok((!bench.questions()?.is_empty()).then_some(())))?;
    let answer = bench.apply(add_third_sensor())?;
    ensure!(answer.contains("APPLIED live: added [4]"), "{answer}");

    // The change did not disturb the questions: the next one is still asked,
    // and its answer still leads to the router's routing table.
    bench.radio("silence-tables")?;
    bench.radio("route 1 2")?;
    bench.until("the next router's tables", || {
        Ok((bench.questions()? == [(1, 0x31), (2, 0x31), (2, 0x32)]).then_some(()))
    })
}
