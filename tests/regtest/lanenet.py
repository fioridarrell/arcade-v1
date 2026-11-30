#!/usr/bin/env python3
"""Service frames get a lane of their own beside the mesh link (svclane.rs), on a closed network: two arcades, B dials
A, B answers a service "talk" with a stream of small answers 100 ms apart (as a voice turn's audio comes).

Every link's turn of chores is made slow (ARCADE_TEST_TURN_DELAY_MS=1500 on both), as a busy link's is: frames that
wait for the turn arrive seconds late and in bursts.

1. With lanes: the first ask dials the lane; a stream then arrives as it is made (first answer and every gap well
   under the turn's delay), whoever asks.
2. B restarts: the lane comes back with the link, and streams are quick again.
3. B restarts without lanes (ARCADE_SVC_LANE=0, as an arcade that doesn't know them): no lane is dialed or taken, and
   asks still answer over the mesh link (slowly, by the turn: what the lane is for).

Run inside: unshare -Urn sh -c "ip link set lo up; python3 lanenet.py ARCADED WORKDIR"
"""
import json, os, shutil, socket, subprocess, sys, threading, time

EXE, WORK = sys.argv[1], sys.argv[2]
PORTS = {"A": (18783, 18793), "B": (18784, 18794)}
DELAY_MS = 1500
N, EVERY = 30, 0.1
procs = {}


def home(n):
    return os.path.join(WORK, n)


def call(n, cmd, timeout=60, **p):
    p["cmd"] = cmd
    s = socket.socket(socket.AF_UNIX)
    s.settimeout(timeout)
    s.connect(os.path.join(home(n), "arcaded.sock"))
    s.sendall((json.dumps(p) + "\n").encode())
    r = json.loads(s.makefile().readline())
    s.close()
    if not r.get("ok"):
        raise RuntimeError(f"{n} {cmd}: {r.get('error')}")
    return r["result"]


def start(n, peer=None, lanes=True):
    http, mesh = PORTS[n]
    args = ["nice", "-n", "19", EXE, "--home", home(n), "--http-port", str(http), "--mesh-port", str(mesh), "--stun-port", "0", "--no-seeds"]
    if peer:
        args += ["--mesh-peer", f"127.0.0.1:{PORTS[peer][1]}"]
    env = dict(os.environ, ARCADE_TEST_TURN_DELAY_MS=str(DELAY_MS))
    if not lanes:
        env["ARCADE_SVC_LANE"] = "0"
    log = open(os.path.join(WORK, f"{n}.log"), "a")
    procs[n] = subprocess.Popen(args, stdout=log, stderr=subprocess.STDOUT, env=env)
    for _ in range(600):
        try:
            call(n, "status")
            return
        except Exception:
            time.sleep(0.2)
    raise RuntimeError(f"{n} didn't start")


def stop(n):
    p = procs.pop(n)
    p.terminate()
    try:
        p.wait(60)
    except subprocess.TimeoutExpired:
        p.kill()
        p.wait()


def talk_helper(n):
    """Attach "talk" on arcade n: every request is answered with N small answers, EVERY seconds apart."""
    s = socket.socket(socket.AF_UNIX)
    s.connect(os.path.join(home(n), "arcaded.sock"))
    s.sendall((json.dumps({"cmd": "svc.attach", "service": "talk"}) + "\n").encode())
    f = s.makefile("rw")
    first = json.loads(f.readline())
    if not first.get("ok"):
        raise RuntimeError(f"attach: {first}")
    lock = threading.Lock()

    def answer(rid):
        for i in range(N):
            with lock:
                f.write(json.dumps({"out": {"id": rid, "ev": {"i": i, "pcm": "A" * 6400}, "end": i == N - 1}}) + "\n")
                f.flush()
            time.sleep(EVERY)

    def serve():
        try:
            for line in f:
                m = json.loads(line)
                if "in" in m:
                    threading.Thread(target=answer, args=(m["in"]["id"],), daemon=True).start()
        except Exception:
            pass

    threading.Thread(target=serve, daemon=True).start()


def stream(asker, to):
    """One streamed ask: (seconds to the first answer, the longest gap between answers, answers in order?)."""
    s = socket.socket(socket.AF_UNIX)
    s.settimeout(120)
    s.connect(os.path.join(home(asker), "arcaded.sock"))
    t0 = time.time()
    s.sendall((json.dumps({"cmd": "svc.ask", "stream": True, "to": to, "service": "talk", "body": {}}) + "\n").encode())
    at, seen, last = [], [], {}
    for line in s.makefile():
        m = json.loads(line)
        if "ok" in m:
            if not m["ok"]:
                raise RuntimeError(m.get("error"))
            last = m["result"].get("last") or m["result"]
            last = last.get("ev", last)
            break
        at.append(time.time() - t0)
        seen.append(m.get("ev", m).get("i"))
    s.close()
    gaps = [b - a for a, b in zip(at, at[1:])]
    # the last answer (the one with "end") is the ask's result, not a line of the stream
    return at[0], max(gaps), seen == list(range(N - 1)) and last.get("i") == N - 1, len(at)


def wait(what, cond, secs):
    t = time.time()
    while time.time() - t < secs:
        try:
            if cond():
                return True
        except Exception as e:
            print("   ", what, ":", e)
        time.sleep(1)
    print(f"  timed out: {what}")
    return False


def row(a, node):
    return next((x for x in call(a, "mesh.overview")["arcades"] if x["node"] == node), {})


def main():
    shutil.rmtree(WORK, ignore_errors=True)
    os.makedirs(WORK)
    fails = []

    def check(name, cond):
        print(("  ok   " if cond else "  FAIL ") + name)
        if not cond:
            fails.append(name)

    start("A")
    start("B", peer="A")
    talk_helper("A")
    talk_helper("B")
    ida, idb = (call(n, "status")["node_id"] for n in "AB")
    quick = DELAY_MS / 1000 / 3

    print("1. With lanes")
    check("A has B's link", wait("A's link", lambda: row("A", idb).get("linked"), 120))
    check("no lane before anything is asked", row("A", idb).get("svc_lanes") == 0)
    first, gap, order, n = stream("A", idb)
    print(f"    the first ask (dials the lane): first answer {first:.2f} s, longest gap {gap:.2f} s, {n} answers")
    check("the first ask answers whole and in order", order)
    check("a lane is up, both ends", wait("lane", lambda: row("A", idb).get("svc_lanes", 0) >= 1 and row("B", ida).get("svc_lanes", 0) >= 1, 30))
    for asker, to, name in (("A", idb, "A asks B"), ("B", ida, "B asks A")):
        first, gap, order, n = stream(asker, to)
        print(f"    {name}: first answer {first:.2f} s, longest gap {gap:.2f} s, {n} answers")
        check(f"{name}: whole and in order", order)
        check(f"{name}: the first answer doesn't wait for the link's turn (under {quick:.1f} s)", first < quick)
        check(f"{name}: the stream comes as it is made (no gap over {quick:.1f} s)", gap < quick)

    print("2. B restarts: the lane comes back")
    stop("B")
    check("A: B's link is down", wait("down", lambda: not row("A", idb).get("linked"), 60))
    check("A: the lane ended with it", wait("lane down", lambda: row("A", idb).get("svc_lanes", 0) == 0, 30))
    start("B", peer="A")
    talk_helper("B")
    check("linked again", wait("link", lambda: row("A", idb).get("linked"), 120))
    stream("A", idb)
    check("a lane is up again", wait("lane", lambda: row("A", idb).get("svc_lanes", 0) >= 1, 30))
    first, gap, order, n = stream("A", idb)
    print(f"    A asks B: first answer {first:.2f} s, longest gap {gap:.2f} s")
    check("quick again", order and first < quick and gap < quick)

    print("3. B without lanes (as an arcade that doesn't know them)")
    stop("B")
    wait("down", lambda: not row("A", idb).get("linked"), 60)
    start("B", peer="A", lanes=False)
    talk_helper("B")
    check("linked again", wait("link", lambda: row("A", idb).get("linked"), 120))
    first, gap, order, n = stream("A", idb)
    print(f"    A asks B over the mesh link: first answer {first:.2f} s, longest gap {gap:.2f} s, {n} answers")
    check("the ask still answers whole and in order", order)
    first, gap, order, n = stream("A", idb)
    print(f"    again: first answer {first:.2f} s, longest gap {gap:.2f} s")
    check("no lane was made", row("A", idb).get("svc_lanes") == 0 and row("B", ida).get("svc_lanes") == 0)
    check("and it waits for the link's turn, as before lanes (what they are for)", first > quick or gap > quick)

    for n in list(procs):
        stop(n)
    print("\nFAILED: " + "; ".join(fails) if fails else "\nall passed")
    sys.exit(1 if fails else 0)


if __name__ == "__main__":
    main()
