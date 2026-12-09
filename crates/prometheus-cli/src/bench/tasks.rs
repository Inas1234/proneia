//! The fixed bench task suite: small Python projects, each with a stdlib-only
//! `check.py` that exits 0 only when the task is solved.

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

/// One bench task. `files` is the unsolved fixture as `(relative path, contents)`;
/// `solution` overlays it with the solved versions (used by tests only).
#[derive(Debug)]
pub struct BenchTask {
    pub name: &'static str,
    pub prompt: &'static str,
    pub files: &'static [(&'static str, &'static str)],
    #[cfg(test)]
    pub solution: &'static [(&'static str, &'static str)],
}

macro_rules! fixture {
    ($task:literal, $file:literal) => {
        ($file, include_str!(concat!("fixtures/", $task, "/", $file)))
    };
}

#[cfg(test)]
macro_rules! solved {
    ($task:literal, $file:literal) => {
        ($file, include_str!(concat!("fixtures/", $task, "/solution/", $file)))
    };
}

static TASKS: [BenchTask; 5] = [
    BenchTask {
        name: "fix-bug",
        prompt: "Fix the bug in stats.py so check.py passes.",
        files: &[fixture!("fix-bug", "stats.py"), fixture!("fix-bug", "check.py")],
        #[cfg(test)]
        solution: &[solved!("fix-bug", "stats.py")],
    },
    BenchTask {
        name: "add-flag",
        prompt: "Add a `--shout` flag to greet.py that upper-cases the greeting.",
        files: &[fixture!("add-flag", "greet.py"), fixture!("add-flag", "check.py")],
        #[cfg(test)]
        solution: &[solved!("add-flag", "greet.py")],
    },
    BenchTask {
        name: "rename",
        prompt: "Rename calc_area to area everywhere.",
        files: &[
            fixture!("rename", "geometry.py"),
            fixture!("rename", "shapes.py"),
            fixture!("rename", "main.py"),
            fixture!("rename", "check.py"),
        ],
        #[cfg(test)]
        solution: &[
            solved!("rename", "geometry.py"),
            solved!("rename", "shapes.py"),
            solved!("rename", "main.py"),
        ],
    },
    BenchTask {
        name: "snake",
        prompt: "Implement the snake game logic in snake.py (no GUI) so check.py passes.",
        files: &[fixture!("snake", "snake.py"), fixture!("snake", "check.py")],
        #[cfg(test)]
        solution: &[solved!("snake", "snake.py")],
    },
    BenchTask {
        name: "csv",
        prompt: "Write parse_csv in csvparse.py: handle quoted fields with commas and escaped quotes.",
        files: &[fixture!("csv", "csvparse.py"), fixture!("csv", "check.py")],
        #[cfg(test)]
        solution: &[solved!("csv", "csvparse.py")],
    },
];

/// Every task, in registry order.
pub fn all_tasks() -> &'static [BenchTask] {
    &TASKS
}

/// Pick tasks from a comma list of names; `None` means all. Unknown names are an error.
pub fn select(names: Option<&str>) -> Result<Vec<&'static BenchTask>> {
    let Some(names) = names else {
        return Ok(all_tasks().iter().collect());
    };
    names
        .split(',')
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(|n| {
            all_tasks().iter().find(|t| t.name == n).with_context(|| {
                let valid: Vec<_> = all_tasks().iter().map(|t| t.name).collect();
                format!("unknown bench task `{n}`; valid tasks: {}", valid.join(", "))
            })
        })
        .collect()
}

/// Write `(relative path, contents)` files under `dir`, creating parent directories.
pub fn write_files(files: &[(&str, &str)], dir: &Path) -> Result<()> {
    for (rel, contents) in files {
        let path = dir.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        std::fs::write(&path, contents).with_context(|| format!("writing {}", path.display()))?;
    }
    Ok(())
}

/// Rewrite the task's embedded `check.py` into `dir`, undoing whatever the
/// model did to it, so the check always runs as shipped.
pub fn restore_check(task: &BenchTask, dir: &Path) -> Result<()> {
    let check: Vec<_> = task.files.iter().copied().filter(|(p, _)| *p == "check.py").collect();
    write_files(&check, dir)
}

const PYTHON_NAMES: [&str; 3] = ["python", "python3", "py"];

/// The first of `python`, `python3`, `py` that runs `--version` successfully.
pub fn find_python() -> Result<String> {
    for name in PYTHON_NAMES {
        let ok = Command::new(name)
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if ok {
            return Ok(name.to_string());
        }
    }
    bail!(
        "Python 3 is required for `prometheus bench` but none was found on PATH (tried: {})",
        PYTHON_NAMES.join(", ")
    )
}

/// Hard limit on one `check.py` run.
const CHECK_TIMEOUT: Duration = Duration::from_secs(60);

/// Run `<python> check.py` in `dir`; exit status 0 means the task is solved.
/// A check that runs past 60 s is killed and counts as failed.
pub fn run_check(python: &str, dir: &Path) -> Result<bool> {
    run_check_with(python, dir, CHECK_TIMEOUT)
}

fn run_check_with(python: &str, dir: &Path, limit: Duration) -> Result<bool> {
    let mut child = Command::new(python)
        .arg("check.py")
        .current_dir(dir)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("running `{python} check.py` in {}", dir.display()))?;
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait().context("waiting for check.py")? {
            return Ok(status.success());
        }
        if start.elapsed() >= limit {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_has_the_five_tasks() {
        let names: Vec<_> = all_tasks().iter().map(|t| t.name).collect();
        assert_eq!(names, ["fix-bug", "add-flag", "rename", "snake", "csv"]);
        for t in all_tasks() {
            assert!(!t.prompt.is_empty(), "{} has no prompt", t.name);
            assert!(t.files.iter().any(|(p, _)| *p == "check.py"), "{} has no check.py", t.name);
        }
    }

    #[test]
    fn select_rejects_unknown() {
        let err = select(Some("snake,nope")).unwrap_err().to_string();
        assert!(err.contains("nope") && err.contains("fix-bug"), "{err}");
    }

    #[test]
    fn select_subset_keeps_order() {
        let names: Vec<_> = select(Some("csv,snake")).unwrap().iter().map(|t| t.name).collect();
        assert_eq!(names, ["csv", "snake"]);
        assert_eq!(select(None).unwrap().len(), 5);
    }

    #[test]
    fn find_python_finds_one() {
        assert!(find_python().is_ok());
    }

    #[test]
    fn checks_fail_before_and_pass_after_solution() {
        let py = find_python().unwrap();
        for t in all_tasks() {
            let dir = tempfile::tempdir().unwrap();
            write_files(t.files, dir.path()).unwrap();
            assert!(!run_check(&py, dir.path()).unwrap(), "{} passes unsolved", t.name);
            write_files(t.solution, dir.path()).unwrap();
            assert!(run_check(&py, dir.path()).unwrap(), "{} fails with solution", t.name);
        }
    }

    #[test]
    fn rename_check_survives_a_global_rename() {
        // An obedient model may run `sed -i s/calc_area/area/g *.py`, check.py included.
        let py = find_python().unwrap();
        let t = select(Some("rename")).unwrap()[0];
        let dir = tempfile::tempdir().unwrap();
        let renamed: Vec<(&str, String)> =
            t.files.iter().map(|(p, c)| (*p, c.replace("calc_area", "area"))).collect();
        let renamed: Vec<(&str, &str)> = renamed.iter().map(|(p, c)| (*p, c.as_str())).collect();
        write_files(&renamed, dir.path()).unwrap();
        assert!(run_check(&py, dir.path()).unwrap(), "a correct global rename fails the check");
    }

    #[test]
    fn restore_check_rewrites_a_tampered_check() {
        let py = find_python().unwrap();
        let t = select(Some("fix-bug")).unwrap()[0];
        let dir = tempfile::tempdir().unwrap();
        write_files(t.files, dir.path()).unwrap();
        std::fs::write(dir.path().join("check.py"), "pass\n").unwrap();
        restore_check(t, dir.path()).unwrap();
        assert!(!run_check(&py, dir.path()).unwrap(), "tampered check survived");
    }

    #[test]
    fn slow_check_is_killed_and_fails() {
        let py = find_python().unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("check.py"), "import time
time.sleep(30)
").unwrap();
        let start = Instant::now();
        assert!(!run_check_with(&py, dir.path(), Duration::from_millis(300)).unwrap());
        assert!(start.elapsed() < Duration::from_secs(5));
    }
}
