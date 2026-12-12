use crate::config::{KernelArgs, KernelCommand};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::Command,
    time::Instant,
};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
enum Verdict {
    Good,
    Bad,
    Skip,
}

fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let result = Command::new("git")
        .current_dir(dir)
        .env("LC_ALL", "C")
        .args(args)
        .output()?;
    ensure!(
        result.status.success(),
        "git {}: {}{}",
        args[0],
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    Ok(String::from_utf8(result.stdout)?.trim().to_owned())
}

fn resolve(repo: &Path, rev: &str) -> Result<String> {
    git(
        repo,
        &[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{rev}^{{commit}}"),
        ],
    )
}

struct Run {
    out: PathBuf,
    tree: PathBuf,
    lock: File,
    state: State,
}

#[derive(Serialize, Deserialize)]
struct State {
    repo: PathBuf,
    good: String,
    bad: Option<String>,
    inputs: String,
    ccache_dir: Option<PathBuf>,
    jobs: usize,
    timeout: String,
    console_match: Vec<String>,
    completed: BTreeMap<String, Verdict>,
}

pub fn run(command: KernelCommand) -> Result<i32> {
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "KCONFIG_CONFIG",
    ] {
        ensure!(
            std::env::var_os(key).is_none(),
            "unset {key} before running kernel tests"
        );
    }
    for tool in ["make", "timeout", "vng", "qemu-system-x86_64"] {
        which::which(tool).with_context(|| format!("{tool} not found in PATH"))?;
    }
    File::options()
        .read(true)
        .write(true)
        .open("/dev/kvm")
        .context("open /dev/kvm")?;
    let (args, first, last) = match command {
        KernelCommand::Test { args, rev } => (args, rev, None),
        KernelCommand::Bisect { args, good, bad } => (args, good, Some(bad)),
        KernelCommand::Resume { out } => return Run::resume(out)?.execute(),
    };
    let repo = PathBuf::from(git(&args.repo, &["rev-parse", "--show-toplevel"])?);
    let first = resolve(&repo, &first)?;
    let last = last.map(|rev| resolve(&repo, &rev)).transpose()?;
    if let Some(bad) = &last {
        ensure!(
            first != *bad && git(&repo, &["merge-base", &first, bad])? == first,
            "--good must be a strict ancestor of --bad"
        );
    }
    Run::prepare(args, &repo, &first, last)?.execute()
}

// Kbuild and vng pass paths through make and shell command lines.
fn check_path(out: &Path) -> Result<&str> {
    let name = out.to_str().context("expected UTF-8 output path")?;
    ensure!(
        name.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b)),
        "use only letters, digits, /, ., _ and - in the output path"
    );
    Ok(name)
}

fn lock_run(out: &Path) -> Result<File> {
    let file = File::options()
        .read(true)
        .append(true)
        .create(true)
        .open(out.join("run.lock"))?;
    file.try_lock().context("kernel run is already active")?;
    Ok(file)
}

fn inputs(repo: &Path, out: &Path) -> Result<String> {
    git(
        repo,
        &[
            "hash-object",
            "--no-filters",
            out.join("baseline.config").to_str().unwrap(),
            out.join("input/repro.sh").to_str().unwrap(),
        ],
    )
}

fn check_cache() -> Result<()> {
    which::which("ccache").context("--ccache-dir requires ccache in PATH")?;
    ensure!(
        ["LLVM", "CROSS_COMPILE"]
            .iter()
            .all(|key| std::env::var_os(key).is_none_or(|s| s.is_empty())),
        "--ccache-dir requires a native GCC build"
    );
    Ok(())
}

impl Run {
    fn execute(mut self) -> Result<i32> {
        let code = if let Some(bad) = self.state.bad.clone() {
            self.bisect(&self.state.good.clone(), &bad)?;
            0
        } else {
            match self.test(1)? {
                Verdict::Good => 0,
                Verdict::Bad => 42,
                Verdict::Skip => 125,
            }
        };
        git(
            &self.state.repo,
            &["worktree", "remove", self.tree.to_str().unwrap()],
        )?;
        Ok(code)
    }

    fn checkpoint(&self) -> Result<()> {
        let tmp = self.out.join("bisect.json.tmp");
        fs::write(&tmp, serde_json::to_vec_pretty(&self.state)?)?;
        fs::rename(tmp, self.out.join("bisect.json"))?;
        Ok(())
    }

    fn resume(out: PathBuf) -> Result<Self> {
        let out = out.canonicalize()?;
        check_path(&out)?;
        let lock = lock_run(&out)?;
        let state: State = serde_json::from_slice(
            &fs::read(out.join("bisect.json")).context("missing bisection checkpoint")?,
        )?;
        ensure!(
            state.bad.is_some() && inputs(&state.repo, &out)? == state.inputs,
            "bisection inputs changed"
        );
        if state.ccache_dir.is_some() {
            check_cache()?;
        }
        let tree = out.join("linux");
        let common = ["rev-parse", "--path-format=absolute", "--git-common-dir"];
        ensure!(
            git(&tree, &["rev-parse", "--show-toplevel"])? == tree.to_str().unwrap()
                && git(&tree, &common)? == git(&state.repo, &common)?
                && git(&tree, &["rev-parse", "--abbrev-ref", "HEAD"])? == "HEAD"
                && git(&tree, &["status", "--porcelain"])?.is_empty(),
            "expected a clean detached kernel worktree at {}",
            tree.display()
        );
        git(&tree, &["bisect", "reset"])?;
        Ok(Self {
            out,
            tree,
            lock,
            state,
        })
    }

    fn prepare(args: KernelArgs, repo: &Path, first: &str, bad: Option<String>) -> Result<Self> {
        for text in &args.console_match {
            ensure!(
                !text.trim().is_empty() && !text.contains(['\n', '\r']),
                "--console-match requires a nonblank single-line fragment"
            );
        }
        let ccache_dir = if let Some(path) = args.ccache_dir {
            check_cache()?;
            fs::create_dir_all(&path)?;
            Some(path.canonicalize()?)
        } else {
            None
        };
        ensure!(
            args.config.as_ref().is_none_or(|p| p.is_file()) && args.test.is_file(),
            "expected --config and --test files"
        );
        let path = std::path::absolute(&args.out)?;
        let out = path
            .parent()
            .context("missing output parent")?
            .canonicalize()?
            .join(path.file_name().context("missing output name")?);
        ensure!(
            !out.starts_with(repo),
            "place --out outside the kernel checkout"
        );
        let name = check_path(&out)?;
        fs::create_dir(&out).with_context(|| format!("create new output directory {name}"))?;
        let lock = lock_run(&out)?;
        fs::create_dir(out.join("input"))?;
        fs::create_dir(out.join("build"))?;
        fs::copy(args.test, out.join("input/repro.sh"))?;
        if !args.console_match.is_empty() {
            fs::write(out.join("console-match.txt"), args.console_match.join("\n"))?;
        }
        let tree = out.join("linux");
        git(
            repo,
            &["worktree", "add", "--detach", tree.to_str().unwrap(), first],
        )?;
        let baseline = out.join("baseline.config");
        if let Some(config) = args.config {
            fs::copy(config, baseline)?;
        } else {
            println!("Generating guest config at {first}");
            let log = File::create(out.join("config.log"))?;
            let status = Command::new("vng")
                .current_dir(&tree)
                .env("KBUILD_OUTPUT", out.join("build"))
                .arg("--kconfig")
                .args(
                    [
                        "MODULES=n",
                        "CGROUPS=y",
                        "MEMCG=y",
                        "DETECT_HUNG_TASK=y",
                        "WERROR=n",
                        "DRM=n",
                        "SOUND=n",
                        "USB_SUPPORT=n",
                        "KVM=n",
                    ]
                    .map(|item| format!("--configitem=CONFIG_{item}")),
                )
                .stdout(log.try_clone()?)
                .stderr(log)
                .status()?;
            ensure!(
                status.success(),
                "guest config generation failed; see {}",
                out.join("config.log").display()
            );
            // vng 1.42 enables DWARF after applying --configitem overrides.
            fs::copy(out.join("build/.config"), &baseline)?;
            let status = Command::new("scripts/config")
                .current_dir(&tree)
                .arg("--file")
                .arg(&baseline)
                .args([
                    "-d",
                    "DEBUG_INFO_DWARF_TOOLCHAIN_DEFAULT",
                    "-e",
                    "DEBUG_INFO_NONE",
                ])
                .status()?;
            ensure!(status.success(), "failed to configure guest debug info");
        }
        let state = State {
            repo: repo.to_owned(),
            good: first.to_owned(),
            bad,
            inputs: inputs(repo, &out)?,
            completed: BTreeMap::new(),
            ccache_dir,
            jobs: args
                .jobs
                .unwrap_or(std::thread::available_parallelism()?)
                .get(),
            timeout: args.timeout.to_string(),
            console_match: args.console_match,
        };
        let run = Self {
            out,
            tree,
            lock,
            state,
        };
        if run.state.bad.is_some() {
            run.checkpoint()?;
        }
        Ok(run)
    }

    fn test(&self, repeat: usize) -> Result<Verdict> {
        let sha = resolve(&self.tree, "HEAD")?;
        let dir = self.out.join(&sha).join(Uuid::new_v4().to_string());
        fs::create_dir_all(&dir)?;
        let start = Instant::now();
        println!("Testing {sha} in {}", dir.display());
        let verdict = self.build_and_test(&sha, &dir, repeat)?;
        let summary = format!("{sha} {verdict:?} ({:.1}s)", start.elapsed().as_secs_f64());
        fs::write(dir.join("result"), &summary)?;
        println!("{summary}");
        Ok(verdict)
    }

    fn build_and_test(&self, sha: &str, dir: &Path, repeat: usize) -> Result<Verdict> {
        let build = self.out.join("build");
        let suffix = format!("-{}", &sha[..12]);
        let config = build.join(".config");
        fs::write(&config, fs::read(self.out.join("baseline.config"))?)?;
        let log = File::create(dir.join("build.log"))?;
        let mut modules = false;
        for target in ["olddefconfig", "bzImage", "modules"] {
            if target == "modules" && !modules {
                break;
            }
            println!("Building {target}");
            let mut make = Command::new("timeout");
            make.current_dir(&self.tree)
                // Keep the run locked if timeout outlives the runner.
                .stdin(self.lock.try_clone()?)
                .env("KBUILD_OUTPUT", &build)
                .env("LOCALVERSION", &suffix)
                .args([
                    "-k",
                    "10",
                    "3600",
                    "make",
                    &format!("-j{}", self.state.jobs),
                    target,
                ])
                .stdout(log.try_clone()?)
                .stderr(log.try_clone()?);
            if let Some(cache) = &self.state.ccache_dir {
                // Normalize DWARF compilation directories and ccache's relative __FILE__ paths.
                let flags = std::env::var("KCFLAGS").unwrap_or_default();
                make.env("CCACHE_DIR", cache)
                    .env("CCACHE_BASEDIR", &self.out)
                    .env(
                        "KCFLAGS",
                        format!(
                            "{flags} -fdebug-prefix-map={}=. -fmacro-prefix-map=../linux/=",
                            self.out.display()
                        ),
                    )
                    .arg("CC=ccache gcc");
            }
            let status = make.status()?;
            if !status.success() {
                eprintln!(
                    "{target}: {status}; see {}",
                    dir.join("build.log").display()
                );
                ensure!(matches!(status.code(), Some(2 | 124)), "build interrupted");
                return Ok(Verdict::Skip);
            }
            if target == "olddefconfig" {
                fs::copy(&config, dir.join("config"))?;
                modules = fs::read_to_string(&config)?
                    .lines()
                    .any(|s| s == "CONFIG_MODULES=y");
                if modules {
                    which::which("depmod").context("module builds require depmod in PATH")?;
                }
            }
        }
        if modules {
            // An unchanged modules.order can hide changed dependencies from vng.
            File::open(build.join("modules.order"))
                .context("missing modules.order after build")?
                .set_modified(std::time::SystemTime::now())?;
        }
        let release = fs::read_to_string(build.join("include/config/kernel.release"))?;
        ensure!(
            release.trim().contains(&suffix),
            "missing revision in kernel release"
        );
        let mut previous = None;
        for i in 1..=repeat {
            println!("Booting guest {i}/{repeat}");
            let verdict = self.guest(dir, i, release.trim(), &suffix)?;
            if verdict == Verdict::Skip || previous.is_some_and(|v| v != verdict) {
                return Ok(Verdict::Skip);
            }
            previous = Some(verdict);
        }
        previous.context("no guest attempts")
    }

    fn guest(&self, dir: &Path, i: usize, release: &str, suffix: &str) -> Result<Verdict> {
        let token = Uuid::new_v4();
        let script = if self.state.console_match.is_empty() {
            format!("echo {token}:$(uname -r)\nsh /mnt/repro.sh >&2\nrc=$?\necho {token}:$rc")
        } else {
            // Keep test output off the kernel console, even when it prints a stack trace.
            format!(
                r#"echo "<2>QTR-BEGIN:{token}:$(uname -r)" > /dev/kmsg || exit 125
sh /mnt/repro.sh 2>&1
rc=$?
echo "<2>QTR-END:{token}:$rc" > /dev/kmsg || exit 125"#
            )
        };
        let console = dir.join(format!("console-{i}.log"));
        let stdout = dir.join(format!("stdout-{i}.log"));
        let status = Command::new("timeout")
            .stdin(self.lock.try_clone()?)
            .current_dir(&self.tree)
            .env("KBUILD_OUTPUT", self.out.join("build"))
            .env("LOCALVERSION", suffix)
            .args([
                "-k",
                "5",
                &self.state.timeout,
                "vng",
                "--verbose",
                "--cpus",
                "2",
                "--memory",
                "1G",
                &format!("--rodir=/mnt={}/input", self.out.display()),
                "--exec",
                &script,
            ])
            .stdout(File::create(&stdout)?)
            .stderr(File::create(&console)?)
            .status()?;
        ensure!(
            matches!(status.code(), Some(0 | 124 | 255)),
            "vng: {status}; see {}",
            console.display()
        );
        if !self.state.console_match.is_empty() {
            return console_verdict(
                BufReader::new(File::open(console)?),
                token,
                release,
                &self.state.console_match,
                status.success(),
            );
        }
        if !status.success() {
            return Ok(Verdict::Skip);
        }
        for line in BufReader::new(File::open(console)?).split(b'\n') {
            if String::from_utf8_lossy(&line?).contains("Hypervisor detected: KVM") {
                return parse_result(&fs::read_to_string(stdout)?, token, release);
            }
        }
        bail!("KVM not detected in guest log")
    }

    // A probe must never satisfy the independent two-boot confirmation.
    fn step(&mut self, phase: &str, rev: &str, expected: Option<Verdict>) -> Result<Verdict> {
        let key = format!("{phase}:{rev}");
        if let Some(&saved) = self.state.completed.get(&key) {
            ensure!(
                expected.is_none_or(|v| v == saved),
                "invalid checkpoint for {key}"
            );
            println!("Restored {key} {saved:?}");
            return Ok(saved);
        }
        let verdict = if let Some(expected) = expected {
            git(&self.tree, &["checkout", "--detach", rev])?;
            ensure!(
                self.test(2)? == expected,
                "could not confirm {expected:?} at {rev}"
            );
            expected
        } else {
            self.test(1)?
        };
        self.state.completed.insert(key, verdict);
        self.checkpoint()?;
        Ok(verdict)
    }

    fn bisect(&mut self, good: &str, bad: &str) -> Result<()> {
        self.step("endpoint", good, Some(Verdict::Good))?;
        self.step("endpoint", bad, Some(Verdict::Bad))?;
        git(&self.tree, &["bisect", "start", bad, good])?;
        // Drive Git directly: a failed launcher must never become a bad vote.
        let mut skips = 0;
        let mut tested = std::collections::HashSet::new();
        let found = loop {
            let log = git(&self.tree, &["bisect", "log"])?;
            fs::write(self.out.join("bisect.log"), &log)?;
            if let Some(sha) = log
                .lines()
                .last()
                .and_then(|s| s.strip_prefix("# first 'bad' commit: ["))
                .and_then(|s| s.split_once(']'))
            {
                break resolve(&self.tree, sha.0)?;
            }
            let sha = resolve(&self.tree, "HEAD")?;
            ensure!(
                tested.insert(sha.clone()),
                "Git bisect stopped making progress; inspect bisect.log"
            );
            let vote = match self.step("probe", &sha, None)? {
                Verdict::Good => "good",
                Verdict::Bad => "bad",
                Verdict::Skip => "skip",
            };
            skips = if vote == "skip" { skips + 1 } else { 0 };
            let result = git(&self.tree, &["bisect", vote]);
            if result.is_err() || skips >= 3 {
                fs::write(
                    self.out.join("bisect.log"),
                    git(&self.tree, &["bisect", "log"])?,
                )?;
                result?;
                bail!("three consecutive skips; check the build and guest logs");
            }
        };
        git(&self.tree, &["bisect", "reset"])?;
        for parent in git(&self.tree, &["show", "-s", "--format=%P", &found])?.split_whitespace() {
            self.step("confirm", parent, Some(Verdict::Good))?;
        }
        self.step("confirm", &found, Some(Verdict::Bad))?;
        println!("First bad commit: {found}");
        Ok(())
    }
}

fn console_verdict(
    log: impl BufRead,
    token: Uuid,
    release: &str,
    patterns: &[String],
    clean: bool,
) -> Result<Verdict> {
    let begin = format!("QTR-BEGIN:{token}:");
    let end = format!("QTR-END:{token}:");
    let mut kvm = false;
    let mut started = false;
    let mut pending: Vec<_> = patterns.iter().collect();
    for bytes in log.split(b'\n') {
        let bytes = bytes?;
        let line = String::from_utf8_lossy(&bytes);
        let line = line.trim_end_matches('\r');
        if !started {
            kvm |= line.contains("Hypervisor detected: KVM");
            if let Some((_, actual)) = line.split_once(&begin) {
                ensure!(
                    kvm && actual == release,
                    "unexpected guest kernel or missing KVM"
                );
                started = true;
            }
            continue;
        }
        if let Some((_, status)) = line.split_once(&end) {
            return Ok(match (clean, status, pending.is_empty()) {
                (true, "0" | "42", true) => Verdict::Bad,
                (true, "0", false) => Verdict::Good,
                _ => Verdict::Skip,
            });
        }
        pending.retain(|text| !line.contains(text.as_str()));
    }
    ensure!(
        !clean,
        "missing guest console markers; check /dev/kmsg and console log level"
    );
    Ok(if started && pending.is_empty() {
        Verdict::Bad
    } else {
        Verdict::Skip
    })
}

fn parse_result(output: &str, token: Uuid, release: &str) -> Result<Verdict> {
    let mut lines = output.lines();
    ensure!(
        lines.next() == Some(format!("{token}:{release}").as_str()),
        "unexpected guest kernel"
    );
    let status = lines
        .next()
        .and_then(|s| s.strip_prefix(&format!("{token}:")))
        .context("missing guest result")?;
    ensure!(lines.next().is_none(), "extra guest result");
    Ok(match status {
        "0" => Verdict::Good,
        "42" => Verdict::Bad,
        _ => Verdict::Skip,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resume_replays_votes_but_requires_separate_confirmation() -> Result<()> {
        let root = std::env::temp_dir().join(format!("qtr-bisect-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        fs::create_dir_all(&repo)?;
        git(&repo, &["init", "-q"])?;
        for name in ["good", "first-bad", "bad"] {
            git(
                &repo,
                &[
                    "-c",
                    "user.name=test",
                    "-c",
                    "user.email=test@example.org",
                    "commit",
                    "--no-gpg-sign",
                    "--allow-empty",
                    "-qm",
                    name,
                ],
            )?;
        }
        let good = resolve(&repo, "HEAD~2")?;
        let found = resolve(&repo, "HEAD~1")?;
        let bad = resolve(&repo, "HEAD")?;
        let out = root.join("run");
        let script = root.join("script");
        fs::write(&script, "exit 0")?;
        let args = KernelArgs {
            repo: repo.clone(),
            test: script.clone(),
            config: Some(script),
            out: out.clone(),
            jobs: None,
            timeout: 1.try_into()?,
            console_match: vec![],
            ccache_dir: None,
        };
        let mut run = Run::prepare(args, &repo, &good, Some(bad.clone()))?;
        assert!(Run::resume(out.clone()).is_err());
        git(&run.tree, &["bisect", "start", &bad, &good])?;
        run.state.completed = BTreeMap::from([
            (format!("endpoint:{good}"), Verdict::Good),
            (format!("endpoint:{bad}"), Verdict::Bad),
            (format!("probe:{found}"), Verdict::Bad),
        ]);
        run.checkpoint()?;
        // Parallel tests may briefly inherit the file descriptor across fork.
        run.lock.unlock()?;
        drop(run);
        // No Makefile: the first uncached step fails before any guest boots.
        let mut resumed = Run::resume(out.clone())?;
        let err = resumed.bisect(&good, &bad).unwrap_err();
        assert!(
            err.to_string()
                .contains(&format!("could not confirm Good at {good}"))
        );
        assert!(
            fs::read_to_string(out.join("bisect.log"))?
                .contains(&format!("# first 'bad' commit: [{found}]"))
        );
        assert!(!out.join(found).exists() && !out.join(bad).exists());
        resumed.lock.unlock()?;
        fs::write(out.join("input/repro.sh"), "exit 42")?;
        let err = Run::resume(out).err().expect("changed input accepted");
        assert!(err.to_string().contains("inputs changed"));
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn console_requires_matching_boot_and_all_fragments_during_test() {
        let token = Uuid::new_v4();
        let begin = format!("Hypervisor detected: KVM\npanic\n[ 1.0] QTR-BEGIN:{token}:linux\r\n");
        let patterns = ["panic".to_owned(), "target_fn+".to_owned()];
        let check =
            |log: &str, clean| console_verdict(log.as_bytes(), token, "linux", &patterns, clean);
        let partial = format!("{begin}target_fn+0x12\n");
        let hit = format!("{partial}Kernel panic\n");
        assert_eq!(check(&hit, false).unwrap(), Verdict::Bad);
        assert_eq!(check(&partial, false).unwrap(), Verdict::Skip);
        assert_eq!(check("panic\ntarget_fn+\n", false).unwrap(), Verdict::Skip);
        assert!(check(&hit.replace(":linux", ":wrong"), false).is_err());
        assert!(check(&hit.replace("KVM", "TCG"), false).is_err());
        assert!(check(&partial, true).is_err());
        let end = format!("QTR-END:{token}:0\r\n");
        assert_eq!(
            check(&format!("{partial}{end}panic\n"), true).unwrap(),
            Verdict::Good
        );
        assert_eq!(check(&format!("{hit}{end}"), true).unwrap(), Verdict::Bad);
        assert_eq!(
            check(&format!("{hit}QTR-END:{token}:125\n"), true).unwrap(),
            Verdict::Skip
        );
        assert_eq!(
            check(&format!("{partial}QTR-END:{token}:42\n"), true).unwrap(),
            Verdict::Skip
        );
    }

    #[test]
    fn hung_task_requires_evidence_before_timeout() {
        let token = Uuid::new_v4();
        let log = format!("Hypervisor detected: KVM\nQTR-BEGIN:{token}:linux\n");
        let check = |log: &str| {
            console_verdict(
                log.as_bytes(),
                token,
                "linux",
                &["blocked for more than".into(), "io_schedule+".into()],
                false,
            )
            .unwrap()
        };
        assert_eq!(check(&log), Verdict::Skip);
        assert_eq!(
            check(&format!(
                "{log}INFO: task worker:88 blocked for more than 20 seconds.\nio_schedule+0x1/0x2\n"
            )),
            Verdict::Bad
        );
    }

    #[test]
    fn only_explicit_reproduction_votes_bad() {
        let token = Uuid::new_v4();
        let record = |status| format!("{token}:6.6-test\n{token}:{status}\n");
        for (status, expected) in [
            (0, Verdict::Good),
            (42, Verdict::Bad),
            (1, Verdict::Skip),
            (125, Verdict::Skip),
            (127, Verdict::Skip),
        ] {
            assert_eq!(
                parse_result(&record(status), token, "6.6-test").unwrap(),
                expected
            );
        }
        assert!(parse_result(&record(42), token, "wrong-kernel").is_err());
        assert!(parse_result(&record(42), Uuid::new_v4(), "6.6-test").is_err());
        assert!(parse_result(&format!("{token}:6.6-test\n"), token, "6.6-test").is_err());
        assert!(parse_result(&(record(0) + &record(42)), token, "6.6-test").is_err());
    }
}
