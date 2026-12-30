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
    bridge: Process,
    _radio: Process,
    dir: tempfile::TempDir,
}

impl Bench {
    /// Two temperature sensors on endpoints 2 and 3, and the interview record
    /// of a third that is not bridged yet.
    fn start() -> Result<Self> {
        Self::start_with(None)
    }

    /// `start`, with what the bridge saved when it last stopped and the
    /// devices that have since gone.
    fn start_with(saved: Option<(Value, &str)>) -> Result<Self> {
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
        if let Some((cache, absent)) = saved {
            fs::write(state.join("state-cache.json"), serde_json::to_vec(&cache)?)?;
            writeln!(fs::OpenOptions::new().write(true).open(dir.path().join("reports"))?, "absent {absent}")?;
        }
        let bridge = Process(
            Command::new(env!("CARGO_BIN_EXE_zigbee-matter"))
                .arg(&state)
                .stdout(Stdio::null())
                .stderr(fs::File::create(dir.path().join("bridge.log"))?)
                .spawn()?,
        );
        let bench = Self { bridge, _radio: radio, dir };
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

    /// Stop the bridge in an orderly way and return what it saved.
    fn stop(&mut self) -> Result<Value> {
        ensure!(Command::new("kill").arg(self.bridge.0.id().to_string()).status()?.success());
        until("the bridge to stop", || Ok(self.bridge.0.try_wait()?))?;
        Ok(serde_json::from_slice(&fs::read(self.path("state/state-cache.json"))?)?)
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
        let plan = self.path("plan.json");
        self.ask(&["--inventory-apply", plan.to_str().context("path")?])
    }

    /// Run the CLI against the running bridge and return what it answered.
    fn ask(&self, args: &[&str]) -> Result<String> {
        let answer = self.path("answer");
        let mut cli = Process(
            Command::new(env!("CARGO_BIN_EXE_zigbee-matter"))
                .args(args)
                .arg(self.path("state"))
                .stdout(fs::File::create(&answer)?)
                .stderr(Stdio::null())
                .spawn()?,
        );
        let status = self.until("the bridge's answer", || Ok(cli.0.try_wait()?));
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

/// The running bridge reads a device's binding table and adds the row that
/// sends it the device's reports, once: asking again changes nothing.
#[test]
fn a_binding_is_read_and_added_while_the_bridge_runs() -> Result<()> {
    let bench = Bench::start()?;
    bench.apply(add_third_sensor())?;
    ensure!(bench.ask(&["--config", "bindings", "4"])?.trim() == "TABLE 0 binding(s)");
    let answer = bench.ask(&["--config", "bind", "4", "0x0402"])?;
    ensure!(answer.contains("ACCEPTED") && answer.contains(r#""bridge":true"#) && answer.contains("CONFIRMED"), "{answer}");
    let answer = bench.ask(&["--config", "bind", "1122334455660003", "1026"])?;
    ensure!(answer.contains("nothing was changed"), "{answer}");
    let ledger = fs::read_to_string(bench.path("bindings.jsonl"))?;
    ensure!(ledger.lines().filter(|l| l.contains(r#""cluster": 33"#)).count() == 1, "{ledger}");
    ensure!(bench.ask(&["--config", "bind", "4", "0x0702"]).is_err(), "the sensor has no Metering server");
    Ok(())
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

/// A device that was unreachable when the bridge stopped and is still gone
/// when it starts has no address to ask it at. It stays unreachable, and
/// comes back with its first frame.
#[test]
fn a_device_missing_at_the_start_stays_unreachable_until_it_is_heard() -> Result<()> {
    let now: u64 = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_millis().try_into()?;
    let lost = json!([{"ieee":"1122334455660002","endpoint":3,"unix_ms":now - 60_000}]);
    let saved = json!({
        "version":1, "written_unix_ms":now - 1000,
        "values":[{"ieee":"1122334455660002","endpoint":3,"cluster":0x402,"attribute":0,"value":2100,"unix_ms":now - 600_000}],
        "active":[{"ieee":"1122334455660002","endpoint":3,"unix_ms":now - 600_000}],
        "unreachable":lost, "listening":["1122334455660002"],
    });
    let gone = |saved: &Value| saved["unreachable"].as_array().map(|all| all.iter().map(|e| e["endpoint"].clone()).collect::<Vec<_>>());
    let mut bench = Bench::start_with(Some((saved.clone(), "2")))?;
    bench.logged("Peer 1122334455660002 was unreachable before the restart")?;
    bench.logged("Peer 1122334455660001: receiver on when idle")?;
    let after = bench.stop()?;
    ensure!(gone(&after) == Some(vec![json!(3)]), "{after}");
    ensure!(after["listening"] == json!(["1122334455660001", "1122334455660002"]), "{after}");

    let mut bench = Bench::start_with(Some((saved, "2")))?;
    bench.radio("absent")?;
    bench.radio("2 2200")?;
    bench.until("the reading", || Ok(fs::read_to_string(bench.path("bridge.log"))?.contains("1122334455660002: receiver on").then_some(())))?;
    let after = bench.stop()?;
    ensure!(gone(&after) == Some(vec![]), "{after}");
    Ok(())
}
