#!/usr/bin/env python3
"""Private, bounded radio handover. Failure to prove release never starts an owner."""
from contextlib import contextmanager
import fcntl
import json
import os
from pathlib import Path
import pwd
import re
import shlex
import stat
import subprocess
import sys
import tempfile
import time
import uuid

LABEL = "org.monofin.zigbee-matter.handover"
DOCKER = "/usr/bin/docker"
DOCKER_PREFIX = []
SYSTEMCTL = "/usr/bin/systemctl"
HERE = Path(__file__).resolve().parent
OWNER = "zigbee-bridge.service"
PILOT = "zigbee-matter-house-pilot"
# Starts the same container at boot; it has no handover label.
BOOT = "zigbee-matter-boot.service"


def docker(*args):
    return [*DOCKER_PREFIX, DOCKER, "--host", "unix:///var/run/docker.sock", *args]


@contextmanager
def owner_identity(plan):
    privileged = os.geteuid() == 0
    if not privileged:
        if (os.geteuid(), os.getegid()) != (plan["uid"], plan["gid"]):
            raise RuntimeError("cannot access another owner's private state")
        yield
        return
    previous_gid, previous_groups = os.getegid(), os.getgroups()
    os.setgroups([])
    os.setegid(plan["gid"])
    os.seteuid(plan["uid"])
    try:
        yield
    finally:
        os.seteuid(0)
        os.setegid(previous_gid)
        os.setgroups(previous_groups)


def run(args, *, timeout=15, **kwargs):
    return subprocess.run(args, check=True, text=True, capture_output=True,
                          timeout=timeout, **kwargs).stdout.strip()


def unit(name):
    output = run([SYSTEMCTL, "show", name,
                  "--property=LoadState,ActiveState,MainPID,User,UnitFileState,ExecStart"])
    result = dict(line.split("=", 1) for line in output.splitlines())
    if not {"LoadState", "ActiveState", "MainPID", "User", "UnitFileState"} <= result.keys():
        raise RuntimeError("systemd did not return complete unit state")
    result["MainPID"] = int(result["MainPID"])
    return result


def save(path, data, uid, gid):
    path = Path(path)
    fd, temp = tempfile.mkstemp(prefix="." + path.name + ".", dir=path.parent)
    try:
        with os.fdopen(fd, "w") as out:
            json.dump(data, out, indent=2)
            out.write("\n")
            out.flush()
            os.fsync(out.fileno())
            os.fchown(out.fileno(), uid, gid)
        os.replace(temp, path)
        directory = os.open(path.parent, os.O_RDONLY | os.O_DIRECTORY)
        try:
            os.fsync(directory)
        finally:
            os.close(directory)
    finally:
        if os.path.exists(temp):
            os.unlink(temp)


def secure_path(path):
    path = Path(path)
    if not path.is_absolute() or path.is_symlink():
        raise RuntimeError("privileged helper/plan must have a direct absolute path")
    for item in (path, *path.parents):
        info = item.lstat()
        if info.st_uid != 0 or info.st_mode & 0o022 or stat.S_ISLNK(info.st_mode):
            raise RuntimeError("privileged helper/plan is not exclusively root-controlled")


def load(path):
    secure_path(path)
    path = Path(path).resolve(strict=True)
    plan = json.loads(path.read_text())
    if plan.get("version") != 1 or not re.fullmatch(r"[a-f0-9]{32}", plan["token"]):
        raise RuntimeError("invalid handover plan")
    if not re.fullmatch(r"sha256:[a-f0-9]{64}", plan["image"]):
        raise RuntimeError("an immutable local image is required")
    for key in ("owner", "unit", "container", "import_container"):
        if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]+", plan[key]):
            raise RuntimeError("invalid unit/container name")
    if len({plan["container"], plan["import_container"]}) != 2:
        raise RuntimeError("container names must be distinct")
    if plan["owner"] == plan["unit"] + ".service":
        raise RuntimeError("owner and pilot must differ")
    source = Path(plan["source"]).resolve(strict=True)
    candidate = Path(plan["candidate"]).resolve(strict=True)
    if source == candidate or source in candidate.parents or candidate in source.parents:
        raise RuntimeError("candidate state must be separate from original state")
    if any("," in plan[key] or "\n" in plan[key] for key in ("source", "candidate", "snapshot", "radio")):
        raise RuntimeError("unsupported path in handover plan")
    if plan.get("rehearsal"):
        if not all(plan[key].startswith("matter-handback-test-")
                   for key in ("owner", "unit", "container", "import_container")):
            raise RuntimeError("rehearsal cannot address production units")
        if not str(Path(plan["radio"]).resolve()).startswith("/dev/pts/"):
            raise RuntimeError("rehearsal requires a pseudo-terminal")
    else:
        if (plan["owner"], plan["unit"], plan["container"], plan["import_container"]) != (
                "zigbee-bridge.service", "zigbee-matter-house-pilot", "zigbee-matter-house-pilot", "zigbee-matter-house-pilot-import"):
            raise RuntimeError("unexpected production owner or container")
        if not plan["radio"].startswith("/dev/serial/by-id/"):
            raise RuntimeError("unexpected production radio")
        account = pwd.getpwuid(plan["uid"])
        if not plan["uid"] or plan["gid"] != account.pw_gid:
            raise RuntimeError("production runtime must have the original unprivileged identity")
        if source != Path(account.pw_dir) / "zigbee-bridge" / "state":
            raise RuntimeError("unexpected original state directory")
        if candidate.name != "instance" or Path(plan["snapshot"]).parent != candidate.parent:
            raise RuntimeError("candidate and snapshot must belong to the same private release")
    return plan


def containers():
    # An unsuccessful inspect is ambiguous (absent, daemon down, permission denied).
    # Only a successful complete list establishes absence.
    output = run(docker("container", "ls", "--all", "--no-trunc",
                        "--format", "{{.ID}} {{.Names}}"))
    result = {}
    for line in output.splitlines():
        identity, name = line.split()
        if not re.fullmatch(r"[a-f0-9]{64}", identity) or name in result:
            raise RuntimeError("invalid Docker container listing")
        result[name] = identity
    return result


def owned_container(plan, name):
    identity = containers().get(name)
    if identity is None:
        return None
    value = json.loads(run(docker("container", "inspect", identity)))
    if len(value) != 1 or value[0]["Id"] != identity:
        raise RuntimeError("Docker identity changed during inspection")
    if (value[0].get("Config", {}).get("Labels") or {}).get(LABEL) != plan["token"]:
        raise RuntimeError("container name is occupied by a different handover")
    return identity


def stop(plan):
    identity = owned_container(plan, plan["container"])
    if identity:
        run(docker("container", "stop", "--time", "15", identity), timeout=22)


def remove_containers(plan):
    for name in (plan["container"], plan["import_container"]):
        identity = owned_container(plan, name)
        if identity:
            # Target the inspected identity, never a name that could be reused.
            run(docker("container", "rm", "--force", identity))
        remaining = containers()
        if name in remaining or (identity and identity in remaining.values()):
            raise RuntimeError("Docker did not confirm container removal")


def radio_holders(plan):
    device = os.stat(plan["radio"])
    if not stat.S_ISCHR(device.st_mode) or device.st_rdev != plan["radio_rdev"]:
        raise RuntimeError("radio is absent or its device identity changed")
    holders = set()
    # This is intentionally read-only: opening a serial port can toggle DTR.
    for process in Path("/proc").iterdir():
        if not process.name.isdecimal():
            continue
        try:
            descriptors = list((process / "fd").iterdir())
        except (FileNotFoundError, ProcessLookupError):
            continue
        for descriptor in descriptors:
            try:
                info = descriptor.stat()
            except (FileNotFoundError, ProcessLookupError):
                continue
            # Permission errors are not evidence that a descriptor is absent.
            if stat.S_ISCHR(info.st_mode) and info.st_rdev == device.st_rdev:
                holders.add(int(process.name))
    return holders


def require_free_radio(plan, *, allow_owner=False):
    owner = unit(plan["owner"])
    if owner["LoadState"] != "loaded":
        raise RuntimeError("original owner unit is unavailable")
    allowed = set()
    if allow_owner and owner["ActiveState"] in ("active", "activating") and owner["MainPID"]:
        allowed.add(owner["MainPID"])
    if radio_holders(plan) - allowed:
        raise RuntimeError("radio is still held by another process; handback refused")
    return owner


def handback(plan):
    # Startup failure can also leave an import container, so check both names.
    remove_containers(plan)
    owner = require_free_radio(plan, allow_owner=True)
    if owner["ActiveState"] == "deactivating":
        raise RuntimeError("original owner is still stopping")
    # Waiting for this job here would deadlock against the current pilot's
    # Conflicts/After ordering. The caller verifies completed handback separately.
    run([SYSTEMCTL, "--no-block", "start", plan["owner"]])
    print("Verified containers absent and radio released; original-owner start requested.", flush=True)


def stopped(plan):
    """ExecStopPost: with manual handback the original owner stays stopped."""
    if plan.get("manual_handback"):
        remove_containers(plan)
        print("Pilot stopped; containers removed. Original owner left stopped: run ./pilot return to restore it.", flush=True)
        return
    handback(plan)


# The bridge logs about 85 MB a day on disk. Eight files of 128 MB keep about
# 12 days, so a bad night can still be read a week later, in 1 GB at most;
# the hourly statistics digest in the state directory keeps the trends.
LOG_OPTS = ("--log-driver", "json-file", "--log-opt", "max-size=128m", "--log-opt", "max-file=8")


def docker_args(plan, name):
    return docker("run", "--pull=never", "--restart=no", "--rm", "--name", name,
            "--label", LABEL + "=" + plan["token"], "--read-only", "--cap-drop", "ALL",
            "--security-opt", "no-new-privileges", "--user", f'{plan["uid"]}:{plan["gid"]}',
            *LOG_OPTS)


def prepare(plan):
    owner = unit(plan["owner"])
    if owner["ActiveState"] not in ("inactive", "failed"):
        raise RuntimeError("original owner has not completed shutdown")
    require_free_radio(plan)
    if (Path(plan["snapshot"]) / "original-state.tar").exists():
        # Restart=on-failure of the same plan: the snapshot and IAS import were
        # done on its first start, and the candidate state is now the live state.
        print("Restart of the same pilot plan: original state already saved; IAS import skipped.", flush=True)
        return
    source = Path(plan["source"])
    # Same lock inode and exclusive/nonblocking discipline as the production CLI.
    # User-owned state is accessed as its owner, even though /proc evidence and
    # systemd handback need root. A directory substitution cannot disclose root files.
    with owner_identity(plan):
        lock = os.open(source / "bridge.lock", os.O_RDONLY | os.O_NOFOLLOW)
    try:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        archive = Path(plan["snapshot"]) / "original-state.tar"
        with owner_identity(plan):
            fd = os.open(archive, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600)
        with os.fdopen(fd, "wb") as out:
            identity = dict(user=plan["uid"], group=plan["gid"], extra_groups=[]) if os.geteuid() == 0 else {}
            subprocess.run(["/usr/bin/tar", "-C", str(source), "-cf", "-", "."],
                           stdout=out, stderr=subprocess.PIPE, check=True, timeout=60,
                           **identity)
            out.flush()
            os.fsync(out.fileno())
        database = source / "ias-zones.redb"
        if not stat.S_ISREG(database.lstat().st_mode):
            raise RuntimeError("IAS source is not a regular file")
        if plan["import_container"] in containers():
            raise RuntimeError("IAS import container name already in use")
        args = docker_args(plan, plan["import_container"]) + [
            "--network", "none", "--mount", f"type=bind,src={database},dst=/source/ias-zones.redb,readonly",
            "--mount", f'type=bind,src={plan["candidate"]},dst=/state']
        if plan.get("rehearsal"):
            entry = "/usr/bin/false" if plan.get("fail_import") else "/usr/bin/true"
            args += ["--entrypoint", entry, plan["image"]]
        else:
            args += [plan["image"], "--import-ias", "/source/ias-zones.redb", "/state"]
        run(args, timeout=60)
        if plan["import_container"] in containers():
            raise RuntimeError("IAS import container remained after completion")
    finally:
        os.close(lock)
    print("Original state saved; IAS reservation import completed without network or radio access.", flush=True)


def runtime_args(plan):
    args = docker_args(plan, plan["container"])
    if plan.get("rehearsal"):
        if plan.get("fail_runtime"):
            return args + ["--network", "none", "--entrypoint", "/usr/bin/false", plan["image"]]
        return args + ["--network", "none", "--entrypoint", "/usr/bin/sleep", plan["image"], "120"]
    return args + ["--network", "host", "--group-add", str(plan["radio_gid"]),
                   "--device", plan["radio"] + ":/dev/zigbee:rw", "--mount",
                   f'type=bind,src={plan["candidate"]},dst=/state', plan["image"], "/state"]


def exec_property(name, *args, root=False):
    # systemd command properties use their own quoting, not shell parsing.
    if any("%" in str(arg) or "$" in str(arg) or "\n" in str(arg) for arg in args):
        raise RuntimeError("unsupported systemd command argument")
    return "--property=" + name + "=" + ("+" if root else "") + " ".join(json.dumps(str(arg)) for arg in args)


def launch(plan, path):
    args = ["/usr/bin/systemd-run", "--collect", "--unit=" + plan["unit"],
            "--uid=" + str(plan["uid"]), "--gid=" + str(plan["gid"]),
            "--property=Type=exec", "--property=UMask=0077",
            "--property=Conflicts=" + plan["owner"], "--property=After=" + plan["owner"],
            "--property=RuntimeMaxSec=" + (str(plan.get("runtime_seconds", 600)) or "infinity" if plan.get("runtime_seconds", 600) else "infinity"),
            "--property=TimeoutStartSec=90s", "--property=TimeoutStopSec=75s",
            exec_property("ExecStartPre", "/usr/bin/python3", "-I", HERE / "pilot-support.py", "prepare", path, root=True),
            exec_property("ExecStop", "/usr/bin/python3", "-I", HERE / "pilot-support.py", "stop", path, root=True),
            exec_property("ExecStopPost", "/usr/bin/python3", "-I", HERE / "pilot-support.py", "stopped", path, root=True)]
    if plan.get("manual_handback") and not plan.get("rehearsal"):
        # A long-running bridge comes back after a crash. A stop through systemd
        # (./pilot start, ./pilot return, shutdown) is never restarted.
        args.append("--property=Restart=on-failure")
    # A zero status means ExecStart succeeded; it is not proof of bridge readiness.
    return run(args + runtime_args(plan), timeout=100)


def wait_return(plan):
    deadline = time.monotonic() + 25
    while time.monotonic() < deadline:
        state = unit(plan["owner"])
        if state["ActiveState"] == "active" and state["MainPID"]:
            holders = radio_holders(plan)
            if holders == {state["MainPID"]}:
                names = containers()
                if plan["container"] not in names and plan["import_container"] not in names:
                    print("Original owner is active and exclusively owns the radio.")
                    return
        time.sleep(0.2)
    raise RuntimeError("handback was requested but exclusive original ownership was not confirmed")


def owner_cli(current):
    """The original coordinator's CLI, from its process or, when stopped, its start script."""
    if current["ActiveState"] == "active" and current["MainPID"]:
        raw = (Path("/proc") / str(current["MainPID"]) / "cmdline").read_bytes()
        return raw.rstrip(b"\0").decode().split("\0")
    match = re.search(r"path=(/[^ ;]+)", current.get("ExecStart", ""))
    if not match:
        raise RuntimeError("original coordinator has no readable start command")
    script = Path(match.group(1))
    info = script.lstat()
    if not stat.S_ISREG(info.st_mode) or info.st_mode & 0o022:
        raise RuntimeError("original start script is not a private regular file")
    lines = [line for line in script.read_text().splitlines() if line.startswith("exec ")]
    if len(lines) != 1:
        raise RuntimeError("original start script must have exactly one exec line")
    return shlex.split(lines[0])[1:]


def base_plan(release):
    """Radio, state and identity of the house network, whichever bridge holds the radio now."""
    current = unit(OWNER)
    # Rollback needs an original owner that can still be started, not one that
    # starts at boot: the new bridge's boot unit replaced that.
    if current["LoadState"] != "loaded" or current["UnitFileState"] == "masked":
        raise RuntimeError("original coordinator unit cannot be started for rollback")
    account = pwd.getpwnam(current["User"])
    args = owner_cli(current)
    if len(args) < 7 or args[1] != "listen" or not args[2].startswith("/dev/serial/by-id/"):
        raise RuntimeError("unexpected production CLI")
    radio = args[2]
    if not os.path.isabs(args[3]):
        raise RuntimeError("production state must use an absolute path")
    source = str(Path(args[3]).resolve(strict=True))
    candidate = release / "instance"
    cfg = json.loads((candidate / "bench.json").read_text())
    def flag(name):
        if args.count(name) != 1:
            raise RuntimeError("missing or ambiguous production option")
        return args[args.index(name) + 1]
    observed = (int(args[4]), int(args[5], 16), list(int(args[6], 16).to_bytes(8, "little")),
                int(flag("--baud")), flag("--flow") == "rtscts", int(flag("--max-children")), int(flag("--tx-power")))
    expected = tuple(cfg[key] for key in ("channel", "pan", "extended_pan", "baud", "hardware_flow", "max_children", "tx_power_dbm"))
    if observed != expected or cfg["port"] != "/dev/zigbee":
        raise RuntimeError("candidate and live radio settings differ")
    device = os.stat(radio)
    plan = dict(version=1, token=uuid.uuid4().hex, owner=OWNER, unit=PILOT, container=PILOT,
                import_container=PILOT + "-import", uid=account.pw_uid, gid=account.pw_gid,
                radio=radio, radio_rdev=device.st_rdev, radio_gid=device.st_gid,
                source=source, candidate=str(candidate), snapshot="")
    return plan, current, cfg


def preflight(release):
    """Validate a start. Nothing is stopped here, so a refusal leaves the running bridge alone."""
    settings = json.loads((release / "pilot-settings.json").read_text())
    image = settings["image"]
    if not re.fullmatch(r"sha256:[a-f0-9]{64}", image):
        raise RuntimeError("pilot-settings.json must name an immutable local image (sha256:...)")
    minutes = settings.get("runtime_minutes", 10)
    if type(minutes) is not int or not 0 <= minutes <= 120:
        raise RuntimeError("runtime_minutes must be 0 (no limit) or a whole number up to 120")
    plan, current, cfg = base_plan(release)
    plan.update(image=image, runtime_seconds=minutes * 60, manual_handback=minutes == 0)
    owner_active = current["ActiveState"] == "active" and current["MainPID"]
    if owner_active:
        if os.geteuid() == 0 and radio_holders(plan) != {current["MainPID"]}:
            raise RuntimeError("original coordinator is not the exclusive radio owner")
        if os.geteuid() != 0:
            own_fds = (Path("/proc") / str(current["MainPID"]) / "fd").iterdir()
            if not any(fd.stat().st_rdev == plan["radio_rdev"] for fd in own_fds):
                raise RuntimeError("original coordinator does not hold the expected radio")
        for name in (PILOT + ".service", BOOT):
            if unit(name)["ActiveState"] not in ("inactive", "failed"):
                raise RuntimeError(f"{name} is active while the original coordinator runs")
        names = containers()
        if any(name in names for name in (plan["container"], plan["import_container"])):
            raise RuntimeError("pilot container name is occupied")
        port = cfg["matter_port"]
        if not isinstance(port, int) or not 1 <= port <= 65535:
            raise RuntimeError("invalid Matter UDP port")
        if run(["/usr/bin/ss", "-Huln", f"sport = :{port}"]):
            raise RuntimeError("configured Matter UDP port is occupied")
    elif current["ActiveState"] not in ("inactive", "failed"):
        raise RuntimeError("original coordinator is changing state; try again")
    # Otherwise the new bridge runs (pilot or boot unit) and start replaces it.
    run(docker("run", "--pull=never", "--rm", "--read-only", "--network", "none",
         "--cap-drop", "ALL", "--security-opt", "no-new-privileges", "--user", f'{plan["uid"]}:{plan["gid"]}',
         "--mount", f'type=bind,src={plan["candidate"]},dst=/state,readonly', image, "--check-config", "/state"), timeout=60)
    return plan, bool(owner_active)


def saved_plan(release):
    """The newest saved plan for this release, from this helper or an earlier installed one."""
    found = []
    for path in Path("/run").glob("zigbee-matter-pilot-*/plans/current-plan.json"):
        try:
            plan = load(path)
        except (OSError, ValueError, KeyError, RuntimeError):
            continue
        if Path(plan["candidate"]).parent == release:
            found.append((path.stat().st_mtime, path, plan))
    return max(found, key=lambda item: item[0])[2] if found else None


def stop_new_bridge(plan, *, returning=False):
    """Stop whichever unit runs the new bridge, leaving the original owner stopped."""
    for name in (BOOT, PILOT + ".service"):
        state = unit(name)
        if state["ActiveState"] not in ("inactive", "failed"):
            run([SYSTEMCTL, "stop", name], timeout=100)
    names = containers()
    if plan["container"] in names or plan["import_container"] in names:
        raise RuntimeError("a bridge container remained after its unit stopped")
    owner = unit(plan["owner"])
    if owner["ActiveState"] not in ("inactive", "failed"):
        if returning:
            return  # a time-limited pilot hands back by itself when stopped
        raise RuntimeError("original coordinator started while the new bridge stopped")
    require_free_radio(plan)


def pilot(action, release):
    release = Path(release).resolve(strict=True)
    if action not in ("check", "start", "return"):
        raise RuntimeError("usage: pilot check|start|return")
    fd = os.open(release / "pilot.lock", os.O_WRONLY | os.O_CREAT | os.O_NOFOLLOW, 0o600)
    if os.geteuid() == 0:
        info = release.stat()
        os.fchown(fd, info.st_uid, info.st_gid)
    with os.fdopen(fd, "w") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        if action == "return":
            # After a reboot only the boot unit runs and no plan survives in /run.
            plan = saved_plan(release) or base_plan(release)[0]
            stop_new_bridge(plan, returning=True)
            handback(plan)
            wait_return(plan)
            return
        plan, owner_active = preflight(release)
        print("Preflight passed: " + ("the original coordinator holds the radio and is replaced."
              if owner_active else "the new bridge is replaced directly, without the original coordinator."), flush=True)
        if action == "check":
            return
        previous = None if owner_active else saved_plan(release)
        if not owner_active:
            stop_new_bridge(plan)
        snapshot = tempfile.mkdtemp(prefix="pretrial.", dir=release)
        os.chown(snapshot, plan["uid"], plan["gid"])
        plan["snapshot"] = snapshot
        plans = HERE / "plans"
        plans.mkdir(mode=0o700, exist_ok=True)
        path = plans / (plan["token"] + ".json")
        save(path, plan, 0, 0)
        save(plans / "current-plan.json", plan, 0, 0)
        load(path)  # Validate the exact durable plan before stopping the old owner.
        try:
            print(launch(plan, path), flush=True)
        except (OSError, RuntimeError, subprocess.SubprocessError):
            if previous is None or previous["image"] == plan["image"]:
                raise
            # The new image would not start: bring back the one that was running.
            run([SYSTEMCTL, "reset-failed", plan["unit"] + ".service"], timeout=15)
            remove_containers(plan)
            plan.update(image=previous["image"], token=uuid.uuid4().hex)
            path = plans / (plan["token"] + ".json")
            save(path, plan, 0, 0)
            save(plans / "current-plan.json", plan, 0, 0)
            print(launch(load(path), path), flush=True)
            raise RuntimeError("the new image did not start; the previous image is running again")
        print((f"Pilot process launched with a {plan['runtime_seconds'] // 60}-minute limit" if plan["runtime_seconds"] else "Pilot process launched with no time limit and manual handback only: ./pilot return restores the original owner") + "; application readiness must be checked separately.")


def main():
    os.umask(0o077)
    check_only = len(sys.argv) == 4 and sys.argv[1:3] == ["pilot", "check"]
    if not check_only:
        if os.geteuid() != 0:
            raise RuntimeError("root is required to prove all radio descriptors are released")
        secure_path(Path(__file__))
    if len(sys.argv) == 4 and sys.argv[1] == "pilot":
        pilot(sys.argv[2], sys.argv[3])
    elif len(sys.argv) == 3 and sys.argv[1] in ("prepare", "stop", "handback", "stopped"):
        globals()[sys.argv[1]](load(sys.argv[2]))
    else:
        raise RuntimeError("invalid handover helper invocation")


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, KeyError, RuntimeError, subprocess.SubprocessError) as error:
        # Do not dump CLI arguments, source manifests or database contents.
        print(f"Handover refused: {type(error).__name__}: {error if not isinstance(error, subprocess.SubprocessError) else 'required command failed or timed out'}", file=sys.stderr)
        sys.exit(1)
