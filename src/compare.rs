//! Comparison of a module with its record from the previous run (pure).

use crate::progress::ModuleRec;

const REL: f64 = 0.30;
const ABS_SECS: f64 = 3.0;

#[derive(Debug, Default, PartialEq)]
pub struct Delta {
    /// (previous tests-bucket secs, current secs, slower?) when beyond thresholds.
    pub tests: Option<(f64, f64, bool)>,
    /// (previous module total, current total, slower?) when beyond thresholds
    /// and the tests bucket did not already explain it.
    pub total: Option<(f64, f64, bool)>,
    /// current tests minus previous tests, when both ran tests.
    pub test_count: Option<i64>,
}

fn is_test_goal(name: &str) -> bool {
    name.starts_with("surefire:") || name.starts_with("failsafe:")
}

pub fn totals(m: &ModuleRec) -> (f64, f64, i64) {
    let total = m.goals.iter().map(|g| g.secs).sum();
    let tests = m
        .goals
        .iter()
        .filter(|g| is_test_goal(&g.name))
        .map(|g| g.secs)
        .sum();
    let count = m
        .goals
        .iter()
        .filter(|g| is_test_goal(&g.name))
        .map(|g| g.tests.unwrap_or(0) as i64)
        .sum();
    (total, tests, count)
}

fn beyond(prev: f64, cur: f64) -> Option<bool> {
    if cur >= prev * (1.0 + REL) && cur - prev >= ABS_SECS {
        Some(true)
    } else if cur <= prev * (1.0 - REL) && prev - cur >= ABS_SECS {
        Some(false)
    } else {
        None
    }
}

pub fn compare(prev: &ModuleRec, cur: &ModuleRec) -> Delta {
    let (pt, ptest, pc) = totals(prev);
    let (ct, ctest, cc) = totals(cur);
    let tests = beyond(ptest, ctest).map(|s| (ptest, ctest, s));
    let total = if tests.is_some() {
        None
    } else {
        beyond(pt, ct).map(|s| (pt, ct, s))
    };
    let test_count = (pc > 0 && cc > 0 && pc != cc).then_some(cc - pc);
    Delta {
        tests,
        total,
        test_count,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::progress::GoalRec;

    fn m(goals: &[(&str, f64, Option<u32>)]) -> ModuleRec {
        ModuleRec {
            key: "a".into(),
            goals: goals
                .iter()
                .map(|(n, s, t)| GoalRec {
                    name: n.to_string(),
                    secs: *s,
                    tests: *t,
                })
                .collect(),
            classes: vec![],
        }
    }

    #[test]
    fn slower_and_faster_need_both_thresholds() {
        let prev = m(&[
            ("compiler:compile", 2.0, None),
            ("surefire:test", 21.4, Some(100)),
        ]);
        let d = compare(
            &prev,
            &m(&[
                ("compiler:compile", 2.0, None),
                ("surefire:test", 39.1, Some(100)),
            ]),
        );
        assert_eq!(d.tests, Some((21.4, 39.1, true)));
        assert!(d.total.is_none(), "tests bucket already explains it");
        assert_eq!(d.test_count, None);
        let d = compare(
            &prev,
            &m(&[
                ("compiler:compile", 2.0, None),
                ("surefire:test", 10.0, Some(100)),
            ]),
        );
        assert_eq!(d.tests, Some((21.4, 10.0, false)));
        // +30% but under 3s: nothing
        let small = m(&[("surefire:test", 5.0, Some(1))]);
        assert_eq!(
            compare(&small, &m(&[("surefire:test", 7.0, Some(1))])),
            Delta::default()
        );
        // >=3s but under 30%
        let big = m(&[("surefire:test", 100.0, Some(1))]);
        assert_eq!(
            compare(&big, &m(&[("surefire:test", 110.0, Some(1))])),
            Delta::default()
        );
    }

    #[test]
    fn total_and_test_count() {
        let prev = m(&[
            ("compiler:compile", 4.0, None),
            ("surefire:test", 1.0, Some(10)),
        ]);
        let cur = m(&[
            ("compiler:compile", 9.0, None),
            ("surefire:test", 1.0, Some(22)),
        ]);
        let d = compare(&prev, &cur);
        assert_eq!(d.total, Some((5.0, 10.0, true)));
        assert_eq!(d.test_count, Some(12));
        let d = compare(&cur, &prev);
        assert_eq!(d.test_count, Some(-12));
        assert_eq!(d.total, Some((10.0, 5.0, false)));
    }

    #[test]
    fn no_tests_no_count() {
        let a = m(&[("compiler:compile", 1.0, None)]);
        assert_eq!(compare(&a, &a), Delta::default());
    }
}
