//! The peak of a job that runs without a scope of its own (no user manager: a CI job, a system
//! unit). Three readings, and the largest one counts:
//!
//! 1. the cgroup the job runs in, or the nearest one above it that has `memory.peak`, when the job
//!    is alone in it (only this process and its ancestors, in the whole subtree) before and after,
//!    and that peak rose while the command ran (a cgroup that outlives its jobs keeps the peak of an
//!    earlier one). What the cgroup held before the command started is not counted;
//! 2. the largest sum over the command's process tree, looked at every half second while it runs:
//!    anonymous memory, shared memory and swap, a shared page divided among those that hold it
//!    (`Pss` of `smaps_rollup`, else the resident sizes of `status`). It misses a shorter spike and file cache, and a
//!    process that left the tree;
//! 3. the largest single process among those that ended and were waited for, which the kernel keeps
//!    exactly, however short it lived. The kernel keeps it across `exec`, so it is the command's only
//!    where it is larger than before the command started.
//!
//! With a reading of the cgroup, nothing above its peak plus its swap peak is recorded; a figure above
//! the machine's memory is never recorded. Where all give nothing the run stays unmeasured. Nothing is moved and no controller is switched
//! on.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use nix::sys::resource::{getrusage, UsageWho};

use crate::admit::probe::{parse_mem_total, parse_proc_self_cgroup};
use crate::admit::reservations::{cgroup_dir, memory_peak_kib, swap_peak_kib};

const EVERY: Duration = Duration::from_millis(500);

/// Reading 3, in KiB; to be asked once the command has been waited for.
pub fn largest_child_kib() -> u64 {
    getrusage(UsageWho::RUSAGE_CHILDREN)
        .map_or(0, |usage| u64::try_from(usage.max_rss()).unwrap_or(0))
}

/// The cgroup that is read, as it was before the command started.
#[derive(Debug)]
struct Group {
    dir: PathBuf,
    peak: u64,
    current: u64,
    swap_peak: u64,
    swap_current: u64,
}

#[derive(Debug)]
pub struct Meter {
    proc_root: PathBuf,
    me: u32,
    /// [`largest_child_kib`] before the command: what this process inherited from its earlier self.
    before: u64,
    group: Result<Group, &'static str>,
    sampler: Option<(mpsc::Sender<()>, JoinHandle<u64>)>,
}

/// The parent of a process: field 4 of its `stat`.
fn parent(proc_root: &Path, pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(proc_root.join(pid.to_string()).join("stat")).ok()?;
    let fields = stat.get(stat.rfind(')')? + 1..)?;
    fields.split_whitespace().nth(1)?.parse().ok()
}

/// Every process of the cgroup `dir` and of all below it is one of `family`.
fn only(dir: &Path, family: &[u32]) -> bool {
    let Ok(procs) = std::fs::read_to_string(dir.join("cgroup.procs")) else {
        return false;
    };
    let mut listed = procs.lines().map(|l| l.trim().parse::<u32>().ok());
    if !listed.all(|pid| pid.is_some_and(|p| family.contains(&p))) {
        return false;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().all(|entry| {
        !entry.file_type().is_ok_and(|kind| kind.is_dir()) || only(&entry.path(), family)
    })
}

/// Nobody but this process and its ancestors is in `dir` or below.
fn alone(dir: &Path, proc_root: &Path, me: u32) -> bool {
    let mut family = vec![me];
    let mut at = me;
    while let Some(up) = parent(proc_root, at).filter(|p| *p > 0 && !family.contains(p)) {
        family.push(up);
        at = up;
    }
    only(dir, &family)
}

/// A one-number cgroup file in KiB, 0 where it is not there.
fn current_kib(dir: &Path, file: &str) -> u64 {
    std::fs::read_to_string(dir.join(file))
        .ok()
        .and_then(|text| text.trim().parse::<u64>().ok())
        .map_or(0, |bytes| bytes / 1024)
}

impl Group {
    fn find(proc_root: &Path, cgroup_root: &Path, me: u32) -> Result<Group, &'static str> {
        let own = std::fs::read_to_string(proc_root.join("self/cgroup"))
            .ok()
            .and_then(|c| parse_proc_self_cgroup(&c))
            .ok_or("the own cgroup is unreadable")?;
        let mut dir = cgroup_dir(cgroup_root, &own);
        let peak = loop {
            if let Some(peak) = memory_peak_kib(&dir) {
                break peak;
            }
            if dir == cgroup_root || !dir.pop() || !dir.starts_with(cgroup_root) {
                return Err("no cgroup of the job has memory.peak");
            }
        };
        if !alone(&dir, proc_root, me) {
            return Err("the job is not alone in its cgroup");
        }
        Ok(Group {
            peak,
            current: current_kib(&dir, "memory.current"),
            swap_peak: swap_peak_kib(&dir),
            swap_current: current_kib(&dir, "memory.swap.current"),
            dir,
        })
    }

    /// What the command added at its largest, and the most the cgroup ever held with what it
    /// swapped, both in KiB.
    fn growth(&self, proc_root: &Path, me: u32) -> Result<(u64, u64), &'static str> {
        if !alone(&self.dir, proc_root, me) {
            return Err("the job is not alone in its cgroup");
        }
        let after = memory_peak_kib(&self.dir)
            .filter(|after| *after > self.peak)
            .ok_or("the cgroup's peak did not rise, so it is an earlier step's")?;
        let swapped = Some(swap_peak_kib(&self.dir))
            .filter(|swap| *swap > self.swap_peak)
            .map_or(0, |swap| swap.saturating_sub(self.swap_current));
        Ok((
            after.saturating_sub(self.current).saturating_add(swapped),
            after.saturating_add(swap_peak_kib(&self.dir)),
        ))
    }
}

/// Anonymous memory, shared memory and swap of every process below `me`, in KiB.
fn tree_kib(proc_root: &Path, me: u32) -> u64 {
    let Ok(entries) = std::fs::read_dir(proc_root) else {
        return 0;
    };
    let parents: HashMap<u32, u32> = entries
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok())
        .filter_map(|pid| Some((pid, parent(proc_root, pid)?)))
        .collect();
    let below = |pid: u32| {
        let mut at = pid;
        // Bounded: a list that was read while processes came and went may hold a loop.
        for _ in 0..parents.len() {
            match parents.get(&at) {
                Some(&up) if up == me => return true,
                Some(&up) => at = up,
                None => break,
            }
        }
        false
    };
    let held = |pid: u32| -> u64 {
        let dir = proc_root.join(pid.to_string());
        let sum = |file: &str, names: [&str; 3]| {
            let text = std::fs::read_to_string(dir.join(file)).ok()?;
            Some(
                text.lines()
                    .filter_map(|line| line.split_once(':'))
                    .filter(|(name, _)| names.contains(name))
                    .filter_map(|(_, value)| value.split_whitespace().next()?.parse::<u64>().ok())
                    .sum(),
            )
        };
        sum("smaps_rollup", ["Pss_Anon", "Pss_Shmem", "SwapPss"])
            .or_else(|| sum("status", ["RssAnon", "RssShmem", "VmSwap"]))
            .unwrap_or(0)
    };
    parents
        .keys()
        .filter(|p| below(**p))
        .map(|p| held(*p))
        .sum()
}

impl Meter {
    /// Before the command starts. `before` is [`largest_child_kib`] at that moment.
    pub fn begin(proc_root: &Path, cgroup_root: &Path, me: u32, before: u64) -> Meter {
        let group = Group::find(proc_root, cgroup_root, me);
        let (stop, stopped) = mpsc::channel();
        let root = proc_root.to_path_buf();
        let sampler = std::thread::spawn(move || {
            let mut most = 0;
            loop {
                let looked = Instant::now();
                most = most.max(tree_kib(&root, me));
                // `smaps_rollup` costs time in proportion to the memory looked at: waiting ten
                // times as long as the look took keeps it below a tenth of a core.
                let wait = EVERY.max(looked.elapsed().saturating_mul(10));
                if stopped.recv_timeout(wait) != Err(RecvTimeoutError::Timeout) {
                    return most;
                }
            }
        });
        Meter {
            proc_root: proc_root.to_path_buf(),
            me,
            before,
            group,
            sampler: Some((stop, sampler)),
        }
    }

    /// The peak in KiB once the command has ended, or why there is none. `largest` is
    /// [`largest_child_kib`].
    pub fn end(mut self, largest: u64) -> Result<u64, &'static str> {
        let sampled = self.sampler.take().map_or(0, |(stop, sampler)| {
            drop(stop);
            sampler.join().unwrap_or(0)
        });
        let own = if largest > self.before { largest } else { 0 };
        let processes = sampled.max(own);
        let grown = self
            .group
            .as_ref()
            .map_err(|why| *why)
            .and_then(|group| group.growth(&self.proc_root, self.me));
        let kib = match grown {
            Ok((grown, most)) if grown.max(processes) > 0 => grown.max(processes).min(most),
            Ok(_) => return Err("the cgroup did not grow and no process was seen"),
            Err(_) if processes > 0 => processes,
            Err(why) => return Err(why),
        };
        let total = std::fs::read_to_string(self.proc_root.join("meminfo"))
            .ok()
            .and_then(|text| parse_mem_total(&text));
        if total.is_some_and(|total| kib > total) {
            return Err("the reading is above the memory of the machine");
        }
        Ok(kib)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Tree(PathBuf);

    impl Tree {
        fn new(name: &str) -> Tree {
            let root =
                std::env::temp_dir().join(format!("cida-meter-{}-{name}", std::process::id()));
            crate::testsupport::gone_with_the_test(&root);
            let _ = std::fs::remove_dir_all(&root);
            let tree = Tree(root);
            tree.write("proc/self/cgroup", "0::/unit/job\n");
            // 30 was started by 20, 20 by 1.
            tree.write("proc/30/stat", "30 (cida x) S 20 1 1\n");
            tree.write("proc/20/stat", "20 (sh) S 1 1 1\n");
            tree.write("cg/unit/job/memory.current", "1048576\n");
            tree.write("cg/unit/job/memory.peak", "2097152\n");
            tree.write("cg/unit/job/cgroup.procs", "20\n30\n");
            tree
        }

        fn write(&self, file: &str, text: &str) {
            let path = self.0.join(file);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
            std::fs::write(path, text).expect("write");
        }

        fn begin(&self) -> Meter {
            Meter::begin(&self.0.join("proc"), &self.0.join("cg"), 30, 0)
        }

        /// A process of the command, with `anon` KiB.
        fn child(&self, pid: u32, parent: u32, anon: u64) {
            self.write(
                &format!("proc/{pid}/stat"),
                &format!("{pid} (x) S {parent} 1 1\n"),
            );
            self.write(
                &format!("proc/{pid}/status"),
                &format!("Name:\tx\nRssAnon:\t{anon} kB\nRssFile:\t999 kB\nVmSwap:\t1 kB\n"),
            );
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn the_growth_of_the_own_cgroup_counts_when_its_peak_rose() {
        let tree = Tree::new("own");
        tree.write("cg/unit/job/memory.swap.peak", "0\n");
        let meter = tree.begin();
        tree.write("cg/unit/job/memory.peak", "5242880\n");
        tree.write("cg/unit/job/memory.swap.peak", "1048576\n");
        // Not the 1 GiB it held before; with what went to swap.
        assert_eq!(meter.end(0), Ok(4096 + 1024));
        // The peak of an earlier step stays where it was.
        let meter = tree.begin();
        assert!(meter.end(0).expect_err("same").contains("did not rise"));
        // A process that was too short to be sampled still counts.
        assert_eq!(tree.begin().end(900), Ok(900));
    }

    #[test]
    fn a_stranger_anywhere_below_leaves_only_the_process_tree() {
        let tree = Tree::new("stranger");
        tree.write("cg/unit/job/x/cgroup.procs", "");
        tree.write("cg/unit/job/x/y/cgroup.procs", "99\n");
        let meter = tree.begin();
        tree.write("cg/unit/job/memory.peak", "9437184\n");
        assert!(meter.end(0).expect_err("stranger").contains("not alone"));
        // The command's own processes are still counted, its children's children too.
        tree.child(40, 30, 500);
        tree.child(41, 40, 200);
        tree.child(99, 1, 100_000);
        assert_eq!(tree.begin().end(0), Ok(702));
    }

    #[test]
    fn shared_pages_count_once_and_never_above_the_cgroups_own_peak() {
        let tree = Tree::new("shared");
        // Six forks of one worker: each holds all of it, and a sixth of it is its share.
        for pid in 40..46 {
            tree.child(pid, 30, 300_000);
            tree.write(
                &format!("proc/{pid}/smaps_rollup"),
                "Rss: 300000 kB\nPss: 60000 kB\nPss_Anon: 40000 kB\nPss_Shmem: 10000 kB\nPss_File: 9 kB\nSwapPss: 0 kB\n",
            );
        }
        tree.write(
            "cg/unit/job/cgroup.procs",
            "20\n30\n40\n41\n42\n43\n44\n45\n",
        );
        tree.write("cg/unit/job/x/cgroup.procs", "99\n");
        assert_eq!(tree.begin().end(0), Ok(300_000));
        // Without smaps_rollup the resident sizes are all there is; the cgroup's peak bounds them.
        std::fs::remove_dir_all(tree.0.join("cg/unit/job/x")).expect("rm");
        for pid in 40..46 {
            std::fs::remove_file(tree.0.join(format!("proc/{pid}/smaps_rollup"))).expect("rm");
        }
        for pid in 40..46 {
            tree.child(pid, 30, 600_000);
        }
        // The workers have left the cgroup when the command has ended.
        tree.write("cg/unit/job/cgroup.procs", "20\n30\n");
        let meter = tree.begin();
        tree.write("cg/unit/job/memory.peak", "3221225472\n");
        tree.write("cg/unit/job/memory.swap.peak", "1048576\n");
        // 6 x 600001 KiB read; the cgroup never held more than 3 GiB and 1 MiB of swap.
        assert_eq!(meter.end(0), Ok(3_145_728 + 1024));
    }

    #[test]
    fn a_child_from_before_the_command_and_a_figure_above_the_machine_are_not_recorded() {
        let tree = Tree::new("exec");
        tree.write("cg/unit/job/x/cgroup.procs", "99\n");
        let begin = |before| Meter::begin(&tree.0.join("proc"), &tree.0.join("cg"), 30, before);
        // The reading survived exec: the same after the command as before it.
        assert!(begin(700_000).end(700_000).is_err());
        assert_eq!(begin(700_000).end(700_001), Ok(700_001));
        tree.write("proc/meminfo", "MemTotal: 500000 kB\n");
        assert!(begin(0)
            .end(500_001)
            .expect_err("above")
            .contains("above the memory"));
        assert_eq!(begin(0).end(500_000), Ok(500_000));
    }

    #[test]
    fn the_nearest_cgroup_above_with_a_peak_is_read_if_the_job_is_alone_in_it() {
        let tree = Tree::new("above");
        tree.write("proc/self/cgroup", "0::/unit/job/step\n");
        tree.write("cg/unit/job/cgroup.procs", "20\n");
        tree.write("cg/unit/job/step/cgroup.procs", "30\n");
        let meter = tree.begin();
        tree.write("cg/unit/job/memory.peak", "3145728\n");
        assert_eq!(meter.end(0), Ok(2048));
        // No peak anywhere: unmeasured, not zero.
        std::fs::remove_file(tree.0.join("cg/unit/job/memory.peak")).expect("rm");
        assert!(tree.begin().end(0).expect_err("none").contains("no cgroup"));
    }
}
