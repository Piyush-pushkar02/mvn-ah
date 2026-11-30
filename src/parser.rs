//! Pure Maven output parser: one raw line in, zero or more [`Event`]s out.
//!
//! No I/O and no clocks here, so it is trivially unit-testable against real
//! captured logs (see `tests/fixtures/`).

use regex::Regex;
use std::sync::OnceLock;

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// Module names from the `Reactor Build Order:` block.
    ReactorOrder {
        modules: Vec<String>,
    },
    ModuleStart {
        artifact: Option<String>,
        name: String,
        version: String,
        index: Option<(u32, u32)>,
    },
    GoalStart {
        /// Short plugin name, e.g. `compiler`, `surefire`.
        plugin: String,
        goal: String,
        execution: String,
        artifact: Option<String>,
    },
    /// Packaging from the `[ jar ]` banner line.
    Packaging(String),
    /// `Compiling N source files ...`
    Compile {
        files: u32,
    },
    /// `Copying N resources ...`
    Resources {
        count: u32,
    },
    TestClassStart {
        class: String,
    },
    TestClassResult {
        class: String,
        run: u32,
        failures: u32,
        errors: u32,
        skipped: u32,
        secs: Option<f64>,
        failed: bool,
    },
    /// A complete failing-test block (name, FAILURE|ERROR, message + stack lines).
    TestFailure {
        name: String,
        kind: String,
        lines: Vec<String>,
    },
    /// Per-module `Tests run: N, ...` line without a class (cross-check / fallback).
    TestAggregate {
        run: u32,
        failures: u32,
        errors: u32,
        skipped: u32,
    },
    /// Anything a test printed (suppressed on the terminal, kept in the log).
    TestOutput(String),
    /// A line from the `[ERROR] Failures:` / `Errors:` summary blocks.
    FailureSummary(String),
    DownloadStart,
    Downloaded {
        bytes: u64,
    },
    Warning(String),
    /// `[ERROR]` line seen before the build result.
    Error(String),
    /// `[ERROR]` line seen after `BUILD FAILURE` (the final report block).
    FinalError(String),
    ReactorSummaryStart,
    ReactorSummaryLine {
        name: String,
        status: String,
        secs: Option<f64>,
    },
    BuildResult {
        success: bool,
    },
    TotalTime {
        secs: f64,
    },
    /// A line we did not recognise (useful as a liveness hint).
    Raw(String),
    /// Decorations / blanks that carry no information.
    Noise,
}

struct Patterns {
    level: Regex,
    ansi: Regex,
    goal: Regex,
    banner: Regex,
    dashes: Regex,
    building: Regex,
    reactor_entry: Regex,
    reactor_line: Regex,
    tests_run: Regex,
    test_fail: Regex,
    test_fail_old: Regex,
    running: Regex,
    compiling: Regex,
    copying: Regex,
    downloading: Regex,
    downloaded: Regex,
    total_time: Regex,
    summary_hdr: Regex,
    packaging: Regex,
}

fn pats() -> &'static Patterns {
    static P: OnceLock<Patterns> = OnceLock::new();
    P.get_or_init(|| Patterns {
        level: Regex::new(r"^\[(INFO|WARNING|ERROR|DEBUG)\] ?(.*)$").unwrap(),
        ansi: Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]").unwrap(),
        goal: Regex::new(
            r"^--- (.+?):([^:\s]+):([^:\s()]+) \(([^)]*)\)(?: @ (\S+))? ---$",
        )
        .unwrap(),
        banner: Regex::new(r"^-+< (\S+):(\S+) >-+$").unwrap(),
        dashes: Regex::new(r"^-{10,}$").unwrap(),
        building: Regex::new(r"^Building (.+?) (\S+)(?:\s+\[(\d+)/(\d+)\])?$").unwrap(),
        reactor_entry: Regex::new(r"^(.+?)\s+\[([\w-]+)\]$").unwrap(),
        reactor_line: Regex::new(
            r"^(.+?) \.{2,} (SUCCESS|FAILURE|SKIPPED)(?:\s+\[\s*([^\]]+?)\s*\])?$",
        )
        .unwrap(),
        tests_run: Regex::new(
            r"^Tests run: (\d+), Failures: (\d+), Errors: (\d+), Skipped: (\d+)(?:, Time elapsed: ([\d.,]+) ?(?:s|sec))?(?: <<< (FAILURE|ERROR)!)?(?: ?(?:--|-) in (.+))?$",
        )
        .unwrap(),
        test_fail: Regex::new(r"^(\S+) -- Time elapsed: [\d.,]+ s <<< (FAILURE|ERROR)!$").unwrap(),
        test_fail_old: Regex::new(
            r"^(\S+?)\(([\w.$]+)\)\s+Time elapsed: [\d.,]+ (?:s|sec)\s+<<< (FAILURE|ERROR)!$",
        )
        .unwrap(),
        running: Regex::new(r"^Running (\S.*)$").unwrap(),
        compiling: Regex::new(r"^Compiling (\d+) source files?").unwrap(),
        copying: Regex::new(r"^Copying (\d+) resources?").unwrap(),
        downloading: Regex::new(r"^Downloading(?: from \S+)?: \S+").unwrap(),
        downloaded: Regex::new(
            r"^Downloaded(?: from \S+)?: \S+ \(([\d.,]+) (B|kB|KB|MB|GB)(?: at [^)]*)?\)$",
        )
        .unwrap(),
        total_time: Regex::new(r"^Total time:\s+(.+?)(?:\s+\(Wall Clock\))?$").unwrap(),
        packaging: Regex::new(r"^-+\[ ?(\S+) ?\]-+$").unwrap(),
        summary_hdr: Regex::new(r"^(Failures|Errors|Flakes):\s*$").unwrap(),
    })
}

/// Remove ANSI escape sequences.
pub fn strip_ansi(s: &str) -> String {
    pats().ansi.replace_all(s, "").into_owned()
}

/// `1.589 s` -> 1.589, `01:42 min` -> 102, `1:02 h` -> 3720.
pub fn parse_duration(s: &str) -> Option<f64> {
    let s = s.trim();
    if let Some(v) = s.strip_suffix(" min") {
        let (m, sec) = v.trim().split_once(':')?;
        return Some(m.parse::<f64>().ok()? * 60.0 + sec.parse::<f64>().ok()?);
    }
    if let Some(v) = s.strip_suffix(" h") {
        let (h, m) = v.trim().split_once(':')?;
        return Some(h.parse::<f64>().ok()? * 3600.0 + m.parse::<f64>().ok()? * 60.0);
    }
    if let Some(v) = s.strip_suffix(" s") {
        return v.trim().replace(',', ".").parse().ok();
    }
    None
}

fn parse_bytes(num: &str, unit: &str) -> u64 {
    let n: f64 = num.replace(',', ".").parse().unwrap_or(0.0);
    let mul = match unit {
        "kB" | "KB" => 1_000.0,
        "MB" => 1_000_000.0,
        "GB" => 1_000_000_000.0,
        _ => 1.0,
    };
    (n * mul) as u64
}

/// Maven prints `compiler` (3.9) or `maven-compiler-plugin` (older): normalise.
pub fn short_plugin(p: &str) -> String {
    let last = p.rsplit(':').next().unwrap_or(p);
    let s = last.strip_prefix("maven-").unwrap_or(last);
    s.strip_suffix("-maven-plugin")
        .or_else(|| s.strip_suffix("-plugin"))
        .unwrap_or(s)
        .to_string()
}

fn num(s: &str) -> u32 {
    s.parse().unwrap_or(0)
}

struct FailureBlock {
    name: String,
    kind: String,
    lines: Vec<String>,
    seen_frame: bool,
}

enum Mode {
    Normal,
    ReactorOrder { modules: Vec<String> },
    SummaryBlock,
}

pub struct Parser {
    mode: Mode,
    failure: Option<FailureBlock>,
    /// Banners seen but not yet followed by `Building` (parallel builds print several first).
    pending_artifacts: Vec<String>,
    expect_building: bool,
    in_summary: bool,
    in_tests: bool,
    running: usize,
    test_goal: bool,
    after_build: bool,
}

impl Default for Parser {
    fn default() -> Self {
        Self::new()
    }
}

impl Parser {
    pub fn new() -> Self {
        Parser {
            mode: Mode::Normal,
            failure: None,
            pending_artifacts: Vec::new(),
            expect_building: false,
            in_summary: false,
            in_tests: false,
            running: 0,
            test_goal: false,
            after_build: false,
        }
    }

    /// Flush pending state at end of stream.
    pub fn finish(&mut self) -> Vec<Event> {
        let mut out = Vec::new();
        if let Mode::ReactorOrder { modules } = std::mem::replace(&mut self.mode, Mode::Normal) {
            if !modules.is_empty() {
                out.push(Event::ReactorOrder { modules });
            }
        }
        self.flush_failure(&mut out);
        out
    }

    fn flush_failure(&mut self, out: &mut Vec<Event>) {
        if let Some(mut b) = self.failure.take() {
            while b.lines.last().map(|l| l.trim().is_empty()).unwrap_or(false) {
                b.lines.pop();
            }
            out.push(Event::TestFailure {
                name: b.name,
                kind: b.kind,
                lines: b.lines,
            });
        }
    }

    pub fn feed(&mut self, raw: &str) -> Vec<Event> {
        let p = pats();
        let mut out = Vec::new();
        let clean = strip_ansi(raw);
        let (level, msg) = match p.level.captures(&clean) {
            Some(c) => (
                Some(c.get(1).unwrap().as_str().to_string()),
                c.get(2).unwrap().as_str().trim_end().to_string(),
            ),
            None => (None, clean.trim_end().to_string()),
        };

        // Continuation of a failing-test block: everything unprefixed belongs
        // to it (multi-line messages may contain blank lines) until a
        // `[LEVEL]` line, or a blank line after the stack trace has started.
        if self.failure.is_some() && level.is_none() {
            let b = self.failure.as_mut().unwrap();
            let blank = msg.trim().is_empty();
            if blank && b.seen_frame {
                self.flush_failure(&mut out);
                return out;
            }
            if msg.trim_start().starts_with("at ") {
                b.seen_frame = true;
            }
            if b.lines.len() < 400 {
                b.lines.push(msg);
            }
            return out;
        }
        self.flush_failure(&mut out);

        let Some(level) = level else {
            // Unprefixed line.
            self.expect_building = false;
            if self.in_tests {
                out.push(Event::TestOutput(msg));
            } else if msg.trim().is_empty() {
                out.push(Event::Noise);
            } else {
                out.push(Event::Raw(msg));
            }
            return out;
        };

        // Reactor build order block.
        if let Mode::ReactorOrder { modules } = &mut self.mode {
            if msg.is_empty() {
                if !modules.is_empty() {
                    let modules = std::mem::take(modules);
                    self.mode = Mode::Normal;
                    out.push(Event::ReactorOrder { modules });
                }
                out.push(Event::Noise);
                return out;
            }
            if let Some(c) = p.reactor_entry.captures(&msg) {
                modules.push(c[1].trim().to_string());
                out.push(Event::Noise);
                return out;
            }
            let modules = std::mem::take(modules);
            self.mode = Mode::Normal;
            if !modules.is_empty() {
                out.push(Event::ReactorOrder { modules });
            }
        }

        // `[ERROR] Failures:` / `Errors:` summary block.
        if let Mode::SummaryBlock = self.mode {
            if level != "INFO" && msg.starts_with(' ') && !msg.trim().is_empty() {
                out.push(Event::FailureSummary(msg.trim().to_string()));
                return out;
            }
            self.mode = Mode::Normal;
        }

        let was_expecting = self.expect_building;
        self.expect_building = false;

        if msg.is_empty() {
            out.push(Event::Noise);
            self.expect_building = was_expecting;
            return out;
        }

        // Downloads.
        if let Some(c) = p.downloaded.captures(&msg) {
            out.push(Event::Downloaded {
                bytes: parse_bytes(&c[1], &c[2]),
            });
            return out;
        }
        if p.downloading.is_match(&msg) {
            out.push(Event::DownloadStart);
            return out;
        }

        if msg == "Reactor Build Order:" {
            self.mode = Mode::ReactorOrder {
                modules: Vec::new(),
            };
            out.push(Event::Noise);
            return out;
        }
        if msg.starts_with("Reactor Summary") {
            self.in_summary = true;
            self.in_tests = false;
            out.push(Event::ReactorSummaryStart);
            return out;
        }
        if self.in_summary {
            if let Some(c) = p.reactor_line.captures(&msg) {
                out.push(Event::ReactorSummaryLine {
                    name: c[1].trim().to_string(),
                    status: c[2].to_string(),
                    secs: c.get(3).and_then(|m| parse_duration(m.as_str())),
                });
                return out;
            }
        }
        if msg == "BUILD SUCCESS" || msg == "BUILD FAILURE" {
            self.in_summary = false;
            self.in_tests = false;
            self.after_build = true;
            out.push(Event::BuildResult {
                success: msg == "BUILD SUCCESS",
            });
            return out;
        }
        if let Some(c) = p.total_time.captures(&msg) {
            if let Some(secs) = parse_duration(&c[1]) {
                out.push(Event::TotalTime { secs });
                return out;
            }
        }

        // Module banner + `Building name version [i/n]`.
        if let Some(c) = p.banner.captures(&msg) {
            self.pending_artifacts.push(c[2].to_string());
            self.expect_building = true;
            out.push(Event::Noise);
            return out;
        }
        if p.dashes.is_match(&msg) {
            self.expect_building = true;
            out.push(Event::Noise);
            return out;
        }
        if was_expecting || !self.pending_artifacts.is_empty() {
            if let Some(c) = p.building.captures(&msg) {
                self.in_tests = false;
                self.running = 0;
                self.test_goal = false;
                out.push(Event::ModuleStart {
                    artifact: if self.pending_artifacts.is_empty() {
                        None
                    } else {
                        Some(self.pending_artifacts.remove(0))
                    },
                    name: c[1].to_string(),
                    version: c[2].to_string(),
                    index: match (c.get(3), c.get(4)) {
                        (Some(i), Some(n)) => Some((num(i.as_str()), num(n.as_str()))),
                        _ => None,
                    },
                });
                return out;
            }
        }
        if msg.starts_with("  from ") {
            out.push(Event::Noise);
            return out;
        }
        if let Some(c) = p.packaging.captures(&msg) {
            out.push(Event::Packaging(c[1].to_string()));
            return out;
        }
        if msg.starts_with("--------") && msg.contains("[ ") {
            out.push(Event::Noise);
            return out;
        }

        // Goal start.
        if let Some(c) = p.goal.captures(&msg) {
            self.in_tests = false;
            self.running = 0;
            let plugin = short_plugin(&c[1]);
            self.test_goal = plugin == "surefire" || plugin == "failsafe";
            out.push(Event::GoalStart {
                plugin,
                goal: c[3].to_string(),
                execution: c[4].to_string(),
                artifact: c.get(5).map(|m| m.as_str().to_string()),
            });
            return out;
        }

        // Surefire / failsafe.
        if self.test_goal {
            if let Some(c) = p.running.captures(&msg) {
                self.in_tests = true;
                self.running += 1;
                out.push(Event::TestClassStart {
                    class: c[1].to_string(),
                });
                return out;
            }
            if msg.trim() == "T E S T S" {
                out.push(Event::Noise);
                return out;
            }
            if msg == "Results:" {
                self.in_tests = false;
                self.running = 0;
                out.push(Event::Noise);
                return out;
            }
        }
        if let Some(c) = p.tests_run.captures(&msg) {
            let (run, f, e, s) = (num(&c[1]), num(&c[2]), num(&c[3]), num(&c[4]));
            if let Some(class) = c.get(7) {
                self.running = self.running.saturating_sub(1);
                out.push(Event::TestClassResult {
                    class: class.as_str().trim().to_string(),
                    run,
                    failures: f,
                    errors: e,
                    skipped: s,
                    secs: c
                        .get(5)
                        .and_then(|m| m.as_str().replace(',', ".").parse().ok()),
                    failed: c.get(6).is_some() || f + e > 0,
                });
            } else if c.get(5).is_none() {
                self.in_tests = false;
                out.push(Event::TestAggregate {
                    run,
                    failures: f,
                    errors: e,
                    skipped: s,
                });
            } else {
                out.push(Event::Raw(msg));
            }
            return out;
        }
        if level == "ERROR" {
            if let Some(c) = p.test_fail.captures(&msg) {
                self.failure = Some(FailureBlock {
                    name: c[1].to_string(),
                    kind: c[2].to_string(),
                    lines: Vec::new(),
                    seen_frame: false,
                });
                return out;
            }
            if let Some(c) = p.test_fail_old.captures(&msg) {
                self.failure = Some(FailureBlock {
                    name: format!("{}.{}", &c[2], &c[1]),
                    kind: c[3].to_string(),
                    lines: Vec::new(),
                    seen_frame: false,
                });
                return out;
            }
        }
        if p.summary_hdr.is_match(&msg) && level != "INFO" {
            self.mode = Mode::SummaryBlock;
            out.push(Event::Noise);
            return out;
        }
        if let Some(c) = p.compiling.captures(&msg) {
            out.push(Event::Compile { files: num(&c[1]) });
            return out;
        }
        if let Some(c) = p.copying.captures(&msg) {
            out.push(Event::Resources { count: num(&c[1]) });
            return out;
        }

        // Anything else, by level.
        match level.as_str() {
            "ERROR" => out.push(if self.after_build {
                Event::FinalError(msg)
            } else {
                Event::Error(msg)
            }),
            _ if self.in_tests && self.running > 0 => out.push(Event::TestOutput(msg)),
            "WARNING" => out.push(Event::Warning(msg)),
            "DEBUG" => out.push(Event::Noise),
            _ => out.push(Event::Raw(msg)),
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SUCCESS: &str = include_str!("../tests/fixtures/success.log");
    const TEST_FAIL: &str = include_str!("../tests/fixtures/test-failure.log");
    const COMPILE_FAIL: &str = include_str!("../tests/fixtures/compile-failure.log");

    fn parse(log: &str) -> Vec<Event> {
        let mut p = Parser::new();
        let mut v: Vec<Event> = log.lines().flat_map(|l| p.feed(l)).collect();
        v.extend(p.finish());
        v
    }

    fn feed_all(lines: &[&str]) -> Vec<Event> {
        let mut p = Parser::new();
        let mut v: Vec<Event> = lines.iter().flat_map(|l| p.feed(l)).collect();
        v.extend(p.finish());
        v
    }

    #[test]
    fn success_reactor_and_modules() {
        let ev = parse(SUCCESS);
        let order = ev.iter().find_map(|e| match e {
            Event::ReactorOrder { modules } => Some(modules.clone()),
            _ => None,
        });
        assert_eq!(
            order.unwrap(),
            vec!["Sample Parent", "sample-core", "sample-util", "sample-app"]
        );
        let starts: Vec<_> = ev
            .iter()
            .filter_map(|e| match e {
                Event::ModuleStart {
                    artifact,
                    name,
                    version,
                    index,
                } => Some((artifact.clone(), name.clone(), version.clone(), *index)),
                _ => None,
            })
            .collect();
        assert_eq!(starts.len(), 4);
        assert_eq!(
            starts[0],
            (
                Some("sample-parent".into()),
                "Sample Parent".into(),
                "1.0.0".into(),
                Some((1, 4))
            )
        );
        assert_eq!(starts[3].3, Some((4, 4)));
        // `Building jar: ...` must not be mistaken for a module.
        assert!(!ev
            .iter()
            .any(|e| matches!(e, Event::ModuleStart { name, .. } if name.starts_with("jar"))));
    }

    #[test]
    fn success_goals_and_details() {
        let ev = parse(SUCCESS);
        let goals: Vec<String> = ev
            .iter()
            .filter_map(|e| match e {
                Event::GoalStart { plugin, goal, .. } => Some(format!("{plugin}:{goal}")),
                _ => None,
            })
            .collect();
        for g in [
            "clean:clean",
            "resources:resources",
            "compiler:compile",
            "compiler:testCompile",
            "surefire:test",
            "jar:jar",
            "install:install",
        ] {
            assert!(goals.iter().any(|x| x == g), "missing goal {g}: {goals:?}");
        }
        assert!(ev.contains(&Event::Packaging("jar".into())));
        assert!(ev.contains(&Event::Packaging("pom".into())));
        assert!(ev.contains(&Event::Compile { files: 4 }));
        assert!(ev.contains(&Event::Resources { count: 1 }));
    }

    #[test]
    fn success_test_counts_and_noise() {
        let ev = parse(SUCCESS);
        let (mut run, mut skipped, mut failed, mut classes) = (0, 0, 0, 0);
        for e in &ev {
            if let Event::TestClassResult {
                run: r,
                failures,
                errors,
                skipped: s,
                ..
            } = e
            {
                run += r;
                skipped += s;
                failed += failures + errors;
                classes += 1;
            }
        }
        // 3 modules x (4 classes); core/util/app each 41 tests, 1 skipped.
        assert_eq!((run, skipped, failed, classes), (123, 3, 0, 12));
        let aggs = ev
            .iter()
            .filter(|e| {
                matches!(
                    e,
                    Event::TestAggregate {
                        run: 41,
                        skipped: 1,
                        ..
                    }
                )
            })
            .count();
        assert_eq!(aggs, 3, "aggregate lines are separate events");
        let noise = ev
            .iter()
            .filter(|e| matches!(e, Event::TestOutput(_)))
            .count();
        assert!(
            noise > 100,
            "test stdout/stderr must be classified: {noise}"
        );
        assert!(ev.contains(&Event::TestOutput("adding 3".into())));
        assert!(ev.contains(&Event::TestOutput("some stderr noise from Svc1Test".into())));
        // Skipped class result arrives with a [WARNING] prefix.
        assert!(ev.iter().any(
            |e| matches!(e, Event::TestClassResult { class, skipped: 1, .. } if class == "com.sample.core.Svc3Test")
        ));
    }

    #[test]
    fn success_downloads_and_build_result() {
        let ev = parse(SUCCESS);
        let starts = ev
            .iter()
            .filter(|e| matches!(e, Event::DownloadStart))
            .count();
        let done: Vec<u64> = ev
            .iter()
            .filter_map(|e| match e {
                Event::Downloaded { bytes } => Some(*bytes),
                _ => None,
            })
            .collect();
        assert_eq!(starts, 200);
        assert_eq!(done.len(), 200);
        assert!(done.iter().sum::<u64>() > 1_000_000);
        assert!(ev.contains(&Event::BuildResult { success: true }));
        assert!(ev
            .iter()
            .any(|e| matches!(e, Event::TotalTime { secs } if *secs > 0.0)));
        let summary: Vec<_> = ev
            .iter()
            .filter(
                |e| matches!(e, Event::ReactorSummaryLine { status, .. } if status == "SUCCESS"),
            )
            .collect();
        assert_eq!(summary.len(), 4);
    }

    #[test]
    fn jvm_startup_warnings_are_not_maven_warnings() {
        let ev = parse(SUCCESS);
        assert!(!ev
            .iter()
            .any(|e| matches!(e, Event::Warning(w) if w.contains("Unsafe"))));
        assert!(ev.iter().any(
            |e| matches!(e, Event::Raw(r) if r.starts_with("WARNING: A terminally deprecated"))
        ));
    }

    #[test]
    fn test_failure_block_is_captured() {
        let ev = parse(TEST_FAIL);
        let f = ev
            .iter()
            .find_map(|e| match e {
                Event::TestFailure { name, kind, lines } => Some((name, kind, lines)),
                _ => None,
            })
            .expect("a test failure");
        assert_eq!(f.0, "com.sample.util.Svc2Test.failSwitch");
        assert_eq!(f.1, "FAILURE");
        assert!(f.2[0].contains("expected one but was two"));
        assert!(f.2.iter().any(|l| l.contains("Svc2Test.java:11")));
        // blank line ended the block; the following class start is not swallowed
        assert!(!f.2.iter().any(|l| l.contains("Running")));
        assert!(ev.contains(&Event::TestClassStart {
            class: "com.sample.util.Svc4Test".into()
        }));
        let failed_class = ev.iter().any(|e| {
            matches!(e, Event::TestClassResult { class, failures: 1, failed: true, .. } if class == "com.sample.util.Svc2Test")
        });
        assert!(failed_class);
        assert!(ev.iter().any(
            |e| matches!(e, Event::FailureSummary(s) if s.starts_with("Svc2Test.failSwitch:11"))
        ));
        assert!(ev.contains(&Event::BuildResult { success: false }));
        assert!(ev
            .iter()
            .any(|e| matches!(e, Event::FinalError(s) if s.contains("There are test failures"))));
        let skipped = ev
            .iter()
            .filter(
                |e| matches!(e, Event::ReactorSummaryLine { status, .. } if status == "SKIPPED"),
            )
            .count();
        assert_eq!(skipped, 1);
        // The aggregate must not double count: only class lines carry a class.
        assert!(ev.iter().any(|e| matches!(
            e,
            Event::TestAggregate {
                run: 41,
                failures: 1,
                ..
            }
        )));
    }

    #[test]
    fn compile_failure_errors() {
        let ev = parse(COMPILE_FAIL);
        assert!(ev.contains(&Event::BuildResult { success: false }));
        assert!(ev.iter().any(
            |e| matches!(e, Event::Error(s) if s.contains("Broken.java:[2,31] incompatible types"))
        ));
        let finals: Vec<&String> = ev
            .iter()
            .filter_map(|e| match e {
                Event::FinalError(s) => Some(s),
                _ => None,
            })
            .collect();
        assert!(finals
            .iter()
            .any(|s| s.starts_with("Failed to execute goal")));
        assert!(finals
            .iter()
            .any(|s| s.contains("symbol:   method undefinedCall()")));
        assert!(finals.iter().any(|s| s.contains("-rf :sample-util")));
        assert!(!ev.iter().any(|e| matches!(e, Event::TestFailure { .. })));
    }

    #[test]
    fn old_style_shapes() {
        let ev = feed_all(&[
            "[INFO] Building my-app 1.2.3",
            "[INFO] --- maven-surefire-plugin:2.22.2:test (default-test) @ my-app ---",
            "[INFO] Running com.foo.BarTest",
            "hello from test",
            "[ERROR] Tests run: 2, Failures: 1, Errors: 0, Skipped: 0, Time elapsed: 0.5 sec <<< FAILURE! - in com.foo.BarTest",
            "[ERROR] testX(com.foo.BarTest)  Time elapsed: 0.01 sec  <<< FAILURE!",
            "java.lang.AssertionError: boom",
            "\tat com.foo.BarTest.testX(BarTest.java:10)",
            "",
            "[INFO] Tests run: 3, Failures: 0, Errors: 0, Skipped: 1, Time elapsed: 0.5 sec - in com.foo.OkTest",
        ]);
        assert!(ev.contains(&Event::GoalStart {
            plugin: "surefire".into(),
            goal: "test".into(),
            execution: "default-test".into(),
            artifact: Some("my-app".into())
        }));
        assert!(ev.contains(&Event::TestOutput("hello from test".into())));
        assert!(ev.iter().any(|e| matches!(e, Event::TestClassResult { class, failed: true, failures: 1, .. } if class == "com.foo.BarTest")));
        assert!(ev.iter().any(|e| matches!(e, Event::TestFailure { name, lines, .. } if name == "com.foo.BarTest.testX" && lines.len() == 2)));
        assert!(ev.iter().any(|e| matches!(e, Event::TestClassResult { class, run: 3, skipped: 1, .. } if class == "com.foo.OkTest")));
        // Without a banner, a bare "Building" line is not a module start.
        assert!(!ev.iter().any(|e| matches!(e, Event::ModuleStart { .. })));
    }

    #[test]
    fn old_style_module_header_and_long_goal_names() {
        let ev = feed_all(&[
            "[INFO] ------------------------------------------------------------------------",
            "[INFO] Building Fancy App 2.0-SNAPSHOT",
            "[INFO] ------------------------------------------------------------------------",
            "[INFO] --- maven-compiler-plugin:3.11.0:compile (default-compile) @ fancy ---",
            "[INFO] --- org.codehaus.mojo:exec-maven-plugin:3.1.0:exec (default) @ fancy ---",
        ]);
        assert!(ev.contains(&Event::ModuleStart {
            artifact: None,
            name: "Fancy App".into(),
            version: "2.0-SNAPSHOT".into(),
            index: None
        }));
        assert!(ev.iter().any(|e| matches!(e, Event::GoalStart { plugin, goal, .. } if plugin == "compiler" && goal == "compile")));
        assert!(ev.iter().any(|e| matches!(e, Event::GoalStart { plugin, goal, .. } if plugin == "exec" && goal == "exec")));
    }

    #[test]
    fn durations_and_sizes() {
        assert_eq!(parse_duration("1.589 s"), Some(1.589));
        assert_eq!(parse_duration("01:42 min"), Some(102.0));
        assert_eq!(parse_duration("1:02 h"), Some(3720.0));
        assert_eq!(parse_duration("nonsense"), None);
        let ev = feed_all(&[
            "[INFO] Downloaded from central: https://x/y.jar (12 kB at 1.2 MB/s)",
            "[INFO] Total time:  01:42 min",
            "[INFO] Total time:  2.569 s (Wall Clock)",
        ]);
        assert_eq!(ev[0], Event::Downloaded { bytes: 12_000 });
        assert_eq!(ev[1], Event::TotalTime { secs: 102.0 });
        assert_eq!(ev[2], Event::TotalTime { secs: 2.569 });
    }

    #[test]
    fn ansi_is_stripped() {
        let ev = feed_all(&["\x1b[1;34mINFO\x1b[m", "[\x1b[1;34mINFO\x1b[m] \x1b[1m--- \x1b[0;32mclean:3.2.0:clean\x1b[m (default-clean) @ a ---"]);
        assert!(matches!(ev[0], Event::Raw(_)));
        // colour inside the bracketed level breaks the level prefix: stays raw, no panic
        assert_eq!(ev.len(), 2);
    }

    #[test]
    fn garbage_never_panics() {
        let ev = feed_all(&[
            "",
            "[INFO]",
            "[ERROR]",
            "[WARNING] ",
            "\u{0}\u{1}",
            "Tests run: x",
            "[INFO] Tests run: 1, Failures: 0, Errors: 0, Skipped: 0, Time elapsed: 1 s",
        ]);
        assert!(!ev.is_empty());
    }

    #[test]
    fn multiline_message_survives_blank_lines() {
        let ev = parse(include_str!("../tests/fixtures/multiline-failure.log"));
        let f = ev
            .iter()
            .find_map(|e| match e {
                Event::TestFailure { name, lines, .. } if name.ends_with("Svc3Test.multiline") => {
                    Some(lines)
                }
                _ => None,
            })
            .expect("multiline failure");
        let text = f.join("\n");
        assert!(
            text.contains("Expecting actual:") && text.contains("to be equal to:"),
            "{text}"
        );
        assert!(f.iter().any(|l| l.contains("Svc3Test.java:10")));
        assert!(
            !f.last().unwrap().trim().is_empty(),
            "trailing blanks stripped"
        );
    }

    #[test]
    fn interleaved_forked_and_parallel_runs() {
        for (name, log) in [
            (
                "forked",
                include_str!("../tests/fixtures/forked-failure.log"),
            ),
            (
                "junit-parallel",
                include_str!("../tests/fixtures/junit-parallel.log"),
            ),
        ] {
            let ev = parse(log);
            let (mut running, mut max) = (0i32, 0i32);
            let (mut run, mut agg) = (0u32, 0u32);
            for e in &ev {
                match e {
                    Event::TestClassStart { .. } => {
                        running += 1;
                        max = max.max(running);
                    }
                    Event::TestClassResult { run: r, .. } => {
                        running -= 1;
                        run += r;
                    }
                    Event::TestAggregate { run: r, .. } => agg += r,
                    _ => {}
                }
            }
            assert!(max >= 2, "{name}: classes overlap (max {max})");
            assert_eq!(run, agg, "{name}: class lines equal Maven's aggregates");
            assert_eq!(running, 0, "{name}");
        }
        let ev = parse(include_str!("../tests/fixtures/forked-failure.log"));
        assert!(ev
            .iter()
            .any(|e| matches!(e, Event::TestFailure { name, .. } if name.ends_with("failSwitch"))));
        assert!(ev.iter().any(|e| matches!(e, Event::TestFailure { name, lines, .. } if name.ends_with("multiline") && lines.iter().any(|l| l.contains("Expecting actual")))));
    }

    #[test]
    fn parallel_modules_interleaved_banners() {
        let ev = parse(include_str!(
            "../tests/fixtures/parallel-modules-forked.log"
        ));
        let starts: Vec<(Option<String>, String)> = ev
            .iter()
            .filter_map(|e| match e {
                Event::ModuleStart { artifact, name, .. } => Some((artifact.clone(), name.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(starts.len(), 4, "{starts:?}");
        assert!(starts.contains(&(Some("sample-util".into()), "sample-util".into())));
        assert!(starts.contains(&(Some("sample-app".into()), "sample-app".into())));
    }
}
