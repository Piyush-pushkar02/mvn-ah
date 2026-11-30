//! Spawns Maven, merges stdout/stderr into one ordered stream, feeds the
//! parser/renderer and writes the raw log.

use crate::cache;
use crate::notify;
use crate::parser::Parser;
use crate::progress::Progress;
use crate::render::{fmt_dur, Opts, Renderer};
use crate::runtime::{self, RuntimeInfo};
use crate::stuck::StuckCfg;
use std::env;
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static SIGINTS: AtomicUsize = AtomicUsize::new(0);

enum Msg {
    Line(String),
    Eof,
    Runtime(Option<RuntimeInfo>),
}

/// `$MVN_AH_MVN`, else `./mvnw` in cwd or the nearest ancestor, else `mvn`.
pub fn resolve_maven() -> String {
    if let Ok(m) = env::var("MVN_AH_MVN") {
        if !m.is_empty() {
            return m;
        }
    }
    if let Ok(cwd) = env::current_dir() {
        let mut dir: Option<&Path> = Some(&cwd);
        while let Some(d) = dir {
            let w = d.join("mvnw");
            if w.is_file() {
                return w.to_string_lossy().into_owned();
            }
            dir = d.parent();
        }
    }
    "mvn".to_string()
}

/// Is `-B` / `--batch-mode` (possibly bundled, e.g. `-Bq`) already present?
fn has_batch(args: &[String]) -> bool {
    args.iter().any(|a| {
        a == "--batch-mode"
            || (a.starts_with('-')
                && !a.starts_with("--")
                && a.len() > 1
                && a[1..].chars().all(|c| "BVeoqUXhvNncC".contains(c))
                && a.contains('B'))
    })
}

/// User args, preceded by the flags that make Maven's output parseable
/// (`color` is only used by `--ah-verbose`, which echoes Maven's own colours).
pub fn build_args(user: &[String], color: bool) -> Vec<String> {
    let mut v = Vec::new();
    if !has_batch(user) {
        v.push("-B".to_string());
    }
    if !user.iter().any(|a| a.starts_with("-Dstyle.color")) {
        v.push(format!(
            "-Dstyle.color={}",
            if color { "always" } else { "never" }
        ));
    }
    v.extend(user.iter().cloned());
    v
}

/// Invocations whose whole point is their raw output.
pub fn wants_passthrough(args: &[String]) -> bool {
    args.iter().any(|a| {
        matches!(
            a.as_str(),
            "-v" | "-version" | "--version" | "-h" | "--help" | "-X" | "--debug"
        )
    })
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn timestamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let (y, m, d) = civil_from_days(secs.div_euclid(86_400));
    let t = secs.rem_euclid(86_400);
    format!(
        "{y:04}{m:02}{d:02}-{:02}{:02}{:02}",
        t / 3600,
        (t / 60) % 60,
        t % 60
    )
}

/// `$MVN_AH_LOG`, else `$TMPDIR/mvn-ah/<cwd-basename>-<UTC timestamp>.log`.
pub fn log_path() -> PathBuf {
    if let Ok(p) = env::var("MVN_AH_LOG") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    let base = env::current_dir()
        .ok()
        .and_then(|d| d.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "maven".to_string());
    env::temp_dir()
        .join("mvn-ah")
        .join(format!("{base}-{}.log", timestamp()))
}

fn exit_code(status: std::process::ExitStatus) -> i32 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            return 128 + sig;
        }
    }
    status.code().unwrap_or(1)
}

fn spawn_reader<R: std::io::Read + Send + 'static>(r: R, tx: mpsc::Sender<Msg>) {
    std::thread::spawn(move || {
        let mut rd = BufReader::new(r);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match rd.read_until(b'\n', &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    while matches!(buf.last(), Some(b'\n' | b'\r')) {
                        buf.pop();
                    }
                    let line = String::from_utf8_lossy(&buf).into_owned();
                    if tx.send(Msg::Line(line)).is_err() {
                        return;
                    }
                }
            }
        }
        let _ = tx.send(Msg::Eof);
    });
}

/// `<maven> -v` with a hard timeout; any failure yields `None`.
fn probe_runtime(mvn: &str) -> Option<RuntimeInfo> {
    use std::io::Read;
    let mut child = Command::new(mvn)
        .arg("-v")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let mut text = String::new();
    child.stdout.take()?.read_to_string(&mut text).ok()?;
    runtime::parse_version_output(&text)
}

/// Pure passthrough: no flags added, no formatting, no log.
pub fn run_raw(user_args: &[String]) -> i32 {
    let mvn = resolve_maven();
    match Command::new(&mvn).args(user_args).status() {
        Ok(s) => exit_code(s),
        Err(e) => {
            eprintln!("mvn-ah: cannot run '{mvn}': {e}");
            127
        }
    }
}

fn color_enabled(tty: bool, dumb: bool) -> bool {
    let set = |k: &str| env::var(k).map(|v| !v.is_empty()).unwrap_or(false);
    if set("NO_COLOR") {
        return false;
    }
    if env::var("CLICOLOR_FORCE")
        .map(|v| !v.is_empty() && v != "0")
        .unwrap_or(false)
    {
        return true;
    }
    if env::var("CLICOLOR").map(|v| v == "0").unwrap_or(false) {
        return false;
    }
    tty && !dumb
}

pub struct Mode {
    pub goals: bool,
    pub verbose: bool,
}

fn env_flag(k: &str) -> bool {
    env::var(k)
        .map(|v| !v.is_empty() && v != "0")
        .unwrap_or(false)
}

fn utf8_locale() -> bool {
    ["LC_ALL", "LC_CTYPE", "LANG"]
        .iter()
        .filter_map(|k| env::var(k).ok())
        .find(|v| !v.is_empty())
        .map(|v| {
            let v = v.to_ascii_lowercase();
            v.contains("utf-8") || v.contains("utf8")
        })
        .unwrap_or(false)
}

pub fn run(user_args: Vec<String>, mode: Mode) -> i32 {
    let tty = std::io::stdout().is_terminal();
    let dumb = env::var("TERM").map(|t| t == "dumb").unwrap_or(false);
    let parallel = user_args
        .iter()
        .any(|a| a == "--threads" || a.starts_with("--threads=") || a.starts_with("-T"));
    let mvn = resolve_maven();
    let color = color_enabled(tty, dumb);
    let verbose = mode.verbose || env_flag("MVN_AH_VERBOSE");
    let args = build_args(&user_args, verbose && tty && color);

    let log_path = log_path();
    if let Some(dir) = log_path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let mut log: Box<dyn Write> = match File::create(&log_path) {
        Ok(f) => Box::new(BufWriter::new(f)),
        Err(e) => {
            eprintln!("mvn-ah: cannot write log {}: {e}", log_path.display());
            Box::new(std::io::sink())
        }
    };

    let _ = ctrlc::set_handler(|| {
        SIGINTS.fetch_add(1, Ordering::SeqCst);
    });

    let mut child = match Command::new(&mvn)
        .args(&args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!("mvn-ah: cannot run '{mvn}': {e}");
            return 127;
        }
    };

    let (tx, rx) = mpsc::channel();
    spawn_reader(child.stdout.take().unwrap(), tx.clone());
    spawn_reader(child.stderr.take().unwrap(), tx.clone());
    {
        // Which Maven / Java really runs: asked in parallel, never delays the build.
        let (mvn, tx) = (mvn.clone(), tx);
        std::thread::spawn(move || {
            let _ = tx.send(Msg::Runtime(probe_runtime(&mvn)));
        });
    }
    let java_home_set = env::var_os("JAVA_HOME")
        .map(|v| !v.is_empty())
        .unwrap_or(false);

    let cwd = env::current_dir().unwrap_or_default();
    let key = cache::args_key(&user_args);
    let hist_path = cache::project_file(&cwd);
    let history = hist_path
        .as_ref()
        .map(|p| cache::load(p, &key))
        .unwrap_or_default();
    let baseline = hist_path.as_ref().and_then(|p| cache::load_exact(p, &key));
    let mut class_hist = std::collections::HashMap::new();
    for m in &history {
        for c in &m.classes {
            class_hist.insert(c.name.clone(), c.secs);
        }
    }
    let live = tty && !dumb && !verbose;
    let mut renderer = Renderer::new(
        Box::new(std::io::BufWriter::new(std::io::stdout())),
        Opts {
            color,
            live,
            parallel,
            bars: live && !env_flag("MVN_AH_NO_BAR"),
            ascii: dumb || !utf8_locale(),
            goals: mode.goals || env_flag("MVN_AH_GOALS"),
            verbose,
            args: user_args.clone(),
            stuck: StuckCfg::from_env(env::var("MVN_AH_STUCK_SECS").ok().as_deref()),
        },
        Progress::new(history),
    );
    renderer.set_baseline(baseline);
    renderer.set_class_history(class_hist);
    let started = Instant::now();
    let shown = Path::new(&mvn)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| mvn.clone());
    if !verbose {
        renderer.banner(format!("$ {shown} {}", user_args.join(" ")).trim_end());
    }

    // Hold the first output for up to 1.5s so the runtime line comes first.
    let mut backlog: std::collections::VecDeque<Msg> = std::collections::VecDeque::new();
    let mut runtime_pending = true;
    let wait_until = Instant::now() + Duration::from_millis(1500);
    while runtime_pending {
        let now = Instant::now();
        if now >= wait_until {
            break;
        }
        match rx.recv_timeout(wait_until - now) {
            Ok(Msg::Runtime(r)) => {
                renderer.set_runtime(r, java_home_set);
                runtime_pending = false;
            }
            Ok(m) => backlog.push_back(m),
            Err(_) => break,
        }
    }

    let mut parser = Parser::new();
    let mut eofs = 0;
    let mut interrupted = false;
    let mut killed_at: Option<Instant> = None;
    let mut last_log_flush = Instant::now();

    while eofs < 2 {
        let next = match backlog.pop_front() {
            Some(m) => Ok(m),
            None => rx.recv_timeout(Duration::from_millis(50)),
        };
        match next {
            Ok(Msg::Runtime(r)) => renderer.set_runtime(r, java_home_set),
            Ok(Msg::Line(line)) => {
                let _ = writeln!(log, "{line}");
                if verbose {
                    // Maven's own output, line for line, colours included.
                    let mut so = std::io::stdout().lock();
                    let _ = writeln!(so, "{line}");
                    let _ = so.flush();
                }
                renderer.note_raw(&line);
                for ev in parser.feed(&line) {
                    renderer.handle(ev);
                }
            }
            Ok(Msg::Eof) => eofs += 1,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        if last_log_flush.elapsed() > Duration::from_millis(250) {
            let _ = log.flush();
            last_log_flush = Instant::now();
        }
        renderer.tick();

        let n = SIGINTS.load(Ordering::SeqCst);
        if n >= 1 {
            interrupted = true;
        }
        if n >= 2 && killed_at.is_none() {
            let _ = child.kill();
            killed_at = Some(Instant::now());
        }
        if let Some(t) = killed_at {
            if t.elapsed() > Duration::from_secs(2) {
                break;
            }
        }
    }
    for ev in parser.finish() {
        renderer.handle(ev);
    }
    let _ = log.flush();

    let status = child.wait();
    let mut code = status.map(exit_code).unwrap_or(1);
    if interrupted && code == 0 {
        code = 130;
    }
    renderer.finish(
        code,
        interrupted,
        &log_path.to_string_lossy(),
        started.elapsed(),
    );
    if let Some(p) = &hist_path {
        cache::save(
            p,
            &key,
            &renderer.completed(),
            renderer.run_info(),
            renderer.java_version(),
        );
    }
    let secs = started.elapsed().as_secs_f64();
    let threshold = env::var("MVN_AH_NOTIFY_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<f64>().ok())
        .unwrap_or(60.0);
    let enabled = env::var("MVN_AH_NOTIFY").map(|v| v != "0").unwrap_or(true);
    if notify::should_notify(secs, threshold, tty, enabled, interrupted) {
        let success = code == 0;
        let title = if success {
            "mvn-ah: BUILD SUCCESS"
        } else {
            "mvn-ah: BUILD FAILURE"
        };
        let dir = cwd
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let subtitle = format!("{dir} · {}", fmt_dur(secs));
        let body = renderer.notification_body(success);
        let mut so = std::io::stdout().lock();
        let _ = so.write_all(b"\x07");
        let _ = so.flush();
        if let Some(cmd) = notify::command(title, &subtitle, &body) {
            notify::spawn(cmd);
        }
    }
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn injects_flags_untouched_args() {
        assert_eq!(
            build_args(&v(&["clean", "install", "-DskipTests"]), false),
            v(&[
                "-B",
                "-Dstyle.color=never",
                "clean",
                "install",
                "-DskipTests"
            ])
        );
    }

    #[test]
    fn respects_existing_equivalents() {
        assert_eq!(
            build_args(&v(&["-B", "test"]), false)[0],
            "-Dstyle.color=never"
        );
        assert_eq!(
            build_args(&v(&["--batch-mode", "test"]), false)[0],
            "-Dstyle.color=never"
        );
        assert_eq!(
            build_args(&v(&["-Bq", "-Dstyle.color=always", "test"]), false),
            v(&["-Bq", "-Dstyle.color=always", "test"])
        );
        // -D values merely containing a capital B are not batch flags
        assert_eq!(build_args(&v(&["-DfooBar"]), false)[0], "-B");
    }

    #[test]
    fn verbose_asks_maven_for_colour() {
        assert_eq!(build_args(&v(&["test"]), true)[1], "-Dstyle.color=always");
    }

    #[test]
    fn passthrough_detection() {
        assert!(wants_passthrough(&v(&["--version"])));
        assert!(wants_passthrough(&v(&["clean", "-X"])));
        assert!(!wants_passthrough(&v(&["clean", "install"])));
    }

    #[test]
    fn utc_timestamp_shape() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(20_088), (2024, 12, 31));
        assert_eq!(timestamp().len(), 15);
    }
}
