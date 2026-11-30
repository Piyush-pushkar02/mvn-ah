//! Pure progress maths for the two progress bars (module / overall).
//!
//! No I/O and no clocks: callers pass `now` (seconds since the run started).
//! Maven never announces how many goals a module runs, so fractions come from
//! (1) recorded history of earlier runs, else (2) goal counts of an already
//! finished module in this run with the same packaging, else the bar is
//! indeterminate.

use std::collections::HashMap;

const MIN_GOAL_SECS: f64 = 0.01;
/// Bars never reach 100% before the module / build actually ends.
const CAP: f64 = 0.99;

#[derive(Clone, Debug, PartialEq)]
pub struct GoalRec {
    pub name: String,
    pub secs: f64,
    /// Tests run by this goal (test goals only).
    pub tests: Option<u32>,
}

/// A test class's wall time and test count (for stuck-test thresholds).
#[derive(Clone, Debug, PartialEq)]
pub struct ClassRec {
    pub name: String,
    pub secs: f64,
    pub tests: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ModuleRec {
    /// Module name as printed by `Building <name>`.
    pub key: String,
    pub goals: Vec<GoalRec>,
    pub classes: Vec<ClassRec>,
}

impl ModuleRec {
    pub fn total(&self) -> f64 {
        self.goals.iter().map(|g| g.secs.max(MIN_GOAL_SECS)).sum()
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Bar {
    Frac(f64),
    Indeterminate,
}

#[derive(Clone, Debug)]
pub struct Snapshot {
    pub module_name: Option<String>,
    /// `None` in parallel mode (no module bar).
    pub module: Option<Bar>,
    pub overall: Bar,
    /// (current module number, total modules)
    pub index: (u32, u32),
    pub elapsed: f64,
    /// Only present when based on history.
    pub eta: Option<f64>,
}

struct ActiveGoal {
    name: String,
    start: f64,
    /// (recorded secs, recorded tests) when the goal is in history.
    matched: Option<(f64, Option<u32>)>,
    next_cursor: usize,
}

struct Cur {
    name: String,
    packaging: Option<String>,
    rec: Option<ModuleRec>,
    cursor: usize,
    /// Recorded seconds of goals already completed (or skipped).
    done_rec: f64,
    goals_done: u32,
    actual: Vec<GoalRec>,
    goal: Option<ActiveGoal>,
    tests_run: u32,
    mono: f64,
}

pub struct Progress {
    hist: HashMap<String, ModuleRec>,
    reactor: Vec<String>,
    started: u32,
    finished: Vec<String>,
    parallel: bool,
    t_first: Option<f64>,
    cur: Option<Cur>,
    expected: HashMap<String, u32>,
    completed: Vec<ModuleRec>,
    mono_overall: f64,
}

impl Progress {
    pub fn new(history: Vec<ModuleRec>) -> Self {
        Progress {
            hist: history.into_iter().map(|m| (m.key.clone(), m)).collect(),
            reactor: Vec::new(),
            started: 0,
            finished: Vec::new(),
            parallel: false,
            t_first: None,
            cur: None,
            expected: HashMap::new(),
            completed: Vec::new(),
            mono_overall: 0.0,
        }
    }

    pub fn set_parallel(&mut self, p: bool) {
        self.parallel = p;
    }

    pub fn set_reactor(&mut self, names: Vec<String>) {
        self.reactor = names;
    }

    /// Modules that finished successfully in this run (for persisting).
    pub fn completed(&self) -> &[ModuleRec] {
        &self.completed
    }

    /// Recorded test count of the goal currently running (from history).
    pub fn current_recorded_tests(&self) -> Option<u32> {
        let g = self.cur.as_ref()?.goal.as_ref()?;
        g.matched?.1
    }

    pub fn module_start(&mut self, name: &str, now: f64) {
        self.started += 1;
        self.t_first.get_or_insert(now);
        if !self.reactor.iter().any(|n| n == name) && self.reactor.len() < self.started as usize {
            self.reactor.push(name.to_string());
        }
        self.cur = Some(Cur {
            name: name.to_string(),
            packaging: None,
            rec: self.hist.get(name).cloned(),
            cursor: 0,
            done_rec: 0.0,
            goals_done: 0,
            actual: Vec::new(),
            goal: None,
            tests_run: 0,
            mono: 0.0,
        });
    }

    pub fn set_packaging(&mut self, p: &str) {
        if let Some(c) = &mut self.cur {
            c.packaging = Some(p.to_string());
        }
    }

    pub fn goal_start(&mut self, name: &str, now: f64) {
        if self.parallel {
            return;
        }
        let Some(c) = &mut self.cur else { return };
        let mut matched = None;
        let mut next_cursor = c.cursor;
        if let Some(rec) = &c.rec {
            if let Some(off) = rec.goals[c.cursor..].iter().position(|g| g.name == name) {
                let j = c.cursor + off;
                // Recorded goals that did not run this time count as done.
                c.done_rec += rec.goals[c.cursor..j]
                    .iter()
                    .map(|g| g.secs.max(MIN_GOAL_SECS))
                    .sum::<f64>();
                matched = Some((rec.goals[j].secs.max(MIN_GOAL_SECS), rec.goals[j].tests));
                next_cursor = j + 1;
            }
        }
        c.tests_run = 0;
        c.goal = Some(ActiveGoal {
            name: name.to_string(),
            start: now,
            matched,
            next_cursor,
        });
    }

    /// Tests run so far by the current goal.
    pub fn goal_tests(&mut self, run: u32) {
        if let Some(c) = &mut self.cur {
            c.tests_run = run;
        }
    }

    pub fn goal_end(&mut self, now: f64, tests: Option<u32>) {
        if self.parallel {
            return;
        }
        let Some(c) = &mut self.cur else { return };
        let Some(g) = c.goal.take() else { return };
        if let Some((rs, _)) = g.matched {
            c.done_rec += rs;
            c.cursor = g.next_cursor;
        }
        c.goals_done += 1;
        c.tests_run = 0;
        c.actual.push(GoalRec {
            name: g.name,
            secs: (now - g.start).max(0.0),
            tests,
        });
    }

    pub fn module_end(&mut self, ok: bool, classes: Vec<ClassRec>) {
        let Some(c) = self.cur.take() else { return };
        self.finished.push(c.name.clone());
        if self.parallel {
            return;
        }
        if ok && !c.actual.is_empty() {
            if let Some(p) = &c.packaging {
                self.expected.insert(p.clone(), c.actual.len() as u32);
            }
            self.completed.push(ModuleRec {
                key: c.name,
                goals: c.actual,
                classes,
            });
        }
    }

    fn module_frac(c: &Cur, expected: &HashMap<String, u32>, now: f64) -> Option<f64> {
        let f = if let Some(rec) = &c.rec {
            let mut part = c.done_rec;
            if let Some(g) = &c.goal {
                if let Some((rs, rt)) = g.matched {
                    let share = match rt {
                        Some(t) if t > 0 && c.tests_run > 0 => c.tests_run as f64 / t as f64,
                        _ => (now - g.start) / rs,
                    };
                    part += share.clamp(0.0, 1.0) * rs;
                }
            }
            part / rec.total()
        } else {
            let exp = *expected.get(c.packaging.as_ref()?)?;
            c.goals_done as f64 / exp.max(1) as f64
        };
        Some(f.clamp(0.0, CAP))
    }

    pub fn snapshot(&mut self, now: f64) -> Snapshot {
        let total = (self.reactor.len() as u32).max(self.started).max(1);
        let elapsed = now;
        let index = (self.started.max(1), total);
        let module_name = self.cur.as_ref().map(|c| c.name.clone());

        if self.parallel {
            let f = (self.started.saturating_sub(1) as f64 / total as f64).min(CAP);
            self.mono_overall = self.mono_overall.max(f);
            return Snapshot {
                module_name,
                module: None,
                overall: Bar::Frac(self.mono_overall),
                index,
                elapsed,
                eta: None,
            };
        }

        // Module bar (monotonic within the module).
        let mut module = Bar::Indeterminate;
        let mut cur_f = 0.0;
        if let Some(c) = &mut self.cur {
            if let Some(f) = Self::module_frac(c, &self.expected, now) {
                c.mono = c.mono.max(f);
                module = Bar::Frac(c.mono);
                cur_f = c.mono;
            }
        }

        // Overall bar: weights from history, unknown modules get the average.
        let known: Vec<f64> = self
            .reactor
            .iter()
            .filter_map(|n| self.hist.get(n).map(|m| m.total()))
            .collect();
        let have_hist = !known.is_empty();
        let avg = if have_hist {
            known.iter().sum::<f64>() / known.len() as f64
        } else {
            1.0
        };
        let weight = |n: &str| self.hist.get(n).map(|m| m.total()).unwrap_or(avg);
        let mut names: Vec<&str> = self.reactor.iter().map(|s| s.as_str()).collect();
        if let Some(c) = &self.cur {
            if !names.contains(&c.name.as_str()) {
                names.push(&c.name);
            }
        }
        let total_w: f64 = names.iter().map(|n| weight(n)).sum();
        let done_w: f64 = self
            .finished
            .iter()
            .filter(|n| names.contains(&n.as_str()))
            .map(|n| weight(n))
            .sum();
        let cur_w = self.cur.as_ref().map(|c| weight(&c.name)).unwrap_or(0.0);
        let rec_done = done_w + cur_w * cur_f;
        let f = if total_w > 0.0 {
            rec_done / total_w
        } else {
            0.0
        };
        self.mono_overall = self.mono_overall.max(f.min(CAP));

        let mut eta = None;
        if have_hist {
            if let Some(t0) = self.t_first {
                let el = now - t0;
                if rec_done >= 1.0 && el >= 1.0 {
                    let scale = (el / rec_done).clamp(0.2, 5.0);
                    eta = Some(((total_w - rec_done).max(0.0)) * scale);
                }
            }
        }
        Snapshot {
            module_name,
            module: Some(module),
            overall: Bar::Frac(self.mono_overall),
            index,
            elapsed,
            eta,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(key: &str, goals: &[(&str, f64, Option<u32>)]) -> ModuleRec {
        ModuleRec {
            key: key.into(),
            goals: goals
                .iter()
                .map(|(n, s, t)| GoalRec {
                    name: n.to_string(),
                    secs: *s,
                    tests: *t,
                })
                .collect(),
            classes: Vec::new(),
        }
    }

    fn frac(b: Bar) -> f64 {
        match b {
            Bar::Frac(f) => f,
            Bar::Indeterminate => panic!("indeterminate"),
        }
    }

    fn run_goal(p: &mut Progress, name: &str, t0: f64, t1: f64) {
        p.goal_start(name, t0);
        p.goal_end(t1, None);
    }

    #[test]
    fn first_run_no_history() {
        let mut p = Progress::new(vec![]);
        p.set_reactor(vec!["A".into(), "B".into()]);
        p.module_start("A", 0.0);
        p.set_packaging("jar");
        // Nothing to compare with: indeterminate module bar, overall at 0.
        run_goal(&mut p, "x", 0.0, 1.0);
        let s = p.snapshot(1.0);
        assert_eq!(s.module, Some(Bar::Indeterminate));
        assert_eq!(frac(s.overall), 0.0);
        assert!(s.eta.is_none(), "no ETA without history");
        run_goal(&mut p, "y", 1.0, 2.0);
        run_goal(&mut p, "z", 2.0, 3.0);
        p.module_end(true, vec![]);
        p.module_start("B", 3.0);
        p.set_packaging("jar");
        assert_eq!(frac(p.snapshot(3.0).overall), 0.5);
        run_goal(&mut p, "x", 3.0, 4.0);
        let s = p.snapshot(4.0);
        assert!((frac(s.module.unwrap()) - 1.0 / 3.0).abs() < 1e-9);
        assert!((frac(s.overall) - (0.5 + 0.5 / 3.0)).abs() < 1e-9);
    }

    #[test]
    fn expected_goals_match_on_packaging() {
        let mut p = Progress::new(vec![]);
        p.set_reactor(vec!["P".into(), "A".into()]);
        p.module_start("P", 0.0);
        p.set_packaging("pom");
        run_goal(&mut p, "clean:clean", 0.0, 0.1);
        p.module_end(true, vec![]);
        p.module_start("A", 0.1);
        p.set_packaging("jar");
        run_goal(&mut p, "clean:clean", 0.1, 0.2);
        // pom parent has 1 goal, but a jar module must not borrow it.
        assert_eq!(p.snapshot(0.2).module, Some(Bar::Indeterminate));
    }

    #[test]
    fn single_module_total_is_one() {
        let mut p = Progress::new(vec![]);
        p.module_start("only", 0.0);
        let s = p.snapshot(0.5);
        assert_eq!(s.index, (1, 1));
        assert_eq!(frac(s.overall), 0.0);
    }

    #[test]
    fn with_history_time_weighted() {
        let h = rec("A", &[("a", 1.0, None), ("b", 3.0, None)]);
        let mut p = Progress::new(vec![h]);
        p.set_reactor(vec!["A".into()]);
        p.module_start("A", 0.0);
        run_goal(&mut p, "a", 0.0, 1.0);
        p.goal_start("b", 1.0);
        let s = p.snapshot(2.0); // 1s into a 3s goal
        assert!((frac(s.module.unwrap()) - 0.5).abs() < 1e-9);
        assert!((frac(s.overall) - 0.5).abs() < 1e-9);
        assert!(s.eta.is_some(), "ETA with history");
        let eta = s.eta.unwrap();
        assert!((eta - 2.0).abs() < 1e-6, "{eta}");
    }

    #[test]
    fn tests_drive_test_goal_share() {
        let h = rec("A", &[("c", 1.0, None), ("surefire:test", 9.0, Some(1000))]);
        let mut p = Progress::new(vec![h]);
        p.module_start("A", 0.0);
        run_goal(&mut p, "c", 0.0, 1.0);
        p.goal_start("surefire:test", 1.0);
        p.goal_tests(500);
        // elapsed says 0s into the goal, but 500/1000 tests are done
        let f = frac(p.snapshot(1.0).module.unwrap());
        assert!((f - (1.0 + 4.5) / 10.0).abs() < 1e-9, "{f}");
    }

    #[test]
    fn more_tests_than_recorded_never_exceeds_cap() {
        let h = rec("A", &[("surefire:test", 5.0, Some(100))]);
        let mut p = Progress::new(vec![h]);
        p.set_reactor(vec!["A".into()]);
        p.module_start("A", 0.0);
        p.goal_start("surefire:test", 0.0);
        p.goal_tests(5000);
        let s = p.snapshot(100.0);
        assert!(frac(s.module.unwrap()) <= 0.99);
        assert!(frac(s.overall) <= 0.99);
    }

    #[test]
    fn goal_absent_from_history() {
        let h = rec("A", &[("a", 1.0, None), ("b", 1.0, None)]);
        let mut p = Progress::new(vec![h]);
        p.module_start("A", 0.0);
        run_goal(&mut p, "a", 0.0, 1.0);
        let before = frac(p.snapshot(1.0).module.unwrap());
        p.goal_start("new:goal", 1.0);
        let during = frac(p.snapshot(5.0).module.unwrap());
        assert_eq!(before, during, "unknown goal adds no progress");
        p.goal_end(5.0, None);
        run_goal(&mut p, "b", 5.0, 6.0);
        assert!(frac(p.snapshot(6.0).module.unwrap()) <= 0.99);
    }

    #[test]
    fn recorded_goal_skipped_this_time_counts_as_done() {
        let h = rec(
            "A",
            &[("a", 1.0, None), ("tests", 8.0, None), ("jar", 1.0, None)],
        );
        let mut p = Progress::new(vec![h]);
        p.module_start("A", 0.0);
        run_goal(&mut p, "a", 0.0, 1.0);
        p.goal_start("jar", 1.0); // tests skipped (-DskipTests style)
        let f = frac(p.snapshot(1.0).module.unwrap());
        assert!((f - 0.9).abs() < 1e-9, "{f}");
    }

    #[test]
    fn failed_module_is_not_recorded() {
        let old = rec("A", &[("a", 1.0, None)]);
        let mut p = Progress::new(vec![old.clone()]);
        p.module_start("A", 0.0);
        run_goal(&mut p, "a", 0.0, 9.0);
        p.module_end(false, vec![]);
        p.module_start("B", 9.0);
        run_goal(&mut p, "b", 9.0, 10.0);
        p.module_end(true, vec![]);
        assert_eq!(p.completed().len(), 1);
        assert_eq!(p.completed()[0].key, "B");
        let merged = crate::cache::merge_history(std::slice::from_ref(&old), p.completed());
        assert!(
            merged.contains(&old),
            "good history survives a failed module"
        );
        assert!(merged.iter().any(|m| m.key == "B"));
    }

    #[test]
    fn bars_are_monotonic() {
        let h = rec("A", &[("a", 10.0, None)]);
        let mut p = Progress::new(vec![h]);
        p.set_reactor(vec!["A".into()]);
        p.module_start("A", 0.0);
        p.goal_start("a", 0.0);
        let s1 = p.snapshot(5.0);
        let s2 = p.snapshot(2.0); // clock "goes back": bars must not
        assert!(frac(s2.module.unwrap()) >= frac(s1.module.unwrap()));
        assert!(frac(s2.overall) >= frac(s1.overall));
        let s3 = p.snapshot(6.0);
        assert!(frac(s3.overall) >= frac(s2.overall));
    }

    #[test]
    fn unknown_module_gets_average_weight() {
        let h = rec("A", &[("a", 10.0, None)]);
        let mut p = Progress::new(vec![h]);
        p.set_reactor(vec!["A".into(), "B".into()]);
        p.module_start("A", 0.0);
        run_goal(&mut p, "a", 0.0, 10.0);
        p.module_end(true, vec![]);
        p.module_start("B", 10.0);
        // A done (10) of A + B(avg 10) = 20 -> 0.5
        assert!((frac(p.snapshot(10.0).overall) - 0.5).abs() < 1e-9);
    }

    #[test]
    fn parallel_has_only_overall() {
        let mut p = Progress::new(vec![]);
        p.set_parallel(true);
        p.set_reactor(vec!["A".into(), "B".into(), "C".into(), "D".into()]);
        p.module_start("A", 0.0);
        p.module_start("B", 0.0);
        p.module_start("C", 1.0);
        let s = p.snapshot(1.0);
        assert!(s.module.is_none());
        assert!((frac(s.overall) - 0.5).abs() < 1e-9);
        assert!(p.completed().is_empty());
    }
}
