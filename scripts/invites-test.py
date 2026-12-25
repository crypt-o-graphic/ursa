"""Album invite links, for people who are not friends; and importing without duplicates.

Nobody here is anybody's friend. Each has their own node.

  - bob asks with alice's link: nothing until she says yes; then he is in, and downloads her
    files byte-identical
  - a link that lets people in by itself, once: carol is in without a yes, dave comes too late
  - bob adds a file; alice and carol, who don't know him, download it byte-identical
  - importing skips what the library has: imported before, uploaded separately under another
    name, twice in the album, or one's own file come back
  - bob is taken out: his link does not let him back in, not even by asking
  - a stopped link lets nobody ask

  python -I scripts/invites-test.py --bin target/debug --work <dir>
"""
import argparse, atexit, hashlib, json, os, re, shutil, subprocess, time
from concurrent.futures import ThreadPoolExecutor

ap = argparse.ArgumentParser()
ap.add_argument("--bin", required=True, help="directory with ursa and ursa-node")
ap.add_argument("--work", required=True)
ap.add_argument("--port-base", type=int, default=47730)
args = ap.parse_args()

EXE = ".exe" if os.name == "nt" else ""
BIN = {n: os.path.join(os.path.abspath(args.bin), n + EXE) for n in ["ursa", "ursa-node"]}
work = os.path.abspath(args.work)
shutil.rmtree(work, ignore_errors=True)
os.makedirs(work)
PEOPLE = ["alice", "bob", "carol", "dave"]
t0 = time.time()
procs = {}


def log(msg):
    print(f"[{time.time() - t0:6.1f}s] {msg}", flush=True)


def run(who, *a, ok=True):
    r = subprocess.run([BIN["ursa"], "--profile", os.path.join(work, "profiles", who), "--device-name", who, *a],
                       capture_output=True, text=True, timeout=300, env=dict(os.environ, RUST_LOG="warn"))
    if ok and r.returncode != 0:
        print(r.stdout); print(r.stderr)
        raise SystemExit(f"ursa {who} {a} failed ({r.returncode})")
    return r


def ursa(who, *a):
    return run(who, *a).stdout.strip()


def album(who, *a):
    return ursa(who, "album", *a)


@atexit.register
def stop_all():
    for p in procs.values():
        if p.poll() is None:
            p.kill()


def start_node(who):
    path = os.path.join(work, f"node-{who}.log")
    procs[who] = subprocess.Popen(
        [BIN["ursa-node"], "--data-dir", os.path.join(work, "nodes", who), "--health-port", "0", "--port",
         str(args.port_base + PEOPLE.index(who))], stdout=open(path, "w"), stderr=subprocess.STDOUT)
    for _ in range(240):
        m = re.search(r"ursa-claim:\S+|claimed; new devices", open(path, encoding="utf-8", errors="replace").read())
        if m:
            return m.group(0)
        time.sleep(0.25)
    raise SystemExit(f"node {who} did not start:\n{open(path).read()}")


def digest(path):
    return hashlib.sha256(open(path, "rb").read()).hexdigest()


def fetch(who, aid, label):
    """Everything in an album as `who` downloads it: {name: digest}."""
    out = os.path.join(work, "out", f"{who}-{label}")
    album(who, "get", aid, out)
    return {f: digest(os.path.join(out, f)) for f in os.listdir(out)}


def names(who, aid):
    return sorted(f["name"] for f in json.loads(album(who, "show", aid))["files"])


def sync(who):
    s = json.loads(album(who, "sync"))
    assert not s["problems"], s
    return s


def together(*jobs):
    with ThreadPoolExecutor() as ex:
        return [f.result() for f in [ex.submit(*j) for j in jobs]]


def setup(who):
    claim = start_node(who)
    ursa(who, "create", "--name", who.capitalize())
    ursa(who, "claim", claim)
    return ursa(who, "invite")


together(*[(setup, w) for w in PEOPLE])
ids = {w: json.loads(ursa(w, "status"))["account"] for w in PEOPLE}
log("four accounts, each with a node, none friends")

src = os.path.join(work, "src")
os.makedirs(src)
A, B, BOB = os.urandom(2_500_000), os.urandom(40_000), os.urandom(90_000)
# "again.jpg" is a.jpg under another name; "near.jpg" only has b.jpg's size.
for name, data in {"a.jpg": A, "b.jpg": B, "again.jpg": A, "near.jpg": os.urandom(40_000), "bob.jpg": BOB,
                   "mine already.jpg": B, "alice copy.jpg": A}.items():
    open(os.path.join(src, name), "wb").write(data)


def up(who, *names):
    for n in names:
        ursa(who, "upload", os.path.join(src, n))


def lib(who):
    return sorted(i["name"] for i in json.loads(ursa(who, "tree"))["files"])


def shown(who, aid):
    return {f["name"]: f for f in json.loads(album(who, "show", aid))["files"]}


def sync_until(who, what, tries=8):
    for _ in range(tries):
        s = json.loads(album(who, "sync"))
        if what(s):
            return s
        time.sleep(0.5)
    raise SystemExit(f"{who}: {s}")


def contents(who, aid):
    out = os.path.join(work, "out", f"{who}-{time.time_ns()}")
    album(who, "get", aid, out)
    return sorted(hashlib.sha256(open(os.path.join(out, f), "rb").read()).hexdigest() for f in os.listdir(out))


def sha(*data):
    return sorted(hashlib.sha256(d).hexdigest() for d in data)


together((up, "alice", "a.jpg", "b.jpg", "again.jpg", "near.jpg"), (up, "bob", "mine already.jpg"))
trip = album("alice", "new", "Trip", "a.jpg", "b.jpg", "again.jpg", "near.jpg")
link = album("alice", "invite", trip, "--add")
at = album("bob", "ask", link).split("\t")
assert at[1:] == ["Alice", "Trip"], at
at = at[0]
s = json.loads(album("bob", "sync"))
assert [a["id"] for a in s["asked"]] == [at] and album("bob") == "", s
s = json.loads(album("alice", "sync"))
assert [(r["account"], r["name"]) for r in s["requests"]] == [(ids["bob"], "Bob")], s
album("alice", "answer", trip, ids["bob"])
s = sync_until("bob", lambda s: s["joined"])
assert s["joined"] == ["Trip"] and not s["asked"], s
assert "Alice" in album("bob"), album("bob")
near = open(os.path.join(src, "near.jpg"), "rb").read()
assert contents("bob", at) == sha(A, B, A, near)
log("bob asked with a link, waited for alice's yes, and downloads her files byte-identical")

once = album("alice", "invite", trip, "--auto", "--uses", "1")
album("carol", "ask", once)
s = json.loads(album("alice", "sync"))
assert not s["requests"], s
sync_until("carol", lambda s: s["joined"])
r = run("dave", "album", "ask", once, ok=False)
assert r.returncode != 0 and "not open any more" in r.stderr, r.stderr
log("a link for one lets carol in by itself; dave comes too late")

r = run("bob", "album", "import", at)
assert "2 already in your library" in r.stderr, r.stderr
assert lib("bob") == ["a.jpg", "mine already.jpg", "near.jpg"] or lib("bob") == ["again.jpg", "mine already.jpg", "near.jpg"], lib("bob")
r = run("bob", "album", "import", at)
assert r.stdout == "" and "4 already in your library" in r.stderr, (r.stdout, r.stderr)
assert all(f["have"] for f in shown("bob", at).values()), shown("bob", at)
log("importing skips the copy inside the album and the one bob had under another name; again adds nothing")

up("bob", "bob.jpg")
album("bob", "add", at, "bob.jpg", next(n for n in lib("bob") if n in ("a.jpg", "again.jpg")))
for who, aid in {"alice": trip, "carol": at}.items():
    assert contents(who, aid) == sha(A, B, A, near, BOB, A), who
r = run("alice", "album", "import", trip)
assert lib("alice") == ["a.jpg", "again.jpg", "b.jpg", "bob.jpg", "near.jpg"] and "1 already" in r.stderr, (lib("alice"), r.stderr)
log("alice and carol read what bob adds, unknown to them; alice's own photo come back is not added again")

album("alice", "share", trip, "--view", ids["carol"])
s = sync_until("bob", lambda s: s["ended"])
album("bob", "ask", link)
s = json.loads(album("alice", "sync"))
assert s["requests"] == [], s
assert album("bob") == "", album("bob")
sync_until("carol", lambda s: not s["problems"])
left = shown("carol", at)
assert len(left) == 4 and {f["by"] for f in left.values()} == {"Alice"}, left
log("bob is taken out and his old link does not let him back; carol, who is no friend either, stays")

for l in album("alice", "invites", trip).splitlines():
    album("alice", "uninvite", l.split("\t")[0])
r = run("dave", "album", "ask", link, ok=False)
assert r.returncode != 0 and "not open any more" in r.stderr, r.stderr
assert album("alice", "invites", trip) == ""
log("a stopped link lets nobody ask")
log("PASS")
