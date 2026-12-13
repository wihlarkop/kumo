"""Run one hosted QA lane with an isolated, measured resource budget."""

import asyncio
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import shutil
import signal
import subprocess
import sys
import threading
import time
import tomllib
import urllib.request

BASE = "45d4afdf5d11292d0f7e0c3f92b67590b7c64e56"
ROOT = Path(__file__).resolve().parents[3]
FIXTURE = Path(__file__).resolve().parent
GIB = 1024**3
MARGIN = GIB // 2
LOG_LIMIT = 512 * 1024
REDIS_IMAGE = "redis:7.4-alpine@sha256:7f7d30b7fdd09467bac58198a1f166dd69789d348d4fe859cccb20e0cf287fbe"
PG_IMAGE = "postgres:17-alpine@sha256:69bacad2d537e24ac7f3e54cf875c3f0c2e8a985a40db3f63d27ab777748cd67"
WHEEL = "https://files.pythonhosted.org/packages/fa/a8/5b41e0da817d64113292ab1f8247140aac61cbf6cfd085d6a0fa77f4984f/websockets-15.0.1-py3-none-any.whl"
WHEEL_SHA = "f7a866fbc1e97b5c617ee4116daaa09b722101d4a3c170c787450ba409f9736f"


class Blocked(Exception):
    pass


def git(*arguments):
    return subprocess.check_output(["git", *arguments], cwd=ROOT, text=True).strip()


def sha(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


class Lane:
    def __init__(self):
        self.name = os.environ["QA_LANE"]
        self.rust = os.environ["QA_RUST"]
        temp = Path(os.environ["RUNNER_TEMP"])
        self.initial_free = shutil.disk_usage(temp).free
        self.minimum_free = self.initial_free
        self.volumes = {temp.stat().st_dev: [temp, self.initial_free, self.initial_free]}
        self.peak_logical = 0
        self.evidence = temp / "release-060-evidence"
        self.evidence.mkdir()
        self.work = temp / "release-060-work"
        self.work.mkdir()
        self.env = os.environ.copy()
        for key in list(self.env):
            if key.endswith("_TOKEN") or key.upper().endswith("_PROXY"):
                self.env.pop(key)
        self.env.update(
            CARGO_HOME=str(self.work / "cargo"),
            RUSTUP_HOME=str(self.work / "rustup"),
            CARGO_TARGET_DIR=str(self.work / "target"),
            CARGO_BUILD_JOBS="2",
            CARGO_INCREMENTAL="0",
            CARGO_PROFILE_DEV_DEBUG="0",
            CARGO_PROFILE_TEST_DEBUG="0",
            CARGO_TERM_COLOR="never",
            CARGO_HTTP_TIMEOUT="30",
            CARGO_NET_RETRY="1",
            TMPDIR=str(self.work),
        )
        self.records = []
        self.deadline = time.monotonic() + 40 * 60

    def register_volume(self, path):
        device = path.stat().st_dev
        if device not in self.volumes:
            free = shutil.disk_usage(path).free
            self.volumes[device] = [path, free, free]
            print(f"additional guarded volume {path}: {free} bytes free")
            if free < 8 * GIB:
                raise Blocked(f"minimum 8 GiB available on {path}")

    def sample(self):
        for record in self.volumes.values():
            path, _, minimum = record
            record[2] = min(minimum, shutil.disk_usage(path).free)
        self.minimum_free = min(row[2] for row in self.volumes.values())
        return self.minimum_free

    def growth(self):
        return sum(initial - minimum for _, initial, minimum in self.volumes.values())

    def logical(self):
        size = 0
        for base in (self.work, self.evidence):
            for directory, _, files in os.walk(base):
                for name in files:
                    try:
                        size += (Path(directory) / name).lstat().st_size
                    except FileNotFoundError:
                        pass
        self.peak_logical = max(self.peak_logical, size)

    def guard(self):
        if self.sample() <= 3 * GIB + MARGIN:
            raise Blocked("protected 3 GiB free-space floor and 512 MiB reserve")
        if max(self.growth(), self.peak_logical) >= 5 * GIB - MARGIN:
            raise Blocked("5 GiB cumulative growth cap and 512 MiB reserve")
        if time.monotonic() >= self.deadline:
            raise Blocked("40-minute command budget within the 45-minute job timeout")

    def run(self, label, command, cwd=ROOT, shown=None, capture=False, tests=0):
        self.logical()
        self.guard()
        shown = shown or " ".join(map(str, command))
        print(f"+ {shown}", flush=True)
        started = time.monotonic()
        log = (self.work if capture else self.evidence) / f"{label}.log"
        count_re = re.compile(rb"test result: (?:ok|FAILED)\. (\d+) passed; (\d+) failed; (\d+) ignored")
        counts = [0, 0, 0]
        written = 0
        stop = None
        with log.open("xb") as output:
            child = subprocess.Popen(command, cwd=cwd, env=self.env, stdout=subprocess.PIPE,
                                     stderr=None if capture else subprocess.STDOUT,
                                     start_new_session=True)

            def collect():
                nonlocal written
                with child.stdout:
                    for line in iter(child.stdout.readline, b""):
                        match = count_re.search(line)
                        if match:
                            for index, count in enumerate(match.groups()):
                                counts[index] += int(count)
                        limit = 16 * LOG_LIMIT if capture else LOG_LIMIT
                        part = line[:max(0, limit - written)]
                        output.write(part)
                        written += len(part)

            reader = threading.Thread(target=collect, daemon=True)
            reader.start()
            last_logical = time.monotonic()
            try:
                while child.poll() is None:
                    if time.monotonic() - last_logical > 15:
                        self.logical()
                        last_logical = time.monotonic()
                    self.guard()
                    time.sleep(0.5)
            except Blocked as error:
                stop = str(error)
                try:
                    os.killpg(child.pid, signal.SIGTERM)
                except ProcessLookupError:
                    pass
                try:
                    child.wait(timeout=3)
                except subprocess.TimeoutExpired:
                    os.killpg(child.pid, signal.SIGKILL)
                    child.wait(timeout=3)
            finally:
                reader.join(timeout=3)
        self.logical()
        try:
            self.guard()
        except Blocked as error:
            stop = stop or str(error)
        record = {
            "label": label, "command": shown, "exit": child.returncode,
            "elapsed_seconds": round(time.monotonic() - started, 2),
            "sampled_minimum_free_bytes": self.minimum_free,
            "counts": dict(zip(("passed", "failed", "ignored"), counts)),
            "stop": stop, "log_sha256": sha(log),
        }
        self.records.append(record)
        if not capture:
            print(log.read_bytes()[-12000:].decode(errors="replace"), flush=True)
        if stop:
            raise Blocked(stop)
        if child.returncode or (tests and (counts[0] < tests or counts[1] or counts[2])):
            raise RuntimeError(f"{label}: exit {child.returncode}, test counts {record['counts']}")
        return log

    def cargo(self, label, *args, **kwargs):
        return self.run(label, ["cargo", "+" + self.rust, *args], **kwargs)

    def retain_lock(self, label, path):
        dest = self.evidence / f"{label}.lock"
        shutil.copyfile(path, dest)
        print(f"{label} lock SHA-256 {sha(dest)}")

    def graph(self, label, cwd, *features, package=None):
        manifest = cwd / "Cargo.toml"
        host = self.host
        options = ["--manifest-path", str(manifest), *features]
        raw = self.cargo(f"{label}-metadata", "metadata", "--locked", "--format-version", "1",
                         "--filter-platform", host, *options, cwd=cwd, capture=True)
        doc = json.loads(raw.read_text())
        active = {node["id"]: node["features"] for node in doc["resolve"]["nodes"]}
        rows = [
            {**{key: p[key] for key in ("name", "version", "source", "rust_version")},
             "features": active[p["id"]]}
            for p in doc["packages"] if p["id"] in active
        ]
        (self.evidence / f"{label}-graph.json").write_text(json.dumps(rows, indent=2))
        def version(record):
            return tuple(map(int, record.split("."))) if record else ()
        elevated = [f'{row["name"]}@{row["version"]} requires Rust {row["rust_version"]}'
                    for row in rows if version(row["rust_version"]) > version(self.rust)]
        print(f"{label}: {len(rows)} resolved packages; higher declared floors: {elevated}")
        settings = ["-p", package] if package else []
        self.cargo(f"{label}-tree", "tree", "--locked", "--target", host, "--depth", "2",
                   *settings, *options, cwd=cwd)


def core_consumer(lane):
    cases = [
        ("fresh-core", []),
        ("fresh-extract", ["derive", "persistence", "jsonpath", "xpath"]),
        ("fresh-storage", ["postgres", "sqlite", "redis-frontier", "cloud"]),
    ]
    failed = []
    for name, features in cases:
        case = lane.work / name
        (case / "src").mkdir(parents=True)
        (case / "Cargo.toml").write_text(
            f'[package]\nname="{name}"\nversion="0.0.0"\nedition="2024"\n'
            'rust-version="1.94"\npublish=false\n[workspace]\n[dependencies]\n'
            f'kumo={{path={json.dumps(str(ROOT))},default-features=false,features={json.dumps(features)}}}\n'
        )
        (case / "src/lib.rs").write_text(
            "pub fn crawler() -> kumo::prelude::CrawlEngine { kumo::prelude::CrawlEngine::builder() }\n"
        )
        try:
            lane.cargo(f"{name}-resolve", "generate-lockfile", cwd=case)
            lane.retain_lock(name, case / "Cargo.lock")
            try:
                lane.graph(name, case)
            except RuntimeError as error:
                # An incompatible dependency may make metadata fail before rustc.
                print(error)
            lane.cargo(f"{name}-check", "check", "--locked", "--lib", "-j", "2", cwd=case)
        except RuntimeError as error:
            failed.append(str(error))
    if failed:
        raise RuntimeError("; ".join(failed))


def derive(lane):
    lock = (ROOT / "Cargo.lock").read_text()
    entries = re.split(r"(?m)(?=^\[\[package\]\])", lock)[1:]
    parsed = [(tomllib.loads(chunk)["package"][0], chunk) for chunk in entries]
    pending = ["kumo-derive"]
    selected = {}
    while pending:
        spec = pending.pop()
        fields = spec.split(" ", 2)
        matches = [(row, chunk) for row, chunk in parsed
                   if row["name"] == fields[0]
                   and (len(fields) < 2 or row["version"] == fields[1])
                   and (len(fields) < 3 or row.get("source") == fields[2][1:-1])]
        if len(matches) != 1:
            raise Blocked(f"canonical derive lock subset is ambiguous for {spec}")
        row, chunk = matches[0]
        if (row["name"], row["version"]) not in selected:
            selected[(row["name"], row["version"])] = chunk.rstrip()
            pending.extend(row.get("dependencies", []))
    failures = []
    for kind in ("locked", "fresh"):
        copy = lane.work / f"derive-{kind}"
        shutil.copytree(ROOT / "kumo-derive", copy)
        if kind == "locked":
            version = tomllib.loads(lock)["version"]
            content = "\n\n".join(selected[key] for key in sorted(selected))
            (copy / "Cargo.lock").write_text(f"version = {version}\n\n{content}\n")
        try:
            if kind == "fresh":
                lane.cargo("derive-fresh-resolve", "generate-lockfile", cwd=copy)
            lane.retain_lock(f"derive-{kind}", copy / "Cargo.lock")
            for path in sorted((copy / "src").rglob("*.rs")):
                relative = path.relative_to(copy)
                assert sha(path) == sha(ROOT / "kumo-derive" / relative)
                print(f"derive source {relative} {sha(path)}")
            assert sha(copy / "Cargo.toml") == sha(ROOT / "kumo-derive/Cargo.toml")
            lane.graph(f"derive-{kind}", copy)
            lane.cargo(f"derive-{kind}-build", "build", "--locked", "--lib", "-j", "2", cwd=copy)
        except RuntimeError as error:
            failures.append(str(error))
    if failures:
        raise RuntimeError("; ".join(failures))


def services(lane):
    docker_dir = lane.run("docker-storage", ["docker", "info", "--format", "{{.DockerRootDir}}"])
    path = Path(docker_dir.read_text().strip())
    lane.register_volume(path)
    for name, image in (("redis", REDIS_IMAGE), ("postgres", PG_IMAGE)):
        lane.run(f"{name}-pull", ["docker", "pull", image])
    lane.run("redis-start", ["docker", "run", "-d", "--name", "kumo-qa-redis", "-p",
                            "127.0.0.1::6379", REDIS_IMAGE, "redis-server", "--requirepass",
                            "kumo-runner-only"], shown=f"start isolated {REDIS_IMAGE}")
    lane.run("postgres-start", ["docker", "run", "-d", "--name", "kumo-qa-postgres", "-p",
                               "127.0.0.1::5432", "-e", "POSTGRES_PASSWORD=kumo-runner-only",
                               "-e", "POSTGRES_DB=kumo_qa", PG_IMAGE],
             shown=f"start isolated {PG_IMAGE}")
    for name, port in (("redis", "6379"), ("postgres", "5432")):
        mapping = lane.run(f"{name}-port", ["docker", "port", f"kumo-qa-{name}", port])
        bind, actual = mapping.read_text().strip().split(":")
        assert bind == "127.0.0.1" and actual.isdecimal()
        lane.env[f"QA_{name.upper()}_PORT"] = actual
    probes = [
        ["docker", "exec", "kumo-qa-redis", "redis-cli", "-a", "kumo-runner-only", "PING"],
        ["docker", "exec", "kumo-qa-postgres", "pg_isready", "-h", "127.0.0.1", "-d", "kumo_qa"],
    ]
    for name, command in zip(("redis", "postgres"), probes):
        for _ in range(40):
            lane.guard()
            ready = subprocess.run(command, capture_output=True, timeout=3)
            if ready.returncode == 0:
                break
            time.sleep(0.5)
        else:
            raise Blocked(f"{name} did not become ready")
    lane.run("redis-version", ["docker", "exec", "kumo-qa-redis", "redis-server", "--version"])
    lane.run("postgres-version", ["docker", "exec", "kumo-qa-postgres", "postgres", "--version"])


def fixture(lane, topic, tests):
    shutil.copyfile(ROOT / "Cargo.lock", FIXTURE / "Cargo.lock")
    # Seed from the canonical versions. Cargo can add the isolated fixture root.
    lane.cargo(f"{topic}-resolve", "metadata", "--format-version", "1", "--features", topic,
               "--filter-platform", lane.host, cwd=FIXTURE, capture=True)
    lane.retain_lock(topic, FIXTURE / "Cargo.lock")
    lane.graph(topic, FIXTURE, "--features", topic)
    lane.cargo(f"{topic}-test", "test", "--locked", "--features", topic, "--test", topic, "-j", "2",
               "--", "--test-threads=1", "--nocapture", cwd=FIXTURE, tests=tests)


def browser(lane):
    chrome = shutil.which("google-chrome") or shutil.which("chromium")
    if not chrome:
        raise Blocked("standard runner lacks installed Chrome or Chromium")
    lane.run("chrome-version", [chrome, "--version"])
    request = urllib.request.Request(WHEEL, headers={"User-Agent": "Kumo hosted browser QA"})
    with urllib.request.urlopen(request, timeout=15) as response:
        wheel = response.read(250_001)
    if hashlib.sha256(wheel).hexdigest() != WHEEL_SHA:
        raise Blocked("protocol relay wheel digest mismatch")
    wheel_path = lane.work / WHEEL.rsplit("/", 1)[1]
    wheel_path.write_bytes(wheel)
    package = lane.work / "relay"
    lane.run("relay-dependency", [sys.executable, "-m", "pip", "install", "--no-deps", "--no-index",
                                 "--target", str(package), str(wheel_path)])
    launcher = lane.work / "chrome-relay"
    launcher.write_text(f'#!/bin/sh\nexec "{sys.executable}" "{Path(__file__).resolve()}" --relay "$@"\n')
    launcher.chmod(0o700)
    lane.env.update(QA_CHROME=chrome, QA_LAUNCHER=str(launcher), PYTHONPATH=str(package))
    fixture(lane, "browser", 3)


def main():
    lane = Lane()
    result = "FAIL"
    detail = None
    try:
        assert git("rev-parse", "HEAD") == os.environ["QA_HEAD"]
        assert os.environ["QA_BASE"] == BASE
        assert git("merge-base", BASE, "HEAD") == BASE
        assert not git("status", "--porcelain")
        paths = git("diff", "--name-only", BASE, "HEAD").splitlines()
        assert paths and all(p == ".github/workflows/release-qa.yml" or
                             p.startswith(".github/qa/release-060/") for p in paths)
        assert platform.machine() == os.environ["QA_ARCH"]
        lane.register_volume(ROOT)
        print(f"head={git('rev-parse', 'HEAD')} base={BASE} paths={paths}")
        print(f"host={platform.platform()} arch={platform.machine()} runner={os.getenv('ImageOS')}"
              f" image={os.getenv('ImageVersion')} start_free={lane.initial_free}")
        for path in sorted(FIXTURE.rglob("*")):
            if path.is_file():
                print(f"fixture {path.relative_to(ROOT)} {sha(path)}")
        if lane.initial_free < 8 * GIB:
            raise Blocked("minimum 8 GiB available storage at start")
        lane.retain_lock("canonical", ROOT / "Cargo.lock")
        lane.run("toolchain", ["rustup", "toolchain", "install", lane.rust, "--profile", "minimal"])
        compiler = lane.run("rustc", ["rustc", "+" + lane.rust, "-Vv"]).read_text()
        assert f"release: {lane.rust}\n" in compiler
        lane.host = next(line.split()[1] for line in compiler.splitlines() if line.startswith("host: "))
        lane.cargo("cargo", "--version")
        if lane.name == "core-locked":
            lane.graph("core-locked", ROOT, "--no-default-features", package="kumo")
            lane.cargo("core-locked", "check", "--locked", "-p", "kumo", "--lib", "--no-default-features", "-j", "2")
        elif lane.name == "core-consumer":
            core_consumer(lane)
        elif lane.name == "derive":
            derive(lane)
        elif lane.name == "stealth":
            if not shutil.which("nasm"):
                lane.run("apt-index", ["sudo", "apt-get", "-q", "update"])
                lane.run("nasm-install", ["sudo", "apt-get", "-qy", "install", "--no-install-recommends", "nasm"])
            for tool in ("cmake", "nasm"):
                lane.run(tool, [tool, "--version"])
            lane.graph("stealth-browser", ROOT, "--features", "stealth,browser", package="kumo")
            lane.cargo("stealth-test", "test", "--locked", "-p", "kumo", "--lib", "--features",
                       "stealth,browser", "-j", "2", "fetch::stealth_http::tests::stealth_profiles_map_to_expected_wreq_emulations",
                       "--", "--exact", tests=1)
        elif lane.name.startswith("mac-"):
            lane.run("macos-version", ["sw_vers"])
            lane.cargo("mac-smoke", "test", "--locked", "-p", "kumo", "--features", "persistence",
                       "--test", "engine_stream", "--test", "frontier_file", "--test", "stats_checkpoint",
                       "-j", "2", "--", "--test-threads=1", tests=23)
        elif lane.name == "backend":
            services(lane)
            ack = re.search(r'const ACK_SCRIPT: &str = r#"(.+?)"#;',
                            (ROOT / "src/frontier/redis_frontier.rs").read_text(), re.S)
            assert ack is not None
            lane.env.update(QA_ACK_DIGEST=hashlib.sha1(ack[1].encode()).hexdigest(),
                            QA_RUNNER_SCRIPT=str(Path(__file__).resolve()))
            fixture(lane, "backend", 9)
        elif lane.name == "browser":
            browser(lane)
        else:
            raise ValueError(lane.name)
        assert not git("diff", "--name-only", "HEAD")
        result = "PASS"
    except Blocked as error:
        result, detail = "BLOCKED", str(error)
    except (RuntimeError, OSError, AssertionError) as error:
        detail = str(error) or "provenance assertion failed"
    finally:
        lane.sample()
        summary = {
            "lane": lane.name, "result": result, "detail": detail,
            "head": os.getenv("QA_HEAD"), "base": BASE, "platform": platform.platform(),
            "initial_free_bytes": lane.initial_free, "minimum_free_bytes": lane.minimum_free,
            "maximum_sampled_growth_bytes": lane.growth(),
            "volumes": [{"path": str(path), "initial": initial, "minimum": minimum}
                        for path, initial, minimum in lane.volumes.values()],
            "peak_isolated_logical_bytes": lane.peak_logical, "commands": lane.records,
        }
        (lane.evidence / "summary.json").write_text(json.dumps(summary, indent=2))
        msg = f"{lane.name}: {result}. {detail or ''} Min free {lane.minimum_free}; " \
              f"volume growth {lane.growth()}; " \
              f"isolated logical peak {lane.peak_logical} bytes."
        print(msg)
        with open(os.environ["GITHUB_STEP_SUMMARY"], "a") as output:
            output.write(msg + "\n")
    return 0 if result == "PASS" else 75 if result == "BLOCKED" else 1


async def relay(args):
    from websockets.asyncio.client import connect
    from websockets.asyncio.server import serve

    state = Path(os.environ["QA_CDP_STATE"])
    mode = os.environ["QA_CDP_MODE"]
    args = [f"--user-data-dir={state / 'profile'}" if arg.startswith("--user-data-dir=") else arg
            for arg in args]
    # The wrapper belongs to Chromiumoxide. Its abrupt exit must not orphan
    # the real child on this Linux-only fixture lane.
    def on_parent_exit():
        import ctypes
        if ctypes.CDLL(None).prctl(1, signal.SIGTERM, 0, 0, 0) != 0:
            os._exit(1)

    chrome = await asyncio.create_subprocess_exec(
        os.environ["QA_CHROME"], *args, preexec_fn=on_parent_exit, stderr=asyncio.subprocess.PIPE,
        stdout=asyncio.subprocess.DEVNULL,
    )
    try:
        while line := await asyncio.wait_for(chrome.stderr.readline(), 10):
            if b"DevTools listening on " in line:
                remote = line.split(b"DevTools listening on ", 1)[1].strip().decode()
                break
        else:
            raise RuntimeError("Chrome did not expose loopback CDP")
        assert remote.startswith("ws://127.0.0.1:")
        later = set()

        async def drain():
            while await chrome.stderr.readline():
                pass

        stderr_task = asyncio.create_task(drain())

        async def bridge(client):
            commands = {}
            creations = 0
            close_fault = False

            async with connect(remote, max_size=4 * 1024 * 1024) as upstream:
                async def from_client():
                    nonlocal creations, close_fault
                    async for text in client:
                        message = json.loads(text)
                        method = message.get("method")
                        if method == "Target.createTarget":
                            creations += 1
                            (state / f"create-{creations}").touch()
                            if creations == 2 and not (state / "close-page").exists():
                                (state / "create-before-close").touch()
                            if creations == 1 and mode in {"late", "uncertain"}:
                                commands[message["id"]] = True
                        if method in {"Page.close", "Target.closeTarget"}:
                            (state / "close-page").touch()
                            if mode == "close-error" and not close_fault:
                                close_fault = True
                                error = {"id": message["id"], "error": {"code": -32000, "message": "QA close failed"}}
                                if "sessionId" in message:
                                    error["sessionId"] = message["sessionId"]
                                await client.send(json.dumps(error))
                                (state / "close-rejected").touch()
                                continue
                        if method == "Browser.close":
                            (state / "close-browser").touch()
                        await upstream.send(text)

                async def release(text):
                    while not (state / "release-create").exists():
                        await asyncio.sleep(0.025)
                    await client.send(text)

                async def from_chrome():
                    async for text in upstream:
                        response = json.loads(text)
                        if commands.pop(response.get("id"), False):
                            (state / "held-create").touch()
                            if mode == "late":
                                task = asyncio.create_task(release(text))
                                later.add(task)
                            continue
                        await client.send(text)

                tasks = [asyncio.create_task(from_client()), asyncio.create_task(from_chrome())]
                _, pending = await asyncio.wait(tasks, return_when=asyncio.FIRST_COMPLETED)
                for task in pending:
                    task.cancel()
                await asyncio.gather(*tasks, return_exceptions=True)

        async with serve(bridge, "127.0.0.1", 0, max_size=4 * 1024 * 1024) as server:
            port = server.sockets[0].getsockname()[1]
            print(f"DevTools listening on ws://127.0.0.1:{port}/devtools/browser/qa", file=sys.stderr, flush=True)
            await chrome.wait()
        for task in later:
            task.cancel()
        stderr_task.cancel()
    finally:
        if chrome.returncode is None:
            chrome.terminate()
            await chrome.wait()


async def redis_ack_fault(state, upstream_port, digest):
    async def frame(reader):
        line = await reader.readline()
        if not line:
            return b"", None
        if len(line) > 65536:
            raise ValueError("oversized RESP header")
        kind = line[:1]
        if kind in (b"$", b"!", b"="):
            size = int(line[1:])
            if size == -1:
                return line, None
            if not 0 <= size <= 256 * 1024:
                raise ValueError("oversized RESP field")
            data = await reader.readexactly(size + 2)
            return line + data, data[:-2]
        if kind in (b"*", b"%", b"~", b">"):
            count = int(line[1:])
            if count == -1:
                return line, None
            if not 0 <= count <= 512:
                raise ValueError("oversized RESP aggregate")
            if kind == b"%":
                count *= 2
            contents = [await frame(reader) for _ in range(count)]
            return line + b"".join(raw for raw, _ in contents), [item for _, item in contents]
        if kind not in (b"+", b"-", b":", b"_", b"#", b",", b"("):
            raise ValueError("unexpected RESP frame")
        return line, line[1:-2]

    async def relay_client(client_read, client_write):
        upstream_read, upstream_write = await asyncio.open_connection("127.0.0.1", upstream_port)
        try:
            while True:
                request, parts = await asyncio.wait_for(frame(client_read), 10)
                if not request:
                    return
                upstream_write.write(request)
                await upstream_write.drain()
                response, _ = await asyncio.wait_for(frame(upstream_read), 5)
                if (isinstance(parts, list) and len(parts) > 1 and
                        parts[0].upper() == b"EVALSHA" and parts[1] == digest):
                    with (state / "attempts").open("ab") as evidence:
                        evidence.write(response)
                    # Redis actually replied before the loopback relay lost the reply.
                    return
                client_write.write(response)
                await client_write.drain()
        finally:
            upstream_write.close()
            client_write.close()

    async with await asyncio.start_server(relay_client, "127.0.0.1", 0) as server:
        (state / "port").write_text(str(server.sockets[0].getsockname()[1]))
        await server.serve_forever()


if __name__ == "__main__":
    if sys.argv[1:2] == ["--relay"]:
        asyncio.run(relay(sys.argv[2:]))
    elif sys.argv[1:2] == ["--redis-ack-fault"]:
        asyncio.run(redis_ack_fault(Path(sys.argv[2]), int(os.environ["QA_REDIS_PORT"]),
                                   os.environ["QA_ACK_DIGEST"].encode()))
    else:
        raise SystemExit(main())
