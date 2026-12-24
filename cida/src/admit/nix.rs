//! `cida nix`: the admission shim in front of the real `nix`.
//!
//! The binary is installable under the name `nix` (a symlink named `nix` in a shim
//! directory at the front of `PATH` decides shim mode from `argv[0]`), or invoked
//! directly as `cida nix [-- <nix args>...]`. Heavy commands (`flake check`, and
//! `build`/`eval`) book memory through the admit gate before they start, so a whole
//! flake check (up to 31 GiB on the server repository) can never run unbooked three
//! times at once. Anything else just forwards. Booking is best-effort, as the
//! stopgap this replaces was: a refusal warns on stderr and the command still runs,
//! unbooked — unless `--wait` blocks (bounded) for admission first.
//!
//! Exit codes: whatever the real `nix` exits with (the shim `exec`s it, so its
//! status and signals are the shim's own, byte for byte); 127 when no real `nix`
//! resolves or the exec itself fails; 2 for usage errors and for `--dry-run`
//! without a resolvable real `nix`.

use crate::admit::events::{InotifyWaiter, Waiter as _};
use crate::admit::probe::{Probe as _, ProcProbe, Snapshot};
use crate::admit::reservations;
use crate::admit::seats;
use crate::admit::{
    cgroup_root_of, decide_with_reserved_and_cooldown, expand_equals, is_transient_reason,
    never_fits, parse_args, priority_of, proc_root_of, reserved_now_count, resolve_peak,
    seats_refusal, state_dir_from, use_seats, Parsed, PeakSource, Request, Settings,
};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The environment variable the shim sets on an admitted child (and honours on
/// re-entry): a nested `cida nix`/`nix` shim never books twice.
pub const BOOKED_ENV: &str = "CID_NIX_BOOKED";
const DEFAULT_CLASS_CHECK: &str = "nix-flake-check";
const DEFAULT_CLASS_BUILD: &str = "nix";
const DEFAULT_WAIT_TIMEOUT_S: u64 = 2700;

const NIX_USAGE: &str = "usage: cida nix [--class <name>] [--wait] [--wait-timeout-s <sec>] [--dry-run] [--real-nix <path>] [--check-mib <n>] [--build-mib <n>] [--state-dir <dir>] [--shared-dir <dir>] [--priority queue|normal] [--config <path>] [settings flags] [-- <nix args>...]";

fn nix_usage_err(msg: &str) -> i32 {
    eprintln!("cida nix: {msg}");
    eprintln!("{NIX_USAGE}");
    2
}

/// One classified invocation: the booking class and size the joined arguments
/// ask for, or `None` when the command books nothing at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Booking {
    pub class: String,
    pub mib: u64,
}

/// The word-boundary test: `word` appears in `text` with no word character
/// (`[A-Za-z0-9_]`) touching either side, so `rebuild` and `evaluated` never
/// book while `build .#x` and `nix build` do.
fn contains_word(text: &str, word: &str) -> bool {
    fn is_word(c: char) -> bool {
        c.is_ascii_alphanumeric() || c == '_'
    }
    let mut from = 0;
    while let Some(rel) = text[from..].find(word) {
        let at = from + rel;
        let before_ok = text[..at].chars().next_back().is_none_or(|c| !is_word(c));
        let after_ok = text[at + word.len()..]
            .chars()
            .next()
            .is_none_or(|c| !is_word(c));
        if before_ok && after_ok {
            return true;
        }
        from = at + word.len();
    }
    false
}

/// Classify the nix arguments: `flake check` (as words) books the check size;
/// `build` or `eval` (as words) books the build size; anything else books
/// nothing. `flake check` wins over `build`/`eval` when both appear.
pub fn classify(args: &[String], settings: &Settings) -> Option<Booking> {
    let joined = args.join(" ");
    if contains_word(&joined, "flake") && joined.contains("flake check") {
        Some(Booking {
            class: DEFAULT_CLASS_CHECK.to_string(),
            mib: settings.nix_check_mib,
        })
    } else if contains_word(&joined, "build") || contains_word(&joined, "eval") {
        Some(Booking {
            class: DEFAULT_CLASS_BUILD.to_string(),
            mib: settings.nix_build_mib,
        })
    } else {
        None
    }
}

/// Whether `argv[0]`'s file name is exactly `nix` (the shim invocation).
pub fn is_shim_argv0(argv0: &str) -> bool {
    Path::new(argv0)
        .file_name()
        .is_some_and(|name| name == "nix")
}

/// The directory an invoked shim binary sits in (for `PATH` exclusion): the
/// parent of `argv[0]` when it names a path, else the parent of the running
/// executable — both may be absent (a bare `nix` on `PATH`), and then nothing
/// is excluded beyond the entry that resolves back to this binary.
fn shim_dir_of(argv0: Option<&str>) -> Option<PathBuf> {
    if let Some(dir) = argv0.and_then(|a| Path::new(a).parent()) {
        if !dir.as_os_str().is_empty() {
            return Some(dir.to_path_buf());
        }
    }
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
}

/// Find the first executable named `nix` on `PATH`, skipping the shim's own
/// directory entry and any entry that resolves (through symlinks) to the
/// running binary itself — the shim can never recurse into itself.
fn find_real_nix(
    path_env: &str,
    shim_dir: Option<&Path>,
    self_exe: Option<&Path>,
) -> Option<PathBuf> {
    for entry in path_env.split(':') {
        if entry.is_empty() {
            continue;
        }
        let dir = Path::new(entry);
        if let Some(skip) = shim_dir {
            if dir == skip {
                continue;
            }
        }
        let candidate = dir.join("nix");
        if !is_executable(&candidate) {
            continue;
        }
        if let Some(me) = self_exe {
            if same_file(&candidate, me) {
                continue;
            }
        }
        return Some(candidate);
    }
    None
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

/// The same file, through symlinks (`canonicalize` on both sides), with a
/// plain path-equality fallback when either side cannot be canonicalized.
fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => a == b,
    }
}

/// Resolve the real nix: explicit `--real-nix`, else `$CIDA_REAL_NIX`, else the
/// first `nix` on `PATH` that is not the shim itself.
fn resolve_real_nix(explicit: Option<&PathBuf>, shim_dir: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = explicit {
        return Some(p.clone());
    }
    if let Ok(v) = std::env::var("CIDA_REAL_NIX") {
        if !v.trim().is_empty() {
            return Some(PathBuf::from(v));
        }
    }
    let path_env = std::env::var("PATH").unwrap_or_default();
    let self_exe = std::env::current_exe().ok();
    find_real_nix(&path_env, shim_dir, self_exe.as_deref())
}

/// Whether the re-entry guard is set: `CID_NIX_BOOKED` present and non-empty.
fn reentry_booked() -> bool {
    std::env::var(BOOKED_ENV).is_ok_and(|v| !v.is_empty())
}

/// Parse the shim's own flags from the head (everything before `--`, or — in
/// shim mode — the leading `cida nix` flags). Returns the parsed admit
/// settings and the shim-local options.
struct NixArgs {
    parsed: Parsed,
    class_override: Option<String>,
    real_nix_flag: Option<PathBuf>,
    dry_run: bool,
    rest: Vec<String>,
}

fn parse_nix_args(args: &[String], mode: &str) -> Result<NixArgs, String> {
    let expanded = expand_equals(args);
    // Peel the shim-local flags first; everything else goes to the admit
    // settings parser (config/env/flags layering identical to `cida admit`).
    let mut class_override: Option<String> = None;
    let mut real_nix_flag: Option<PathBuf> = None;
    let mut dry_run = false;
    let mut head: Vec<String> = Vec::new();
    let mut i = 0;
    while i < expanded.len() {
        match expanded[i].as_str() {
            "--" => {
                head.push("--".to_string());
                i += 1;
                break;
            }
            "--class" => {
                let v = expanded
                    .get(i + 1)
                    .ok_or_else(|| "--class needs a value".to_string())?;
                class_override = Some(v.clone());
                i += 2;
            }
            "--real-nix" => {
                let v = expanded
                    .get(i + 1)
                    .ok_or_else(|| "--real-nix needs a value".to_string())?;
                real_nix_flag = Some(PathBuf::from(v));
                i += 2;
            }
            "--dry-run" if mode == "nix" => {
                dry_run = true;
                i += 1;
            }
            _ => {
                head.push(expanded[i].clone());
                i += 1;
            }
        }
    }
    let rest: Vec<String> = expanded[i..].to_vec();
    // parse_args stops at `--` (unknown `flag` arm is unreachable for the tail
    // because the parser breaks there); hand it only the head so `--` and the
    // nix args never reach it.
    let head_only: Vec<String> = head
        .iter()
        .take_while(|a| a.as_str() != "--")
        .cloned()
        .collect();
    let parsed = parse_args(&head_only, mode)?;
    Ok(NixArgs {
        parsed,
        class_override,
        real_nix_flag,
        dry_run,
        rest,
    })
}

/// The one refusal line both outcomes print (spec §2), with the reason named
/// and the nix command joined the way the operator typed it.
fn refusal_line(reason: &str, nix_args: &[String]) -> String {
    format!(
        "cida nix: admission refused ({reason}); running {} unbooked",
        nix_args.join(" ")
    )
}

/// Why a booking did not happen.
enum NotBooked {
    /// The gate refused; nix runs without a reservation.
    Refused(String),
    /// The machine's seat directory cannot be used; nix does not run.
    Seats(String),
}

/// The one snapshot of an attempt, taken before the gate: it sleeps between its two reads.
fn snapshot_of(parsed: &Parsed, settings: &Settings) -> Result<Snapshot, String> {
    let mut probe_impl = ProcProbe::new(proc_root_of(parsed), cgroup_root_of(parsed));
    probe_impl.cgroup_path = parsed.cgroup.clone();
    probe_impl.snapshot(settings.window_pub())
}

/// The same decision the gate makes. Returns `Ok(())` when admitted, `Err(reason)`
/// with the gate's reason list joined (`memory`, `swapin`, …) when refused.
fn book(
    parsed: &Parsed,
    settings: &Settings,
    state_dir: &Path,
    class: &str,
    mib: u64,
    snapshot: &Snapshot,
) -> Result<(), String> {
    let request = Request {
        class: class.to_string(),
        peak_mib: Some(mib),
        want: 1,
        floor_slots: 0,
        running_slots: 0,
        cgroup: parsed.cgroup.clone(),
        state_dir: state_dir.to_path_buf(),
        json: false,
        repo: None,
        work_id: None,
        reserved_kib: 0,
    };
    let proc_root = proc_root_of(parsed);
    let cgroup_root = cgroup_root_of(parsed);
    let boot = reservations::current_boot_id(&proc_root);
    let peeked = reservations::peek_reservations(state_dir, &boot);
    let reserved_kib =
        reserved_now_count(state_dir, settings, Some(&proc_root), Some(&cgroup_root));
    let state = crate::admit::peaks::load(state_dir);
    let peak = resolve_peak(&request, settings, &state);
    let decision = decide_with_reserved_and_cooldown(
        snapshot,
        settings,
        &request,
        peak,
        reserved_kib,
        peeked.last_admitted_at,
        reservations::now_epoch(),
    );
    // PeakSource is carried for parity with the gate; the refusal line names
    // only the reasons, so the source itself is not printed.
    let _ = PeakSource::Declared(mib.saturating_mul(1024));
    if decision.allow {
        Ok(())
    } else {
        Err(decision.reasons.join(", "))
    }
}

/// This account's reservations and what they come to.
fn own_reservations(
    parsed: &Parsed,
    settings: &Settings,
    state_dir: &Path,
    now: i64,
) -> (reservations::Reservations, seats::Own) {
    let boot = reservations::current_boot_id(&proc_root_of(parsed));
    let res = reservations::peek_reservations(state_dir, &boot);
    let own = reservations::own(&res, settings, now, &cgroup_root_of(parsed));
    (res, own)
}

/// Book as a seat that goes with the process into the real nix: check and reservation are one step
/// under the gate, and it ends when nix ends.
fn book_seat(
    parsed: &Parsed,
    state_dir: &Path,
    class: &str,
    mib: u64,
    prio: u8,
) -> Result<(), NotBooked> {
    let mut settings = parsed.settings.clone();
    let Some(dir) = settings.seats.dir.clone() else {
        return Err(NotBooked::Seats("no seat directory".to_string()));
    };
    seats::prepare(&dir, settings.seats.shared).map_err(NotBooked::Seats)?;
    let peak_kib = mib.saturating_mul(1024);
    // What can never start takes no seat: others would count it until it is refused.
    let limit = snapshot_of(
        parsed,
        &Settings {
            refault_window_ms: 0,
            ..settings.clone()
        },
    )
    .ok()
    .and_then(|s| s.caller_limit);
    if never_fits(&settings, 0, peak_kib, limit) {
        return Err(NotBooked::Refused("too-large".to_string()));
    }
    let uid = reservations::self_uid(&proc_root_of(parsed));
    let gate = seats::gate(&dir).map_err(NotBooked::Seats)?;
    seats::sweep(&dir);
    let mut seat = seats::take(&dir, &reservations::new_id(), prio, class, peak_kib, uid)
        .map_err(NotBooked::Seats)?;
    drop(gate);
    settings.seats.me = Some(seat.seat.place.clone());
    let deadline = reservations::now_epoch().saturating_add(
        i64::try_from(parsed.wait_timeout_s.unwrap_or(DEFAULT_WAIT_TIMEOUT_S)).unwrap_or(i64::MAX),
    );
    let mut told = false;
    loop {
        let snapshot = snapshot_of(parsed, &settings);
        settings.seats.room = snapshot.as_ref().ok().map(|s| seats::Room {
            free_kib: crate::admit::free_kib(s, &settings),
            want_kib: peak_kib,
        });
        let gate = seats::gate(&dir).map_err(NotBooked::Seats)?;
        let outcome = snapshot.and_then(|s| book(parsed, &settings, state_dir, class, mib, &s));
        match outcome {
            Ok(()) => {
                let now = reservations::now_epoch();
                let window = settings.growth_window_s;
                let (res, own) = own_reservations(parsed, &settings, state_dir, now);
                let recorded = |id: &str| res.find(id).is_some();
                if let Err(e) = settings.seats.note_passes(&recorded, own, now, window) {
                    eprintln!("cida nix: {e}");
                }
                seat.run(reservations::now_epoch())
                    .map_err(NotBooked::Seats)?;
                std::env::set_var(seats::HELD_ENV, &seat.seat.place.id);
                drop(gate);
                return seat.keep_across_exec().map_err(NotBooked::Seats);
            }
            Err(reason) => {
                drop(gate);
                if reason.split(", ").any(|r| r == "seats") {
                    return Err(NotBooked::Seats("a seat in it cannot be read".to_string()));
                }
                let transient = reason.split(", ").all(is_transient_reason);
                if !parsed.wait || !transient || reservations::now_epoch() >= deadline {
                    return Err(NotBooked::Refused(reason));
                }
                let now = reservations::now_epoch();
                let (_, own) = own_reservations(parsed, &settings, state_dir, now);
                if let Some(notice) = settings.seats.alone_notice(own, peak_kib).filter(|_| !told) {
                    eprintln!("cida nix: {notice}");
                    told = true;
                }
                let mut waiter = InotifyWaiter::new().map_err(NotBooked::Refused)?;
                let _ = waiter.add_watch(&dir);
                waiter
                    .wait(Some(Duration::from_millis(settings.wait_retry_ms)))
                    .map_err(NotBooked::Refused)?;
            }
        }
    }
}

/// Replace this process with the real nix. Never returns on success (on
/// unix); a failure prints the OS error and exits 127.
fn exec_real_nix(real: &Path, nix_args: &[String], booked: bool) -> i32 {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        let mut cmd = std::process::Command::new(real);
        cmd.args(nix_args);
        if booked {
            cmd.env(BOOKED_ENV, "1");
        }
        let err = cmd.exec();
        eprintln!("cida nix: cannot exec {}: {err}", real.display());
        127
    }
    #[cfg(not(unix))]
    {
        let _ = (real, nix_args, booked);
        eprintln!("cida nix: this command is only supported on unix");
        127
    }
}

/// `cida nix [-- <nix args>...]`, and (via `main`'s argv[0] handling) the same
/// binary invoked as `nix`. `args` are the arguments after `nix` (subcommand
/// form) or after `argv[0]` (shim form); `shim_mode` says which.
pub fn nix_main(args: &[String], shim_mode: bool, argv0: Option<String>) -> i32 {
    let settings_mode = "nix";

    // Re-entry first, before any parsing: a booked child re-entering the shim
    // execs the real nix with its arguments untouched — byte-identical
    // forwarding, no classifier run, no admission call. In `cida nix` form the
    // nix arguments follow `--`; in shim form every argument is a nix argument.
    if reentry_booked() {
        let nix_args: Vec<String> = if shim_mode {
            args.to_vec()
        } else {
            match args.iter().position(|a| a == "--") {
                Some(idx) => args[idx + 1..].to_vec(),
                None => args.to_vec(),
            }
        };
        let shim_dir = shim_dir_of(argv0.as_deref());
        return match resolve_real_nix(None, shim_dir.as_deref()) {
            Some(real) => exec_real_nix(&real, &nix_args, false),
            None => {
                eprintln!("cida nix: real nix not found on PATH");
                127
            }
        };
    }

    // Split shim flags from nix args. In `cida nix` form the nix arguments
    // follow `--` (or, leniently, a bare argument the parser would reject is
    // treated as the start of the nix arguments). In shim form a leading `--`
    // may precede the nix arguments; without one, the shim-local flags listed
    // below are peeled from the front and the first other argument starts the
    // nix arguments.
    let (head, nix_args): (Vec<String>, Vec<String>) = if shim_mode {
        match args.first().map(String::as_str) {
            Some("--") => (Vec::new(), args[1..].to_vec()),
            _ => {
                // Peel known shim-local/settings flags from the front until the
                // first unrecognized argument, which starts the nix args.
                const FLAG_VALS: &[&str] = &[
                    "--class",
                    "--real-nix",
                    "--check-mib",
                    "--build-mib",
                    "--wait-timeout-s",
                    "--state-dir",
                    "--config",
                    "--shared-dir",
                    "--priority",
                    "--proc-root",
                    "--cgroup-root",
                ];
                const FLAG_BOOLS: &[&str] = &["--wait", "--dry-run"];
                let mut cut = 0;
                let mut i = 0;
                while i < args.len() {
                    // --flag=value counts as one flag with its value attached.
                    let bare = args[i]
                        .split_once('=')
                        .map(|(f, _)| f.to_string())
                        .unwrap_or_else(|| args[i].clone());
                    if FLAG_BOOLS.contains(&bare.as_str()) {
                        i += 1;
                        cut = i;
                    } else if FLAG_VALS.contains(&bare.as_str()) {
                        i += if args[i].contains('=') { 1 } else { 2 };
                        cut = i;
                    } else {
                        break;
                    }
                }
                (args[..cut].to_vec(), args[cut..].to_vec())
            }
        }
    } else {
        match args.iter().position(|a| a == "--") {
            Some(idx) => (args[..idx].to_vec(), args[idx + 1..].to_vec()),
            None => (args.to_vec(), Vec::new()),
        }
    };

    let parsed_nix = match parse_nix_args(&head, settings_mode) {
        Ok(v) => v,
        Err(e) => return nix_usage_err(&e),
    };
    // `cida nix` without `--` and without nix args (e.g. bare `cida nix`):
    // there is nothing to forward; show usage instead of exec'ing a bare nix.
    // (Shim mode with no nix args forwards an empty argv to the real nix,
    // which prints its own usage — the stopgap's behaviour.)
    if !shim_mode && parsed_nix.rest.is_empty() && nix_args.is_empty() {
        // The head may itself have carried the nix args after a bare argument
        // the parser rejected — that was already a usage error above. An
        // all-flags invocation reaches here with nothing to run.
        if head.iter().all(|a| a.starts_with("--")) {
            return nix_usage_err("needs nix arguments after `--`");
        }
    }
    let nix_args: Vec<String> = if !shim_mode && !parsed_nix.rest.is_empty() {
        parsed_nix.rest.clone()
    } else {
        nix_args
    };
    let mut parsed_nix = parsed_nix;
    let state_dir = state_dir_from(parsed_nix.parsed.state_dir_flag.as_ref());
    // A machine whose shared directory cannot be used runs nothing that would book.
    let seats_error = use_seats(&mut parsed_nix.parsed, &state_dir).err();
    let parsed = &parsed_nix.parsed;
    let settings = &parsed.settings;
    let shim_dir = shim_dir_of(argv0.as_deref());
    let real = resolve_real_nix(parsed_nix.real_nix_flag.as_ref(), shim_dir.as_deref());

    let booking = classify(&nix_args, settings);
    let (class_name, mib) = match &booking {
        Some(b) => {
            let class = parsed_nix
                .class_override
                .clone()
                .unwrap_or_else(|| b.class.clone());
            // What the class needed before; the configured figure only while nothing is recorded.
            let measured = crate::admit::peaks::load(&state_dir).measured(&class, settings);
            let mib = measured.map_or(b.mib, |(kib, _)| kib.div_ceil(1024));
            (class, mib)
        }
        None => ("none".to_string(), 0),
    };

    if parsed_nix.dry_run {
        let Some(real) = real else {
            eprintln!("cida nix: real nix not found on PATH");
            return 2;
        };
        println!(
            "class={class_name} mib={mib} real-nix={} argv={}",
            real.display(),
            nix_args.join(" ")
        );
        let _ = std::io::stdout().flush();
        return 0;
    }

    let Some(real) = real else {
        eprintln!("cida nix: real nix not found on PATH");
        return 127;
    };

    if mib == 0 {
        return exec_real_nix(&real, &nix_args, false);
    }

    if let Some(e) = seats_error {
        seats_refusal(&e);
        return 3;
    }
    let prio = match priority_of(parsed.priority.as_deref()) {
        Ok(p) => p,
        Err(e) => return nix_usage_err(&e),
    };
    // Inside a run that holds at least as much, nix is part of that reservation.
    let covered = settings.seats.dir.as_deref().is_some_and(|dir| {
        let named = std::env::var(seats::HELD_ENV).ok();
        seats::enclosing(seats::scan(dir).unwrap_or_default(), named.as_deref())
            .is_some_and(|outer| mib.saturating_mul(1024) <= outer.peak_kib)
    });
    if covered {
        return exec_real_nix(&real, &nix_args, true);
    }

    match book_seat(parsed, &state_dir, &class_name, mib, prio) {
        Ok(()) => exec_real_nix(&real, &nix_args, true),
        Err(NotBooked::Refused(reason)) => {
            eprintln!("{}", refusal_line(&reason, &nix_args));
            exec_real_nix(&real, &nix_args, false)
        }
        Err(NotBooked::Seats(why)) => {
            seats_refusal(&why);
            3
        }
    }
}

/// The shim-mode entry point `main` calls when `argv[0]` names `nix` and the
/// first argument is not the `nix` subcommand.
pub fn nix_shim_main(argv0: String, args: &[String]) -> i32 {
    nix_main(args, true, Some(argv0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> Settings {
        Settings::default()
    }

    #[test]
    fn classify_table() {
        let s = settings();
        let b =
            |args: &[&str]| classify(&args.iter().map(|a| a.to_string()).collect::<Vec<_>>(), &s);
        assert_eq!(
            b(&["flake", "check"]),
            Some(Booking {
                class: "nix-flake-check".to_string(),
                mib: 30720
            })
        );
        assert_eq!(
            b(&["build", ".#x"]),
            Some(Booking {
                class: "nix".to_string(),
                mib: 4096
            })
        );
        assert_eq!(
            b(&["eval", ".#x"]),
            Some(Booking {
                class: "nix".to_string(),
                mib: 4096
            })
        );
        assert_eq!(b(&["--version"]), None);
        assert_eq!(b(&["fmt"]), None);
        assert_eq!(b(&["flake", "metadata"]), None);
        assert_eq!(b(&["rebuild"]), None);
        assert_eq!(b(&["evaluated"]), None);
        // flake check wins over build when both appear.
        assert_eq!(
            b(&["flake", "check", "--build", "x"]),
            Some(Booking {
                class: "nix-flake-check".to_string(),
                mib: 30720
            })
        );
        // Settings data resizes the booking.
        let mut s2 = settings();
        s2.nix_check_mib = 111;
        s2.nix_build_mib = 222;
        let args: Vec<String> = ["flake", "check"].iter().map(|a| a.to_string()).collect();
        assert_eq!(classify(&args, &s2).expect("check").mib, 111);
        let args: Vec<String> = ["build"].iter().map(|a| a.to_string()).collect();
        assert_eq!(classify(&args, &s2).expect("build").mib, 222);
    }

    #[test]
    fn word_boundaries() {
        assert!(contains_word("nix build .#x", "build"));
        assert!(contains_word("build", "build"));
        assert!(!contains_word("rebuild", "build"));
        assert!(!contains_word("evaluated", "eval"));
        assert!(!contains_word("my_build", "build"));
        assert!(contains_word("build-x", "build"));
        assert!(contains_word("flake check", "flake"));
        assert!(!contains_word("flake2 check", "flake"));
    }

    #[test]
    fn shim_argv0_detection() {
        assert!(is_shim_argv0("nix"));
        assert!(is_shim_argv0("/some/dir/nix"));
        assert!(!is_shim_argv0("cida"));
        assert!(!is_shim_argv0("/some/dir/cida"));
        assert!(!is_shim_argv0("nix2"));
        assert!(!is_shim_argv0(""));
    }

    #[test]
    fn find_real_nix_skips_shim_dir_and_self() {
        let root = std::env::temp_dir().join(format!("cida-nix-find-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let shim = root.join("shim");
        let real = root.join("real");
        std::fs::create_dir_all(&shim).expect("mkdir");
        std::fs::create_dir_all(&real).expect("mkdir");
        for d in [&shim, &real] {
            let p = d.join("nix");
            std::fs::write(&p, "x").expect("w");
            crate::test_exe::make_executable(&p);
        }
        let path_env = format!("{}:{}", shim.display(), real.display());
        let found = find_real_nix(&path_env, Some(&shim), None).expect("found");
        assert_eq!(found, real.join("nix"));
        // Without the exclusion the shim's own nix would come first.
        let found = find_real_nix(&path_env, None, None).expect("found");
        assert_eq!(found, shim.join("nix"));
        // An empty PATH finds nothing.
        assert_eq!(find_real_nix("", None, None), None);
        let _ = std::fs::remove_dir_all(&root);
    }
}
