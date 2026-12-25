"""Share links in the app: downloading from the nodes, falling back to the gateway, importing.

Alice (two nodes: her own and bob's) shares a folder through a gateway on localhost. Carol, who is
nobody's friend and has her own node, opens the link with her Ursa:

  - it downloads byte-identical, every piece from the nodes and none through the gateway
  - a link made with --gateway-only downloads byte-identical too, every piece through the gateway
  - importing copies the files into carol's library, folders and all; they still download after
    alice stops the link
  - a passphrase link asks for it; the wrong one is refused
  - a one-use link opens once
  - with one of alice's nodes down, the pieces still arrive
  - a stopped link opens for nobody

  python -I scripts/links-test.py --bin target/debug --work <dir>
"""
import argparse, atexit, hashlib, json, os, re, shutil, subprocess, time, urllib.request

ap = argparse.ArgumentParser()
ap.add_argument("--bin", required=True, help="directory with ursa, ursa-node and ursa-gateway")
ap.add_argument("--work", required=True)
ap.add_argument("--port-base", type=int, default=47430)
args = ap.parse_args()

EXE = ".exe" if os.name == "nt" else ""
BIN = {n: os.path.join(os.path.abspath(args.bin), n + EXE) for n in ["ursa", "ursa-node", "ursa-gateway"]}
work = os.path.abspath(args.work)
shutil.rmtree(work, ignore_errors=True)
os.makedirs(work)
PEOPLE = ["alice", "bob", "carol"]
GATEWAY_PORT = args.port_base + 10
GATEWAY = f"http://localhost:{GATEWAY_PORT}"
t0 = time.time()


def log(msg):
    print(f"[{time.time() - t0:6.1f}s] {msg}", flush=True)


def run(profile, *a, ok=True):
    r = subprocess.run([BIN["ursa"], "--profile", os.path.join(work, "profiles", profile), "--device-name", profile, *a],
                       capture_output=True, text=True, timeout=300, env=dict(os.environ, RUST_LOG="warn"))
    if ok and r.returncode != 0:
        print(r.stdout); print(r.stderr)
        raise SystemExit(f"ursa {profile} {a[0]} failed ({r.returncode})")
    return r


def ursa(profile, *a):
    return run(profile, *a).stdout.strip()


procs = {}


@atexit.register
def stop_all():
    for p in procs.values():
        if p.poll() is None:
            p.kill()


def start(name, cmd, ready):
    path = os.path.join(work, f"{name}.log")
    procs[name] = subprocess.Popen(cmd, stdout=open(path, "w"), stderr=subprocess.STDOUT)
    for _ in range(240):
        m = re.search(ready, open(path, encoding="utf-8", errors="replace").read())
        if m:
            return m.group(0)
        if procs[name].poll() is not None:
            break
        time.sleep(0.25)
    raise SystemExit(f"{name} did not start:\n{open(path).read()}")


def start_node(who):
    d = os.path.join(work, "nodes", who)
    return start(f"node-{who}", [BIN["ursa-node"], "--data-dir", d, "--health-port", "0", "--port",
                                 str(args.port_base + PEOPLE.index(who))], r"ursa-claim:\S+")


def digest(path):
    return hashlib.sha256(open(path, "rb").read()).hexdigest()


def snapshot(root):
    return {os.path.relpath(os.path.join(d, f), root).replace("\\", "/"): digest(os.path.join(d, f))
            for d, _, files in os.walk(root) for f in files}


def pieces(r):
    m = re.search(r"pieces: (\d+) from the nodes, (\d+) through the gateway", r.stderr)
    return int(m.group(1)), int(m.group(2))


for who in PEOPLE:
    claim = start_node(who)
    ursa(who, "create", "--name", who.capitalize())
    ursa(who, "claim", claim, "--label", f"{who}'s secret label")
a, b = ursa("alice", "invite"), ursa("bob", "invite")
ursa("alice", "befriend", b, "--quota-gb", "2")
ursa("bob", "befriend", a, "--quota-gb", "2")
start("gateway", [BIN["ursa-gateway"], "--data-dir", os.path.join(work, "gateway"), "--http-port", str(GATEWAY_PORT),
                  "--public-url", GATEWAY], r"HTTP on")
ursa("alice", "gateway", GATEWAY)
log("three nodes and a gateway; alice's pool is hers and bob's; carol knows neither")

src = os.path.join(work, "src", "Trip")
os.makedirs(os.path.join(src, "Day 1"))
for rel, n in {"notes.txt": 120, "empty": 0, "Day 1/a.jpg": 2_500_000, "Day 1/video.mp4": 12_000_000}.items():
    open(os.path.join(src, rel), "wb").write(os.urandom(n))
before = {f"Trip/{k}": v for k, v in snapshot(src).items()}
ursa("alice", "upload-folder", src)

link = ursa("alice", "share", "Trip")
out = os.path.join(work, "direct")
r = run("carol", "open", link, "--out", out)
assert snapshot(out) == before, snapshot(out)
direct, via = pieces(r)
assert direct > 0 and via == 0, r.stderr
log(f"downloads byte-identical from the nodes ({direct} pieces, none through the gateway)")

saved = "".join(open(os.path.join(work, "gateway", "shares", f)).read() for f in os.listdir(os.path.join(work, "gateway", "shares")))
assert "secret label" not in saved, "a node's private label went to the gateway"
log("the gateway is not told what alice calls her nodes")

# Again into the same folder: nothing is overwritten.
open(os.path.join(out, "Trip", "notes.txt"), "w").write("mine now")
run("carol", "open", link, "--out", out)
assert open(os.path.join(out, "Trip", "notes.txt")).read() == "mine now"
assert digest(os.path.join(out, "Trip", "notes (2).txt")) == before["Trip/notes.txt"]
log("a second download beside the first overwrites nothing")

only = ursa("alice", "share", "Trip", "--gateway-only")
out = os.path.join(work, "gateway-only")
r = run("carol", "open", only, "--out", out)
assert snapshot(out) == before
direct, via = pieces(r)
assert direct == 0 and via > 0, r.stderr
log(f"a gateway-only link downloads byte-identical through the gateway ({via} pieces)")

r = run("carol", "open", link, "--import", "--dir", "From Alice")
assert pieces(r)[1] == 0, r.stderr
tree = json.loads(ursa("carol", "tree"))
got = {f"{i['path']}/{i['name']}" for i in tree["files"]}
assert got == {f"From Alice/{k}" for k in before}, sorted(got)
log("importing puts the files in carol's library, in their folders")

for l in [line.split("\t")[0] for line in ursa("alice", "shares").splitlines()]:
    ursa("alice", "unshare", l)
r = run("carol", "open", link, ok=False)
assert r.returncode != 0, "a stopped link opened"
out = os.path.join(work, "imported")
ursa("carol", "get-folder", "From Alice/Trip", out)
assert snapshot(out) == before
log("a stopped link opens for nobody; what carol imported is hers and still downloads")

locked = ursa("alice", "share", "Trip/notes.txt", "--passphrase", "correct horse", "--uses", "1")
r = run("carol", "open", locked, ok=False)
assert r.returncode != 0 and "needs its passphrase" in r.stderr, r.stderr
r = run("carol", "open", locked, "--passphrase", "wrong horse", ok=False)
assert r.returncode != 0 and "not the link's passphrase" in r.stderr, r.stderr
out = os.path.join(work, "locked")
run("carol", "open", locked, "--passphrase", "correct horse", "--out", out)
assert digest(os.path.join(out, "notes.txt")) == before["Trip/notes.txt"]
r = run("carol", "open", locked, "--passphrase", "correct horse", ok=False)
assert r.returncode != 0 and "has been used" in r.stderr, r.stderr
log("a one-use passphrase link: asks, refuses the wrong one, opens once")

link = ursa("alice", "share", "Trip")
procs["node-bob"].kill()
procs["node-bob"].wait()
out = os.path.join(work, "degraded")
r = run("carol", "open", link, "--out", out)
assert snapshot(out) == before
log(f"with bob's node down it still arrives ({pieces(r)[0]} from the nodes, {pieces(r)[1]} through the gateway)")
log("PASS")
