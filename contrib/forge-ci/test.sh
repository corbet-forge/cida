#!/usr/bin/env bash
# test.sh: forge-ci-status against a local fake forge (no token, no network). Exit 0 when every case passes.
set -uo pipefail
here=$(cd "$(dirname "$0")" && pwd)
export FORGE_TOKEN_SOPS=/nonexistent/forge.yml FORGE_CI_CENSUS_SKIP_ORGS=attic
tool=${FORGE_CI_STATUS_TOOL:-$here/forge-ci-status}
dir=$(mktemp -d)
trap 'kill "$srv" 2> /dev/null; rm -rf "${dir:?}"' EXIT
cat > "$dir/fake.py" <<'PY'
import json, sys, urllib.parse
from http.server import BaseHTTPRequestHandler, HTTPServer
RED = "a" * 40          # its only run is older than the 60 newer runs of other commits
RUNNING = "b" * 40
GREEN = "c" * 40
NORUN = "d" * 40
RERUN = "f" * 40        # ci.yml failed, then ran again and passed
RERUN_RED = "9" * 40    # ci.yml passed, then ran again and failed
CANCELLED = "7" * 40    # the newest ci.yml run was cancelled, windows.yml passed
CANCELLED_RED = "8" * 40  # one workflow cancelled, another failed
DISPATCH_OK = "1" * 40  # green verdict ci.yml beside a red manual-only dispatch (not part of the verdict)
DISPATCH_RERUN_RED = "2" * 40  # a red dispatched re-run of the verdict workflow, newest
VERDICT_JOBS = "3" * 40  # [verdict] jobs names one of two push jobs; only it decides
RELEASE_ONLY = "4" * 40  # a red release.yml run beside a green verdict run
NOTHING = "6" * 40  # no declaration (404) beside a red run: today's behaviour
BROKEN_DECL = "5" * 40  # the declaration read fails with 500
VERDICT_MULTILINE = "a1" * 20  # multi-line [verdict] jobs: verify (green) + integ (red) must read red
VERDICT_MALFORMED = "b1" * 20  # malformed [verdict] jobs value must fail closed, exit 1
JOBS_ARRAY = "c1" * 20  # jobs.json whose jobs is an array (jq cannot walk it): exit 1, never 5
JOBS_NOTJSON = "d1" * 20  # jobs.json that is not JSON: exit 1
PLAIN_TWO = "3a" * 20  # two push jobs, no [verdict]: both are the set
VERDICT_GONE = "3b" * 20  # [verdict] names a job jobs.json does not have
BIGHEAD = "e1" * 20  # 60 runs padded past 200 KiB of JSON on one head, all green: exit 0
# Commits without a run: which files they change and on what they stand.
CHANGES = {
    "0a" * 20: ([".holds"], [GREEN]),
    "0b" * 20: ([".holds", ".holds.toml"], ["0a" * 20]),
    "0c" * 20: ([".holds"], [RED]),
    "0d" * 20: ([".holds", "src/lib.rs"], [GREEN]),
    "0e" * 20: ([".holds"], [GREEN, RED]),
    "0f" * 20: ([], [GREEN]),
    "1a" * 20: (["docs/.holds"], [GREEN]),
}
AUTHLOG = sys.argv[1]   # every Authorization header the fake receives, one per line
newer = [{"commit_sha": f"{i:040x}", "workflow_id": "ci.yml", "status": "success", "updated": "2026-12-20T10:00:00"} for i in range(1, 61)]
by_sha = {
    RED: [{"commit_sha": RED, "workflow_id": "ci.yml", "status": "failure", "updated": "2026-12-01T10:00:00"}],
    RUNNING: [{"commit_sha": RUNNING, "workflow_id": "ci.yml", "status": "success", "updated": "x"},
              {"commit_sha": RUNNING, "workflow_id": "windows.yml", "status": "running", "updated": "x"}],
    GREEN: [{"commit_sha": GREEN, "workflow_id": "ci.yml", "status": "success", "updated": "x"}],
    RERUN: [{"id": 12, "commit_sha": RERUN, "workflow_id": "ci.yml", "status": "success", "updated": "x"},
            {"id": 11, "commit_sha": RERUN, "workflow_id": "windows.yml", "status": "success", "updated": "x"},
            {"id": 10, "commit_sha": RERUN, "workflow_id": "ci.yml", "status": "failure", "updated": "x"}],
    CANCELLED: [{"id": 32, "commit_sha": CANCELLED, "workflow_id": "ci.yml", "status": "cancelled", "updated": "x"},
                {"id": 31, "commit_sha": CANCELLED, "workflow_id": "windows.yml", "status": "success", "updated": "x"}],
    CANCELLED_RED: [{"id": 42, "commit_sha": CANCELLED_RED, "workflow_id": "ci.yml", "status": "cancelled", "updated": "x"},
                    {"id": 41, "commit_sha": CANCELLED_RED, "workflow_id": "windows.yml", "status": "failure", "updated": "x"}],
    RERUN_RED: [{"id": 22, "commit_sha": RERUN_RED, "workflow_id": "ci.yml", "status": "failure", "updated": "x"},
                {"id": 21, "commit_sha": RERUN_RED, "workflow_id": "ci.yml", "status": "success", "updated": "x"}],
    DISPATCH_OK: [{"id": 52, "commit_sha": DISPATCH_OK, "workflow_id": "ci.yml", "status": "success", "updated": "x"},
                  {"id": 51, "commit_sha": DISPATCH_OK, "workflow_id": "manual.yml", "status": "failure", "updated": "x"}],
    DISPATCH_RERUN_RED: [{"id": 62, "commit_sha": DISPATCH_RERUN_RED, "workflow_id": "ci.yml", "status": "failure", "updated": "x"},
                         {"id": 61, "commit_sha": DISPATCH_RERUN_RED, "workflow_id": "ci.yml", "status": "success", "updated": "x"}],
    VERDICT_JOBS: [{"id": 72, "commit_sha": VERDICT_JOBS, "workflow_id": "ci.yml", "status": "success", "updated": "x"},
                   {"id": 71, "commit_sha": VERDICT_JOBS, "workflow_id": "other.yml", "status": "failure", "updated": "x"}],
    RELEASE_ONLY: [{"id": 82, "commit_sha": RELEASE_ONLY, "workflow_id": "ci.yml", "status": "success", "updated": "x"},
                   {"id": 81, "commit_sha": RELEASE_ONLY, "workflow_id": "release.yml", "status": "failure", "updated": "x"}],
    NOTHING: [{"id": 92, "commit_sha": NOTHING, "workflow_id": "ci.yml", "status": "failure", "updated": "x"}],
    BROKEN_DECL: [{"id": 102, "commit_sha": BROKEN_DECL, "workflow_id": "ci.yml", "status": "success", "updated": "x"}],
    VERDICT_MULTILINE: [{"id": 122, "commit_sha": VERDICT_MULTILINE, "workflow_id": "ci.yml", "status": "success", "updated": "x"},
                        {"id": 121, "commit_sha": VERDICT_MULTILINE, "workflow_id": "integ.yml", "status": "failure", "updated": "x"}],
    VERDICT_MALFORMED: [{"id": 132, "commit_sha": VERDICT_MALFORMED, "workflow_id": "ci.yml", "status": "success", "updated": "x"}],
    JOBS_ARRAY: [{"id": 142, "commit_sha": JOBS_ARRAY, "workflow_id": "ci.yml", "status": "success", "updated": "x"}],
    JOBS_NOTJSON: [{"id": 152, "commit_sha": JOBS_NOTJSON, "workflow_id": "ci.yml", "status": "success", "updated": "x"}],
    BIGHEAD: [{"id": 200 + i, "commit_sha": BIGHEAD, "workflow_id": "ci.yml", "status": "success", "updated": "x", "pad": "p" * 4000} for i in range(60)],
}
JOBS = {"schema": 1, "generator": "ccid", "tool_revision": "test", "manifest_sha256": "0" * 64, "jobs": {
    "verify": {"job": "verify", "scheduler": "forgejo", "checks": ["test"], "workflow": "ci", "command": ["true"]},
    "manual-job": {"job": "manual-job", "scheduler": "forgejo", "checks": ["test"], "workflow": "manual", "command": ["true"], "events": ["manual"]},
    "release": {"job": "release", "scheduler": "forgejo", "checks": [], "workflow": "release", "command": ["true"], "events": ["manual"]},
}}
JOBS_TWO_PUSH = {"schema": 1, "generator": "ccid", "tool_revision": "test", "manifest_sha256": "0" * 64, "jobs": {
    "verify": {"job": "verify", "scheduler": "forgejo", "checks": ["test"], "workflow": "ci", "command": ["true"], "events": ["push"]},
    "other": {"job": "other", "scheduler": "forgejo", "checks": ["test"], "workflow": "other", "command": ["true"], "events": ["push"]},
}}
JOBS_VERIFY_INTEG = {"schema": 1, "generator": "ccid", "tool_revision": "test", "manifest_sha256": "0" * 64, "jobs": {
    "verify": {"job": "verify", "scheduler": "forgejo", "checks": ["test"], "workflow": "ci", "command": ["true"], "events": ["push"]},
    "integ": {"job": "integ", "scheduler": "forgejo", "checks": ["test"], "workflow": "integ", "command": ["true"], "events": ["push"]},
}}
JOBS_ARRAY_TOP = {"schema": 1, "jobs": ["verify"]}
TOML_VERDICT = '[verdict]\njobs = ["verify"]\n'
TOML_VERDICT_MULTILINE = '[verdict]\njobs = [\n  "verify",\n  "integ",\n]\n'
TOML_VERDICT_MALFORMED = '[verdict]\njobs = ["verify", integ]\n'
TOML_PLAIN = '[jobs.verify]\n'
class H(BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def send(self, code, body):
        data = json.dumps(body).encode()
        self.send_response(code); self.send_header("Content-Type", "application/json"); self.end_headers(); self.wfile.write(data)
    def send_text(self, code, body):
        data = body.encode()
        self.send_response(code); self.send_header("Content-Type", "text/plain"); self.end_headers(); self.wfile.write(data)
    def do_GET(self):
        with open(AUTHLOG, "a") as f: f.write((self.headers.get("Authorization") or "-") + "\n")
        u = urllib.parse.urlparse(self.path); q = urllib.parse.parse_qs(u.query)
        if u.path == "/api/v1/repos/o/r/actions/runs":
            page = int(q.get("page", ["1"])[0]); limit = int(q.get("limit", ["50"])[0])
            if "head_sha" in q:
                runs = by_sha.get(q["head_sha"][0], [])
            else:
                runs = newer + sum(by_sha.values(), [])
            return self.send(200, {"workflow_runs": runs[(page - 1) * limit: page * limit], "total_count": len(runs)})
        if u.path == "/api/v1/repos/o/r/statuses/" + "a" * 40:
            return self.send(200, [
                {"id": 3, "status": "pending", "context": "other", "description": "x"},
                {"id": 2, "status": "failure", "context": "queue", "description": "queue stopped\nafter 2 attempts"},
                {"id": 1, "status": "pending", "context": "queue", "description": "queued"}])
        if u.path == "/api/v1/repos/o/r/statuses/" + "b" * 40:
            return self.send(200, [])
        if u.path == "/api/v1/repos/o/r/actions/runs/52/jobs":
            return self.send(200, [{"id": 1, "name": "verify", "status": "success", "attempt": 2, "steps": []}])
        if u.path == "/api/v1/repos/o/r/actions/runs/51/jobs":
            return self.send(200, [{"id": 2, "name": "manual-job", "status": "failure"}])
        if u.path == "/api/v1/repos/o/off/actions/runs":
            return self.send(200, {"workflow_runs": [], "total_count": 0})
        # The real forge answers 404 on the runs address of a repository whose Actions switch is off.
        if u.path in ("/api/v1/repos/o/off404/actions/runs", "/api/v1/repos/o/on404/actions/runs"):
            return self.send(404, {"message": "not found"})
        if u.path in ("/api/v1/repos/o/r", "/api/v1/repos/o/off", "/api/v1/repos/o/off404", "/api/v1/repos/o/on404"):
            return self.send(200, {"full_name": u.path[13:], "has_actions": "/off" not in u.path})
        if u.path in ("/api/v1/repos/o/r/raw/.ci/jobs.json", "/api/v1/repos/o/r/raw/.ci/ccid.toml"):
            ref = q.get("ref", [""])[0]
            if ref == BROKEN_DECL: return self.send(500, {"message": "boom"})
            if ref == JOBS_NOTJSON and u.path.endswith("jobs.json"):
                return self.send_text(200, "this is not json")
            data = {DISPATCH_OK: JOBS, DISPATCH_RERUN_RED: JOBS, VERDICT_JOBS: JOBS_TWO_PUSH,
                    RELEASE_ONLY: JOBS, BROKEN_DECL: JOBS, VERDICT_MULTILINE: JOBS_VERIFY_INTEG,
                    VERDICT_MALFORMED: JOBS_VERIFY_INTEG, JOBS_ARRAY: JOBS_ARRAY_TOP,
                    JOBS_NOTJSON: JOBS, BIGHEAD: JOBS, PLAIN_TWO: JOBS_TWO_PUSH, VERDICT_GONE: JOBS_TWO_PUSH}.get(ref)
            if data is None: return self.send(404, {"message": "not found"})
            if u.path.endswith("ccid.toml"):
                if ref == VERDICT_JOBS: return self.send_text(200, TOML_VERDICT)
                if ref == VERDICT_MULTILINE: return self.send_text(200, TOML_VERDICT_MULTILINE)
                if ref == VERDICT_MALFORMED: return self.send_text(200, TOML_VERDICT_MALFORMED)
                if ref == VERDICT_GONE: return self.send_text(200, '[verdict]\njobs = ["verify", "gone"]\n')
                return self.send_text(200, TOML_PLAIN)
            return self.send(200, data)
        if u.path.startswith("/api/v1/repos/o/r/git/commits/"):
            prefix = u.path.rsplit("/", 1)[1]
            if prefix in CHANGES:
                files, parents = CHANGES[prefix]
                return self.send(200, {"sha": prefix, "files": [{"filename": n, "status": "added"} for n in files], "parents": [{"sha": p} for p in parents]})
            for s in (RED, RUNNING, GREEN, NORUN, RERUN, RERUN_RED, CANCELLED, CANCELLED_RED,
                      DISPATCH_OK, DISPATCH_RERUN_RED, VERDICT_JOBS, RELEASE_ONLY, NOTHING, BROKEN_DECL,
                      VERDICT_MULTILINE, VERDICT_MALFORMED, JOBS_ARRAY, JOBS_NOTJSON, BIGHEAD, PLAIN_TWO, VERDICT_GONE):
                if s.startswith(prefix): return self.send(200, {"sha": s})
            return self.send(404, {"message": "not found"})
        self.send(404, {"message": "no route"})
srv = HTTPServer(("127.0.0.1", 0), H)
print(srv.server_address[1], flush=True)
srv.serve_forever()
PY
python3 -I "$dir/fake.py" "$dir/auth.log" > "$dir/port" &
srv=$!
for _ in $(seq 1 50); do [ -s "$dir/port" ] && break; sleep 0.1; done
port=$(head -1 "$dir/port")
[ -n "$port" ] || { echo "FAIL the fake forge did not start"; exit 1; }
fail=0
# A sops stand-in on PATH: it records every key asked for and answers the declared address and a marker token.
mkdir -p "$dir/bin"
cat > "$dir/bin/sops" <<SH
#!/bin/sh
echo "\$*" >> "$dir/sops.log"
case "\$*" in *api_url*) echo https://forge.example/api/v1 ;; *api_token*) echo marker-real-token ;; *) exit 1 ;; esac
SH
chmod +x "$dir/bin/sops"
export PATH="$dir/bin:$PATH"
t() { local name=$1 want=$2 rc=0; shift 2; FORGE_CI_STATUS_TEST=1 FORGE_API="http://127.0.0.1:$port/api/v1" "$tool" "$@" > /dev/null 2>&1 || rc=$?; if [ "$rc" -eq "$want" ]; then echo "ok   $name"; else echo "FAIL $name: exit $rc (want $want)"; fail=1; fi; }
t "a red commit older than the newest 50 runs reads red (prefix)" 1 o/r aaaaaaa
t "a red commit older than the newest 50 runs reads red (full sha)" 1 o/r "$(printf 'a%.0s' $(seq 40))"
t "one finished and one running workflow read as running" 3 o/r bbbbbbb
t "a green commit reads green" 0 o/r ccccccc
t "a known commit without any run is no run" 4 o/r ddddddd
t "a failed run followed by a passing run of the same workflow reads green" 0 o/r fffffff
t "a passing run followed by a failing run of the same workflow reads red" 1 o/r 9999999
t "a prefix the forge does not know is no run" 4 o/r eeeeeee
t "no run where Actions are off is its own answer (6), not red and not green" 6 o/off "$(printf 'd%.0s' $(seq 40))"
t "a 404 on the runs where Actions are off is the same answer (6)" 6 o/off404 "$(printf 'd%.0s' $(seq 40))"
t "a 404 on the runs where Actions are on stays a failed read (1)" 1 o/on404 "$(printf 'd%.0s' $(seq 40))"
sha2() { printf "$1%.0s" $(seq 20); }
t "only the declaration changed, no run: the green parent answers" 0 o/r "$(sha2 0a)"
t "two such commits in a row: still the green commit below them" 0 o/r "$(sha2 0b)"
t "only the declaration changed on a red parent reads red" 1 o/r "$(sha2 0c)"
t "the declaration and another file, no run: no run" 4 o/r "$(sha2 0d)"
t "the declaration in a merge commit, no run: no run" 4 o/r "$(sha2 0e)"
t "an empty commit without a run: no run" 4 o/r "$(sha2 0f)"
t "a file of that name in another folder is no declaration" 4 o/r "$(sha2 1a)"
t "a commit id that is not hex is a usage error" 2 o/r main
t "uppercase hex is a usage error (lowercase only)" 2 o/r AAAAAAA
t "a cancelled newest run with no failure is no result (5)" 5 o/r 7777777
t "a failure beside a cancelled run reads red" 1 o/r 8888888
t "listing without a commit exits 0" 0 o/r
t "a red dispatch-only run beside a green verdict run reads green" 0 o/r 1111111
t "a red dispatched re-run of the verdict workflow, newest, reads red" 1 o/r 2222222
t "no declaration: a red run still counts (today's behaviour)" 1 o/r 6666666
t "[verdict] jobs naming one of two push jobs: only it decides" 0 o/r 3333333
t "multi-line [verdict] jobs: a red integ beside a green verify reads red" 1 o/r a1a1a1a
t "release.yml beside a green verdict run never decides" 0 o/r 4444444
t "jobs.json whose jobs is an array exits 1, never 5 (cancelled)" 1 o/r c1c1c1c
t "jobs.json that is not JSON exits 1" 1 o/r d1d1d1d
t "a malformed [verdict] jobs value exits 1 (fail closed)" 1 o/r b1b1b1b
t "runs totalling over 200 KiB of JSON on one head read correctly (all green)" 0 o/r e1e1e1e
rc=0; out=$(FORGE_CI_STATUS_TEST=1 FORGE_API="http://127.0.0.1:$port/api/v1" "$tool" o/r 1111111 2>&1) || rc=$?
if [ "$rc" -eq 0 ] && grep -qF "not part of the verdict" <<< "$out"; then echo "ok   a non-verdict run is listed as not part of the verdict"; else echo "FAIL a non-verdict run was not listed as such (exit $rc): $(tail -3 <<< "$out")"; fail=1; fi
rc=0; out=$(FORGE_CI_STATUS_TEST=1 FORGE_API="http://127.0.0.1:$port/api/v1" "$tool" o/r 5555555 2>&1) || rc=$?
if [ "$rc" -eq 1 ] && grep -qF "cannot read the verdict declaration" <<< "$out"; then echo "ok   a declaration read failing with 500 exits 1 with a message"; else echo "FAIL a 500 declaration read did not fail closed (exit $rc): $(tail -3 <<< "$out")"; fail=1; fi
rc=0; out=$(FORGE_CI_STATUS_TEST=1 FORGE_API="http://127.0.0.1:$port/api/v1" "$tool" o/r c1c1c1c 2>&1) || rc=$?
if [ "$rc" -eq 1 ] && grep -qF "cannot read the verdict declaration (.ci/jobs.json)" <<< "$out"; then echo "ok   jobs as an array exits 1 with the declaration message"; else echo "FAIL jobs as an array did not exit 1 with the message (exit $rc): $(tail -3 <<< "$out")"; fail=1; fi
rc=0; out=$(FORGE_CI_STATUS_TEST=1 FORGE_API="http://127.0.0.1:$port/api/v1" "$tool" o/r d1d1d1d 2>&1) || rc=$?
if [ "$rc" -eq 1 ] && grep -qF "cannot read the verdict declaration (.ci/jobs.json)" <<< "$out"; then echo "ok   a non-JSON jobs.json exits 1 with the declaration message"; else echo "FAIL a non-JSON jobs.json did not exit 1 with the message (exit $rc): $(tail -3 <<< "$out")"; fail=1; fi
rc=0; out=$(FORGE_CI_STATUS_TEST=1 FORGE_API="http://127.0.0.1:$port/api/v1" "$tool" o/r b1b1b1b 2>&1) || rc=$?
if [ "$rc" -eq 1 ] && grep -qF "cannot read [verdict] jobs of .ci/ccid.toml" <<< "$out"; then echo "ok   a malformed [verdict] jobs exits 1 with the [verdict] message"; else echo "FAIL a malformed [verdict] jobs did not exit 1 with the message (exit $rc): $(tail -3 <<< "$out")"; fail=1; fi
# A host without python3's tomllib: a stand-in python3 that cannot import it; the message names the host's need.
mkdir -p "$dir/nopy"
printf '#!/bin/sh\necho "ModuleNotFoundError: No module named tomllib" >&2\nexit 1\n' > "$dir/nopy/python3"; chmod +x "$dir/nopy/python3"
rc=0; out=$(PATH="$dir/nopy:$PATH" FORGE_CI_STATUS_TEST=1 FORGE_API="http://127.0.0.1:$port/api/v1" "$tool" o/r 3333333 2>&1) || rc=$?
if [ "$rc" -eq 1 ] && grep -qF "python3 with tomllib is needed" <<< "$out" && ! grep -qF "cannot read [verdict] jobs of" <<< "$out"; then echo "ok   without python3's tomllib the tool exits 1 naming the host's need, not the repository"
else echo "FAIL without tomllib (exit $rc): $(tail -2 <<< "$out")"; fail=1; fi
a=$(FORGE_CI_STATUS_TEST=1 FORGE_API="http://127.0.0.1:$port/api/v1" "$tool" --actions o/r 2> /dev/null); b=$(FORGE_CI_STATUS_TEST=1 FORGE_API="http://127.0.0.1:$port/api/v1" "$tool" --actions o/off 2> /dev/null)
if [ "$a" = on ] && [ "$b" = off ]; then echo "ok   --actions reads the Actions switch"; else echo "FAIL --actions read '$a' and '$b'"; fail=1; fi
st() { local rc=0 out; out=$(FORGE_CI_STATUS_TEST=1 FORGE_API="http://127.0.0.1:$port/api/v1" "$tool" --commit-status o/r "$1" queue 2> /dev/null) || rc=$?; printf '%s:%s' "$rc" "$out"; }
a=$(st "$(printf 'a%.0s' {1..40})"); b=$(st "$(printf 'b%.0s' {1..40})"); c=$(st "$(printf 'c%.0s' {1..40})")
if [ "$a" = "0:2	failure	queue stopped after 2 attempts" ] && [ "$b" = 4: ] && [ "$c" = 1: ]; then echo "ok   --commit-status reads the newest status of a context"; else echo "FAIL --commit-status read '$a', '$b', '$c'"; fail=1; fi
out=$(FORGE_CI_STATUS_TEST=1 FORGE_API="http://127.0.0.1:$port/api/v1" "$tool" --jobs o/r "$(printf '1%.0s' $(seq 40))" 2>&1)
if [ "$(jq -c 'map([.id, .workflow, .jobs[0].name, .jobs[0].status, .jobs[0].attempt])' <<< "$out" 2> /dev/null)" = '[[52,"ci.yml","verify","success",2],[51,"manual.yml","manual-job","failure",null]]' ]; then echo "ok   --jobs prints every run of the commit with its jobs"; else echo "FAIL --jobs printed: $out"; fail=1; fi
t "--jobs fails when a run's jobs cannot be read" 1 --jobs o/r "$(printf '2%.0s' $(seq 40))"
t "--jobs wants a full sha" 2 --jobs o/r 1111111
vs() { FORGE_CI_STATUS_TEST=1 FORGE_API="http://127.0.0.1:$port/api/v1" "$tool" --verdict-set o/r "$1" 2> /dev/null | tr '\t\n' ' ;'; }
if [ "$(vs 3333333)" = "verify ci.yml;" ]; then echo "ok   --verdict-set with [verdict] jobs names only those"; else echo "FAIL --verdict-set with [verdict]: $(vs 3333333)"; fail=1; fi
if [ "$(vs 3a3a3a3)" = "verify ci.yml;other other.yml;" ]; then echo "ok   --verdict-set without [verdict] names every push job"; else echo "FAIL --verdict-set without [verdict]: $(vs 3a3a3a3)"; fail=1; fi
rc=0; out=$(FORGE_CI_STATUS_TEST=1 FORGE_API="http://127.0.0.1:$port/api/v1" "$tool" --verdict-set o/r 3b3b3b3 2>&1) || rc=$?
if [ "$rc" -eq 1 ] && grep -qF "[verdict] jobs names gone" <<< "$out"; then echo "ok   --verdict-set refuses a [verdict] name that jobs.json does not have"; else echo "FAIL a missing [verdict] job (exit $rc): $out"; fail=1; fi
t "--verdict-set of a commit without a declaration is 4" 4 --verdict-set o/r 6666666
if [ ! -e "$dir/sops.log" ]; then echo "ok   the test hook never calls sops"; else echo "FAIL the test hook called sops: $(cat "$dir/sops.log")"; fail=1; fi
if [ -s "$dir/auth.log" ] && [ "$(sort -u "$dir/auth.log")" = "token dummy-test-token" ]; then echo "ok   the test hook sends only the fixed dummy token"
else echo "FAIL the fake received another Authorization header"; fail=1; fi
: > "$dir/auth.log"
rc=0; FORGE_API="http://127.0.0.1:$port/api/v1" "$tool" o/r aaaaaaa > /dev/null 2> "$dir/refuse.err" || rc=$?
if [ "$rc" -eq 2 ] && grep -q "only to the declared forge" "$dir/refuse.err"; then echo "ok   outside the test hook a FORGE_API other than the declared forge is refused"
else echo "FAIL outside the test hook a foreign FORGE_API was not refused (exit $rc)"; fail=1; fi
if ! grep -q api_token "$dir/sops.log" 2> /dev/null; then echo "ok   the refusal comes before the token is decrypted"; else echo "FAIL the token was decrypted before the refusal"; fail=1; fi
if [ ! -s "$dir/auth.log" ]; then echo "ok   the foreign address received no request at all"; else echo "FAIL the foreign address received a request"; fail=1; fi
rc=0; FORGE_API=https://example.invalid/api/v1 FORGE_CI_STATUS_TEST=1 "$tool" o/r aaaaaaa > /dev/null 2>&1 || rc=$?
if [ "$rc" -eq 2 ]; then echo "ok   the test hook refuses a non-local API"; else echo "FAIL the test hook took a non-local API (exit $rc)"; fail=1; fi
exit "$fail"
