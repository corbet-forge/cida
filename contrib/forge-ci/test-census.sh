#!/usr/bin/env bash
# shellcheck disable=SC2016,SC2181,SC2319,SC2329
# test-census.sh: forge-ci-census against a local fake forge (no token, no network). Exit 0 when every case passes.
set -uo pipefail
here=$(cd "$(dirname "$0")" && pwd)
export FORGE_TOKEN_SOPS=/nonexistent/forge.yml FORGE_CI_CENSUS_SKIP_ORGS=attic
tool=${FORGE_CI_CENSUS_TOOL:-$here/forge-ci-census}
status_tool=${FORGE_CI_STATUS_TOOL:-$here/forge-ci-status}
dir=$(mktemp -d)
trap 'kill "$srv" 2> /dev/null; rm -rf "${dir:?}"' EXIT
cat > "$dir/fake.py" <<'PY'
import json, re, sys, time, urllib.parse
from http.server import BaseHTTPRequestHandler, HTTPServer, ThreadingHTTPServer
GREEN = "c" * 40
RED3 = "a" * 40
REDGREEN_SHA = "1234567" + "0" * 33   # last green of o/red3
REDNOGREEN = "9" * 40
RUNNING = "b" * 40
NORUN = "d" * 40
CANCELLED = "7" * 40
OFF = "e" * 40
NOCI = "1" * 40
EMPTY = "2" * 40
ARCHV = "3" * 40
FAIL500 = "4" * 40
SLOW = "6" * 40
ERROR2 = "8" * 40
CAPPED = "f" * 40
AUTHLOG = sys.argv[1]
REPOS = {
    "o/green":       {"default_branch": "main", "has_actions": True,  "empty": False, "head": GREEN},
    "o/red3":        {"default_branch": "main", "has_actions": True,  "empty": False, "head": RED3},
    "o/rednogreen":  {"default_branch": "main", "has_actions": True,  "empty": False, "head": REDNOGREEN},
    "o/running":     {"default_branch": "main", "has_actions": True,  "empty": False, "head": RUNNING},
    "o/norun":       {"default_branch": "main", "has_actions": True,  "empty": False, "head": NORUN},
    "o/cancelled":   {"default_branch": "main", "has_actions": True,  "empty": False, "head": CANCELLED},
    "o/off":         {"default_branch": "main", "has_actions": False, "empty": False, "head": OFF},
    "o/noci":        {"default_branch": "main", "has_actions": True,  "empty": False, "head": NOCI},
    "o/fail500":     {"default_branch": "main", "has_actions": True,  "empty": False, "head": FAIL500},
    "o/slow":        {"default_branch": "main", "has_actions": True,  "empty": False, "head": SLOW},
    "o/error2":      {"default_branch": "main", "has_actions": True,  "empty": False, "head": ERROR2},
    "o/capped":      {"default_branch": "main", "has_actions": True,  "empty": False, "head": CAPPED},
    "o/empty":       {"default_branch": "main", "has_actions": True,  "empty": True,  "head": EMPTY},
    "attic/archv": {"default_branch": "main", "has_actions": True, "empty": False, "head": ARCHV},
}
# 55 archived filler repositories make repos/search paginate (65 entries at limit=50, and
# 70 with o/capped last). The fake caps search pages at 20 entries when ?capped=1, and
# o/capped sits last, so that case is found only if the census stops on an empty page.
FILLERS = [{"full_name": "attic/filler%02d" % i, "default_branch": "main", "has_actions": True, "archived": True, "empty": False} for i in range(55)]
SEARCH = [{"full_name": k, "default_branch": v["default_branch"], "has_actions": v["has_actions"], "archived": False, "empty": v["empty"]} for k, v in REPOS.items() if k != "o/capped"] + FILLERS + [{"full_name": "o/capped", "default_branch": "main", "has_actions": True, "archived": False, "empty": False}]
def run(id, sha, wf, status, created="2026-12-01T10:00:00", ref="main", event="push"):
    return {"id": id, "run_number": id, "commit_sha": sha, "workflow_id": wf, "status": status,
            "created": created, "updated": created, "prettyref": ref, "event": event}
BY_SHA = {
    GREEN: [run(201, GREEN, "ci.yml", "success")],
    RED3: [run(106, RED3, "ci.yml", "failure", "2026-12-10T10:00:00")],
    REDNOGREEN: [run(301, REDNOGREEN, "ci.yml", "failure", "2026-12-15T10:00:00")],
    RUNNING: [run(401, RUNNING, "ci.yml", "success"), run(402, RUNNING, "windows.yml", "running")],
    NORUN: [],
    CANCELLED: [run(501, CANCELLED, "ci.yml", "cancelled")],
    OFF: [run(601, OFF, "ci.yml", "success")],
    NOCI: [run(701, NOCI, "ci.yml", "success")],
    FAIL500: [run(711, FAIL500, "ci.yml", "success")],
    SLOW: [run(721, SLOW, "ci.yml", "success")],
    ERROR2: [run(731, ERROR2, "ci.yml", "success")],
    CAPPED: [run(741, CAPPED, "ci.yml", "success")],
    EMPTY: [run(801, EMPTY, "ci.yml", "success")],
    ARCHV: [run(901, ARCHV, "ci.yml", "success")],
}
# Plain listings (newest run of o/red3 is id 106). Noise runs on topic branches, other events
# and other workflows must not break the streak. Streak: 106/105/104 failures on main (push),
# then success 103 on 2026-12-01 with sha REDGREEN_SHA.
LISTING = {
    "o/red3": [
        run(109, "0" * 40, "windows.yml", "success", "2026-12-12T10:00:00"),
        run(108, "0" * 40, "ci.yml", "success", "2026-12-12T09:00:00", "main", "pull_request"),
        run(107, "0" * 40, "ci.yml", "success", "2026-12-11T10:00:00", "topic"),
        run(106, RED3, "ci.yml", "failure", "2026-12-10T10:00:00"),
        run(105, "5" * 40, "ci.yml", "failure", "2026-12-09T10:00:00"),
        run(104, "4" * 40, "ci.yml", "failure", "2026-12-08T10:00:00"),
        run(103, REDGREEN_SHA, "ci.yml", "success", "2026-12-01T10:00:00"),
    ],
    "o/rednogreen": [
        run(304, "8" * 40, "ci.yml", "failure", "2026-12-15T10:00:00"),
        run(303, "6" * 40, "ci.yml", "failure", "2026-12-14T10:00:00"),
        run(302, "5" * 40, "ci.yml", "cancelled", "2026-12-13T10:00:00"),
        run(301, REDNOGREEN, "ci.yml", "failure", "2026-12-12T10:00:00"),
    ],
}
JOBS = {
    106: [{"name": "build", "status": "completed", "conclusion": "success"}, {"name": "test", "status": "completed", "conclusion": "failure"}],
    301: [{"name": "lint", "status": "completed", "conclusion": "failure"}, {"name": "test", "status": "completed", "conclusion": "success"}],
}
class H(BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def send(self, code, body):
        try: self._send(code, body)
        except (BrokenPipeError, ConnectionResetError): pass  # a timed-out probe hung up
    def _send(self, code, body):
        data = json.dumps(body).encode()
        self.send_response(code); self.send_header("Content-Type", "application/json"); self.end_headers(); self.wfile.write(data)
    def do_GET(self):
        with open(AUTHLOG, "a") as f: f.write((self.headers.get("Authorization") or "-") + "\n")
        u = urllib.parse.urlparse(self.path); q = urllib.parse.parse_qs(u.query)
        p = u.path
        if p == "/api/v1/repos/search":
            page = int(q.get("page", ["1"])[0]); limit = int(q.get("limit", ["50"])[0])
            # A server whose page cap (20) is below the requested limit (50): a short
            # page is not the last page, only an empty one is.
            cap = 20
            return self.send(200, {"data": SEARCH[(page - 1) * cap: page * cap], "total_count": len(SEARCH)})
            return self.send(200, {"data": SEARCH[(page - 1) * limit: page * limit], "total_count": len(SEARCH)})
        m = re.match(r"^/api/v1/repos/([^/]+)/([^/]+)$", p)
        if m:
            name = m.group(1) + "/" + m.group(2)
            if name in REPOS:
                v = REPOS[name]
                return self.send(200, {"full_name": name, "default_branch": v["default_branch"], "has_actions": v["has_actions"], "empty": v["empty"], "archived": False})
            if name.startswith("attic/filler"):
                return self.send(200, {"full_name": name, "default_branch": "main", "has_actions": True, "empty": False, "archived": True})
            return self.send(404, {"message": "not found"})
        m = re.match(r"^/api/v1/repos/([^/]+)/([^/]+)/contents/\.ci/ccid\.toml$", p)
        if m:
            name = m.group(1) + "/" + m.group(2)
            if name == "o/noci": return self.send(404, {"message": "not found"})
            if name == "o/fail500": return self.send(500, {"message": "internal error"})
            if name == "o/slow":
                time.sleep(5)
                return self.send(200, {"name": "ccid.toml", "path": ".ci/ccid.toml"})
            return self.send(200, {"name": "ccid.toml", "path": ".ci/ccid.toml"})
        m = re.match(r"^/api/v1/repos/([^/]+)/([^/]+)/branches/([^/]+)$", p)
        if m:
            name = m.group(1) + "/" + m.group(2)
            if name in REPOS: return self.send(200, {"name": m.group(3), "commit": {"id": REPOS[name]["head"]}})
            return self.send(404, {"message": "not found"})
        m = re.match(r"^/api/v1/repos/([^/]+)/([^/]+)/actions/runs/(\d+)/jobs$", p)
        if m: return self.send(200, {"total_count": len(JOBS.get(int(m.group(3)), [])), "jobs": JOBS.get(int(m.group(3)), [])})
        m = re.match(r"^/api/v1/repos/([^/]+)/([^/]+)/actions/runs$", p)
        if m:
            name = m.group(1) + "/" + m.group(2)
            page = int(q.get("page", ["1"])[0]); limit = int(q.get("limit", ["50"])[0])
            if "head_sha" in q: runs = BY_SHA.get(q["head_sha"][0], [])
            else: runs = LISTING.get(name, [])
            return self.send(200, {"workflow_runs": runs[(page - 1) * limit: page * limit], "total_count": len(runs)})
        m = re.match(r"^/api/v1/repos/([^/]+)/([^/]+)/git/commits/([0-9a-f]+)$", p)
        if m:
            name = m.group(1) + "/" + m.group(2); prefix = m.group(3)
            if name in REPOS and REPOS[name]["head"].startswith(prefix): return self.send(200, {"sha": REPOS[name]["head"]})
            return self.send(404, {"message": "not found"})
        self.send(404, {"message": "no route"})
srv = ThreadingHTTPServer(("127.0.0.1", 0), H)
print(srv.server_address[1], flush=True)
srv.serve_forever()
PY
python3 -I "$dir/fake.py" "$dir/auth.log" > "$dir/port" &
srv=$!
for _ in $(seq 1 50); do [ -s "$dir/port" ] && break; sleep 0.1; done
port=$(head -1 "$dir/port")
[ -n "$port" ] || { echo "FAIL the fake forge did not start"; exit 1; }
fail=0
ok() { if [ "$2" = 0 ]; then echo "ok   $1"; else echo "FAIL $1"; fail=1; fi; }
# A sops stand-in on PATH: it records every key asked for and answers the declared address and a marker token.
mkdir -p "$dir/bin"
cat > "$dir/bin/sops" <<SH
#!/bin/sh
echo "\$*" >> "$dir/sops.log"
case "\$*" in *api_url*) echo https://forge.example/api/v1 ;; *api_token*) echo marker-real-token ;; *) exit 1 ;; esac
SH
chmod +x "$dir/bin/sops"
export PATH="$dir/bin:$PATH"
run_census() { FORGE_CI_CENSUS_TEST=1 FORGE_API="http://127.0.0.1:$port/api/v1" FORGE_CI_STATUS_TOOL="${FORGE_CI_STATUS_TOOL:-$status_tool}" "$tool" "$@"; }
# A sibling stand-in that exits 2 for one repository only (a usage/sops failure).
cat > "$dir/status-stub" <<SH
#!/bin/sh
printf '%s\n' "\$*" >> "$dir/sibling-argv.log"
if [ "\${tok:-}" != "" ]; then echo "tok leaked" >> "$dir/tok-leak.log"; fi
case "\$*" in *o/error2*) echo "forge-ci-status: cannot read the declared forge address" >&2; exit 2 ;; esac
exec "$status_tool" "\$@"
SH
chmod +x "$dir/status-stub"
export FORGE_CI_STATUS_TOOL="$dir/status-stub"
rc=0; FORGE_CI_CENSUS_TIMEOUT=10 run_census --md "$dir/out.md" --tsv "$dir/out.tsv" > "$dir/stdout" 2> "$dir/stderr" || rc=$?
[ "$rc" -eq 0 ]; ok "the full census exits 0" $?
[ ! -s "$dir/stdout" ]; ok "with --tsv FILE nothing is printed to stdout" $?
cat > "$dir/expected.tsv" <<TSV
o/cancelled	main	777777777777	5	on	-	-	-	-	-
o/capped	main	ffffffffffff	0	on	-	-	-	-	-
o/error2	main	888888888888	error	on	-	-	-	-	forge-ci-status: cannot read the declared forge address
o/fail500	main	-	unread	on	-	-	-	-	unread .ci/ccid.toml probe: HTTP 500
o/green	main	cccccccccccc	0	on	-	-	-	-	-
o/norun	main	dddddddddddd	4	on	-	-	-	-	-
o/off	main	eeeeeeeeeeee	0	off	-	-	-	-	-
o/red3	main	aaaaaaaaaaaa	1	on	ci.yml	test	2026-12-08	3	2026-12-01 1234567
o/rednogreen	main	999999999999	1	on	ci.yml	lint	2026-12-12	4	none in its newest 4 runs on main
o/running	main	bbbbbbbbbbbb	3	on	-	-	-	-	-
o/slow	main	666666666666	0	on	-	-	-	-	-
TSV
diff -u "$dir/expected.tsv" "$dir/out.tsv" > "$dir/diff" 2>&1; drc=$?; ok "the TSV rows are exactly the eleven eligible repositories" "$drc"
[ "$drc" -eq 0 ] || cat "$dir/diff"
grep -q "o/noci" "$dir/out.tsv"; g=$?; [ "$g" -ne 0 ]; ok "the repository without .ci/ccid.toml (404) is skipped" $?
grep -q "o/empty" "$dir/out.tsv"; g=$?; [ "$g" -ne 0 ]; ok "the empty repository is skipped" $?
grep -q "attic" "$dir/out.tsv"; g=$?; [ "$g" -ne 0 ]; ok "the archived organisation repositories are skipped" $?
grep -q "attic" "$dir/out.md"; g=$?; [ "$g" -ne 0 ]; ok "the archived organisation is absent from the markdown too" $?
# A capped search page is walked to the empty page: o/capped is last in SEARCH.
grep -q "^o/capped" "$dir/out.tsv"; ok "a search capped below the requested limit is walked to the empty page" $?
# A probe 500 is a counted unread row, never a silent drop.
grep -q "^o/fail500.main.-.unread.on" "$dir/out.tsv" 2> /dev/null || grep -Pq "^o/fail500\tmain\t-\tunread\ton\t" "$dir/out.tsv"; ok "a probe HTTP 500 gives an unread row" $?
grep -P "^o/fail500\t" "$dir/out.tsv" | grep -q "HTTP 500"; ok "the unread row carries the HTTP 500 reason" $?
# A probe timeout (the fake sleeps past the short configured timeout) is likewise unread.
rc=0; FORGE_CI_CENSUS_TIMEOUT=1 run_census --only o/slow o/green > "$dir/slow.tsv" 2> "$dir/slow.err" || rc=$?
[ "$rc" -eq 0 ] && grep -Pq "^o/slow\tmain\t-\tunread\ton\t" "$dir/slow.tsv" && [ "$(wc -l < "$dir/slow.tsv")" -eq 2 ]; ok "a probe timeout gives an unread row and keeps the green repository" $?
[ "$(tail -1 "$dir/slow.err")" = 'forge-ci-census: 2 repositories: 1 green, 0 red (oldest red since -), 0 running, 0 no run, 0 cancelled, 0 Actions off, 1 unread, 0 error' ]; ok "the timeout summary counts unread 1" $?
# The sibling's exit 2 is a counted error row, never "no run".
grep -Pq "^o/error2\tmain\t888888888888\terror\ton\t" "$dir/out.tsv"; ok "a sibling exit 2 gives an error row" $?
grep -P "^o/error2\t" "$dir/out.tsv" | grep -q "cannot read the declared forge address"; ok "the error row carries the sibling's reason" $?
# The sibling (and every other child) never inherits this tool's token variable.
[ ! -s "$dir/tok-leak.log" ]; ok "the token is not exported to the sibling" $?
# TSV to stdout by default matches the --tsv file.
rc=0; FORGE_CI_CENSUS_TIMEOUT=10 run_census > "$dir/stdout2.tsv" 2> "$dir/stderr2" || rc=$?
[ "$rc" -eq 0 ] && diff -q "$dir/out.tsv" "$dir/stdout2.tsv" > /dev/null 2>&1; ok "without --tsv the TSV goes to stdout" $?
# Markdown report.
grep -q "^Generated .* by forge-ci-census (read-only)$" "$dir/out.md"; ok "the markdown starts with the Generated header" $?
for line in "| green | 0 | 3 |" "| red | 1 | 2 |" "| running | 3 | 1 |" "| no run | 4 | 1 |" "| cancelled | 5 | 1 |" "| Actions off | - | 1 |" "| unread | unread | 1 |" "| error | error | 1 |"; do
  grep -Fxq "$line" "$dir/out.md"; ok "the markdown count table has '$line'" $?
done
l3=$(grep -n "o/red3" "$dir/out.md" | head -1 | cut -d: -f1)
ln=$(grep -n "o/rednogreen" "$dir/out.md" | head -1 | cut -d: -f1)
[ -n "$l3" ] && [ -n "$ln" ] && [ "$l3" -lt "$ln" ]; ok "the markdown red list is sorted by red since (oldest first)" $?
grep "o/red3" "$dir/out.md" | grep -q "2026-12-08" && grep "o/red3" "$dir/out.md" | grep -q "test" && grep "o/red3" "$dir/out.md" | grep -q "2026-12-01 1234567"; ok "the markdown red row carries every column" $?
python3 -I - "$dir/out.md" <<'PY'
import pathlib, sys
text = pathlib.Path(sys.argv[1]).read_text()
norun = text.split("## No run", 1)[1].split("## Cancelled", 1)[0]
cancelled = text.split("## Cancelled", 1)[1].split("## Unread", 1)[0]
unread = text.split("## Unread", 1)[1].split("## Error", 1)[0]
error = text.split("## Error", 1)[1]
ok = ("o/norun" in norun and "dddddddddddd" in norun and "o/cancelled" in cancelled and "777777777777" in cancelled
      and "o/fail500" in unread and "HTTP 500" in unread and "o/error2" in error and "888888888888" in error)
sys.exit(0 if ok else 1)
PY
ok "the markdown no-run, cancelled, unread and error lists carry their rows" $?
# Summary line: the last line of stderr, exactly.
want='forge-ci-census: 11 repositories: 3 green, 2 red (oldest red since 2026-12-08), 1 running, 1 no run, 1 cancelled, 1 Actions off, 1 unread, 1 error'
got=$(tail -1 "$dir/stderr")
[ "$got" = "$want" ]; ok "the last stderr line is the exact summary line" $?
if [ "$got" != "$want" ]; then echo "     got:  $got"; echo "     want: $want"; fi
# --only restricts the census to the named repositories.
rc=0; run_census --only o/red3 o/green > "$dir/only.tsv" 2> "$dir/only.err" || rc=$?
[ "$rc" -eq 0 ] && [ "$(wc -l < "$dir/only.tsv")" -eq 2 ]; ok "--only lists only the named repositories" $?
grep -q "o/rednogreen" "$dir/only.tsv"; g=$?; [ "$g" -ne 0 ]; ok "--only excludes the un-named red repository" $?
want2='forge-ci-census: 2 repositories: 1 green, 1 red (oldest red since 2026-12-08), 0 running, 0 no run, 0 cancelled, 0 Actions off, 0 unread, 0 error'
got2=$(tail -1 "$dir/only.err")
[ "$got2" = "$want2" ]; ok "the --only summary line is exact" $?
# Usage errors.
rc=0; run_census --bogus > /dev/null 2>&1 || rc=$?
[ "$rc" -eq 2 ]; ok "an unknown option is a usage error (2)" $?
rc=0; run_census --only > /dev/null 2>&1 || rc=$?
[ "$rc" -eq 2 ]; ok "--only without a repository is a usage error (2)" $?
rc=0; run_census --only red3 > /dev/null 2>&1 || rc=$?
[ "$rc" -eq 2 ]; ok "--only with a bare name is a usage error (2)" $?
# Token cases (the same ones forge-ci-status/test.sh has).
if [ ! -e "$dir/sops.log" ]; then echo "ok   the test hook never calls sops"; else echo "FAIL the test hook called sops: $(cat "$dir/sops.log")"; fail=1; fi
if [ -s "$dir/auth.log" ] && [ "$(sort -u "$dir/auth.log")" = "token dummy-test-token" ]; then echo "ok   the test hook sends only the fixed dummy token"
else echo "FAIL the fake received another Authorization header"; fail=1; fi
: > "$dir/auth.log"
rc=0; FORGE_API="http://127.0.0.1:$port/api/v1" FORGE_CI_STATUS_TOOL="$status_tool" "$tool" > /dev/null 2> "$dir/refuse.err" || rc=$?
if [ "$rc" -eq 2 ] && grep -q "only to the declared forge" "$dir/refuse.err"; then echo "ok   outside the test hook a FORGE_API other than the declared forge is refused"
else echo "FAIL outside the test hook a foreign FORGE_API was not refused (exit $rc)"; fail=1; fi
if ! grep -q api_token "$dir/sops.log" 2> /dev/null; then echo "ok   the refusal comes before the token is decrypted"; else echo "FAIL the token was decrypted before the refusal"; fail=1; fi
if [ ! -s "$dir/auth.log" ]; then echo "ok   the foreign address received no request at all"; else echo "FAIL the foreign address received a request"; fail=1; fi
rc=0; FORGE_API=https://example.invalid/api/v1 FORGE_CI_CENSUS_TEST=1 FORGE_CI_STATUS_TOOL="$status_tool" "$tool" > /dev/null 2>&1 || rc=$?
if [ "$rc" -eq 2 ]; then echo "ok   the test hook refuses a non-local API"; else echo "FAIL the test hook took a non-local API (exit $rc)"; fail=1; fi
echo "--- sample markdown (produced by the test above) ---"
cat "$dir/out.md" 2> /dev/null || echo "(none)"
exit "$fail"
