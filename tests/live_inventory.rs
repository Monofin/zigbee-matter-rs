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
            "firmware_sources": [{"name":"Own","url":dir.path().join("index.json"),"format":"zigbee2mqtt"}],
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
                "descriptor":{"profile":260,"device":770,"version":1,"servers":[0x402],"clients":[25]}}),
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
        self.answered(self.begin(args)?)
    }

    /// Start the CLI against the running bridge.
    fn begin(&self, args: &[&str]) -> Result<Process> {
        Ok(Process(
            Command::new(env!("CARGO_BIN_EXE_zigbee-matter"))
                .args(args)
                .arg(self.path("state"))
                .stdout(fs::File::create(self.path("answer"))?)
                .stderr(fs::File::create(self.path("complaint"))?)
                .spawn()?,
        ))
    }

    /// The frames of one cluster the bridge has sent device `short`.
    fn frames(&self, short: u64, cluster: u64) -> Result<Vec<Vec<u8>>> {
        let ledger = fs::read_to_string(self.path("unicast.jsonl")).unwrap_or_default();
        let mut out = Vec::new();
        for line in ledger.split_inclusive('\n').filter(|l| l.ends_with('\n')) {
            let row: Value = serde_json::from_str(line)?;
            if row["short"] == json!(short) && row["cluster"] == json!(cluster) {
                let hex = row["zcl"].as_str().context("zcl")?;
                out.push((0..hex.len()).step_by(2).map(|i| u8::from_str_radix(&hex[i..i + 2], 16)).collect::<Result<_, _>>()?);
            }
        }
        Ok(out)
    }

    /// What `cli` printed, once it has ended well.
    fn answered(&self, mut cli: Process) -> Result<String> {
        let answer = self.path("answer");
        let status = self.until("the bridge's answer", || Ok(cli.0.try_wait()?));
        let answer = fs::read_to_string(answer)?;
        let status = status.with_context(|| answer.clone())?;
        ensure!(status.success(), "the command failed: {answer}{}", fs::read_to_string(self.path("complaint"))?);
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

/// A device with an OTA client, as the coordinator double lets it speak.
struct Client<'a> {
    bench: &'a Bench,
    sequence: u8,
}

impl Client<'_> {
    const PRODUCT: [u8; 4] = [0x86, 0x12, 11, 0];

    /// Wait for the bridge's Image Notify number `n`.
    fn nudged(&self, n: usize) -> Result<()> {
        self.bench.until("the nudge", || {
            Ok((self.bench.frames(3, 25)?.iter().filter(|f| f[0] == 0x09 && f[2..] == [0, 0, 100]).count() >= n).then_some(()))
        })
    }
    /// Send a request and return the payload of the bridge's answer.
    fn request(&mut self, command: u8, payload: &[&[u8]]) -> Result<Vec<u8>> {
        self.sequence = self.sequence.wrapping_add(1);
        let frame = [&[0x01, self.sequence, command], payload.concat().as_slice()].concat();
        let hex: String = frame.iter().map(|b| format!("{b:02x}")).collect();
        self.bench.radio(&format!("zcl 3 25 {hex}"))?;
        self.bench.until("the bridge's answer to the device", || {
            Ok(self.bench.frames(3, 25)?.into_iter().find(|f| f[0] == 0x19 && f[1] == self.sequence).map(|f| f[3..].to_vec()))
        })
    }
    /// Ask for the next image: the size of the one offered.
    fn query(&mut self, version: u32) -> Result<Option<u32>> {
        let answer = self.request(1, &[&[1], &Self::PRODUCT, &version.to_le_bytes(), &[16, 0]])?;
        Ok(answer.get(9..13).map(|size| u32::from_le_bytes(size.try_into().unwrap())))
    }
}

/// The whole of an update: the image is found in an index and kept, the
/// device is told, takes every byte, and says how it ended.
#[test]
fn firmware_is_found_checked_and_served_while_the_bridge_runs() -> Result<()> {
    use sha2::Digest;
    const OLD: u32 = 0x1002;
    const NEW: u32 = 0x2103;
    let bench = Bench::start()?;
    bench.apply(add_third_sensor())?;
    // One image as Telink devices have it: a maker's element, then padding.
    let content: Vec<u8> = (0..700_u32).map(|i| (i * 7) as u8).collect();
    let mut image = [0x0beef11e_u32.to_le_bytes().as_slice(), &[0, 1, 56, 0, 0, 0], &Client::PRODUCT, &NEW.to_le_bytes(), &[2, 0], &[0; 32]].concat();
    image.extend((56 + 6 + 700 + 2_u32).to_le_bytes());
    image.extend([&[0, 0xf0], 700_u32.to_le_bytes().as_slice(), &content, &[0, 0]].concat());
    let file = bench.path("plug-v2.1.3.ota");
    fs::write(&file, &image)?;
    let listed = |sha512: String| {
        json!([{"fileName":"plug-v2.1.3.ota","fileVersion":NEW,"fileSize":image.len(),"url":file,"imageType":11,
            "manufacturerCode":4742,"sha512":sha512,"otaHeaderString":"","releaseNotes":"Better"}])
        .to_string()
    };
    let mut device = Client { bench: &bench, sequence: 0 };

    // A file that is not the one listed is not kept.
    fs::write(bench.path("index.json"), listed("00".repeat(64)))?;
    let cli = bench.begin(&["--firmware", "fetch", "4"])?;
    device.nudged(1)?;
    ensure!(device.query(OLD)?.is_none(), "nothing is approved");
    ensure!(bench.answered(cli).is_err() && !bench.path("state/firmware").exists());

    let sha512: String = sha2::Sha512::digest(&image).iter().map(|b| format!("{b:02x}")).collect();
    fs::write(bench.path("index.json"), listed(sha512))?;
    let cli = bench.begin(&["--firmware", "fetch", "4"])?;
    device.nudged(2)?;
    ensure!(device.query(OLD)?.is_none(), "finding an image approves nothing");
    let answer = bench.answered(cli)?;
    ensure!(answer.contains("an update") && answer.contains("| Better") && answer.contains("READY plug-v2.1.3.ota"), "{answer}");
    ensure!(device.query(OLD)?.is_none(), "nor does keeping it");
    ensure!(bench.ask(&["--firmware", "status"])?.contains("No update is approved"));

    let cli = bench.begin(&["--firmware", "update", "4", "plug-v2.1.3.ota"])?;
    device.nudged(3)?;
    ensure!(device.query(OLD)?.is_none(), "the bridge first makes sure of the device");
    device.nudged(4)?;
    ensure!(device.query(OLD)? == Some(image.len() as u32));
    let mut got: Vec<u8> = Vec::new();
    while got.len() < image.len() {
        let block = device.request(3, &[&[0], &Client::PRODUCT, &NEW.to_le_bytes(), &(got.len() as u32).to_le_bytes(), &[48]])?;
        ensure!(block[0] == 0 && usize::from(block[13]) == block.len() - 14, "{block:?}");
        got.extend(&block[14..]);
    }
    ensure!(got == image, "every byte arrives as published");
    let end = device.request(6, &[&[0], &Client::PRODUCT, &NEW.to_le_bytes()])?;
    ensure!(end[8..] == [0; 8], "it may restart at once: {end:?}");
    let answer = bench.answered(cli)?;
    ensure!(answer.contains("SENDING") && answer.contains("PROGRESS 100%") && answer.contains("DONE"), "{answer}");
    ensure!(device.query(NEW)?.is_none());

    // What it runs now is what the next check hears, and there is no update.
    let cli = bench.begin(&["--firmware", "check", "4"])?;
    device.nudged(5)?;
    device.query(NEW)?;
    let answer = bench.answered(cli)?;
    ensure!(answer.contains("runs version 0x00002103") && answer.contains("No update found"), "{answer}");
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

/// A battery contact sensor is added while it sleeps. Adding it waits for
/// nothing. A question put to it asleep comes back undelivered and leaves it
/// reachable. The next frame it sends, here a battery level, shows it awake,
/// and the bridge asks for the state it has not reported, until it has it.
#[test]
fn a_sleeping_sensor_is_added_at_once_and_asked_for_its_state_when_it_wakes() -> Result<()> {
    let mut bench = Bench::start()?;
    let interview = [
        json!({"unix_ms":0,"event":"target","ieee":"1122334455660003","short":3,"identity_source":"announcement"}),
        json!({"unix_ms":0,"event":"active_endpoints","sequence":1,"endpoints":[1]}),
        json!({"unix_ms":0,"event":"simple_descriptor","sequence":2,"endpoint":1,
            "descriptor":{"profile":260,"device":1026,"version":0,"servers":[1,0x500],"clients":[]}}),
        json!({"unix_ms":0,"event":"attribute","sequence":3,"endpoint":1,"cluster":0x500,"attribute":1,
            "result":"value","data_type":0x31,"bytes":[0x15,0]}),
        json!({"unix_ms":0,"event":"finished"}),
    ];
    fs::write(bench.path("state/door.jsonl"), interview.map(|row| format!("{row}\n")).concat())?;
    bench.radio("asleep 3")?;
    let answer = bench.apply(json!({"version":1,"add":[{"name":"Door","sources":[
        {"ieee":"1122334455660003","endpoint":1,"kind":"contact","interview":"door.jsonl"}]}]}))?;
    ensure!(answer.contains("APPLIED live: added [4]"), "{answer}");
    ensure!(bench.frames(3, 0x500)?.is_empty(), "nothing is sent to a sensor that has not been heard");

    // The door is closed: no alarm.
    bench.radio("value 3 1 0x500 2 0x19 0000")?;
    bench.radio("zcl 3 1 18010a210020c8")?;
    bench.until("the question", || Ok((!bench.frames(3, 0x500)?.is_empty()).then_some(())))?;
    let lost = bench.frames(3, 0x500)?.len();
    bench.radio("asleep")?;
    bench.until("the question asked again", || {
        bench.radio("zcl 3 1 18010a210020c8")?;
        Ok((bench.frames(3, 0x500)?.len() > lost).then_some(()))
    })?;
    // Once the answer is in, its next frames bring no more questions.
    bench.radio("value 3 1 0x500 2 0x19 0100")?;
    bench.radio("zcl 3 1 18020a210020c7")?;
    bench.radio("2 2200")?;
    bench.until("a later frame", || Ok(fs::read_to_string(bench.path("bridge.log"))?.contains("1122334455660002: receiver on").then_some(())))?;
    let after = bench.stop()?;
    ensure!(bench.frames(3, 0x500)?.iter().all(|f| f[2..] == [0, 2, 0]));
    let state = after["values"].as_array().context("values")?.iter().find(|v| v["endpoint"] == json!(4) && v["cluster"] == json!(0x45));
    ensure!(state.is_some_and(|v| v["value"] == json!(1)), "{after}");
    ensure!(after["unreachable"] == json!([]), "{after}");
    Ok(())
}
