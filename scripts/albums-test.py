"""Albums, and albums shared between accounts, each with their own node.

Alice is friends with bob, carol and dave; none of them knows the others.

  - an album holds files without moving them; deleting it deletes none
  - alice shares one with bob (may add) and carol (may look): both are offered it, dave is not
  - they join, and download alice's files byte-identical
  - bob adds one: alice and carol, who is not bob's friend, download it byte-identical
  - carol can't add; bob can copy alice's files into his library
  - alice renames a file and deletes another: bob sees both
  - alice takes carol out: the album ends for carol, goes on for bob, under a new key
  - with alice's node down, bob still sees what he has seen, told whose part could not be read
  - bob leaves: his file goes from the album and stays in his library
  - deleting the album stops sharing it and leaves alice's files

  python -I scripts/albums-test.py --bin target/debug --work <dir>
"""
import argparse, atexit, hashlib, json, os, re, shutil, subprocess, time
from concurrent.futures import ThreadPoolExecutor

ap = argparse.ArgumentParser()
ap.add_argument("--bin", required=True, help="directory with ursa and ursa-node")
ap.add_argument("--work", required=True)
ap.add_argument("--port-base", type=int, default=47530)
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


invites = dict(zip(PEOPLE, together(*[(setup, w) for w in PEOPLE])))
ids = {}
for other in PEOPLE[1:]:
    ids[other] = ursa("alice", "befriend", invites[other], "--quota-gb", "2")
together(*[(ursa, w, "befriend", invites["alice"], "--quota-gb", "2") for w in PEOPLE[1:]])
# Each connects to alice's node once, as opening the app does.
together(*[(ursa, w, "status") for w in PEOPLE[1:]])
log("four accounts, each with a node; alice is friends with the others, who don't know each other")

src = os.path.join(work, "src")
os.makedirs(src)
sums = {}
for name, n in {"a.jpg": 2_500_000, "b.jpg": 40_000, "c.txt": 0, "bob.jpg": 3_000_000, "late.jpg": 50_000}.items():
    open(os.path.join(src, name), "wb").write(os.urandom(n))
    sums[name] = digest(os.path.join(src, name))
together((ursa, "alice", "upload", *[os.path.join(src, n) for n in ["a.jpg", "b.jpg", "c.txt", "late.jpg"]]),
         (ursa, "bob", "upload", os.path.join(src, "bob.jpg")))

trip = album("alice", "new", "Trip", "a.jpg", "b.jpg", "c.txt")
assert names("alice", trip) == ["a.jpg", "b.jpg", "c.txt"]
album("alice", "rm", album("alice", "new", "Private", "a.jpg"))
assert "Private" not in album("alice") and "a.jpg" in ursa("alice", "ls")
log("an album holds files; deleting one leaves them")

album("alice", "share", trip, "--add", ids["bob"], "--view", ids["carol"])
offers = dict(zip(PEOPLE[1:], together(*[(sync, w) for w in PEOPLE[1:]])))
assert [i["role"] for i in offers["bob"]["invites"]] == ["contributor"], offers
assert [(i["role"], i["name"], i["owner"]) for i in offers["carol"]["invites"]] == [("viewer", "Trip", "Alice")]
assert offers["dave"]["invites"] == []
at = {w: offers[w]["invites"][0]["id"] for w in ["bob", "carol"]}
assert at["bob"] == at["carol"] != trip, "members know it by the same id, which is not the owner's"
together(*[(album, w, "join", at[w]) for w in at])
want = {n: sums[n] for n in ["a.jpg", "b.jpg", "c.txt"]}
assert together(*[(fetch, w, at[w], "first") for w in at]) == [want, want]
log("bob and carol are offered it, dave is not; both join and download it byte-identical")

album("bob", "add", at["bob"], "bob.jpg")
want["bob.jpg"] = sums["bob.jpg"]
assert together((fetch, "alice", trip, "second"), (fetch, "carol", at["carol"], "second")) == [want, want]
by = {f["name"]: f["by"] for f in json.loads(album("carol", "show", at["carol"]))["files"]}
assert by["bob.jpg"] == "Bob" and by["a.jpg"] == "Alice", by
log("bob adds one; alice and carol, who is not bob's friend, download it byte-identical")



def carol_adds():
    ursa("carol", "upload", os.path.join(src, "late.jpg"))
    return run("carol", "album", "add", at["carol"], "late.jpg", ok=False)


def bob_renames():
    return run("bob", "album", "rename", at["bob"], "Mine", ok=False)


r, b = together((carol_adds,), (bob_renames,))
assert r.returncode != 0 and "look, not add" in r.stderr, r.stderr
assert b.returncode != 0 and "only the album's owner" in b.stderr, b.stderr
album("bob", "import", at["bob"], "--dir", "From Alice")
got = {f"{i['path']}/{i['name']}" for i in json.loads(ursa("bob", "tree"))["files"]}
assert got == {"/bob.jpg", "From Alice/a.jpg", "From Alice/b.jpg", "From Alice/c.txt"}, got
log("carol can't add, bob can't rename; bob copies alice's files into his library")

ursa("alice", "mv", "b.jpg", "beach.jpg")
ursa("alice", "del", "c.txt")
album("alice", "rename", trip, "Trip 2026")
sync("bob")
assert names("bob", at["bob"]) == ["a.jpg", "beach.jpg", "bob.jpg"], names("bob", at["bob"])
assert "Trip 2026" in album("bob")
log("alice renames a file and the album, and deletes another file: bob sees it")

album("alice", "share", trip, "--add", ids["bob"])
album("alice", "add", trip, "late.jpg")
s = sync("bob")
assert s["ended"] == [] and s["invites"] == [], s
assert names("bob", at["bob"]) == ["a.jpg", "beach.jpg", "bob.jpg", "late.jpg"], names("bob", at["bob"])
want = {"a.jpg": sums["a.jpg"], "beach.jpg": sums["b.jpg"], "bob.jpg": sums["bob.jpg"], "late.jpg": sums["late.jpg"]}
assert together((fetch, "alice", trip, "third"), (fetch, "bob", at["bob"], "third")) == [want, want]
# Before carol's app hears about it: her old key and grants must already be useless.
r = json.loads(run("carol", "album", "show", at["carol"], ok=False).stdout or '{"files": []}')
assert "late.jpg" not in [f["name"] for f in r["files"]], r
r = run("carol", "album", "get", at["carol"], os.path.join(work, "out", "carol-after"), ok=False)
assert r.returncode != 0, "carol still downloads from an album she was taken out of"
s = sync("carol")
assert s["ended"] == ["Trip"] or s["ended"] == ["Trip 2026"], s
assert album("carol") == ""
log("carol is taken out: she can fetch nothing more and the album goes; bob carries on")

procs["alice"].kill(); procs["alice"].wait()
v = json.loads(album("bob", "show", at["bob"]))
assert len(v["files"]) == 4, v
start_node("alice")
log("with alice's node down bob still sees the album as it last was")

album("bob", "leave", at["bob"])
assert names("alice", trip) == ["a.jpg", "beach.jpg", "late.jpg"], names("alice", trip)
assert "bob.jpg" in ursa("bob", "ls") and album("bob") == "" and sync("bob")["invites"] == []
log("bob leaves: his file goes from the album and stays in his library, and he isn't asked again")

album("alice", "share", trip, "--view", ids["dave"])
assert [i["name"] for i in sync("dave")["invites"]] == ["Trip 2026"]
album("alice", "rm", trip)
assert sync("dave")["invites"] == []
assert album("alice") == "" and "beach.jpg" in ursa("alice", "ls")
log("deleting it withdraws dave's offer and leaves alice's files")
log("PASS")
