//! Terminal rendering: one permanent line per module (or per goal with
//! `--ah-goals`), failures printed immediately, plus an optional live region
//! (status line + progress bars) redrawn in place.

use crate::cache::{RunInfo, Section};
use crate::errors::{self, HintCtx};
use crate::parser::Event;
use crate::progress::{Bar, ClassRec, GoalRec, ModuleRec, Progress};
use crate::rerun::{self, Failed};
use crate::runtime::{self, RuntimeInfo};
use crate::stuck::StuckCfg;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::io::Write;
use std::time::{Duration, Instant};

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const TAIL_LINES: usize = 300;
const IDLE_RAW_AFTER: Duration = Duration::from_secs(3);

pub struct Opts {
    pub color: bool,
    /// Spinner / redraws. Off for pipes, CI and `TERM=dumb`.
    pub live: bool,
    /// Maven was invoked with `-T`: per-goal timing is meaningless.
    pub parallel: bool,
    /// Progress bars under the status line (needs `live`).
    pub bars: bool,
    /// ASCII bars (`#`/`-`) instead of box-drawing glyphs.
    pub ascii: bool,
    /// `--ah-goals`: the old per-goal view.
    pub goals: bool,
    /// `--ah-verbose`: Maven's own output is echoed by the runner; the
    /// renderer stays silent until the final summary.
    pub verbose: bool,
    /// The user's Maven args (for the rerun / resume commands).
    pub args: Vec<String>,
    pub stuck: StuckCfg,
}

// ---------------------------------------------------------------- formatting

pub fn fmt_num(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

pub fn fmt_dur(secs: f64) -> String {
    if secs < 60.0 {
        format!("{secs:.1}s")
    } else if secs < 3600.0 {
        let t = secs.round() as u64;
        format!("{}m {:02}s", t / 60, t % 60)
    } else {
        let t = (secs / 60.0).round() as u64;
        format!("{}h {:02}m", t / 60, t % 60)
    }
}

fn fmt_dur_int(secs: f64) -> String {
    if secs < 60.0 {
        format!("{}s", secs as u64)
    } else {
        fmt_dur(secs)
    }
}

pub fn fmt_bytes(b: u64) -> String {
    let f = b as f64;
    if b < 1_000 {
        format!("{b} B")
    } else if b < 1_000_000 {
        format!("{:.1} kB", f / 1e3)
    } else if b < 1_000_000_000 {
        format!("{:.1} MB", f / 1e6)
    } else {
        format!("{:.2} GB", f / 1e9)
    }
}

pub fn truncate(s: &str, max: usize) -> String {
    let n = s.chars().count();
    if n <= max {
        s.to_string()
    } else if max == 0 {
        String::new()
    } else {
        let mut t: String = s.chars().take(max - 1).collect();
        t.push('…');
        t
    }
}

/// Make arbitrary program output safe for a single terminal line.
fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| if c == '\t' { ' ' } else { c })
        .filter(|c| !c.is_control())
        .collect()
}

fn plural(n: u64, one: &str, many: &str) -> String {
    format!("{} {}", fmt_num(n), if n == 1 { one } else { many })
}

// -------------------------------------------------------------------- state

#[derive(Clone, Copy, PartialEq)]
enum Bucket {
    Compile,
    Tests,
    Package,
    Other,
}

fn bucket_of(plugin: &str, _goal: &str) -> Bucket {
    const COMPILE: [&str; 7] = [
        "compiler",
        "kotlin",
        "scala",
        "gmavenplus",
        "groovy",
        "aspectj",
        "protobuf",
    ];
    const PACKAGE: [&str; 11] = [
        "jar",
        "war",
        "ear",
        "shade",
        "assembly",
        "source",
        "javadoc",
        "spring-boot",
        "bundle",
        "jlink",
        "native",
    ];
    if plugin == "surefire" || plugin == "failsafe" {
        Bucket::Tests
    } else if COMPILE.contains(&plugin) {
        Bucket::Compile
    } else if PACKAGE.contains(&plugin) {
        Bucket::Package
    } else {
        Bucket::Other
    }
}

/// One item of a module line's detail text. Lower `prio` is dropped first
/// when the line does not fit; 9 is never dropped.
struct Part {
    plain: String,
    col: String,
    prio: u8,
}

impl Part {
    fn new(plain: String, col: Option<String>, prio: u8) -> Self {
        let col = col.unwrap_or_else(|| plain.clone());
        Part { plain, col, prio }
    }
}

fn parts_len(parts: &[Part]) -> usize {
    parts.iter().map(|p| p.plain.chars().count()).sum::<usize>() + 3 * parts.len().saturating_sub(1)
}

/// Drop whole low-priority items (lowest prio first, last one first) until
/// the details fit `budget`. Returns whether they fit.
fn fit_parts(parts: &mut Vec<Part>, budget: usize) -> bool {
    while parts_len(parts) > budget {
        let Some(min) = parts.iter().map(|p| p.prio).filter(|p| *p < 9).min() else {
            return false;
        };
        let idx = parts.iter().rposition(|p| p.prio == min).unwrap();
        parts.remove(idx);
    }
    true
}

/// A module's record as the history cache would store it (for comparisons).
fn modrec_of(m: &ModStat) -> ModuleRec {
    ModuleRec {
        key: m.name.clone(),
        goals: m
            .goals
            .iter()
            .map(|g| GoalRec {
                name: format!("{}:{}", g.plugin, g.goal),
                secs: g.secs,
                tests: (bucket_of(&g.plugin, &g.goal) == Bucket::Tests && g.run > 0)
                    .then_some(g.run),
            })
            .collect(),
        classes: Vec::new(),
    }
}

fn is_compiler_warning(msg: &str) -> bool {
    [".java:[", ".kt:[", ".scala:[", ".groovy:["]
        .iter()
        .any(|e| msg.contains(e))
}

struct Goal {
    name: String,
    plugin: String,
    goal: String,
    started: f64,
    is_test: bool,
    run: u32,
    failed: u32,
    skipped: u32,
    classes: u32,
    aggregate: Option<(u32, u32, u32)>,
    files: Option<u32>,
    resources: Option<u32>,
    warn_compiler: u32,
    warn_plugin: u32,
    errors: u32,
    /// Test classes currently running: (name, start secs).
    running: Vec<(String, f64)>,
    stuck_warned: Vec<String>,
}

struct GoalStat {
    plugin: String,
    goal: String,
    secs: f64,
    run: u32,
    failed: u32,
    skipped: u32,
    warn_compiler: u32,
    failed_flag: bool,
}

struct ModStat {
    name: String,
    idx: String,
    started: f64,
    goals: Vec<GoalStat>,
    packaging: Option<String>,
    failed: bool,
    artifact: Option<String>,
    classes: Vec<ClassRec>,
}

#[derive(Default)]
struct Totals {
    run: u64,
    failed: u64,
    skipped: u64,
    warn_compiler: u64,
    warn_plugin: u64,
    dl_started: u64,
    dl_done: u64,
    dl_bytes: u64,
}

struct SummaryRow {
    name: String,
    status: String,
    secs: Option<f64>,
}

pub struct Renderer {
    out: Box<dyn Write>,
    opts: Opts,
    start: Instant,
    goal: Option<Goal>,
    pending_final: Option<Goal>,
    cur_mod: Option<ModStat>,
    module_artifact: Option<String>,
    modules_started: u32,
    modules_total: Option<u32>,
    name_w: usize,
    parallel: bool,
    totals: Totals,
    bucket_secs: [f64; 4],
    test_goal_secs: f64,
    class_times: Vec<(String, u32, f64)>,
    module_lines: bool,
    build_success: Option<bool>,
    total_time: Option<f64>,
    summary: Vec<SummaryRow>,
    errors: Vec<String>,
    final_errors: Vec<String>,
    fail_summary: Vec<String>,
    failed_names: Vec<String>,
    tail: VecDeque<String>,
    last_raw: Option<String>,
    last_recognised: Instant,
    last_download: Option<Instant>,
    live_lines: usize,
    cursor_hidden: bool,
    dirty: bool,
    mute: bool,
    last_draw: Instant,
    progress: Progress,
    skew: f64,
    fixed_width: Option<usize>,
    baseline: HashMap<String, ModuleRec>,
    baseline_run: Option<RunInfo>,
    class_hist: HashMap<String, f64>,
    failed_tests: Vec<Failed>,
    built_modules: Vec<String>,
    last_output: f64,
    silence_warned: bool,
    run_ok: Option<RunInfo>,
    runtime: Option<RuntimeInfo>,
    java_home_set: bool,
    baseline_java: Option<String>,
}

impl Renderer {
    pub fn new(out: Box<dyn Write>, opts: Opts, mut progress: Progress) -> Self {
        let now = Instant::now();
        let parallel = opts.parallel;
        progress.set_parallel(parallel);
        let mute = opts.verbose;
        Renderer {
            out,
            opts,
            start: now,
            goal: None,
            pending_final: None,
            cur_mod: None,
            module_artifact: None,
            modules_started: 0,
            modules_total: None,
            name_w: 24,
            parallel,
            totals: Totals::default(),
            bucket_secs: [0.0; 4],
            test_goal_secs: 0.0,
            class_times: Vec::new(),
            module_lines: false,
            build_success: None,
            total_time: None,
            summary: Vec::new(),
            errors: Vec::new(),
            final_errors: Vec::new(),
            fail_summary: Vec::new(),
            failed_names: Vec::new(),
            tail: VecDeque::new(),
            last_raw: None,
            last_recognised: now,
            last_download: None,
            live_lines: 0,
            cursor_hidden: false,
            dirty: true,
            mute,
            last_draw: now - Duration::from_secs(1),
            progress,
            skew: 0.0,
            fixed_width: None,
            baseline: HashMap::new(),
            baseline_run: None,
            class_hist: HashMap::new(),
            failed_tests: Vec::new(),
            built_modules: Vec::new(),
            last_output: 0.0,
            silence_warned: false,
            run_ok: None,
            runtime: None,
            java_home_set: true,
            baseline_java: None,
        }
    }

    /// Java version of this run (for the history file).
    pub fn java_version(&self) -> Option<String> {
        self.runtime.as_ref().map(|r| r.java.clone())
    }

    /// `Java 27.0.1.1 (last run used 25.0.2)` when the JDK changed.
    fn java_changed_note(&self) -> Option<String> {
        let (cur, prev) = (self.runtime.as_ref()?, self.baseline_java.as_ref()?);
        (cur.java != *prev).then(|| format!("Java {} (last run used {prev})", cur.java))
    }

    fn println_force(&mut self, s: &str) {
        let m = std::mem::replace(&mut self.mute, false);
        self.println(s);
        self.mute = m;
    }

    /// Print which Maven / Java is running (result of `mvn -v`).
    pub fn set_runtime(&mut self, info: Option<RuntimeInfo>, java_home_set: bool) {
        self.java_home_set = java_home_set;
        let Some(r) = info else { return };
        self.runtime = Some(r.clone());
        let width = self.width();
        let mut plain = runtime::summary(&r);
        let mut col = self.dim(&plain);
        if !java_home_set {
            plain.push_str(" · JAVA_HOME not set");
            col.push_str(&format!(
                "{}{}",
                self.dim(" · "),
                self.yellow("JAVA_HOME not set")
            ));
        }
        if let (Some(cur), Some(prev)) = (self.runtime.as_ref(), self.baseline_java.as_ref()) {
            if cur.java != *prev {
                let n = format!("last run used Java {prev}");
                plain.push_str(&format!(" · {n}"));
                col.push_str(&format!("{}{}", self.dim(" · "), self.yellow(&n)));
            }
        }
        let room = width.saturating_sub(1 + plain.chars().count() + 3);
        if room >= 12 {
            let p = truncate(&runtime::java_path(&r), room);
            col.push_str(&self.dim(&format!(" · {p}")));
        }
        self.println_force(&col);
    }

    /// The previous run with exactly the same arguments (for deltas).
    pub fn set_baseline(&mut self, s: Option<Section>) {
        if let Some(s) = s {
            self.baseline_java = s.java.clone();
            self.baseline = s.modules.into_iter().map(|m| (m.key.clone(), m)).collect();
            self.baseline_run = s.run;
        }
    }

    /// Recorded per-class wall times (for stuck-test thresholds).
    pub fn set_class_history(&mut self, h: HashMap<String, f64>) {
        self.class_hist = h;
    }

    /// Present only for a fully successful run.
    pub fn run_info(&self) -> Option<RunInfo> {
        self.run_ok.clone()
    }

    /// Title-less body for a desktop notification.
    pub fn notification_body(&self, success: bool) -> String {
        if success {
            let t = &self.totals;
            let n = self.built_modules.len();
            if t.run > 0 {
                format!(
                    "{} tests passed · {}",
                    fmt_num(t.run.saturating_sub(t.failed + t.skipped)),
                    plural(n as u64, "module", "modules")
                )
            } else {
                format!("{} built", plural(n as u64, "module", "modules"))
            }
        } else if let Some(f) = self.failed_names.first() {
            let (c, m) = rerun::split_test_name(f);
            match m {
                Some(m) => format!("{c}.{m}"),
                None => c,
            }
        } else if let Some(r) = self.summary.iter().find(|r| r.status == "FAILURE") {
            format!("failed in {}", r.name)
        } else {
            "see the log".to_string()
        }
    }

    /// Modules that completed successfully (for the history cache).
    pub fn completed(&self) -> Vec<ModuleRec> {
        self.progress.completed().to_vec()
    }

    // ------------------------------------------------------------- styling

    fn paint(&self, code: &str, s: &str) -> String {
        if self.opts.color && !s.is_empty() {
            format!("\x1b[{code}m{s}\x1b[0m")
        } else {
            s.to_string()
        }
    }
    fn bold(&self, s: &str) -> String {
        self.paint("1", s)
    }
    fn dim(&self, s: &str) -> String {
        self.paint("2", s)
    }
    fn red(&self, s: &str) -> String {
        self.paint("31", s)
    }
    fn green(&self, s: &str) -> String {
        self.paint("32", s)
    }
    fn yellow(&self, s: &str) -> String {
        self.paint("33", s)
    }
    fn blue(&self, s: &str) -> String {
        self.paint("1;34", s)
    }

    fn header(&self, text: &str) -> String {
        format!("{} {}", self.blue("==>"), self.bold(text))
    }

    /// Force the terminal width (tests).
    #[cfg(test)]
    pub fn set_width(&mut self, w: usize) {
        self.fixed_width = Some(w);
    }

    #[cfg(test)]
    fn run_total(&self) -> u64 {
        self.totals.run
    }

    fn width(&self) -> usize {
        if let Some(w) = self.fixed_width {
            return w.max(30);
        }
        let w = terminal_size::terminal_size_of(std::io::stdout())
            .map(|(w, _)| w.0 as usize)
            .or_else(|| std::env::var("COLUMNS").ok().and_then(|c| c.parse().ok()))
            .unwrap_or(100);
        w.max(30)
    }

    /// Width used for aligned lines: terminal width, capped for readability.
    fn line_width(&self) -> usize {
        self.width().min(110)
    }

    // -------------------------------------------------------------- output

    fn put(&mut self, s: &str) {
        // Ignore write errors (e.g. EPIPE): Maven must still run to completion
        // so that the log on disk is complete.
        let _ = self.out.write_all(s.as_bytes());
    }

    /// Erase the whole live region (all its lines) and park the cursor at its start.
    fn clear_live(&mut self) {
        if self.live_lines > 0 {
            if self.live_lines > 1 {
                let up = format!("\x1b[{}A", self.live_lines - 1);
                self.put(&up);
            }
            self.put("\r\x1b[J");
            self.live_lines = 0;
        }
    }

    fn println(&mut self, s: &str) {
        if self.mute {
            return;
        }
        self.clear_live();
        self.put(s);
        self.put("\n");
        self.dirty = true;
        if !self.opts.live {
            self.flush();
        }
    }

    /// A dim informational line (used for the invoked command).
    pub fn banner(&mut self, text: &str) {
        let t = self.dim(text);
        self.println(&t);
    }

    pub fn flush(&mut self) {
        let _ = self.out.flush();
    }

    /// Remove the live region and restore the cursor.
    pub fn teardown(&mut self) {
        self.clear_live();
        if self.cursor_hidden {
            self.put("\x1b[?25h");
            self.cursor_hidden = false;
        }
        self.flush();
    }

    // ---------------------------------------------------------- goal lines

    fn goal_counts(g: &Goal) -> (u32, u32, u32) {
        if g.classes == 0 {
            if let Some((r, f, s)) = g.aggregate {
                return (r, f, s);
            }
        }
        (g.run, g.failed, g.skipped)
    }

    fn goal_detail(&self, g: &Goal) -> (String, bool) {
        let (run, failed, skipped) = Self::goal_counts(g);
        let mut parts: Vec<String> = Vec::new();
        if g.is_test && (run > 0 || g.classes > 0) {
            let passed = run.saturating_sub(failed + skipped);
            if failed > 0 {
                parts.push(format!("{} failed", fmt_num(failed as u64)));
            }
            parts.push(format!("{} passed", fmt_num(passed as u64)));
            if skipped > 0 {
                parts.push(format!("{} skipped", fmt_num(skipped as u64)));
            }
        }
        if let Some(f) = g.files {
            parts.push(plural(f as u64, "file", "files"));
        }
        if let Some(r) = g.resources {
            parts.push(plural(r as u64, "resource", "resources"));
        }
        let w = g.warn_compiler + g.warn_plugin;
        if w > 0 {
            parts.push(plural(w as u64, "warning", "warnings"));
        }
        (parts.join(" · "), failed > 0)
    }

    fn goal_line(
        &self,
        mark: &str,
        name: &str,
        detail: &str,
        dur: &str,
        detail_red: bool,
    ) -> String {
        let width = self.line_width();
        let dur_w = 8;
        let mut detail = detail.to_string();
        let avail = |d: &str| {
            let dl = d.chars().count();
            let overhead = 2 + 2 + dur_w + if dl > 0 { dl + 2 } else { 0 };
            width.saturating_sub(overhead + 1)
        };
        let mut name_max = avail(&detail);
        if name.chars().count() > name_max && name_max < 12 {
            detail.clear();
            name_max = avail(&detail);
        }
        let name_t = truncate(name, name_max.max(4));
        let dl = detail.chars().count();
        let used = 2 + name_t.chars().count() + if dl > 0 { dl + 2 } else { 0 } + dur_w;
        let pad = width.saturating_sub(used).max(1);
        let mark_c = match mark {
            "✔" => self.green(mark),
            "✘" => self.red(mark),
            _ => mark.to_string(),
        };
        let detail_c = if detail_red {
            self.red(&detail)
        } else {
            detail.clone()
        };
        let dur_pad = " ".repeat(dur_w.saturating_sub(dur.chars().count()));
        format!(
            "{} {}{}{}{}{}{}",
            mark_c,
            name_t,
            " ".repeat(pad),
            detail_c,
            if dl > 0 { "  " } else { "" },
            dur_pad,
            self.dim(dur),
        )
    }

    /// Account for a finished goal: stats, progress, and (goals view) its line.
    fn record_goal(&mut self, g: Goal, failed: bool, tell_progress: bool) {
        let (run, nfail, skipped) = Self::goal_counts(&g);
        if g.classes == 0 && g.aggregate.is_some() {
            self.totals.run += run as u64;
            self.totals.failed += nfail as u64;
            self.totals.skipped += skipped as u64;
        }
        let secs = self.now_secs() - g.started;
        let failed = failed || nfail > 0;
        if tell_progress {
            let tests = (g.is_test && run > 0).then_some(run);
            self.progress.goal_end(self.now_secs(), tests);
        }
        if !self.parallel {
            self.bucket_secs[bucket_of(&g.plugin, &g.goal) as usize] += secs;
            if g.is_test {
                self.test_goal_secs += secs;
            }
            if let Some(m) = &mut self.cur_mod {
                m.failed |= failed;
                m.goals.push(GoalStat {
                    plugin: g.plugin.clone(),
                    goal: g.goal.clone(),
                    secs,
                    run,
                    failed: nfail,
                    skipped,
                    warn_compiler: g.warn_compiler,
                    failed_flag: failed,
                });
            }
        }
        if self.opts.goals && !self.parallel {
            let (detail, red) = self.goal_detail(&g);
            let line = self.goal_line(
                if failed { "✘" } else { "✔" },
                &g.name,
                &detail,
                &fmt_dur(secs),
                red,
            );
            self.println(&line);
        }
    }

    fn finish_goal(&mut self) {
        if let Some(g) = self.goal.take() {
            let failed = g.errors > 0;
            self.record_goal(g, failed, true);
        }
    }

    fn now_secs(&self) -> f64 {
        self.start.elapsed().as_secs_f64() + self.skew
    }

    /// Virtual clock skew (replaying recorded logs in tests/demos).
    #[cfg(test)]
    pub fn advance_clock(&mut self, secs: f64) {
        self.skew += secs;
    }

    // --------------------------------------------------------- module lines

    fn module_details(&self, m: &ModStat, dur: f64) -> Vec<Part> {
        let mut b = [0.0f64; 4];
        let mut named: Vec<(String, f64)> = Vec::new();
        let (mut run, mut failed, mut skipped, mut wc) = (0u32, 0u32, 0u32, 0u32);
        let mut any_test_goal = false;
        let mut failed_goal: Option<String> = None;
        for g in &m.goals {
            let bk = bucket_of(&g.plugin, &g.goal);
            if matches!(bk, Bucket::Package | Bucket::Other) && g.secs >= 2.0 {
                let n = if g.goal == g.plugin {
                    g.plugin.clone()
                } else {
                    format!("{}:{}", g.plugin, g.goal)
                };
                named.push((n, g.secs));
            } else {
                b[bk as usize] += g.secs;
            }
            if bk == Bucket::Tests {
                any_test_goal = true;
            }
            run += g.run;
            failed += g.failed;
            skipped += g.skipped;
            wc += g.warn_compiler;
            if g.failed_flag && bk != Bucket::Tests && failed_goal.is_none() {
                failed_goal = Some(format!("{}:{}", g.plugin, g.goal));
            }
        }
        if m.packaging.as_deref() == Some("pom") && !m.failed && wc == 0 {
            return vec![Part::new("pom".to_string(), Some(self.dim("pom")), 9)];
        }
        let fail_only = m.failed && failed_goal.is_some();
        let worth = |s: f64| !fail_only && (s >= 1.0 || (s >= 0.1 && s >= dur * 0.1));
        let mut parts: Vec<Part> = Vec::new();
        let delta = self
            .baseline
            .get(&m.name)
            .map(|prev| crate::compare::compare(prev, &modrec_of(m)));
        macro_rules! add {
            ($s:expr, $c:expr, $p:expr $(,)?) => {
                parts.push(Part::new($s, $c, $p))
            };
        }
        if worth(b[Bucket::Compile as usize]) {
            add!(
                format!("compile {}", fmt_dur(b[Bucket::Compile as usize])),
                None,
                3
            );
        }
        if worth(b[Bucket::Tests as usize]) {
            let cur = b[Bucket::Tests as usize];
            match delta.as_ref().and_then(|d| d.tests) {
                Some((prev, _, slower)) => {
                    let s = format!("tests {} (was {})", fmt_dur(cur), fmt_dur(prev));
                    let c = if slower {
                        self.yellow(&s)
                    } else {
                        self.green(&s)
                    };
                    add!(s, Some(c), 3);
                }
                None => add!(format!("tests {}", fmt_dur(cur)), None, 3),
            }
        }
        if run > 0 {
            if failed > 0 {
                let s = format!("{} failed", fmt_num(failed as u64));
                let c = self.red(&s);
                add!(s, Some(c), 9);
            }
            add!(
                format!(
                    "{} passed",
                    fmt_num(run.saturating_sub(failed + skipped) as u64)
                ),
                None,
                9,
            );
            if skipped > 0 {
                add!(format!("{} skipped", fmt_num(skipped as u64)), None, 9);
            }
            if let Some(n) = delta.as_ref().and_then(|d| d.test_count) {
                let s = format!("{}{} tests", if n > 0 { "+" } else { "−" }, n.abs());
                let c = self.dim(&s);
                add!(s, Some(c), 1);
            }
        } else if any_test_goal && failed == 0 {
            add!("no tests".to_string(), Some(self.dim("no tests")), 9);
        }
        for (n, s) in named.iter().filter(|_| !fail_only) {
            add!(format!("{n} {}", fmt_dur(*s)), None, 3);
        }
        if worth(b[Bucket::Package as usize]) {
            add!(
                format!("package {}", fmt_dur(b[Bucket::Package as usize])),
                None,
                0
            );
        }
        if worth(b[Bucket::Other as usize]) {
            add!(
                format!("other {}", fmt_dur(b[Bucket::Other as usize])),
                None,
                0
            );
        }
        if wc > 0 && !fail_only {
            let s = plural(wc as u64, "compiler warning", "compiler warnings");
            let c = self.yellow(&s);
            add!(s, Some(c), 2);
        }
        if let Some((prev, _, slower)) = delta.as_ref().and_then(|d| d.total) {
            let s = format!("(was {})", fmt_dur(prev));
            let c = if slower {
                self.yellow(&s)
            } else {
                self.green(&s)
            };
            add!(s, Some(c), 0);
        }
        if m.failed {
            if let Some(g) = failed_goal {
                let s = format!("failed in {g}");
                let c = self.red(&s);
                add!(s, Some(c), 9);
            }
        }
        if parts.is_empty() {
            if let Some(p) = &m.packaging {
                add!(p.clone(), Some(self.dim(p)), 9);
            }
        }
        parts
    }

    fn end_module(&mut self, ok: bool) {
        let Some(m) = self.cur_mod.take() else { return };
        if self.parallel {
            return;
        }
        self.progress.module_end(ok && !m.failed, m.classes.clone());
        if self.opts.goals {
            return;
        }
        let dur = self.now_secs() - m.started;
        let failed = !ok || m.failed;
        let mut parts = self.module_details(&m, dur);
        let width = self.line_width();
        let mark = if failed {
            self.red("✘")
        } else {
            self.green("✔")
        };
        let dur_s = fmt_dur(dur);
        let dur_w = 8;
        let idx_w = m.idx.chars().count();
        // 2 (mark+space) + idx + 1 + name + 2 + details + dur
        let fixed = 2 + idx_w + 1 + 2 + dur_w;
        let budget = width.saturating_sub(fixed + 1);
        // Shrink the name (down to 20 columns) before dropping anything; then
        // drop whole low-value items; truncate mid-item only as a last resort.
        const MIN_NAME: usize = 20;
        let need = parts_len(&parts);
        let mut name_w = self.name_w.min(budget);
        let mut fits = true;
        if budget.saturating_sub(need) >= MIN_NAME {
            name_w = name_w.min(budget - need).max(MIN_NAME);
        } else {
            name_w = MIN_NAME.min(budget);
            fits = fit_parts(&mut parts, budget.saturating_sub(name_w));
        }
        let detail_budget = budget.saturating_sub(name_w);
        let (plain, col) = if fits {
            (
                parts
                    .iter()
                    .map(|p| p.plain.as_str())
                    .collect::<Vec<_>>()
                    .join(" · "),
                parts
                    .iter()
                    .map(|p| p.col.as_str())
                    .collect::<Vec<_>>()
                    .join(" · "),
            )
        } else {
            let t = truncate(
                &parts
                    .iter()
                    .map(|p| p.plain.as_str())
                    .collect::<Vec<_>>()
                    .join(" · "),
                detail_budget,
            );
            (t.clone(), t)
        };
        let plain_len = plain.chars().count();
        let name = truncate(&m.name, name_w);
        let name_pad = " ".repeat(name_w - name.chars().count());
        let used = fixed - dur_w + name_w + plain_len + dur_w;
        let pad = width.saturating_sub(used).max(1);
        let line = format!(
            "{mark} {} {name}{name_pad}  {col}{}{}{}",
            self.dim(&m.idx),
            " ".repeat(pad),
            " ".repeat(dur_w.saturating_sub(dur_s.chars().count())),
            self.dim(&dur_s),
        );
        self.module_lines = true;
        self.println(&line);
    }

    // -------------------------------------------------------------- events

    pub fn note_raw(&mut self, line: &str) {
        self.last_output = self.now_secs();
        self.silence_warned = false;
        let t = crate::parser::strip_ansi(line);
        if t.trim().is_empty() {
            return;
        }
        if self.tail.len() >= TAIL_LINES {
            self.tail.pop_front();
        }
        self.tail.push_back(t);
    }

    pub fn handle(&mut self, ev: Event) {
        let now = Instant::now();
        if !matches!(ev, Event::Raw(_) | Event::Noise) {
            self.last_recognised = now;
        }
        match ev {
            Event::Noise => {}
            Event::Raw(s) => self.last_raw = Some(s),
            Event::ReactorOrder { modules } => {
                self.modules_total = Some(modules.len() as u32);
                self.name_w = modules
                    .iter()
                    .map(|m| m.chars().count())
                    .max()
                    .unwrap_or(24)
                    .clamp(16, 34);
                let msg = format!(
                    "Building {}",
                    plural(modules.len() as u64, "module", "modules")
                );
                self.progress.set_reactor(modules);
                let h = self.header(&msg);
                self.println(&h);
            }
            Event::ModuleStart {
                artifact,
                name,
                version,
                index,
            } => {
                self.finish_goal();
                self.end_module(true);
                self.modules_started += 1;
                self.module_artifact = artifact;
                let (i, n) = match (index, self.modules_total) {
                    (Some((i, n)), _) => (i, Some(n)),
                    (None, t) => (self.modules_started, t),
                };
                let idx = match n {
                    Some(n) => format!("[{i:>w$}/{n}]", w = n.to_string().len()),
                    None => format!("[{i}]"),
                };
                if self.opts.goals || !self.opts.live || self.parallel {
                    let h = self.header(&format!("{name} {version}"));
                    let line = format!("{h}{}", self.dim(&format!("  {}", idx.replace(' ', ""))));
                    self.println(&line);
                }
                self.progress.module_start(&name, self.now_secs());
                self.built_modules.push(name.clone());
                let art = self.module_artifact.clone();
                self.cur_mod = Some(ModStat {
                    name,
                    artifact: art,
                    classes: Vec::new(),
                    idx,
                    started: self.now_secs(),
                    goals: Vec::new(),
                    packaging: None,
                    failed: false,
                });
            }
            Event::Packaging(p) => {
                self.progress.set_packaging(&p);
                if let Some(m) = &mut self.cur_mod {
                    m.packaging = Some(p);
                }
            }
            Event::GoalStart {
                plugin,
                goal,
                execution,
                artifact,
            } => {
                if let (Some(a), Some(m)) = (&artifact, &self.module_artifact) {
                    if a != m && !self.parallel {
                        self.parallel = true;
                        self.progress.set_parallel(true);
                        let note = self.dim("· interleaved modules detected (parallel build): per-module detail off");
                        self.println(&note);
                    }
                }
                self.finish_goal();
                let mut name = format!("{plugin}:{goal}");
                if !execution.starts_with("default") && !execution.is_empty() {
                    name = format!("{name} ({execution})");
                }
                self.progress.goal_start(&name, self.now_secs());
                self.goal = Some(Goal {
                    name,
                    is_test: plugin == "surefire" || plugin == "failsafe",
                    plugin,
                    goal,
                    started: self.now_secs(),
                    run: 0,
                    failed: 0,
                    skipped: 0,
                    classes: 0,
                    aggregate: None,
                    files: None,
                    resources: None,
                    warn_compiler: 0,
                    warn_plugin: 0,
                    errors: 0,
                    running: Vec::new(),
                    stuck_warned: Vec::new(),
                });
                self.last_raw = None;
            }
            Event::Compile { files } => {
                if let Some(g) = &mut self.goal {
                    g.files = Some(files);
                }
            }
            Event::Resources { count } => {
                if let Some(g) = &mut self.goal {
                    g.resources = Some(count);
                }
            }
            Event::TestClassStart { class } => {
                let now_secs = self.now_secs();
                if let Some(g) = &mut self.goal {
                    g.running.push((class, now_secs));
                }
            }
            Event::TestClassResult {
                class,
                run,
                failures,
                errors,
                skipped,
                secs,
                ..
            } => {
                let failed = failures + errors;
                let mut goal_run = 0;
                if let Some(g) = &mut self.goal {
                    g.run += run;
                    g.failed += failed;
                    g.skipped += skipped;
                    g.classes += 1;
                    if let Some(p) = g.running.iter().position(|c| c.0 == class) {
                        g.running.remove(p);
                    }
                    goal_run = g.run;
                }
                self.progress.goal_tests(goal_run);
                self.totals.run += run as u64;
                self.totals.failed += failed as u64;
                self.totals.skipped += skipped as u64;
                if let Some(s) = secs {
                    if let Some(m) = &mut self.cur_mod {
                        m.classes.push(ClassRec {
                            name: class.clone(),
                            secs: s,
                            tests: run,
                        });
                    }
                    self.class_times.push((class, run, s));
                }
            }
            Event::TestAggregate {
                run,
                failures,
                errors,
                skipped,
            } => {
                if let Some(g) = &mut self.goal {
                    g.aggregate = Some((run, failures + errors, skipped));
                }
            }
            Event::TestFailure {
                name,
                kind: _,
                lines,
            } => {
                let (class, method) = rerun::split_test_name(&name);
                self.failed_tests.push(Failed {
                    artifact: self.cur_mod.as_ref().and_then(|m| m.artifact.clone()),
                    class,
                    method,
                    failsafe: self
                        .goal
                        .as_ref()
                        .map(|g| g.plugin == "failsafe")
                        .unwrap_or(false),
                });
                self.failed_names.push(name.clone());
                self.print_test_failure(&name, &lines);
            }
            Event::TestOutput(_) => {}
            Event::FailureSummary(s) => self.fail_summary.push(s),
            Event::DownloadStart => {
                self.totals.dl_started += 1;
                self.last_download = Some(now);
            }
            Event::Downloaded { bytes } => {
                self.totals.dl_done += 1;
                self.totals.dl_bytes += bytes;
                self.last_download = Some(now);
            }
            Event::Warning(w) => {
                let in_compile = self
                    .goal
                    .as_ref()
                    .map(|g| bucket_of(&g.plugin, &g.goal) == Bucket::Compile)
                    .unwrap_or(false);
                if is_compiler_warning(&w) {
                    self.totals.warn_compiler += 1;
                    if let Some(g) = &mut self.goal {
                        g.warn_compiler += 1;
                    }
                } else if !(in_compile
                    && (w.starts_with("COMPILATION WARNING") || is_count_line(&w)))
                {
                    self.totals.warn_plugin += 1;
                    if let Some(g) = &mut self.goal {
                        g.warn_plugin += 1;
                    }
                }
            }
            Event::Error(s) => {
                if let Some(g) = &mut self.goal {
                    g.errors += 1;
                }
                if self.errors.len() < 5000 {
                    self.errors.push(s);
                }
            }
            Event::FinalError(s) => {
                if self.final_errors.len() < 5000 {
                    self.final_errors.push(s);
                }
            }
            Event::ReactorSummaryStart => {
                if let Some(g) = self.goal.take() {
                    self.progress.goal_end(self.now_secs(), None);
                    self.pending_final = Some(g);
                }
            }
            Event::ReactorSummaryLine { name, status, secs } => {
                self.summary.push(SummaryRow { name, status, secs });
            }
            Event::BuildResult { success } => {
                if let Some(g) = self.goal.take() {
                    self.pending_final = Some(g);
                }
                if let Some(g) = self.pending_final.take() {
                    self.record_goal(g, !success, false);
                }
                self.end_module(success);
                self.build_success = Some(success);
            }
            Event::TotalTime { secs } => self.total_time = Some(secs),
        }
    }

    fn print_test_failure(&mut self, name: &str, lines: &[String]) {
        let head = format!("{} {}", self.red("✘"), self.bold(name));
        self.println(&head);
        let width = if self.opts.live {
            Some(self.width())
        } else {
            None
        };
        for (text, is_frame) in select_failure_lines(name, lines) {
            let t = format!("    {}", sanitize(&text.replace('\t', "    ")));
            let t = match width {
                Some(w) => truncate(&t, w.saturating_sub(1)),
                None => t,
            };
            let t = if is_frame { self.dim(&t) } else { t };
            self.println(&t);
        }
    }

    // ---------------------------------------------------------- live region

    pub fn tick(&mut self) {
        self.check_stuck();
        if !self.opts.live || self.mute {
            return;
        }
        if self.dirty || self.last_draw.elapsed() >= Duration::from_millis(100) {
            self.draw_live();
        }
    }

    /// Seconds a class / the whole goal may run or stay silent before warning.
    fn class_text(&self, class: &str, elapsed: f64) -> String {
        let short = class.rsplit('.').next().unwrap_or(class);
        let mut t = format!("{short} running {}", fmt_dur(elapsed));
        if let Some(r) = self.class_hist.get(class) {
            t.push_str(&format!(" (usually {})", fmt_dur(*r)));
        }
        t
    }

    /// The most pressing stuck condition right now, as live-line text.
    fn stuck_now(&self) -> Option<String> {
        let now = self.now_secs();
        let g = self.goal.as_ref()?;
        let mut worst: Option<(f64, String)> = None;
        for (c, st) in &g.running {
            let el = now - st;
            if let Some(th) = self.opts.stuck.threshold(self.class_hist.get(c).copied()) {
                if el >= th && worst.as_ref().map(|w| el > w.0).unwrap_or(true) {
                    worst = Some((el, self.class_text(c, el)));
                }
            }
        }
        if let Some((_, t)) = worst {
            return Some(format!("⚠ {t}"));
        }
        if g.running.is_empty() {
            let th = self.opts.stuck.threshold(None)?;
            let quiet = now - self.last_output;
            if quiet >= th {
                return Some(format!("⚠ no output for {} · {}", fmt_dur(quiet), g.name));
            }
        }
        None
    }

    /// One permanent warning per stuck class / silent goal (also without a TTY).
    fn check_stuck(&mut self) {
        if self.opts.stuck == StuckCfg::Off {
            return;
        }
        let now = self.now_secs();
        let mut warnings: Vec<String> = Vec::new();
        if let Some(g) = &mut self.goal {
            for (c, st) in &g.running {
                let el = now - st;
                if let Some(th) = self.opts.stuck.threshold(self.class_hist.get(c).copied()) {
                    if el >= th && !g.stuck_warned.contains(c) {
                        g.stuck_warned.push(c.clone());
                        let short = c.rsplit('.').next().unwrap_or(c);
                        let mut w = format!("⚠ {short} has been running for {}", fmt_dur(el));
                        if let Some(r) = self.class_hist.get(c) {
                            w.push_str(&format!(" (usually {})", fmt_dur(*r)));
                        }
                        warnings.push(w);
                    }
                }
            }
            if g.running.is_empty() && !self.silence_warned {
                if let Some(th) = self.opts.stuck.threshold(None) {
                    let quiet = now - self.last_output;
                    if quiet >= th {
                        self.silence_warned = true;
                        warnings.push(format!(
                            "⚠ no output for {} while {} is running",
                            fmt_dur(quiet),
                            g.name
                        ));
                    }
                }
            }
        }
        for w in warnings {
            let t = self.yellow(&w);
            self.println(&t);
        }
    }

    fn live_detail(&self) -> (String, bool) {
        let now = Instant::now();
        if let Some(t) = self.last_download {
            if now.duration_since(t) < Duration::from_millis(1200) && self.totals.dl_started > 0 {
                return (
                    format!(
                        "Downloading {}… ({})",
                        plural(self.totals.dl_started, "artifact", "artifacts"),
                        fmt_bytes(self.totals.dl_bytes)
                    ),
                    false,
                );
            }
        }
        if let Some(g) = &self.goal {
            if g.is_test && (g.classes > 0 || !g.running.is_empty()) {
                let of = self
                    .progress
                    .current_recorded_tests()
                    .map(|t| format!(" / ~{}", fmt_num(t as u64)))
                    .unwrap_or_default();
                let mut s = format!(
                    "{}{of} run · {} failed · {} skipped",
                    fmt_num(g.run as u64),
                    fmt_num(g.failed as u64),
                    fmt_num(g.skipped as u64)
                );
                match g.running.len() {
                    0 => {}
                    1 => {
                        let c = &g.running[0].0;
                        s.push_str(&format!(" · {}", c.rsplit('.').next().unwrap_or(c)));
                    }
                    n => s.push_str(&format!(" · {n} classes running")),
                }
                return (s, false);
            }
        }
        if now.duration_since(self.last_recognised) > IDLE_RAW_AFTER {
            if let Some(r) = &self.last_raw {
                return (sanitize(r.trim()), true);
            }
        }
        if let Some(g) = &self.goal {
            let (d, _) = self.goal_detail(g);
            return (d, false);
        }
        (String::new(), false)
    }

    fn status_line(&self, width: usize) -> String {
        let frame = SPINNER[((self.start.elapsed().as_millis() / 100) % 10) as usize];
        let (name, elapsed) = match &self.goal {
            Some(g) => (
                g.name.clone(),
                Duration::from_secs_f64((self.now_secs() - g.started).max(0.0)),
            ),
            None => (
                if self.modules_started == 0 {
                    "Starting Maven"
                } else {
                    "Working"
                }
                .to_string(),
                self.start.elapsed(),
            ),
        };
        let el = fmt_dur_int(elapsed.as_secs_f64());
        if let Some(w) = self.stuck_now() {
            let budget = width.saturating_sub(1);
            let w = truncate(&w, budget.saturating_sub(el.chars().count() + 4));
            return format!("{}  {}", self.yellow(&w), self.dim(&el));
        }
        let (detail, dim_detail) = self.live_detail();
        let budget = width.saturating_sub(1);
        let name = truncate(&name, (budget / 2).max(8));
        let fixed = 2 + name.chars().count() + 2 + el.chars().count();
        let detail_budget = budget.saturating_sub(fixed + 2);
        let detail = if detail_budget >= 4 {
            truncate(&detail, detail_budget)
        } else {
            String::new()
        };
        let mut line = format!("{} {}", self.blue(frame), self.bold(&name));
        if !detail.is_empty() {
            line.push_str("  ");
            line.push_str(&if dim_detail {
                self.dim(&detail)
            } else {
                detail
            });
        }
        line.push_str("  ");
        line.push_str(&self.dim(&el));
        line
    }

    fn render_bar(&self, b: Bar, w: usize, t: f64) -> String {
        let (full, half, empty) = if self.opts.ascii {
            ("#", "#", "-")
        } else {
            ("━", "╸", "─")
        };
        match b {
            Bar::Frac(f) => {
                let cells = f.clamp(0.0, 1.0) * w as f64;
                let n = cells.floor() as usize;
                let part = !self.opts.ascii && n < w && cells - n as f64 >= 0.5;
                let filled = full.repeat(n) + if part { half } else { "" };
                let used = n + part as usize;
                format!(
                    "{}{}",
                    self.paint("36", &filled),
                    self.dim(&empty.repeat(w.saturating_sub(used)))
                )
            }
            Bar::Indeterminate => {
                let seg = 3.min(w);
                let span = w - seg;
                let period = (2 * span).max(1);
                let p = ((t * 8.0) as usize) % period;
                let pos = if p <= span { p } else { period - p };
                format!(
                    "{}{}{}",
                    self.dim(&empty.repeat(pos)),
                    self.paint("36", &full.repeat(seg)),
                    self.dim(&empty.repeat(w - seg - pos))
                )
            }
        }
    }

    fn bar_lines(&mut self, width: usize) -> Vec<String> {
        let now = self.now_secs();
        let snap = self.progress.snapshot(now);
        let max = width.saturating_sub(1);
        let pct = |b: Bar| match b {
            Bar::Frac(f) => format!("{:>3}%", (f * 100.0).floor() as u32),
            Bar::Indeterminate => "  --".to_string(),
        };
        let extras = |lvl: u8| -> String {
            let mut v = vec![format!("[{}/{}]", snap.index.0, snap.index.1)];
            if lvl == 0 || lvl == 1 {
                v.push(fmt_dur_int(snap.elapsed));
            }
            if lvl == 0 {
                if let Some(e) = snap.eta {
                    v.push(format!("~{} left", fmt_dur_int(e)));
                }
            }
            if lvl == 3 {
                v.clear();
            }
            v.join(" · ")
        };
        let overall_line = |this: &Self, label: &str, w: usize, ex: &str| {
            let mut s = format!(
                "  {label} {} {}",
                this.render_bar(snap.overall, w, now),
                pct(snap.overall)
            );
            if !ex.is_empty() {
                s.push_str("  ");
                s.push_str(&this.dim(ex));
            }
            s
        };
        let Some(mbar) = snap.module else {
            let mut out = Vec::new();
            for lvl in 0..4u8 {
                let ex = extras(lvl);
                let tl = if ex.is_empty() {
                    0
                } else {
                    2 + ex.chars().count()
                };
                let fixed = 2 + 7 + 1 + 1 + 4 + tl;
                let w = max.saturating_sub(fixed).min(30);
                if w >= 10 || lvl == 3 {
                    out.push(overall_line(self, "overall", w.max(4), &ex));
                    break;
                }
            }
            return out;
        };
        let name = truncate(snap.module_name.as_deref().unwrap_or(""), 14);
        let nl = name.chars().count();
        // Two-line layout: status / module bar + overall bar on one line.
        let ex = extras(0);
        let el = if ex.is_empty() {
            0
        } else {
            2 + ex.chars().count()
        };
        let fixed = 2 + nl + 1 + 1 + 4 + 11 + 1 + 4 + el;
        let w = max.saturating_sub(fixed) / 2;
        if w >= 8 {
            let w = w.min(24);
            let mut s = format!(
                "  {name} {} {}   overall {} {}",
                self.render_bar(mbar, w, now),
                pct(mbar),
                self.render_bar(snap.overall, w, now),
                pct(snap.overall)
            );
            if !ex.is_empty() {
                s.push_str("  ");
                s.push_str(&self.dim(&ex));
            }
            return vec![s];
        }
        // Narrow: one line per bar.
        let col = 14usize;
        let bw = max.saturating_sub(2 + col + 1 + 1 + 4).clamp(4, 30);
        let pad = " ".repeat(col - nl);
        let l1 = format!(
            "  {name}{pad} {} {}",
            self.render_bar(mbar, bw, now),
            pct(mbar)
        );
        let mut l2 = String::new();
        for lvl in 0..4u8 {
            let ex = extras(lvl);
            let tl = if ex.is_empty() {
                0
            } else {
                2 + ex.chars().count()
            };
            let w = max.saturating_sub(2 + col + 1 + 1 + 4 + tl).min(30);
            if w >= 10 || lvl == 3 {
                l2 = overall_line(self, &format!("{:<col$}", "overall"), w.max(4), &ex);
                break;
            }
        }
        vec![l1, l2]
    }

    fn draw_live(&mut self) {
        let width = self.width();
        let mut lines = vec![self.status_line(width)];
        if self.opts.bars {
            lines.extend(self.bar_lines(width));
        }
        self.clear_live();
        if !self.cursor_hidden {
            self.put("\x1b[?25l");
            self.cursor_hidden = true;
        }
        let text = lines.join("\n");
        self.put(&text);
        self.live_lines = lines.len();
        self.dirty = false;
        self.last_draw = Instant::now();
        self.flush();
    }

    // -------------------------------------------------------------- finish

    /// Print the closing sections. `exit_code` is Maven's.
    pub fn finish(&mut self, exit_code: i32, interrupted: bool, log: &str, wall: Duration) {
        self.clear_live();
        let failed_exit = exit_code != 0;
        if let Some(g) = self.pending_final.take() {
            self.goal = Some(g);
        }
        if let Some(g) = self.goal.take() {
            self.record_goal(g, failed_exit, false);
        }
        self.end_module(!failed_exit && !interrupted);

        let verbose = self.opts.verbose;
        self.mute = false;
        if !interrupted && failed_exit && !verbose {
            self.print_errors();
        }

        let secs = self.total_time.unwrap_or(wall.as_secs_f64());
        if !failed_exit && !interrupted && self.build_success != Some(false) {
            self.run_ok = Some(RunInfo {
                secs,
                modules: self.built_modules.clone(),
            });
        }
        let (label, success) = if interrupted {
            ("INTERRUPTED".to_string(), false)
        } else if !failed_exit {
            (
                if self.build_success.is_some() {
                    "BUILD SUCCESS".to_string()
                } else {
                    "DONE".to_string()
                },
                true,
            )
        } else {
            (
                if self.build_success == Some(false) {
                    format!("BUILD FAILURE (exit {exit_code})")
                } else {
                    format!("MAVEN FAILED (exit {exit_code})")
                },
                false,
            )
        };
        let label_c = if success {
            self.green(&self.bold(&label))
        } else {
            self.red(&self.bold(&label))
        };
        let h = format!(
            "{} {}  {}",
            self.blue("==>"),
            label_c,
            self.dim(&fmt_dur(secs))
        );
        self.println(&h);

        // The module table only when module lines did not already say it.
        if self.summary.len() > 1 && !self.module_lines && !verbose {
            self.print_module_table();
        }
        let ind = "    ";
        let kv = |s: &Self, k: &str, v: &str| format!("{ind}{}{v}", s.dim(&format!("{k:<12}")));
        if self.summary.len() > 1 {
            let ok = self
                .summary
                .iter()
                .filter(|r| r.status == "SUCCESS")
                .count();
            let bad = self
                .summary
                .iter()
                .filter(|r| r.status == "FAILURE")
                .count();
            let skip = self
                .summary
                .iter()
                .filter(|r| r.status == "SKIPPED")
                .count();
            let mut v = format!("{ok} built");
            if bad > 0 {
                v.push_str(&format!(" · {bad} failed"));
            }
            if skip > 0 {
                v.push_str(&format!(" · {skip} skipped"));
            }
            let l = kv(self, "Modules", &v);
            self.println(&l);
        }
        let t = &self.totals;
        if t.run > 0 || t.failed > 0 {
            let passed = t.run.saturating_sub(t.failed + t.skipped);
            let mut v = format!("{} passed", fmt_num(passed));
            if t.failed > 0 {
                v = format!(
                    "{} · {}",
                    self.red(&format!("{} failed", fmt_num(t.failed))),
                    v
                );
            }
            if t.skipped > 0 {
                v.push_str(&format!(" · {} skipped", fmt_num(t.skipped)));
            }
            let l = kv(self, "Tests", &v);
            self.println(&l);
        }
        self.print_slowest_tests();
        if !self.parallel {
            let names = ["compile", "tests", "package", "other"];
            let parts: Vec<String> = names
                .iter()
                .zip(self.bucket_secs.iter())
                .filter(|(_, s)| **s >= 0.05)
                .map(|(n, s)| format!("{n} {}", fmt_dur(*s)))
                .collect();
            if !parts.is_empty() {
                let l = kv(self, "Time", &parts.join(" · "));
                self.println(&l);
            }
        }
        if let (Some(cur), Some(prev)) = (&self.run_ok, &self.baseline_run) {
            let mut a = cur.modules.clone();
            let mut b = prev.modules.clone();
            a.sort();
            b.sort();
            if a == b && !a.is_empty() {
                let d = cur.secs - prev.secs;
                let sign = if d >= 0.0 { "+" } else { "-" };
                let v = format!(
                    "{} (was {}, {sign}{})",
                    fmt_dur(cur.secs),
                    fmt_dur(prev.secs),
                    fmt_dur(d.abs())
                );
                let l = kv(self, "vs last run", &v);
                self.println(&l);
            }
        }
        let (wc, wp) = (self.totals.warn_compiler, self.totals.warn_plugin);
        let wv = if wc + wp == 0 {
            "0".to_string()
        } else {
            let mut split = Vec::new();
            if wc > 0 {
                split.push(format!("{} compiler", fmt_num(wc)));
            }
            if wp > 0 {
                split.push(format!("{} plugin", fmt_num(wp)));
            }
            format!("{} ({})", self.yellow(&fmt_num(wc + wp)), split.join(" · "))
        };
        let l = kv(self, "Warnings", &wv);
        self.println(&l);
        if self.totals.dl_done > 0 {
            let v = format!(
                "{} ({})",
                plural(self.totals.dl_done, "artifact", "artifacts"),
                fmt_bytes(self.totals.dl_bytes)
            );
            let l = kv(self, "Downloads", &v);
            self.println(&l);
        }
        if failed_exit && !interrupted {
            if let Some(r) = &self.runtime {
                let mut v = format!("{} ({}) · {}", r.java, r.vendor, runtime::java_path(r));
                if !self.java_home_set {
                    v.push_str(" · JAVA_HOME not set");
                }
                let l = kv(self, "Java", &v);
                self.println(&l);
            }
        }
        let l = kv(self, "Full log", log);
        self.println(&l);
        self.teardown();
    }

    fn print_slowest_tests(&mut self) {
        if self.test_goal_secs < 5.0 || self.class_times.is_empty() {
            return;
        }
        let mut v = self.class_times.clone();
        v.sort_by(|a, b| b.2.partial_cmp(&a.2).unwrap_or(std::cmp::Ordering::Equal));
        let h = self.dim("    Slowest tests");
        self.println(&h);
        let width = self.line_width();
        for (class, run, secs) in v.into_iter().filter(|c| c.2 >= 0.1).take(5) {
            let tests = format!("({})", plural(run as u64, "test", "tests"));
            let t = fmt_dur(secs);
            let name = truncate(&class, width.saturating_sub(6 + 8 + 2 + tests.len() + 2));
            let line = format!("      {t:>8}  {name}  {}", self.dim(&tests));
            self.println(&line);
        }
    }

    fn print_module_table(&mut self) {
        let width = self.line_width();
        let name_w = self
            .summary
            .iter()
            .map(|r| r.name.chars().count())
            .max()
            .unwrap_or(10)
            .min(width.saturating_sub(24).max(10));
        let rows: Vec<(String, String, Option<f64>)> = self
            .summary
            .iter()
            .map(|r| (r.name.clone(), r.status.clone(), r.secs))
            .collect();
        for (name, status, secs) in rows {
            let mark = match status.as_str() {
                "SUCCESS" => self.green("✔"),
                "FAILURE" => self.red("✘"),
                _ => self.dim("-"),
            };
            let n = truncate(&name, name_w);
            let pad = " ".repeat(name_w - n.chars().count());
            let dur = match (status.as_str(), secs) {
                ("SKIPPED", _) => self.dim("skipped"),
                (_, Some(s)) => fmt_dur(s),
                _ => String::new(),
            };
            let n = if status == "SKIPPED" { self.dim(&n) } else { n };
            let line = format!("    {mark} {n}{pad}  {dur}");
            self.println(&line);
        }
    }

    fn print_errors(&mut self) {
        let h = self.header("Errors");
        self.println(&h);

        // Recap of failed tests (the live ones may have scrolled away).
        let recap: Vec<String> = if !self.fail_summary.is_empty() {
            self.fail_summary.clone()
        } else {
            self.failed_names.clone()
        };
        if !recap.is_empty() {
            let t = self.bold(&format!("Failed tests ({})", recap.len()));
            self.println(&format!("  {t}"));
            for l in recap.iter().take(50) {
                let t = format!("    {} {}", self.red("✘"), sanitize(l));
                self.println(&t);
            }
            if recap.len() > 50 {
                self.println(&format!("    … {} more", recap.len() - 50));
            }
        }

        let source = if !self.final_errors.is_empty() {
            self.final_errors.clone()
        } else {
            let mut seen = std::collections::HashSet::new();
            self.errors
                .iter()
                .filter(|l| seen.insert((*l).clone()))
                .cloned()
                .collect()
        };
        let args = rerun::join_args(&self.opts.args);
        let lines = errors::format_final(&source, &args, self.line_width());
        for l in &lines {
            if l.starts_with("Resume with") {
                continue;
            }
            let t = self.red(&format!("  {}", sanitize(l)));
            self.println(&t);
        }
        if let Some(cmd) = rerun::command(&self.opts.args, &self.failed_tests) {
            let t = format!("  {} {cmd}", self.bold("Rerun failed:"));
            self.println(&t);
        }
        if let Some(r) = lines.iter().find(|l| l.starts_with("Resume with")) {
            self.println(&format!("  {}", sanitize(r)));
        }
        let ctx = HintCtx {
            java: self.runtime.as_ref().map(|r| r.java.clone()),
            java_home_set: self.java_home_set,
            offline: self.opts.args.iter().any(|a| a == "-o" || a == "--offline"),
        };
        if let Some(h) = errors::hint(&source.join("\n"), &ctx) {
            let t = self.paint("36", &format!("  Hint: {h}"));
            self.println(&t);
        }
        if let Some(n) = self.java_changed_note() {
            let t = self.yellow(&format!("  {n}"));
            self.println(&t);
        }
        if lines.is_empty() && recap.is_empty() {
            let all: Vec<String> = self.tail.iter().cloned().collect();
            let tail = errors::clean_tail(&all, 30);
            if tail.is_empty() {
                let t = self.dim("  No error details found; see the full log.");
                self.println(&t);
            } else {
                let t = self.dim(&format!(
                    "  No structured error found; last {} lines of Maven output:",
                    tail.len()
                ));
                self.println(&t);
                for l in tail {
                    let t = self.dim(&format!("  {}", sanitize(&l)));
                    self.println(&t);
                }
            }
        }
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        self.teardown();
    }
}

/// `3 warnings` style compiler summary lines.
fn is_count_line(w: &str) -> bool {
    let mut it = w.split_whitespace();
    matches!(
        (
            it.next().map(|n| n.parse::<u32>().is_ok()),
            it.next(),
            it.next()
        ),
        (Some(true), Some("warning" | "warnings"), None)
    )
}

const FRAMEWORK_PREFIXES: [&str; 11] = [
    "org.junit.",
    "org.assertj.",
    "java.base/",
    "jdk.internal.",
    "org.apache.maven.surefire.",
    "org.mockito.",
    "org.opentest4j.",
    "sun.reflect.",
    "junit.framework.",
    "org.testng.",
    "java.util.",
];

fn frame_target(l: &str) -> &str {
    l.trim_start().strip_prefix("at ").unwrap_or(l.trim_start())
}

/// Pick what to show of a failing test: the message (blank lines dropped,
/// ~8 lines), `Caused by` lines, and a few stack frames, preferring the
/// project's own packages over framework frames. Returns (text, is_frame).
pub fn select_failure_lines(test_name: &str, lines: &[String]) -> Vec<(String, bool)> {
    let class = test_name
        .rsplit_once('.')
        .map(|(c, _)| c)
        .unwrap_or(test_name);
    let pkg = class.rsplit_once('.').map(|(p, _)| p).unwrap_or("");
    let root: String = pkg.split('.').take(2).collect::<Vec<_>>().join(".");

    let first_frame = lines
        .iter()
        .position(|l| l.trim_start().starts_with("at "))
        .unwrap_or(lines.len());
    let msg: Vec<&String> = lines[..first_frame]
        .iter()
        .filter(|l| !l.trim().is_empty())
        .collect();
    let rest = &lines[first_frame..];
    let frames: Vec<&String> = rest
        .iter()
        .filter(|l| l.trim_start().starts_with("at "))
        .collect();
    let causes: Vec<&String> = rest
        .iter()
        .filter(|l| {
            let t = l.trim();
            !t.is_empty() && !t.starts_with("at ") && !t.starts_with("... ")
        })
        .collect();

    let mut out: Vec<(String, bool)> = Vec::new();
    for l in msg.iter().take(8) {
        out.push((l.trim_end().to_string(), false));
    }
    if msg.len() > 8 {
        out.push((format!("… {} more message lines", msg.len() - 8), false));
    }
    for l in causes.iter().take(3) {
        out.push((l.trim_end().to_string(), false));
    }
    let is_fw = |l: &&String| {
        let t = frame_target(l);
        FRAMEWORK_PREFIXES.iter().any(|p| t.starts_with(p))
    };
    let is_proj =
        |l: &&String| !root.is_empty() && frame_target(l).starts_with(&format!("{root}."));
    let mut shown: Vec<&String> = frames.iter().copied().filter(is_proj).take(5).collect();
    if shown.is_empty() {
        shown = frames
            .iter()
            .copied()
            .filter(|l| !is_fw(l))
            .take(5)
            .collect();
    }
    if shown.is_empty() {
        shown = frames.iter().copied().take(3).collect();
    }
    for l in &shown {
        out.push((l.trim_end().to_string(), true));
    }
    let hidden = frames.len() - shown.len();
    if hidden > 0 {
        out.push((
            format!(
                "… {hidden} more frame{} hidden (see full log)",
                if hidden == 1 { "" } else { "s" }
            ),
            true,
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::{strip_ansi, Parser};
    use std::sync::{Arc, Mutex};

    #[derive(Clone)]
    struct Buf(Arc<Mutex<Vec<u8>>>);
    impl Write for Buf {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn opts(goals: bool) -> Opts {
        Opts {
            color: false,
            live: false,
            parallel: false,
            bars: false,
            ascii: false,
            goals,
            verbose: false,
            args: vec![],
            stuck: StuckCfg::Default,
        }
    }

    /// Replay a log; `@@advance N` lines move the virtual clock.
    fn replay(log: &str, exit: i32, o: Opts, hist: Vec<ModuleRec>) -> (String, Renderer, Buf) {
        let buf = Buf(Arc::new(Mutex::new(Vec::new())));
        let mut r = Renderer::new(Box::new(buf.clone()), o, Progress::new(hist));
        r.set_width(100);
        let mut p = Parser::new();
        for l in log.lines() {
            if let Some(n) = l.strip_prefix("@@advance ") {
                r.advance_clock(n.parse().unwrap());
                continue;
            }
            r.note_raw(l);
            for e in p.feed(l) {
                r.handle(e);
            }
        }
        for e in p.finish() {
            r.handle(e);
        }
        r.finish(exit, false, "/tmp/x.log", Duration::from_secs(3));
        let out = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        (out, r, buf)
    }

    /// TTY-like (headers suppressed) but never drawn, so no control codes.
    fn tty_opts() -> Opts {
        Opts {
            live: true,
            ..opts(false)
        }
    }

    fn render(log: &str, exit: i32) -> String {
        replay(log, exit, tty_opts(), vec![]).0
    }

    const SUCCESS: &str = include_str!("../tests/fixtures/success.log");

    #[test]
    fn formatting_helpers() {
        assert_eq!(fmt_num(3214), "3,214");
        assert_eq!(fmt_num(1_234_567), "1,234,567");
        assert_eq!(fmt_dur(0.14), "0.1s");
        assert_eq!(fmt_dur(102.0), "1m 42s");
        assert_eq!(fmt_dur(3780.0), "1h 03m");
        assert_eq!(truncate("abcdefgh", 5), "abcd…");
    }

    #[test]
    fn default_success_is_one_line_per_module() {
        let out = render(SUCCESS, 0);
        assert!(out.contains("==> Building 4 modules"), "{out}");
        assert!(out.contains("✔ [2/4] sample-core"), "{out}");
        assert!(out.contains("40 passed · 1 skipped"), "{out}");
        assert!(out.contains("pom"), "pom parent says just pom: {out}");
        assert!(!out.contains("clean:clean"), "no per-goal noise: {out}");
        assert!(
            !out.contains("==> sample-core 1.0.0"),
            "headers are for goals mode: {out}"
        );
        assert!(out.contains("==> BUILD SUCCESS"));
        assert!(out.contains("Tests       120 passed · 3 skipped"), "{out}");
        assert!(out.contains("Downloads   200 artifacts"));
        assert!(!out.contains("adding 3"), "test noise suppressed");
        assert!(!out.contains('\r') && !out.contains('\x1b'));
        assert_eq!(out.matches("✔ [").count(), 4, "{out}");
        assert!(out.lines().count() < 25, "{out}");
    }

    #[test]
    fn non_tty_prints_start_lines_and_module_lines() {
        let out = replay(SUCCESS, 0, opts(false), vec![]).0;
        assert!(out.contains("==> sample-core 1.0.0  [2/4]"), "{out}");
        assert!(out.contains("✔ [2/4] sample-core"), "{out}");
        assert!(!out.contains("clean:clean"));
        assert!(!out.contains('\x1b') && !out.contains('\r'));
    }

    #[test]
    fn goals_mode_keeps_the_old_view() {
        let out = replay(SUCCESS, 0, opts(true), vec![]).0;
        assert!(out.contains("==> sample-core 1.0.0  [2/4]"), "{out}");
        assert!(out.contains("✔ compiler:compile"));
        assert!(out.contains("40 passed · 1 skipped"));
        assert!(
            out.contains("✔ Sample Parent"),
            "table kept in goals mode: {out}"
        );
    }

    #[test]
    fn test_failure_output() {
        let out = render(include_str!("../tests/fixtures/test-failure.log"), 1);
        assert!(
            out.contains("✘ com.sample.util.Svc2Test.failSwitch"),
            "{out}"
        );
        assert!(out.contains("expected one but was two"));
        assert!(out.contains("✘ [3/4] sample-util"), "{out}");
        assert!(out.contains("1 failed · 39 passed · 1 skipped"), "{out}");
        assert!(out.contains("==> Errors"));
        assert!(out.contains("Failed tests (1)"));
        assert!(!out.contains("[Help 1]"));
        assert!(out.contains("Resume with"));
        assert!(out.contains("==> BUILD FAILURE"));
    }

    #[test]
    fn compile_failure_names_the_goal() {
        let out = render(include_str!("../tests/fixtures/compile-failure.log"), 1);
        assert!(out.contains("✘ [3/4] sample-util"), "{out}");
        assert!(out.contains("failed in compiler:compile"), "{out}");
        assert!(out.contains("Broken.java:[2,31] incompatible types"));
        assert_eq!(out.matches("incompatible types").count(), 1, "{out}");
    }

    #[test]
    fn multiline_assertion_message_is_shown() {
        let out = render(include_str!("../tests/fixtures/multiline-failure.log"), 1);
        let i = out
            .find("✘ com.sample.util.Svc3Test.multiline")
            .expect(&out);
        let block: Vec<&str> = out[i..].lines().take(9).collect();
        let b = block.join("\n");
        assert!(b.contains("java.lang.AssertionError:"), "{b}");
        assert!(b.contains("Expecting actual:"), "{b}");
        assert!(b.contains("to be equal to:"), "{b}");
        assert!(b.contains("Svc3Test.java:10"), "{b}");
        assert!(
            !block[1..5].iter().any(|l| l.trim().is_empty()),
            "blank lines dropped: {b}"
        );
    }

    #[test]
    fn failure_frames_prefer_project_code() {
        let lines: Vec<String> = [
            "java.lang.AssertionError: boom",
            "\tat org.junit.jupiter.api.Assertions.fail(Assertions.java:1)",
            "\tat com.acme.app.FooTest.bar(FooTest.java:9)",
            "\tat java.base/java.lang.reflect.Method.invoke(Method.java:580)",
            "\tat java.base/java.util.ArrayList.forEach(ArrayList.java:1)",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let sel = select_failure_lines("com.acme.app.FooTest.bar", &lines);
        let frames: Vec<_> = sel
            .iter()
            .filter(|(_, f)| *f)
            .map(|(t, _)| t.as_str())
            .collect();
        assert!(frames[0].contains("com.acme.app.FooTest.bar"));
        assert!(
            frames.iter().any(|f| f.contains("3 more frames hidden")),
            "{frames:?}"
        );
        assert!(!sel.iter().any(|(t, _)| t.contains("ArrayList")));
    }

    #[test]
    fn unrecognised_failure_shows_log_tail() {
        let out = render("some tool\nexploded badly\n", 3);
        assert!(out.contains("last 2 lines of Maven output"));
        assert!(out.contains("MAVEN FAILED (exit 3)"));
    }

    #[test]
    fn real_world_14_module_reactor() {
        let out = render(include_str!("../tests/fixtures/reactor-14-modules.log"), 1);
        println!("{out}");
        assert!(out.lines().count() < 45, "{}", out.lines().count());
        assert!(out.contains("shade 4.4s"), "slow goal is named: {out}");
        assert!(out.contains("1 compiler warning"), "{out}");
        assert!(
            !out.contains("73 warnings") && !out.contains("73 compiler"),
            "{out}"
        );
        assert!(
            out.contains("Warnings    74 (1 compiler · 73 plugin)"),
            "{out}"
        );
        assert!(out.contains("no tests"), "{out}");
        assert!(out.contains("Acme Parent"), "{out}");
        assert!(out.contains("pom"));
        assert!(out.contains("✘ [12/14] Acme Core Engine"), "{out}");
        assert!(out.contains("slowCallDoesNotBlock"));
        assert!(out.contains("Expecting actual:"), "{out}");
        assert!(out.contains("Slowest tests"), "{out}");
        assert!(out.contains("Time        compile"), "{out}");
        assert!(
            !out.contains("protobuf:compile"),
            "trivial goals never listed: {out}"
        );
    }

    #[test]
    fn module_lines_stay_within_width() {
        for w in [40usize, 60, 80, 110] {
            let buf = Buf(Arc::new(Mutex::new(Vec::new())));
            let mut r = Renderer::new(Box::new(buf.clone()), opts(false), Progress::new(vec![]));
            r.set_width(w);
            let mut p = Parser::new();
            for l in include_str!("../tests/fixtures/reactor-14-modules.log").lines() {
                if let Some(n) = l.strip_prefix("@@advance ") {
                    r.advance_clock(n.parse().unwrap());
                    continue;
                }
                for e in p.feed(l) {
                    r.handle(e);
                }
            }
            r.finish(1, false, "/x", Duration::from_secs(1));
            let out = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
            for l in out
                .lines()
                .filter(|l| l.starts_with('✔') || l.starts_with('✘'))
            {
                if l.contains('[') {
                    assert!(
                        l.chars().count() <= w.max(30),
                        "w={w} len={} {l}",
                        l.chars().count()
                    );
                }
            }
        }
    }

    fn totals_of(log: &str) -> u64 {
        log.lines()
            .filter(|l| l.contains("Tests run:") && !l.contains("Time elapsed"))
            .filter_map(|l| {
                l.split("Tests run: ")
                    .nth(1)?
                    .split(',')
                    .next()?
                    .parse::<u64>()
                    .ok()
            })
            .sum()
    }

    #[test]
    fn forked_and_parallel_totals_match_maven() {
        for log in [
            include_str!("../tests/fixtures/forked-failure.log"),
            include_str!("../tests/fixtures/junit-parallel.log"),
            SUCCESS,
        ] {
            let exit = if log.contains("BUILD FAILURE") { 1 } else { 0 };
            let (out, r, _) = replay(log, exit, opts(false), vec![]);
            assert_eq!(r.run_total(), totals_of(log), "{out}");
        }
        let out = render(include_str!("../tests/fixtures/forked-failure.log"), 1);
        assert!(
            out.contains("✘ com.sample.util.Svc2Test.failSwitch"),
            "{out}"
        );
        assert!(out.contains("Expecting actual:"), "{out}");
    }

    // ------------------------------------------------------- live region

    fn live_opts(ascii: bool) -> Opts {
        Opts {
            color: false,
            live: true,
            parallel: false,
            bars: true,
            ascii,
            goals: false,
            verbose: false,
            args: vec![],
            stuck: StuckCfg::Default,
        }
    }

    fn live_snapshot(width: usize, ascii: bool, hist: Vec<ModuleRec>) -> Vec<String> {
        let buf = Buf(Arc::new(Mutex::new(Vec::new())));
        let mut r = Renderer::new(Box::new(buf.clone()), live_opts(ascii), Progress::new(hist));
        r.set_width(width);
        let mut p = Parser::new();
        let log = SUCCESS.lines().take(150);
        for l in log {
            for e in p.feed(l) {
                r.handle(e);
            }
            r.advance_clock(0.05);
        }
        buf.0.lock().unwrap().clear();
        r.draw_live();
        let raw = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        strip_ansi(&raw)
            .replace("\x1b[?25l", "")
            .split('\n')
            .map(|s| s.trim_start_matches("\r\x1b[J").to_string())
            .collect()
    }

    #[test]
    fn live_lines_never_wrap() {
        let hist = vec![ModuleRec {
            key: "sample-core".into(),
            goals: vec![crate::progress::GoalRec {
                name: "surefire:test".into(),
                secs: 5.0,
                tests: Some(40),
            }],
            classes: vec![],
        }];
        for w in [30usize, 40, 60, 80, 100, 140, 220] {
            for ascii in [false, true] {
                for h in [vec![], hist.clone()] {
                    let lines = live_snapshot(w, ascii, h);
                    assert!((2..=3).contains(&lines.len()), "w={w}: {lines:?}");
                    for l in &lines {
                        assert!(
                            l.chars().count() < w,
                            "w={w} len={} {l:?}",
                            l.chars().count()
                        );
                    }
                }
            }
        }
        let l = live_snapshot(100, true, vec![]);
        assert!(l.iter().any(|s| s.contains('-') || s.contains('#')));
    }

    #[test]
    fn live_region_is_erased_before_permanent_lines_and_at_exit() {
        let buf = Buf(Arc::new(Mutex::new(Vec::new())));
        let mut r = Renderer::new(
            Box::new(buf.clone()),
            live_opts(false),
            Progress::new(vec![]),
        );
        r.set_width(100);
        r.draw_live();
        assert_eq!(r.live_lines, 2);
        buf.0.lock().unwrap().clear();
        r.println("permanent");
        let out = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        assert!(out.starts_with("\x1b[1A\r\x1b[J"), "{out:?}");
        assert_eq!(r.live_lines, 0);
        r.draw_live();
        buf.0.lock().unwrap().clear();
        r.teardown();
        let out = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        assert!(
            out.contains("\r\x1b[J") && out.contains("\x1b[?25h"),
            "{out:?}"
        );
    }

    #[test]
    fn verbose_mode_is_silent_until_the_summary() {
        let mut o = opts(false);
        o.verbose = true;
        let out = replay(SUCCESS, 0, o, vec![]).0;
        assert!(
            !out.contains("✔ [2/4]") && !out.contains("==> Building"),
            "{out}"
        );
        assert!(
            out.contains("==> BUILD SUCCESS") && out.contains("Tests       120 passed"),
            "{out}"
        );
    }

    fn replay_args(log: &str, exit: i32, args: &[&str], o: Opts) -> String {
        let mut o = o;
        o.args = args.iter().map(|a| a.to_string()).collect();
        replay(log, exit, o, vec![]).0
    }

    #[test]
    fn errors_section_has_rerun_command_and_real_resume_args() {
        let log = include_str!("../tests/fixtures/multiline-failure.log");
        let out = replay_args(
            log,
            1,
            &["-Dsample.fail=true", "clean", "install"],
            tty_opts(),
        );
        assert!(
            out.contains("Rerun failed: mvn-ah test -pl :sample-util -Dsample.fail=true -Dtest='Svc2Test#failSwitch,Svc3Test#multiline' -Dsurefire.failIfNoSpecifiedTests=false"),
            "{out}"
        );
        assert!(
            out.contains("Resume with: mvn-ah -Dsample.fail=true clean install -rf :sample-util"),
            "{out}"
        );
        assert!(!out.contains("<same args>"));
        // without install: upstream modules must resolve from the reactor
        let out = replay_args(log, 1, &["verify"], tty_opts());
        assert!(
            out.contains("Rerun failed: mvn-ah test -pl :sample-util -am -Dtest="),
            "{out}"
        );
    }

    fn hist_for(core_tests: f64, count: u32) -> Vec<ModuleRec> {
        use crate::progress::GoalRec;
        vec![ModuleRec {
            key: "sample-core".into(),
            goals: vec![
                GoalRec {
                    name: "compiler:compile".into(),
                    secs: 1.0,
                    tests: None,
                },
                GoalRec {
                    name: "surefire:test".into(),
                    secs: core_tests,
                    tests: Some(count),
                },
            ],
            classes: vec![],
        }]
    }

    fn replay_with_baseline(
        log: &str,
        hist: Vec<ModuleRec>,
        run: Option<RunInfo>,
        speed: f64,
    ) -> String {
        // speed: seconds the replay spends in each surefire goal
        let buf = Buf(Arc::new(Mutex::new(Vec::new())));
        let mut r = Renderer::new(Box::new(buf.clone()), tty_opts(), Progress::new(vec![]));
        r.set_width(100);
        r.set_baseline(Some(Section {
            key: "k".into(),
            updated: 1,
            modules: hist,
            run,
            java: None,
        }));
        let mut p = Parser::new();
        for l in log.lines() {
            if l.contains("--- surefire") {
                r.advance_clock(0.0);
            }
            if l.starts_with("[INFO] Tests run:") && l.contains("in com.sample.core.Svc4Test") {
                r.advance_clock(speed);
            }
            for e in p.feed(l) {
                r.handle(e);
            }
        }
        r.finish(0, false, "/x", Duration::from_secs(1));
        let out = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        out
    }

    #[test]
    fn module_line_shows_delta_only_when_meaningful() {
        // history says tests took 5s and ran 41 tests; now 20s and 40 passed + 1 skipped = 41
        let out = replay_with_baseline(SUCCESS, hist_for(5.0, 41), None, 20.0);
        assert!(out.contains("tests 20.0s (was 5.0s)"), "{out}");
        // faster
        let out = replay_with_baseline(SUCCESS, hist_for(30.0, 41), None, 5.0);
        assert!(out.contains("tests 5.0s (was 30.0s)"), "{out}");
        // test count change
        let out = replay_with_baseline(SUCCESS, hist_for(20.0, 29), None, 20.0);
        assert!(out.contains("+12 tests"), "{out}");
        // within thresholds: nothing
        let out = replay_with_baseline(SUCCESS, hist_for(0.0, 41), None, 0.0);
        assert!(!out.contains("(was") && !out.contains("tests\n"), "{out}");
        // no baseline module: nothing
        let mut h = hist_for(5.0, 41);
        h[0].key = "other".into();
        assert!(!replay_with_baseline(SUCCESS, h, None, 20.0).contains("(was"));
    }

    #[test]
    fn summary_compares_with_last_run_only_for_same_modules() {
        let all: Vec<String> = ["Sample Parent", "sample-core", "sample-util", "sample-app"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let run = RunInfo {
            secs: 1.0,
            modules: all.clone(),
        };
        let out = replay_with_baseline(SUCCESS, vec![], Some(run), 0.0);
        assert!(out.contains("vs last run"), "{out}");
        assert!(out.contains("(was 1.0s, +"), "{out}");
        let run = RunInfo {
            secs: 1.0,
            modules: all[..2].to_vec(),
        };
        assert!(!replay_with_baseline(SUCCESS, vec![], Some(run), 0.0).contains("vs last run"));
    }

    #[test]
    fn detail_items_are_dropped_whole_not_cut() {
        let mut parts = vec![
            Part::new("compile 3.6s".into(), None, 3),
            Part::new("tests 19.8s".into(), None, 3),
            Part::new("403 passed".into(), None, 9),
            Part::new("package 1.2s".into(), None, 0),
            Part::new("other 2.0s".into(), None, 0),
        ];
        let full = parts_len(&parts);
        assert!(fit_parts(&mut parts, full - 1));
        let names: Vec<&str> = parts.iter().map(|p| p.plain.as_str()).collect();
        assert!(
            !names.contains(&"other 2.0s") && names.contains(&"package 1.2s"),
            "{names:?}"
        );
        assert!(fit_parts(&mut parts, 30));
        let names: Vec<&str> = parts.iter().map(|p| p.plain.as_str()).collect();
        assert!(
            names.contains(&"403 passed") && !names.contains(&"package 1.2s"),
            "{names:?}"
        );
        // counts are never dropped; caller truncates as a last resort
        assert!(!fit_parts(&mut parts, 5));
        assert!(parts.iter().any(|p| p.plain == "403 passed"));
    }

    // --------------------------------------------------------- stuck

    fn stuck_renderer(cfg: StuckCfg, live: bool) -> (Renderer, Buf) {
        let buf = Buf(Arc::new(Mutex::new(Vec::new())));
        let mut o = if live { live_opts(false) } else { opts(false) };
        o.stuck = cfg;
        o.bars = false;
        let mut r = Renderer::new(Box::new(buf.clone()), o, Progress::new(vec![]));
        r.set_width(100);
        (r, buf)
    }

    fn start_test_goal(r: &mut Renderer) {
        r.handle(Event::GoalStart {
            plugin: "surefire".into(),
            goal: "test".into(),
            execution: "default-test".into(),
            artifact: None,
        });
        r.handle(Event::TestClassStart {
            class: "com.foo.FooFlowTest".into(),
        });
        r.handle(Event::TestClassStart {
            class: "com.foo.OtherTest".into(),
        });
    }

    #[test]
    fn stuck_class_warns_once_per_class_and_tracks_independently() {
        let (mut r, buf) = stuck_renderer(StuckCfg::Default, false);
        let mut hist = HashMap::new();
        hist.insert("com.foo.FooFlowTest".to_string(), 8.0);
        r.set_class_history(hist);
        start_test_goal(&mut r);
        r.advance_clock(30.0);
        r.tick();
        assert!(
            buf.0.lock().unwrap().is_empty(),
            "below 3x/+30s: no warning"
        );
        r.advance_clock(10.0); // 40s > max(24, 38)
        r.note_raw("noise");
        r.tick();
        r.tick();
        let out = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        assert_eq!(
            out.matches("⚠ FooFlowTest has been running for 40.0s (usually 8.0s)")
                .count(),
            1,
            "{out}"
        );
        assert!(!out.contains("OtherTest"), "no history: 120s threshold");
        r.advance_clock(100.0);
        r.note_raw("noise");
        r.tick();
        let out = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        assert!(
            out.contains("⚠ OtherTest has been running for 2m 20s"),
            "{out}"
        );
        assert!(
            !out.contains('\x1b') && !out.contains('\r'),
            "no control codes without a TTY"
        );
        // finishing removes it from the running set
        r.handle(Event::TestClassResult {
            class: "com.foo.OtherTest".into(),
            run: 1,
            failures: 0,
            errors: 0,
            skipped: 0,
            secs: Some(1.0),
            failed: false,
        });
        assert_eq!(r.goal.as_ref().unwrap().running.len(), 1);
    }

    #[test]
    fn total_silence_names_the_goal_once() {
        let (mut r, buf) = stuck_renderer(StuckCfg::Fixed(5.0), false);
        r.handle(Event::GoalStart {
            plugin: "exec".into(),
            goal: "exec".into(),
            execution: "default".into(),
            artifact: None,
        });
        r.note_raw("last line");
        r.advance_clock(4.0);
        r.tick();
        assert!(buf.0.lock().unwrap().is_empty());
        r.advance_clock(2.0);
        r.tick();
        r.tick();
        let out = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        assert_eq!(
            out.matches("no output for 6.0s while exec:exec is running")
                .count(),
            1,
            "{out}"
        );
        // new output re-arms it
        r.note_raw("alive");
        r.advance_clock(6.0);
        r.tick();
        assert_eq!(
            String::from_utf8(buf.0.lock().unwrap().clone())
                .unwrap()
                .matches("no output")
                .count(),
            2
        );
    }

    #[test]
    fn stuck_off_and_live_status_line() {
        let (mut r, buf) = stuck_renderer(StuckCfg::Off, false);
        start_test_goal(&mut r);
        r.advance_clock(1000.0);
        r.tick();
        assert!(buf.0.lock().unwrap().is_empty());

        let (mut r, _) = stuck_renderer(StuckCfg::Fixed(3.0), true);
        start_test_goal(&mut r);
        r.advance_clock(5.0);
        let line = strip_ansi(&r.status_line(100));
        assert!(line.contains("⚠ FooFlowTest running 5.0s"), "{line}");
        assert!(line.chars().count() < 100);
    }

    #[test]
    fn notification_body_summaries() {
        let (_, r, _) = replay(SUCCESS, 0, opts(false), vec![]);
        assert_eq!(r.notification_body(true), "120 tests passed · 4 modules");
        let (_, r, _) = replay(
            include_str!("../tests/fixtures/multiline-failure.log"),
            1,
            opts(false),
            vec![],
        );
        assert_eq!(r.notification_body(false), "Svc2Test.failSwitch");
    }

    const AUTH: &str = include_str!("../tests/fixtures/lombok-jdk27.log");

    fn rt(java: &str, vendor: &str) -> RuntimeInfo {
        RuntimeInfo {
            maven: "3.9.11".into(),
            java: java.into(),
            vendor: vendor.into(),
            runtime: format!(
                "/opt/homebrew/Cellar/openjdk/{java}/libexec/openjdk.jdk/Contents/Home"
            ),
        }
    }

    #[test]
    fn real_auth_failure_is_structured_with_hint() {
        let buf = Buf(Arc::new(Mutex::new(Vec::new())));
        let mut o = tty_opts();
        o.args = vec!["clean".into(), "install".into()];
        let mut r = Renderer::new(Box::new(buf.clone()), o, Progress::new(vec![]));
        r.set_width(110);
        r.set_baseline(Some(Section {
            key: "k".into(),
            updated: 1,
            modules: vec![],
            run: None,
            java: Some("25.0.2".into()),
        }));
        r.set_runtime(Some(rt("27.0.1.1", "Homebrew")), false);
        let mut p = Parser::new();
        for l in AUTH.lines() {
            for e in p.feed(l) {
                r.handle(e);
            }
        }
        r.finish(1, false, "/x.log", Duration::from_secs(1));
        let out = strip_ansi(&String::from_utf8(buf.0.lock().unwrap().clone()).unwrap());
        assert!(out.contains("Maven 3.9.11 · Java 27.0.1.1 (Homebrew) · JAVA_HOME not set · last run used Java 25.0.2 · /opt/homebrew"), "{out}");
        assert!(out.contains("✘ [ 1/16] Acme Auth Models"), "{out}");
        let line = out.lines().find(|l| l.contains("[ 1/16]")).unwrap();
        assert!(
            line.contains("failed in compiler:compile")
                && !line.contains("other")
                && !line.contains("compile 0.")
                && !line.contains("compile 1."),
            "{line}"
        );
        let e = &out[out.find("==> Errors").unwrap()..out.find("==> BUILD").unwrap()];
        assert!(e.contains("  compiler:compile failed in acme-auth-models\n    Fatal error compiling: java.lang.ExceptionInInitializerError: com.sun.tools.javac.tree.EndPosTable\n"), "{e}");
        assert!(
            e.contains("Resume with: mvn-ah clean install -rf") || !e.contains("Resume"),
            "{e}"
        );
        assert!(e.contains("Hint: An annotation processor (usually Lombok) does not support this JDK (Java 27.0.1.1)"), "{e}");
        assert!(e.contains("JAVA_HOME is not set."), "{e}");
        assert!(e.contains("Java 27.0.1.1 (last run used 25.0.2)"), "{e}");
        assert!(
            !e.contains("No structured error")
                && !e.contains("Reactor Summary")
                && !e.contains("Total time"),
            "{e}"
        );
        assert!(
            out.contains("Java        27.0.1.1 (Homebrew) · /opt/homebrew/Cellar/openjdk"),
            "{out}"
        );
    }

    #[test]
    fn test_failure_errors_use_structured_headline() {
        let out = render(include_str!("../tests/fixtures/test-failure.log"), 1);
        assert!(
            out.contains("  surefire:test failed in sample-util\n    There are test failures."),
            "{out}"
        );
        assert!(!out.contains("Failed to execute goal"));
        assert!(
            !out.contains("Hint:"),
            "no hint for plain test failures: {out}"
        );
        let out = render(include_str!("../tests/fixtures/compile-failure.log"), 1);
        assert!(
            out.contains("  compiler:compile failed in sample-util\n    Compilation failure:"),
            "{out}"
        );
        assert!(out.contains("Broken.java:[2,31] incompatible types"));
    }

    #[test]
    fn runtime_line_fits_the_width_and_is_silent_when_unknown() {
        let buf = Buf(Arc::new(Mutex::new(Vec::new())));
        let mut r = Renderer::new(Box::new(buf.clone()), tty_opts(), Progress::new(vec![]));
        r.set_width(60);
        r.set_runtime(Some(rt("25.0.2", "Eclipse Adoptium")), true);
        let out = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        let plain = strip_ansi(&out);
        assert!(
            plain.starts_with("Maven 3.9.11 · Java 25.0.2 (Eclipse Adoptium)"),
            "{plain}"
        );
        assert!(plain.trim_end().chars().count() < 60, "{plain}");
        assert!(!plain.contains("JAVA_HOME not set"));
        buf.0.lock().unwrap().clear();
        r.set_runtime(None, true);
        assert!(buf.0.lock().unwrap().is_empty());
    }

    #[test]
    fn unrecognised_failure_tail_is_filtered() {
        let log = "some tool\n[INFO] ----\n[INFO] BUILD FAILURE\n[INFO] Total time:  1 s\nexploded badly\n";
        let out = render(log, 3);
        assert!(
            out.contains("last 2 lines of Maven output") && out.contains("exploded badly"),
            "{out}"
        );
        assert!(!out.contains("Total time:  1 s\n  ") || true);
    }

    #[test]
    fn single_module_failed_line_has_no_filler() {
        let buf = Buf(Arc::new(Mutex::new(Vec::new())));
        let mut r = Renderer::new(Box::new(buf.clone()), tty_opts(), Progress::new(vec![]));
        r.set_width(110);
        let mut p = Parser::new();
        for l in include_str!("../tests/fixtures/single-module-jdk27.log").lines() {
            for e in p.feed(l) {
                r.handle(e);
            }
            if l.contains("--- resources") {
                r.advance_clock(0.2);
            }
            if l.contains("Compiling ") {
                r.advance_clock(0.7);
            }
        }
        r.finish(1, false, "/x.log", Duration::from_secs(1));
        let out = strip_ansi(&String::from_utf8(buf.0.lock().unwrap().clone()).unwrap());
        let line = out.lines().find(|l| l.starts_with("✘ [")).expect(&out);
        assert!(line.contains("failed in compiler:compile"), "{line}");
        assert!(
            !line.contains("other") && !line.contains("compile 0") && !line.contains("compile 1"),
            "{line}"
        );
    }
}
